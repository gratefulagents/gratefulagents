//! Logins, runs and their history: everything behind the user interface.
//!
//! The desktop app calls [`Service`] directly. In the cloud a server will
//! offer the same methods over the network, with Postgres for the database
//! and a pod for each run, so they deal only in plain data.

mod db;

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rig_core::http_client::DynHttpClient;
use runner_core::agent::Agent;
use runner_core::chatgpt::{ChatGpt, Login};
use runner_core::event::{Event, Live, Outcome};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use db::Db;
pub use db::{Run, Status};

/// What [`Service::watch_run`] reports, in order.
#[derive(Clone, Debug, PartialEq)]
pub enum Update {
    /// An event was saved. Any live text before it is now part of it.
    Saved { seq: i64, event: Event },
    /// Progress that is not saved yet.
    Live(Live),
    /// The messages the agent has not read yet, replacing any reported before.
    Waiting(Vec<String>),
}

#[derive(Clone)]
pub struct Service(Arc<Inner>);

struct Inner {
    db: Db,
    home: PathBuf,
    http: DynHttpClient,
    login: Login,
    running: Mutex<HashMap<String, Arc<Running>>>,
    signals: broadcast::Sender<Signal>,
    tasks: TaskTracker,
    /// Held for as long as the service is open.
    _lock: File,
}

struct Running {
    cancel: CancellationToken,
    /// The reply being written, for anyone who starts watching midway.
    reply: Mutex<Reply>,
}

#[derive(Clone, Default)]
struct Reply {
    /// The number of the last event saved before this reply. Text that comes
    /// after a later event is part of something already saved.
    after: i64,
    text: String,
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
    /// Open the data in `home`, creating it if needed. Only one process may
    /// have it open, because opening it ends whatever was left running.
    pub async fn open(home: &Path, http: DynHttpClient) -> Result<Self> {
        create_private(home).with_context(|| format!("could not create {}", home.display()))?;
        let lock = File::create(home.join("lock"))?;
        ensure!(
            lock.try_lock().is_ok(),
            "Grateful is already running with the data in {}",
            home.display()
        );
        let db = Db::open(&home.join("grateful.db")).await?;
        db.interrupt_running().await?;
        Ok(Self(Arc::new(Inner {
            db,
            home: home.to_owned(),
            login: Login::open(home, http.clone()),
            http,
            running: Mutex::default(),
            signals: broadcast::channel(4096).0,
            tasks: TaskTracker::new(),
            _lock: lock,
        })))
    }

    pub fn login(&self) -> &Login {
        &self.0.login
    }

    /// Start a run in the directory `workspace`.
    pub async fn create_run(&self, workspace: &Path, model: &str, prompt: &str) -> Result<Run> {
        let prompt = prompt.trim();
        ensure!(!prompt.is_empty(), "say what you want done");
        ensure!(
            workspace.is_absolute() && workspace.is_dir(),
            "{} is not a folder",
            workspace.display()
        );
        let workspace = workspace
            .to_str()
            .context("the folder's name is not valid text")?;
        let run = self.0.db.create_run(workspace, model, prompt).await?;
        self.launch(&run);
        Ok(run)
    }

    /// Say something to a run. A working agent reads it before its next model
    /// call; an idle run starts again.
    pub async fn send_message(&self, run: &str, text: &str) -> Result<()> {
        let text = text.trim();
        ensure!(!text.is_empty(), "the message is empty");
        match self.0.db.add_input(run, text).await? {
            Some(run) => self.launch(&run),
            None => self.0.changed(run),
        }
        Ok(())
    }

    /// Stop a run's agent. Does nothing if it is not working.
    pub fn cancel_run(&self, run: &str) {
        if let Some(running) = lock(&self.0.running).get(run) {
            running.cancel.cancel();
        }
    }

    /// The runs, newest activity first: now, and again whenever one changes.
    pub fn watch_runs(&self) -> mpsc::Receiver<Vec<Run>> {
        let (sender, receiver) = mpsc::channel(8);
        let mut signals = self.0.signals.subscribe();
        let inner = self.0.clone();
        tokio::spawn(async move {
            while let Ok(runs) = inner.db.runs().await {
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

    /// Stop every agent and wait for them to save where they got to.
    pub async fn shutdown(&self) {
        for running in lock(&self.0.running).values() {
            running.cancel.cancel();
        }
        self.0.tasks.close();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.0.tasks.wait()).await;
    }

    /// Run the agent for `run`, which the database already has as running.
    /// This is the step that becomes "create a pod" in the cloud.
    fn launch(&self, run: &Run) {
        let running = Arc::new(Running {
            cancel: CancellationToken::new(),
            reply: Mutex::default(),
        });
        lock(&self.0.running).insert(run.id.clone(), running.clone());
        self.0.changed(&run.id);

        let store = RunStore {
            inner: self.0.clone(),
            run: run.id.clone(),
            running: running.clone(),
        };
        let agent = Agent {
            store: store.clone(),
            model: ChatGpt {
                tokens: self.0.login.clone(),
                http: self.0.http.clone(),
                model: run.model.clone(),
            },
            workspace: PathBuf::from(&run.workspace),
            outputs: self.0.home.join("outputs").join(&run.id),
        };
        self.0.tasks.spawn(async move {
            let cancel = running.cancel.clone();
            let failure = match tokio::spawn(async move { agent.run(&cancel).await }).await {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(format!("{error:#}")),
                Err(crash) => Some(format!("the agent crashed: {crash}")),
            };
            if let Some(error) = failure {
                // If this fails too, the run shows as interrupted next time.
                let _ = runner_core::Store::finish(&store, Outcome::Failed { error }).await;
            }
            // The user may have started the run again already.
            let mut all = lock(&store.inner.running);
            if all
                .get(&store.run)
                .is_some_and(|now| Arc::ptr_eq(now, &running))
            {
                all.remove(&store.run);
            }
        });
    }
}

impl Inner {
    /// Tell watchers the database has something new for `run`.
    fn changed(&self, run: &str) {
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
        let mut waiting = Vec::new();
        let mut reply = Some(reply).filter(|reply| !reply.text.is_empty());
        loop {
            for (seq, event) in self.db.events(run, after).await? {
                after = seq;
                sender.send(Update::Saved { seq, event }).await?;
            }
            let now = self.db.inputs(run).await?;
            if now != waiting {
                waiting = now.clone();
                sender.send(Update::Waiting(now)).await?;
            }
            if let Some(reply) = reply.take().filter(|reply| reply.after == after) {
                sender.send(Update::Live(Live::Text(reply.text))).await?;
            }
            loop {
                tokio::select! {
                    () = sender.closed() => return Ok(()),
                    signal = signals.recv() => match signal {
                        Ok(signal) if signal.run != run => {}
                        Ok(Signal { live: Some((follows, live)), .. }) => {
                            if follows == after {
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

#[derive(Clone)]
struct RunStore {
    inner: Arc<Inner>,
    run: String,
    running: Arc<Running>,
}

impl RunStore {
    /// Events up to number `last` are saved, so a new reply begins.
    fn saved(&self, last: i64) {
        *lock(&self.running.reply) = Reply {
            after: last,
            text: String::new(),
        };
        self.inner.changed(&self.run);
    }
}

impl runner_core::Store for RunStore {
    async fn load(&self) -> Result<Vec<Event>> {
        let events = self.inner.db.events(&self.run, 0).await?;
        self.saved(events.last().map_or(0, |(seq, _)| *seq));
        Ok(events.into_iter().map(|(_, event)| event).collect())
    }

    async fn take_inputs(&self) -> Result<Vec<Event>> {
        let (last, taken) = self.inner.db.take_inputs(&self.run).await?;
        if !taken.is_empty() {
            self.saved(last);
        }
        Ok(taken)
    }

    async fn append(&self, events: &[Event]) -> Result<()> {
        self.saved(self.inner.db.append(&self.run, events).await?);
        Ok(())
    }

    async fn finish(&self, outcome: Outcome) -> Result<Vec<Event>> {
        let (last, more) = self.inner.db.finish(&self.run, outcome).await?;
        self.saved(last);
        Ok(more)
    }

    fn live(&self, live: Live) {
        let mut reply = lock(&self.running.reply);
        match &live {
            Live::Text(more) => reply.text.push_str(more),
            Live::Restart => reply.text.clear(),
        }
        let live = Some((reply.after, live));
        let run = self.run.clone();
        let _ = self.inner.signals.send(Signal { run, live });
    }
}

/// Where a user's data lives unless they say otherwise with `GRATEFUL_HOME`.
pub fn default_home() -> Result<PathBuf> {
    if let Some(home) = std::env::var_os("GRATEFUL_HOME") {
        return Ok(home.into());
    }
    let config =
        dirs::config_dir().context("this system has no config folder; set GRATEFUL_HOME")?;
    Ok(config.join("grateful-next"))
}

/// Create `dir` for the user alone: it holds conversations and the sign-in.
fn create_private(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}
