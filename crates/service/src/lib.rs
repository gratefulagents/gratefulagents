//! Logins, runs and their history: everything behind the user interface.
//!
//! The desktop app calls [`Service`] directly. Its runs work in a process of
//! their own, which outlasts the app ([`background`]). In the cloud a server
//! offers the same methods over the network, with Postgres for the database
//! and a pod for each run, so they deal only in plain data.

mod automations;
mod background;
pub mod catalog;
mod changes;
mod claude_import;
mod credentials;
mod db;
mod git;
mod mcp;
mod moving;
mod past;
pub mod phones;
mod plain;
mod project;
mod rules;
mod setup;
mod ship;
mod slack;
mod undo;
mod worktree;

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rig_core::http_client::DynHttpClient;
use rig_core::providers::auth::AuthContext;
use runner_core::agent::Agent;
use runner_core::commands::{Commands, Connection, printed, stopped_by_user, stopped_one};
use runner_core::computer::Window;
use runner_core::event::{
    Answer, Event, Image, Live, Outcome, Sender, kept, last_own, said, to_subagent,
};
use runner_core::login::Login;
use runner_core::mcp::{Allowed, Servers};
use runner_core::model::{self, Allowance, ModelChoice, RunModel};
use runner_core::picture::{Message, Picture};
use runner_core::sandbox::Sandbox;
use runner_core::setup::Setup;
use runner_core::subagents::{self, Stops};
use runner_core::tools::Tools;
use runner_core::{ByProvider, Provider, RejectedToken, Tokens};
use tokio::sync::{Notify, broadcast, mpsc};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use background::Background;
pub use background::{
    ComputerUse, DesktopRequest, LINGER, Server, WindowSession, WindowTurn, hand_over,
    offer_background, serve, serve_with_slack, start_background,
};
pub use claude_import::ClaudeSession;
pub use credentials::Credentials;
use db::Db;
pub use db::{Run, Status};
pub use mcp::{McpServer, project_file};
pub use moving::{Arriving, Leaving, https_of};
pub use setup::Opener;
pub use setup::inspect_prompt;
pub use ship::{Remote, Shipping, committed};
pub use undo::{Undoing, stayed};
pub use worktree::{Kept, Start, Starts, Unsaved, Worktree};

/// The name of our folder among those of other apps.
const HOME: &str = "grateful-next";
/// How long a run that is being deleted has to stop.
const STOP_TIME: Duration = Duration::from_secs(10);

/// What [`Service::watch_run`] reports, in order.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Update {
    /// An event was saved, at `at` in milliseconds since 1970 if that is
    /// known. Any live text before it is now part of it, unless it is of a
    /// subagent, which works beside the agent.
    Saved {
        seq: i64,
        event: Event,
        at: Option<i64>,
    },
    /// Progress that is not saved yet.
    Live(Live),
    /// The messages the agent has not read yet, with their images only
    /// counted, replacing any reported before. The first of these, which can
    /// be empty, comes once all that was saved before has.
    Waiting(Vec<String>),
}

impl From<Update> for api::Update {
    fn from(update: Update) -> Self {
        match update {
            Update::Saved { seq, event, at } => Self::Saved { seq, event, at },
            Update::Live(live) => Self::Live(live),
            Update::Waiting(texts) => Self::Waiting(texts),
        }
    }
}

/// Where runs here get their access tokens instead of from the
/// sign-in kept here: a server that keeps the sign-in for this machine.
pub trait TokenSource: Send + Sync + 'static {
    /// The last status the server reported, without asking it for a token.
    fn signed_in(&self) -> bool {
        true
    }

    /// A phone can ask even when the app isn't running to watch the server.
    fn check_signed_in(&self) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(async { self.signed_in() })
    }

    /// Ask the server for usage, not for the GitHub grant it needs to read it.
    fn copilot_limits(&self) -> Pin<Box<dyn Future<Output = Result<Allowance>> + Send + '_>> {
        Box::pin(async { anyhow::bail!("The server cannot check Copilot usage.") })
    }

    fn access_token(
        &self,
        rejected: Option<RejectedToken>,
    ) -> Pin<Box<dyn Future<Output = Result<AuthContext>> + Send + '_>>;
}

#[derive(Clone)]
pub struct Service(Arc<Inner>);

struct Inner {
    db: Db,
    home: PathBuf,
    /// Where the folders made for runs are, most of them copies.
    copies: PathBuf,
    http: DynHttpClient,
    login: ByProvider<Login>,
    tokens: ByProvider<Mutex<Option<Arc<dyn TokenSource>>>>,
    running: Mutex<HashMap<String, Arc<Running>>>,
    /// The MCP servers of each run that is working or asking.
    servers: Mutex<HashMap<String, (Arc<Servers>, Allowed)>>,
    /// Desktops offering the picker, and the window shared for each turn.
    pickers: AtomicUsize,
    windows: Mutex<HashMap<String, Arc<Window>>>,
    /// The commands each run left running, which outlast its turns.
    commands: Mutex<HashMap<String, Arc<Commands>>>,
    /// Those started to see how they are.
    checks: Mutex<Vec<Weak<Servers>>>,
    /// Runs borrow the owner's Slack sign-in, never the bot credentials. By
    /// project, with the one for all other runs as none.
    slack: Mutex<HashMap<String, Arc<slack::Personal>>>,
    /// Model lists are private to the account that requested them.
    models: model::Catalog,
    signals: broadcast::Sender<Signal>,
    schedule_changed: Notify,
    tasks: TaskTracker,
    /// Cancelled when the app ends.
    closing: CancellationToken,
    /// A helper that lost its macOS session must not pass it to new commands.
    connection: Connection,
    /// How a page the user has to see opens.
    opener: Mutex<Opener>,
    /// The process agents work in, if not this one. Then what is theirs
    /// above stays empty here.
    background: Option<Background>,
    /// Held for as long as the service is open, if its agents work in it.
    _lock: Option<File>,
}

#[derive(Default)]
struct Running {
    cancel: CancellationToken,
    /// Only the Mac app that sent this message can serve the reviewer's request.
    desktop: Mutex<Option<WindowSession>>,
    /// Also interrupts a request that has already taken the socket.
    desktop_closed: CancellationToken,
    /// The reply being written, for anyone who starts watching midway.
    reply: Mutex<Reply>,
    /// The agent left the run waiting for the user's answer.
    asking: AtomicBool,
    /// The subagents the user stopped alone.
    stops: Stops,
    /// The user wrote to the run or to one of its subagents.
    wrote: Notify,
    /// They want it read now.
    hurried: Notify,
    /// Cancelled once the agent is done and nothing of it is left.
    over: CancellationToken,
}

#[derive(Clone, Default)]
struct Reply {
    /// The number of the last event saved before this reply, not counting
    /// those of subagents. Text that comes after a later event is part of
    /// something already saved.
    after: i64,
    text: String,
    /// The model's summary of its thinking, which comes before the text.
    thinking: String,
}

#[derive(Clone)]
struct Signal {
    run: String,
    /// Progress to pass on, or none when the database has something new.
    live: Option<(i64, Live)>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Service {
    /// Open the data in `home`, creating it if needed, with agents working in
    /// this process. Only one process may have it open so, because opening it
    /// ends whatever was left running. Apps use [`Service::attach`].
    pub async fn open(home: &Path, http: DynHttpClient) -> Result<Self> {
        create_private(home).with_context(|| format!("could not create {}", home.display()))?;
        let lock = File::create(home.join("lock"))?;
        if lock.try_lock().is_err() {
            return Err(Busy(home.to_owned()).into());
        }
        let db = Db::open(&home.join("grateful.db")).await?;
        db.interrupt_running().await?;
        let due = db.reports_due().await?;
        let service = Self::with(home, http, db, Some(lock), None);
        service.clear_up().await?;
        for run in due {
            service.report(&run).await;
        }
        Ok(service)
    }

    fn with(
        home: &Path,
        http: DynHttpClient,
        db: Db,
        lock: Option<File>,
        background: Option<Background>,
    ) -> Self {
        Self(Arc::new(Inner {
            db,
            home: home.to_owned(),
            copies: worktree::copies_in(home),
            login: ByProvider::new(|provider| Login::open(provider, home, http.clone())),
            tokens: ByProvider::default(),
            models: model::Catalog::new(http.clone()),
            http,
            running: Mutex::default(),
            servers: Mutex::default(),
            pickers: AtomicUsize::new(0),
            windows: Mutex::default(),
            commands: Mutex::default(),
            checks: Mutex::default(),
            slack: Mutex::default(),
            signals: broadcast::channel(4096).0,
            schedule_changed: Notify::new(),
            tasks: TaskTracker::new(),
            closing: CancellationToken::new(),
            connection: Connection::default(),
            opener: Mutex::new(Arc::new(setup::browse)),
            background,
            _lock: lock,
        }))
    }

    pub fn login(&self, provider: Provider) -> &Login {
        &self.0.login[provider]
    }

    /// Have runs here get their access tokens from `source`, or with None
    /// from the sign-in kept here again. Runs under way switch at their next
    /// model call.
    pub fn set_tokens(&self, provider: Provider, source: Option<Arc<dyn TokenSource>>) {
        *lock(&self.0.tokens[provider]) = source;
    }

    pub fn signed_in(&self, provider: Provider) -> bool {
        let source = lock(&self.0.tokens[provider]).clone();
        source.map_or_else(
            || self.login(provider).is_signed_in(),
            |source| source.signed_in(),
        )
    }

    async fn check_signed_in(&self, provider: Provider) -> bool {
        let source = lock(&self.0.tokens[provider]).clone();
        match source {
            Some(source) => source.check_signed_in().await,
            None => self.login(provider).is_signed_in(),
        }
    }

    pub async fn models(&self) -> Result<Vec<ModelChoice>> {
        self.list_models(false).await
    }

    pub async fn list_models(&self, refresh: bool) -> Result<Vec<ModelChoice>> {
        let available = ByProvider::new(|p| self.signed_in(p));
        self.list_available(&available, refresh).await
    }

    async fn list_available(
        &self,
        available: &ByProvider<bool>,
        refresh: bool,
    ) -> Result<Vec<ModelChoice>> {
        let tokens = RunTokens(self.0.clone());
        self.0
            .models
            .list(available, refresh, |p, rejected| {
                tokens.access_token(p, rejected)
            })
            .await
    }

    /// For a server with a sign-in different from the one runs here use.
    pub fn separate_catalog(&self) -> model::Catalog {
        model::Catalog::new(self.0.http.clone())
    }

    /// Select a model for a new run, keeping a custom default whenever
    /// its provider is available.
    pub fn available_model<'a>(&self, preferred: &'a str) -> &'a str {
        Self::model_with(preferred, |p| self.signed_in(p))
    }

    fn model_with(preferred: &str, signed_in: impl Fn(Provider) -> bool) -> &str {
        if !signed_in(Provider::for_model(preferred))
            && let Some(first) = Provider::ALL.into_iter().find(|&p| signed_in(p))
        {
            return first.default_model();
        }
        preferred
    }

    /// What is left of the selected subscription.
    pub async fn limits(&self, provider: Provider) -> Result<Allowance> {
        if provider == Provider::Copilot {
            // As for model calls, a separate sign-in here takes precedence.
            if let Some(login) = self.login(provider).whole().await? {
                return runner_core::copilot::limits(&self.0.http, &login.refresh_token).await;
            }
            let owner = lock(&self.0.tokens[provider])
                .clone()
                .context("No Copilot sign-in here to check usage with.")?;
            return owner.copilot_limits().await;
        }
        let tokens = RunTokens(self.0.clone());
        let access = |rejected| tokens.access_token(provider, rejected);
        model::limits(provider, access, &self.0.http).await
    }

    /// How hard a new run with `model` thinks: the level last chosen, if the
    /// model has it as the models were last listed, else the model's own.
    pub fn effort_for(&self, model: &str) -> Option<String> {
        self.effort_with(model, self.defaults().ok()?.effort.as_deref())
    }

    /// As [`Service::effort_for`], when `wanted` was the level last chosen.
    pub(crate) fn effort_with(&self, model: &str, wanted: Option<&str>) -> Option<String> {
        self.0.models.effort(model, wanted)
    }

    /// Start a run in the directory `workspace`.
    pub async fn create_run(
        &self,
        workspace: &Path,
        model: &str,
        prompt: impl Into<Message>,
    ) -> Result<Run> {
        let model = model.trim();
        ensure!(!model.is_empty(), "choose a model");
        let prompt = checked(Some(workspace), prompt.into())?;
        let workspace = workspace
            .to_str()
            .context("the folder's name is not valid text")?;
        let effort = self.effort_for(model);
        let created = self
            .0
            .db
            .create_run(workspace, model, effort.as_deref(), &prompt, None);
        let run = created.await?;
        self.launch(&run, CancellationToken::new());
        Ok(run)
    }

    /// Say something to a run. A working agent reads it before its next model
    /// call; an idle run starts again.
    pub async fn send_message(&self, run: &str, message: impl Into<Message>) -> Result<()> {
        let message = message.into().checked()?;
        stays(self.0.db.last_event(run).await?.as_ref())?;
        let (event, images) = (message.event(), &message.images);
        match self.0.db.add_input(run, &event, images).await? {
            Some(run) => self.launch(&run, CancellationToken::new()),
            None => self.0.wrote(run),
        }
        Ok(())
    }

    /// Have a working agent read what the user wrote to it now: what it does is
    /// cut short, but for its subagents and the commands it left running.
    /// Does nothing if it has read all of it.
    pub async fn read_now(&self, run: &str) -> Result<()> {
        if let Some(background) = &self.0.background {
            return background.read_now(run).await;
        }
        let waiting = self.0.db.inputs(run).await?;
        let unread = waiting.iter().any(|input| to_subagent(input).is_none());
        if let Some(running) = lock(&self.0.running).get(run)
            && unread
        {
            running.hurried.notify_one();
        }
        Ok(())
    }

    /// Give the user back a message to the agent that it has not read yet: the
    /// one that [`Update::Waiting`] had as `text`, at `at`. None if the agent
    /// has it by now, or is about to as it has nothing else to do.
    pub async fn unsend(&self, run: &str, at: usize, text: &str) -> Result<Option<Message>> {
        let message = self.0.db.unsend(run, at, text).await?;
        if message.is_some() {
            // The reviewer and the subagents may know of it.
            self.0.wrote(run);
        }
        Ok(message)
    }

    /// Say something to the subagent that the call `call_id` of the run
    /// started. At work, it reads it before its next model call. One that
    /// ended wakes up, and goes on with all it knows.
    pub async fn message_subagent(&self, run: &str, call_id: &str, text: &str) -> Result<()> {
        let events = self.0.db.events(run, 0).await?;
        let events: Vec<Event> = events.into_iter().map(|(_, event)| event).collect();
        stays(events.last())?;
        let message = subagents::message(&kept(&events), call_id, text, Sender::User)?;
        self.stopped(run, call_id, false).await?;
        match self.0.db.add_input(run, &message, &[]).await? {
            Some(run) => self.launch(&run, CancellationToken::new()),
            None => self.0.wrote(run),
        }
        Ok(())
    }

    /// The image `id` of the run's, if it has it.
    pub async fn image(&self, run: &str, id: &str) -> Result<Option<Picture>> {
        self.0.db.image(run, id).await
    }

    /// Answer the [`Event::Asked`] a run waits at, with the values it asked
    /// the user to type in. They are kept for the user alone, never in the
    /// run. Does nothing if the run is no longer waiting for that answer.
    pub async fn answer_with(
        &self,
        run: &str,
        call_id: &str,
        answer: Answer,
        values: Vec<(String, String)>,
    ) -> Result<()> {
        if answer != Answer::No && !values.is_empty() {
            let Some(asked) = self.asked_for(run, call_id).await? else {
                return Ok(());
            };
            let values: Vec<(String, Option<String>)> = values
                .into_iter()
                .filter(|(name, value)| asked.contains(name) && !value.trim().is_empty())
                .map(|(name, value)| (name, Some(value.trim().to_owned())))
                .collect();
            self.save_values(&values)?;
        }
        self.answer(run, call_id, answer).await
    }

    /// The names of the values the run asks for with the question about
    /// `call_id`, if that is still open.
    async fn asked_for(&self, run: &str, call_id: &str) -> Result<Option<Vec<String>>> {
        let events = self.0.db.events(run, 0).await?;
        let asked = events.into_iter().rev().find_map(|(_, event)| match event {
            Event::Asked {
                call_id: asked,
                secrets,
                ..
            } if asked == call_id => Some(secrets),
            _ => None,
        });
        let run = self.0.db.run(run).await?;
        let open = run.is_some_and(|run| run.asks.as_deref() == Some(call_id));
        Ok(asked.filter(|_| open))
    }

    /// Answer the [`Event::Asked`] a run waits at. Does nothing if it is no
    /// longer waiting for that. "Always" to a command also saves the rules of
    /// [`runner_core::rules::always`] for its project.
    pub async fn answer(&self, run: &str, call_id: &str, answer: Answer) -> Result<()> {
        if answer == Answer::Always {
            self.save_rules(run, call_id).await?;
        }
        match self.0.db.answer(run, call_id, answer).await? {
            Some(run) => self.launch(&run, CancellationToken::new()),
            // Its agent waits for it while its subagents work.
            None => self.0.wrote(run),
        }
        Ok(())
    }

    /// Stop the subagent that the call `call_id` of the run started, with any
    /// commands it left running, and let the rest go on. Does nothing if it
    /// is not at work.
    pub async fn stop_subagent(&self, run: &str, call_id: &str) -> Result<()> {
        self.stopped(run, call_id, true).await
    }

    /// Whether the user stopped a subagent, as far as the run's agent is
    /// concerned now.
    async fn stopped(&self, run: &str, call_id: &str, stopped: bool) -> Result<()> {
        if let Some(background) = &self.0.background {
            return background.stopped(run, call_id, stopped).await;
        }
        if let Some(running) = lock(&self.0.running).get(run) {
            running.stops.change(call_id, stopped);
        }
        Ok(())
    }

    /// Stop a run's turn, or once it rests, the commands it left running.
    /// Does nothing if it is not working or asking and left none.
    pub async fn cancel_run(&self, run: &str) -> Result<()> {
        if let Some(background) = &self.0.background {
            return background.cancel(run).await;
        }
        self.0.close_window(run);
        let at_work = lock(&self.0.running).get(run).cloned();
        // A cancelled turn can finish before our next query. One Stop must
        // not also stop the commands it left running.
        let before = self.0.db.run(run).await;
        if let Some(running) = &at_work {
            running.cancel.cancel();
        }
        // Nothing works on a run that is asking, so start an agent that has
        // been told to stop: it records how the run ended.
        if let Some(run) = self.0.db.stop_asking(run).await? {
            let stop = CancellationToken::new();
            stop.cancel();
            self.launch(&run, stop);
            return Ok(());
        }
        // Its turn is over once it says so, though its agent may not be gone
        // yet: Stop is then for what it left running.
        let rests = before?.is_some_and(|r| !matches!(r.status, Status::Running | Status::Asking));
        let commands = lock(&self.0.commands).get(run).cloned();
        let Some(commands) = commands.filter(|_| rests) else {
            return Ok(());
        };
        let running = commands.watch().borrow().clone();
        commands.stop().await;
        if !running.is_empty() {
            let stopped = stopped_by_user(&self.all_events(run).await?, &running);
            // If an agent is at work by now, it finds out by itself.
            if let Some(now) = self.0.db.run(run).await?
                && self.0.db.mark(run, &stopped, now.status).await?
            {
                self.0.changed(run);
            }
        }
        Ok(())
    }

    /// Stop the command that goes on as `session` alone, and let the rest go
    /// on. Does nothing if it is over.
    pub async fn stop_command(&self, run: &str, session: u32) -> Result<()> {
        if let Some(background) = &self.0.background {
            return background.stop_command(run, session).await;
        }
        let commands = lock(&self.0.commands).get(run).cloned();
        let Some(commands) = commands else {
            return Ok(());
        };
        if !commands.stop_one(session).await {
            return Ok(());
        }
        // While it works or asks, its agent says so as it goes on.
        if let Some(now) = self.0.db.run(run).await?
            && !matches!(now.status, Status::Running | Status::Asking)
        {
            let stopped = stopped_one(&self.all_events(run).await?, session);
            if self.0.db.mark(run, &stopped, now.status).await? {
                self.0.changed(run);
            }
        }
        Ok(())
    }

    /// The end of what the command of the call `call_id` of the run printed so
    /// far. None if that is not kept.
    pub async fn printed(&self, run: &str, call_id: &str) -> Result<Option<String>> {
        // The id names a folder of ours, so it must be a run's.
        if self.0.db.run(run).await?.is_none() {
            return Ok(None);
        }
        let outputs = self.0.home.join("outputs").join(run);
        let call_id = call_id.to_owned();
        tokio::task::spawn_blocking(move || printed(&outputs, &call_id, &[])).await?
    }

    /// Give a subagent of the run another name, by the call that started it.
    /// An empty one brings back what its agent called it.
    pub async fn rename_subagent(&self, run: &str, call_id: &str, name: &str) -> Result<()> {
        self.0.db.name_subagent(run, call_id, name).await?;
        self.0.changed(run);
        Ok(())
    }

    /// Give a run another name.
    pub async fn rename_run(&self, run: &str, name: &str) -> Result<()> {
        let title = db::title(name.trim());
        ensure!(!title.is_empty(), "give the run a name");
        self.0.db.change_run(run, Some(&title), None, None).await?;
        self.0.changed(run);
        Ok(())
    }

    /// Note that the user looked at `run`, here or on their phone.
    pub async fn saw(&self, run: &str) -> Result<()> {
        if self.0.db.saw(run).await? {
            self.0.changed(run);
        }
        Ok(())
    }

    /// Have a run use `model`. An agent at work goes on with the one it has
    /// until it is done.
    pub async fn set_run_model(&self, run: &str, model: &str) -> Result<()> {
        self.set_run_choice(run, model, None).await
    }

    /// Save both together so a turn cannot start between the two changes.
    pub async fn set_run_choice(&self, run: &str, model: &str, effort: Option<&str>) -> Result<()> {
        let model = model.trim();
        ensure!(model::valid_id(model), "choose a model");
        let effort = effort.map(str::trim);
        ensure!(effort != Some(""), "choose how hard the model thinks");
        self.0.db.change_run(run, None, Some(model), effort).await?;
        self.0.changed(run);
        Ok(())
    }

    /// Have a run's model think as hard as `effort` says, from its next turn
    /// on, as with [`Service::set_run_model`].
    pub async fn set_run_effort(&self, run: &str, effort: &str) -> Result<()> {
        let effort = effort.trim();
        ensure!(!effort.is_empty(), "choose how hard the model thinks");
        self.0.db.change_run(run, None, None, Some(effort)).await?;
        self.0.changed(run);
        Ok(())
    }

    /// Delete a run and all that was saved of it here, stopping it first if
    /// it is at work. What it did in the user's own folder stays as it is. One
    /// made for it, such as a copy, goes with it: without `lose_work` only if
    /// there is nothing [`Service::unsaved`] in it. Does nothing if there is
    /// no such run.
    pub async fn delete_run(&self, run: &str, lose_work: bool) -> Result<()> {
        if let Some(background) = &self.0.background {
            return background.delete(run, lose_work).await;
        }
        // Again if the user set it going meanwhile.
        loop {
            let running = lock(&self.0.running).get(run).cloned();
            let Some(running) = running else { break };
            running.cancel.cancel();
            let stopped = tokio::time::timeout(STOP_TIME, running.over.cancelled());
            if stopped.await.is_err() {
                // It can save nothing more once the run is gone.
                break;
            }
        }
        // Before looking at its work, which they could still change.
        let commands = lock(&self.0.commands).remove(run);
        if let Some(commands) = commands {
            commands.stop().await;
        }
        let found = self.0.db.run(run).await?;
        if let Some(found) = &found
            && let Some(made) = found.made()
        {
            let others = self.0.db.runs().await?;
            let inside = |other: &Run| other.folder().is_some_and(|other| other.starts_with(made));
            let other = others.iter().find(|other| other.id != run && inside(other));
            let (place, work) = match found.plain {
                true => ("folder", "are files in its folder, which goes with it"),
                false => ("copy", "is work in its copy that is on no branch"),
            };
            if let Some(other) = other {
                anyhow::bail!(
                    "Another run, “{}”, works in this one’s {place}. Delete that one first.",
                    other.title
                );
            }
            ensure!(
                lose_work || self.unsaved(run).await?.is_empty(),
                "The run was stopped but not deleted: there {work}. Delete it again to see what \
                 would be lost."
            );
        }
        // A run that asks has kept these.
        let servers = lock(&self.0.servers).remove(run);
        drop(servers);
        if let Some(made) = found.as_ref().and_then(Run::made) {
            self.discard(made).await?;
        }
        if self.0.db.delete_run(run).await? {
            self.0.changed(run);
            let outputs = self.0.home.join("outputs").join(run);
            match std::fs::remove_dir_all(&outputs) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error)
                        .with_context(|| format!("could not delete {}", outputs.display()));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// The runs, newest activity first: now, and again whenever one changes.
    pub fn watch_runs(&self) -> mpsc::Receiver<Vec<Run>> {
        if let Some(background) = &self.0.background {
            return background.watch_runs();
        }
        let (sender, receiver) = mpsc::channel(8);
        let mut signals = self.0.signals.subscribe();
        let inner = self.0.clone();
        tokio::spawn(async move {
            while let Ok(mut runs) = inner.db.runs().await {
                for run in &mut runs {
                    if let Some(commands) = lock(&inner.commands).get(&run.id) {
                        run.commands = commands.watch().borrow().clone();
                    }
                }
                if sender.send(runs).await.is_err() {
                    return;
                }
                loop {
                    tokio::select! {
                        () = sender.closed() => return,
                        signal = signals.recv() => match signal {
                            Ok(Signal { live: Some(_), .. }) => {}
                            Err(broadcast::error::RecvError::Closed) => return,
                            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => break,
                        },
                    }
                }
            }
        });
        receiver
    }

    /// Follow a run from just after the event numbered `after`; 0 is the
    /// start. After a lost connection, carrying on from the last number seen
    /// misses nothing that was saved.
    pub fn watch_run(&self, run: &str, after: i64) -> mpsc::Receiver<Update> {
        if let Some(background) = &self.0.background {
            return background.watch_run(run, after);
        }
        let (sender, receiver) = mpsc::channel(256);
        // Subscribe and copy the reply so far as one step, so no text is
        // missed or repeated.
        let (signals, reply) = match lock(&self.0.running).get(run) {
            Some(running) => {
                let reply = lock(&running.reply);
                (self.0.signals.subscribe(), reply.clone())
            }
            None => (self.0.signals.subscribe(), Reply::default()),
        };
        let (inner, run) = (self.0.clone(), run.to_owned());
        tokio::spawn(async move {
            // Ends when the receiver is dropped or the database fails; the
            // channel closing tells the watcher either way.
            let _ = inner.follow(&run, after, signals, reply, sender).await;
        });
        receiver
    }

    /// Whether `run` has no agent at work, after a moment for one that may
    /// be about to end.
    async fn idle(&self, run: &str) -> Result<bool> {
        if let Some(background) = &self.0.background {
            return background.idle(run).await;
        }
        let running = lock(&self.0.running).get(run).cloned();
        let Some(running) = running else {
            return Ok(true);
        };
        let over = tokio::time::timeout(Duration::from_secs(2), running.over.cancelled());
        Ok(over.await.is_ok())
    }

    /// Whether an agent works here, or a command one left runs, either of
    /// which would end with this process.
    fn busy(&self) -> bool {
        let commands = lock(&self.0.commands);
        let running = commands
            .values()
            .any(|left| !left.watch().borrow().is_empty());
        running || !lock(&self.0.running).is_empty()
    }

    /// Stop every agent here and wait for them to save where they got to.
    /// Those in the background go on.
    pub async fn shutdown(&self) {
        self.0.closing.cancel();
        for running in lock(&self.0.running).values() {
            running.cancel.cancel();
        }
        let commands = std::mem::take(&mut *lock(&self.0.commands));
        let commands: Vec<_> = commands
            .into_values()
            .map(|commands| tokio::spawn(async move { commands.stop().await }))
            .collect();
        self.0.tasks.close();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.0.tasks.wait()).await;
        // Those of runs still asking, too, and any started to check them.
        let checks = std::mem::take(&mut *lock(&self.0.checks));
        let servers = std::mem::take(&mut *lock(&self.0.servers));
        let all = servers
            .into_values()
            .map(|(servers, _)| servers)
            .chain(checks.iter().filter_map(Weak::upgrade));
        all.for_each(|servers| servers.stop());
        for stopped in commands {
            let _ = stopped.await;
        }
    }

    /// The commands `run` left running.
    fn run_commands(&self, run: &str) -> Arc<Commands> {
        let mut all = lock(&self.0.commands);
        if let Some(commands) = all.get(run) {
            return commands.clone();
        }
        let commands = Arc::new(Commands::local(self.0.connection.clone()));
        all.insert(run.to_owned(), commands.clone());
        // A monitor can print between turns. Both channels close on drop.
        let mut running = commands.watch();
        let mut news = commands.notifications();
        let (inner, run) = (Arc::downgrade(&self.0), run.to_owned());
        tokio::spawn(async move {
            loop {
                let wake = tokio::select! {
                    Ok(()) = running.changed() => false,
                    Ok(()) = news.changed() => true,
                    else => return,
                };
                let Some(inner) = inner.upgrade() else { return };
                if wake {
                    Self(inner).wake(&run).await;
                } else {
                    inner.changed(&run);
                }
            }
        });
        commands
    }

    /// Resume a finished run for new monitor output or a command's exit.
    async fn wake(&self, run: &str) {
        let commands = lock(&self.0.commands).get(run).cloned();
        let Some(commands) = commands.filter(|commands| commands.has_news()) else {
            return;
        };
        let woken = async {
            let now = self.0.db.run(run).await?;
            if now.is_none_or(|run| run.status != Status::Done) {
                return Ok(None);
            }
            commands.forget_undone(&kept(&self.all_events(run).await?));
            if !commands.has_news() || self.0.closing.is_cancelled() {
                return Ok(None);
            }
            self.0.db.wake(run).await
        };
        // If it fails, the agent hears of it with the user's next message.
        let woken: Result<Option<Run>> = woken.await;
        if let Ok(Some(run)) = woken {
            self.launch(&run, CancellationToken::new());
        }
    }

    /// Run the agent for `run`, which the database already has as running.
    /// This is the step that becomes "create a pod" in the cloud.
    fn launch(&self, run: &Run, cancel: CancellationToken) {
        if let Some(background) = &self.0.background {
            return background.launch(self, &run.id, cancel.is_cancelled());
        }
        self.launch_with_desktop(run, cancel, None);
    }

    fn launch_with_desktop(
        &self,
        run: &Run,
        cancel: CancellationToken,
        desktop: Option<WindowSession>,
    ) {
        let running = Arc::new(Running {
            cancel: cancel.clone(),
            desktop: Mutex::new(desktop),
            desktop_closed: cancel.child_token(),
            ..Running::default()
        });
        lock(&self.0.running).insert(run.id.clone(), running.clone());
        self.0.changed(&run.id);

        let store = RunStore {
            inner: self.0.clone(),
            run: run.id.clone(),
            picker: false,
            running: running.clone(),
            tracked: (!run.plain && !run.coordinator).then(|| PathBuf::from(&run.workspace)),
            noted: Arc::default(),
        };
        let model = RunModel {
            tokens: RunTokens(self.0.clone()),
            http: self.0.http.clone(),
            model: run.model.clone(),
            effort: run.effort.clone(),
            run_id: run.id.clone(),
            log: Some(self.0.home.join("providers.log")),
        };
        let home = self.0.home.clone();
        let workspace = PathBuf::from(&run.workspace);
        if run.plain {
            // The user may have cleared it away, not knowing whose it is.
            let _ = create_private(&workspace);
        }
        let outputs = home.join("outputs").join(&run.id);
        let agent = {
            let service = self.clone();
            let run = run.clone();
            let mut store = store.clone();
            async move {
                // Resolve project context afresh at the start of each turn.
                let context = service.run_project(&run).await?;
                let allowed = service.allowed_servers(&run).await?;
                let past = context.is_some().then(|| {
                    let others = past::Others {
                        service: service.clone(),
                        run: run.clone(),
                    };
                    Arc::new(others) as runner_core::past::Shared
                });
                let subagent_names = run.subagent_names.clone();
                let running = store.running.clone();
                let setup = Arc::new(setup::RunSetup::new(service.clone(), run, context, running));
                let coordinator = setup.coordinator();
                if !coordinator && store.inner.pickers.load(Ordering::Acquire) > 0 {
                    store.picker = store.inner.can_pick(&store.run).await;
                }
                let sandbox = Some(Sandbox::new(&workspace, &home, &outputs)?);
                let mcp = if coordinator || cancel.is_cancelled() {
                    Arc::default()
                } else {
                    let mcp = service.run_servers(&setup.run, &allowed);
                    slack::add_to_run(&store.inner, &store.run, &mcp).await;
                    mcp
                };
                let commands = if coordinator {
                    Arc::default()
                } else {
                    service.run_commands(&store.run)
                };
                // If they cannot be read, the agent asks as if there were none.
                let rules = setup
                    .run
                    .folder()
                    .filter(|_| !coordinator)
                    .and_then(|folder| service.rules(folder).ok());
                let reviewer = if coordinator {
                    None
                } else {
                    runner_core::review::guidance(&workspace, service.reviewer_instructions()?)
                        .await?
                };
                let tools = Tools {
                    reviewer,
                    workspace,
                    outputs,
                    commands,
                    sandbox,
                    rules: rules.unwrap_or_default(),
                    mcp,
                    setup: Some(setup),
                    past,
                    // Commands here use the user's own sign-in.
                    github: None,
                    env: Vec::new(),
                    secrets: Vec::new(),
                };
                let agent = Agent {
                    store,
                    model,
                    tools,
                    subagent_names,
                };
                agent.run(&cancel).await
            }
        };
        let service = self.clone();
        self.0.tasks.spawn(async move {
            let failure = match tokio::spawn(agent).await {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(format!("{error:#}")),
                Err(crash) => Some(format!("the agent crashed: {crash}")),
            };
            if let Some(error) = failure {
                // If this fails too, the run shows as interrupted next time.
                let _ = runner_core::Store::finish(&store, Outcome::Failed { error }).await;
            }
            // Only to show it: that of a run whose repository is gone has none.
            let _ = service.note_branch(&store.run).await;
            // The user may have started the run again already.
            let stopped = {
                let mut all = lock(&store.inner.running);
                let last = all.get(&store.run);
                let last = last.is_some_and(|now| Arc::ptr_eq(now, &running));
                if last {
                    all.remove(&store.run);
                }
                // A run that waits for an answer keeps its servers, which may
                // hold what the next call needs.
                let keeps = running.asking.load(Ordering::Relaxed);
                (last && !keeps).then(|| lock(&store.inner.servers).remove(&store.run))
            };
            drop(stopped);
            running.over.cancel();
            // One may have ended just as the turn did.
            service.wake(&store.run).await;
            service.report(&store.run).await;
        });
    }
}

impl Inner {
    async fn can_pick(&self, run: &str) -> bool {
        let allowed = sqlx::query_scalar::<_, bool>(
            "SELECT automation_id IS NULL AND NOT EXISTS
            (SELECT 1 FROM slack_runs WHERE run_id = runs.id) AND coordinates IS NULL
            FROM runs WHERE id = ?",
        )
        .bind(run)
        .fetch_one(self.db.pool())
        .await;
        allowed.unwrap_or(false)
    }

    fn close_window(&self, run: &str) {
        if let Some(window) = lock(&self.windows).remove(run) {
            window.closed.cancel();
        }
    }

    /// The user wrote to `run`, or to one of its subagents, as it works.
    fn wrote(&self, run: &str) {
        if let Some(running) = lock(&self.running).get(run) {
            running.wrote.notify_one();
        }
        self.changed(run);
    }

    /// Tell watchers the database has something new for `run`.
    fn changed(&self, run: &str) {
        if let Some(background) = &self.background {
            background.changed(run);
        }
        let run = run.to_owned();
        // Fails only when nobody is watching.
        let _ = self.signals.send(Signal { run, live: None });
    }

    async fn follow(
        &self,
        run: &str,
        mut after: i64,
        mut signals: broadcast::Receiver<Signal>,
        reply: Reply,
        sender: mpsc::Sender<Update>,
    ) -> Result<()> {
        let mut waiting = None;
        let mut own = match after {
            0 => 0,
            after => self.db.last_own(run, after).await?,
        };
        let mut reply =
            Some(reply).filter(|reply| !reply.text.is_empty() || !reply.thinking.is_empty());
        loop {
            for (seq, event, at) in self.db.timed_events(run, after).await? {
                after = seq;
                own = last_own(std::slice::from_ref(&event), seq).unwrap_or(own);
                sender.send(Update::Saved { seq, event, at }).await?;
            }
            let now: Vec<String> = self
                .db
                .inputs(run)
                .await?
                .into_iter()
                .filter_map(|input| match input {
                    Event::User { text, images, .. } => Some(said(&text, images.len())),
                    _ => None,
                })
                .collect();
            if waiting.as_ref() != Some(&now) {
                waiting = Some(now.clone());
                sender.send(Update::Waiting(now)).await?;
            }
            if let Some(reply) = reply.take().filter(|reply| reply.after == own) {
                if !reply.thinking.is_empty() {
                    sender
                        .send(Update::Live(Live::Thinking(reply.thinking)))
                        .await?;
                }
                if !reply.text.is_empty() {
                    sender.send(Update::Live(Live::Text(reply.text))).await?;
                }
            }
            loop {
                tokio::select! {
                    () = sender.closed() => return Ok(()),
                    signal = signals.recv() => match signal {
                        Ok(signal) if signal.run != run => {}
                        Ok(Signal { live: Some((follows, live)), .. }) => {
                            if follows == own {
                                sender.send(Update::Live(live)).await?;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => return Ok(()),
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => break,
                    },
                }
            }
        }
    }
}

/// The access tokens of runs here, from wherever they come now.
#[derive(Clone)]
struct RunTokens(Arc<Inner>);

impl runner_core::Tokens for RunTokens {
    async fn other_models(
        &self,
        provider: Provider,
        http: &DynHttpClient,
    ) -> Result<Vec<ModelChoice>> {
        if !Service(self.0.clone()).check_signed_in(provider).await {
            return Ok(Vec::new());
        }
        self.models(provider, http).await
    }

    async fn models(&self, provider: Provider, _http: &DynHttpClient) -> Result<Vec<ModelChoice>> {
        let access = |rejected| self.access_token(provider, rejected);
        self.0.models.provider(provider, false, access).await
    }

    async fn access_token(
        &self,
        provider: Provider,
        rejected: Option<RejectedToken>,
    ) -> Result<AuthContext> {
        let source = lock(&self.0.tokens[provider]).clone();
        match source {
            Some(source) => source.access_token(rejected).await,
            // Read again each time: an app may have signed in or out since,
            // in another process.
            None => {
                Login::open(provider, &self.0.home, self.0.http.clone())
                    .access_after(rejected)
                    .await
            }
        }
    }
}

#[derive(Clone)]
struct RunStore {
    inner: Arc<Inner>,
    run: String,
    picker: bool,
    running: Arc<Running>,
    /// The folder it works in, if what changes there is kept track of.
    tracked: Option<PathBuf>,
    /// The event the files were last kept at, by this agent.
    noted: Arc<Mutex<Option<i64>>>,
}

impl RunStore {
    /// The files as they are now, kept: see [`changes`].
    async fn keep(&self) -> Option<(String, Option<String>)> {
        Service(self.inner.clone())
            .keep_files(self.tracked.as_deref()?)
            .await
    }

    /// Note `tree` as what the files were at event `seq`.
    async fn note(&self, kept: Option<(String, Option<String>)>, seq: i64, ended: bool) {
        let Some((tree, head)) = kept else { return };
        let snapshot = db::Snapshot {
            seq,
            ended,
            tree,
            head,
            taken: None,
        };
        // Without it there is only less to show.
        if self
            .inner
            .db
            .add_snapshot(&self.run, &snapshot)
            .await
            .is_ok()
        {
            *lock(&self.noted) = Some(seq);
        }
    }

    /// Note what the files are as the user's messages in `moved`, the last
    /// of which is event `last`, reach the agent, unless that is known.
    async fn note_messages(
        &self,
        tree: Option<(String, Option<String>)>,
        last: i64,
        moved: &[Event],
    ) {
        let first = moved
            .iter()
            .position(|event| matches!(event, Event::User { .. }));
        let Some(first) = first else { return };
        let before = last - moved.len() as i64 + first as i64;
        if lock(&self.noted).is_some_and(|noted| noted >= before) {
            return;
        }
        let tree = match tree {
            Some(tree) => Some(tree),
            None => self.keep().await,
        };
        self.note(tree, before, false).await;
    }

    /// `new` is saved, up to number `last`, so a new reply begins unless all
    /// of it is of subagents.
    fn saved(&self, new: &[Event], last: i64) {
        if let Some(after) = last_own(new, last) {
            *lock(&self.running.reply) = Reply {
                after,
                ..Reply::default()
            };
        }
        self.inner.changed(&self.run);
    }
}

impl runner_core::Store for RunStore {
    fn id(&self) -> String {
        self.run.clone()
    }

    fn can_share_window(&self) -> bool {
        self.picker
            && self.inner.pickers.load(Ordering::Acquire) > 0
            && self.inner.computer_use().enabled
    }

    fn can_share_desktop(&self) -> bool {
        self.can_share_window() && self.inner.computer_use().desktop
    }

    fn automatic_desktop(&self) -> Option<bool> {
        if !self.picker || lock(&self.running.desktop).is_none() {
            return None;
        }
        let limit = self.inner.computer_use();
        limit.check_automatic(false).ok()?;
        Some(limit.control)
    }

    async fn start_desktop(&self, call: &runner_core::event::Call, model: &str) -> Result<()> {
        self.request_desktop(call, model).await
    }

    fn window(&self) -> Option<Arc<Window>> {
        let window = lock(&self.inner.windows)
            .get(&self.run)
            .filter(|w| !w.closed.is_cancelled())
            .cloned()?;
        self.inner.computer_use().check_window(&window).ok()?;
        Some(window)
    }

    async fn subagent_stopped(&self, call_id: &str) {
        self.running.stops.wait(call_id).await;
    }

    async fn load(&self) -> Result<Vec<Event>> {
        let events = self.inner.db.events(&self.run, 0).await?;
        let last = events.last().map_or(0, |(seq, _)| *seq);
        // What the files were as the agent set to work.
        self.note(self.keep().await, last, false).await;
        let events: Vec<Event> = events.into_iter().map(|(_, event)| event).collect();
        self.saved(&events, last);
        Ok(events)
    }

    async fn take_inputs(&self) -> Result<Vec<Event>> {
        let (last, taken) = self.inner.db.take_inputs(&self.run, false).await?;
        if taken.iter().any(|e| matches!(e, Event::User { .. })) {
            self.stop_sharing();
        }
        if !taken.is_empty() {
            self.note_messages(None, last, &taken).await;
            self.saved(&taken, last);
        }
        Ok(taken)
    }

    async fn take_for_subagents(&self) -> Result<(Vec<Event>, Vec<Event>)> {
        let (last, taken) = self.inner.db.take_inputs(&self.run, true).await?;
        if !taken.is_empty() {
            self.saved(&taken, last);
        }
        let waiting = self.inner.db.inputs(&self.run).await?;
        if waiting.iter().any(|e| matches!(e, Event::User { .. })) {
            self.stop_sharing();
        }
        Ok((taken, waiting))
    }

    async fn wrote(&self) {
        self.running.wrote.notified().await;
    }

    async fn hurried(&self) {
        self.running.hurried.notified().await;
    }

    async fn append(&self, events: &[Event], pictures: &[Picture]) -> Result<()> {
        // A shared window must not stay open for an unattended retry hours later.
        if events.iter().any(|e| matches!(e, Event::PlanLimit { .. })) {
            self.stop_sharing();
        }
        // One that its agent writes to is no longer stopped.
        for woken in events.iter().filter_map(to_subagent) {
            self.running.stops.change(woken, false);
        }
        let last = self.inner.db.append(&self.run, events, pictures).await?;
        self.saved(events, last);
        Ok(())
    }

    async fn picture(&self, image: &Image) -> Result<Option<Picture>> {
        self.inner.db.image(&self.run, &image.id).await
    }

    async fn wait(&self, question: Option<Event>) -> Result<Vec<Event>> {
        // Before the run is idle, when the user may change the files.
        let tree = self.keep().await;
        let mut new = Vec::from_iter(question.clone());
        let (last, more) = self.inner.db.wait(&self.run, question).await?;
        if more.iter().any(|e| matches!(e, Event::User { .. })) {
            self.stop_sharing();
        }
        new.extend(more.iter().cloned());
        match more.is_empty() {
            true => self.note(tree, last, true).await,
            false => self.note_messages(tree, last, &more).await,
        }
        self.running
            .asking
            .store(more.is_empty(), Ordering::Relaxed);
        self.saved(&new, last);
        Ok(more)
    }

    async fn finish(&self, outcome: Outcome) -> Result<Vec<Event>> {
        self.stop_sharing();
        let tree = self.keep().await;
        let finished = Event::Finished {
            outcome: outcome.clone(),
        };
        let (last, more) = self.inner.db.finish(&self.run, outcome).await?;
        match more.is_empty() {
            true => self.note(tree, last, true).await,
            false => self.note_messages(tree, last, &more).await,
        }
        match more.is_empty() {
            true => self.saved(&[finished], last),
            false => self.saved(&more, last),
        }
        Ok(more)
    }

    fn live(&self, live: Live) {
        let mut reply = lock(&self.running.reply);
        match &live {
            Live::Text(more) => reply.text.push_str(more),
            Live::Thinking(more) => reply.thinking.push_str(more),
            Live::Restart => {
                reply.text.clear();
                reply.thinking.clear();
            }
        }
        let live = Some((reply.after, live));
        let run = self.run.clone();
        let _ = self.inner.signals.send(Signal { run, live });
    }
}

/// Whether a run whose last event is `last` still goes on here.
fn stays(last: Option<&Event>) -> Result<()> {
    let to = runner_core::event::Place::Cloud;
    ensure!(
        !matches!(last, Some(Event::Moved { to: moved, .. }) if *moved == to),
        "This run moved to the cloud. Go on with it there."
    );
    Ok(())
}

/// `prompt` trimmed, if a run can start from it, in `folder` if there is one.
fn checked(folder: Option<&Path>, prompt: Message) -> Result<Message> {
    let empty = prompt.text.trim().is_empty() && prompt.images.is_empty();
    ensure!(!empty, "say what you want done");
    if let Some(folder) = folder {
        ensure!(
            folder.is_absolute() && folder.is_dir(),
            "{} is not a folder",
            folder.display()
        );
    }
    prompt.checked()
}

/// Another process has the data open.
#[derive(Debug)]
struct Busy(PathBuf);

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let home = self.0.display();
        write!(
            f,
            "gratefulagents is already running with the data in {home}"
        )
    }
}

impl std::error::Error for Busy {}

/// Where a user's data lives unless they say otherwise with `GRATEFUL_HOME`.
pub fn default_home() -> Result<PathBuf> {
    if let Some(home) = std::env::var_os("GRATEFUL_HOME") {
        return Ok(home.into());
    }
    let config =
        dirs::config_dir().context("this system has no config folder; set GRATEFUL_HOME")?;
    Ok(config.join(HOME))
}

/// Create `dir` for the user alone: it holds conversations and the sign-in.
fn create_private(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}
