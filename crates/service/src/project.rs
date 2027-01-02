//! A run finds its project by the folder the user chose, even in a copy, or by
//! the one it was started for if it has no folder. A project can have several
//! folders, and a folder is in one project at most. Check every proposal
//! against the saved conversation, never the model's account of an approval.

mod report;
mod review;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use runner_core::event::Event;
use runner_core::mcp::Allowed;
use runner_core::picture::Message;
use runner_core::project::{
    Action, Listing, MAX_WORKERS, MAX_WORKSPACES, Notes, OTHER_SERVERS, Organize, Project, Start,
    Workspace, approved, images,
};
use runner_core::setup::Setup;
use sqlx::{Sqlite, SqliteConnection, SqlitePool, Transaction};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::db::{self, Db, NewRun, now};
use crate::setup::RunSetup;
use crate::worktree::Source;
use crate::{Run, Service, Status, Worktree, checked, lock, stays};

const NO_PROJECT: &str = "This run is in no project.";
const GONE: &str = "There is no such project.";
const NO_TARGET: &str =
    "Choose another run in this project. One in a Slack channel takes messages only there.";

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

pub(crate) fn has(workspace: &Workspace, run: &Run) -> bool {
    run.folder() == Some(Path::new(&workspace.location))
}

/// Whether `run` is one of `project`, its conversation included.
fn belongs(project: &Project, run: &Run) -> bool {
    let id = project.id.as_ref();
    id.is_some_and(|id| is_in(run, id, &project.workspaces))
}

/// The same of the project `id` with these `workspaces`.
pub(crate) fn is_in(run: &Run, id: &str, workspaces: &[Workspace]) -> bool {
    match &run.project {
        Some(of) => of == id,
        None => workspaces.iter().any(|w| has(w, run)),
    }
}

async fn find(db: &mut SqliteConnection, id: &str) -> Result<Run> {
    Db::run_in(db, id).await?.context("There is no such run.")
}

/// Whether what `run` says can be read in a Slack other than the project's
/// own, by people it isn't about.
async fn elsewhere(db: &mut SqliteConnection, run: &str, project: Option<&str>) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM slack_runs WHERE run_id = ? AND installation NOT IN
            (SELECT installation FROM slack_connections WHERE project = ?))",
    )
    .bind(run)
    .bind(project)
    .fetch_one(db)
    .await?)
}

/// The saved project `run` is in: the one it was started for, or that of its
/// folder.
pub(crate) async fn of(db: &mut SqliteConnection, run: &Run) -> Result<Option<String>> {
    match (&run.project, run.folder()) {
        (Some(id), _) => Ok(Some(id.clone())),
        (None, Some(folder)) => owner(db, &key(folder)?).await,
        (None, None) => Ok(None),
    }
}

/// The project `run` is in. That of a folder is empty until it is saved.
async fn read(db: &mut SqliteConnection, run: &Run) -> Result<Project> {
    match of(db, run).await? {
        Some(id) => by_id(db, &id).await,
        None => {
            ensure!(run.folder().is_some(), NO_PROJECT);
            Ok(Project::default())
        }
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

/// Its name, version, notes, whether it is archived, its servers and its
/// conversation.
type Row = (String, i64, String, bool, Option<String>, Option<String>);

pub(crate) async fn by_id(db: &mut SqliteConnection, id: &str) -> Result<Project> {
    let row: Option<Row> = sqlx::query_as(
        "SELECT p.name, p.version, p.notes, p.archived, p.servers, r.id FROM projects p
            LEFT JOIN runs r ON r.coordinates = p.id WHERE p.id = ?",
    )
    .bind(id)
    .fetch_optional(&mut *db)
    .await?;
    let (name, version, notes, archived, servers, coordinator) = row.context(GONE)?;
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
        archived,
        servers: read_servers(servers)?,
    })
}

fn read_servers(kept: Option<String>) -> Result<Allowed> {
    let names = kept.map(|names| serde_json::from_str(&names)).transpose()?;
    Ok(Allowed(names))
}

async fn keep_servers(db: &mut SqliteConnection, id: &str, servers: &Allowed) -> Result<()> {
    let names = servers.0.as_ref().map(serde_json::to_string).transpose()?;
    sqlx::query("UPDATE projects SET servers = ? WHERE id = ?")
        .bind(names)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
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

/// The project of `run`, saved now if it isn't yet.
async fn saved(tx: &mut Transaction<'_, Sqlite>, run: &Run) -> Result<String> {
    match of(tx, run).await? {
        Some(id) => Ok(id),
        None => project_id(tx, &key(run.folder().context(NO_PROJECT)?)?).await,
    }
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
    if added.rows_affected() == 0 {
        let other = owner(tx, folder).await?.context(GONE)?;
        let name = by_id(tx, &other).await?.title();
        bail!("“{folder}” already belongs to the project “{name}”.");
    }
    Ok(())
}

/// Whether the project can take this many more folders.
fn extends(project: &Project, count: usize) -> Result<()> {
    ensure!(
        project.workspaces.len() + count <= MAX_WORKSPACES,
        "A project can have up to {MAX_WORKSPACES} workspaces."
    );
    // Several are told apart by their paths, and one from before may have a
    // path the agent must not see.
    ensure!(
        project.workspaces.iter().all(|w| w.check().is_ok()),
        "The path of a folder in this project can’t be shown to the agent, so this project can’t have more folders."
    );
    Ok(())
}

/// Whether `folder` is in the project `id`, which gets it now unless another
/// has it.
pub(crate) async fn adopt(
    tx: &mut Transaction<'_, Sqlite>,
    id: &str,
    folder: &str,
) -> Result<bool> {
    if let Some(owner) = owner(tx, folder).await? {
        return Ok(owner == id);
    }
    extends(&by_id(tx, id).await?, 1)?;
    local(&here(folder.into()))?;
    attach(tx, id, folder).await?;
    Ok(true)
}

/// What the run `id` is called, if it is one of the project of `own` and the
/// conversation may know of it.
pub(crate) async fn title_of(pool: &SqlitePool, own: &str, id: &str) -> Result<Option<String>> {
    let mut tx = pool.begin().await?;
    let own = find(&mut tx, own).await?;
    let (Some(project), Some(run)) = (of(&mut tx, &own).await?, Db::run_in(&mut tx, id).await?)
    else {
        return Ok(None);
    };
    let known = of(&mut tx, &run).await?.as_ref() == Some(&project)
        && !elsewhere(&mut tx, id, Some(&project)).await?;
    Ok(known.then_some(run.title))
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

/// Whether only its conversation is in `project`, which goes with it.
async fn unused(db: &mut SqliteConnection, project: &Project) -> Result<()> {
    let runs = Db::runs_in(db).await?;
    ensure!(
        !runs.iter().any(|r| !r.coordinator && belongs(project, r)),
        api::project::has_runs()
    );
    let slack: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM slack_connections WHERE project = ? AND installation <> '')",
    )
    .bind(&project.id)
    .fetch_one(db)
    .await?;
    ensure!(!slack, api::project::has_slack());
    Ok(())
}

/// Save `new` as the conversation of the project `id`, which can have one.
pub(crate) async fn coordinate(
    tx: &mut Transaction<'_, Sqlite>,
    id: &str,
    new: NewRun<'_>,
) -> Result<Run> {
    let title = by_id(tx, id).await?.title();
    let new = NewRun {
        project: Some(id),
        ..new
    };
    let mut run = Db::create_in(tx, new).await?;
    run.coordinator = true;
    run.title = title;
    let set = sqlx::query("UPDATE OR IGNORE runs SET coordinates = ?, title = ? WHERE id = ?")
        .bind(id)
        .bind(&run.title)
        .bind(&run.id)
        .execute(&mut **tx)
        .await?;
    ensure!(
        set.rows_affected() == 1,
        "This project already has a conversation. Open it to continue."
    );
    Ok(run)
}

impl Service {
    /// Every saved project, the oldest first, without its private notes.
    pub async fn projects(&self) -> Result<Vec<Listing>> {
        let mut tx = self.0.db.pool().begin().await?;
        let projects: Vec<(String, String, bool)> =
            sqlx::query_as("SELECT id, name, archived FROM projects ORDER BY id")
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
        let listing = |(id, name, archived): (String, String, bool)| Listing {
            workspaces: workspaces.remove(&id).unwrap_or_default(),
            id,
            name,
            archived,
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

    /// Add the selected folders together. A folder with runs can't be detached
    /// to undo a partial addition, so keep the whole selection in one write.
    pub async fn attach_folders(&self, id: &str, workspaces: &[Workspace]) -> Result<Project> {
        ensure!(!workspaces.is_empty(), "Choose at least one folder.");
        // Check the disk before taking the writer lock. Keep picker order.
        let mut folders = Vec::new();
        for workspace in workspaces {
            let folder = self
                .original(workspace)
                .with_context(|| format!("Couldn’t add “{}”", workspace.location))?;
            if !folders.contains(&folder) {
                folders.push(folder);
            }
        }
        if let Some(background) = &self.0.background {
            background.check_workspaces().await?;
        }
        let mut tx = self.0.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let before = by_id(&mut tx, id).await?;
        folders.retain(|folder| !before.workspaces.iter().any(|w| w.location == *folder));
        ensure!(
            !folders.is_empty(),
            "This project already has the selected folders."
        );
        extends(&before, folders.len())?;
        for folder in folders {
            attach(&mut tx, id, &folder).await?;
        }
        self.finish_project(tx, id, Some(before)).await
    }

    /// Change a project's name or folders, archive it or delete it. Only its
    /// notes have a version, so this never gets in the way of someone who is
    /// editing them. Returns it as it is now, or as it was if it is gone.
    pub async fn organize_project(&self, change: &Organize) -> Result<Project> {
        change.check()?;
        if let Organize::Delete { id } = change {
            return self.delete_project(id).await;
        }
        if let Organize::Attach { id, workspace } = change {
            return self
                .attach_folders(id, std::slice::from_ref(workspace))
                .await;
        }
        // Look at the disk before anyone has to wait for the database.
        let folder = match change {
            Organize::Create {
                workspace: Some(workspace),
                ..
            } => self.original(workspace)?,
            // This one can be gone from the disk.
            Organize::Detach { workspace, .. } => local(workspace)?,
            _ => String::new(),
        };
        // An older one would go on as if nothing had changed.
        if let Some(background) = &self.0.background
            && matches!(
                change,
                Organize::Servers { .. } | Organize::Archive { archived: true, .. }
            )
        {
            background.check_projects().await?;
        }
        let mut tx = self.0.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let before = match change {
            Organize::Create { .. } => None,
            Organize::Rename { id, .. }
            | Organize::Attach { id, .. }
            | Organize::Detach { id, .. }
            | Organize::Archive { id, .. }
            | Organize::Servers { id, .. }
            | Organize::Delete { id } => Some(by_id(&mut tx, id).await?),
        };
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
            Organize::Archive { id, archived } => {
                sqlx::query("UPDATE projects SET archived = ? WHERE id = ?")
                    .bind(archived)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                id.clone()
            }
            Organize::Servers { id, servers, was } => {
                let now = before.as_ref().map(|before| &before.servers);
                ensure!(now == Some(was), OTHER_SERVERS);
                keep_servers(&mut tx, id, servers).await?;
                id.clone()
            }
            Organize::Detach { id, .. } => {
                ensure!(
                    owner(&mut tx, &folder).await?.as_ref() == Some(id),
                    "This folder isn’t in this project."
                );
                // Its runs have read this project's notes, and the project
                // their reports. None of it may come along to another one.
                // The conversation is the project's, wherever it began.
                let workspace = here(folder);
                let runs = Db::runs_in(&mut tx).await?;
                ensure!(
                    !runs.iter().any(|r| !r.coordinator && has(&workspace, r)),
                    "This folder has runs in this project. Delete them before you remove it."
                );
                sqlx::query("DELETE FROM project_folders WHERE folder = ?")
                    .bind(&workspace.location)
                    .execute(&mut *tx)
                    .await?;
                id.clone()
            }
            Organize::Attach { .. } | Organize::Delete { .. } => unreachable!("done above"),
        };
        self.finish_project(tx, &id, before).await
    }

    async fn finish_project(
        &self,
        mut tx: Transaction<'_, Sqlite>,
        id: &str,
        before: Option<Project>,
    ) -> Result<Project> {
        let project = by_id(&mut tx, id).await?;
        // The conversation goes by the project's name, unless the user gave it
        // one of its own.
        let was = before.map(|before| before.title());
        if was.as_ref().is_some_and(|was| *was != project.title()) {
            sqlx::query("UPDATE runs SET title = ? WHERE coordinates = ? AND title = ?")
                .bind(project.title())
                .bind(id)
                .bind(was)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        self.0.changed(id);
        Ok(project)
    }

    async fn delete_project(&self, id: &str) -> Result<Project> {
        let mut tx = self.0.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let project = by_id(&mut tx, id).await?;
        unused(&mut tx, &project).await?;
        for of_project in [
            "UPDATE runs SET coordinates = NULL, project = NULL WHERE coordinates = ?",
            "UPDATE runs SET worker_for = NULL WHERE worker_for = ?",
            "DELETE FROM slack_connections WHERE project = ?",
            "DELETE FROM automations WHERE json_extract(spec, '$.target.project') = ?",
            "DELETE FROM project_folders WHERE project = ?",
            "DELETE FROM projects WHERE id = ?",
        ] {
            sqlx::query(of_project).bind(id).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        self.0.changed(id);
        // It can take a while to stop, and is no longer the project's.
        if let Some(conversation) = &project.coordinator {
            self.delete_run(conversation, true).await?;
        }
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

    /// The project of `run` and the runs it may look back in, itself left
    /// out: those of its own folder, those without one too if it has none
    /// or, for the conversation, all of the project's. Both as of the same
    /// moment, so no run is judged by an older project.
    pub(crate) async fn look_back(&self, run: &Run) -> Result<(Project, Vec<Run>)> {
        let mut tx = self.0.db.pool().begin().await?;
        let project = read(&mut tx, run).await?;
        let mut runs = Db::for_look_back_in(&mut tx, project.id.as_deref()).await?;
        tx.commit().await?;
        runs.retain(|other| {
            // The conversation can quote reports from other folders, also
            // from ones that are no longer in the project.
            let sees = match run.folder() {
                _ if other.coordinator => false,
                _ if run.coordinator => belongs(&project, other),
                Some(folder) => other.folder() == Some(folder),
                None => other.plain && belongs(&project, other),
            };
            sees && other.id != run.id
        });
        Ok((project, runs))
    }

    /// The context this run shares with the others of its project.
    pub async fn project(&self, run: &str) -> Result<Project> {
        let mut tx = self.0.db.pool().begin().await?;
        let run = find(&mut tx, run).await?;
        let project = read(&mut tx, &run).await?;
        tx.commit().await?;
        Ok(project)
    }

    /// Replace just the notes, unless another edit or decision got there first.
    pub async fn save_project(&self, run: &str, version: i64, notes: &Notes) -> Result<Project> {
        let mut tx = self.0.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let found = find(&mut tx, run).await?;
        let id = saved(&mut tx, &found).await?;
        let project = write(&mut tx, &id, version, notes).await?;
        tx.commit().await?;
        self.0.changed(run);
        Ok(project)
    }

    /// Which of the user's servers `run` may use: those that its project does.
    pub(crate) async fn allowed_servers(&self, run: &Run) -> Result<Allowed> {
        let mut db = self.0.db.pool().acquire().await?;
        let Some(id) = of(&mut db, run).await? else {
            return Ok(Allowed::default());
        };
        let servers = sqlx::query_scalar("SELECT servers FROM projects WHERE id = ?");
        read_servers(servers.bind(id).fetch_one(&mut *db).await?)
    }

    /// The user wants the server `name` in `run`, so its project uses it too.
    pub(crate) async fn allow_server(&self, run: &Run, name: &str) -> Result<()> {
        let mut tx = self.0.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let Some(id) = of(&mut tx, run).await? else {
            return Ok(());
        };
        let mut servers = by_id(&mut tx, &id).await?.servers;
        if servers.add(name) {
            keep_servers(&mut tx, &id, &servers).await?;
            tx.commit().await?;
            self.0.changed(&id);
        }
        Ok(())
    }

    /// Start the conversation of the project of `folder`, which this saves if
    /// it is the first there is of it.
    pub async fn create_coordinator(
        &self,
        folder: &Path,
        model: &str,
        prompt: impl Into<Message>,
    ) -> Result<Run> {
        let prompt = checked(Some(folder), prompt.into())?;
        let folder = key(folder)?;
        self.converse(async |tx| project_id(tx, &folder).await, model, prompt)
            .await
    }

    /// Start the conversation of `project`, which may have no folder.
    pub async fn create_project_coordinator(
        &self,
        project: &str,
        model: &str,
        prompt: impl Into<Message>,
    ) -> Result<Run> {
        let prompt = checked(None, prompt.into())?;
        self.converse(async |_| Ok(project.to_owned()), model, prompt)
            .await
    }

    /// It has no tools for files, so it is in no folder of the project's, and
    /// each of those can leave.
    async fn converse(
        &self,
        project: impl AsyncFnOnce(&mut Transaction<'_, Sqlite>) -> Result<String>,
        model: &str,
        prompt: Message,
    ) -> Result<Run> {
        let model = model.trim();
        ensure!(!model.is_empty(), "choose a model");
        if let Some(background) = &self.0.background {
            background.check_projects().await?;
        }
        let effort = self.effort_for(model);
        self.run_without_folder(async |workspace| {
            let mut tx = self.0.db.pool().begin_with("BEGIN IMMEDIATE").await?;
            let id = project(&mut tx).await?;
            let new = NewRun {
                id: Uuid::now_v7().to_string(),
                workspace: &workspace,
                worktree: None,
                plain: true,
                model,
                effort: effort.as_deref(),
                prompt: &prompt,
                background: String::new(),
                project: None,
            };
            let run = coordinate(&mut tx, &id, new).await?;
            tx.commit().await?;
            Ok(run)
        })
        .await
    }

    pub(crate) async fn run_project(&self, run: &Run) -> Result<Option<Project>> {
        let mut tx = self.0.db.pool().begin().await?;
        let id = of(&mut tx, run).await?;
        if (id.is_none() && run.plain) || elsewhere(&mut tx, &run.id, id.as_deref()).await? {
            return Ok(None);
        }
        let mut project = read(&mut tx, run).await?;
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
        let context = self.context.as_ref().context(NO_PROJECT)?;
        let project = read(db, &now).await?;
        ensure!(
            self.run.folder() == now.folder()
                && self.run.project == now.project
                && !elsewhere(db, id, project.id.as_deref()).await?,
            "This run can’t change the project."
        );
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
        // Everyone in a channel sees what a run there says, which may be about
        // the notes the conversation knows.
        let shared: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM slack_runs WHERE run_id = ? AND channel NOT LIKE 'D%')",
        )
        .bind(id)
        .fetch_one(&mut *db)
        .await?;
        ensure!(
            id != self.run.id
                && !target.coordinator
                && belongs(project, &target)
                && target.status != Status::Moved
                && !shared
                && !elsewhere(db, id, project.id.as_deref()).await?,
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

    /// `text` for another run, with the images the user last sent here if they
    /// are to go along.
    async fn task(
        &self,
        db: &mut SqliteConnection,
        text: &str,
        with_images: bool,
        events: &[Event],
    ) -> Result<Message> {
        let images = match with_images {
            true => Db::pictures_in(db, &self.run.id, &images(events)).await?,
            false => Vec::new(),
        };
        let text = text.into();
        Message { text, images }.checked()
    }

    /// Give the run `id` more to do. Returns it, and again if no agent worked
    /// on it, for the caller to start one.
    async fn message(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        project: &Project,
        id: &str,
        message: &Message,
    ) -> Result<(Run, Option<Run>)> {
        let target = self.target(tx, project, id).await?;
        ensure!(
            target.asks.is_none() && target.status != Status::Asking,
            "This run needs the user’s answer first."
        );
        if target.status != Status::Running {
            self.service.room(tx, project, Some(id)).await?;
            sqlx::query("UPDATE runs SET worker_for = ? WHERE id = ?")
                .bind(&project.id)
                .bind(id)
                .execute(&mut **tx)
                .await?;
        }
        let started = Db::add_input_in(tx, id, &message.delegated(), &message.images).await?;
        Ok((target, started))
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
        let mut project = self
            .active(&mut tx, !matches!(action, Action::Remember { .. }))
            .await?;
        let events = Db::timed_events_in(&mut tx, &self.run.id, 0).await?;
        let events: Vec<_> = events.into_iter().map(|(_, event, _)| event).collect();
        // Asked again, it is about the notes as they are now.
        *lock(&self.notes) = project.notes.clone();
        ensure!(
            approved(
                &events,
                call_id,
                action,
                &project.notes,
                &project.workspaces
            ),
            action.unapproved()
        );
        self.claim(&mut tx, call_id).await?;

        match action {
            Action::Remember { .. } | Action::Forget { .. } | Action::Brief { .. } => {
                project.notes.apply(action, &self.run.id, now())?;
                let id = saved(&mut tx, &self.run).await?;
                write(&mut tx, &id, project.version, &project.notes).await?;
                tx.commit().await?;
                *lock(&self.notes) = project.notes;
                service.0.changed(&self.run.id);
                Ok(action.reply("", ""))
            }
            Action::Message {
                run,
                prompt,
                images,
            } => {
                let message = self.task(&mut tx, prompt, *images, &events).await?;
                let (target, started) = self.message(&mut tx, &project, run, &message).await?;
                tx.commit().await?;
                self.sent(run, started);
                Ok(action.reply(run, &target.title))
            }
            Action::Stop { run } => {
                let target = self.target(&mut tx, &project, run).await?;
                // Consume the approval *before* a non-transactional effect. A
                // crash must not stop a later turn or start another worker.
                tx.commit().await?;
                service.cancel_run(run).await?;
                Ok(action.reply(run, &target.title))
            }
            Action::Start(start) => {
                service.room(&mut tx, &project, None).await?;
                let message = self
                    .task(&mut tx, &start.prompt, start.images, &events)
                    .await?;
                tx.commit().await?;
                let run = self.start_worker(&project, start, message, None).await?;
                Ok(action.reply(&run.id, &run.title))
            }
        }
    }

    /// In a copy of the folder that `start` names among those of `project`, or
    /// in an empty one of its own.
    async fn start_worker(
        &self,
        project: &Project,
        start: &Start,
        prompt: Message,
        review: Option<review::Verified>,
    ) -> Result<Run> {
        // The folder as it is saved, not as the model wrote it.
        let folder = project.destination(start.workspace.as_deref())?;
        let folder = folder.map(|workspace| PathBuf::from(&workspace.location));
        let prompt = checked(folder.as_deref(), prompt)?;
        let (caller, start) = (self.clone(), start.clone());
        let create = move |service: Service, workspace: String, copy: Option<Worktree>| async move {
            let mut tx = service.0.db.pool().begin_with("BEGIN IMMEDIATE").await?;
            let project = caller.active(&mut tx, true).await?;
            // The project can have changed while Git made the copy.
            let target = project.destination(start.workspace.as_deref())?;
            ensure!(
                copy.as_ref().map(|copy| Path::new(&copy.folder))
                    == target.map(|target| Path::new(&target.location)),
                "The project folder changed."
            );
            service.room(&mut tx, &project, None).await?;
            let own = &caller.run;
            let choice = start.choice(&own.model, own.effort.as_deref());
            let new = NewRun {
                id: Uuid::now_v7().to_string(),
                workspace: &workspace,
                worktree: copy.as_ref(),
                plain: copy.is_none(),
                model: &choice.model,
                effort: choice.effort.as_deref(),
                prompt: &prompt,
                background: String::new(),
                project: project.id.as_deref().filter(|_| copy.is_none()),
            };
            let title = db::title(&start.title.clone().unwrap_or_else(|| prompt.title()));
            if let Some(verified) = review {
                let reply = Action::Start(start).reply(&new.id, &title);
                verified.start(&caller, &mut tx, reply).await?;
            }
            let mut run = Db::create_with_input(&mut tx, new, prompt.delegated()).await?;
            sqlx::query("UPDATE runs SET worker_for = ?, title = ? WHERE id = ?")
                .bind(project.id)
                .bind(&title)
                .bind(&run.id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            run.title = title;
            Ok(run)
        };
        let service = self.service.clone();
        let Some(folder) = folder else {
            // As with a copy, it is made or cleared up even if this turn is
            // stopped meanwhile.
            let made = async move {
                let create = |workspace| create(service.clone(), workspace, None);
                service.run_without_folder(create).await
            };
            return self.service.0.tasks.spawn(made).await?;
        };
        let head = Source::Committed("HEAD".into());
        let create = |service, workspace, copy| create(service, workspace, Some(copy));
        service.run_in_copy(&folder, head, |_| {}, create).await
    }
}
