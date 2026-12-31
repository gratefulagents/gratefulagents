//! A project follows the repository on the locked run. Edits lock the
//! project too. The one coordinator's run lock serializes worker starts.
//!
//! Locks are taken on runs first, then on repositories, then on the project.
//! Whoever acts on which project a repository is in keeps it there until its
//! transaction ends. So a removal, which takes that lock for itself before it
//! looks for runs, misses none that read the notes or that work for it.

mod review;
#[cfg(all(test, test_database, feature = "testing"))]
mod tests;

pub(crate) use review::review;

use std::collections::HashMap;

use api::{Code, Error, Message, NewRun, Result, Run, Runner, Status, project, repository};
use runner_core::event::Event;
use runner_core::project::{Action, Listing, Organize, Project, Workspace};
use sqlx::PgPool;
use uuid::Uuid;

use crate::runs::{self, Origin, State, Tx};
use crate::{db, run_id};

fn project_id(id: &str) -> Result<Uuid> {
    Uuid::parse_str(id).map_err(|_| project::gone())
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

async fn add(tx: &mut Tx, id: Uuid, name: &str) -> Result<()> {
    sqlx::query("INSERT INTO projects (id, name) VALUES ($1, $2)")
        .bind(id)
        .bind(name)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

/// Only a write gives a project an identity. The unique repository decides
/// which concurrent creator supplies it, even across server copies.
async fn get_or_create(tx: &mut Tx, run: &Run) -> Result<Uuid> {
    let key = project::key(&run.repo)?;
    let id = Uuid::now_v7();
    let workspace = Workspace {
        location: run.repo.clone(),
        branch: run.branch.clone(),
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

async fn by_id(tx: &mut Tx, id: Uuid) -> Result<Project> {
    let row: Option<(String, i64, String, Option<Uuid>)> = sqlx::query_as(
        "SELECT p.name, p.version, p.notes, r.id FROM projects p \
         LEFT JOIN runs r ON r.coordinates = p.id WHERE p.id = $1",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    let (name, version, notes, coordinator) = row.ok_or_else(project::gone)?;
    let members = members(tx, Some(id)).await?;
    Ok(Project {
        id: Some(id.to_string()),
        name,
        workspaces: members.into_iter().map(|(_, one)| one).collect(),
        version,
        notes: serde_json::from_str(&notes).map_err(Error::internal)?,
        coordinator: coordinator.map(|id| id.to_string()),
    })
}

pub(crate) async fn read(tx: &mut Tx, repo: &str) -> Result<Project> {
    match owner(tx, repo).await? {
        Some(id) => by_id(tx, id).await,
        None => Ok(Project::default()),
    }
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
    let key = project::key(&state.run.repo)?;
    let project = read(&mut tx, &key).await?;
    runs::commit(tx).await?;
    Ok(project)
}

pub(crate) async fn save(pool: &PgPool, id: Uuid, update: project::Update) -> Result<Project> {
    let mut tx = runs::begin(pool).await?;
    let state = runs::lock(&mut tx, id).await?;
    let id = get_or_create(&mut tx, &state.run).await?;
    let project = edit(&mut tx, id, |project| update.apply(project)).await?;
    runs::commit(tx).await?;
    Ok(project)
}

/// Every project, the oldest first, without its private notes.
pub(crate) async fn list(pool: &PgPool) -> Result<Vec<Listing>> {
    let mut tx = runs::begin(pool).await?;
    let projects: Vec<(Uuid, String)> = sqlx::query_as("SELECT id, name FROM projects ORDER BY id")
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
    let mut workspaces: HashMap<Uuid, Vec<Workspace>> = HashMap::new();
    for (project, workspace) in members(&mut tx, None).await? {
        workspaces.entry(project).or_default().push(workspace);
    }
    runs::commit(tx).await?;
    let listing = |(id, name): (Uuid, String)| Listing {
        id: id.to_string(),
        name,
        workspaces: workspaces.remove(&id).unwrap_or_default(),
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

pub(crate) async fn organize(pool: &PgPool, change: Organize) -> Result<Project> {
    let mut tx = runs::begin(pool).await?;
    let id = match project::organized(change)? {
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
        Organize::Attach { id, workspace } => {
            let id = project_id(&id)?;
            // The next conversation may be in another repository, and then
            // it no longer tells where this one worked.
            for (_, one) in members(&mut tx, Some(id)).await? {
                sqlx::query(
                    "UPDATE project_repositories SET location = $2, branch = $3 \
                     WHERE repo = $1 AND location IS NULL",
                )
                .bind(repository(&one.location))
                .bind(&one.location)
                .bind(&one.branch)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
            }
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
    };
    let project = by_id(&mut tx, id).await?;
    runs::commit(tx).await?;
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
    // Only now, as the lock may have waited for one to be saved.
    let used: Vec<String> = sqlx::query_scalar("SELECT DISTINCT repo FROM runs")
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

/// `expected` is the project the app shows. It may have lost the repository
/// since, and the conversation must not begin in another one then.
pub(crate) async fn create(pool: &PgPool, new: NewRun, expected: Option<&str>) -> Result<Run> {
    let key = project::key(&new.repo)?;
    let expected = expected.map(project_id).transpose()?;
    let mut tx = runs::begin(pool).await?;
    let (mut run, made) = runs::create_in(&mut tx, new, String::new()).await?;
    if let Some(expected) = expected
        && owner(&mut tx, &key).await? != Some(expected)
    {
        by_id(&mut tx, expected).await?;
        return Err(project::not_member());
    }
    if !made {
        // Only the same creation sent again. Never adopt an existing run.
        let project = read(&mut tx, &key).await?;
        if project.coordinator.as_ref() != Some(&run.id) {
            return Err(project::id_taken());
        }
        return Ok(run);
    }
    let id = run_id(&run.id)?;
    let project = get_or_create(&mut tx, &run).await?;
    run.coordinator = true;
    run.title = project::TITLE.into();
    sqlx::query("UPDATE runs SET coordinates = $2, title = $3 WHERE id = $1")
        .bind(id)
        .bind(project)
        .bind(&run.title)
        .execute(&mut *tx)
        .await
        .map_err(|error| {
            if error
                .as_database_error()
                .is_some_and(|e| e.is_unique_violation())
            {
                project::exists()
            } else {
                db(error)
            }
        })?;
    runs::commit(tx).await?;
    Ok(run)
}

async fn linked(tx: &mut Tx, id: Uuid) -> Result<bool> {
    sqlx::query_scalar("SELECT EXISTS (SELECT FROM slack_runs WHERE run_id = $1)")
        .bind(id)
        .fetch_one(&mut **tx)
        .await
        .map_err(db)
}

async fn coordinator(tx: &mut Tx, id: Uuid) -> Result<bool> {
    sqlx::query_scalar("SELECT EXISTS (SELECT FROM runs WHERE id = $1 AND coordinates IS NOT NULL)")
        .bind(id)
        .fetch_one(&mut **tx)
        .await
        .map_err(db)
}

pub(crate) async fn context(tx: &mut Tx, state: &State) -> Result<Option<Project>> {
    if state.run.repo.is_empty() {
        return Ok(None);
    }
    if linked(tx, state.id).await? {
        // An older server might have linked it. Never let a coordinator
        // fall back to the ordinary tools.
        if state.run.coordinator {
            return Err(project::unavailable());
        }
        return Ok(None);
    }
    let key = project::key(&state.run.repo)?;
    Ok(Some(read(tx, &key).await?))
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
    if linked(tx, id).await? {
        return Err(project::unavailable());
    }
    let member = owner(tx, &repository(&state.run.repo)).await? == Some(project);
    project::target(own, &state.run, member)?;
    Ok(state)
}

async fn caller(tx: &mut Tx, runner: &Runner) -> Result<(State, Option<Uuid>)> {
    let id = run_id(&runner.run)?;
    let state = runs::lock(tx, id).await?;
    state.leads(runner)?;
    if state.stop {
        return Err(Error::replaced());
    }
    if state.run.repo.is_empty() || linked(tx, id).await? {
        return Err(project::unavailable());
    }
    let key = project::key(&state.run.repo)?;
    let leads: Option<Uuid> = sqlx::query_scalar(
        "SELECT r.coordinates FROM runs r JOIN project_repositories pr ON pr.project = r.coordinates \
         WHERE pr.repo = $1 AND r.id = $2",
    )
    .bind(&key)
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    Ok((state, leads))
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
    let (state, leads) = caller(&mut tx, runner).await?;
    let events = history(&mut tx, state.id).await?;
    call.check(&events, leads.is_some())?;
    if let Some(reply) = previous(&mut tx, state.id, &call.call_id).await? {
        return Ok(reply);
    }
    let reply = dispatch(&mut tx, &state, leads, call.action).await?;
    record(&mut tx, state.id, &call.call_id, &reply).await?;
    runs::commit(tx).await?;
    Ok(reply)
}

async fn dispatch(
    tx: &mut Tx,
    state: &State,
    leads: Option<Uuid>,
    action: Action,
) -> Result<String> {
    Ok(match action {
        Action::Remember { text } => {
            let project = get_or_create(tx, &state.run).await?;
            edit(tx, project, |project| {
                project::remember(project, &text, &state.run.id)
            })
            .await?;
            "Saved the decision.".to_owned()
        }
        Action::Start { prompt, workspace } => {
            let project = leads.ok_or_else(project::unavailable)?;
            room(tx, project).await?;
            let now = by_id(tx, project).await?;
            let new = state.new_worker(&now, workspace.as_deref(), &prompt)?;
            // It may have been removed since `now`.
            if owner(tx, &repository(&new.repo)).await? != Some(project) {
                return Err(project::unavailable());
            }
            let (worker, made) = runs::create_from(tx, new, Origin::Coordinator).await?;
            if !made {
                return Err(project::id_taken());
            }
            sqlx::query("UPDATE runs SET worker_for = $2 WHERE id = $1")
                .bind(run_id(&worker.id)?)
                .bind(project)
                .execute(&mut **tx)
                .await
                .map_err(db)?;
            format!("Started run {}.", worker.id)
        }
        Action::Message { run, prompt } => {
            let project = leads.ok_or_else(project::unavailable)?;
            let target = target(tx, project, &state.run, &run).await?;
            if target.run.status != Status::Running {
                if !target.worker || target.run.commands.is_empty() {
                    room(tx, project).await?;
                }
                if !target.worker {
                    sqlx::query("UPDATE runs SET worker_for = $2 WHERE id = $1")
                        .bind(target.id)
                        .bind(project)
                        .execute(&mut **tx)
                        .await
                        .map_err(db)?;
                }
            }
            let message = Message::from(prompt).checked().map_err(project::invalid)?;
            runs::send_locked(tx, &target, message, Origin::Coordinator).await?;
            format!("Sent the message to run {run}.")
        }
        Action::Stop { run } => {
            let project = leads.ok_or_else(project::unavailable)?;
            let target = target(tx, project, &state.run, &run).await?;
            runs::cancel_in(tx, &target).await?;
            format!("Asked run {run} to stop.")
        }
    })
}
