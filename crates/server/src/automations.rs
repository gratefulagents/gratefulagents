//! The schedule's row serializes edits, manual starts and ticks on every copy.
//! Starting a run only queues its launch. As with any run, the launcher and
//! watchers hear about it once the whole change commits.

use std::time::Duration;

use api::automation::{self, Action, Automation, Change, Occurrence, Spec};
use api::{Code, Error, Result};
use sqlx::PgPool;
use tracing::warn;
use uuid::Uuid;

use crate::runs::Tx;
use crate::{PgServer, db, plain, run_id, runs};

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
        "SELECT a.*, ARRAY(SELECT (id, created_at, automation_manual) FROM runs \
         WHERE automation_id = a.id ORDER BY created_at DESC, id DESC LIMIT 5) AS recent \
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
            "SELECT EXISTS (SELECT FROM runs WHERE id = $1 AND automation_id = $2 AND automation_manual)",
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
    if busy {
        return match manual {
            Some(_) => Err(automation::busy()),
            None => Ok(()),
        };
    }
    let mut new = spec.cloud_run()?;
    if let Some(run) = manual {
        new.id = run.to_owned();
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
                Err(error) if error.code == Code::BadRequest => Some(error.message),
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
