//! A place that keeps its runs in memory, served on a local port.

#![allow(dead_code)]

use std::sync::{Arc, Mutex, MutexGuard};

use api::{Code, Error, Result, Status, Update};
use remote::{Place, Run, not_paired, only_in_app};
use runner_core::event::{self, Call, Event, Live};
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
        updated_at: 1_800_000_000_000,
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
}

#[derive(Default)]
struct Kept {
    runs: Vec<Whole>,
    code: Option<String>,
    /// The name and the digest of each. It is known by its name.
    phones: Vec<(String, String)>,
}

struct Whole {
    run: Run,
    events: Vec<Event>,
    waiting: Vec<String>,
    watched: Vec<mpsc::Sender<Update>>,
}

impl Whole {
    fn tell(&mut self, update: Update) {
        self.watched
            .retain(|watcher| watcher.try_send(update.clone()).is_ok());
    }
}

impl Memory {
    /// With what phones have its runs do, which is all that comes of it.
    pub fn new() -> (Self, mpsc::UnboundedReceiver<(String, Did)>) {
        let (did, done) = mpsc::unbounded_channel();
        let icon = include_bytes!("../../src/page/icon-large.png");
        let inner = Inner {
            kept: Mutex::default(),
            changed: watch::Sender::new(()),
            did,
            picture: Picture::kept(icon.to_vec()).unwrap(),
        };
        (Self(Arc::new(inner)), done)
    }

    /// Serve it on `port`, or any that is free if that is 0. Returns where.
    pub async fn serve(&self, port: u16) -> String {
        let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let router = remote::router(Arc::new(self.clone()));
        tokio::spawn(async move { axum::serve(listener, router).await });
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
        self.kept().runs.push(Whole {
            run,
            events,
            waiting: Vec::new(),
            watched: Vec::new(),
        });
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
        self.kept().phones.retain(|(name, _)| name != phone);
        self.0.changed.send_replace(());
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
}
