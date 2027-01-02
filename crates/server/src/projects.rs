//! A run without a repository names its project, and any other is in that of
//! its repository. Edits lock the project too. The one conversation's run lock
//! serializes worker starts.
//!
//! Locks are taken on the automations that write to the conversation first, then
//! on runs, the conversation before those it directs or hears of, then on
//! repositories, then on the project. Whoever acts on which project a repository
//! is in keeps it there until its transaction ends. So a removal, which takes
//! that lock for itself before it looks for runs, misses none that read the
//! notes or that work for it.

mod report;
mod review;
#[cfg(all(test, test_database, feature = "testing"))]
mod tests;

pub(crate) use report::reports;
pub(crate) use review::review;

use std::collections::HashMap;

use api::{Code, Error, Message, NewRun, Result, Run, Runner, Status, project, repository};
use runner_core::event::Event;
use runner_core::mcp::Allowed;
use runner_core::project::{Action, Listing, Organize, Project, Workspace, changes};
use sqlx::PgPool;
use uuid::Uuid;

use crate::runs::{self, Origin, State, Tx};
use crate::{automations, db, run_id};

pub(crate) fn project_id(id: &str) -> Result<Uuid> {
    Uuid::parse_str(id).map_err(|_| project::gone())
}

/// The project `run` is in: the one it was started for, or that of its
/// repository. It is in it until `tx` ends.
pub(crate) async fn of(tx: &mut Tx, run: &Run) -> Result<Option<Uuid>> {
    match &run.project {
        Some(id) => project_id(id).map(Some),
        None if run.repo.is_empty() => Ok(None),
        None => owner(tx, &repository(&run.repo)).await,
    }
}

/// Whether what the run says can be read in a Slack other than the project's
/// own, by people it isn't about.
async fn elsewhere(tx: &mut Tx, id: Uuid, project: Option<Uuid>) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM slack_runs WHERE run_id = $1 AND (project = $2) IS NOT TRUE)",
    )
    .bind(id)
    .bind(project)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)
}

/// The project of the repository, which stays in it until `tx` ends.
async fn owner(tx: &mut Tx, repo: &str) -> Result<Option<Uuid>> {
    sqlx::query_scalar("SELECT project FROM project_repositories WHERE repo = $1 FOR SHARE")
        .bind(repo)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db)
}

/// Whether the repository was in no project yet.
async fn attach(tx: &mut Tx, project: Uuid, workspace: &Workspace) -> Result<bool> {
    let made = sqlx::query(
        "INSERT INTO project_repositories (repo, project, location, branch) \
         VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
    )
    .bind(repository(&workspace.location))
    .bind(project)
    .bind(&workspace.location)
    .bind(&workspace.branch)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(made.rows_affected() == 1)
}

/// Add the repository to the project, unless one has it already.
pub(crate) async fn adopt(tx: &mut Tx, id: Uuid, workspace: &Workspace) -> Result<()> {
    if owner(tx, &repository(&workspace.location)).await?.is_some() {
        return Ok(());
    }
    settle(tx, id).await?;
    workspace.check().map_err(project::invalid)?;
    project::extends(&lock(tx, id).await?)?;
    attach(tx, id, workspace).await.map(drop)
}

/// Save where the repositories of a project from before 0046 work. Its next
/// conversation may be in another one, and then no longer tells.
async fn settle(tx: &mut Tx, id: Uuid) -> Result<()> {
    for (_, one) in members(tx, Some(id)).await? {
        sqlx::query(
            "UPDATE project_repositories SET location = $2, branch = $3 \
             WHERE repo = $1 AND location IS NULL",
        )
        .bind(repository(&one.location))
        .bind(&one.location)
        .bind(&one.branch)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    }
    Ok(())
}

async fn add(tx: &mut Tx, id: Uuid, name: &str) -> Result<()> {
    sqlx::query("INSERT INTO projects (id, name) VALUES ($1, $2)")
        .bind(id)
        .bind(name)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

/// The project of `run`, saved now if it isn't yet.
async fn saved(tx: &mut Tx, run: &Run) -> Result<Uuid> {
    match &run.project {
        Some(id) => project_id(id),
        None => get_or_create(tx, &run.repo, &run.branch).await,
    }
}

/// Only a write gives a project an identity. The unique repository decides
/// which concurrent creator supplies it, even across server copies.
async fn get_or_create(tx: &mut Tx, repo: &str, branch: &str) -> Result<Uuid> {
    let key = project::key(repo)?;
    let id = Uuid::now_v7();
    let workspace = Workspace {
        location: repo.into(),
        branch: branch.into(),
    };
    if attach(tx, id, &workspace).await? {
        add(tx, id, "").await?;
        return Ok(id);
    }
    // Gone only if it was removed from its project in this very moment.
    owner(tx, &key).await?.ok_or_else(project::not_member)
}

/// The repositories of one project, or of all, in the order they were added.
async fn members(tx: &mut Tx, project: Option<Uuid>) -> Result<Vec<(Uuid, Workspace)>> {
    let rows: Vec<(Uuid, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT project, repo, location, branch FROM project_repositories \
         WHERE $1::uuid IS NULL OR project = $1 ORDER BY position",
    )
    .bind(project)
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?;
    let mut members = Vec::with_capacity(rows.len());
    for (project, repo, location, branch) in rows {
        let workspace = match (location, branch) {
            (Some(location), Some(branch)) => Workspace { location, branch },
            _ => place(tx, project, repo).await?,
        };
        members.push((project, workspace));
    }
    Ok(members)
}

/// Where a project from before 0046 works: where its conversation does or,
/// without one, the latest run on its repository.
async fn place(tx: &mut Tx, project: Uuid, repo: String) -> Result<Workspace> {
    let runs: Vec<(String, String)> = sqlx::query_as(
        "SELECT repo, branch FROM runs WHERE repo <> '' \
         ORDER BY (coordinates IS NOT DISTINCT FROM $1) DESC, created_at DESC",
    )
    .bind(project)
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?;
    let found = runs.into_iter().find(|(run, _)| repository(run) == repo);
    // Its runs were all deleted. A workspace needs a branch, and the user can
    // remove this one and add it again with another.
    let (location, branch) = found.unwrap_or_else(|| (repo, "main".into()));
    Ok(Workspace { location, branch })
}

/// Its name, version, notes, whether it is archived, its servers and its
/// conversation.
type Row = (String, i64, String, bool, Option<String>, Option<Uuid>);

pub(crate) async fn by_id(tx: &mut Tx, id: Uuid) -> Result<Project> {
    let row: Option<Row> = sqlx::query_as(
        "SELECT p.name, p.version, p.notes, p.archived, p.servers, r.id FROM projects p \
         LEFT JOIN runs r ON r.coordinates = p.id WHERE p.id = $1",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    let (name, version, notes, archived, servers, coordinator) = row.ok_or_else(project::gone)?;
    let members = members(tx, Some(id)).await?;
    Ok(Project {
        id: Some(id.to_string()),
        name,
        workspaces: members.into_iter().map(|(_, one)| one).collect(),
        version,
        notes: serde_json::from_str(&notes).map_err(Error::internal)?,
        coordinator: coordinator.map(|id| id.to_string()),
        archived,
        servers: read_servers(servers)?,
    })
}

fn read_servers(kept: Option<String>) -> Result<Allowed> {
    let names = kept.map(|names| serde_json::from_str(&names)).transpose();
    names.map(Allowed).map_err(Error::internal)
}

async fn keep_servers(tx: &mut Tx, id: Uuid, servers: &Allowed) -> Result<()> {
    let names = servers.0.as_ref().map(serde_json::to_string).transpose();
    sqlx::query("UPDATE projects SET servers = $2 WHERE id = $1")
        .bind(id)
        .bind(names.map_err(Error::internal)?)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

/// Which of the user's servers `run` may use: those that its project does.
pub(crate) async fn allowed(tx: &mut Tx, run: &Run) -> Result<Allowed> {
    let Some(id) = of(tx, run).await? else {
        return Ok(Allowed::default());
    };
    let servers = sqlx::query_scalar("SELECT servers FROM projects WHERE id = $1")
        .bind(id)
        .fetch_one(&mut **tx)
        .await
        .map_err(db)?;
    read_servers(servers)
}

/// The user wants the server `name` in a run of the project, so it uses that
/// too. Returns those it uses now.
pub(crate) async fn allow(tx: &mut Tx, id: Uuid, name: &str) -> Result<Allowed> {
    let mut servers = lock(tx, id).await?.servers;
    if servers.add(name) {
        keep_servers(tx, id, &servers).await?;
    }
    Ok(servers)
}

/// The project `run` is in. That of a repository is empty until it is saved.
async fn read(tx: &mut Tx, run: &Run) -> Result<Project> {
    match of(tx, run).await? {
        Some(id) => by_id(tx, id).await,
        None => {
            project::key(&run.repo)?;
            Ok(Project::default())
        }
    }
}

/// Keep the project from being deleted until `tx` ends.
pub(crate) async fn hold(tx: &mut Tx, id: Uuid) -> Result<()> {
    let found = sqlx::query("SELECT id FROM projects WHERE id = $1 FOR KEY SHARE")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db)?;
    found.map(drop).ok_or_else(project::gone)
}

/// The project, locked until `tx` ends.
async fn lock(tx: &mut Tx, id: Uuid) -> Result<Project> {
    sqlx::query("SELECT id FROM projects WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db)?;
    by_id(tx, id).await
}

/// Change the notes alone. The name and the repositories have no version.
async fn edit(
    tx: &mut Tx,
    id: Uuid,
    change: impl FnOnce(&mut Project) -> Result<()>,
) -> Result<Project> {
    let mut project = lock(tx, id).await?;
    change(&mut project)?;
    sqlx::query("UPDATE projects SET version = $2, notes = $3 WHERE id = $1")
        .bind(id)
        .bind(project.version)
        .bind(serde_json::to_string(&project.notes).map_err(Error::internal)?)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(project)
}

pub(crate) async fn get(pool: &PgPool, id: Uuid) -> Result<Project> {
    let mut tx = runs::begin(pool).await?;
    let state = runs::read(&mut *tx, id).await?;
    let project = read(&mut tx, &state.run).await?;
    runs::commit(tx).await?;
    Ok(project)
}

pub(crate) async fn save(pool: &PgPool, id: Uuid, update: project::Update) -> Result<Project> {
    let mut tx = runs::begin(pool).await?;
    let state = runs::lock(&mut tx, id).await?;
    let id = saved(&mut tx, &state.run).await?;
    let project = edit(&mut tx, id, |project| update.apply(project)).await?;
    runs::commit(tx).await?;
    Ok(project)
}

/// Every project, the oldest first, without its private notes.
pub(crate) async fn list(pool: &PgPool) -> Result<Vec<Listing>> {
    let mut tx = runs::begin(pool).await?;
    let projects: Vec<(Uuid, String, bool)> =
        sqlx::query_as("SELECT id, name, archived FROM projects ORDER BY id")
            .fetch_all(&mut *tx)
            .await
            .map_err(db)?;
    let mut workspaces: HashMap<Uuid, Vec<Workspace>> = HashMap::new();
    for (project, workspace) in members(&mut tx, None).await? {
        workspaces.entry(project).or_default().push(workspace);
    }
    runs::commit(tx).await?;
    let listing = |(id, name, archived): (Uuid, String, bool)| Listing {
        id: id.to_string(),
        name,
        workspaces: workspaces.remove(&id).unwrap_or_default(),
        archived,
    };
    Ok(projects.into_iter().map(listing).collect())
}

pub(crate) async fn get_by_id(pool: &PgPool, id: &str) -> Result<Project> {
    let mut tx = runs::begin(pool).await?;
    let project = by_id(&mut tx, project_id(id)?).await?;
    runs::commit(tx).await?;
    Ok(project)
}

pub(crate) async fn save_by_id(
    pool: &PgPool,
    id: &str,
    update: project::Update,
) -> Result<Project> {
    let mut tx = runs::begin(pool).await?;
    let project = edit(&mut tx, project_id(id)?, |project| update.apply(project)).await?;
    runs::commit(tx).await?;
    Ok(project)
}

/// Change a project's name or repositories, archive it or delete it. Returns
/// it as it is now, or as it was if it is gone.
pub(crate) async fn organize(pool: &PgPool, change: Organize) -> Result<Project> {
    let mut tx = runs::begin(pool).await?;
    let change = project::organized(change)?;
    // The conversation goes by the project's name, unless the user gave it one
    // of its own.
    let named = match &change {
        Organize::Create { .. } => None,
        Organize::Delete { id } => {
            let project = delete(&mut tx, project_id(id)?).await?;
            runs::commit(tx).await?;
            return Ok(project);
        }
        Organize::Rename { id, .. }
        | Organize::Attach { id, .. }
        | Organize::Detach { id, .. }
        | Organize::Archive { id, .. }
        | Organize::Servers { id, .. } => {
            let id = project_id(id)?;
            let lead = runs::lock_lead(&mut tx, id).await?;
            let called = project::conversation(&by_id(&mut tx, id).await?);
            lead.filter(|lead| lead.run.title == called)
        }
    };
    let id = match change {
        Organize::Create { name, workspace } => {
            let id = Uuid::now_v7();
            add(&mut tx, id, &name).await?;
            if let Some(workspace) = workspace
                && !attach(&mut tx, id, &workspace).await?
            {
                return Err(project::taken());
            }
            id
        }
        Organize::Rename { id, name } => {
            let id = project_id(&id)?;
            sqlx::query("UPDATE projects SET name = $2 WHERE id = $1")
                .bind(id)
                .bind(name)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
            id
        }
        Organize::Archive { id, archived } => {
            let id = project_id(&id)?;
            sqlx::query("UPDATE projects SET archived = $2 WHERE id = $1")
                .bind(id)
                .bind(archived)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
            id
        }
        Organize::Servers { id, servers, was } => {
            let id = project_id(&id)?;
            if lock(&mut tx, id).await?.servers != was {
                return Err(project::other_servers());
            }
            keep_servers(&mut tx, id, &servers).await?;
            id
        }
        Organize::Attach { id, workspace } => {
            let id = project_id(&id)?;
            settle(&mut tx, id).await?;
            project::extends(&lock(&mut tx, id).await?)?;
            if !attach(&mut tx, id, &workspace).await? {
                return Err(project::taken());
            }
            id
        }
        Organize::Detach { id, workspace } => {
            let id = project_id(&id)?;
            detach(&mut tx, id, &repository(&workspace.location)).await?;
            id
        }
        Organize::Delete { .. } => unreachable!("done by itself"),
    };
    let project = by_id(&mut tx, id).await?;
    let title = project::conversation(&project);
    if let Some(lead) = named.filter(|lead| lead.run.title != title) {
        sqlx::query("UPDATE runs SET title = $2 WHERE id = $1")
            .bind(lead.id)
            .bind(title)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        runs::notify(&mut tx, "run", lead.id).await?;
    }
    // Its own Slack goes by what it is now.
    sqlx::query(
        "SELECT pg_notify('grateful', 'slack') FROM slack_connections \
         WHERE project = $1 AND sealed IS NOT NULL",
    )
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    runs::commit(tx).await?;
    Ok(project)
}

/// Delete the project with its conversation, unless it has other runs.
async fn delete(tx: &mut Tx, id: Uuid) -> Result<Project> {
    automations::of_project(tx, id).await?;
    let lead = runs::lock_lead(tx, id).await?;
    let project = by_id(tx, id).await?;
    if let Some(lead) = &lead {
        runs::delete_in(tx, lead).await?;
    }
    // Nobody can start one from here on.
    let members: Vec<String> = sqlx::query_scalar(
        "SELECT repo FROM project_repositories WHERE project = $1 ORDER BY repo FOR UPDATE",
    )
    .bind(id)
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?;
    // Except in a repository that was added while this waited.
    let now = lock(tx, id).await?.workspaces;
    if now.len() != members.len() {
        return Err(project::just_changed());
    }
    let runs: Vec<(String, Option<Uuid>)> =
        sqlx::query_as("SELECT DISTINCT repo, COALESCE(coordinates, project) FROM runs")
            .fetch_all(&mut **tx)
            .await
            .map_err(db)?;
    let belongs = |(repo, of): &(String, Option<Uuid>)| match of {
        Some(of) => *of == id,
        None => !repo.is_empty() && members.contains(&repository(repo)),
    };
    if runs.iter().any(belongs) {
        return Err(project::has_runs());
    }
    let slack: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM slack_connections WHERE project = $1 AND sealed IS NOT NULL)",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if slack {
        return Err(project::has_slack());
    }
    // Look again, as one may have been added since.
    let automations = automations::of_project(tx, id).await?;
    sqlx::query("DELETE FROM automations WHERE id = ANY($1)")
        .bind(automations)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    for of_project in [
        "DELETE FROM slack_connections WHERE project = $1",
        // They may work elsewhere by now.
        "UPDATE runs SET worker_for = NULL WHERE worker_for = $1",
        "DELETE FROM project_repositories WHERE project = $1",
        "DELETE FROM projects WHERE id = $1",
    ] {
        let gone = sqlx::query(of_project).bind(id).execute(&mut **tx);
        gone.await.map_err(db)?;
    }
    Ok(project)
}

async fn detach(tx: &mut Tx, id: Uuid, repo: &str) -> Result<()> {
    let member = sqlx::query(
        "SELECT repo FROM project_repositories WHERE repo = $1 AND project = $2 FOR UPDATE",
    )
    .bind(repo)
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    if member.is_none() {
        by_id(tx, id).await?;
        return Err(project::not_member());
    }
    // Only now, as the lock may have waited for one to be saved. The
    // conversation is the project's, wherever it began.
    let used: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT repo FROM runs WHERE coordinates IS NULL")
            .fetch_all(&mut **tx)
            .await
            .map_err(db)?;
    if used.iter().any(|run| repository(run) == repo) {
        return Err(project::in_use());
    }
    sqlx::query("DELETE FROM project_repositories WHERE repo = $1")
        .bind(repo)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

/// Start the conversation of the project `expected`, which the app shows and
/// may have no repository, or that of the project of its repository. That may
/// have left `expected` since, and the conversation must not begin elsewhere.
pub(crate) async fn create(pool: &PgPool, new: NewRun, expected: Option<&str>) -> Result<Run> {
    let expected = expected.map(project_id).transpose()?;
    let mut tx = runs::begin(pool).await?;
    let (id, again) = (run_id(&new.id)?, new.id.clone());
    let project = match expected {
        Some(expected) => {
            by_id(&mut tx, expected).await?;
            if !new.repo.is_empty()
                && owner(&mut tx, &repository(&new.repo)).await? != Some(expected)
            {
                return Err(project::not_member());
            }
            expected
        }
        None => get_or_create(&mut tx, &new.repo, &new.branch).await?,
    };
    if let Some(run) = coordinate(&mut tx, project, new, String::new()).await? {
        runs::commit(tx).await?;
        return Ok(run);
    }
    // Only the same creation sent again. Never adopt an existing run.
    let lead = by_id(&mut tx, project).await?.coordinator;
    if lead.as_ref() != Some(&again) {
        return Err(project::id_taken());
    }
    Ok(runs::read(&mut *tx, id).await?.run)
}

/// Save `new` as the conversation of the project, which can have one. None if
/// there is a run with that id.
pub(crate) async fn coordinate(
    tx: &mut Tx,
    project: Uuid,
    new: NewRun,
    background: String,
) -> Result<Option<Run>> {
    let title = project::conversation(&by_id(tx, project).await?);
    let id = run_id(&new.id)?;
    let new = NewRun {
        project: Some(project.to_string()),
        ..new
    };
    let from = Origin::User { background };
    let (mut run, made) = runs::create_from(tx, new, Some(&title), from).await?;
    if !made {
        return Ok(None);
    }
    run.coordinator = true;
    sqlx::query("UPDATE runs SET coordinates = $2 WHERE id = $1")
        .bind(id)
        .bind(project)
        .execute(&mut **tx)
        .await
        .map_err(|error| match error.as_database_error() {
            Some(failure) if failure.is_unique_violation() => project::exists(),
            _ => db(error),
        })?;
    Ok(Some(run))
}

async fn coordinator(tx: &mut Tx, id: Uuid) -> Result<bool> {
    sqlx::query_scalar("SELECT EXISTS (SELECT FROM runs WHERE id = $1 AND coordinates IS NOT NULL)")
        .bind(id)
        .fetch_one(&mut **tx)
        .await
        .map_err(db)
}

pub(crate) async fn context(tx: &mut Tx, state: &State) -> Result<Option<Project>> {
    let project = of(tx, &state.run).await?;
    if project.is_none() && state.run.repo.is_empty() {
        return Ok(None);
    }
    if elsewhere(tx, state.id, project).await? {
        // An older server might have linked it. Never let a coordinator
        // fall back to the ordinary tools.
        if state.run.coordinator {
            return Err(project::unavailable());
        }
        return Ok(None);
    }
    read(tx, &state.run).await.map(Some)
}

async fn room(tx: &mut Tx, project: Uuid) -> Result<()> {
    // Commands count until their runner goes away, as for automations.
    let active: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM runs WHERE worker_for = $1 AND (status IN ('running', 'asking') \
         OR (waits_until IS DISTINCT FROM 0 AND commands <> '[]'))",
    )
    .bind(project)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    project::room(active as usize)
}

async fn works_for(tx: &mut Tx, run: Uuid, project: Uuid) -> Result<()> {
    sqlx::query("UPDATE runs SET worker_for = $2 WHERE id = $1")
        .bind(run)
        .bind(project)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

/// What the run `id` is called, if it is one of the project of `own` and the
/// conversation may know of it.
pub(crate) async fn title_of(tx: &mut Tx, own: &Run, id: Uuid) -> Result<Option<String>> {
    let Some(project) = of(tx, own).await? else {
        return Ok(None);
    };
    let run = match runs::read(&mut **tx, id).await {
        Err(error) if error.code == Code::NotFound => return Ok(None),
        state => state?.run,
    };
    let known = of(tx, &run).await? == Some(project) && !elsewhere(tx, id, Some(project)).await?;
    Ok(known.then_some(run.title))
}

async fn target(tx: &mut Tx, project: Uuid, own: &Run, run: &str) -> Result<State> {
    let id = run_id(run).map_err(|_| project::unavailable())?;
    // Do not lock two coordinators in opposite orders.
    if coordinator(tx, id).await? {
        return Err(project::unavailable());
    }
    let state = match runs::lock(tx, id).await {
        Err(error) if error.code == Code::NotFound => return Err(project::unavailable()),
        state => state?,
    };
    // Everyone in a channel sees what a run there says, which may be about
    // the notes the conversation knows.
    let shared: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM slack_runs WHERE run_id = $1 AND NOT starts_with(channel, 'D'))",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if shared || elsewhere(tx, id, Some(project)).await? {
        return Err(project::unavailable());
    }
    let member = of(tx, &state.run).await? == Some(project);
    project::target(own, &state.run, member)?;
    Ok(state)
}

/// The run of `runner`, locked, and its project if it is saved.
async fn caller(tx: &mut Tx, runner: &Runner) -> Result<(State, Option<Uuid>)> {
    let id = run_id(&runner.run)?;
    let state = runs::lock(tx, id).await?;
    state.leads(runner)?;
    if state.stop {
        return Err(Error::replaced());
    }
    let project = of(tx, &state.run).await?;
    if (project.is_none() && state.run.repo.is_empty()) || elsewhere(tx, id, project).await? {
        return Err(project::unavailable());
    }
    Ok((state, project))
}

async fn previous(tx: &mut Tx, id: Uuid, call_id: &str) -> Result<Option<String>> {
    sqlx::query_scalar("SELECT reply FROM project_calls WHERE run_id = $1 AND call_id = $2")
        .bind(id)
        .bind(call_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db)
}

async fn history(tx: &mut Tx, id: Uuid) -> Result<Vec<Event>> {
    let events = runs::events_after(tx, id, 0).await?;
    Ok(events.into_iter().map(|(_, event)| event).collect())
}

async fn record(tx: &mut Tx, id: Uuid, call_id: &str, reply: &str) -> Result<()> {
    sqlx::query("INSERT INTO project_calls (run_id, call_id, reply) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(call_id)
        .bind(reply)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

pub(crate) async fn act(pool: &PgPool, runner: &Runner, call: project::Call) -> Result<String> {
    let mut tx = runs::begin(pool).await?;
    let (state, project) = caller(&mut tx, runner).await?;
    let events = history(&mut tx, state.id).await?;
    let done = previous(&mut tx, state.id, &call.call_id).await?;
    let project = match project {
        // Until they are changed, the notes stay as the user saw them.
        Some(id) if call.action.is_memory() => lock(&mut tx, id).await?,
        Some(id) => by_id(&mut tx, id).await?,
        None => Project::default(),
    };
    if done.is_none() || !changes(&events, &call.call_id, &call.action) {
        call.check(&events, state.run.coordinator, &project)?;
    }
    if let Some(reply) = done {
        return Ok(reply);
    }
    let reply = dispatch(&mut tx, &state, &project, &call.action, &events).await?;
    record(&mut tx, state.id, &call.call_id, &reply).await?;
    runs::commit(tx).await?;
    Ok(reply)
}

/// Do `action`, which was allowed in the conversation of `events`, with the
/// `project` as it was then.
async fn dispatch(
    tx: &mut Tx,
    state: &State,
    project: &Project,
    action: &Action,
    events: &[Event],
) -> Result<String> {
    if action.is_memory() {
        let id = saved(tx, &state.run).await?;
        let at: i64 = sqlx::query_scalar("SELECT now_ms()")
            .fetch_one(&mut **tx)
            .await
            .map_err(db)?;
        let change = |project: &mut Project| project::change(project, action, &state.run.id, at);
        edit(tx, id, change).await?;
        return Ok(action.reply("", ""));
    }
    let id = project.id.as_deref().ok_or_else(project::unavailable)?;
    let id = project_id(id)?;
    let mut images = Vec::new();
    for image in project::passed_on(action, events) {
        images.push(runs::image(&mut **tx, state.id, &image.id).await?);
    }
    let images = project::pictures(images)?;
    match action {
        Action::Start(start) => {
            room(tx, id).await?;
            let mut new = project::worker(&state.this_turn(), project, start)?;
            new.images = images;
            // It may have been removed since.
            if !new.repo.is_empty() && owner(tx, &repository(&new.repo)).await? != Some(id) {
                return Err(project::unavailable());
            }
            let name = start.title.as_deref();
            let (worker, made) = runs::create_from(tx, new, name, Origin::Coordinator).await?;
            if !made {
                return Err(project::id_taken());
            }
            works_for(tx, run_id(&worker.id)?, id).await?;
            Ok(action.reply(&worker.id, &worker.title))
        }
        Action::Message { run, prompt, .. } => {
            let target = target(tx, id, &state.run, run).await?;
            if target.run.status != Status::Running {
                if !target.worker || target.run.commands.is_empty() {
                    room(tx, id).await?;
                }
                if !target.worker {
                    works_for(tx, target.id, id).await?;
                }
            }
            let text = prompt.clone();
            let message = Message { text, images };
            let message = message.checked().map_err(project::invalid)?;
            runs::send_locked(tx, &target, message, Origin::Coordinator).await?;
            Ok(action.reply(run, &target.run.title))
        }
        Action::Stop { run } => {
            let target = target(tx, id, &state.run, run).await?;
            runs::cancel_in(tx, &target).await?;
            Ok(action.reply(run, &target.run.title))
        }
        Action::Remember { .. } | Action::Forget { .. } | Action::Brief { .. } => {
            unreachable!("a change to the notes is made above")
        }
    }
}
