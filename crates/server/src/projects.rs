//! A project follows the repository on the locked run. Edits lock the
//! project too. The one coordinator's run lock serializes worker starts.

use api::{Code, Error, Message, NewRun, Result, Run, Runner, Status, project};
use runner_core::project::{Action, Project};
use sqlx::PgPool;
use uuid::Uuid;

use crate::runs::{self, State, Tx};
use crate::{db, run_id};

/// Only a write gives a project an identity. The unique repository decides
/// which concurrent creator supplies it, even across server copies.
async fn get_or_create(tx: &mut Tx, repo: &str) -> Result<Uuid> {
    let id = Uuid::now_v7();
    let made = sqlx::query(
        "INSERT INTO project_repositories (repo, project) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(repo)
    .bind(id)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    if made.rows_affected() == 0 {
        return sqlx::query_scalar("SELECT project FROM project_repositories WHERE repo = $1")
            .bind(repo)
            .fetch_one(&mut **tx)
            .await
            .map_err(db);
    }
    sqlx::query("INSERT INTO projects (id) VALUES ($1)")
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(id)
}

pub(crate) async fn read(tx: &mut Tx, repo: &str) -> Result<Project> {
    let row: Option<(Uuid, i64, String, Option<Uuid>)> = sqlx::query_as(
        "SELECT p.id, p.version, p.notes, r.id FROM projects p \
         JOIN project_repositories pr ON pr.project = p.id \
         LEFT JOIN runs r ON r.coordinates = p.id WHERE pr.repo = $1",
    )
    .bind(repo)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    let Some((id, version, notes, coordinator)) = row else {
        return Ok(Project::default());
    };
    Ok(Project {
        id: Some(id.to_string()),
        version,
        notes: serde_json::from_str(&notes).map_err(Error::internal)?,
        coordinator: coordinator.map(|id| id.to_string()),
    })
}

async fn edit(
    tx: &mut Tx,
    repo: &str,
    change: impl FnOnce(&mut Project) -> Result<()>,
) -> Result<Project> {
    let id = get_or_create(tx, repo).await?;
    sqlx::query("SELECT id FROM projects WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_one(&mut **tx)
        .await
        .map_err(db)?;
    let mut project = read(tx, repo).await?;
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
    let key = project::key(&state.run.repo)?;
    let project = edit(&mut tx, &key, |project| update.apply(project)).await?;
    runs::commit(tx).await?;
    Ok(project)
}

pub(crate) async fn create(pool: &PgPool, new: NewRun) -> Result<Run> {
    let key = project::key(&new.repo)?;
    let mut tx = runs::begin(pool).await?;
    let (mut run, made) = runs::create_in(&mut tx, new, String::new()).await?;
    if !made {
        // Only the same creation sent again. Never adopt an existing run.
        let project = read(&mut tx, &key).await?;
        if project.coordinator.as_ref() != Some(&run.id) {
            return Err(project::id_taken());
        }
        return Ok(run);
    }
    let id = run_id(&run.id)?;
    let project = get_or_create(&mut tx, &key).await?;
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

async fn target(tx: &mut Tx, own: &Run, run: &str) -> Result<State> {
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
    project::target(own, &state.run)?;
    Ok(state)
}

pub(crate) async fn act(pool: &PgPool, runner: &Runner, call: project::Call) -> Result<String> {
    let mut tx = runs::begin(pool).await?;
    let id = run_id(&runner.run)?;
    let state = runs::lock(&mut tx, id).await?;
    state.leads(runner)?;
    if state.stop {
        return Err(Error::replaced());
    }
    if state.run.repo.is_empty() || linked(&mut tx, id).await? {
        return Err(project::unavailable());
    }
    let key = project::key(&state.run.repo)?;
    let leads: Option<Uuid> = sqlx::query_scalar(
        "SELECT r.coordinates FROM runs r JOIN project_repositories pr ON pr.project = r.coordinates \
         WHERE pr.repo = $1 AND r.id = $2",
    )
    .bind(&key)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let events = runs::events_after(&mut tx, id, 0).await?;
    let events: Vec<_> = events.into_iter().map(|(_, event)| event).collect();
    call.check(&events, leads.is_some())?;
    let previous: Option<String> =
        sqlx::query_scalar("SELECT reply FROM project_calls WHERE run_id = $1 AND call_id = $2")
            .bind(id)
            .bind(&call.call_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
    if let Some(reply) = previous {
        return Ok(reply);
    }
    let reply = match call.action {
        Action::Remember { text } => {
            edit(&mut tx, &key, |project| {
                project::remember(project, &text, &state.run.id)
            })
            .await?;
            "Saved the decision.".to_owned()
        }
        Action::Start { prompt } => {
            let project = leads.ok_or_else(project::unavailable)?;
            room(&mut tx, project).await?;
            let new = state.new_worker(&prompt)?;
            let (worker, made) = runs::create_in(&mut tx, new, String::new()).await?;
            if !made {
                return Err(project::id_taken());
            }
            sqlx::query("UPDATE runs SET worker_for = $2 WHERE id = $1")
                .bind(run_id(&worker.id)?)
                .bind(project)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
            format!("Started run {}.", worker.id)
        }
        Action::Message { run, prompt } => {
            let target = target(&mut tx, &state.run, &run).await?;
            if target.run.status != Status::Running {
                let project = leads.ok_or_else(project::unavailable)?;
                if !target.worker || target.run.commands.is_empty() {
                    room(&mut tx, project).await?;
                }
                if !target.worker {
                    sqlx::query("UPDATE runs SET worker_for = $2 WHERE id = $1")
                        .bind(target.id)
                        .bind(project)
                        .execute(&mut *tx)
                        .await
                        .map_err(db)?;
                }
            }
            let message = Message::from(prompt).checked().map_err(project::invalid)?;
            runs::send_locked(&mut tx, &target, message, String::new()).await?;
            format!("Sent the message to run {run}.")
        }
        Action::Stop { run } => {
            let target = target(&mut tx, &state.run, &run).await?;
            runs::cancel_in(&mut tx, &target).await?;
            format!("Asked run {run} to stop.")
        }
    };
    sqlx::query("INSERT INTO project_calls (run_id, call_id, reply) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(call.call_id)
        .bind(&reply)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    runs::commit(tx).await?;
    Ok(reply)
}
