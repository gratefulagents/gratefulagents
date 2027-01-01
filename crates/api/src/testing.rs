//! For tests: an in-memory server on a local port, faults to inject into any
//! router, and a launcher that only records what it is asked.

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use futures_util::{StreamExt, stream};
use runner_core::github::GitHub;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::memory::Memory;
use crate::server::LINES;
use crate::{Allowance, Client, Ended, Launcher, NoRoom, Run, Runner, RunnerClient, router};

/// The in-memory server, serving on 127.0.0.1 until the last clone is dropped.
#[derive(Clone)]
pub struct TestServer(Arc<Inner>);

struct Inner {
    url: String,
    memory: Arc<Memory>,
    launches: Launches,
    faults: Faults,
    serving: tokio::task::JoinHandle<()>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.serving.abort();
    }
}

impl TestServer {
    /// One whose runners may wait for what the user does next.
    pub async fn start() -> Self {
        Self::start_with_idle(Duration::from_secs(60)).await
    }

    /// One whose runners wait for `idle`, or not at all if that is zero.
    pub async fn start_with_idle(idle: Duration) -> Self {
        let launches = Launches::default();
        let memory = Arc::new(Memory::new(launches.clone(), idle));
        let faults = Faults::default();
        let app = faults.wrap(router(memory.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a free local port");
        let url = format!("http://{}", listener.local_addr().expect("a bound port"));
        let serving = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self(Arc::new(Inner {
            url,
            memory,
            launches,
            faults,
            serving,
        }))
    }

    pub fn url(&self) -> &str {
        &self.0.url
    }

    pub fn install_token(&self) -> &str {
        self.0.memory.install_token()
    }

    /// The token of the pod that would run `runner`.
    pub fn runner_token(&self, runner: &Runner) -> String {
        self.0.memory.runner_token(runner)
    }

    /// Lend runs `github` as it is, with no one asked.
    pub fn lend_github(&self, github: GitHub) {
        self.0.memory.lend_github(github);
    }

    /// Say `limits` is what is left of the ChatGPT plan.
    pub fn set_limits(&self, provider: runner_core::Provider, limits: Allowance) {
        self.0.memory.set_limits(provider, limits);
    }

    /// The models this subscription lists for a pod's subagents.
    pub fn set_models(
        &self,
        provider: runner_core::Provider,
        models: Vec<runner_core::model::ModelChoice>,
    ) {
        self.0.memory.set_models(provider, models);
    }

    /// What the server asked its launcher to do.
    pub fn launches(&self) -> &Launches {
        &self.0.launches
    }

    pub(crate) async fn wait_then_disconnect(&self, runner: &Runner) {
        use crate::Server;
        tokio::select! {
            result = self.0.memory.next(runner) => panic!("expected a wait, got {result:?}"),
            () = self.waits(&runner.run) => {}
        }
    }

    /// Tell the server that `runner` is gone, as a launcher would.
    pub async fn ended(&self, runner: &Runner, why: &str) {
        let told = self.0.memory.ended(runner, why).await;
        told.expect("a run the server knows");
    }

    /// Return once the runner of `run` waits for what the user does next. What
    /// they do before that goes to a new one.
    pub async fn waits(&self, run: &str) {
        let waits = async {
            while !self.0.memory.waits(run) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let waits = tokio::time::timeout(Duration::from_secs(20), waits).await;
        waits.expect("the runner did not wait within 20 seconds");
    }

    pub fn faults(&self) -> &Faults {
        &self.0.faults
    }

    pub fn client(&self) -> Client {
        Client::new(self.url(), self.install_token()).expect("a valid URL")
    }

    pub fn runner_client(&self, runner: &Runner) -> RunnerClient {
        let token = self.runner_token(runner);
        RunnerClient::new(self.url(), &runner.run, &token).expect("a valid URL")
    }
}

/// A [`Launcher`] that records what it is asked, for a test to play the
/// operator.
#[derive(Clone)]
pub struct Launches(Arc<Recorded>);

struct Recorded {
    started: mpsc::UnboundedSender<(Runner, Run)>,
    starts: tokio::sync::Mutex<mpsc::UnboundedReceiver<(Runner, Run)>>,
    stopped: Mutex<Vec<Runner>>,
    forgotten: Mutex<Vec<String>>,
    /// Why the next start fails, if it is to.
    failure: Mutex<Option<String>>,
    /// How many of the next starts find no room.
    full: AtomicUsize,
}

impl Default for Launches {
    fn default() -> Self {
        let (started, starts) = mpsc::unbounded_channel();
        Self(Arc::new(Recorded {
            started,
            starts: tokio::sync::Mutex::new(starts),
            stopped: Mutex::default(),
            forgotten: Mutex::default(),
            failure: Mutex::default(),
            full: AtomicUsize::new(0),
        }))
    }
}

impl Launches {
    /// The next runner the server starts, and its run.
    pub async fn next(&self) -> (Runner, Run) {
        let next = self.next_within(Duration::from_secs(10)).await;
        next.expect("the server started no runner within 10 seconds")
    }

    pub async fn next_within(&self, time: Duration) -> Option<(Runner, Run)> {
        let mut starts = self.0.starts.lock().await;
        tokio::time::timeout(time, starts.recv())
            .await
            .ok()
            .flatten()
    }

    /// Fail the next start, saying `why`.
    pub fn fail_next(&self, why: &str) {
        *lock(&self.0.failure) = Some(why.into());
    }

    /// Find no room for the next `starts` starts.
    pub fn full_for(&self, starts: usize) {
        self.0.full.store(starts, Ordering::SeqCst);
    }

    /// The runners the server has stopped so far.
    pub fn stopped(&self) -> Vec<Runner> {
        lock(&self.0.stopped).clone()
    }

    /// The runs whose disks the server has deleted so far.
    pub fn forgotten(&self) -> Vec<String> {
        lock(&self.0.forgotten).clone()
    }
}

impl Launcher for Launches {
    async fn start(&self, runner: &Runner, run: &Run) -> anyhow::Result<()> {
        if let Some(why) = lock(&self.0.failure).take() {
            anyhow::bail!(why);
        }
        let full = &self.0.full;
        let one_less = |left: usize| left.checked_sub(1);
        if full
            .try_update(Ordering::SeqCst, Ordering::SeqCst, one_less)
            .is_ok()
        {
            anyhow::bail!(NoRoom);
        }
        let _ = self.0.started.send((runner.clone(), run.clone()));
        Ok(())
    }

    async fn stop(&self, runner: &Runner) -> anyhow::Result<()> {
        lock(&self.0.stopped).push(runner.clone());
        Ok(())
    }

    async fn forget(&self, run: &str) -> anyhow::Result<()> {
        lock(&self.0.forgotten).push(run.into());
        Ok(())
    }
}

/// Faults to inject into a router: lost replies, broken streams, and a
/// server that is away for a while.
#[derive(Clone, Default)]
pub struct Faults(Arc<Plan>);

#[derive(Default)]
struct Plan {
    faults: Mutex<Faulty>,
    /// Changed to break every open stream.
    cuts: watch::Sender<u64>,
    injected: AtomicUsize,
}

#[derive(Default)]
struct Faulty {
    losses: Vec<Loss>,
    away_until: Option<Instant>,
    cut_after: Option<usize>,
}

struct Loss {
    path_end: String,
    every: usize,
    seen: usize,
    once: bool,
}

impl Faults {
    /// `router`, with these faults.
    pub fn wrap(&self, router: Router) -> Router {
        router.layer(middleware::from_fn_with_state(self.clone(), inject))
    }

    /// Carry out the next request whose path ends with `path_end`, but lose
    /// its reply: the connection breaks instead.
    pub fn lose_next_reply(&self, path_end: &str) {
        self.lose(path_end, 1, true);
    }

    /// Lose the reply to every `every`th request whose path ends with
    /// `path_end`.
    pub fn lose_every_reply(&self, path_end: &str, every: usize) {
        self.lose(path_end, every.max(1), false);
    }

    fn lose(&self, path_end: &str, every: usize, once: bool) {
        lock(&self.0.faults).losses.push(Loss {
            path_end: path_end.into(),
            every,
            seen: 0,
            once,
        });
    }

    /// Answer every request for `time` as a proxy does while the server is
    /// gone, and break every open stream.
    pub fn away(&self, time: Duration) {
        lock(&self.0.faults).away_until = Some(Instant::now() + time);
        self.cut_streams();
    }

    /// Break every open stream now, partway through a line.
    pub fn cut_streams(&self) {
        self.0.cuts.send_modify(|cuts| *cuts += 1);
    }

    /// Break each stream from now on after `lines` lines, partway through
    /// the next. None stops that.
    pub fn cut_streams_after(&self, lines: Option<usize>) {
        lock(&self.0.faults).cut_after = lines;
    }

    /// How many replies were lost, streams cut and requests turned away.
    pub fn injected(&self) -> usize {
        self.0.injected.load(Ordering::Relaxed)
    }

    fn inject(&self) {
        self.0.injected.fetch_add(1, Ordering::Relaxed);
    }

    /// Inject nothing more.
    pub fn clear(&self) {
        *lock(&self.0.faults) = Faulty::default();
    }

    /// Whether to lose the reply to a request for `path`.
    fn loses(&self, path: &str) -> bool {
        let mut faults = lock(&self.0.faults);
        let mut lose = false;
        faults.losses.retain_mut(|loss| {
            if !path.ends_with(&loss.path_end) {
                return true;
            }
            loss.seen += 1;
            let now = loss.seen % loss.every == 0;
            lose |= now;
            !(now && loss.once)
        });
        lose
    }
}

async fn inject(State(faults): State<Faults>, request: Request, next: Next) -> Response {
    let away = lock(&faults.0.faults)
        .away_until
        .is_some_and(|until| Instant::now() < until);
    if away {
        faults.inject();
        return (StatusCode::SERVICE_UNAVAILABLE, "no healthy upstream").into_response();
    }
    let lose = faults.loses(request.uri().path());
    let response = next.run(request).await;
    if lose {
        faults.inject();
        let broken =
            stream::once(async { Err::<Bytes, _>(io::Error::other("the reply was lost")) });
        return Response::new(Body::from_stream(broken));
    }
    let lines = response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|kind| kind == LINES);
    if !lines {
        return response;
    }
    let cut_after = lock(&faults.0.faults).cut_after;
    let (parts, body) = response.into_parts();
    let state = Cutting {
        faults: faults.clone(),
        body: body.into_data_stream(),
        cuts: faults.0.cuts.subscribe(),
        lines: 0,
        cut_after,
        cut: Cut::No,
    };
    let body = stream::unfold(state, |mut state: Cutting| async move {
        // Long enough for what was sent to reach the client first, as it
        // would before a real connection broke.
        const FLUSH: Duration = Duration::from_millis(20);
        match state.cut {
            Cut::No => {}
            Cut::Next => {
                tokio::time::sleep(FLUSH).await;
                state.cut = Cut::Done;
                return Some((Err(io::Error::other("the stream was cut")), state));
            }
            Cut::Done => return None,
        }
        let next = tokio::select! {
            next = state.body.next() => next,
            // An empty chunk, which a stream never sends, to cut it here.
            _ = state.cuts.changed() => Some(Ok(Bytes::new())),
        };
        match next? {
            Err(_) => {
                state.cut = Cut::Done;
                Some((Err(io::Error::other("the stream failed")), state))
            }
            Ok(chunk) if !chunk.is_empty() && chunk.trim_ascii().is_empty() => {
                Some((Ok(chunk), state))
            }
            Ok(chunk)
                if chunk.is_empty()
                    || state.cut_after.is_some_and(|lines| state.lines >= lines) =>
            {
                // Half a line, then the connection breaks.
                state.faults.inject();
                tokio::time::sleep(FLUSH).await;
                state.cut = Cut::Next;
                Some((Ok(chunk.slice(..chunk.len() / 2)), state))
            }
            Ok(chunk) => {
                state.lines += 1;
                Some((Ok(chunk), state))
            }
        }
    });
    Response::from_parts(parts, Body::from_stream(body))
}

struct Cutting {
    faults: Faults,
    body: axum::body::BodyDataStream,
    cuts: watch::Receiver<u64>,
    lines: usize,
    cut_after: Option<usize>,
    cut: Cut,
}

enum Cut {
    No,
    Next,
    Done,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
