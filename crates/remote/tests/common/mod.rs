//! A place that keeps its runs in memory, served on a local port.

#![allow(dead_code)]

pub mod browser;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use api::{Code, Error, Result, Status, Update, automation};
use remote::{
    Automation, COOKIE, Commit, Folder, Gist, Models, NewRun, Place, Project, Push, Run, SERVICES,
    Shipping, Subscription, Undoing, not_paired, only_in_app,
};
use runner_core::Provider;
use runner_core::changes::Changes;
use runner_core::event::{self, Call, Event, Live, said};
use runner_core::model::{Allowance, Level, ModelChoice};
use runner_core::picture::{Message, Picture};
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
        unread: false,
        says: None,
        model: "gpt-test".into(),
        effort: Some("medium".into()),
        updated_at: 1_800_000_000_000,
        commands: Vec::new(),
        subagents: Default::default(),
        reports: false,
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
    Send(Message),
    ReadNow,
    Unsend(usize, String),
    Answer(i64, bool),
    Stop,
    Rename(String),
    Saw,
    /// To the subagent of this call, as the next ones are.
    Tell(String, String),
    StopSubagent(String),
    RenameSubagent(String, String),
    /// By what it goes on as.
    StopCommand(u32),
    Undo(i64),
    Redo,
    Commit(Commit),
    Push(String),
    /// The automation of this id, instead of a run.
    Automate(automation::Action),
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
    user: Option<String>,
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
    used: Vec<(Provider, Result<Allowance>)>,
    /// What phones sent along.
    pictures: Vec<Picture>,
    projects: Vec<Project>,
    automations: Vec<Automation>,
}

struct Whole {
    run: Run,
    /// Each with when it was saved, if that is known.
    events: Vec<(Event, Option<i64>)>,
    waiting: Vec<Message>,
    changes: Changes,
    shipping: Shipping,
    /// What each command printed so far, by its call.
    printed: HashMap<String, String>,
    watched: Vec<mpsc::Sender<Update>>,
}

impl Whole {
    fn new(run: Run, events: Vec<(Event, Option<i64>)>) -> Self {
        Self {
            run,
            events,
            waiting: Vec::new(),
            changes: Changes::default(),
            shipping: Shipping {
                told: "On main".into(),
                ..Shipping::default()
            },
            printed: HashMap::new(),
            watched: Vec::new(),
        }
    }

    fn tell(&mut self, update: Update) {
        self.watched
            .retain(|watcher| watcher.try_send(update.clone()).is_ok());
    }

    fn waits(&self) -> Update {
        let said = |message: &Message| said(&message.text, message.images.len());
        Update::Waiting(self.waiting.iter().map(said).collect())
    }

    /// The run, with what it does or said last.
    fn listed(&self) -> Run {
        let at_work = matches!(self.run.status, Status::Running | Status::Asking);
        let mut gist = Gist::new(at_work);
        let mut last = self.events.iter().rev();
        Run {
            says: last.find_map(|(event, _)| gist.take(event)),
            ..self.run.clone()
        }
    }
}

/// In milliseconds since 1970.
pub fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    since.as_millis() as i64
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

    /// Have others with runs in a place of the same name.
    pub fn is_of(&self, user: &str) {
        self.kept().user = Some(user.into());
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
        self.add_timed(run, events.into_iter().map(|event| (event, None)).collect());
    }

    /// With when each event was saved.
    pub fn add_timed(&self, run: Run, events: Vec<(Event, Option<i64>)>) {
        self.kept().runs.push(Whole::new(run, events));
        self.0.changed.send_replace(());
    }

    /// What the run changed, and where that stands.
    pub fn worked(&self, run: &str, changes: Changes, shipping: Shipping) {
        let worked = |whole: &mut Whole| (whole.changes, whole.shipping) = (changes, shipping);
        self.with(run, worked).unwrap();
    }

    pub fn used(&self, used: Vec<(Provider, Result<Allowance>)>) {
        self.kept().used = used;
    }

    /// What the command of the call `call` printed so far.
    pub fn prints(&self, run: &str, call: &str, text: &str) {
        let prints = |whole: &mut Whole| whole.printed.insert(call.into(), text.into());
        self.with(run, prints).unwrap();
    }

    pub fn keep(&self, projects: Vec<Project>, automations: Vec<Automation>) {
        let mut kept = self.kept();
        (kept.projects, kept.automations) = (projects, automations);
    }

    pub fn automation(&self, id: &str, change: impl FnOnce(&mut Automation)) {
        let mut kept = self.kept();
        change(
            kept.automations
                .iter_mut()
                .find(|one| one.id == id)
                .unwrap(),
        );
    }

    pub fn set(&self, run: &str, change: impl FnOnce(&mut Run)) {
        self.with(run, |whole| change(&mut whole.run)).unwrap();
        self.0.changed.send_replace(());
    }

    /// Have a run end by itself, which the user is yet to see.
    pub fn end(&self, run: &str, status: Status) {
        self.set(run, |run| {
            (run.status, run.asks, run.unread) = (status, false, true)
        });
    }

    pub fn save(&self, run: &str, event: Event) {
        self.save_at(run, event, None);
    }

    pub fn save_at(&self, run: &str, event: Event, at: Option<i64>) {
        let save = |whole: &mut Whole| {
            whole.events.push((event.clone(), at));
            whole.tell(Update::Saved {
                seq: whole.events.len() as i64,
                event,
                at,
            });
        };
        self.with(run, save).unwrap();
        self.0.changed.send_replace(());
    }

    pub fn think(&self, run: &str, text: &str) {
        let live = Update::Live(Live::Thinking(text.into()));
        self.with(run, |whole| whole.tell(live)).unwrap();
    }

    pub fn live(&self, run: &str, text: &str) {
        let live = Update::Live(Live::Text(text.into()));
        self.with(run, |whole| whole.tell(live)).unwrap();
    }

    pub fn wait(&self, run: &str, messages: Vec<Message>) {
        let wait = |whole: &mut Whole| {
            whole.waiting = messages;
            whole.tell(whole.waits());
        };
        self.with(run, wait).unwrap();
    }

    /// What waits for the agent of a run, which now has it.
    pub fn waited(&self, run: &str) -> Vec<Message> {
        let waited = |whole: &mut Whole| {
            let waited = std::mem::take(&mut whole.waiting);
            whole.tell(whole.waits());
            waited
        };
        self.with(run, waited).unwrap_or_default()
    }

    pub fn listed(&self, run: &str) -> Run {
        self.with(run, |whole| whole.listed()).unwrap()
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
        kept.runs.iter().map(Whole::listed).collect()
    }
}

impl Place for Memory {
    fn name(&self) -> String {
        "Sample Mac".into()
    }

    fn user(&self) -> Option<String> {
        self.kept().user.clone()
    }

    fn cookie(&self) -> String {
        COOKIE.into()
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
            let saved = (1..).zip(events);
            let saved = saved.map(|(seq, (event, at))| Update::Saved { seq, event, at });
            for update in saved.chain([whole.waits()]) {
                sender.try_send(update).unwrap();
            }
            whole.watched.push(sender);
            receiver
        })
    }

    async fn events(&self, run: &str) -> Result<Vec<Event>> {
        self.with(run, |whole| {
            let events = whole.events.iter().map(|(event, _)| event.clone());
            events.collect()
        })
    }

    async fn image(&self, run: &str, id: &str) -> Result<Picture> {
        self.with(run, |_| ())?;
        let kept = self.kept();
        let mut all = kept.pictures.iter().chain([&self.0.picture]);
        let found = all.find(|picture| picture.image.id == id).cloned();
        found.ok_or_else(|| Error::new(Code::NotFound, "The run has no such image."))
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
            title: new.prompt.title(),
            project,
            folder,
            model: new.model.clone(),
            effort: new.effort.clone(),
            ..run(&new.id)
        };
        let mut kept = self.kept();
        kept.runs.insert(0, Whole::new(started, Vec::new()));
        kept.pictures.extend(new.prompt.images.iter().cloned());
        drop(kept);
        self.0.changed.send_replace(());
        let id = new.id.clone();
        self.did(&id, Did::Start(new))
    }

    async fn choose(&self, run: &str, model: Option<&str>, effort: Option<&str>) -> Result<()> {
        let own = |what: Option<&str>| what.map(str::to_owned);
        self.did(run, Did::Choose(own(model), own(effort)))
    }

    async fn send(&self, run: &str, message: Message) -> Result<()> {
        let images = message.images.iter().cloned();
        self.kept().pictures.extend(images);
        self.did(run, Did::Send(message))
    }

    async fn read_now(&self, run: &str) -> Result<()> {
        self.did(run, Did::ReadNow)
    }

    async fn unsend(&self, run: &str, at: usize, text: &str) -> Result<Option<Message>> {
        let back = self.with(run, |whole| {
            let there = whole.waiting.get(at);
            let there = there.is_some_and(|there| said(&there.text, there.images.len()) == text);
            let back = there.then(|| whole.waiting.remove(at));
            whole.tell(whole.waits());
            back
        })?;
        self.did(run, Did::Unsend(at, text.into()))?;
        Ok(back)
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

    async fn rename(&self, run: &str, name: &str) -> Result<()> {
        self.set(run, |run| run.title = name.into());
        self.did(run, Did::Rename(name.into()))
    }

    async fn saw(&self, run: &str) -> Result<()> {
        self.with(run, |whole| whole.run.unread = false)?;
        self.0.changed.send_replace(());
        self.did(run, Did::Saw)
    }

    async fn tell_subagent(&self, run: &str, call: &str, text: &str) -> Result<()> {
        self.did(run, Did::Tell(call.into(), text.into()))
    }

    async fn stop_subagent(&self, run: &str, call: &str) -> Result<()> {
        self.did(run, Did::StopSubagent(call.into()))
    }

    async fn rename_subagent(&self, run: &str, call: &str, name: &str) -> Result<()> {
        self.set(run, |run| {
            run.subagents.insert(call.into(), name.into());
        });
        self.did(run, Did::RenameSubagent(call.into(), name.into()))
    }

    async fn printed(&self, run: &str, call: &str) -> Result<Option<String>> {
        self.with(run, |whole| whole.printed.get(call).cloned())
    }

    async fn stop_command(&self, run: &str, session: u32) -> Result<()> {
        self.did(run, Did::StopCommand(session))
    }

    async fn undoing(&self, run: &str) -> Result<Undoing> {
        let events = self.events(run).await?;
        let kept = event::hidden(&events).into_iter().zip(&events);
        let last = (1..).zip(kept).filter_map(|(seq, (hidden, event))| {
            (!hidden && matches!(event, Event::User { .. })).then_some(seq)
        });
        let nothing = || Error::new(Code::BadRequest, "There is nothing to undo.");
        Ok(Undoing {
            from: last.max().ok_or_else(nothing)?,
            about: "Your message comes back to the box below.".into(),
        })
    }

    async fn undo(&self, run: &str, from: i64) -> Result<Message> {
        if self.undoing(run).await?.from != from {
            return Err(Error::new(Code::Conflict, "The run went on."));
        }
        let said = self.events(run).await?.swap_remove(from as usize - 1);
        self.save(
            run,
            Event::Undone {
                from,
                files: Vec::new(),
                tree: None,
            },
        );
        self.did(run, Did::Undo(from))?;
        match said {
            Event::User { text, .. } => Ok(text.as_str().into()),
            other => panic!("{other:?}"),
        }
    }

    async fn redo(&self, run: &str) -> Result<Option<String>> {
        self.save(run, Event::Redone);
        self.did(run, Did::Redo)?;
        Ok(Some("These stayed as they are: src/main.rs.".into()))
    }

    async fn changes(&self, run: &str) -> Result<Changes> {
        self.with(run, |whole| whole.changes.clone())
    }

    async fn shipping(&self, run: &str) -> Result<Shipping> {
        self.with(run, |whole| whole.shipping.clone())
    }

    async fn commit(&self, run: &str, commit: Commit) -> Result<()> {
        self.did(run, Did::Commit(commit))
    }

    async fn push_work(&self, run: &str, shown: &str) -> Result<()> {
        self.did(run, Did::Push(shown.into()))
    }

    async fn usage(&self) -> Vec<(Provider, Result<Allowance>)> {
        self.kept().used.clone()
    }

    async fn projects(&self) -> Result<Vec<Project>> {
        Ok(self.kept().projects.clone())
    }

    async fn automations(&self) -> Result<Vec<Automation>> {
        Ok(self.kept().automations.clone())
    }

    async fn change_automation(&self, change: automation::Change) -> Result<()> {
        let kept = self.kept();
        let known = kept.automations.iter().find(|one| one.id == change.id);
        let missing = || Error::new(Code::NotFound, "This automation was deleted.");
        if known.ok_or_else(missing)?.version != change.version {
            return Err(Error::new(Code::Conflict, "This automation changed."));
        }
        drop(kept);
        // A test need not look.
        let _ = self.0.did.send((change.id, Did::Automate(change.action)));
        Ok(())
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

    async fn forget(&self, phone: &str) -> Result<()> {
        self.remove(phone);
        Ok(())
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
