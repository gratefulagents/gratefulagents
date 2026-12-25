//! A place that keeps its runs in memory, served on a local port.

#![allow(dead_code)]

pub mod browser;

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use api::{Code, Error, Result, Status, Update};
use remote::{
    Folder, Models, NewRun, Place, Push, Run, SERVICES, Subscription, not_paired, only_in_app,
};
use runner_core::event::{self, Call, Event, Live};
use runner_core::model::{Level, ModelChoice};
use runner_core::picture::Picture;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

pub fn run(id: &str) -> Run {
    Run {
        id: id.into(),
        title: format!("Run {id}"),
        project: "calculator".into(),
        folder: "~/calculator".into(),
        status: Status::Running,
        asks: false,
        model: "gpt-test".into(),
        effort: Some("medium".into()),
        updated_at: 1_800_000_000_000,
    }
}

pub fn model(id: &str, name: &str, levels: &[&str], own: &str) -> ModelChoice {
    let levels = levels.iter().map(|effort| Level {
        effort: effort.to_string(),
        about: String::new(),
    });
    ModelChoice {
        id: id.into(),
        name: name.into(),
        levels: levels.collect(),
        default_level: Some(own.into()),
        ..ModelChoice::default()
    }
}

pub fn reply(text: &str, calls: Vec<Call>) -> Event {
    Event::Assistant {
        text: text.into(),
        calls,
        usage: Default::default(),
        compacted: false,
        paused: false,
        native: json!({"encrypted": "for the provider alone"}),
    }
}

pub fn call(id: &str, name: &str, arguments: Value) -> Call {
    Call {
        id: id.into(),
        name: name.into(),
        arguments,
    }
}

pub fn shell(id: &str, command: &str) -> Call {
    call(id, "shell", json!({ "command": command }))
}

/// What a phone had a run do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Did {
    Start(NewRun),
    /// Use this model, and think as hard as this.
    Choose(Option<String>, Option<String>),
    Send(String),
    Answer(i64, bool),
    Stop,
}

#[derive(Clone)]
pub struct Memory(Arc<Inner>);

struct Inner {
    kept: Mutex<Kept>,
    /// Sent whenever the runs or the phones change.
    changed: watch::Sender<()>,
    did: mpsc::UnboundedSender<(String, Did)>,
    picture: Picture,
    push: Push,
}

#[derive(Default)]
struct Kept {
    runs: Vec<Whole>,
    models: Models,
    folders: Vec<Folder>,
    /// How long making a copy takes.
    copying: Duration,
    code: Option<String>,
    /// The name and the digest of each. It is known by its name.
    phones: Vec<(String, String)>,
    /// How to notify each that wants it.
    subscribed: Vec<(String, Subscription)>,
    /// Whether the user sees all that happens.
    seen: bool,
}

struct Whole {
    run: Run,
    events: Vec<Event>,
    waiting: Vec<String>,
    watched: Vec<mpsc::Sender<Update>>,
}

impl Whole {
    fn new(run: Run, events: Vec<Event>) -> Self {
        Self {
            run,
            events,
            waiting: Vec::new(),
            watched: Vec::new(),
        }
    }

    fn tell(&mut self, update: Update) {
        self.watched
            .retain(|watcher| watcher.try_send(update.clone()).is_ok());
    }
}

impl Memory {
    /// With what phones have its runs do, which is all that comes of it, but
    /// for a run they start: that is there.
    pub fn new() -> (Self, mpsc::UnboundedReceiver<(String, Did)>) {
        let (did, done) = mpsc::unbounded_channel();
        let icon = include_bytes!("../../src/page/icon-large.png");
        // Those of real browsers too, for whoever looks at the page in one.
        let services = SERVICES.into_iter().chain(["http://127.0.0.1:*"]);
        let services = services.map(str::to_owned).collect();
        let inner = Inner {
            kept: Mutex::default(),
            changed: watch::Sender::new(()),
            did,
            picture: Picture::kept(icon.to_vec()).unwrap(),
            push: Push::new(&Push::new_key(), services).unwrap(),
        };
        (Self(Arc::new(inner)), done)
    }

    /// Serve it on `port`, or any that is free if that is 0, and notify its
    /// phones. Returns where.
    pub async fn serve(&self, port: u16) -> String {
        let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let router = remote::router(Arc::new(self.clone()));
        tokio::spawn(async move { axum::serve(listener, router).await });
        tokio::spawn(remote::tell(Arc::new(self.clone())));
        url
    }

    fn kept(&self) -> MutexGuard<'_, Kept> {
        self.0.kept.lock().unwrap()
    }

    fn with<T>(&self, run: &str, act: impl FnOnce(&mut Whole) -> T) -> Result<T> {
        let mut kept = self.kept();
        let whole = kept.runs.iter_mut().find(|whole| whole.run.id == run);
        let missing = || Error::new(Code::NotFound, "The run was not found.");
        whole.map(act).ok_or_else(missing)
    }

    /// The one image there is.
    pub fn image(&self) -> event::Image {
        self.0.picture.image.clone()
    }

    pub fn add(&self, run: Run, events: Vec<Event>) {
        self.kept().runs.push(Whole::new(run, events));
        self.0.changed.send_replace(());
    }

    pub fn set(&self, run: &str, change: impl FnOnce(&mut Run)) {
        self.with(run, |whole| change(&mut whole.run)).unwrap();
        self.0.changed.send_replace(());
    }

    pub fn save(&self, run: &str, event: Event) {
        let save = |whole: &mut Whole| {
            whole.events.push(event.clone());
            whole.tell(Update::Saved {
                seq: whole.events.len() as i64,
                event,
                at: None,
            });
        };
        self.with(run, save).unwrap();
    }

    pub fn live(&self, run: &str, text: &str) {
        let live = Update::Live(Live::Text(text.into()));
        self.with(run, |whole| whole.tell(live)).unwrap();
    }

    pub fn wait(&self, run: &str, texts: &[&str]) {
        let wait = |whole: &mut Whole| {
            whole.waiting = texts.iter().map(|text| text.to_string()).collect();
            whole.tell(Update::Waiting(whole.waiting.clone()));
        };
        self.with(run, wait).unwrap();
    }

    /// What new runs can be started with.
    pub fn offer(&self, models: Models, folders: Vec<Folder>) {
        let mut kept = self.kept();
        (kept.models, kept.folders) = (models, folders);
    }

    pub fn copying_takes(&self, long: Duration) {
        self.kept().copying = long;
    }

    pub fn delete(&self, run: &str) {
        self.kept().runs.retain(|whole| whole.run.id != run);
        self.0.changed.send_replace(());
    }

    /// A code to let one phone in with.
    pub fn code(&self) -> String {
        let code = remote::secret();
        self.kept().code = Some(code.clone());
        code
    }

    pub fn code_used(&self) -> bool {
        self.kept().code.is_none()
    }

    /// The names of the phones that are let in.
    pub fn phones(&self) -> Vec<String> {
        let kept = self.kept();
        kept.phones.iter().map(|(name, _)| name.clone()).collect()
    }

    pub fn remove(&self, phone: &str) {
        let mut kept = self.kept();
        kept.phones.retain(|(name, _)| name != phone);
        kept.subscribed.retain(|(name, _)| name != phone);
        drop(kept);
        self.0.changed.send_replace(());
    }

    /// Whether the user is where they see all that happens.
    pub fn see(&self, seen: bool) {
        self.kept().seen = seen;
    }

    /// The names of the phones that want notifications.
    pub fn notified(&self) -> Vec<String> {
        let kept = self.kept();
        let names = kept.subscribed.iter().map(|(name, _)| name.clone());
        names.collect()
    }

    fn did(&self, run: &str, did: Did) -> Result<()> {
        self.with(run, |_| ())?;
        // A test need not look.
        let _ = self.0.did.send((run.into(), did));
        Ok(())
    }

    fn runs(&self) -> Vec<Run> {
        let kept = self.kept();
        kept.runs.iter().map(|whole| whole.run.clone()).collect()
    }
}

impl Place for Memory {
    fn name(&self) -> String {
        "Sample Mac".into()
    }

    async fn watch_runs(&self) -> Result<mpsc::Receiver<Vec<Run>>> {
        let (sender, receiver) = mpsc::channel(1);
        let mut changed = self.0.changed.subscribe();
        let place = self.clone();
        tokio::spawn(async move {
            loop {
                let runs = place.runs();
                if sender.send(runs).await.is_err() || changed.changed().await.is_err() {
                    return;
                }
            }
        });
        Ok(receiver)
    }

    async fn watch_run(&self, run: &str) -> Result<mpsc::Receiver<Update>> {
        self.with(run, |whole| {
            let (sender, receiver) = mpsc::channel(whole.events.len() + 10_000);
            let events = whole.events.iter().cloned();
            let saved = (1..).zip(events).map(|(seq, event)| Update::Saved {
                seq,
                event,
                at: None,
            });
            for update in saved.chain([Update::Waiting(whole.waiting.clone())]) {
                sender.try_send(update).unwrap();
            }
            whole.watched.push(sender);
            receiver
        })
    }

    async fn events(&self, run: &str) -> Result<Vec<Event>> {
        self.with(run, |whole| whole.events.clone())
    }

    async fn image(&self, run: &str, id: &str) -> Result<Picture> {
        self.with(run, |_| ())?;
        let picture = &self.0.picture;
        match picture.image.id == id {
            true => Ok(picture.clone()),
            false => Err(Error::new(Code::NotFound, "The run has no such image.")),
        }
    }

    async fn models(&self) -> Result<Models> {
        Ok(self.kept().models.clone())
    }

    async fn folders(&self) -> Result<Vec<Folder>> {
        Ok(self.kept().folders.clone())
    }

    async fn start(&self, new: NewRun) -> Result<()> {
        let folder = |folder: &&Folder| folder.path == new.folder;
        let folder = self.kept().folders.iter().find(folder).cloned();
        let folder =
            folder.ok_or_else(|| Error::new(Code::Forbidden, "There is no such folder."))?;
        if new.copy {
            let copying = self.kept().copying;
            tokio::time::sleep(copying).await;
        }
        if self.with(&new.id, |_| ()).is_ok() {
            return Ok(());
        }
        let (project, folder) = match folder.path {
            Some(path) => (folder.name, path),
            None => (String::new(), "~/.grateful/worktrees/1a2b3c/files".into()),
        };
        let started = Run {
            title: new.text.clone(),
            project,
            folder,
            model: new.model.clone(),
            effort: new.effort.clone(),
            ..run(&new.id)
        };
        self.kept().runs.insert(0, Whole::new(started, Vec::new()));
        self.0.changed.send_replace(());
        let id = new.id.clone();
        self.did(&id, Did::Start(new))
    }

    async fn choose(&self, run: &str, model: Option<&str>, effort: Option<&str>) -> Result<()> {
        let own = |what: Option<&str>| what.map(str::to_owned);
        self.did(run, Did::Choose(own(model), own(effort)))
    }

    async fn send(&self, run: &str, text: &str) -> Result<()> {
        self.did(run, Did::Send(text.into()))
    }

    async fn answer(&self, run: &str, event: i64, yes: bool) -> Result<()> {
        let events = self.events(run).await?;
        match events.last() {
            Some(Event::Asked { tool, secrets, .. }) if events.len() as i64 == event => {
                if let Some(why) = only_in_app(tool, secrets).filter(|_| yes) {
                    return Err(Error::new(Code::Forbidden, why));
                }
                self.did(run, Did::Answer(event, yes))
            }
            _ => Err(Error::new(Code::Conflict, "That was answered already.")),
        }
    }

    async fn stop(&self, run: &str) -> Result<()> {
        self.did(run, Did::Stop)
    }

    async fn pair(&self, code: &str, name: &str, digest: &str) -> Result<()> {
        let mut kept = self.kept();
        if kept.code.take_if(|good| good == code).is_none() {
            return Err(not_paired());
        }
        kept.phones.push((name.into(), digest.into()));
        Ok(())
    }

    async fn phone(&self, digest: &str) -> Result<String> {
        let kept = self.kept();
        let phone = kept.phones.iter().find(|(_, other)| other == digest);
        phone.map(|(name, _)| name.clone()).ok_or_else(not_paired)
    }

    async fn gone(&self, phone: &str) {
        let mut changed = self.0.changed.subscribe();
        while self.phones().iter().any(|name| name == phone) {
            if changed.changed().await.is_err() {
                return;
            }
        }
    }

    fn push(&self) -> &Push {
        &self.0.push
    }

    async fn subscribe(&self, phone: &str, to: Option<&Subscription>) -> Result<()> {
        let mut kept = self.kept();
        kept.subscribed.retain(|(name, _)| name != phone);
        let to = to.map(|to| (phone.to_owned(), to.clone()));
        kept.subscribed.extend(to);
        Ok(())
    }

    async fn subscribed(&self) -> Result<Vec<(String, Subscription)>> {
        Ok(self.kept().subscribed.clone())
    }

    async fn seen(&self) -> bool {
        self.kept().seen
    }
}
