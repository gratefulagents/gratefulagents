//! A project's own Slack. Its runs are the project's, and the owner can speak
//! to the project's conversation in their DM with the bot. That is one run,
//! which goes on in the thread they last wrote to it in, and in the app.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use slack_kit::context::Task;
use slack_kit::output::clear_progress;
use slack_kit::{field, input};
use sqlx::{Sqlite, Transaction};
use uuid::Uuid;

use super::{Link, Local, connection, run};
use crate::db::{Db, NewRun};
use crate::{Service, project};

/// Its folders, whether it is archived, and its name. The runs of its Slack
/// go by all of them.
type State = (i64, bool, String);

async fn state(service: &Service, id: &str) -> Result<State> {
    Ok(
        sqlx::query_as("SELECT membership, archived, name FROM projects WHERE id = ?")
            .bind(id)
            .fetch_one(service.0.db.pool())
            .await?,
    )
}

/// The project a Slack is for, as its listener knows it.
pub(super) struct Own {
    pub(super) id: String,
    pub(super) title: String,
    state: State,
}

impl Own {
    /// With the folders its runs can work in. An archived one rests.
    pub(super) async fn open(service: &Service, id: &str) -> Result<(Self, Vec<String>)> {
        let state = loop {
            let state = state(service, id).await?;
            if !state.1 {
                break state;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        };
        let project = service.project_by_id(id).await?;
        let own = Self {
            id: id.into(),
            title: project.title(),
            state,
        };
        Ok((own, connection::folders(&project).await))
    }

    pub(super) async fn changed(&self, service: &Service) -> Result<bool> {
        Ok(state(service, &self.id).await? != self.state)
    }
}

/// Where the owner wrote to the conversation: the message `ts` in `thread`.
struct Said {
    project: String,
    installation: String,
    owner: String,
    im: String,
    thread: String,
    ts: String,
}

impl Said {
    /// Have `run`, the conversation, go on there. An older run of the thread
    /// can still be resumed from Home.
    async fn link(&self, tx: &mut Transaction<'_, Sqlite>, run: &str) -> Result<()> {
        sqlx::query(
            "UPDATE slack_runs SET current_run=0
             WHERE installation=? AND channel=? AND thread=? AND current_run=1 AND run_id<>?",
        )
        .bind(&self.installation)
        .bind(&self.im)
        .bind(&self.thread)
        .bind(run)
        .execute(&mut **tx)
        .await?;
        // What was said in the app before stays there.
        let linked = sqlx::query(
            "INSERT INTO slack_runs(run_id,installation,requester,channel,thread,last_message,seen)
             VALUES(?1,?2,?3,?4,?5,?6,coalesce((SELECT max(seq) FROM events WHERE run_id=?1),0))
             ON CONFLICT(run_id) DO UPDATE SET current_run=1, last_message=excluded.last_message,
               progress_ts=CASE WHEN thread=excluded.thread THEN progress_ts END,
               shown=CASE WHEN thread=excluded.thread THEN shown ELSE '' END,
               thread=excluded.thread
             WHERE installation=excluded.installation AND requester=excluded.requester
               AND channel=excluded.channel",
        )
        .bind(run)
        .bind(&self.installation)
        .bind(&self.owner)
        .bind(&self.im)
        .bind(&self.thread)
        .bind(&self.ts)
        .execute(&mut **tx)
        .await?;
        ensure!(
            linked.rows_affected() == 1,
            "The conversation is in another Slack."
        );
        sqlx::query(
            "INSERT INTO slack_project_threads(installation,thread,project) VALUES(?,?,?)
             ON CONFLICT DO NOTHING",
        )
        .bind(&self.installation)
        .bind(&self.thread)
        .bind(&self.project)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }
}

impl Local {
    /// The project as Slack is told of it.
    pub(super) fn kit_project(&self) -> Option<slack_kit::Project<'_>> {
        self.project.as_ref().map(|own| slack_kit::Project {
            id: &own.id,
            title: &own.title,
            conversation: self.config.conversation,
        })
    }

    /// The conversation of this Slack's project, if there is one yet.
    pub(super) async fn lead(&self) -> Result<Option<String>> {
        Ok(
            sqlx::query_scalar("SELECT id FROM runs WHERE coordinates=?")
                .bind(self.project_id())
                .fetch_optional(self.pool())
                .await?,
        )
    }

    pub(super) fn project_id(&self) -> Option<&String> {
        self.project.as_ref().map(|own| &own.id)
    }

    /// The project whose conversation the owner spoke to in `thread` of the DM.
    /// This Slack can have been for another one then.
    pub(super) async fn spoken(&self, thread: &str) -> Result<Option<String>> {
        Ok(sqlx::query_scalar(
            "SELECT project FROM slack_project_threads WHERE installation=? AND thread=?",
        )
        .bind(&self.key)
        .bind(thread)
        .fetch_optional(self.pool())
        .await?)
    }

    /// Where all that the owner says to the conversation waits, whatever the
    /// thread: it is one run, and reads it in order.
    pub(super) fn lead_lane(&self) -> String {
        format!("{}:", self.im)
    }

    /// Whether what the owner wrote goes to the conversation.
    pub(super) async fn for_lead(&self, event: &Value) -> Result<bool> {
        if self.project.is_none() || field(event, "channel") != self.im {
            return Ok(false);
        }
        if let Some(known) = input::for_conversation(event, &self.bot_id, self.conversation) {
            return Ok(known);
        }
        let thread = input::root(event);
        // What began the thread can still wait there.
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM slack_project_threads
                 WHERE installation=?1 AND thread=?2 AND project=?3)
               OR EXISTS (SELECT 1 FROM slack_inbox
                 WHERE installation=?1 AND delivery=?4 AND lane=?5)",
        )
        .bind(&self.key)
        .bind(thread)
        .bind(self.project_id())
        .bind(input::key(&self.im, thread))
        .bind(self.lead_lane())
        .fetch_one(self.pool())
        .await?)
    }

    /// The conversation as of `thread` in the DM, where the owner spoke to it.
    pub(super) async fn lead_in(&self, thread: &str) -> Result<Option<Link>> {
        let Some(lead) = self.lead().await? else {
            return Ok(None);
        };
        let link = self.link(&lead).await?;
        Ok(link.map(|link| Link {
            // What it said since is in another one.
            last_message: link.last_message.filter(|_| link.thread == thread),
            thread: thread.to_owned(),
            ..link
        }))
    }

    /// Pass on what the owner said to the conversation, which begins with it
    /// if there is none yet.
    pub(super) async fn tell(&self, id: i64, thread: &str, ts: &str, task: Task) -> Result<()> {
        let project = self.project_id().context("No project")?.clone();
        let said = Said {
            project: project.clone(),
            installation: self.key.clone(),
            owner: self.owner.clone(),
            im: self.im.clone(),
            thread: thread.into(),
            ts: ts.into(),
        };
        let message = task.request.checked()?;
        let Some(lead) = self.lead().await? else {
            let (service, key) = (self.service.clone(), self.key.clone());
            let (model, effort) = (self.default_model()?, self.config.effort.clone());
            let begin = async move {
                let create = async |workspace: String| {
                    let mut tx = run::claim(&service.0.db, &key, id).await?;
                    let new = NewRun {
                        id: Uuid::now_v7().to_string(),
                        workspace: &workspace,
                        worktree: None,
                        plain: true,
                        model: &model,
                        effort: effort.as_deref(),
                        prompt: &message,
                        background: task.background,
                        project: None,
                    };
                    let run = project::coordinate(&mut tx, &project, new).await?;
                    said.link(&mut tx, &run.id).await?;
                    tx.commit().await?;
                    Ok(run)
                };
                service.run_without_folder(create).await
            };
            // It is made or cleared up even if the listener stops meanwhile.
            self.service.0.tasks.spawn(begin).await??;
            return Ok(());
        };
        let before = self.link(&lead).await?;
        let mut tx = run::claim(&self.service.0.db, &self.key, id).await?;
        said.link(&mut tx, &lead).await?;
        let event = message.with_background(task.background);
        let started = Db::add_input_in(&mut tx, &lead, &event, &message.images).await?;
        tx.commit().await?;
        self.notify(&lead, started);
        let _ = self.service.read_now(&lead).await;
        if let Some(mut before) = before.filter(|link| link.thread != thread) {
            clear_progress(&self.web, &self.im, &mut before.progress_ts).await;
        }
        Ok(())
    }
}
