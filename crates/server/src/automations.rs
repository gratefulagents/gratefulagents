//! The schedule's row serializes edits, manual starts and ticks on every copy.
//! It is locked before the conversation it may write to. Starting a run only
//! queues its launch. As with any run, the launcher and watchers hear about it
//! once the whole change commits. Those of an archived project rest until it is
//! back.

use std::time::Duration;

use api::automation::{self, Action, Automation, Change, Occurrence, Spec, Target};
use api::{Code, Error, NewRun, Result, Status, project, repository};
use sqlx::PgPool;
use tracing::warn;
use uuid::Uuid;

use crate::runs::{Origin, Tx};
use crate::{PgServer, db, plain, projects, run_id, runs};

#[derive(sqlx::FromRow)]
struct Saved {
    id: Uuid,
    version: i64,
    spec: String,
    next_at: Option<i64>,
    last_error: Option<String>,
    // Only the list needs the history.
    #[sqlx(default)]
    recent: Vec<(Uuid, i64, bool)>,
}

fn spec(text: &str) -> Result<Spec> {
    serde_json::from_str(text)
        .map_err(|_| Error::new(Code::Internal, "This automation could not be read."))
}

impl Saved {
    fn read(self) -> Result<Automation> {
        Ok(Automation {
            id: self.id.to_string(),
            version: self.version,
            spec: spec(&self.spec)?,
            next_at: self.next_at,
            last_error: self.last_error,
            recent: self
                .recent
                .into_iter()
                .map(|(run, at, manual)| Occurrence {
                    run: run.to_string(),
                    at,
                    manual,
                })
                .collect(),
        })
    }
}

pub(crate) async fn list(pool: &PgPool) -> Result<Vec<Automation>> {
    let rows = sqlx::query_as::<_, Saved>(
        "SELECT a.*, ARRAY(SELECT (id, at, manual) FROM \
         (SELECT id, created_at AS at, automation_manual AS manual FROM runs \
         WHERE automation_id = a.id UNION ALL \
         SELECT run_id, at, manual FROM automation_messages WHERE automation_id = a.id) AS begun \
         ORDER BY at DESC, id DESC LIMIT 5) AS recent \
         FROM automations a ORDER BY a.id",
    )
    .fetch_all(pool)
    .await
    .map_err(db)?;
    let mut all = Vec::with_capacity(rows.len());
    for row in rows {
        let id = row.id;
        match row.read() {
            Ok(automation) => all.push(automation),
            // A damaged spec must not keep the user from editing the others.
            Err(error) => warn!(%id, %error, "could not list an automation"),
        }
    }
    Ok(all)
}

pub(crate) async fn change(pool: &PgPool, change: Change) -> Result<()> {
    change_in(runs::begin(pool).await?, change).await
}

/// Commit the schedule together with the agent's use of its approval, if any.
pub(crate) async fn change_in(mut tx: Tx, change: Change) -> Result<()> {
    let id: Uuid = change.id.parse().map_err(Error::internal)?;
    let current = sqlx::query_as::<_, Saved>("SELECT * FROM automations WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .map(Saved::read)
        .transpose()?;
    if let Action::Run { run } = &change.action {
        let saved = change.current(current.as_ref())?;
        // A lost reply is not an overlap. Only a manual start of this very
        // automation can be a retry, not just any run with the requested id.
        let repeated: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM runs WHERE id = $1 AND automation_id = $2 AND automation_manual) \
             OR EXISTS (SELECT FROM automation_messages WHERE asked = $1 AND automation_id = $2)",
        )
        .bind(run_id(run)?)
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if repeated {
            return Ok(());
        }
        start(&mut tx, id, &saved.spec, Some(run)).await?;
        if saved.last_error.is_some() {
            sqlx::query("UPDATE automations SET last_error = NULL WHERE id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
        }
        return runs::commit(tx).await;
    }

    if let Action::Save { spec } = &change.action
        && let Some(project) = spec.target.project()
    {
        projects::hold(&mut tx, projects::project_id(project)?).await?;
    }
    let now = sqlx::query_scalar("SELECT now_ms()")
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
    let Some(saved) = change.apply(current.as_ref(), now)? else {
        sqlx::query("DELETE FROM automations WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        return runs::commit(tx).await;
    };
    // Two creators may both find no row to lock. Version zero never matches
    // the one the first of them inserted.
    let written = sqlx::query(
        "INSERT INTO automations (id, version, spec, next_at, last_error) \
         VALUES ($1, $2, $3, $4, $5) ON CONFLICT (id) DO UPDATE SET \
         version = EXCLUDED.version, spec = EXCLUDED.spec, \
         next_at = EXCLUDED.next_at, last_error = EXCLUDED.last_error \
         WHERE automations.version = $6",
    )
    .bind(id)
    .bind(saved.version)
    .bind(serde_json::to_string(&saved.spec).map_err(Error::internal)?)
    .bind(saved.next_at)
    .bind(saved.last_error)
    .bind(change.version)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    if written.rows_affected() == 0 {
        return Err(Error::new(
            Code::Conflict,
            "This automation already exists.",
        ));
    }
    runs::commit(tx).await
}

/// Those that name `project`, locked until `tx` ends.
pub(crate) async fn of_project(tx: &mut Tx, project: Uuid) -> Result<Vec<Uuid>> {
    let id = || project.to_string();
    let targets = [
        Target::Project { project: id() },
        Target::InProject { project: id() },
    ];
    let targets = targets.map(|target| serde_json::to_string(&target));
    let [says, runs] = targets.map(|target| target.map_err(Error::internal));
    // As it is written, for a damaged one must not fail them all.
    sqlx::query_scalar(
        "SELECT id FROM automations WHERE strpos(spec, $1) > 0 OR strpos(spec, $2) > 0 \
         ORDER BY id FOR UPDATE",
    )
    .bind(says?)
    .bind(runs?)
    .fetch_all(&mut **tx)
    .await
    .map_err(db)
}

/// Whether the project it works for is archived.
async fn rests(tx: &mut Tx, target: &Target) -> Result<bool> {
    let archived = match target {
        Target::InProject { project } | Target::Project { project } => {
            sqlx::query_scalar("SELECT archived FROM projects WHERE id = $1")
                .bind(projects::project_id(project)?)
        }
        Target::Repository { repo, .. } => sqlx::query_scalar(
            "SELECT p.archived FROM projects p JOIN project_repositories r ON r.project = p.id \
             WHERE r.repo = $1",
        )
        .bind(repository(repo)),
        _ => return Ok(false),
    };
    let archived: Option<bool> = archived.fetch_optional(&mut **tx).await.map_err(db)?;
    Ok(archived.unwrap_or_default())
}

/// Called with the automation locked. Commands count until their runner
/// goes away, just as in runs::read_state.
async fn start(tx: &mut Tx, id: Uuid, spec: &Spec, manual: Option<&str>) -> Result<()> {
    let busy: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM runs WHERE automation_id = $1 AND (status IN ('running', 'asking') \
         OR (waits_until IS DISTINCT FROM 0 AND commands <> '[]')))",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    // A slot that comes up while it rests is passed over like a busy one.
    if busy || (manual.is_none() && rests(tx, &spec.target).await?) {
        return Err(automation::busy());
    }
    let mut new = spec.cloud_run()?;
    if let Some(run) = manual {
        new.id = run.to_owned();
    }
    if let Target::Project { project } = &spec.target {
        return say(tx, id, project, new, manual).await;
    }
    let (run, made) = runs::create_in(tx, new, String::new()).await?;
    if !made {
        return Err(Error::new(Code::Conflict, "That run id is already in use."));
    }
    sqlx::query(
        "UPDATE runs SET title = $2, automation_id = $3, automation_manual = $4 WHERE id = $1",
    )
    .bind(run_id(&run.id)?)
    .bind(plain(&spec.name))
    .bind(id)
    .bind(manual.is_some())
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

/// Say what `new` is to start with in the conversation of `project`, which is
/// that run if it has none yet. Never on top of what it does or asks now.
async fn say(
    tx: &mut Tx,
    id: Uuid,
    project: &str,
    new: NewRun,
    manual: Option<&str>,
) -> Result<()> {
    let project = projects::project_id(project)?;
    let background = String::new();
    let lead = match runs::lock_lead(tx, project).await? {
        Some(lead) if matches!(lead.run.status, Status::Running | Status::Asking) => {
            return Err(automation::busy());
        }
        Some(lead) => {
            let message = new.message();
            runs::send_locked(tx, &lead, message, Origin::User { background }).await?;
            lead.id
        }
        None => {
            let run = projects::coordinate(tx, project, new, background).await?;
            run_id(&run.ok_or_else(project::id_taken)?.id)?
        }
    };
    sqlx::query(
        "INSERT INTO automation_messages (automation_id, run_id, at, manual, asked) \
         VALUES ($1, $2, now_ms(), $3 IS NOT NULL, $3) ON CONFLICT (automation_id) DO UPDATE SET \
         run_id = EXCLUDED.run_id, at = EXCLUDED.at, manual = EXCLUDED.manual, \
         asked = COALESCE(EXCLUDED.asked, automation_messages.asked)",
    )
    .bind(id)
    .bind(lead)
    .bind(manual.map(run_id).transpose()?)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

pub(crate) async fn schedule(server: PgServer) {
    let poll = async {
        loop {
            let _ = sweep(&server.0.pool).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    };
    server.0.closing.run_until_cancelled(poll).await;
}

/// Try each due row once per sweep. A failed transaction stays due without
/// keeping the next automation from starting.
async fn sweep(pool: &PgPool) -> Result<()> {
    let due = sqlx::query_scalar(
        "SELECT id FROM automations WHERE next_at <= (SELECT now_ms()) ORDER BY next_at, id",
    )
    .fetch_all(pool)
    .await
    .map_err(db)?;
    for id in due {
        if let Err(error) = fire(pool, id).await {
            warn!(%id, %error, "could not advance an automation");
        }
    }
    Ok(())
}

async fn fire(pool: &PgPool, id: Uuid) -> Result<()> {
    let mut tx = runs::begin(pool).await?;
    // Another copy might have started it, or the user edited or paused it.
    let due: Option<(String, i64)> = sqlx::query_as(
        "SELECT spec, now_ms() FROM automations WHERE id = $1 AND next_at <= now_ms() \
         FOR UPDATE SKIP LOCKED",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let Some((text, now)) = due else {
        return Ok(());
    };
    // Count from now, never from the missed time. A schedule that no longer
    // has a next date pauses until the user can fix it.
    let plan = spec(&text).and_then(|spec| Ok((spec.next_after(now)?, spec)));
    let (next_at, last_error) = match plan {
        Err(error) => (None, Some(error.message)),
        Ok((next, spec)) => {
            let problem = match start(&mut tx, id, &spec, None).await {
                Ok(()) => None,
                Err(error) if error == automation::busy() => None,
                Err(error) if matches!(error.code, Code::BadRequest | Code::NotFound) => {
                    Some(error.message)
                }
                Err(error) => return Err(error),
            };
            (Some(next), problem)
        }
    };
    sqlx::query("UPDATE automations SET next_at = $2, last_error = $3 WHERE id = $1")
        .bind(id)
        .bind(next_at)
        .bind(last_error)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    runs::commit(tx).await
}
