//! Runs on this Mac outlast the app. Their agents work in a process of their
//! own, which an app starts when there is none and talks to through a socket
//! in the data folder. It ends once idle and no app has been open for a
//! while, unless an automation, Slack or a phone may start a run. Once idle
//! it also makes way for a newer build, which it hands over to by itself if
//! no app is open, or for another if it lost its macOS session.
//!
//! The app's [`Service`] still reads and writes the database itself. Only
//! what lives in the agents' process goes through the socket: starting and
//! stopping agents, deleting runs, and watching them, which brings their live
//! text, the commands they left running and how their MCP servers are. Each
//! request is a line of JSON on a connection of its own, answered by a line,
//! or by a line for each update of a watch.
//!
//! Only this user's programs outside a sandbox may connect. A command the
//! agent runs could otherwise answer the run's own questions.

mod bootstrap;
#[cfg(test)]
mod tests;
mod window;

pub use window::{ComputerUse, DesktopRequest, WindowSession, WindowTurn};

use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use rig_core::http_client::DynHttpClient;
use runner_core::event::{Live, Outcome};
use runner_core::login::Login;
use runner_core::mcp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::db::Db;
use crate::phones::Door;
use crate::{Run, Service, TokenSource, Update, lock};

/// The socket, in the data folder.
const SOCKET: &str = "background.sock";
/// Where the background process says what went wrong.
const LOG: &str = "background.log";
/// How long the background process stays once nothing works and no app is
/// open, so that one started again soon finds it.
pub const LINGER: Duration = Duration::from_secs(60);
/// How long an app waits for the background process it started.
const STARTING: Duration = Duration::from_secs(20);
/// How long it waits before starting another, in case that one ended: longer
/// than one waits to take over.
const START_AGAIN: Duration = Duration::from_secs(12);
/// How long a background process waits for the one before to let go of the
/// data, as it does when it ends.
const TAKING_OVER: Duration = Duration::from_secs(10);
/// How long an app waits for an answer, which may take deleting a big copy.
const PATIENCE: Duration = Duration::from_secs(300);
/// How long a watch that was cut off waits before it follows again.
const AGAIN: Duration = Duration::from_millis(300);
/// How often a run's MCP servers are looked at for an app that watches it.
const MCP_EVERY: Duration = Duration::from_secs(1);
/// How long after the last run ended its end is surely known everywhere.
const SETTLED: Duration = Duration::from_secs(1);
/// What one that is older than the app says to what is new in it, so this
/// stays as it is.
const UNKNOWN: &str = "The gratefulagents background process does not know that request.";
/// Only this answer means the agent definitely did not start. Never retry a
/// launch just because the connection went away.
const RESTARTING: &str = "The background process lost its connection to macOS. It needs to restart \
                          before starting this run.";

/// A server set up in the app, which keeps the sign-ins. Runs in the
/// background ask it for access tokens, as runs in the app do.
#[derive(Clone, Serialize, Deserialize)]
pub struct Server {
    pub address: String,
    pub install_token: String,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server")
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

/// What makes the source of access tokens a server gives.
type ServerTokens = dyn Fn(&Server, &Login) -> Option<Arc<dyn TokenSource>> + Send + Sync;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
enum Request {
    /// The app is the build made at `built`: a newer one takes over.
    Hello {
        built: u64,
        /// A replacement would inherit a working connection to macOS.
        #[serde(default)]
        can_restart: bool,
    },
    /// Start an agent for a run the app marked running.
    Launch {
        run: String,
        stopped: bool,
    },
    /// Only a helper that knows to restrict the conversation may start one.
    CheckProjects,
    /// And only one that asks which folder a worker is for may have several.
    CheckWorkspaces,
    /// The app changed the run in the database.
    Changed {
        run: String,
    },
    Cancel {
        run: String,
    },
    /// The user wants what they wrote read now.
    ReadNow {
        run: String,
    },
    /// The user stopped a subagent, or wrote to it.
    Stopped {
        run: String,
        call_id: String,
        stopped: bool,
    },
    /// The user stopped one command the run's agent left running.
    StopCommand {
        run: String,
        session: u32,
    },
    Delete {
        run: String,
        lose_work: bool,
    },
    /// Whether no agent works on the run, after a moment for one to end.
    Idle {
        run: String,
    },
    /// Whether an agent works on the run now.
    AtWork {
        run: String,
    },
    /// The commands the run's agent left running.
    LeftRunning {
        run: String,
    },
    Server {
        server: Option<Server>,
    },
    Slack {
        request: crate::slack::Request,
    },
    Phones {
        request: crate::phones::Request,
    },
    Automation {
        change: Box<api::automation::Change>,
    },
    WatchRuns {
        #[serde(default)]
        picker: bool,
    },
    ShareWindow {
        run: String,
        seq: i64,
        #[serde(rename = "app")]
        target: runner_core::computer::Target,
        control: bool,
    },
    StartWindow {
        turn: Box<WindowTurn>,
    },
    DesktopTurn {
        run: Option<String>,
        folder: Option<PathBuf>,
        model: String,
        message: runner_core::picture::Message,
    },
    WatchRun {
        run: String,
        after: i64,
    },
}

/// What a watch sends, a line at a time.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Sent {
    Runs(Vec<Run>),
    Update(Update),
    Mcp(Vec<(String, mcp::Status)>),
}

/// What the background process for `home` runs from: a copy of the program,
/// under a name of its own, so that neither rebuilding the app nor stopping
/// it by name stops the runs.
fn program(home: &Path) -> PathBuf {
    home.join("bin").join("gratefulagents-background")
}

/// Put a copy of this program there. One already running keeps its own.
fn place(home: &Path) -> Result<PathBuf> {
    let own = std::env::current_exe()?;
    let built = std::fs::metadata(&own)?.modified()?;
    let bin = home.join("bin");
    crate::create_private(&bin)?;
    let program = program(home);
    let copy = bin.join(format!(".gratefulagents-background-{}", std::process::id()));
    std::fs::copy(&own, &copy).with_context(|| format!("could not copy {}", own.display()))?;
    // It is the same build.
    std::fs::File::options()
        .write(true)
        .open(&copy)?
        .set_modified(built)?;
    std::fs::rename(&copy, &program)?;
    Ok(program)
}

/// Put this build in place if it is newer than the one there. A background
/// process that is busy now hands over to it later, when no app may be open.
pub fn offer_background(home: &Path) -> Result<()> {
    if made(&program(home)) < built() {
        place(home)?;
    }
    Ok(())
}

/// Go on in this process as the build in place, started with `args`. Comes
/// back only if that fails, to say why.
pub fn hand_over(home: &Path, args: &[&OsStr]) -> anyhow::Error {
    let error = std::process::Command::new(program(home)).args(args).exec();
    anyhow::Error::new(error).context("could not hand over to the newer gratefulagents")
}

/// Start this program again apart from the app, with `args`, to serve the
/// runs in `home`, outside the terminal's session, which may close.
pub fn start_background(home: &Path, args: &[&OsStr]) -> Result<()> {
    ensure!(
        !bootstrap::lost(),
        "gratefulagents lost its connection to macOS. Quit and reopen the app from Finder."
    );
    let program = place(home)?;
    let log = std::fs::File::options()
        .create(true)
        .append(true)
        .open(home.join(LOG))?;
    let mut command = std::process::Command::new(&program);
    command
        .args(args)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    unsafe extern "C" {
        fn setsid() -> i32;
    }
    // SAFETY: setsid is safe to call between fork and exec.
    unsafe {
        command.pre_exec(|| {
            setsid();
            Ok(())
        })
    };
    let mut child = command.spawn()?;
    // Reaped once it ends, if this app is still there.
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Serve the runs in `home` to apps, with their agents working here, until
/// nothing works and no app has been open for `linger`, a newer build of the
/// app is there to take over, or the system ends this process, as when the
/// user logs out. `tokens` gives runs their access tokens from a server an
/// app hands over, and `door` says where phones come in. Whether to
/// [`hand_over`] now, as no app is open to start the newer build.
pub async fn serve(
    home: &Path,
    http: DynHttpClient,
    linger: Duration,
    tokens: impl Fn(&Server, &Login) -> Option<Arc<dyn TokenSource>> + Send + Sync + 'static,
    door: Door,
) -> Result<bool> {
    let tokens = Box::new(tokens);
    serve_inner(home, http, linger, tokens, None, door, bootstrap::lost).await
}

/// As [`serve`], with what `store` keeps: Slack, and the server, which an app
/// may not be there to hand over. Only the process that holds the service
/// lock may run the Slack listener. Phones come in where the sandbox lets no
/// command.
pub async fn serve_with_slack(
    home: &Path,
    http: DynHttpClient,
    linger: Duration,
    tokens: impl Fn(&Server, &Login) -> Option<Arc<dyn TokenSource>> + Send + Sync + 'static,
    store: crate::Credentials,
) -> Result<bool> {
    let door = Door::default();
    let tokens = Box::new(tokens);
    serve_inner(
        home,
        http,
        linger,
        tokens,
        Some(store),
        door,
        bootstrap::lost,
    )
    .await
}

async fn serve_inner(
    home: &Path,
    http: DynHttpClient,
    linger: Duration,
    tokens: Box<ServerTokens>,
    store: Option<crate::Credentials>,
    door: Door,
    lost: fn() -> bool,
) -> Result<bool> {
    // From the start, so that it never ends without clearing up.
    let mut ended = signal(SignalKind::terminate())?;
    let mut interrupted = signal(SignalKind::interrupt())?;
    // Before a newer one may be put in its place.
    let built = built();
    let since = Instant::now();
    let service = loop {
        match Service::open(home, http.clone()).await {
            Err(error) if error.is::<crate::Busy>() && since.elapsed() < TAKING_OVER => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            opened => break opened?,
        }
    };
    if !lost() {
        service.0.connection.watch(lost);
    }
    let socket = home.join(SOCKET);
    // Left by one that was killed, as the lock says no other is here.
    match std::fs::remove_file(&socket) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error)?,
        _ => {}
    }
    let listener = UnixListener::bind(&socket)
        .with_context(|| format!("could not listen at {}", socket.display()))?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    // Before anything here may start a run.
    if let Some(store) = &store {
        match store.server().await {
            Ok(None) => {}
            Ok(server) => share(&service, &*tokens, server.as_ref()),
            Err(error) => eprintln!("{error:#}"),
        }
    }
    let slack = match store {
        Some(store) => Some(crate::slack::Manager::open(service.clone(), store).await?),
        None => None,
    };
    let host = Arc::new(Host {
        phones: crate::phones::Manager::open(service.clone(), door).await?,
        service: service.clone(),
        tokens,
        slack,
        built,
        retire: AtomicBool::new(false),
        lost,
        pending: AtomicUsize::new(0),
        apps: AtomicUsize::new(0),
    });
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    service.0.tasks.spawn(service.clone().schedule());
    let mut alone = Instant::now();
    let mut worked = Instant::now();
    let mut connections = tokio::task::JoinSet::new();
    let handing_over = loop {
        tokio::select! {
            accepted = listener.accept() => {
                if let Ok((stream, _)) = accepted
                    && allowed(&stream)
                {
                    host.pending.fetch_add(1, Ordering::Relaxed);
                    connections.spawn(host.clone().answer(stream));
                }
            }
            _ = ended.recv() => break false,
            _ = interrupted.recv() => break false,
            _ = tick.tick() => {
                while connections.try_join_next().is_some() {}
                let pending = host.pending.load(Ordering::Acquire) > 0;
                let app = host.apps.load(Ordering::Relaxed) > 0;
                let others = host.slack.as_ref().is_some_and(|s| s.enabled())
                    || host.phones.enabled();
                let busy = service.busy() || host.phones.telling();
                if busy {
                    worked = Instant::now();
                }
                if busy || pending || app || others {
                    alone = Instant::now();
                }
                // Let a request finish, especially one starting an agent.
                if busy || pending {
                    continue;
                }
                let lost = service.0.connection.lost();
                let retire = (lost || host.retire.load(Ordering::Relaxed))
                    && worked.elapsed() >= SETTLED;
                if !retire && alone.elapsed() < linger {
                    continue;
                }
                // An app that is open starts the next one, if there is to be one.
                if app || !others && matches!(service.next_automation().await, Ok(None)) {
                    if lost {
                        eprintln!("Stopping after losing the connection to macOS.");
                    }
                    break false;
                }
                // The next one would not have the connection to macOS either.
                if retire && !lost && made(&program(home)) > host.built {
                    break true;
                }
                alone = Instant::now();
            }
        }
    };
    drop(listener);
    let _ = std::fs::remove_file(&socket);
    connections.shutdown().await;
    if let Some(slack) = &host.slack {
        slack.stop().await;
    }
    host.phones.stop().await;
    service.shutdown().await;
    Ok(handing_over)
}

/// Have runs of `service` ask `server` for their access tokens, or none.
fn share(service: &Service, tokens: &ServerTokens, server: Option<&Server>) {
    for provider in runner_core::Provider::ALL {
        let tokens = server.and_then(|server| tokens(server, service.login(provider)));
        service.set_tokens(provider, tokens);
    }
}

/// When the build of this program was made. Looked up once, as a newer one
/// may be put in its place.
fn built() -> u64 {
    static BUILT: LazyLock<u64> =
        LazyLock::new(|| made(&std::env::current_exe().unwrap_or_default()));
    *BUILT
}

/// When the build at `program` was made, in nanoseconds since 1970, or 0 if
/// there is none.
fn made(program: &Path) -> u64 {
    let modified = std::fs::metadata(program).and_then(|file| file.modified());
    let since = modified
        .ok()
        .and_then(|at| at.duration_since(UNIX_EPOCH).ok());
    since.map_or(0, |since| since.as_nanos() as u64)
}

/// Whether the program at the other end may use the runs: one of this
/// user's, and not in a sandbox unless this process is in the same one.
fn allowed(stream: &UnixStream) -> bool {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    let Ok(peer) = stream.peer_cred() else {
        return false;
    };
    // SAFETY: geteuid cannot fail.
    if peer.uid() != unsafe { geteuid() } {
        return false;
    }
    let Some(pid) = peer.pid() else { return false };
    !sandboxed(pid) || sandboxed(std::process::id() as i32)
}

/// Whether the process `pid` is in a sandbox. One that is already gone, so
/// that it cannot be told, counts as in one.
#[cfg(target_os = "macos")]
fn sandboxed(pid: i32) -> bool {
    unsafe extern "C" {
        fn sandbox_check(pid: i32, operation: *const std::ffi::c_char, kind: i32, ...) -> i32;
    }
    // SAFETY: with no operation, it only looks the process up.
    unsafe { sandbox_check(pid, std::ptr::null(), 0) != 0 }
}

#[cfg(not(target_os = "macos"))]
fn sandboxed(_pid: i32) -> bool {
    false
}

/// The background process, as apps see it.
struct Host {
    service: Service,
    tokens: Box<ServerTokens>,
    slack: Option<crate::slack::Manager>,
    phones: crate::phones::Manager,
    built: u64,
    /// A newer build is there to take over once nothing works.
    retire: AtomicBool,
    /// Checks the bootstrap port, not whether the internet is reachable.
    lost: fn() -> bool,
    /// Connections with a request still to answer, and all open connections.
    pending: AtomicUsize,
    apps: AtomicUsize,
}

/// Counts a connection while it is open.
struct Open<'a>(&'a AtomicUsize);

impl Drop for Open<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

impl Host {
    async fn answer(self: Arc<Self>, stream: UnixStream) {
        let pending = Open(&self.pending);
        self.apps.fetch_add(1, Ordering::Relaxed);
        let _open = Open(&self.apps);
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let Ok(Some(line)) = lines.next_line().await else {
            return;
        };
        let request = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(_) => {
                let _ = write_line(&mut write, &Err::<Value, _>(UNKNOWN)).await;
                return;
            }
        };
        let mut _picker = None;
        let (watched, after) = match request {
            Request::WatchRuns { picker } => {
                if picker {
                    let count = &self.service.0.pickers;
                    count.fetch_add(1, Ordering::Release);
                    _picker = Some(Open(count));
                }
                (None, 0)
            }
            Request::ShareWindow {
                run,
                seq,
                target,
                control,
            } => {
                drop(pending);
                let picked = self.pick(&run, seq, target, control).await;
                let _ = self.service.share(picked, false, lines, write).await;
                return;
            }
            Request::StartWindow { turn } => {
                drop(pending);
                let picked = self.start_window(*turn).await;
                let _ = self.service.share(picked, true, lines, write).await;
                return;
            }
            Request::DesktopTurn {
                run,
                folder,
                model,
                message,
            } => {
                let prepared = self.prepare_turn(run, folder, &model, message).await;
                let _ = self.desktop_turn(prepared, lines, write).await;
                return;
            }
            Request::WatchRun { run, after } => (Some(run), after),
            Request::Launch { stopped: false, .. } if self.service.0.connection.lost() => {
                // This app is waiting to start our replacement. Keep the
                // connection open until the listening socket is gone.
                if write_line(&mut write, &Err::<Value, _>(RESTARTING))
                    .await
                    .is_ok()
                {
                    drop(pending);
                    let _ = lines.next_line().await;
                }
                return;
            }
            request => {
                let answer = self.handle(request).await;
                let _ = write_line(&mut write, &answer.map_err(|error| format!("{error:#}"))).await;
                return;
            }
        };
        drop(pending);
        let _ = self.watch(watched, after, lines, write).await;
    }

    async fn handle(&self, request: Request) -> Result<Value> {
        let service = &self.service;
        match request {
            Request::Hello { built, can_restart } => {
                if built > self.built {
                    self.retire.store(true, Ordering::Relaxed);
                }
                // Even a helper that began disconnected can now be replaced.
                if can_restart {
                    service.0.connection.watch(self.lost);
                }
            }
            Request::CheckProjects | Request::CheckWorkspaces => {}
            Request::Launch { run, stopped } => {
                // Unless it is no longer running, which would be the app's
                // mistake.
                if let Some(run) = service.0.db.resume(&run).await? {
                    let cancel = CancellationToken::new();
                    if stopped {
                        cancel.cancel();
                    }
                    service.launch(&run, cancel);
                }
            }
            Request::Changed { run } => service.0.wrote(&run),
            Request::Cancel { run } => service.cancel_run(&run).await?,
            Request::ReadNow { run } => service.read_now(&run).await?,
            Request::Stopped {
                run,
                call_id,
                stopped,
            } => service.stopped(&run, &call_id, stopped).await?,
            Request::StopCommand { run, session } => service.stop_command(&run, session).await?,
            Request::Delete { run, lose_work } => service.delete_run(&run, lose_work).await?,
            Request::Idle { run } => return Ok(Value::Bool(service.idle(&run).await?)),
            Request::AtWork { run } => return Ok(Value::Bool(service.at_work(&run).await?)),
            Request::LeftRunning { run } => {
                return Ok(serde_json::to_value(service.left_running(&run).await?)?);
            }
            Request::Server { server } => share(service, &*self.tokens, server.as_ref()),
            Request::Slack { request } => {
                let reply = match &self.slack {
                    Some(manager) => manager.handle(request).await,
                    None if matches!(request, crate::slack::Request::Status) => {
                        Ok(serde_json::to_value(api::slack::Status::default())?)
                    }
                    None => Err(crate::slack::unavailable()),
                };
                return Ok(serde_json::to_value(reply)?);
            }
            Request::Phones { request } => return self.phones.handle(request).await,
            Request::Automation { change } => service.apply_automation(*change).await?,
            Request::WatchRuns { .. }
            | Request::ShareWindow { .. }
            | Request::StartWindow { .. }
            | Request::DesktopTurn { .. }
            | Request::WatchRun { .. } => {
                bail!("not a question")
            }
        }
        Ok(Value::Null)
    }

    /// Send the runs, or the updates of the run `watched`, until the app goes.
    async fn watch(
        &self,
        watched: Option<String>,
        after: i64,
        mut lines: Lines<BufReader<OwnedReadHalf>>,
        mut write: OwnedWriteHalf,
    ) -> Result<()> {
        let (mut runs, mut updates) = match &watched {
            None => (Some(self.service.watch_runs()), None),
            Some(run) => (None, Some(self.service.watch_run(run, after))),
        };
        let mut every = tokio::time::interval(MCP_EVERY);
        let mut status = None;
        loop {
            let sent = tokio::select! {
                listed = next(&mut runs) => match listed {
                    Some(listed) => Sent::Runs(listed),
                    None => return Ok(()),
                },
                update = next(&mut updates) => match update {
                    Some(update) => Sent::Update(update),
                    None => return Ok(()),
                },
                _ = every.tick(), if watched.is_some() => {
                    let now = self.service.run_mcp_status(watched.as_deref().unwrap_or_default());
                    if status.as_ref() == Some(&now) {
                        continue;
                    }
                    status = Some(now.clone());
                    Sent::Mcp(now)
                }
                // The app went, or said more than it should.
                _ = lines.next_line() => return Ok(()),
            };
            write_line(&mut write, &sent).await?;
        }
    }
}

/// What `receiver` gives next, if there is one: never, if there is none.
async fn next<T>(receiver: &mut Option<mpsc::Receiver<T>>) -> Option<T> {
    match receiver {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

async fn write_line(write: &mut OwnedWriteHalf, value: &impl Serialize) -> Result<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    write.write_all(&line).await?;
    Ok(())
}

type Queued = (Request, Option<oneshot::Sender<Result<Value>>>);

/// How an app reaches the background process, starting it if it is not
/// there.
#[derive(Clone)]
pub(crate) struct Background(Arc<Link>);

struct Link {
    socket: PathBuf,
    log: PathBuf,
    start: Box<dyn Fn() -> Result<()> + Send + Sync>,
    built: u64,
    picker: AtomicBool,
    /// Requests that change something, sent one after another, in order.
    queue: mpsc::UnboundedSender<Queued>,
    /// The server to hand to each background process.
    server: Mutex<Option<Server>>,
    /// How the MCP servers of each run watched are.
    mcp: Mutex<HashMap<String, Vec<(String, mcp::Status)>>>,
    /// One start at a time.
    starting: tokio::sync::Mutex<()>,
}

impl Service {
    /// Open the data in `home` for an app, attached to the background process
    /// its runs work in, which `start` starts when there is none. See
    /// [`serve`].
    pub async fn attach(
        home: &Path,
        http: DynHttpClient,
        start: impl Fn() -> Result<()> + Send + Sync + 'static,
    ) -> Result<Self> {
        crate::create_private(home)
            .with_context(|| format!("could not create {}", home.display()))?;
        let socket = home.join(SOCKET);
        // The system's limit, with the zero at the end.
        ensure!(
            socket.as_os_str().len() < 104,
            "The path {} is too long to talk to the gratefulagents background process through. Set \
             GRATEFUL_HOME to a shorter one.",
            home.display()
        );
        let db = Db::open(&home.join("grateful.db")).await?;
        let (queue, queued) = mpsc::unbounded_channel();
        let link = Arc::new(Link {
            socket,
            log: home.join(LOG),
            start: Box::new(start),
            built: built(),
            picker: AtomicBool::new(false),
            queue,
            server: Mutex::default(),
            mcp: Mutex::default(),
            starting: tokio::sync::Mutex::default(),
        });
        tokio::spawn(in_order(Arc::downgrade(&link), queued));
        // Say which build this is, whether or not this app started it.
        exchange(link.connect().await?, &link.hello()).await?;
        Ok(Self::with(home, http, db, None, Some(Background(link))))
    }

    /// Have runs in the background ask `server` for access tokens too, as
    /// [`Service::set_tokens`] does for those in this process.
    pub fn share_server(&self, server: Option<Server>) {
        if let Some(background) = &self.0.background {
            *lock(&background.0.server) = server.clone();
            background.send(Request::Server { server });
        }
    }
}

impl Background {
    fn send(&self, request: Request) {
        // Fails only once the app is closing.
        let _ = self.0.queue.send((request, None));
    }

    /// Send `request` after those before it.
    async fn call(&self, request: Request) -> Result<Value> {
        let (reply, answer) = oneshot::channel();
        self.0.queue.send((request, Some(reply)))?;
        answer.await?
    }

    /// Send `request` now, for what may take long and need not wait its
    /// turn.
    async fn ask(&self, request: Request) -> Result<Value> {
        exchange(self.0.connect().await?, &request).await
    }

    pub(crate) async fn slack(&self, request: crate::slack::Request) -> Result<Value> {
        self.ask(Request::Slack { request }).await
    }

    pub(crate) async fn automation(&self, change: api::automation::Change) -> Result<()> {
        let request = Request::Automation {
            change: Box::new(change),
        };
        self.ask(request).await?;
        Ok(())
    }

    // An older helper finishing its runs would otherwise accept Launch and
    // give this conversation all the tools of an ordinary run.
    pub(crate) async fn check_projects(&self) -> Result<()> {
        self.ask(Request::CheckProjects).await.map(drop).map_err(|error| {
            if error.to_string() == UNKNOWN {
                anyhow!("Wait for runs from before the update to finish before starting the project conversation.")
            } else {
                error
            }
        })
    }

    pub(crate) async fn phones(&self, request: crate::phones::Request) -> Result<Value> {
        let answer = self.ask(Request::Phones { request }).await;
        answer.map_err(|error| match error.to_string() == UNKNOWN {
            true => anyhow!(
                "Runs from before gratefulagents was updated are still at work. This is ready once \
                 they are done."
            ),
            false => error,
        })
    }

    // An older one still knows only the conversation's own folder, and would
    // start workers there without saying so.
    pub(crate) async fn check_workspaces(&self) -> Result<()> {
        let answer = self.ask(Request::CheckWorkspaces).await;
        answer.map(drop).map_err(|error| match error.to_string() == UNKNOWN {
            true => anyhow!(
                "Wait for runs from before the update to finish before adding a folder to a project."
            ),
            false => error,
        })
    }

    pub(crate) fn changed(&self, run: &str) {
        self.send(Request::Changed {
            run: run.to_owned(),
        });
    }

    pub(crate) fn at_app(&self, now: crate::phones::AtApp) {
        let request = crate::phones::Request::AtApp(now);
        self.send(Request::Phones { request });
    }

    /// Have an agent work on `run`, which `service` marked running. If none
    /// can, the run fails, saying why.
    pub(crate) fn launch(&self, service: &Service, run: &str, stopped: bool) {
        let (reply, answer) = oneshot::channel();
        let launch = Request::Launch {
            run: run.to_owned(),
            stopped,
        };
        let _ = self.0.queue.send((launch, Some(reply)));
        let (inner, run) = (service.0.clone(), run.to_owned());
        tokio::spawn(async move {
            let Ok(Err(error)) = answer.await else {
                return;
            };
            let error = format!("{error:#}");
            if inner
                .db
                .finish(&run, Outcome::Failed { error })
                .await
                .is_ok()
            {
                inner.changed(&run);
            }
        });
    }

    pub(crate) async fn cancel(&self, run: &str) -> Result<()> {
        let run = run.to_owned();
        self.call(Request::Cancel { run }).await.map(drop)
    }

    pub(crate) async fn read_now(&self, run: &str) -> Result<()> {
        let run = run.to_owned();
        self.call(Request::ReadNow { run }).await.map(drop)
    }

    pub(crate) async fn stopped(&self, run: &str, call_id: &str, stopped: bool) -> Result<()> {
        let request = Request::Stopped {
            run: run.to_owned(),
            call_id: call_id.to_owned(),
            stopped,
        };
        self.call(request).await.map(drop)
    }

    pub(crate) async fn delete(&self, run: &str, lose_work: bool) -> Result<()> {
        let run = run.to_owned();
        self.ask(Request::Delete { run, lose_work }).await.map(drop)
    }

    pub(crate) async fn stop_command(&self, run: &str, session: u32) -> Result<()> {
        let run = run.to_owned();
        self.ask(Request::StopCommand { run, session })
            .await
            .map(drop)
    }

    pub(crate) async fn idle(&self, run: &str) -> Result<bool> {
        let run = run.to_owned();
        let idle = self.ask(Request::Idle { run }).await?;
        Ok(idle.as_bool().unwrap_or_default())
    }

    pub(crate) async fn at_work(&self, run: &str) -> Result<bool> {
        let run = run.to_owned();
        let at_work = self.ask(Request::AtWork { run }).await?;
        Ok(at_work.as_bool().unwrap_or_default())
    }

    pub(crate) async fn left_running(&self, run: &str) -> Result<Vec<String>> {
        let run = run.to_owned();
        let left = self.ask(Request::LeftRunning { run }).await?;
        Ok(serde_json::from_value(left).unwrap_or_default())
    }

    pub(crate) fn mcp_status(&self, run: &str) -> Vec<(String, mcp::Status)> {
        lock(&self.0.mcp).get(run).cloned().unwrap_or_default()
    }

    /// As [`Service::watch_runs`]. Goes on after the background process
    /// ends, with the next one.
    pub(crate) fn watch_runs(&self) -> mpsc::Receiver<Vec<Run>> {
        let (sender, receiver) = mpsc::channel(8);
        let link = self.0.clone();
        tokio::spawn(async move {
            loop {
                let pass = |sent| match sent {
                    Sent::Runs(runs) => Some(runs),
                    _ => None,
                };
                let request = Request::WatchRuns {
                    picker: link.picker.load(Ordering::Relaxed),
                };
                let _ = link.follow(&request, &sender, pass).await;
                if sender.is_closed() {
                    return;
                }
                tokio::time::sleep(AGAIN).await;
            }
        });
        receiver
    }

    /// As [`Service::watch_run`]. Goes on after the background process ends,
    /// with the next one, from the last event seen.
    pub(crate) fn watch_run(&self, run: &str, after: i64) -> mpsc::Receiver<Update> {
        let (sender, receiver) = mpsc::channel(256);
        let (link, run) = (self.0.clone(), run.to_owned());
        tokio::spawn(async move {
            let mut after = after;
            let mut again = false;
            loop {
                if again {
                    // What was shown live may be gone or said again.
                    let over = [Update::Live(Live::Restart), Update::Waiting(Vec::new())];
                    for update in over {
                        if sender.send(update).await.is_err() {
                            break;
                        }
                    }
                }
                let request = Request::WatchRun {
                    run: run.clone(),
                    after,
                };
                let pass = |sent| match sent {
                    Sent::Update(update) => {
                        if let Update::Saved { seq, .. } = &update {
                            after = *seq;
                        }
                        Some(update)
                    }
                    Sent::Mcp(status) => {
                        lock(&link.mcp).insert(run.clone(), status);
                        None
                    }
                    Sent::Runs(_) => None,
                };
                let _ = link.follow(&request, &sender, pass).await;
                if sender.is_closed() {
                    lock(&link.mcp).remove(&run);
                    return;
                }
                again = true;
                tokio::time::sleep(AGAIN).await;
            }
        });
        receiver
    }
}

/// Send what is queued, one after another, while the app is there.
async fn in_order(link: Weak<Link>, mut queued: mpsc::UnboundedReceiver<Queued>) {
    while let Some((request, reply)) = queued.recv().await {
        let Some(link) = link.upgrade() else { return };
        let answer = link.send(&request).await;
        drop(link);
        if let Some(reply) = reply {
            let _ = reply.send(answer);
        }
    }
}

/// Send `request` and read its answer.
async fn exchange(stream: UnixStream, request: &Request) -> Result<Value> {
    let (read, mut write) = stream.into_split();
    write_line(&mut write, request).await?;
    let mut lines = BufReader::new(read).lines();
    let line = tokio::time::timeout(PATIENCE, lines.next_line())
        .await
        .context("The gratefulagents background process did not answer")??
        .context("The gratefulagents background process ended before it answered")?;
    let answer = serde_json::from_str::<Result<Value, String>>(&line)?;
    if matches!(request, Request::Launch { .. }) && answer.as_ref().is_err_and(|e| e == RESTARTING)
    {
        tokio::time::timeout(STARTING, lines.next_line())
            .await
            .context("The background process is waiting for other runs or commands to finish. Try again once they stop.")??;
    }
    answer.map_err(|error| anyhow!(error))
}

impl Link {
    fn hello(&self) -> Request {
        Request::Hello {
            built: self.built,
            can_restart: !bootstrap::lost(),
        }
    }

    async fn send(&self, request: &Request) -> Result<Value> {
        let answer = exchange(self.connect().await?, request).await;
        if matches!(request, Request::Launch { .. })
            && answer
                .as_ref()
                .is_err_and(|error| error.to_string() == RESTARTING)
        {
            return exchange(self.connect().await?, request).await;
        }
        answer
    }

    /// A connection to the background process, started first if it is not
    /// there.
    async fn connect(&self) -> Result<UnixStream> {
        // No launch may get ahead of the greeting and the shared server.
        let _one = self.starting.lock().await;
        if let Ok(stream) = UnixStream::connect(&self.socket).await {
            return Ok(stream);
        }
        let since = Instant::now();
        let mut started: Option<Instant> = None;
        loop {
            if let Ok(stream) = UnixStream::connect(&self.socket).await {
                // A new one, which has to be told what the last one was.
                self.greet().await?;
                return Ok(stream);
            }
            if since.elapsed() > STARTING {
                bail!(
                    "The gratefulagents background process did not start. {}",
                    self.last_words()
                );
            }
            // Again if the last one ended without starting.
            if started.is_none_or(|at| at.elapsed() > START_AGAIN) {
                (self.start)().context("could not start the gratefulagents background process")?;
                started = Some(Instant::now());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn greet(&self) -> Result<()> {
        exchange(UnixStream::connect(&self.socket).await?, &self.hello()).await?;
        let server = lock(&self.server).clone();
        if server.is_some() {
            let handed = Request::Server { server };
            exchange(UnixStream::connect(&self.socket).await?, &handed).await?;
        }
        Ok(())
    }

    /// What the background process last said about itself, for the user.
    fn last_words(&self) -> String {
        let log = std::fs::read_to_string(&self.log).unwrap_or_default();
        match log.lines().rev().find(|line| !line.trim().is_empty()) {
            Some(line) => format!("It said: {}", line.trim()),
            None => format!("See {}.", self.log.display()),
        }
    }

    /// Send `request` and pass on what comes back through `sender`, as
    /// `pass` makes it, until either end goes.
    async fn follow<T>(
        &self,
        request: &Request,
        sender: &mpsc::Sender<T>,
        mut pass: impl FnMut(Sent) -> Option<T>,
    ) -> Result<()> {
        let (read, mut write) = self.connect().await?.into_split();
        write_line(&mut write, request).await?;
        let mut lines = BufReader::new(read).lines();
        loop {
            let line = tokio::select! {
                () = sender.closed() => return Ok(()),
                line = lines.next_line() => line?,
            };
            let Some(line) = line else { return Ok(()) };
            if let Some(item) = pass(serde_json::from_str(&line)?)
                && sender.send(item).await.is_err()
            {
                return Ok(());
            }
        }
    }
}
