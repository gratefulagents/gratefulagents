//! The runner proposes an action. Only the local service can spend an
//! instruction, ask the reviewer and save its answer with the effect.

use runner_core::event::{Answer, Answerer, Event};
use runner_core::model::RunModel;
use runner_core::project::{self, Candidate, Scope};
use runner_core::review::{Guidance, Instructions, guidance};

use super::*;

#[derive(PartialEq)]
struct Snapshot {
    events: Vec<Event>,
    membership: i64,
    scope: Scope,
    target: Option<(Run, usize)>,
    user: Option<String>,
    reviewer: Option<Arc<Guidance>>,
}

// Not serialized, cloned, accepted from the runner, or reconstructed from
// history. This can cross the wait for Git to prepare the new copy.
pub(super) struct Verified {
    before: Snapshot,
    action: Action,
    answer: Event,
}

async fn events(db: &mut SqliteConnection, id: &str) -> Result<Vec<Event>> {
    let pending: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM inputs WHERE run_id = ?)")
        .bind(id)
        .fetch_one(&mut *db)
        .await?;
    ensure!(!pending, "A new message arrived.");
    Ok(Db::timed_events_in(db, id, 0)
        .await?
        .into_iter()
        .map(|(_, e, _)| e)
        .collect())
}

impl RunSetup {
    async fn snapshot(
        &self,
        db: &mut SqliteConnection,
        project: &Project,
        action: &Action,
    ) -> Result<Snapshot> {
        let (destination, target, original_task) = match action {
            Action::Start { workspace, .. } => {
                let destination = project.destination(workspace.as_deref())?.clone();
                (destination, None, None)
            }
            Action::Stop { run } | Action::Message { run, .. } => {
                let target = self.target(db, project, run).await?;
                ensure!(
                    target.asks.is_none() && target.status != Status::Asking,
                    NO_TARGET
                );
                let history = events(db, run).await?;
                let task = project::original_task(&history).context(NO_TARGET)?;
                (
                    here(target.workspace.clone()),
                    Some((target, history.len())),
                    Some(task),
                )
            }
            Action::Remember { .. } => {
                anyhow::bail!("Saving a decision needs the user’s approval.")
            }
        };
        destination.check()?;
        let mut runs: Vec<_> = Db::for_look_back_in(db, &self.run.id)
            .await?
            .into_iter()
            .filter(|r| !r.coordinator && project.workspaces.iter().any(|w| has(w, r)))
            .map(|r| Candidate {
                id: r.id,
                title: r.title,
                workspace: here(r.workspace),
                status: if r.asks.is_some() {
                    "asking"
                } else {
                    r.status.as_str()
                }
                .into(),
            })
            .collect();
        runs.sort_by(|a, b| a.id.cmp(&b.id));
        let reviewer = guidance(
            Path::new(&destination.location),
            self.service.reviewer_instructions()?,
        )
        .await?;
        Ok(Snapshot {
            membership: sqlx::query_scalar("SELECT membership FROM projects WHERE id = ?")
                .bind(&project.id)
                .fetch_one(&mut *db)
                .await?,
            events: events(db, &self.run.id).await?,
            scope: Scope {
                project: project.id.clone().context(NO_PROJECT)?,
                coordinator: self.run.id.clone(),
                workspaces: project.workspaces.clone(),
                destination,
                runs,
                original_task,
            },
            target,
            user: self.service.instructions()?,
            reviewer,
        })
    }

    async fn reserve(&self, call_id: &str, action: &Action) -> Result<Snapshot> {
        let mut tx = self
            .service
            .0
            .db
            .pool()
            .begin_with("BEGIN IMMEDIATE")
            .await?;
        let project = self.active(&mut tx, true).await?;
        let before = self.snapshot(&mut tx, &project, action).await?;
        let user =
            project::proposal(&before.events, call_id, action).context("No current request.")?;
        let claim = sqlx::query("INSERT INTO project_reviews (run_id, user_seq, call_id) VALUES (?, ?, ?) ON CONFLICT DO NOTHING")
            .bind(&self.run.id).bind(user).bind(call_id).execute(&mut *tx).await?;
        ensure!(claim.rows_affected() == 1, "Already reviewed.");
        tx.commit().await?;
        Ok(before)
    }

    pub(crate) async fn review_action(&self, call_id: &str, action: &Action) -> Result<Vec<Event>> {
        let Ok(before) = self.reserve(call_id, action).await else {
            return Ok(Vec::new());
        };
        let inner = &self.service.0;
        let stop = if let Action::Stop { run } = action {
            let Some(turn) = lock(&inner.running).get(run).cloned() else {
                return Ok(Vec::new());
            };
            Some(turn)
        } else {
            None
        };
        let model = RunModel {
            tokens: crate::RunTokens(inner.clone()),
            http: inner.http.clone(),
            model: self.run.model.clone(),
            effort: self.run.effort.clone(),
            run_id: self.run.id.clone(),
            log: None,
        };
        let instructions = Instructions {
            user: before.user.as_deref(),
            reviewer: before.reviewer.as_deref(),
            data: Some(&inner.home),
            ..Default::default()
        };
        let Some(answer) = project::review(
            &model,
            &before.events,
            call_id,
            action,
            &before.scope,
            instructions,
            &self.running.cancel,
        )
        .await
        else {
            return Ok(Vec::new());
        };
        let Event::Answered {
            by: Answerer::Reviewer,
            call_id: id,
            answer: decision,
            ..
        } = &answer
        else {
            return Ok(Vec::new());
        };
        if id != call_id {
            return Ok(Vec::new());
        }
        let allow = *decision == Answer::Once;
        let after = before.events.len() as i64;
        let verified = Verified {
            before,
            action: action.clone(),
            answer,
        };
        let mut tx = inner.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let Ok(project) = verified.current(self, &mut tx).await else {
            return Ok(Vec::new());
        };
        let saved = match action {
            _ if !allow => verified.save(self, tx, String::new()).await?,
            Action::Message { run, prompt } => {
                let started = self.message(&mut tx, &project, run, prompt).await?;
                let saved = verified
                    .save(self, tx, format!("Sent the message to run {run}."))
                    .await?;
                self.sent(run, started);
                saved
            }
            Action::Stop { run } => {
                let turn = stop.context(NO_TARGET)?;
                if !lock(&inner.running)
                    .get(run)
                    .is_some_and(|now| Arc::ptr_eq(now, &turn))
                    || turn.cancel.is_cancelled()
                {
                    return Ok(Vec::new());
                }
                let saved = verified
                    .save(self, tx, format!("Asked run {run} to stop."))
                    .await?;
                // Never resolve the id again after commit: it could be a new turn.
                turn.cancel.cancel();
                saved
            }
            Action::Start { workspace, prompt } => {
                self.service.room(&mut tx, &project, None).await?;
                tx.commit().await?;
                let folder = project.destination(workspace.as_deref())?;
                self.start_worker(
                    Path::new(&folder.location),
                    workspace.clone(),
                    prompt,
                    Some(verified),
                )
                .await?;
                inner
                    .db
                    .events(&self.run.id, after)
                    .await?
                    .into_iter()
                    .map(|(_, e)| e)
                    .collect()
            }
            Action::Remember { .. } => return Ok(Vec::new()),
        };
        *lock(&self.running.reply) = crate::Reply {
            after: after + saved.len() as i64,
            ..Default::default()
        };
        inner.changed(&self.run.id);
        Ok(saved)
    }
}

impl Verified {
    async fn current(&self, caller: &RunSetup, db: &mut SqliteConnection) -> Result<Project> {
        let project = caller.active(db, true).await?;
        ensure!(
            self.before == caller.snapshot(db, &project, &self.action).await?,
            "The project changed during review."
        );
        Ok(project)
    }

    async fn record(
        self,
        caller: &RunSetup,
        tx: &mut Transaction<'_, Sqlite>,
        reply: String,
    ) -> Result<Vec<Event>> {
        let Event::Answered { call_id, .. } = &self.answer else {
            unreachable!()
        };
        caller.claim(tx, call_id).await?;
        let saved = project::reviewed(self.answer, reply);
        Db::append_in(tx, &caller.run.id, &saved).await?;
        Ok(saved)
    }

    async fn save(
        self,
        caller: &RunSetup,
        mut tx: Transaction<'_, Sqlite>,
        reply: String,
    ) -> Result<Vec<Event>> {
        let saved = self.record(caller, &mut tx, reply).await?;
        tx.commit().await?;
        Ok(saved)
    }

    pub(super) async fn start(
        self,
        caller: &RunSetup,
        tx: &mut Transaction<'_, Sqlite>,
        id: &str,
    ) -> Result<()> {
        self.current(caller, tx).await?;
        self.record(
            caller,
            tx,
            format!("Started run {id} in a fresh copy of HEAD."),
        )
        .await?;
        Ok(())
    }
}
