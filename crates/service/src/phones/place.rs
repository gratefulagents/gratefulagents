//! The runs on this Mac, as far as a phone may reach into them.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, ensure};
use api::{Code, Error, Result, Update};
use futures_util::future::join_all;
use remote::{Folder, Models, NewRun, Place, Push, Subscription, digest, not_paired, only_in_app};
use runner_core::ByProvider;
use runner_core::event::{Answer, Event};
use runner_core::model;
use runner_core::picture::Picture;
use runner_core::tools::visible;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{AtApp, State};
use crate::db::{self, Db, now};
use crate::worktree::{Source, can_copy, soon};
use crate::{Run, Service, Start, Status, Worktree, checked, lock};

/// How often it is noted that a phone is still there.
const NOTED: Duration = Duration::from_secs(60);
/// How long a phone waits for the models to be listed.
const LISTING: Duration = Duration::from_secs(5);
/// How many folders a phone can choose from.
const FOLDERS: usize = 20;
/// For how many milliseconds the user may touch nothing, with the app in
/// front, and still be there.
const THERE: i64 = 60_000;

pub(super) struct Runs {
    pub service: Service,
    pub state: Arc<State>,
    pub push: Arc<Push>,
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

    /// Start `new` in `folder`, in a copy of that as it is now, or in none.
    async fn begin(&self, folder: Option<&Path>, new: NewRun) -> anyhow::Result<()> {
        let prompt = checked(folder, new.text.into())?;
        let model = new.model.trim().to_owned();
        ensure!(!model.is_empty(), "choose a model");
        let effort = self.service.effort_with(&model, new.effort.as_deref());
        let plain = folder.is_none();
        let create = move |service: Service, workspace: String, worktree: Option<Worktree>| async move {
            let new = db::NewRun {
                id: new.id,
                workspace: &workspace,
                worktree: worktree.as_ref(),
                plain,
                model: &model,
                effort: effort.as_deref(),
                prompt: &prompt,
                background: String::new(),
            };
            service.0.db.create(new).await
        };
        let Some(folder) = folder else {
            let create = |workspace| create(self.service.clone(), workspace, None);
            self.service.run_without_folder(create).await?;
            return Ok(());
        };
        if new.copy {
            let create = |service, workspace, copy| create(service, workspace, Some(copy));
            let source = Source::Desktop(Start::Folder);
            let started = self.service.run_in_copy(folder, source, |_| {}, create);
            started.await?;
        } else {
            let workspace = folder.to_str().context("its name is not valid text")?;
            let run = create(self.service.clone(), workspace.to_owned(), None).await?;
            self.service.launch(&run, CancellationToken::new());
        }
        Ok(())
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

    async fn models(&self) -> Result<Models> {
        let available = ByProvider::new(|provider| self.service.signed_in(provider));
        if !available.chatgpt && !available.claude {
            let message = "Sign in to ChatGPT or Claude Code in gratefulagents on your Mac first.";
            return Err(Error::new(Code::SignedOut, message));
        }
        let defaults = self.service.defaults().map_err(failed)?;
        let model = self.service.available_model(defaults.model()).to_owned();
        // Listing them goes on if it takes longer, and is done the next time.
        let service = self.service.clone();
        let listing = tokio::spawn(async move { service.models().await });
        let listed = match tokio::time::timeout(LISTING, listing).await {
            Ok(Ok(Ok(listed))) => listed,
            _ => Vec::new(),
        };
        Ok(Models {
            list: model::choices(&listed, &available, &model),
            model,
            effort: defaults.effort,
        })
    }

    async fn folders(&self) -> Result<Vec<Folder>> {
        let runs = self.service.0.db.runs().await.map_err(failed)?;
        let last = used(&runs).into_iter().enumerate();
        let last = last.filter(|(at, folder)| *at < FOLDERS || folder.is_none());
        let found = join_all(last.map(|(_, folder)| look(folder, &runs))).await;
        Ok(found.into_iter().flatten().collect())
    }

    async fn start(&self, new: NewRun) -> Result<()> {
        let bad = |_| Error::new(Code::BadRequest, "A run’s id must be a UUID.");
        let id = Uuid::parse_str(&new.id).map_err(bad)?.to_string();
        let there = async || Ok(self.service.0.db.run(&id).await.map_err(failed)?.is_some());
        if there().await? {
            return Ok(());
        }
        let runs = self.service.0.db.runs().await.map_err(failed)?;
        let mut folders = used(&runs).into_iter();
        let folder = folders.find(|folder| folder.map(short) == new.folder);
        let folder = folder.ok_or_else(|| {
            let message = "No run worked in that folder before. Start the first one on your Mac.";
            Error::new(Code::Forbidden, message)
        })?;
        let new = NewRun {
            id: id.clone(),
            ..new
        };
        let started = self.begin(folder, new).await;
        // Or the same one was on its way, as its phone sent it again.
        if started.is_err() && there().await? {
            return Ok(());
        }
        started.map_err(failed)
    }

    async fn choose(&self, run: &str, model: Option<&str>, effort: Option<&str>) -> Result<()> {
        let now = self.run(run).await?;
        let chosen = match model {
            Some(model) => {
                let effort = effort.or(now.effort.as_deref());
                let effort = self.service.effort_with(model.trim(), effort);
                let chosen = self.service.set_run_choice(run, model, effort.as_deref());
                chosen.await
            }
            None => {
                let effort = effort.unwrap_or_default();
                self.service.set_run_effort(run, effort).await
            }
        };
        chosen.map_err(|error| Error::new(Code::BadRequest, format!("{error:#}")))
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
        let now = self.run(run).await?;
        // For one that rests it would stop the commands it left running, which
        // a phone says nothing of.
        if at_work(&now) {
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

    fn push(&self) -> &Push {
        &self.push
    }

    async fn subscribe(&self, id: &str, to: Option<&Subscription>) -> Result<()> {
        let to = to.map(serde_json::to_string).transpose().map_err(failed)?;
        // A browser that was let in anew is not told twice.
        let kept =
            "UPDATE phones SET push = CASE id WHEN $1 THEN $2 END WHERE id = $1 OR push = $2";
        let kept = sqlx::query(kept).bind(id).bind(to);
        kept.execute(self.pool()).await.map_err(failed)?;
        Ok(())
    }

    async fn subscribed(&self) -> Result<Vec<(String, Subscription)>> {
        let phones = sqlx::query_as("SELECT id, push FROM phones WHERE push IS NOT NULL");
        let phones: Vec<(String, String)> = phones.fetch_all(self.pool()).await.map_err(failed)?;
        let read = |(id, to): (String, String)| Some((id, serde_json::from_str(&to).ok()?));
        Ok(phones.into_iter().filter_map(read).collect())
    }

    async fn seen(&self) -> bool {
        let at = now();
        let mut said = self.state.at_app.subscribe();
        loop {
            let AtApp {
                in_front,
                touched_at,
            } = *said.borrow_and_update();
            if !in_front {
                return false;
            }
            // They may have left it like that.
            let left = (touched_at + THERE - now()).clamp(0, THERE);
            let more = timeout(Duration::from_millis(left as u64), said.changed());
            if more.await.is_err() {
                return false;
            }
            if said.borrow().touched_at > at {
                return true;
            }
        }
    }
}

fn listed(run: Run) -> remote::Run {
    remote::Run {
        project: run.folder().map(name).unwrap_or_default(),
        folder: short(Path::new(&run.workspace)),
        status: run.status.into(),
        asks: run.status == Status::Asking || run.status == Status::Running && run.asks.is_some(),
        id: run.id,
        title: run.title,
        model: run.model,
        effort: run.effort,
        updated_at: run.updated_at,
    }
}

fn at_work(run: &Run) -> bool {
    matches!(run.status, Status::Running | Status::Asking)
}

/// The folders that `runs` worked in, each once, in their order. None stands
/// for no folder, which there is in any case.
fn used(runs: &[Run]) -> Vec<Option<&Path>> {
    let mut folders = Vec::new();
    for folder in runs.iter().map(Run::folder).chain([None]) {
        if !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    folders
}

/// What a phone is told of `folder`, which some of `runs` worked in, if it is
/// still there.
async fn look(folder: Option<&Path>, runs: &[Run]) -> Option<Folder> {
    let Some(folder) = folder else {
        return Some(Folder::none());
    };
    let (there, copies) = tokio::join!(soon(tokio::fs::metadata(folder)), can_copy(folder));
    there?.ok().filter(|there| there.is_dir())?;
    // Their ids are in the order they were started.
    let here = runs.iter().filter(|run| run.folder() == Some(folder));
    let last = here.max_by(|one, other| one.id.cmp(&other.id))?;
    let shares = |run: &Run| {
        // One can be in a part of what the other has.
        let inside = |other: &Path| other.starts_with(folder) || folder.starts_with(other);
        run.folder().is_some_and(inside) && run.worktree.is_none() && at_work(run)
    };
    Some(Folder {
        name: name(folder),
        path: Some(short(folder)),
        copies,
        copy: copies && last.worktree.is_some(),
        busy: runs.iter().any(shares),
    })
}

/// What the user calls `folder`.
fn name(folder: &Path) -> String {
    let name = folder.file_name().map(|name| name.to_string_lossy());
    name.map_or_else(|| short(folder), |name| visible(&name))
}

/// `path` with the home folder as `~`.
fn short(path: &Path) -> String {
    let inside = dirs::home_dir().and_then(|home| path.strip_prefix(home).ok());
    visible(&match inside {
        Some(inside) => format!("~/{}", inside.display()),
        None => path.display().to_string(),
    })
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
