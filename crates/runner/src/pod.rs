//! `runner pod`: work on one run in a Kubernetes pod, with the settings
//! [`api::pod`] names, and exit as it says.
//!
//! Before anything else the process splits in two. The first stays process 1
//! ([`init`]): it reaps every orphan, passes signals on, and is the only one
//! that reads the pod's token. The second does the work, and it and all it
//! starts are kept from the token ([`confine`]): the agent runs what a
//! repository or a web page talks it into, and the token reaches the user's
//! provider sign-in. The user's GitHub token stays in the second, which lends
//! it to the agent's commands only through [`gate`], where every change on
//! GitHub is checked first.
//!
//! Exit codes, as [`api::pod`] has them: [`DONE`] when the pod has nothing
//! more to do, any other when its container should start again.
//!
//! Between turns it waits for what the user does next, so the next turn
//! starts at once, in the same pod, where commands the agent left running
//! still do. The server says when it has waited long enough.
//!
//! The work folder is the run's own disk. A container that starts again, and
//! a later pod of the same run, find the agent's files as they were left.
//! Once the run has been unused for long its disk is deleted: the next pod
//! starts afresh, and the agent is told that earlier changes are gone ([`note`]).

mod confine;
mod gate;
mod init;
mod machine;
mod repo;
mod setup;
mod work;

use std::fs::{File, TryLockError};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use api::{Code, Environment, LeftRunning, Loaded, RunnerClient, Told};
use async_trait::async_trait;
use gate::{Gate, Said};
use nix::unistd::{ForkResult, fork};
use rig_core::http_client::DynHttpClient;
use runner_core::Store;
use runner_core::agent::Agent;
use runner_core::commands::Commands;
use runner_core::event::{Event, Image, Live, Outcome};
use runner_core::mcp::{Bearer, Servers};
use runner_core::model::{self, RunModel};
use runner_core::past::{Look, Past};
use runner_core::picture::Picture;
use runner_core::tools::Tools;
use setup::PodSetup;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

/// Nothing more for this pod to do: the server told it to go, because it
/// waited long enough, its room is needed, or another runner replaced it.
const DONE: u8 = api::pod::EXIT_DONE as u8;
/// Start the container again: the server was out of reach for too long, or
/// what was saved could not be followed.
const AGAIN: u8 = 1;
/// Told to end without the user stopping the run, which is left for the
/// next runner to carry on (128 + SIGTERM).
const ENDED: u8 = 143;

/// How long a pod told to end waits to hear whether the user stopped the run.
const STOP_GRACE: Duration = Duration::from_secs(2);

/// How long to wait for the run's last pod to let go of its disk. That pod
/// was told to end before this one was started, and has 30 seconds for it.
const DISK_TIME: Duration = Duration::from_secs(60);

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

    fn model_http(&self) -> Result<DynHttpClient> {
        let http = model::http()?;
        #[cfg(debug_assertions)]
        if let Some(base) = &self.test_model {
            return Ok(DynHttpClient::new(StandIn {
                base: base.trim_end_matches('/').into(),
                http,
            }));
        }
        Ok(http)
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

async fn work(settings: Settings, keeper: Keeper) -> u8 {
    let keeper = Arc::new(keeper);
    let bearer: Bearer = Arc::new({
        let keeper = keeper.clone();
        move || keeper.token()
    });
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
    let end = async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    };
    let mut end = std::pin::pin!(end);
    // Let go of as this process ends.
    let _disk = tokio::select! {
        held = hold(&settings.work) => match held {
            Ok(disk) => disk,
            Err(why) => {
                eprintln!("runner pod: {why}");
                return AGAIN;
            }
        },
        () = &mut end => return ENDED,
    };
    let gate = match Gate::start(&settings.work).await {
        Ok(gate) => gate,
        Err(error) => {
            eprintln!("runner pod: could not open the way to GitHub: {error:#}");
            return AGAIN;
        }
    };
    // The user's own work on the files and commands, also between turns.
    let beside = Arc::new(work::Beside::default());
    let commands = beside.commands.clone();
    let showing = tokio::spawn(show_running(client.clone(), commands.watch()));
    let _showing = AbortOnDropHandle::new(showing);
    let serving = {
        let (client, work, beside) = (client.clone(), settings.work.clone(), beside.clone());
        tokio::spawn(async move { work::serve(client, &repo::path(&work), &work, beside).await })
    };
    let _serving = AbortOnDropHandle::new(serving);
    let code = async {
        // Whether we already asked to resume for output or an exit.
        let mut woken = false;
        loop {
            let next = tokio::select! {
                next = client.next() => next,
                () = commands.news(), if !woken => {
                    woken = true;
                    wake(&client, &commands).await;
                    continue;
                }
                () = &mut end => return ENDED,
            };
            match next {
                Ok(true) => {}
                Ok(false) => return DONE,
                Err(error) => {
                    eprintln!("runner pod: could not ask what is next: {error}");
                    return AGAIN;
                }
            }
            let ours = Ours {
                beside: &beside,
                gate: &gate,
                bearer: &bearer,
            };
            beside.busy.store(true, Ordering::Relaxed);
            let turned = turn(&settings, &client, ours, end.as_mut()).await;
            beside.busy.store(false, Ordering::Relaxed);
            woken = false;
            if let Err(code) = turned {
                return code;
            }
        }
    }
    .await;
    commands.stop().await;
    code
}

/// Resume a finished run for monitor output or an exit. If that fails, the
/// agent hears of it with the user's next message.
async fn wake(client: &RunnerClient, commands: &Commands) {
    let left = LeftRunning {
        commands: commands.watch().borrow().clone(),
        ended: true,
    };
    if let Err(error) = client.left_running(&left).await {
        eprintln!("runner pod: could not go on after a command: {error}");
    }
}

/// Show the user which commands are running, now and whenever that changes:
/// a container that starts again has none of those from before.
async fn show_running(client: RunnerClient, mut running: watch::Receiver<Vec<String>>) {
    loop {
        let commands = running.borrow_and_update().clone();
        let left = LeftRunning {
            commands,
            ended: false,
        };
        match client.left_running(&left).await {
            Err(error) if error.code == Code::Replaced => return,
            Err(error) => eprintln!("runner pod: could not tell what is running: {error}"),
            Ok(()) => {}
        }
        if running.changed().await.is_err() {
            return;
        }
    }
}

/// Take the work folder for this process alone. Two pods may have the run's
/// disk for a moment, when one takes over from another that is slow to end.
async fn hold(work: &Path) -> Result<Option<File>, String> {
    let deadline = Instant::now() + DISK_TIME;
    let path = work.join("runner.lock");
    let lock = File::create(&path)
        .map_err(|error| format!("could not write to {}: {error}", work.display()))?;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(Some(lock)),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(TryLockError::WouldBlock) => {
                return Err("another pod is still at work on the run's disk".into());
            }
            Err(TryLockError::Error(error)) => {
                eprintln!("runner pod: the run's disk cannot be held: {error}");
                return Ok(None);
            }
        }
    }
}

/// Work until the run stops, for whatever reason. The server then says what
/// is next. An error is the code to exit with instead.
async fn turn(
    settings: &Settings,
    client: &RunnerClient,
    ours: Ours<'_>,
    end: impl Future<Output = ()>,
) -> Result<(), u8> {
    let cancel = CancellationToken::new();
    let (tell, mut told) = watch::channel(None);
    let listening = tokio::spawn(listen(client.clone(), cancel.clone(), tell));
    let _listening = AbortOnDropHandle::new(listening);
    let job = run(settings, client, ours, &cancel);
    tokio::pin!(job);
    // Dropping the job stops the command it waits for, children and all.
    tokio::select! {
        done = &mut job => done,
        // Or this turn is over, and was saved as such a moment ago.
        () = replaced(&mut told) => Ok(()),
        () = end => Err(ending(&mut job, &mut told).await),
    }
}

/// The pod is told to end, which happens for many reasons: a node drained,
/// an eviction, or the user's Stop. Only the last is the user's doing, and
/// only then is the run saved as stopped.
async fn ending(
    job: impl Future<Output = Result<(), u8>>,
    told: &mut watch::Receiver<Option<Told>>,
) -> u8 {
    let heard = match tokio::time::timeout(STOP_GRACE, told.wait_for(Option::is_some)).await {
        Ok(Ok(heard)) => *heard,
        _ => None,
    };
    match heard {
        Some(Told::Stop) => tokio::select! {
            done = job => done.err().unwrap_or(DONE),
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
    let why = match client.stopped().await {
        Ok(why) => why,
        Err(error) => {
            eprintln!("runner pod: stopped listening for Stop: {error}");
            return;
        }
    };
    if why == Told::Stop {
        cancel.cancel();
    }
    tell.send_replace(Some(why));
}

/// What lasts from turn to turn in the pod.
#[derive(Clone, Copy)]
struct Ours<'a> {
    beside: &'a work::Beside,
    gate: &'a Gate,
    /// What signs in the pod's calls to the user's web servers.
    bearer: &'a Bearer,
}

/// Prepare the run's workspace and let the agent work in it. An error is
/// the code to exit with.
async fn run(
    settings: &Settings,
    client: &RunnerClient,
    ours: Ours<'_>,
    cancel: &CancellationToken,
) -> Result<(), u8> {
    let Ours {
        beside,
        gate,
        bearer,
    } = ours;
    let loaded = match client.load().await {
        Ok(loaded) => loaded,
        Err(error) if error.code == Code::Replaced => return Ok(()),
        Err(error) => {
            eprintln!("runner pod: could not load the run: {error}");
            return Err(AGAIN);
        }
    };
    let plain = repo::plain(&loaded.run);
    let coordinator = loaded.run.coordinator;
    // The files a run that moved here came with, for its first clone.
    let pack = match !plain && !coordinator && loaded.moved && !repo::prepared(&settings.work) {
        true => match client.pack().await {
            Ok(pack) => pack,
            Err(error) if error.code == Code::Replaced => return Ok(()),
            Err(error) => {
                eprintln!("runner pod: could not fetch the files the run moved with: {error}");
                return Err(AGAIN);
            }
        },
        false => None,
    };
    let prepare = repo::prepare(
        &loaded.run,
        loaded.events.len(),
        &settings.work,
        loaded.github.as_ref(),
        settings.test_git(),
        pack.as_ref(),
    );
    // Only workers need a checkout or run repository setup commands.
    let workspace = if coordinator {
        None
    } else {
        tokio::select! {
            biased;
            // The agent then records that the user stopped the run.
            () = cancel.cancelled() => None,
            prepared = prepare => match prepared {
                Ok(workspace) => Some(workspace),
                Err(why) => return failed(client, why).await,
            },
        }
    };
    let note = workspace
        .as_ref()
        .and_then(|workspace| note(&loaded, workspace));
    let http = settings.model_http().map_err(|error| {
        eprintln!("runner pod: could not set up HTTP: {error}");
        AGAIN
    })?;
    let model = || RunModel {
        run_id: loaded.run.id.clone(),
        tokens: client.clone(),
        http: http.clone(),
        model: loaded.run.model.clone(),
        effort: loaded.run.effort.clone(),
        log: None,
    };
    let cloned = !plain && workspace.is_some();
    let workspace = workspace.map_or_else(|| repo::path(&settings.work), |w| w.path);
    let said = Said::default();
    // A clone the agent makes does not get a repository's setup or secrets.
    let environment = match plain || coordinator {
        true => Environment::default(),
        false => loaded.environment.clone().unwrap_or_default(),
    };
    let about = about(&loaded, &workspace, &environment, &settings.work);
    let setup = PodSetup::new(
        client.clone(),
        &loaded,
        &settings.work,
        about,
        bearer.clone(),
    );
    let setup = Arc::new(setup);
    let reviewer = if coordinator {
        None
    } else {
        let personal = loaded.setup.as_ref().and_then(|s| s.reviewer.clone());
        match runner_core::review::guidance(&workspace, personal).await {
            Ok(reviewer) => reviewer,
            Err(error) => return failed(client, format!("{error:#}")).await,
        }
    };
    // Commands reach GitHub through the gate, which alone holds the token.
    let mut env = match &loaded.github {
        Some(github) => {
            gate.turn(gate::Turn {
                github: github.clone(),
                model: model(),
                workspace: workspace.clone(),
                repo: loaded.run.repo.clone(),
                branch: loaded.run.branch.clone(),
                said: said.clone(),
                instructions: loaded.setup.as_ref().and_then(|s| s.instructions.clone()),
                reviewer: reviewer.clone(),
            });
            gate.variables(github)
        }
        None => Vec::new(),
    };
    env.extend(environment.variables.clone());
    let secrets: Vec<(String, String)> = environment.secrets.clone().into_iter().collect();
    let token = loaded.github.iter();
    let token = token.map(|github| ("GitHub token".to_owned(), github.token.clone()));
    let hidden = runner_core::commands::to_hide(token.chain(secrets.iter().cloned()));
    beside.hide(&hidden);
    if cloned && !cancel.is_cancelled() {
        let set_up = machine::set_up(&environment, &workspace, &settings.work, &env, &hidden);
        tokio::select! {
            // The agent then records that the user stopped the run.
            () = cancel.cancelled() => {}
            done = set_up => if let Err(why) = done {
                return failed(client, why).await;
            },
        }
    }
    let agent = Agent {
        subagent_names: loaded.run.subagent_names.clone(),
        store: PodStore {
            client: client.clone(),
            note,
            said,
        },
        model: model(),
        tools: Tools {
            workspace,
            outputs: settings.work.join("outputs"),
            commands: beside.commands.clone(),
            // The pod is the limit.
            sandbox: None,
            rules: Vec::new(),
            reviewer,
            // The user's own servers. Nobody has looked at what the
            // repository would start, so none of its own.
            mcp: Arc::new(match coordinator || cancel.is_cancelled() {
                false => Servers::start(setup.servers(), &settings.work),
                true => Servers::default(),
            }),
            setup: Some(setup as runner_core::setup::Shared),
            // A run without a repository can still be in a project with others.
            past: (!plain || loaded.project_notes.is_some())
                .then(|| Arc::new(Others(client.clone())) as runner_core::past::Shared),
            // As the server has it now, so a new token works from the user's
            // next message on.
            github: loaded.github.clone(),
            env,
            secrets,
        },
    };
    match agent.run(cancel).await {
        Ok(()) => Ok(()),
        Err(error) => match error.downcast::<api::Error>() {
            Ok(error) if error.code == Code::Replaced => Ok(()),
            // Starting again reloads what is saved, once it can be reached.
            Ok(error) if error.code.is_transient() || error.code == Code::Conflict => {
                eprintln!("runner pod: {error}");
                Err(AGAIN)
            }
            Ok(error) => failed(client, error.message).await,
            Err(error) => failed(client, format!("{error:#}")).await,
        },
    }
}

/// End the run as failed, saying why.
async fn failed(client: &RunnerClient, why: String) -> Result<(), u8> {
    eprintln!("runner pod: the run failed: {why}");
    match Store::finish(client, Outcome::Failed { error: why }).await {
        Ok(_) => Ok(()),
        Err(error) => match error.downcast::<api::Error>() {
            Ok(error) if error.code == Code::Replaced => Ok(()),
            error => {
                eprintln!("runner pod: could not save that: {error:?}");
                Err(AGAIN)
            }
        },
    }
}

/// What the agent and the reviewer are told of where a run in the cloud
/// works.
fn about(loaded: &Loaded, workspace: &Path, environment: &Environment, work: &Path) -> String {
    let plain = repo::plain(&loaded.run);
    let start = if plain {
        "started as an empty folder on a machine of its own. No repository is attached. \
         Use the folder for files you need. If the user asks you to clone a repository, use \
         `git clone` in the shell."
            .to_owned()
    } else {
        format!(
            "is a clone of {}, made from its branch {}, on a machine of its own.",
            runner_core::tools::visible(&loaded.run.repo),
            runner_core::tools::visible(&loaded.run.branch),
        )
    };
    let mut about = format!(
        "This run works in the cloud: {} {start} \
         Commands run there without a sandbox, and nothing they do reaches \
         the user's computer. A command you leave running when you finish is stopped with the \
         machine once the run has been idle for a while: wait with write_stdin for any whose \
         result matters, such as a rollout, for up to an hour at a time.",
        workspace.display(),
    );
    if plain && loaded.github.is_some() {
        about.push_str(
            " The GitHub default to commit and push to a new branch applies only to changes \
             the user asked you to make in a specific repository.",
        );
    }
    if !environment.script.trim().is_empty() {
        let log = work.join("outputs").join("setup.log");
        about.push_str(&format!(
            " The user's setup script for the repository ran before you started; what it \
             printed is in {}.",
            log.display()
        ));
    }
    about
}

/// What the agent is told when its workspace is new, while the run's
/// events show work done before in a copy that is gone. It is not saved, as
/// only the agent's own events are, and it changes nothing that was: a
/// command cut off is still never run again unless the model decides to.
fn note(loaded: &Loaded, workspace: &repo::Workspace) -> Option<(usize, Event)> {
    let before = loaded.events.get(..workspace.made_after)?;
    // What was done on the Mac came with the run's files, which every new
    // clone of a run that moved here starts with.
    let moved = before.iter().rposition(|event| {
        matches!(
            event,
            Event::Moved {
                to: runner_core::event::Place::Cloud,
                ..
            }
        )
    });
    let before = &before[moved.map_or(0, |at| at + 1)..];
    let worked = before
        .iter()
        .any(|event| matches!(event, Event::Assistant { calls, .. } if !calls.is_empty()));
    if !worked {
        return None;
    }
    let fresh = if repo::plain(&loaded.run) {
        "a new empty folder. The files from before this point are no longer here.".to_owned()
    } else {
        format!(
            "a fresh clone of {} at branch {}. Files changed before this point were changed in \
             a copy that no longer exists, so unless that work was pushed, it is not here.",
            loaded.run.repo, loaded.run.branch,
        )
    };
    let text = format!(
        "[From gratefulagents, not the user] The work goes on in a new place: {} is {fresh} \
         Check the files before relying on anything done earlier, and redo what is missing \
         if it is still wanted.",
        workspace.path.display(),
    );
    Some((workspace.made_after, Event::user(text)))
}

/// The run's events through the server, with the note about a new workspace
/// put where it was made. What the user says is told to the gate too.
struct PodStore {
    client: RunnerClient,
    note: Option<(usize, Event)>,
    said: Said,
}

impl PodStore {
    /// Tell the gate of `events`, which the user said, and return them.
    fn heard(&self, events: Vec<Event>) -> Vec<Event> {
        let mut said = self.said.lock().unwrap_or_else(PoisonError::into_inner);
        said.extend(events.iter().cloned());
        events
    }
}

impl Store for PodStore {
    fn id(&self) -> String {
        self.client.id()
    }

    async fn load(&self) -> Result<Vec<Event>> {
        let mut events = Store::load(&self.client).await?;
        // The note is not the user's.
        *self.said.lock().unwrap_or_else(PoisonError::into_inner) = events.clone();
        if let Some((at, note)) = &self.note
            && *at <= events.len()
        {
            events.insert(*at, note.clone());
        }
        Ok(events)
    }

    async fn take_inputs(&self) -> Result<Vec<Event>> {
        Ok(self.heard(self.client.take_inputs().await?))
    }

    async fn take_for_subagents(&self) -> Result<(Vec<Event>, Vec<Event>)> {
        let (new, waiting) = self.client.take_for_subagents().await?;
        Ok((self.heard(new), waiting))
    }

    async fn wrote(&self) {
        self.client.wrote().await;
    }

    async fn hurried(&self) {
        self.client.hurried().await;
    }

    async fn append(&self, events: &[Event], pictures: &[Picture]) -> Result<()> {
        self.client.append(events, pictures).await
    }

    async fn picture(&self, image: &Image) -> Result<Option<Picture>> {
        self.client.picture(image).await
    }

    async fn finish(&self, outcome: Outcome) -> Result<Vec<Event>> {
        Ok(self.heard(self.client.finish(outcome).await?))
    }

    async fn wait(&self, question: Option<Event>) -> Result<Vec<Event>> {
        let more = self.client.wait(question.clone()).await?;
        self.heard(question.into_iter().collect());
        Ok(self.heard(more))
    }

    fn live(&self, live: Live) {
        self.client.live(live);
    }

    async fn subagent_stopped(&self, call_id: &str) {
        self.client.subagent_stopped(call_id).await;
    }
}

/// The other runs on the run's repository, which the server looks in.
struct Others(RunnerClient);

#[async_trait]
impl Past for Others {
    async fn look(&self, look: &Look) -> Result<String> {
        Ok(self.0.look_back(look).await?)
    }
}

/// Sends the model's requests to a stand-in on this machine instead of
/// the provider, for tests. Only debug builds have it.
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
