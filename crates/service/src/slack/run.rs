//! Consume a Slack delivery in the same transaction as the run it changes.

use std::path::Path;

use anyhow::{Result, ensure};
use runner_core::event::{Answer, Event};
use slack_kit::context::Task;
use sqlx::{Sqlite, Transaction};
use tokio_util::sync::CancellationToken;

use super::{Link, Local, Start};
use crate::db::{Db, NewRun};
use crate::git::Repo;
use crate::worktree::{Source, head_at_root};
use crate::{Run, Service, Worktree};

pub(super) async fn validate_folder(folder: &Path) -> bool {
    let Ok(repo) = Repo::of(folder).await else {
        return false;
    };
    head_at_root(folder, &repo).await.is_ok()
}

pub(super) async fn claim(db: &Db, key: &str, id: i64) -> Result<Transaction<'static, Sqlite>> {
    let mut tx = db.pool().begin().await?;
    let taken = sqlx::query(
        "UPDATE slack_inbox SET body=NULL WHERE id=? AND installation=? AND body IS NOT NULL",
    )
    .bind(id)
    .bind(key)
    .execute(&mut *tx)
    .await?;
    ensure!(taken.rows_affected() == 1, "Slack request already consumed");
    Ok(tx)
}

impl Local {
    pub(super) fn default_model(&self) -> Result<String> {
        Ok(match self.config.model.trim() {
            "" => self
                .service
                .available_model(self.service.defaults()?.model())
                .to_owned(),
            model => model.to_owned(),
        })
    }

    pub(super) async fn start(&self, id: i64, start: Start<'_>) -> Result<()> {
        // The service also uses the run ID as the name of its output folder.
        let run_id = start.run_id;
        ensure!(
            Path::new(&run_id).file_name() == Some(std::ffi::OsStr::new(&run_id)),
            "Invalid run ID."
        );
        let folder = start.checkout.map(|(folder, _)| folder);
        let prompt = crate::checked(folder, start.message.request)?;
        let (model, effort) = match start.choice {
            Some(choice) => (choice.model, choice.effort),
            None => (
                self.default_model()?,
                self.config.effort.as_deref().map(|e| e.trim().to_owned()),
            ),
        };
        ensure!(!model.is_empty(), "choose a model");
        ensure!(
            effort.as_deref() != Some(""),
            "choose how hard the model thinks"
        );

        let key = self.key.clone();
        let owner = self.config.owner.clone();
        let channel = start.channel.to_owned();
        let thread = start.thread.to_owned();
        let ts = start.ts.map(str::to_owned);
        let background = start.message.background;
        let project = self.project.as_ref().map(|own| own.id.clone());
        let create = move |service: Service, workspace: String, worktree: Option<Worktree>| async move {
            let mut tx = claim(&service.0.db, &key, id).await?;
            if let Some(question) = start.question {
                let taken = sqlx::query(
                    "UPDATE slack_inbox SET draft=NULL, question=NULL
                    WHERE installation=? AND id=? AND draft IS NOT NULL",
                )
                .bind(&key)
                .bind(question)
                .execute(&mut *tx)
                .await?;
                ensure!(taken.rows_affected() == 1, "Slack draft closed");
            }
            let new = NewRun {
                id: run_id,
                workspace: &workspace,
                worktree: worktree.as_ref(),
                plain: worktree.is_none(),
                model: &model,
                effort: effort.as_deref(),
                prompt: &prompt,
                background,
                // Its folder says so otherwise.
                project: project.as_deref().filter(|_| worktree.is_none()),
            };
            let run = Db::create_in(&mut tx, new).await?;
            sqlx::query(
                "UPDATE slack_runs SET current_run=0
                 WHERE installation=? AND channel=? AND thread=? AND current_run=1",
            )
            .bind(&key)
            .bind(&channel)
            .bind(&thread)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO slack_runs(run_id,installation,channel,thread,last_message,requester)
                 VALUES(?,?,?,?,?,?)",
            )
            .bind(&run.id)
            .bind(&key)
            .bind(channel)
            .bind(thread)
            .bind(ts)
            .bind(owner)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(run)
        };
        if let Some((folder, branch)) = start.checkout {
            let create = |service, workspace, copy| create(service, workspace, Some(copy));
            let source = Source::Committed(branch.to_owned());
            self.service
                .run_in_copy(folder, source, |_| {}, create)
                .await?;
        } else {
            // Like run_in_copy, finish the commit and launch or clean up even
            // if the listener stops while SQLite is writing.
            let service = self.service.clone();
            self.service
                .0
                .tasks
                .spawn(async move {
                    let create = |workspace| create(service.clone(), workspace, None);
                    service.run_without_folder(create).await
                })
                .await??;
        }
        Ok(())
    }

    pub(super) async fn send(
        &self,
        id: i64,
        link: &Link,
        task: Task,
        ts: Option<&str>,
    ) -> Result<()> {
        self.send_in_thread(id, link, task, ts, None).await
    }

    pub(super) async fn send_in_thread(
        &self,
        id: i64,
        link: &Link,
        task: Task,
        ts: Option<&str>,
        new_dm: Option<&str>,
    ) -> Result<()> {
        let message = task.request.checked()?;
        let mut tx = claim(&self.service.0.db, &self.key, id).await?;
        if let Some(thread) = new_dm {
            let moved = sqlx::query("UPDATE slack_runs SET current_run=1,channel=?,thread=?,last_message=NULL,progress_ts=NULL,shown=''
                WHERE installation=? AND run_id=? AND NOT current_run AND requester=?")
                .bind(&self.im).bind(thread).bind(&self.key).bind(&link.run_id).bind(&self.owner)
                .execute(&mut *tx).await?;
            ensure!(
                moved.rows_affected() == 1,
                "This run has already been resumed."
            );
        }
        let updated = sqlx::query(
            "UPDATE slack_runs SET last_message=COALESCE(?,last_message)
             WHERE installation=? AND run_id=? AND current_run=1
               AND channel=? AND thread=? AND requester=?
               AND EXISTS (SELECT 1 FROM runs WHERE id=slack_runs.run_id
                           AND (worktree IS NOT NULL OR plain OR coordinates IS NOT NULL)
                           AND status<>'moved')",
        )
        .bind(ts)
        .bind(&self.key)
        .bind(&link.run_id)
        .bind(if new_dm.is_some() {
            &self.im
        } else {
            &link.channel
        })
        .bind(new_dm.unwrap_or(&link.thread))
        .bind(&link.requester)
        .execute(&mut *tx)
        .await?;
        ensure!(
            updated.rows_affected() == 1,
            "The Slack thread has changed."
        );
        crate::stays(Db::last_event_in(&mut tx, &link.run_id).await?.as_ref())?;
        let event = message.with_background(task.background);
        let started = Db::add_input_in(&mut tx, &link.run_id, &event, &message.images).await?;
        tx.commit().await?;
        self.notify(&link.run_id, started);
        let _ = self.service.read_now(&link.run_id).await;
        Ok(())
    }

    pub(super) async fn answer(
        &self,
        link: &Link,
        seq: i64,
        call: &str,
        answer: Answer,
    ) -> Result<bool> {
        if answer == Answer::Always || seq <= 0 || call.is_empty() {
            return Ok(false);
        }
        // Take the writer lock before checking the link and question. The same
        // call ID can be used again, and subagents can still be writing.
        let db = &self.service.0.db;
        let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let row: Option<(i64, String)> = sqlx::query_as(
            "SELECT e.seq, e.body FROM slack_runs s JOIN events e USING(run_id)
             JOIN runs r ON r.id=s.run_id
             WHERE s.installation=? AND s.run_id=? AND s.current_run=1
               AND s.channel=? AND s.thread=? AND s.requester=?
               AND r.asks=? AND (r.worktree IS NOT NULL OR r.plain OR r.coordinates IS NOT NULL)
               AND r.status<>'moved'
               AND json_extract(e.body,'$.type') IS NOT 'subagent'
             ORDER BY e.seq DESC LIMIT 1",
        )
        .bind(&self.key)
        .bind(&link.run_id)
        .bind(&link.channel)
        .bind(&link.thread)
        .bind(&link.requester)
        .bind(call)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((last, body)) = row else {
            return Ok(false);
        };
        let Event::Asked {
            call_id, secrets, ..
        } = serde_json::from_str(&body)?
        else {
            return Ok(false);
        };
        if last != seq || call_id != call || (answer == Answer::Once && !secrets.is_empty()) {
            return Ok(false);
        }
        let started = Db::answer_in(&mut tx, &link.run_id, call, answer).await?;
        tx.commit().await?;
        self.notify(&link.run_id, started);
        Ok(true)
    }

    pub(super) fn notify(&self, id: &str, started: Option<Run>) {
        match started {
            Some(run) => self.service.launch(&run, CancellationToken::new()),
            None => self.service.0.wrote(id),
        }
    }
}
