//! A project's conversation hears how the work it gave a run ended, and goes on
//! with what the user asked for next, or tells them. It has to be locked before
//! the run, so this comes just after the run ended. Until it is done, it is due
//! in the database, for whichever copy gets to it.

use std::time::Duration;

use api::{Code, Result, project};
use tokio::time::sleep;
use tracing::warn;
use uuid::Uuid;

use super::{elsewhere, history, of};
use crate::watch::{self, Signal};
use crate::{PgServer, db, runs};

/// How often to look for those no notification brought.
const SWEEP: Duration = Duration::from_secs(10);

/// Pass on how runs ended until the server stops.
pub(crate) async fn reports(server: PgServer) {
    let mut signals = server.0.signals.subscribe();
    while !server.0.closing.is_cancelled() {
        if let Err(error) = pass_on(&server).await {
            warn!(%error, "could not look for runs that ended");
        }
        let told = |signal| signal == Signal::Report;
        watch::changed(&server, &mut signals, sleep(SWEEP), told).await;
    }
}

async fn pass_on(server: &PgServer) -> Result<()> {
    let due: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM runs WHERE report_due AND status NOT IN ('running', 'asking') \
         ORDER BY updated_at LIMIT 100",
    )
    .fetch_all(&server.0.pool)
    .await
    .map_err(db)?;
    for run in due {
        // It stays due, and keeps no other from being told.
        if let Err(error) = tell(server, run).await {
            warn!(%run, %error, "could not pass on how a run ended");
        }
    }
    Ok(())
}

async fn tell(server: &PgServer, id: Uuid) -> Result<()> {
    let mut tx = runs::begin(&server.0.pool).await?;
    let run = match runs::read(&mut *tx, id).await {
        Err(error) if error.code == Code::NotFound => return Ok(()),
        state => state?.run,
    };
    let found = of(&mut tx, &run).await?;
    // It holds the repository, which comes after the runs.
    runs::commit(tx).await?;

    let mut tx = runs::begin(&server.0.pool).await?;
    let lead = match found {
        Some(project) => runs::lock_lead(&mut tx, project).await?,
        None => None,
    };
    let run = match runs::lock(&mut tx, id).await {
        Err(error) if error.code == Code::NotFound => return Ok(()),
        state => state?.run,
    };
    let due = sqlx::query("UPDATE runs SET report_due = FALSE WHERE id = $1 AND report_due")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    if due.rows_affected() == 0 {
        // Another copy was faster.
        return Ok(());
    }
    // It can have ended before it read what it was asked.
    let mut events = history(&mut tx, id).await?;
    events.extend(runs::inputs(&mut tx, id).await?);
    if let Some(lead) = lead
        && project::told(&run, &events)
        && of(&mut tx, &run).await? == found
        && !elsewhere(&mut tx, id, found).await?
    {
        let own = history(&mut tx, lead.id).await?;
        let (report, wakes) = project::report(&run, &events, &own);
        runs::report(&mut tx, &lead, &run.id, &report, wakes).await?;
    }
    runs::commit(tx).await
}
