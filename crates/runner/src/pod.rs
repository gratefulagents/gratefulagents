//! `runner pod`: work on one run in a Kubernetes pod, with the settings
//! [`api::pod`] names, and exit as it says.
//!
//! Before anything else the process splits in two. The first stays process 1
//! ([`init`]): it reaps every orphan, passes signals on, and is the only one
//! that reads the pod's token. The second does the work, and it and all it
//! starts are kept from the token ([`confine`]): the agent runs what a
//! repository or a web page talks it into, and the token reaches the user's
//! ChatGPT sign-in.
//!
//! Exit codes, as [`api::pod`] has them: [`DONE`] when the pod has nothing
//! more to do, any other when its container should start again.
//!
//! The work folder lasts as long as the pod, so a container that starts
//! again finds the agent's files as it left them. A new pod clones afresh,
//! and the agent is told that earlier changes are gone ([`note`]). Keeping
//! them is a later step: save the uncommitted changes with each finished
//! turn and apply them to the new clone, or give each run a volume.

mod confine;
mod init;
mod repo;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use api::{Code, Loaded, RunnerClient};
use nix::unistd::{ForkResult, fork};
use rig_core::http_client::DynHttpClient;
use runner_core::Store;
use runner_core::agent::Agent;
use runner_core::chatgpt::{self, ChatGpt};
use runner_core::event::{Event, Live, Outcome};
use runner_core::mode::Mode;
use runner_core::tools::Tools;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// Nothing more for this pod to do: the turn ended, the run waits for the
/// user, the user stopped it, or another runner replaced this one.
const DONE: u8 = api::pod::EXIT_DONE as u8;
/// Start the container again: the server was out of reach for too long, or
/// what was saved could not be followed.
const AGAIN: u8 = 1;
/// Told to end without the user stopping the run, which is left for the
/// next runner to carry on (128 + SIGTERM).
const ENDED: u8 = 143;

/// How long a pod told to end waits to hear whether the user stopped the run.
const STOP_GRACE: Duration = Duration::from_secs(2);

/// What the pod is given.
struct Settings {
    server: String,
    run: String,
    token_file: PathBuf,
    work: PathBuf,
    /// Stand-ins for the network in tests: a model, and a server of
    /// repositories that may be on this machine. Only debug builds have them.
    #[cfg(debug_assertions)]
    test_model: Option<String>,
    #[cfg(debug_assertions)]
    test_git: Option<String>,
}

impl Settings {
    fn from_env() -> Result<Self> {
        let var = |name: &str| std::env::var(name).with_context(|| format!("{name} is not set"));
        let work = PathBuf::from(var(api::pod::WORK)?);
        ensure!(work.is_absolute(), "{} has to be absolute", api::pod::WORK);
        std::fs::create_dir_all(&work)
            .with_context(|| format!("could not make {}", work.display()))?;
        Ok(Self {
            server: var(api::pod::SERVER)?,
            run: var(api::pod::RUN)?,
            token_file: var(api::pod::TOKEN_FILE)?.into(),
            work: work.canonicalize()?,
            #[cfg(debug_assertions)]
            test_model: std::env::var("GRATEFUL_TEST_MODEL").ok(),
            #[cfg(debug_assertions)]
            test_git: std::env::var("GRATEFUL_TEST_GIT").ok(),
        })
    }

    fn test_git(&self) -> Option<&str> {
        #[cfg(debug_assertions)]
        return self.test_git.as_deref();
        #[cfg(not(debug_assertions))]
        None
    }

    fn model_http(&self) -> DynHttpClient {
        #[cfg(debug_assertions)]
        if let Some(base) = &self.test_model {
            return DynHttpClient::new(StandIn {
                base: base.trim_end_matches('/').into(),
                http: chatgpt::http(),
            });
        }
        chatgpt::http()
    }
}

/// Run `runner pod`. It has to be called before any other thread starts.
pub fn main() -> ExitCode {
    let settings = match Settings::from_env() {
        Ok(settings) => settings,
        Err(error) => {
            eprintln!("runner pod: {error:#}");
            return ExitCode::from(AGAIN);
        }
    };
    let (keeper, worker) = match UnixStream::pair() {
        Ok(pair) => pair,
        Err(error) => {
            eprintln!("runner pod: {error}");
            return ExitCode::from(AGAIN);
        }
    };
    // SAFETY: this process has one thread, so the child is a whole copy.
    match unsafe { fork() } {
        Ok(ForkResult::Parent { child }) => {
            drop(worker);
            init::run(child, keeper, &settings.token_file)
        }
        Ok(ForkResult::Child) => {
            drop(keeper);
            if let Some(exposed) = confine::confine(&settings.token_file, &settings.work) {
                eprintln!("runner pod: {exposed}");
            }
            let runtime = match tokio::runtime::Runtime::new() {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("runner pod: {error}");
                    return ExitCode::from(AGAIN);
                }
            };
            let code = runtime.block_on(work(settings, Keeper::new(worker)));
            runtime.shutdown_timeout(Duration::from_secs(1));
            ExitCode::from(code)
        }
        Err(error) => {
            eprintln!("runner pod: could not start: {error}");
            ExitCode::from(AGAIN)
        }
    }
}

/// The worker's way to the pod's token, which only [`init`] can read.
struct Keeper(Mutex<BufReader<UnixStream>>);

impl Keeper {
    fn new(socket: UnixStream) -> Self {
        Self(Mutex::new(BufReader::new(socket)))
    }

    fn token(&self) -> std::io::Result<String> {
        let mut socket = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        socket.get_mut().write_all(init::ASK)?;
        let mut line = String::new();
        socket.read_line(&mut line)?;
        let line = line.strip_suffix('\n').unwrap_or_default();
        match line.split_at_checked(1) {
            Some(("+", token)) => Ok(token.into()),
            Some(("-", why)) => Err(std::io::Error::other(why.to_owned())),
            _ => Err(std::io::Error::other("the pod's first process is gone")),
        }
    }
}

/// Why this runner was told to stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Told {
    /// The user pressed Stop.
    Stop,
    /// Another runner is in charge of the run now.
    Replaced,
}

async fn work(settings: Settings, keeper: Keeper) -> u8 {
    let token = move || keeper.token();
    let client = match RunnerClient::with_token_source(&settings.server, &settings.run, token) {
        Ok(client) => client,
        Err(error) => {
            eprintln!("runner pod: {error}");
            return AGAIN;
        }
    };
    let (Ok(mut terminate), Ok(mut interrupt)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) else {
        eprintln!("runner pod: could not listen for signals");
        return AGAIN;
    };
    let cancel = CancellationToken::new();
    let (tell, mut told) = watch::channel(None);
    let listening = tokio::spawn(listen(client.clone(), cancel.clone(), tell));
    let job = run(&settings, &client, &cancel);
    tokio::pin!(job);
    let code = tokio::select! {
        code = &mut job => code,
        () = replaced(&mut told) => DONE,
        _ = terminate.recv() => ending(&mut job, &mut told).await,
        _ = interrupt.recv() => ending(&mut job, &mut told).await,
    };
    listening.abort();
    // Dropping the job stops whatever it still runs, children and all.
    code
}

/// The pod is told to end, which happens for many reasons: a node drained,
/// an eviction, or the user's Stop. Only the last is the user's doing, and
/// only then is the run saved as stopped.
async fn ending(job: impl Future<Output = u8>, told: &mut watch::Receiver<Option<Told>>) -> u8 {
    let heard = match tokio::time::timeout(STOP_GRACE, told.wait_for(Option::is_some)).await {
        Ok(Ok(heard)) => *heard,
        _ => None,
    };
    match heard {
        Some(Told::Stop) => tokio::select! {
            code = job => code,
            () = replaced(told) => DONE,
        },
        Some(Told::Replaced) => DONE,
        None => {
            eprintln!("runner pod: told to end; leaving the run for the next runner");
            ENDED
        }
    }
}

async fn replaced(told: &mut watch::Receiver<Option<Told>>) {
    let _ = told.wait_for(|told| *told == Some(Told::Replaced)).await;
    if *told.borrow() != Some(Told::Replaced) {
        std::future::pending().await
    }
}

/// Wait to be told to stop, and cancel the agent if it is the user's Stop.
async fn listen(
    client: RunnerClient,
    cancel: CancellationToken,
    tell: watch::Sender<Option<Told>>,
) {
    if let Err(error) = client.stopped().await {
        eprintln!("runner pod: stopped listening for Stop: {error}");
        return;
    }
    // `stopped` returns for both, and only the mode tells them apart.
    let asked = client.with_patience(Duration::from_secs(5)).mode().await;
    let why = match asked {
        Err(error) if error.code == Code::Replaced => Told::Replaced,
        _ => Told::Stop,
    };
    if why == Told::Stop {
        cancel.cancel();
    }
    tell.send_replace(Some(why));
}

/// Clone the run's repository and let the agent work in it.
async fn run(settings: &Settings, client: &RunnerClient, cancel: &CancellationToken) -> u8 {
    let loaded = match client.load().await {
        Ok(loaded) => loaded,
        Err(error) if error.code == Code::Replaced => return DONE,
        Err(error) => {
            eprintln!("runner pod: could not load the run: {error}");
            return AGAIN;
        }
    };
    let prepare = repo::prepare(
        &loaded.run,
        loaded.events.len(),
        &settings.work,
        settings.test_git(),
    );
    let workspace = tokio::select! {
        biased;
        // The agent then records that the user stopped the run.
        () = cancel.cancelled() => None,
        prepared = prepare => match prepared {
            Ok(workspace) => Some(workspace),
            Err(why) => return failed(client, why).await,
        },
    };
    let note = workspace
        .as_ref()
        .and_then(|workspace| note(&loaded, workspace));
    let agent = Agent {
        store: PodStore {
            client: client.clone(),
            note,
        },
        model: ChatGpt {
            tokens: client.clone(),
            http: settings.model_http(),
            model: loaded.run.model.clone(),
        },
        tools: Tools {
            workspace: workspace.map_or_else(|| repo::path(&settings.work), |w| w.path),
            outputs: settings.work.join("outputs"),
            // The pod is the limit.
            sandbox: None,
            // Nobody has looked at what the repository would start.
            mcp: Default::default(),
        },
    };
    match agent.run(cancel).await {
        Ok(()) => DONE,
        Err(error) => match error.downcast::<api::Error>() {
            Ok(error) if error.code == Code::Replaced => DONE,
            // Starting again reloads what is saved, once it can be reached.
            Ok(error) if error.code.is_transient() || error.code == Code::Conflict => {
                eprintln!("runner pod: {error}");
                AGAIN
            }
            Ok(error) => failed(client, error.message).await,
            Err(error) => failed(client, format!("{error:#}")).await,
        },
    }
}

/// End the run as failed, saying why.
async fn failed(client: &RunnerClient, why: String) -> u8 {
    eprintln!("runner pod: the run failed: {why}");
    match Store::finish(client, Outcome::Failed { error: why }).await {
        Ok(_) => DONE,
        Err(error) => match error.downcast::<api::Error>() {
            Ok(error) if error.code == Code::Replaced => DONE,
            error => {
                eprintln!("runner pod: could not save that: {error:?}");
                AGAIN
            }
        },
    }
}

/// What the agent is told when its workspace is a new clone, while the run's
/// events show work done before in a copy that is gone. It is not saved, as
/// only the agent's own events are, and it changes nothing that was: a
/// command cut off is still never run again unless the model decides to.
fn note(loaded: &Loaded, workspace: &repo::Workspace) -> Option<(usize, Event)> {
    let before = loaded.events.get(..workspace.cloned_after)?;
    let worked = before
        .iter()
        .any(|event| matches!(event, Event::Assistant { calls, .. } if !calls.is_empty()));
    let text = format!(
        "[From Grateful, not the user] The work goes on in a new place: {} is a fresh clone \
         of {} at branch {}. Files changed before this point were changed in a copy that no \
         longer exists, so unless that work was pushed, it is not here. Check the files \
         before relying on anything done earlier, and redo what is missing if it is still \
         wanted.",
        workspace.path.display(),
        loaded.run.repo,
        loaded.run.branch,
    );
    worked.then_some((workspace.cloned_after, Event::User { text }))
}

/// The run's events through the server, with the note about a new clone put
/// where the clone was made.
struct PodStore {
    client: RunnerClient,
    note: Option<(usize, Event)>,
}

impl Store for PodStore {
    async fn load(&self) -> Result<Vec<Event>> {
        let mut events = Store::load(&self.client).await?;
        if let Some((at, note)) = &self.note
            && *at <= events.len()
        {
            events.insert(*at, note.clone());
        }
        Ok(events)
    }

    async fn take_inputs(&self) -> Result<Vec<Event>> {
        self.client.take_inputs().await
    }

    async fn append(&self, events: &[Event]) -> Result<()> {
        self.client.append(events).await
    }

    async fn mode(&self) -> Result<Mode> {
        Store::mode(&self.client).await
    }

    async fn finish(&self, outcome: Outcome) -> Result<Vec<Event>> {
        self.client.finish(outcome).await
    }

    async fn wait(&self, question: Option<Event>) -> Result<Vec<Event>> {
        self.client.wait(question).await
    }

    fn live(&self, live: Live) {
        self.client.live(live);
    }
}

/// Sends the model's requests to a stand-in on this machine instead of
/// ChatGPT, for tests. Only debug builds have it.
#[cfg(debug_assertions)]
struct StandIn {
    base: String,
    http: DynHttpClient,
}

#[cfg(debug_assertions)]
mod stand_in {
    use rig_core::http_client::{
        Bytes, HttpClientExt, LazyBody, MultipartForm, Request, Response, Result,
        StreamingResponse, Uri,
    };
    use rig_core::wasm_compat::WasmCompatSend;

    use super::StandIn;

    impl StandIn {
        fn moved(&self, uri: &Uri) -> Uri {
            let rest = uri.path_and_query().map_or("/", |rest| rest.as_str());
            let moved = format!("{}{rest}", self.base).parse();
            moved.unwrap_or_else(|_| uri.clone())
        }
    }

    impl HttpClientExt for StandIn {
        fn send(
            &self,
            mut request: Request<Bytes>,
        ) -> impl Future<Output = Result<Response<LazyBody>>> + WasmCompatSend + 'static {
            *request.uri_mut() = self.moved(request.uri());
            self.http.send(request)
        }

        fn send_multipart(
            &self,
            mut request: Request<MultipartForm>,
        ) -> impl Future<Output = Result<Response<LazyBody>>> + WasmCompatSend + 'static {
            *request.uri_mut() = self.moved(request.uri());
            self.http.send_multipart(request)
        }

        fn send_streaming(
            &self,
            mut request: Request<Bytes>,
        ) -> impl Future<Output = Result<StreamingResponse>> + WasmCompatSend {
            *request.uri_mut() = self.moved(request.uri());
            self.http.send_streaming(request)
        }
    }
}
