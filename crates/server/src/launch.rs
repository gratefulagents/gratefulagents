//! Starting and stopping runners through the [`Launcher`], in the order the
//! changes that need them were made, for each run. A launch stays in the
//! database until the launcher has done it, in a transaction that holds the
//! run's launches, so another copy, or this one after a restart, picks up
//! whatever a crash cut short. Starting the same runner twice starts one.

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use api::{Launcher, Result, Runner};
use futures_util::FutureExt;
use tokio::sync::Semaphore;
use tokio::sync::broadcast::error::RecvError;
use tracing::warn;
use uuid::Uuid;

use crate::watch::Signal;
use crate::{PgServer, db, lock, runs};

/// How many runs a copy launches for at once, each with a connection.
pub(crate) const AT_ONCE: usize = 8;
/// How long the launcher may take to start or stop a runner.
const LAUNCH_TIME: Duration = Duration::from_secs(60);
/// How often to look for launches no notification brought, and for runners
/// that ignore Stop.
const SWEEP: Duration = Duration::from_secs(5);
/// How long a runner has to stop once the user asks, before it is stopped
/// by force.
pub(crate) const STOP_GRACE: Duration = Duration::from_secs(60);

pub(crate) async fn dispatch<L: Launcher>(server: PgServer, launcher: Arc<L>) {
    let slots = Arc::new(Semaphore::new(AT_ONCE));
    let mut signals = server.0.signals.subscribe();
    let mut sweep = tokio::time::interval(SWEEP);
    loop {
        let due = tokio::select! {
            () = server.0.closing.cancelled() => return,
            _ = sweep.tick() => {
                let _ = stop_overdue(&server).await;
                None
            }
            signal = signals.recv() => match signal {
                Ok(Signal::Launch(run)) => Some(vec![run]),
                Ok(Signal::All) | Err(RecvError::Lagged(_)) => None,
                Ok(_) => continue,
                Err(RecvError::Closed) => return,
            },
        };
        let due = match due {
            Some(due) => due,
            None => match sqlx::query_scalar("SELECT DISTINCT run_id FROM launches")
                .fetch_all(&server.0.pool)
                .await
            {
                Ok(due) => due,
                Err(error) => {
                    db(error);
                    continue;
                }
            },
        };
        for run in due {
            take_up(&server, &launcher, &slots, run);
        }
    }
}

/// Do `run`'s launches, unless this copy is already at it, in which case it
/// looks again once done.
fn take_up<L: Launcher>(server: &PgServer, launcher: &Arc<L>, slots: &Arc<Semaphore>, run: Uuid) {
    {
        let mut launching = lock(&server.0.launching);
        if let Some(again) = launching.get_mut(&run) {
            *again = true;
            return;
        }
        launching.insert(run, false);
    }
    let (server, launcher, slots) = (server.clone(), launcher.clone(), slots.clone());
    tokio::spawn(async move {
        let _slot = slots.acquire_owned().await;
        loop {
            let done = tokio::select! {
                () = server.0.closing.cancelled() => Ok(false),
                done = next(&server, &*launcher, run) => done,
            };
            if matches!(done, Ok(true)) {
                continue;
            }
            let mut launching = lock(&server.0.launching);
            if done.is_ok()
                && launching.get(&run) == Some(&true)
                && !server.0.closing.is_cancelled()
            {
                launching.insert(run, false);
                continue;
            }
            launching.remove(&run);
            return;
        }
    });
}

/// Do `run`'s first launch, if no other copy is doing its launches. Whether
/// there was one.
async fn next(server: &PgServer, launcher: &impl Launcher, run: Uuid) -> Result<bool> {
    let mut tx = server.0.launches.begin().await.map_err(db)?;
    let ours: bool =
        sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1::text, 0))")
            .bind(run)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
    if !ours {
        return Ok(false);
    }
    let first: Option<(i64, i64, String)> = sqlx::query_as(
        "SELECT id, attempt, action FROM launches WHERE run_id = $1 ORDER BY id LIMIT 1",
    )
    .bind(run)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let Some((id, attempt, action)) = first else {
        return Ok(false);
    };
    let runner = Runner {
        run: run.to_string(),
        attempt,
    };
    if action == "stop" {
        // A runner that is not stopped still finds it is no longer in charge.
        if let Err(error) = within(launcher.stop(&runner)).await {
            warn!(%run, attempt, "could not stop a runner: {error:#}");
        }
    } else {
        let state = runs::read(&mut *tx, run).await?;
        // Unless something since has replaced or ended it.
        if state.leads(&runner).is_ok()
            && let Err(error) = within(launcher.start(&runner, &state.run)).await
        {
            warn!(%run, attempt, "could not start a runner: {error:#}");
            runs::end(&mut tx, &runner, &format!("{error:#}")).await?;
        }
    }
    sqlx::query("DELETE FROM launches WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    runs::commit(tx).await?;
    Ok(true)
}

async fn within(work: impl Future<Output = anyhow::Result<()>>) -> anyhow::Result<()> {
    match tokio::time::timeout(LAUNCH_TIME, AssertUnwindSafe(work).catch_unwind()).await {
        Ok(Ok(done)) => done,
        Ok(Err(_)) => Err(anyhow!("The launcher failed.")),
        Err(_) => Err(anyhow!(
            "The launcher did not answer within {} seconds.",
            LAUNCH_TIME.as_secs()
        )),
    }
}

/// Interrupt the runs whose runners were asked to stop more than
/// [`STOP_GRACE`] ago and are still at it, and stop those runners.
async fn stop_overdue(server: &PgServer) -> Result<()> {
    let mut tx = runs::begin(&server.0.pool).await?;
    let overdue: Vec<(Uuid, i64)> = sqlx::query_as(
        "SELECT id, attempt FROM runs WHERE status = 'running' AND stop_asked_at < now_ms() - $1 \
         FOR UPDATE SKIP LOCKED",
    )
    .bind(STOP_GRACE.as_millis() as i64)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    for (run, attempt) in overdue {
        warn!(%run, attempt, "a runner ignored Stop, so it is stopped by force");
        let why = format!(
            "It did not stop within {} seconds of being asked to, so it was stopped.",
            STOP_GRACE.as_secs()
        );
        runs::interrupt(&mut tx, run, &why).await?;
        runs::queue(&mut tx, run, attempt, "stop").await?;
        runs::notify(&mut tx, "launch", run).await?;
    }
    runs::commit(tx).await
}
