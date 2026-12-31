//! The user's work on a run's files and commands, passed to its runner through the
//! database, so that it reaches the runner whichever copy each asks of. See
//! `api::work`.

use std::time::Duration;

use api::work::{Asked, Did, WORK_TIME, Work, Worked};
use api::{Code, Error, Result, Runner, STOP_POLL};
use tokio::time::Instant;
use uuid::Uuid;

use crate::watch::{Signal, changed};
use crate::{PgServer, db, run_id, runs};

/// How long after a runner of the run last asked for work it counts as there.
const THERE: Duration = Duration::from_secs(STOP_POLL.as_secs() + 15);

pub(crate) async fn ask(server: &PgServer, run: &str, work: Work) -> Result<Worked> {
    let id = run_id(run)?;
    let stops = work.stops();
    let work = serde_json::to_string(&work).map_err(Error::internal)?;
    let mut signals = server.0.signals.subscribe();
    let mut tx = runs::begin(&server.0.pool).await?;
    let there: Option<(bool, bool)> = sqlx::query_as(
        "SELECT coordinates IS NOT NULL, COALESCE(work_asked_at > now_ms() - $2, FALSE) FROM runs WHERE id = $1",
    )
    .bind(id)
    .bind(THERE.as_millis() as i64)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    match there {
        None => return Err(Error::not_found(run)),
        Some((true, _)) => return Err(api::project::unavailable()),
        Some((false, false)) => {
            return Err(Error::new(
                Code::Unavailable,
                "The run’s machine in the cloud has stopped, as it waited long for you. Send a \
                 message to start it again, then look once more.",
            ));
        }
        Some((false, true)) => {}
    }
    let asked: i64 =
        sqlx::query_scalar("INSERT INTO work (run_id, work) VALUES ($1, $2) RETURNING id")
            .bind(id)
            .bind(work)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
    runs::notify(&mut tx, "run", id).await?;
    runs::commit(tx).await?;
    let until = Instant::now() + WORK_TIME;
    loop {
        let worked: Option<Option<String>> =
            sqlx::query_scalar("SELECT worked FROM work WHERE id = $1")
                .bind(asked)
                .fetch_optional(&server.0.pool)
                .await
                .map_err(db)?;
        if let Some(Some(worked)) = worked {
            forget(server, asked).await;
            let worked: Worked = serde_json::from_str(&worked).map_err(Error::internal)?;
            if let (Some(session), Worked::Done) = (stops, &worked) {
                runs::stopped_command(server, id, session).await?;
            }
            return Ok(worked);
        }
        let cares = |signal| signal == Signal::Run(id);
        let waited = changed(server, &mut signals, std::future::pending(), cares);
        let left = until.saturating_duration_since(Instant::now());
        if !matches!(tokio::time::timeout(left, waited).await, Ok(true)) {
            forget(server, asked).await;
            return Err(Error::new(
                Code::Unavailable,
                "The run’s machine in the cloud did not answer in time. Look again in a moment \
                 to see what was done.",
            ));
        }
    }
}

async fn forget(server: &PgServer, asked: i64) {
    let deleted = sqlx::query("DELETE FROM work WHERE id = $1").bind(asked);
    // What is left is small, and goes with its run.
    let _ = deleted.execute(&server.0.pool).await;
}

pub(crate) async fn next(
    server: &PgServer,
    runner: &Runner,
    wait: Duration,
) -> Result<Option<Asked>> {
    let id = run_id(&runner.run)?;
    let mut signals = server.0.signals.subscribe();
    let until = Instant::now() + wait;
    loop {
        if let Some(asked) = take(server, id, &runner.run).await? {
            return Ok(Some(asked));
        }
        let cares = |signal| signal == Signal::Run(id);
        let waited = changed(server, &mut signals, std::future::pending(), cares);
        let left = until.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, waited).await {
            Ok(true) => {}
            // The runner asks again, of another copy.
            Ok(false) => return Err(Error::new(Code::Unavailable, "The server is stopping.")),
            Err(_) => return Ok(None),
        }
    }
}

/// Note that a runner of the run asks, and take the first work there is.
async fn take(server: &PgServer, id: Uuid, run: &str) -> Result<Option<Asked>> {
    let mut tx = runs::begin(&server.0.pool).await?;
    let there = sqlx::query("UPDATE runs SET work_asked_at = now_ms() WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    if there.rows_affected() == 0 {
        return Err(Error::not_found(run));
    }
    let taken: Option<(i64, String)> = sqlx::query_as(
        "UPDATE work SET taken = TRUE WHERE id = (
            SELECT id FROM work WHERE run_id = $1 AND NOT taken ORDER BY id LIMIT 1
            FOR UPDATE SKIP LOCKED
         ) RETURNING id, work",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    runs::commit(tx).await?;
    let Some((asked, work)) = taken else {
        return Ok(None);
    };
    let work = serde_json::from_str(&work).map_err(Error::internal)?;
    Ok(Some(Asked {
        id: asked as u64,
        work,
    }))
}

pub(crate) async fn did(server: &PgServer, runner: &Runner, did: Did) -> Result<()> {
    let id = run_id(&runner.run)?;
    let worked = serde_json::to_string(&did.worked).map_err(Error::internal)?;
    let mut tx = runs::begin(&server.0.pool).await?;
    sqlx::query("UPDATE work SET worked = $3 WHERE id = $1 AND run_id = $2")
        .bind(did.id as i64)
        .bind(id)
        .bind(worked)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    runs::notify(&mut tx, "run", id).await?;
    runs::commit(tx).await
}
