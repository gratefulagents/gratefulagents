//! The runner proposes an action. Only the local service can spend an
//! instruction, ask the reviewer and save its answer with the effect.

use runner_core::event::{Answer, Answerer};
use runner_core::model::RunModel;
use runner_core::project::{self, Candidate, MAX_REVIEWED, Reviewed, Scope};
use runner_core::review::{Guidance, Instructions, Review, guidance};

use super::*;

/// Where `run` works, or None if in an empty folder.
fn place(run: &Run) -> Option<Workspace> {
    (!run.plain).then(|| here(run.workspace.clone()))
}

#[derive(PartialEq)]
struct Snapshot {
    events: Vec<Event>,
    membership: i64,
    scope: Scope,
    /// The run it is for, and how far that is: what it saves while at work is
    /// no change to it, but what anyone writes to it is.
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
    // How another run ended changes nothing of what the user asked for.
    let pending: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM inputs WHERE run_id = ?
            AND json_extract(body, '$.type') <> 'reported')",
    )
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
            Action::Start(start) => {
                let destination = project.destination(start.workspace.as_deref())?;
                (destination.cloned(), None, None)
            }
            Action::Stop { run } | Action::Message { run, .. } => {
                let mut target = self.target(db, project, run).await?;
                ensure!(
                    target.asks.is_none() && target.status != Status::Asking,
                    NO_TARGET
                );
                let history = events(db, run).await?;
                let task = project::original_task(&history).context(NO_TARGET)?;
                let mut so_far = history.len();
                if target.status == Status::Running {
                    target.updated_at = 0;
                    let written = |event: &&Event| matches!(event, Event::User { .. });
                    so_far = history.iter().filter(written).count();
                }
                (place(&target), Some((target, so_far)), Some(task))
            }
            _ => bail!("A change to the project notes needs the user’s approval."),
        };
        if let Some(destination) = &destination {
            destination.check()?;
        }
        let mut runs: Vec<_> = Db::for_look_back_in(db, project.id.as_deref())
            .await?
            .into_iter()
            .filter(|r| !r.coordinator && belongs(project, r))
            .map(|r| Candidate {
                workspace: place(&r),
                id: r.id,
                title: r.title,
                status: if r.asks.is_some() {
                    "asking"
                } else {
                    r.status.as_str()
                }
                .into(),
            })
            .collect();
        runs.sort_by(|a, b| a.id.cmp(&b.id));
        let settings = self.service.reviewer_instructions()?;
        let reviewer = match &destination {
            Some(folder) => guidance(Path::new(&folder.location), settings).await?,
            None => settings.map(|text| Arc::new(Guidance::personal(Some(text)))),
        };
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

    async fn reserve(&self, call_id: &str, action: &Action) -> Result<Option<Snapshot>> {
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
            project::proposal(&before.events, call_id, action).map_err(anyhow::Error::msg)?;
        // One that failed or was interrupted counts too.
        let claim = sqlx::query(
            "INSERT INTO project_reviews (run_id, user_seq, call_id) SELECT $1, $2, $3
             WHERE (SELECT count(*) FROM project_reviews WHERE run_id = $1 AND user_seq = $2) < $4
             ON CONFLICT DO NOTHING",
        )
        .bind(&self.run.id)
        .bind(user)
        .bind(call_id)
        .bind(MAX_REVIEWED as i64)
        .execute(&mut *tx)
        .await?;
        if claim.rows_affected() != 1 {
            return Ok(None);
        }
        tx.commit().await?;
        Ok(Some(before))
    }

    pub(crate) async fn review_action(&self, call_id: &str, action: &Action) -> Result<Reviewed> {
        let before = match self.reserve(call_id, action).await {
            Ok(Some(before)) => before,
            Ok(None) => return Ok(Reviewed::limit()),
            Err(_) => {
                return Ok(Reviewed::ask(
                    "The reviewer couldn’t verify a new request for this project action.",
                ));
            }
        };
        let inner = &self.service.0;
        let stop = if let Action::Stop { run } = action {
            let Some(turn) = lock(&inner.running).get(run).cloned() else {
                return Ok(Reviewed::ask("The run to stop is no longer active."));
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
        let review = project::review(
            &model,
            &before.events,
            call_id,
            action,
            &before.scope,
            instructions,
            &self.running.cancel,
        )
        .await;
        let answer = match review {
            Some(Review::Answered(answer)) => answer,
            Some(Review::Ask(why)) => return Ok(Reviewed::ask(why)),
            _ => return Ok(Reviewed::unavailable()),
        };
        let Event::Answered {
            by: Answerer::Reviewer,
            call_id: id,
            answer: decision,
            ..
        } = &answer
        else {
            return Ok(Reviewed::unavailable());
        };
        if id != call_id || *decision == Answer::Always {
            return Ok(Reviewed::unavailable());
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
            return Ok(Reviewed::changed());
        };
        let saved = match action {
            _ if !allow => verified.save(self, tx, String::new()).await?,
            Action::Message {
                run,
                prompt,
                images,
            } => {
                let events = &verified.before.events;
                let message = self.task(&mut tx, prompt, *images, events).await?;
                let (target, started) = self.message(&mut tx, &project, run, &message).await?;
                let reply = action.reply(run, &target.title);
                let saved = verified.save(self, tx, reply).await?;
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
                    return Ok(Reviewed::changed());
                }
                let target = verified.before.target.as_ref().context(NO_TARGET)?;
                let reply = action.reply(run, &target.0.title);
                let saved = verified.save(self, tx, reply).await?;
                // Never resolve the id again after commit: it could be a new turn.
                turn.cancel.cancel();
                saved
            }
            Action::Start(start) => {
                self.service.room(&mut tx, &project, None).await?;
                let events = &verified.before.events;
                let message = self
                    .task(&mut tx, &start.prompt, start.images, events)
                    .await?;
                tx.commit().await?;
                self.start_worker(&project, start, message, Some(verified))
                    .await?;
                inner
                    .db
                    .events(&self.run.id, after)
                    .await?
                    .into_iter()
                    .map(|(_, e)| e)
                    .collect()
            }
            _ => return Ok(Reviewed::unavailable()),
        };
        *lock(&self.running.reply) = crate::Reply {
            after: after + saved.len() as i64,
            ..Default::default()
        };
        inner.changed(&self.run.id);
        Ok(Reviewed::Saved(saved))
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
        reply: String,
    ) -> Result<()> {
        self.current(caller, tx).await?;
        self.record(caller, tx, reply).await?;
        Ok(())
    }
}
