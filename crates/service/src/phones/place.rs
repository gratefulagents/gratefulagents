//! The runs on this Mac, as far as a phone may reach into them.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use api::{Code, Error, Result, Update};
use remote::{Place, digest, not_paired, only_in_app};
use runner_core::event::{Answer, Event};
use runner_core::picture::Picture;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::State;
use crate::db::{Db, now};
use crate::{Run, Service, Status, lock};

/// How often it is noted that a phone is still there.
const NOTED: Duration = Duration::from_secs(60);

pub(super) struct Runs {
    pub service: Service,
    pub state: Arc<State>,
    pub name: String,
    /// Cancelled once no phone is let in any more.
    pub stop: CancellationToken,
}

fn failed(error: impl std::fmt::Display) -> Error {
    let message = format!("Your Mac could not do that: {error:#}");
    Error::new(Code::Internal, message)
}

impl Runs {
    fn pool(&self) -> &sqlx::SqlitePool {
        self.service.0.db.pool()
    }

    async fn run(&self, id: &str) -> Result<Run> {
        let run = self.service.0.db.run(id).await.map_err(failed)?;
        run.ok_or_else(|| Error::new(Code::NotFound, "This run is no longer on your Mac."))
    }

    /// Note that the phone `id` is there now. Whether it is let in.
    async fn note(&self, id: &str) -> Result<bool> {
        let noted = sqlx::query("UPDATE phones SET seen_at = $2 WHERE id = $1")
            .bind(id)
            .bind(now())
            .execute(self.pool())
            .await
            .map_err(failed)?;
        Ok(noted.rows_affected() == 1)
    }
}

impl Place for Runs {
    fn name(&self) -> String {
        self.name.clone()
    }

    async fn watch_runs(&self) -> Result<mpsc::Receiver<Vec<remote::Run>>> {
        let runs = self.service.watch_runs();
        Ok(made(runs, |runs| runs.into_iter().map(listed).collect()))
    }

    async fn watch_run(&self, run: &str) -> Result<mpsc::Receiver<Update>> {
        self.run(run).await?;
        Ok(made(self.service.watch_run(run, 0), Update::from))
    }

    async fn events(&self, run: &str) -> Result<Vec<Event>> {
        self.run(run).await?;
        let events = self.service.0.db.events(run, 0).await.map_err(failed)?;
        Ok(events.into_iter().map(|(_, event)| event).collect())
    }

    async fn image(&self, run: &str, id: &str) -> Result<Picture> {
        let image = self.service.image(run, id).await.map_err(failed)?;
        image.ok_or_else(|| Error::new(Code::NotFound, "The run has no such image."))
    }

    async fn send(&self, run: &str, text: &str) -> Result<()> {
        self.run(run).await?;
        let sent = self.service.send_message(run, text).await;
        sent.map_err(|error| Error::new(Code::BadRequest, format!("{error:#}")))
    }

    async fn answer(&self, run: &str, event: i64, yes: bool) -> Result<()> {
        let over = || Error::new(Code::Conflict, "This was answered already.");
        // No one else may answer or go on between looking and answering.
        let begin = self.pool().begin_with("BEGIN IMMEDIATE");
        let mut tx = begin.await.map_err(failed)?;
        let last: Option<(i64, String, Option<String>)> = sqlx::query_as(
            "SELECT e.seq, e.body, r.asks FROM events e JOIN runs r ON r.id = e.run_id
             WHERE r.id = $1 AND json_extract(e.body, '$.type') IS NOT 'subagent'
             ORDER BY e.seq DESC LIMIT 1",
        )
        .bind(run)
        .fetch_optional(&mut *tx)
        .await
        .map_err(failed)?;
        let (_, body, asks) = last.filter(|(seq, ..)| *seq == event).ok_or_else(over)?;
        let Event::Asked {
            call_id,
            tool,
            secrets,
            ..
        } = serde_json::from_str(&body).map_err(failed)?
        else {
            return Err(over());
        };
        if asks.as_ref() != Some(&call_id) {
            return Err(over());
        }
        if let Some(why) = only_in_app(&tool, &secrets).filter(|_| yes) {
            return Err(Error::new(Code::Forbidden, why));
        }
        let answer = if yes { Answer::Once } else { Answer::No };
        let answered = Db::answer_in(&mut tx, run, &call_id, answer).await;
        let started = answered.map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        match started {
            Some(run) => self.service.launch(&run, CancellationToken::new()),
            // Its agent waits for it while its subagents work.
            None => self.service.0.wrote(run),
        }
        Ok(())
    }

    async fn stop(&self, run: &str) -> Result<()> {
        let status = self.run(run).await?.status;
        // For one that rests it would stop the commands it left running, which
        // a phone says nothing of.
        if matches!(status, Status::Running | Status::Asking) {
            self.service.cancel_run(run).await.map_err(failed)?;
        }
        Ok(())
    }

    async fn pair(&self, code: &str, name: &str, sign_in: &str) -> Result<()> {
        let code = digest(code);
        let good = lock(&self.state.code)
            .take_if(|good| good.digest == code)
            .is_some_and(|good| now() < good.ends_at);
        if !good || self.stop.is_cancelled() {
            return Err(not_paired());
        }
        sqlx::query("INSERT INTO phones (id, name, digest, seen_at) VALUES ($1, $2, $3, $4)")
            .bind(Uuid::now_v7().to_string())
            .bind(name)
            .bind(sign_in)
            .bind(now())
            .execute(self.pool())
            .await
            .map_err(failed)?;
        Ok(())
    }

    async fn phone(&self, sign_in: &str) -> Result<String> {
        let known = sqlx::query_as("SELECT id, seen_at FROM phones WHERE digest = $1");
        let known: Option<(String, i64)> = known
            .bind(sign_in)
            .fetch_optional(self.pool())
            .await
            .map_err(failed)?;
        let (id, seen_at) = known.ok_or_else(not_paired)?;
        if self.stop.is_cancelled() {
            let message = "Your Mac no longer lets devices in.";
            return Err(Error::new(Code::Unavailable, message));
        }
        if now() - seen_at > NOTED.as_millis() as i64 && !self.note(&id).await? {
            return Err(not_paired());
        }
        Ok(id)
    }

    async fn gone(&self, id: &str) {
        let mut removed = self.state.removed.subscribe();
        // It comes back by itself if it was the database that failed.
        while self.note(id).await.unwrap_or(false) {
            tokio::select! {
                () = self.stop.cancelled() => return,
                _ = removed.changed() => {}
                () = tokio::time::sleep(NOTED) => {}
            }
        }
    }
}

fn listed(run: Run) -> remote::Run {
    let folder = run.folder();
    let project = folder.file_name().map(|name| name.to_string_lossy());
    remote::Run {
        project: project.map_or_else(|| short(folder), Into::into),
        folder: short(Path::new(&run.workspace)),
        status: run.status.into(),
        asks: run.status == Status::Asking || run.status == Status::Running && run.asks.is_some(),
        id: run.id,
        title: run.title,
        updated_at: run.updated_at,
    }
}

/// `path` with the home folder as `~`.
fn short(path: &Path) -> String {
    let inside = dirs::home_dir().and_then(|home| path.strip_prefix(home).ok());
    match inside {
        Some(inside) => format!("~/{}", inside.display()),
        None => path.display().to_string(),
    }
}

/// What `make` makes of each that `from` gives, until either end goes.
fn made<A: Send + 'static, B: Send + 'static>(
    mut from: mpsc::Receiver<A>,
    make: impl Fn(A) -> B + Send + 'static,
) -> mpsc::Receiver<B> {
    let (sender, receiver) = mpsc::channel(1);
    tokio::spawn(async move {
        loop {
            let next = tokio::select! {
                () = sender.closed() => return,
                next = from.recv() => next,
            };
            let Some(next) = next else { return };
            if sender.send(make(next)).await.is_err() {
                return;
            }
        }
    });
    receiver
}
