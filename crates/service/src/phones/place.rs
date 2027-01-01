//! The runs on this Mac, as far as a phone may reach into them.

use std::collections::{HashMap, HashSet};
use std::future::{Future, ready};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, ensure};
use api::automation::{self, Repeat, Spec, Target};
use api::{Code, Error, Result, Update};
use futures_util::future::join_all;
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use remote::{
    Automation, COOKIE, Commit, Decision, Folder, Gist, Models, NewRun, Pin, Place, Project, Push,
    Shipping, Subscription, ToCommit, ToPush, Undoing, digest, not_paired, only_in_app,
};
use runner_core::changes::Changes;
use runner_core::event::{Answer, Event};
use runner_core::github::SITE;
use runner_core::model::{self, Allowance};
use runner_core::picture::{Message, Picture};
use runner_core::project::{self, Listing};
use runner_core::sandbox::REMOTE_PORTS;
use runner_core::told::subagents::Subagents;
use runner_core::tools::visible;
use runner_core::words::sentence;
use runner_core::{ByProvider, Provider};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::State;
use crate::db::{self, Db, now};
use crate::project::is_in;
use crate::ship::CHANGED;
use crate::worktree::{Source, can_copy, soon};
use crate::{Run, Service, Start, Status, Worktree, checked, committed, lock, stayed};

/// How often it is noted that a phone is still there.
const NOTED: Duration = Duration::from_secs(60);
/// How long a phone waits for the models to be listed.
const LISTING: Duration = Duration::from_secs(5);
/// How many of the folders used last a phone can choose from, beside those of
/// projects, and how many are looked at at once.
const FOLDERS: usize = 20;
/// Of how many runs, the latest, it is told what each does or said last.
const SAY: usize = 100;

pub(super) struct Runs {
    pub service: Service,
    pub state: Arc<State>,
    pub push: Arc<Push>,
    pub name: String,
    pub user: Option<String>,
    /// Where phones come in.
    pub port: u16,
    /// Cancelled once no phone is let in any more.
    pub stop: CancellationToken,
    pub gists: Arc<Gists>,
}

/// What each run does or said last.
#[derive(Default)]
pub(super) struct Gists(Mutex<HashMap<String, Known>>);

#[derive(Clone)]
struct Known {
    /// When the run had changed by then, and whether it was at work.
    was: (i64, bool),
    says: Option<String>,
}

impl Gists {
    async fn of(&self, run: &Run, db: &Db) -> Option<String> {
        let now = (run.updated_at, at_work(run));
        let known = lock(&self.0).get(&run.id).cloned();
        if let Some(known) = known.as_ref().filter(|known| known.was == now) {
            return known.says.clone();
        }
        let says = gist(run, db).await;
        let says = says.or(known.and_then(|known| known.says));
        let known = Known {
            was: now,
            says: says.clone(),
        };
        lock(&self.0).insert(run.id.clone(), known);
        says
    }
}

/// What `run` does now, or did or said last.
pub(super) async fn gist(run: &Run, db: &Db) -> Option<String> {
    // Subagents can save a lot while the run's own agent waits for them.
    let mut last = sqlx::query_scalar(
        "SELECT body FROM events
         WHERE run_id = $1 AND body NOT LIKE '{\"type\":\"subagent\",%'
            AND seq > (SELECT MAX(seq) FROM events WHERE run_id = $1) - 500
         ORDER BY seq DESC LIMIT 50",
    )
    .bind(&run.id)
    .fetch(db.pool());
    let mut gist = Gist::new(at_work(run));
    while let Ok(Some(body)) = last.try_next().await {
        let body: String = body;
        let event = serde_json::from_str(&body).ok();
        if let Some(says) = event.and_then(|event| gist.take(&event)) {
            return Some(says);
        }
    }
    None
}

fn failed(error: impl std::fmt::Display) -> Error {
    let message = format!("Your Mac could not do that: {error:#}");
    Error::new(Code::Internal, message)
}

/// For what says by itself what the user can do about it.
fn refused(error: anyhow::Error) -> Error {
    Error::new(Code::BadRequest, sentence(&format!("{error:#}")))
}

impl Runs {
    fn pool(&self) -> &sqlx::SqlitePool {
        self.service.0.db.pool()
    }

    async fn run(&self, id: &str) -> Result<Run> {
        let run = self.service.0.db.run(id).await.map_err(failed)?;
        run.ok_or_else(|| Error::new(Code::NotFound, "This run is no longer on your Mac."))
    }

    async fn accounts(&self) -> ByProvider<bool> {
        let checks = Provider::ALL.map(async |p| (p, self.service.check_signed_in(p).await));
        let mut available = ByProvider::default();
        for (provider, signed_in) in join_all(checks).await {
            available[provider] = signed_in;
        }
        available
    }

    /// A phone may still show the models from before the user signed out.
    /// Leave the message in the composer rather than start a doomed turn.
    async fn require_sign_in(&self, model: &str) -> Result<()> {
        if !model::valid_id(model) {
            return Err(Error::new(Code::BadRequest, "Choose a model."));
        }
        let provider = Provider::for_model(model);
        if self.service.check_signed_in(provider).await {
            return Ok(());
        }
        let name = provider.name();
        let message = format!("Sign in to {name} on your Mac, or choose another model.");
        Err(Error::new(Code::SignedOut, message))
    }

    /// Start `new` in `folder`, in a copy of that as it is now, or in none. A
    /// folder says by itself which project it is in.
    async fn begin(&self, folder: Option<&Path>, new: NewRun) -> anyhow::Result<()> {
        let prompt = checked(folder, new.prompt)?;
        let model = new.model.trim().to_owned();
        ensure!(!model.is_empty(), "choose a model");
        let effort = self.service.effort_with(&model, new.effort.as_deref());
        let plain = folder.is_none();
        let project = new.project.filter(|_| plain);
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
                project: project.as_deref(),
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

    fn user(&self) -> Option<String> {
        self.user.clone()
    }

    fn cookie(&self) -> String {
        match self.port {
            // Phones have it by that name from when there was only this port.
            port if port == *REMOTE_PORTS.start() => COOKIE.into(),
            port => format!("{COOKIE}-{port}"),
        }
    }

    async fn watch_runs(&self) -> Result<mpsc::Receiver<Vec<remote::Run>>> {
        let (service, gists) = (self.service.clone(), self.gists.clone());
        let listed = move |runs: Vec<Run>| {
            let (service, gists) = (service.clone(), gists.clone());
            async move {
                // Most have a folder, and no conversation gave them work.
                let projects = match runs.iter().any(|run| run.project.is_some()) {
                    true => service.projects().await.unwrap_or_default(),
                    false => Vec::new(),
                };
                let goes_on = |run: &&Run| api::Status::from(run.status).goes_on();
                let steered = runs.iter().filter(|run| run.coordinator).filter(goes_on);
                let steered: HashSet<_> = steered.filter_map(|run| run.project.clone()).collect();
                let mut listed = Vec::new();
                for (at, run) in runs.into_iter().enumerate() {
                    let says = match at < SAY {
                        true => gists.of(&run, &service.0.db).await,
                        false => None,
                    };
                    let mut projects = projects.iter();
                    let project = projects.find(|p| is_in(&run, &p.id, &p.workspaces));
                    let steers = project.is_some_and(|project| steered.contains(&project.id));
                    listed.push(told(run, says, project, steers));
                }
                listed
            }
        };
        Ok(made(self.service.watch_runs(), listed))
    }

    async fn watch_run(&self, run: &str) -> Result<mpsc::Receiver<Update>> {
        self.run(run).await?;
        let updates = self.service.watch_run(run, 0);
        Ok(made(updates, |update| ready(Update::from(update))))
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
        let available = self.accounts().await;
        if !available.any() {
            let message = "Sign in to ChatGPT, Claude Code, or GitHub Copilot \
                           in gratefulagents on your Mac first.";
            return Err(Error::new(Code::SignedOut, message));
        }
        let defaults = self.service.defaults().map_err(failed)?;
        let model = Service::model_with(defaults.model(), |p| available[p]).to_owned();
        // Listing them goes on if it takes longer, and is done the next time.
        let service = self.service.clone();
        let accounts = available.clone();
        let listing = tokio::spawn(async move { service.list_available(&accounts, false).await });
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
        let projects = self.service.projects().await.map_err(failed)?;
        let offered = offered(&runs, &projects).into_iter();
        let looks: Vec<_> = offered.map(|folder| look(folder, &runs)).collect();
        let found: Vec<_> = stream::iter(looks).buffered(FOLDERS).collect().await;
        Ok(found.into_iter().flatten().collect())
    }

    async fn start(&self, new: NewRun) -> Result<()> {
        let bad = |_| Error::new(Code::BadRequest, "A run’s id must be a UUID.");
        let id = Uuid::parse_str(&new.id).map_err(bad)?.to_string();
        let there = async || Ok(self.service.0.db.run(&id).await.map_err(failed)?.is_some());
        if there().await? {
            return Ok(());
        }
        self.require_sign_in(&new.model).await?;
        let runs = self.service.0.db.runs().await.map_err(failed)?;
        let projects = self.service.projects().await.map_err(failed)?;
        let own = owned(&projects).into_iter().map(Some);
        let mut folders = used(&runs).into_iter().chain(own);
        let folder = folders.find(|folder| folder.map(short) == new.folder);
        let folder = folder.ok_or_else(|| {
            let message = "No run worked in that folder before, and it is in no project. \
                           Start the first one on your Mac.";
            Error::new(Code::Forbidden, message)
        })?;
        if let Some(project) = new.project.as_deref().filter(|_| folder.is_none()) {
            self.service.project_by_id(project).await.map_err(refused)?;
        }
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
        chosen.map_err(refused)
    }

    async fn send(&self, run: &str, message: Message) -> Result<()> {
        let now = self.run(run).await?;
        self.require_sign_in(&now.model).await?;
        let sent = self.service.send_message(run, message).await;
        sent.map_err(refused)
    }

    async fn read_now(&self, run: &str) -> Result<()> {
        self.run(run).await?;
        self.service.read_now(run).await.map_err(failed)
    }

    async fn unsend(&self, run: &str, at: usize, text: &str) -> Result<Option<Message>> {
        self.run(run).await?;
        self.service.unsend(run, at, text).await.map_err(failed)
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
        // For one that rests it would stop the commands it left running, each
        // of which has a Stop of its own.
        if at_work(&now) {
            self.service.cancel_run(run).await.map_err(failed)?;
        }
        Ok(())
    }

    async fn rename(&self, run: &str, name: &str) -> Result<()> {
        self.run(run).await?;
        self.service.rename_run(run, name).await.map_err(refused)
    }

    async fn saw(&self, run: &str) -> Result<()> {
        self.service.saw(run).await.map_err(failed)
    }

    async fn tell_subagent(&self, run: &str, call: &str, text: &str) -> Result<()> {
        let now = self.run(run).await?;
        let mut subagents = Subagents::default();
        for event in self.events(run).await? {
            subagents.saved(&event, None);
        }
        // It goes on with what it started with, whatever the run uses by now.
        let own = subagents.get(call).map(|one| one.provider(&now.model));
        if let Some(provider) = own
            && !self.service.check_signed_in(provider).await
        {
            let name = provider.name();
            let message = format!("Sign in to {name} on your Mac to message this subagent.");
            return Err(Error::new(Code::SignedOut, message));
        }
        let told = self.service.message_subagent(run, call, text).await;
        told.map_err(refused)
    }

    async fn stop_subagent(&self, run: &str, call: &str) -> Result<()> {
        self.run(run).await?;
        let stopped = self.service.stop_subagent(run, call).await;
        stopped.map_err(failed)
    }

    async fn rename_subagent(&self, run: &str, call: &str, name: &str) -> Result<()> {
        self.run(run).await?;
        let renamed = self.service.rename_subagent(run, call, name).await;
        renamed.map_err(refused)
    }

    async fn printed(&self, run: &str, call: &str) -> Result<Option<String>> {
        self.service.printed(run, call).await.map_err(failed)
    }

    async fn stop_command(&self, run: &str, session: u32) -> Result<()> {
        self.run(run).await?;
        let stopped = self.service.stop_command(run, session).await;
        stopped.map_err(failed)
    }

    async fn undoing(&self, run: &str) -> Result<Undoing> {
        self.run(run).await?;
        let undoing = self.service.undoing(run).await.map_err(refused)?;
        Ok(Undoing {
            from: undoing.from,
            about: visible(&undoing.told()),
        })
    }

    async fn undo(&self, run: &str, from: i64) -> Result<Message> {
        if self.undoing(run).await?.from != from {
            let message = "The run went on meanwhile, so nothing was undone. Look at it again.";
            return Err(Error::new(Code::Conflict, message));
        }
        self.service.undo(run, from).await.map_err(refused)
    }

    async fn redo(&self, run: &str) -> Result<Option<String>> {
        self.run(run).await?;
        let files = self.service.redo(run).await.map_err(refused)?;
        Ok(stayed(&files).map(|told| visible(&told)))
    }

    async fn changes(&self, run: &str) -> Result<Changes> {
        self.run(run).await?;
        self.service.changes(run).await.map_err(refused)
    }

    async fn shipping(&self, run: &str) -> Result<Shipping> {
        self.run(run).await?;
        let shipping = self.service.shipping(run).await.map_err(refused)?;
        let push = shipping.what_pushes().filter(|_| shipping.can_push());
        let push = push.zip(shipping.branch.clone());
        Ok(Shipping {
            told: visible(&shipping.told()),
            commit: shipping.can_commit().then(|| ToCommit {
                about: visible(&shipping.what_commits()),
                files: committed(&shipping).into_iter().cloned().collect(),
                branch: shipping.branch_name.clone().filter(|_| shipping.copy),
            }),
            push: push.map(|(about, branch)| ToPush {
                about: visible(&about),
                branch: visible(&branch),
                shown: pushed(&shipping),
            }),
            pull: compare(&shipping),
        })
    }

    async fn commit(&self, run: &str, commit: Commit) -> Result<()> {
        self.run(run).await?;
        let Commit {
            message,
            branch,
            files,
        } = commit;
        let committed = self
            .service
            .commit(run, &message, branch.as_deref(), &files);
        committed.await.map(drop).map_err(refused)
    }

    async fn push_work(&self, run: &str, shown: &str) -> Result<()> {
        self.run(run).await?;
        let shipping = self.service.shipping(run).await.map_err(refused)?;
        if pushed(&shipping) != shown {
            return Err(Error::new(Code::Conflict, CHANGED));
        }
        // It looks once more itself.
        let pushed = self.service.push(run, &shipping).await;
        pushed.map(drop).map_err(refused)
    }

    async fn usage(&self) -> Vec<(Provider, Result<Allowance>)> {
        let available = self.accounts().await;
        let mine = Provider::ALL.into_iter();
        let mine = mine.filter(|provider| available[*provider]);
        let used = mine.map(async |provider| {
            let used = self.service.limits(provider).await;
            (provider, used.map_err(refused))
        });
        join_all(used).await
    }

    async fn projects(&self) -> Result<Vec<Project>> {
        let runs = self.service.0.db.runs().await.map_err(failed)?;
        let mut projects = Vec::new();
        let all = self.service.projects().await.map_err(failed)?;
        for listed in all.into_iter().filter(|project| !project.archived) {
            let project = self.service.project_by_id(&listed.id).await;
            projects.push(shared(listed.id, project.map_err(failed)?, &runs));
        }
        Ok(projects)
    }

    async fn automations(&self) -> Result<Vec<Automation>> {
        let all = self.service.automations().await.map_err(failed)?;
        let projects = self.service.projects().await.map_err(failed)?;
        let told = |automation| scheduled(automation, &projects);
        Ok(all.into_iter().map(told).collect())
    }

    async fn change_automation(&self, change: automation::Change) -> Result<()> {
        let changed = self.service.change_automation(change).await;
        changed.map_err(|error| error.downcast().unwrap_or_else(refused))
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

    async fn forget(&self, id: &str) -> Result<()> {
        self.state.forget(id, self.pool()).await.map_err(failed)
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
        let kept = "UPDATE phones SET push = CASE id WHEN $1 THEN $2 END WHERE id = $1
                    OR json_extract(push, '$.endpoint') = json_extract($2, '$.endpoint')";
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
            // They may have left it like that.
            let left = said.borrow_and_update().left();
            let more = timeout(Duration::from_millis(left as u64), said.changed());
            if left == 0 || more.await.is_err() {
                return false;
            }
            if said.borrow().touched_at > at {
                return true;
            }
        }
    }
}

/// `run` as a phone is told of it, which `says` this. It is in `project`, if in
/// any, which has a conversation at work or ready for it if that `steers` its
/// runs.
fn told(run: Run, says: Option<String>, project: Option<&Listing>, steers: bool) -> remote::Run {
    // The conversation goes by the project's name already.
    let project = project.filter(|_| !run.coordinator);
    let project = project.map(|project| visible(&project.title()));
    remote::Run {
        project: run.folder().map(name).or(project).unwrap_or_default(),
        folder: short(Path::new(&run.workspace)),
        status: run.status.into(),
        asks: run.status == Status::Asking || run.status == Status::Running && run.asks.is_some(),
        unread: run.unread && !at_work(&run),
        reports: steers && run.delegated,
        says,
        id: run.id,
        title: run.title,
        model: run.model,
        effort: run.effort,
        updated_at: run.updated_at,
        commands: run.commands,
        subagents: run.subagent_names,
    }
}

/// The project `id` as a phone is told of it, with those of `runs` that are in
/// it, beside the one that steers them.
fn shared(id: String, project: project::Project, runs: &[Run]) -> Project {
    let folders = project.workspaces.iter().map(|w| Path::new(&w.location));
    let inside = |run: &&Run| !run.coordinator && is_in(run, &id, &project.workspaces);
    let runs = runs.iter().filter(inside).map(|run| run.id.clone());
    let notes = &project.notes;
    let decisions = notes.decisions.iter().map(|decision| Decision {
        text: visible(&decision.text),
        run: decision.run.clone(),
    });
    let pins = notes.pins.iter().map(|pin| Pin {
        to: visible(pin),
        name: notes.labels.get(pin).map(|name| visible(name)),
    });
    Project {
        name: visible(&project.title()),
        folders: folders.map(short).collect(),
        runs: runs.collect(),
        brief: visible(&notes.brief),
        decisions: decisions.collect(),
        pins: pins.collect(),
        coordinator: project.coordinator.clone(),
        id,
    }
}

/// `automation` as a phone is told of it. It may be for one of `projects`.
fn scheduled(automation: automation::Automation, projects: &[Listing]) -> Automation {
    let Spec {
        name,
        prompt,
        model,
        effort,
        target,
        cron,
        timezone,
    } = automation.spec;
    let mut every = Repeat::describe(&cron);
    if timezone != automation::local_timezone() {
        every.push_str(&format!(", {timezone} time"));
    }
    let copy = matches!(target, Target::Worktree { .. });
    let project = projects.iter().find(|project| target.is_in(project));
    let project = project.map_or("a project".into(), |one| visible(&one.title()));
    let folder = match &target {
        Target::Folder { folder } | Target::Worktree { folder, .. } => {
            Some(short(Path::new(folder)))
        }
        Target::InProject { .. } => Some(project),
        Target::Project { .. } => Some(format!("The conversation of {project}")),
        Target::Empty | Target::Repository { .. } => None,
    };
    Automation {
        id: automation.id,
        version: automation.version,
        name: visible(&name),
        prompt: visible(&prompt),
        every: visible(&every),
        folder,
        copy,
        model,
        effort,
        next_at: automation.next_at,
        rests: target.archived(projects).is_some(),
        problem: automation.last_error.map(|error| visible(&error)),
        recent: automation.recent,
    }
}

fn at_work(run: &Run) -> bool {
    matches!(run.status, Status::Running | Status::Asking)
}

/// What pushing `shipping` would send where.
fn pushed(shipping: &crate::Shipping) -> String {
    digest(&format!(
        "{:?}",
        (&shipping.branch, &shipping.remote, &shipping.head)
    ))
}

/// The page on GitHub to open a pull request of the work on.
fn compare(shipping: &crate::Shipping) -> Option<String> {
    let name = shipping.github().filter(|_| shipping.can_pull())?;
    let (base, branch) = (shipping.base.as_ref()?, shipping.branch.as_ref()?);
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./".contains(c);
    let there = [&name, base, branch]
        .into_iter()
        .all(|part| part.chars().all(plain));
    there.then(|| format!("{SITE}/{name}/compare/{base}...{branch}?expand=1"))
}

/// The folders that `runs` worked in, each once, in their order. None stands
/// for no folder, which there is in any case. A conversation works nowhere.
fn used(runs: &[Run]) -> Vec<Option<&Path>> {
    let mut folders = Vec::new();
    let work = runs.iter().filter(|run| !run.coordinator);
    for folder in work.map(Run::folder).chain([None]) {
        if !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    folders
}

/// The folders to choose from, as [`used`]: the last few, and all that are in
/// one of the `projects`. Where no run worked yet is last, as no folder is the
/// usual one until one does.
fn offered<'a>(runs: &'a [Run], projects: &'a [Listing]) -> Vec<Option<&'a Path>> {
    let (used, own) = (used(runs), owned(projects));
    let is_own = |folder: &Path| own.contains(&folder);
    let last = used.iter().copied().enumerate();
    let last = last.filter(|(at, folder)| *at < FOLDERS || folder.is_none_or(is_own));
    let new = own.iter().copied().map(Some);
    let new = new.filter(|folder| !used.contains(folder));
    last.map(|(_, folder)| folder).chain(new).collect()
}

/// The folders that the user gave to the `projects` in use, each once.
fn owned(projects: &[Listing]) -> Vec<&Path> {
    let mut folders = Vec::new();
    let active = projects.iter().filter(|project| !project.archived);
    for workspace in active.flat_map(|project| &project.workspaces) {
        let folder = Path::new(&workspace.location);
        if !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    folders
}

/// What a phone is told of `folder`, which some of `runs` may have worked in,
/// if it is still there.
async fn look(folder: Option<&Path>, runs: &[Run]) -> Option<Folder> {
    let Some(folder) = folder else {
        return Some(Folder::none());
    };
    let (there, copies) = tokio::join!(soon(tokio::fs::metadata(folder)), can_copy(folder));
    there?.ok().filter(|there| there.is_dir())?;
    // Their ids are in the order they were started.
    let here = runs.iter().filter(|run| run.folder() == Some(folder));
    let last = here.max_by(|one, other| one.id.cmp(&other.id));
    let shares = |run: &Run| {
        // One can be in a part of what the other has.
        let inside = |other: &Path| other.starts_with(folder) || folder.starts_with(other);
        run.folder().is_some_and(inside) && run.worktree.is_none() && at_work(run)
    };
    Some(Folder {
        name: name(folder),
        path: Some(short(folder)),
        copies,
        copy: copies && last.is_some_and(|last| last.worktree.is_some()),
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
fn made<A: Send + 'static, B: Send + 'static, F: Future<Output = B> + Send>(
    mut from: mpsc::Receiver<A>,
    make: impl Fn(A) -> F + Send + 'static,
) -> mpsc::Receiver<B> {
    let (sender, receiver) = mpsc::channel(1);
    tokio::spawn(async move {
        loop {
            let next = tokio::select! {
                () = sender.closed() => return,
                next = from.recv() => next,
            };
            let Some(next) = next else { return };
            let made = make(next).await;
            if sender.send(made).await.is_err() {
                return;
            }
        }
    });
    receiver
}
