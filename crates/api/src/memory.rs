//! A server that keeps everything in memory, by the same rules as the
//! desktop's database: one change at a time per run, events only added, and
//! `finish` and `wait` ending nothing if the user wrote in the meantime.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use runner_core::event::{Answerer, Event, Live, Outcome};
use runner_core::mode::Mode;
use tokio::sync::{mpsc, watch};

use crate::{
    AccessToken, AnswerTo, Caller, Change, Code, Ended, Error, Launcher, LiveItem, LiveText,
    Loaded, LoginStatus, NewRun, PushLogin, Result, Run, Runner, Save, Saved, Server, Status,
    Update, title,
};

pub(crate) struct Memory {
    shared: Arc<Shared>,
    launches: mpsc::UnboundedSender<Launch>,
    install_token: String,
}

struct Shared {
    state: Mutex<State>,
    /// Told of every change, live text included.
    changes: watch::Sender<()>,
}

#[derive(Default)]
struct State {
    login: Option<PushLogin>,
    runs: HashMap<String, Entry>,
    /// Each runner's token.
    tokens: HashMap<String, Runner>,
}

struct Entry {
    run: Run,
    events: Vec<Event>,
    inputs: Vec<Event>,
    /// The latest runner's.
    attempt: i64,
    /// Whether the user asked the latest runner to stop.
    stop: bool,
    reply: Reply,
}

/// The reply being written, which follows the event numbered `after`.
#[derive(Default)]
struct Reply {
    after: i64,
    /// How many times it started again.
    restarts: u64,
    text: String,
}

/// A runner to start, once the one before it is stopped.
struct Launch {
    before: Option<Runner>,
    runner: Runner,
    run: Run,
}

impl Memory {
    pub(crate) fn new(launcher: impl Launcher) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            changes: watch::Sender::new(()),
        });
        let (launches, queue) = mpsc::unbounded_channel();
        tokio::spawn(launch(shared.clone(), launcher, queue));
        Self {
            shared,
            launches,
            install_token: format!("install-{}", uuid::Uuid::now_v7().simple()),
        }
    }

    pub(crate) fn install_token(&self) -> &str {
        &self.install_token
    }

    pub(crate) fn runner_token(&self, runner: &Runner) -> String {
        let mut state = self.shared.lock();
        let found = state.tokens.iter().find(|(_, of)| *of == runner);
        if let Some((token, _)) = found {
            return token.clone();
        }
        let token = format!("runner-{}", uuid::Uuid::now_v7().simple());
        state.tokens.insert(token.clone(), runner.clone());
        token
    }

    /// Apply `change` to `run`, then tell watchers and start what it needs.
    fn change<T>(
        &self,
        run: &str,
        change: impl FnOnce(&mut Entry) -> Result<(T, Option<Launch>)>,
    ) -> Result<T> {
        let (value, launch) = change(self.shared.lock().entry(run)?)?;
        self.shared.changes.send_replace(());
        if let Some(launch) = launch {
            // Fails only once the server is going away.
            let _ = self.launches.send(launch);
        }
        Ok(value)
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    fn entry(&mut self, run: &str) -> Result<&mut Entry> {
        self.runs.get_mut(run).ok_or_else(|| Error::not_found(run))
    }

    fn access_token(&self) -> Result<AccessToken> {
        let signed_out = "Sign in to ChatGPT again: the server has no working sign-in.";
        let login = self
            .login
            .as_ref()
            // This server cannot refresh, so an expiring token is the end.
            .filter(|login| login.expires_at > now() / 1000 + 60)
            .ok_or_else(|| Error::new(Code::SignedOut, signed_out))?;
        Ok(AccessToken {
            access_token: login.access_token.clone(),
            account_id: login.account_id.clone(),
            expires_at: login.expires_at,
        })
    }

    fn runs(&self) -> Vec<Run> {
        let mut runs: Vec<Run> = self.runs.values().map(|entry| entry.run.clone()).collect();
        runs.sort_by(|a, b| (b.updated_at, &b.id).cmp(&(a.updated_at, &a.id)));
        runs
    }
}

impl Entry {
    fn last(&self) -> i64 {
        self.events.len() as i64
    }

    fn touch(&mut self) {
        self.run.updated_at = now();
    }

    /// Whether `runner` may act for this run.
    fn leads(&self, runner: &Runner) -> Result<()> {
        if runner.attempt != self.attempt || self.run.status != Status::Running {
            return Err(Error::replaced());
        }
        Ok(())
    }

    /// Mark the run running with a new runner, to be started.
    fn relaunch(&mut self, stop: bool) -> Option<Launch> {
        let id = self.run.id.clone();
        let runner = |attempt| Runner {
            run: id.clone(),
            attempt,
        };
        let before = (self.attempt > 0).then(|| runner(self.attempt));
        self.attempt += 1;
        self.stop = stop;
        self.run.status = Status::Running;
        self.run.problem = None;
        self.touch();
        Some(Launch {
            before,
            runner: runner(self.attempt),
            run: self.run.clone(),
        })
    }

    /// `runner` is gone. If it was in charge, the run is interrupted, so the
    /// user's next message starts it again.
    fn ended(&mut self, runner: &Runner, why: &str) {
        if self.leads(runner).is_ok() {
            self.run.status = Status::Interrupted;
            self.run.problem = Some(why.into());
            self.touch();
        }
    }

    fn take_inputs(&mut self) -> Vec<Event> {
        let taken = std::mem::take(&mut self.inputs);
        self.events.extend(taken.iter().cloned());
        taken
    }

    fn apply(&mut self, change: Change) -> Vec<Event> {
        match change {
            Change::TakeInputs => self.take_inputs(),
            Change::Append { events } => {
                self.events.extend(events);
                Vec::new()
            }
            Change::Wait { question } => {
                self.events.extend(question);
                let more = self.take_inputs();
                if more.is_empty() {
                    self.run.status = Status::Asking;
                }
                more
            }
            Change::Finish { outcome } => {
                let more = self.take_inputs();
                if outcome == Outcome::Done && !more.is_empty() {
                    return more;
                }
                self.run.status = Status::from(&outcome);
                self.events.push(Event::Finished { outcome });
                Vec::new()
            }
        }
    }

    fn save(&mut self, runner: &Runner, Save { after, change }: Save) -> Result<Saved> {
        if runner.attempt != self.attempt {
            return Err(Error::replaced());
        }
        let last = self.last();
        let conflict = || {
            let message = "The save does not follow what the run has saved.";
            Error::new(Code::Conflict, message)
        };
        if !(0..=last).contains(&after) {
            return Err(conflict());
        }
        if after < last {
            let inputs = change
                .repeated(&self.events[after as usize..])
                .ok_or_else(conflict)?;
            return Ok(Saved { last, inputs });
        }
        self.leads(runner)?;
        let inputs = self.apply(change);
        if self.last() > last || self.run.status != Status::Running {
            self.touch();
            self.reply = Reply {
                after: self.last(),
                ..Reply::default()
            };
        }
        let last = self.last();
        Ok(Saved { last, inputs })
    }
}

impl Ended for Memory {
    async fn ended(&self, runner: &Runner, why: &str) -> Result<()> {
        self.change(&runner.run, |entry| {
            entry.ended(runner, why);
            Ok(((), None))
        })
    }
}

impl Server for Memory {
    async fn caller(&self, token: &str) -> Result<Caller> {
        if token == self.install_token {
            return Ok(Caller::User);
        }
        let state = self.shared.lock();
        let runner = state.tokens.get(token).cloned();
        let unknown = || Error::new(Code::Unauthorized, "The server does not know this token.");
        runner.map(Caller::Runner).ok_or_else(unknown)
    }

    async fn login(&self) -> Result<LoginStatus> {
        let state = self.shared.lock();
        Ok(LoginStatus {
            signed_in: state.login.is_some(),
            account_id: state
                .login
                .as_ref()
                .and_then(|login| login.account_id.clone()),
        })
    }

    async fn push_login(&self, login: PushLogin) -> Result<LoginStatus> {
        self.shared.lock().login = Some(login);
        self.login().await
    }

    async fn delete_login(&self) -> Result<()> {
        self.shared.lock().login = None;
        Ok(())
    }

    async fn access_token(&self) -> Result<AccessToken> {
        self.shared.lock().access_token()
    }

    async fn create_run(&self, new: NewRun) -> Result<Run> {
        let mut state = self.shared.lock();
        if let Some(entry) = state.runs.get(&new.id) {
            return Ok(entry.run.clone());
        }
        let run = Run {
            id: new.id.clone(),
            title: title(&new.prompt),
            repo: new.repo,
            branch: new.branch,
            model: new.model,
            mode: new.mode,
            status: Status::Running,
            problem: None,
            updated_at: now(),
        };
        let entry = Entry {
            run: run.clone(),
            events: Vec::new(),
            inputs: vec![Event::User { text: new.prompt }],
            attempt: 0,
            stop: false,
            reply: Reply::default(),
        };
        state.runs.insert(new.id.clone(), entry);
        drop(state);
        self.change(&new.id, |entry| {
            let launch = entry.relaunch(false);
            Ok((entry.run.clone(), launch))
        })
    }

    async fn runs(&self) -> Result<Vec<Run>> {
        Ok(self.shared.lock().runs())
    }

    async fn run(&self, run: &str) -> Result<Run> {
        Ok(self.shared.lock().entry(run)?.run.clone())
    }

    async fn watch_runs(&self) -> Result<mpsc::Receiver<Vec<Run>>> {
        let (sender, receiver) = mpsc::channel(8);
        let shared = self.shared.clone();
        let mut changes = shared.changes.subscribe();
        tokio::spawn(async move {
            let mut sent = None;
            loop {
                let runs = shared.lock().runs();
                if sent.as_ref() != Some(&runs) {
                    if sender.send(runs.clone()).await.is_err() {
                        return;
                    }
                    sent = Some(runs);
                }
                tokio::select! {
                    () = sender.closed() => return,
                    _ = changes.changed() => {}
                }
            }
        });
        Ok(receiver)
    }

    async fn send_message(&self, run: &str, text: &str) -> Result<()> {
        self.change(run, |entry| {
            entry.inputs.push(Event::User { text: text.into() });
            entry.touch();
            let idle = entry.run.status != Status::Running;
            Ok(((), if idle { entry.relaunch(false) } else { None }))
        })
    }

    async fn answer(&self, run: &str, AnswerTo { call_id, answer }: AnswerTo) -> Result<()> {
        self.change(run, |entry| {
            let open = matches!(entry.events.last(),
                Some(Event::Asked { call_id: asked, .. }) if *asked == call_id);
            if entry.run.status != Status::Asking || !open {
                return Ok(((), None));
            }
            entry.inputs.push(Event::Answered {
                call_id,
                answer,
                by: Answerer::User,
                reason: None,
            });
            Ok(((), entry.relaunch(false)))
        })
    }

    async fn cancel_run(&self, run: &str) -> Result<()> {
        self.change(run, |entry| match entry.run.status {
            Status::Running => {
                entry.stop = true;
                Ok(((), None))
            }
            Status::Asking => Ok(((), entry.relaunch(true))),
            _ => Ok(((), None)),
        })
    }

    async fn set_mode(&self, run: &str, mode: Mode) -> Result<()> {
        self.change(run, |entry| {
            entry.run.mode = mode;
            Ok(((), None))
        })
    }

    async fn watch_run(&self, run: &str, after: i64) -> Result<mpsc::Receiver<Update>> {
        self.shared.lock().entry(run)?;
        let (sender, receiver) = mpsc::channel(256);
        tokio::spawn(follow(self.shared.clone(), run.to_owned(), after, sender));
        Ok(receiver)
    }

    async fn load(&self, runner: &Runner) -> Result<Loaded> {
        let mut state = self.shared.lock();
        let entry = state.entry(&runner.run)?;
        entry.leads(runner)?;
        Ok(Loaded {
            run: entry.run.clone(),
            events: entry.events.clone(),
        })
    }

    async fn save(&self, runner: &Runner, save: Save) -> Result<Saved> {
        self.change(&runner.run, |entry| Ok((entry.save(runner, save)?, None)))
    }

    async fn live(&self, runner: &Runner, LiveText { after, live }: LiveText) -> Result<()> {
        self.change(&runner.run, |entry| {
            entry.leads(runner)?;
            if after != entry.reply.after {
                return Ok(((), None));
            }
            for LiveItem(live) in live {
                match live {
                    Live::Text(text) => entry.reply.text.push_str(&text),
                    Live::Restart => {
                        entry.reply.text.clear();
                        entry.reply.restarts += 1;
                    }
                }
            }
            Ok(((), None))
        })
    }

    async fn stopped(&self, runner: &Runner) -> Result<()> {
        let mut changes = self.shared.changes.subscribe();
        loop {
            {
                let mut state = self.shared.lock();
                let entry = state.entry(&runner.run)?;
                entry.leads(runner)?;
                if entry.stop {
                    return Ok(());
                }
            }
            if changes.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }

    async fn runner_token(&self, runner: &Runner) -> Result<AccessToken> {
        let mut state = self.shared.lock();
        state.entry(&runner.run)?.leads(runner)?;
        state.access_token()
    }

    async fn mode(&self, runner: &Runner) -> Result<Mode> {
        let mut state = self.shared.lock();
        let entry = state.entry(&runner.run)?;
        entry.leads(runner)?;
        Ok(entry.run.mode)
    }
}

/// Start each runner in turn, once the one before it is stopped.
async fn launch(
    shared: Arc<Shared>,
    launcher: impl Launcher,
    mut queue: mpsc::UnboundedReceiver<Launch>,
) {
    while let Some(Launch {
        before,
        runner,
        run,
    }) = queue.recv().await
    {
        if let Some(before) = before {
            let _ = launcher.stop(&before).await;
        }
        let leads = |shared: &Shared| {
            let mut state = shared.lock();
            state
                .entry(&runner.run)
                .is_ok_and(|entry| entry.leads(&runner).is_ok())
        };
        if !leads(&shared) {
            continue;
        }
        if let Err(error) = launcher.start(&runner, &run).await {
            if let Ok(entry) = shared.lock().entry(&runner.run) {
                entry.ended(&runner, &format!("{error:#}"));
            }
            shared.changes.send_replace(());
        }
    }
}

/// Send `run`'s updates after the event numbered `after`, as
/// `service::Service::watch_run` does, until the receiver is dropped.
async fn follow(shared: Arc<Shared>, run: String, mut after: i64, sender: mpsc::Sender<Update>) {
    let mut changes = shared.changes.subscribe();
    let mut waiting = None;
    // Which reply was shown, by what it follows and how often it restarted,
    // and how much of it.
    let mut shown: Option<(i64, u64, usize)> = None;
    loop {
        let mut updates = Vec::new();
        {
            let mut state = shared.lock();
            let Ok(entry) = state.entry(&run) else {
                return;
            };
            for (seq, event) in (1..).zip(&entry.events).skip(after.max(0) as usize) {
                updates.push(Update::Saved {
                    seq,
                    event: event.clone(),
                });
                after = seq;
            }
            let now: Vec<String> = entry
                .inputs
                .iter()
                .filter_map(|input| match input {
                    Event::User { text } => Some(text.clone()),
                    _ => None,
                })
                .collect();
            if waiting.as_ref() != Some(&now) {
                updates.push(Update::Waiting(now.clone()));
                waiting = Some(now);
            }
            let reply = &entry.reply;
            if reply.after == after {
                let text = |from: usize| Update::Live(Live::Text(reply.text[from..].to_owned()));
                match shown {
                    Some((of, restarts, len)) if of == after && restarts == reply.restarts => {
                        if reply.text.len() > len {
                            updates.push(text(len));
                        }
                    }
                    Some((of, ..)) if of == after => {
                        updates.push(Update::Live(Live::Restart));
                        if !reply.text.is_empty() {
                            updates.push(text(0));
                        }
                    }
                    // The reply so far, always, when the watch starts.
                    None => updates.push(text(0)),
                    Some(_) if !reply.text.is_empty() => updates.push(text(0)),
                    Some(_) => {}
                }
                shown = Some((after, reply.restarts, reply.text.len()));
            }
        }
        for update in updates {
            if sender.send(update).await.is_err() {
                return;
            }
        }
        tokio::select! {
            () = sender.closed() => return,
            changed = changes.changed() => if changed.is_err() {
                return;
            },
        }
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}
