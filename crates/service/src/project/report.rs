//! The conversation hears how the work it gave a run ended, and goes on with
//! what the user asked for next, or tells them.

use runner_core::project;

use super::*;

async fn history(db: &mut SqliteConnection, run: &str) -> Result<Vec<Event>> {
    let events = Db::timed_events_in(db, run, 0).await?;
    Ok(events.into_iter().map(|(_, event, _)| event).collect())
}

impl Service {
    /// Tell the conversation that gave `run` work how that ended, if it did.
    /// Should this fail, it is still due when the app starts again.
    pub(crate) async fn report(&self, run: &str) {
        let _ = self.try_report(run).await;
    }

    async fn try_report(&self, id: &str) -> Result<()> {
        // Nearly every run is the user's own.
        let run = self.0.db.run(id).await?;
        if !run.is_some_and(|run| run.delegated) {
            return Ok(());
        }
        let mut tx = self.0.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        if !Db::owed_report(&mut tx, id).await? {
            return Ok(());
        }
        let run = find(&mut tx, id).await?;
        // It can have ended before it read what it was asked.
        let mut events = history(&mut tx, id).await?;
        events.extend(Db::inputs_in(&mut tx, id).await?);
        let project = of(&mut tx, &run).await?;
        let lead = match &project {
            Some(project)
                if run.status != Status::Moved
                    && project::reports(&events)
                    && !elsewhere(&mut tx, id, Some(project)).await? =>
            {
                by_id(&mut tx, project).await?.coordinator
            }
            _ => None,
        };
        let Some(lead) = lead else {
            tx.commit().await?;
            return Ok(());
        };
        let status = run.status.as_str();
        // What ended with the app can wait until the user is there.
        let wake = run.status != Status::Interrupted
            && !self.0.closing.is_cancelled()
            && project::wakes(&history(&mut tx, &lead).await?, id, status);
        let report = project::report(id, &run.title, status, &events);
        let woken = Db::report_in(&mut tx, &lead, &report, wake).await?;
        tx.commit().await?;
        match woken {
            Some(lead) => self.launch(&lead, CancellationToken::new()),
            None => self.0.wrote(&lead),
        }
        Ok(())
    }
}
