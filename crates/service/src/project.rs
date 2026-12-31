//! A run finds its project by the folder the user chose, even in a copy.
//! Check every proposal against the saved conversation, never the model's
//! account of an approval.

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use runner_core::picture::Message;
use runner_core::project::{Action, MAX_WORKERS, Notes, Project, approved};
use runner_core::setup::Setup;
use sqlx::{Sqlite, SqliteConnection, Transaction};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::db::{Db, NewRun};
use crate::setup::RunSetup;
use crate::worktree::Source;
use crate::{Run, Service, Status, checked, lock, stays};

const NO_PROJECT: &str = "This run has no project folder.";
const NO_TARGET: &str = "Choose another local run in this project that isn’t linked to Slack.";

// Match Path equality, including a trailing slash. Don't follow a symlink
// again: it could point at a different project by now.
fn key(folder: &Path) -> Result<String> {
    folder
        .components()
        .collect::<PathBuf>()
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("The folder’s name is not valid text."))
}

async fn folder(db: &mut SqliteConnection, id: &str) -> Result<String> {
    let run = Db::run_in(db, id).await?.context("There is no such run.")?;
    key(run.folder().context(NO_PROJECT)?)
}

async fn linked(db: &mut SqliteConnection, run: &str) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM slack_runs WHERE run_id = ?)")
            .bind(run)
            .fetch_one(db)
            .await?,
    )
}

async fn read(db: &mut SqliteConnection, folder: &str) -> Result<Project> {
    let row: Option<(String, i64, String, Option<String>)> = sqlx::query_as(
        "SELECT p.id, p.version, p.notes, r.id FROM projects p
            JOIN project_folders f ON f.project = p.id
            LEFT JOIN runs r ON r.coordinates = p.id WHERE f.folder = ?",
    )
    .bind(folder)
    .fetch_optional(db)
    .await?;
    let Some((id, version, notes, coordinator)) = row else {
        return Ok(Project::default());
    };
    Ok(Project {
        id: Some(id),
        version,
        notes: serde_json::from_str(&notes)?,
        coordinator,
    })
}

/// Only a write allocates an identity. Its first edit and folder mapping
/// commit together under the same SQLite writer lock.
async fn project_id(tx: &mut Transaction<'_, Sqlite>, folder: &str) -> Result<String> {
    let existing = sqlx::query_scalar("SELECT project FROM project_folders WHERE folder = ?")
        .bind(folder)
        .fetch_optional(&mut **tx)
        .await?;
    if let Some(id) = existing {
        return Ok(id);
    }
    let id = Uuid::now_v7().to_string();
    sqlx::query("INSERT INTO projects (id, version, notes) VALUES (?, 0, ?)")
        .bind(&id)
        .bind(serde_json::to_string(&Notes::default())?)
        .execute(&mut **tx)
        .await?;
    sqlx::query("INSERT INTO project_folders (folder, project) VALUES (?, ?)")
        .bind(folder)
        .bind(&id)
        .execute(&mut **tx)
        .await?;
    Ok(id)
}

async fn write(
    tx: &mut Transaction<'_, Sqlite>,
    folder: &str,
    version: i64,
    notes: &Notes,
) -> Result<Project> {
    notes.check()?;
    let id = project_id(tx, folder).await?;
    let next = version
        .checked_add(1)
        .context("Too many edits to this project.")?;
    let coordinator = sqlx::query_scalar(
        "UPDATE projects SET version = ?, notes = ? WHERE id = ? AND version = ?
         RETURNING (SELECT id FROM runs WHERE coordinates = projects.id)",
    )
    .bind(next)
    .bind(serde_json::to_string(notes)?)
    .bind(&id)
    .bind(version)
    .fetch_optional(&mut **tx)
    .await?
    .context("The project notes changed. Open them again before saving.")?;
    Ok(Project {
        id: Some(id),
        version: next,
        notes: notes.clone(),
        coordinator,
    })
}

impl Service {
    /// The context shared by the runs in this run's original folder.
    pub async fn project(&self, run: &str) -> Result<Project> {
        let mut tx = self.0.db.pool().begin().await?;
        let folder = folder(&mut tx, run).await?;
        let project = read(&mut tx, &folder).await?;
        tx.commit().await?;
        Ok(project)
    }

    /// Replace just the notes, unless another edit or decision got there first.
    pub async fn save_project(&self, run: &str, version: i64, notes: &Notes) -> Result<Project> {
        let mut tx = self.0.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let folder = folder(&mut tx, run).await?;
        let project = write(&mut tx, &folder, version, notes).await?;
        tx.commit().await?;
        self.0.changed(run);
        Ok(project)
    }

    /// A conversation works in the original folder but has no editing tools.
    pub async fn create_coordinator(
        &self,
        folder: &Path,
        model: &str,
        prompt: &str,
    ) -> Result<Run> {
        let model = model.trim();
        ensure!(!model.is_empty(), "choose a model");
        let prompt = checked(Some(folder), prompt.into())?;
        let workspace = key(folder)?;
        if let Some(background) = &self.0.background {
            background.check_projects().await?;
        }
        let effort = self.effort_for(model);
        let new = NewRun {
            id: Uuid::now_v7().to_string(),
            workspace: &workspace,
            worktree: None,
            plain: false,
            model,
            effort: effort.as_deref(),
            prompt: &prompt,
            background: String::new(),
        };
        let mut tx = self.0.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let project = project_id(&mut tx, &workspace).await?;
        let mut run = Db::create_in(&mut tx, new).await?;
        run.coordinator = true;
        run.title = "Project conversation".into();
        let set = sqlx::query("UPDATE OR IGNORE runs SET coordinates = ?, title = ? WHERE id = ?")
            .bind(project)
            .bind(&run.title)
            .bind(&run.id)
            .execute(&mut *tx)
            .await?;
        ensure!(
            set.rows_affected() == 1,
            "This project already has a conversation. Open it to continue."
        );
        tx.commit().await?;
        self.launch(&run, CancellationToken::new());
        Ok(run)
    }

    pub(crate) async fn run_project(&self, run: &Run) -> Result<Option<Project>> {
        let Some(folder) = run.folder() else {
            return Ok(None);
        };
        let mut db = self.0.db.pool().acquire().await?;
        if linked(&mut db, &run.id).await? {
            return Ok(None);
        }
        let project = read(&mut db, &key(folder)?).await?;
        project.notes.check()?;
        Ok(Some(project))
    }

    pub(crate) async fn stays_local(&self, run: &str) -> Result<()> {
        let coordinator: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM runs WHERE id = ? AND coordinates IS NOT NULL)",
        )
        .bind(run)
        .fetch_one(self.0.db.pool())
        .await?;
        ensure!(!coordinator, "The project conversation stays on this Mac.");
        Ok(())
    }

    /// Count waiting runs and commands left running too, as for automations.
    /// The writer lock covers this check and the new or resumed worker.
    async fn room(
        &self,
        db: &mut SqliteConnection,
        project: &Project,
        resume: Option<&str>,
    ) -> Result<()> {
        let workers: Vec<(String, bool)> = sqlx::query_as(
            "SELECT id, status IN ('running', 'asking') FROM runs WHERE worker_for = ?",
        )
        .bind(project.id.as_deref().context(NO_PROJECT)?)
        .fetch_all(db)
        .await?;
        let commands = lock(&self.0.commands);
        let busy = |(id, working): &(String, bool)| {
            *working
                || commands
                    .get(id)
                    .is_some_and(|left| !left.watch().borrow().is_empty())
        };
        if let Some(id) = resume
            && workers.iter().any(|worker| worker.0 == id && busy(worker))
        {
            return Ok(());
        }
        ensure!(
            workers.iter().filter(|worker| busy(worker)).count() < MAX_WORKERS,
            "This project already has {MAX_WORKERS} workers. Wait for one to finish or stop it first."
        );
        Ok(())
    }
}

impl RunSetup {
    /// Recheck the role and the particular turn, including after Git made a copy.
    async fn active(&self, db: &mut SqliteConnection, dispatch: bool) -> Result<Project> {
        let id = &self.run.id;
        let now = Db::run_in(db, id).await?.context("This run is gone.")?;
        let folder = key(now.folder().context(NO_PROJECT)?)?;
        let context = self.context.as_ref().context(NO_PROJECT)?;
        ensure!(
            self.run.folder() == now.folder() && !linked(db, id).await?,
            "This run can’t change the project."
        );
        let project = read(db, &folder).await?;
        ensure!(
            context.id.is_none() || project.id == context.id,
            "The project changed."
        );
        if dispatch {
            ensure!(
                self.coordinator() && project.coordinator.as_ref() == Some(id),
                "Only the project conversation can manage runs."
            );
        }
        let inner = &self.service.0;
        ensure!(
            now.status == Status::Running
                && now.asks.is_none()
                && !inner.closing.is_cancelled()
                && !self.running.cancel.is_cancelled()
                && lock(&inner.running)
                    .get(id)
                    .is_some_and(|current| Arc::ptr_eq(current, &self.running)),
            "This turn has ended."
        );
        Ok(project)
    }

    async fn target(&self, db: &mut SqliteConnection, id: &str) -> Result<Run> {
        let target = Db::run_in(db, id).await?.context(NO_TARGET)?;
        ensure!(
            id != self.run.id
                && target.folder() == self.run.folder()
                && target.status != Status::Moved
                && !linked(db, id).await?,
            NO_TARGET
        );
        stays(Db::last_event_in(db, id).await?.as_ref())?;
        Ok(target)
    }

    pub(crate) async fn dispatch(&self, call_id: &str, action: &Action) -> Result<String> {
        let service = &self.service;
        let mut tx = service.0.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let folder = self.run.folder().context(NO_PROJECT)?;
        let mut project = self
            .active(&mut tx, !matches!(action, Action::Remember { .. }))
            .await?;
        let events = Db::timed_events_in(&mut tx, &self.run.id, 0).await?;
        let events: Vec<_> = events.into_iter().map(|(_, event, _)| event).collect();
        ensure!(
            approved(&events, call_id, action),
            "The user hasn’t approved this exact request."
        );
        let claim = sqlx::query(
            "INSERT INTO project_calls (run_id, call_id) VALUES (?, ?) ON CONFLICT DO NOTHING",
        )
        .bind(&self.run.id)
        .bind(call_id)
        .execute(&mut *tx)
        .await?;
        ensure!(
            claim.rows_affected() == 1,
            "This request was already handled. Check the project before trying again."
        );

        match action {
            Action::Remember { text } => {
                project.notes.remember(text, &self.run.id)?;
                write(&mut tx, &key(folder)?, project.version, &project.notes).await?;
                tx.commit().await?;
                service.0.changed(&self.run.id);
                Ok("Saved the decision in this project.".into())
            }
            Action::Message { run, prompt } => {
                let target = self.target(&mut tx, run).await?;
                ensure!(
                    target.asks.is_none() && target.status != Status::Asking,
                    "This run needs the user’s answer first."
                );
                if target.status != Status::Running {
                    service.room(&mut tx, &project, Some(run)).await?;
                    sqlx::query("UPDATE runs SET worker_for = ? WHERE id = ?")
                        .bind(&project.id)
                        .bind(run)
                        .execute(&mut *tx)
                        .await?;
                }
                let message = Message::from(prompt.as_str()).checked()?;
                let started = Db::add_input_in(&mut tx, run, &message.event(), &[]).await?;
                tx.commit().await?;
                match started {
                    Some(run) => service.launch(&run, CancellationToken::new()),
                    None => service.0.wrote(run),
                }
                Ok(format!("Sent the message to run {run}."))
            }
            Action::Stop { run } => {
                self.target(&mut tx, run).await?;
                // Consume the approval *before* a non-transactional effect. A
                // crash must not stop a later turn or start another worker.
                tx.commit().await?;
                service.cancel_run(run).await?;
                Ok(format!("Asked run {run} to stop."))
            }
            Action::Start { prompt } => {
                service.room(&mut tx, &project, None).await?;
                tx.commit().await?;
                let run = self.start_worker(folder, prompt).await?;
                Ok(format!("Started run {} in a fresh copy of HEAD.", run.id))
            }
        }
    }

    async fn start_worker(&self, folder: &Path, prompt: &str) -> Result<Run> {
        let prompt = checked(Some(folder), prompt.into())?;
        let caller = self.clone();
        self.service
            .run_in_copy(
                folder,
                Source::Committed("HEAD".into()),
                |_| {},
                move |service, workspace, copy| async move {
                    let mut tx = service.0.db.pool().begin_with("BEGIN IMMEDIATE").await?;
                    let project = caller.active(&mut tx, true).await?;
                    ensure!(
                        Some(Path::new(&copy.folder)) == caller.run.folder(),
                        "The project folder changed."
                    );
                    service.room(&mut tx, &project, None).await?;
                    let new = NewRun {
                        id: Uuid::now_v7().to_string(),
                        workspace: &workspace,
                        worktree: Some(&copy),
                        plain: false,
                        model: &caller.run.model,
                        effort: caller.run.effort.as_deref(),
                        prompt: &prompt,
                        background: String::new(),
                    };
                    let run = Db::create_in(&mut tx, new).await?;
                    sqlx::query("UPDATE runs SET worker_for = ? WHERE id = ?")
                        .bind(project.id)
                        .bind(&run.id)
                        .execute(&mut *tx)
                        .await?;
                    tx.commit().await?;
                    Ok(run)
                },
            )
            .await
    }
}
