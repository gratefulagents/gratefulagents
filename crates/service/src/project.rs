//! A run finds its project by the folder the user chose, even in a copy. A
//! project can have several folders, and a folder is in one project at most.
//! Check every proposal against the saved conversation, never the model's
//! account of an approval.

mod review;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use runner_core::picture::Message;
use runner_core::project::{
    Action, Listing, MAX_WORKERS, MAX_WORKSPACES, Notes, Organize, Project, Workspace, approved,
};
use runner_core::setup::Setup;
use sqlx::{Sqlite, SqliteConnection, Transaction};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::db::{Db, NewRun};
use crate::setup::RunSetup;
use crate::worktree::Source;
use crate::{Run, Service, Status, checked, lock, stays};

const NO_PROJECT: &str = "This run has no project folder.";
const GONE: &str = "There is no such project.";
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

/// The folder of a workspace on this Mac, in the form its runs are kept by.
fn local(workspace: &Workspace) -> Result<String> {
    workspace.check()?;
    let path = Path::new(&workspace.location);
    ensure!(
        workspace.branch.is_empty()
            && path.is_absolute()
            && !path.components().any(|part| part == Component::ParentDir),
        "Choose a folder on this Mac, without a branch."
    );
    key(path)
}

fn here(folder: String) -> Workspace {
    Workspace {
        location: folder,
        branch: String::new(),
    }
}

fn has(workspace: &Workspace, run: &Run) -> bool {
    run.folder() == Some(Path::new(&workspace.location))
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
    match owner(db, folder).await? {
        Some(id) => by_id(db, &id).await,
        None => Ok(Project::default()),
    }
}

async fn owner(db: &mut SqliteConnection, folder: &str) -> Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT project FROM project_folders WHERE folder = ?")
            .bind(folder)
            .fetch_optional(db)
            .await?,
    )
}

async fn by_id(db: &mut SqliteConnection, id: &str) -> Result<Project> {
    let row: Option<(String, i64, String, Option<String>)> = sqlx::query_as(
        "SELECT p.name, p.version, p.notes, r.id FROM projects p
            LEFT JOIN runs r ON r.coordinates = p.id WHERE p.id = ?",
    )
    .bind(id)
    .fetch_optional(&mut *db)
    .await?;
    let (name, version, notes, coordinator) = row.context(GONE)?;
    // In the order they were added.
    let folders: Vec<String> =
        sqlx::query_scalar("SELECT folder FROM project_folders WHERE project = ? ORDER BY rowid")
            .bind(id)
            .fetch_all(db)
            .await?;
    Ok(Project {
        id: Some(id.into()),
        name,
        workspaces: folders.into_iter().map(here).collect(),
        version,
        notes: serde_json::from_str(&notes)?,
        coordinator,
    })
}

/// Only a write allocates an identity. Its first edit and folder mapping
/// commit together under the same SQLite writer lock.
async fn project_id(tx: &mut Transaction<'_, Sqlite>, folder: &str) -> Result<String> {
    if let Some(id) = owner(tx, folder).await? {
        return Ok(id);
    }
    let id = add(tx, "").await?;
    attach(tx, &id, folder).await?;
    Ok(id)
}

async fn add(tx: &mut Transaction<'_, Sqlite>, name: &str) -> Result<String> {
    let id = Uuid::now_v7().to_string();
    sqlx::query("INSERT INTO projects (id, name, version, notes) VALUES (?, ?, 0, ?)")
        .bind(&id)
        .bind(name)
        .bind(serde_json::to_string(&Notes::default())?)
        .execute(&mut **tx)
        .await?;
    Ok(id)
}

/// Never takes a folder from the project it is in.
async fn attach(tx: &mut Transaction<'_, Sqlite>, id: &str, folder: &str) -> Result<()> {
    let added = sqlx::query(
        "INSERT INTO project_folders (folder, project) VALUES (?, ?)
         ON CONFLICT (folder) DO NOTHING",
    )
    .bind(folder)
    .bind(id)
    .execute(&mut **tx)
    .await?;
    ensure!(
        added.rows_affected() == 1,
        "This folder is already in a project."
    );
    Ok(())
}

/// Needs the writer lock: nobody may save between the check and the edit.
async fn write(
    tx: &mut Transaction<'_, Sqlite>,
    id: &str,
    version: i64,
    notes: &Notes,
) -> Result<Project> {
    notes.check()?;
    let project = by_id(tx, id).await?;
    ensure!(
        project.version == version,
        "The project notes changed. Open them again before saving."
    );
    let next = version
        .checked_add(1)
        .context("Too many edits to this project.")?;
    sqlx::query("UPDATE projects SET version = ?, notes = ? WHERE id = ?")
        .bind(next)
        .bind(serde_json::to_string(notes)?)
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(Project {
        version: next,
        notes: notes.clone(),
        ..project
    })
}

impl Service {
    /// Every saved project, the oldest first, without its private notes.
    pub async fn projects(&self) -> Result<Vec<Listing>> {
        let mut tx = self.0.db.pool().begin().await?;
        let projects: Vec<(String, String)> =
            sqlx::query_as("SELECT id, name FROM projects ORDER BY id")
                .fetch_all(&mut *tx)
                .await?;
        let folders: Vec<(String, String)> =
            sqlx::query_as("SELECT project, folder FROM project_folders ORDER BY rowid")
                .fetch_all(&mut *tx)
                .await?;
        tx.commit().await?;
        let mut workspaces: HashMap<String, Vec<Workspace>> = HashMap::new();
        for (project, folder) in folders {
            workspaces.entry(project).or_default().push(here(folder));
        }
        let listing = |(id, name): (String, String)| Listing {
            workspaces: workspaces.remove(&id).unwrap_or_default(),
            id,
            name,
        };
        Ok(projects.into_iter().map(listing).collect())
    }

    pub async fn project_by_id(&self, id: &str) -> Result<Project> {
        let mut tx = self.0.db.pool().begin().await?;
        let project = by_id(&mut tx, id).await?;
        tx.commit().await?;
        Ok(project)
    }

    /// As [`Service::save_project`], also for a project without runs.
    pub async fn save_project_by_id(
        &self,
        id: &str,
        version: i64,
        notes: &Notes,
    ) -> Result<Project> {
        let mut tx = self.0.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let project = write(&mut tx, id, version, notes).await?;
        tx.commit().await?;
        self.0.changed(id);
        Ok(project)
    }

    /// Change a project's name or folders. Only its notes have a version, so
    /// this never gets in the way of someone who is editing them.
    pub async fn organize_project(&self, change: &Organize) -> Result<Project> {
        change.check()?;
        // Look at the disk before anyone has to wait for the database.
        let folder = match change {
            Organize::Create {
                workspace: Some(workspace),
                ..
            }
            | Organize::Attach { workspace, .. } => self.original(workspace)?,
            // This one can be gone from the disk.
            Organize::Detach { workspace, .. } => local(workspace)?,
            Organize::Create {
                workspace: None, ..
            }
            | Organize::Rename { .. } => String::new(),
        };
        if let (Some(background), Organize::Attach { .. }) = (&self.0.background, change) {
            background.check_workspaces().await?;
        }
        let mut tx = self.0.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let id = match change {
            Organize::Create { name, workspace } => {
                let id = add(&mut tx, name).await?;
                if workspace.is_some() {
                    attach(&mut tx, &id, &folder).await?;
                }
                id
            }
            Organize::Rename { id, name } => {
                sqlx::query("UPDATE projects SET name = ? WHERE id = ?")
                    .bind(name)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                id.clone()
            }
            Organize::Attach { id, .. } => {
                let project = by_id(&mut tx, id).await?;
                ensure!(
                    project.workspaces.len() < MAX_WORKSPACES,
                    "A project can have up to {MAX_WORKSPACES} workspaces."
                );
                // Several are told apart by their paths, and one from before
                // may have a path the agent must not see.
                ensure!(
                    project.workspaces.iter().all(|w| w.check().is_ok()),
                    "The path of a folder in this project can’t be shown to the agent, so this project can’t have more folders."
                );
                attach(&mut tx, id, &folder).await?;
                id.clone()
            }
            Organize::Detach { id, .. } => {
                ensure!(
                    owner(&mut tx, &folder).await?.as_ref() == Some(id),
                    "This folder isn’t in this project."
                );
                // Its runs have read this project's notes, and the project
                // their reports. None of it may come along to another one.
                let workspace = here(folder);
                let runs = Db::runs_in(&mut tx).await?;
                ensure!(
                    !runs.iter().any(|run| has(&workspace, run)),
                    "This folder has runs in this project. Delete them before you remove it."
                );
                sqlx::query("DELETE FROM project_folders WHERE folder = ?")
                    .bind(&workspace.location)
                    .execute(&mut *tx)
                    .await?;
                id.clone()
            }
        };
        let project = by_id(&mut tx, &id).await?;
        tx.commit().await?;
        self.0.changed(&id);
        Ok(project)
    }

    /// The folder of a workspace, if it is there and the user's own.
    fn original(&self, workspace: &Workspace) -> Result<String> {
        let folder = local(workspace)?;
        let real = Path::new(&folder)
            .canonicalize()
            .ok()
            .filter(|real| real.is_dir())
            .context("Choose a folder that is on this Mac.")?;
        let ours = [&self.0.home, &self.0.copies]
            .into_iter()
            .any(|dir| dir.canonicalize().is_ok_and(|dir| real.starts_with(dir)));
        ensure!(
            !ours,
            "Choose your own folder, not a copy that gratefulagents made."
        );
        Ok(folder)
    }

    /// The folders in the project of `folder`, none if it is in no saved one,
    /// and the runs that `run` may look back in if their folder allows it.
    /// Both as of the same moment, so no run is judged by an older project.
    pub(crate) async fn look_back(
        &self,
        run: &str,
        folder: &Path,
    ) -> Result<(Vec<Workspace>, Vec<Run>)> {
        let mut tx = self.0.db.pool().begin().await?;
        let project = read(&mut tx, &key(folder)?).await?;
        let runs = Db::for_look_back_in(&mut tx, run).await?;
        tx.commit().await?;
        Ok((project.workspaces, runs))
    }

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
        let id = project_id(&mut tx, &folder).await?;
        let project = write(&mut tx, &id, version, notes).await?;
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
        self.converse(None, folder, model, prompt).await
    }

    /// As [`Service::create_coordinator`], if `folder` is still in `project`.
    pub async fn create_project_coordinator(
        &self,
        project: &str,
        folder: &Path,
        model: &str,
        prompt: &str,
    ) -> Result<Run> {
        self.converse(Some(project), folder, model, prompt).await
    }

    async fn converse(
        &self,
        expected: Option<&str>,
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
        let project = match expected {
            Some(expected) => owner(&mut tx, &workspace)
                .await?
                .filter(|id| id == expected)
                .context("This folder is no longer in this project. Open the project again.")?,
            None => project_id(&mut tx, &workspace).await?,
        };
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
        let mut tx = self.0.db.pool().begin().await?;
        if linked(&mut tx, &run.id).await? {
            return Ok(None);
        }
        let mut project = read(&mut tx, &key(folder)?).await?;
        tx.commit().await?;
        project.notes.check()?;
        // The agent is told these, and one from before may not be fit for it.
        project.workspaces.retain(|w| w.check().is_ok());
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

    async fn target(&self, db: &mut SqliteConnection, project: &Project, id: &str) -> Result<Run> {
        let target = Db::run_in(db, id).await?.context(NO_TARGET)?;
        ensure!(
            id != self.run.id
                && !target.coordinator
                && project.workspaces.iter().any(|w| has(w, &target))
                && target.status != Status::Moved
                && !linked(db, id).await?,
            NO_TARGET
        );
        stays(Db::last_event_in(db, id).await?.as_ref())?;
        Ok(target)
    }

    async fn claim(&self, db: &mut SqliteConnection, call_id: &str) -> Result<()> {
        let claim = sqlx::query(
            "INSERT INTO project_calls (run_id, call_id) VALUES (?, ?) ON CONFLICT DO NOTHING",
        )
        .bind(&self.run.id)
        .bind(call_id)
        .execute(db)
        .await?;
        ensure!(
            claim.rows_affected() == 1,
            "This request was already handled. Check the project before trying again."
        );
        Ok(())
    }

    async fn message(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        project: &Project,
        run: &str,
        prompt: &str,
    ) -> Result<Option<Run>> {
        let target = self.target(tx, project, run).await?;
        ensure!(
            target.asks.is_none() && target.status != Status::Asking,
            "This run needs the user’s answer first."
        );
        if target.status != Status::Running {
            self.service.room(tx, project, Some(run)).await?;
            sqlx::query("UPDATE runs SET worker_for = ? WHERE id = ?")
                .bind(&project.id)
                .bind(run)
                .execute(&mut **tx)
                .await?;
        }
        let message = Message::from(prompt).checked()?;
        Db::add_input_in(tx, run, &message.delegated(), &[]).await
    }

    fn sent(&self, run: &str, started: Option<Run>) {
        match started {
            Some(run) => self.service.launch(&run, CancellationToken::new()),
            None => self.service.0.wrote(run),
        }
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
        self.claim(&mut tx, call_id).await?;

        match action {
            Action::Remember { text } => {
                project.notes.remember(text, &self.run.id)?;
                let id = project_id(&mut tx, &key(folder)?).await?;
                write(&mut tx, &id, project.version, &project.notes).await?;
                tx.commit().await?;
                service.0.changed(&self.run.id);
                Ok("Saved the decision in this project.".into())
            }
            Action::Message { run, prompt } => {
                let started = self.message(&mut tx, &project, run, prompt).await?;
                tx.commit().await?;
                self.sent(run, started);
                Ok(format!("Sent the message to run {run}."))
            }
            Action::Stop { run } => {
                self.target(&mut tx, &project, run).await?;
                // Consume the approval *before* a non-transactional effect. A
                // crash must not stop a later turn or start another worker.
                tx.commit().await?;
                service.cancel_run(run).await?;
                Ok(format!("Asked run {run} to stop."))
            }
            Action::Start { prompt, workspace } => {
                // The folder as it is saved, not as the model wrote it.
                let target = project.destination(workspace.as_deref())?.location.clone();
                service.room(&mut tx, &project, None).await?;
                tx.commit().await?;
                let run = self
                    .start_worker(Path::new(&target), workspace.clone(), prompt, None)
                    .await?;
                Ok(format!("Started run {} in a fresh copy of HEAD.", run.id))
            }
        }
    }

    /// In a copy of `folder`, which the user approved as `workspace`. None if
    /// they were asked about none, as the project had only one.
    async fn start_worker(
        &self,
        folder: &Path,
        workspace: Option<String>,
        prompt: &str,
        review: Option<review::Verified>,
    ) -> Result<Run> {
        let prompt = checked(Some(folder), prompt.into())?;
        let caller = self.clone();
        let approved = workspace;
        self.service
            .run_in_copy(
                folder,
                Source::Committed("HEAD".into()),
                |_| {},
                move |service, workspace, copy| async move {
                    let mut tx = service.0.db.pool().begin_with("BEGIN IMMEDIATE").await?;
                    let project = caller.active(&mut tx, true).await?;
                    // The project can have changed while Git made the copy.
                    let target = project.destination(approved.as_deref())?;
                    ensure!(
                        Path::new(&copy.folder) == Path::new(&target.location),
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
                    if let Some(verified) = review {
                        verified.start(&caller, &mut tx, &new.id).await?;
                    }
                    let run = Db::create_with_input(&mut tx, new, prompt.delegated()).await?;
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
