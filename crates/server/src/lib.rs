//! The cloud server: [`api::Server`] on Postgres, serving [`api::router`].
//! Several copies may share one database:
//!
//! - **Runs** change as the desktop's do: each change locks the run's row
//!   first, and checks that the runner is in charge in the same transaction.
//! - **Watches** learn of every change, made on any copy, through Postgres's
//!   NOTIFY. When the listening connection drops, every watch reads again.
//! - **Launches** are saved with the change that needs them, and done in
//!   order for each run by whichever copy gets to them first, so a crash
//!   loses none. A restart interrupts nothing: pods keep trying for five
//!   minutes.
//! - **Automations** advance under a row lock, in the same transaction as
//!   the runs they start.
//! - **Each sign-in** is refreshed here only, under its row's lock, and
//!   kept sealed.
//! - **The GitHub repository token** is lent to pods. Copilot's separate
//!   GitHub grant stays sealed here; pods receive only the session.

mod automations;
mod environments;
mod github;
mod launch;
mod login;
mod pods;
mod projects;
mod runs;
mod seal;
mod setup;
pub mod slack;
mod watch;
mod work;

use std::collections::HashMap;
use std::future::Future;
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::Context;
use api::automation;
use api::work::{Asked, Did, Work, Worked};
use api::{
    AccessToken, Allowance, AnswerTo, Caller, ChangeRun, Code, Ended, EnvironmentStatus, Error,
    GitHubStatus, Launcher, LeftRunning, LiveText, Loaded, LoginStatus, Message, MessageSubagent,
    MoveIn, MovedOut, NewRun, Pack, PushEnvironment, PushLogin, PushSetup, PushSignIn, Relay,
    Result, Run, Runner, RunnerSetup, Save, Saved, SetupChange, SetupStatus, Stop, Unsend, Update,
};
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use runner_core::event::Event;
use runner_core::github::GitHub;
use runner_core::model::{self, Catalog, ModelChoice};
use runner_core::picture::Picture;
use runner_core::project::{Listing, Organize, Project};
use runner_core::{ByProvider, Provider, RejectedToken};
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{error, warn};
use uuid::Uuid;

#[cfg(feature = "testing")]
pub use pods::{FakeReviews, fake_token};
pub use pods::{Pods, Review, Reviewer, TokenReviews};
pub use seal::TokenKey;

/// OpenAI's sign-in service, which refreshes and revokes ChatGPT tokens.
pub const OPENAI: &str = "https://auth.openai.com";
/// GitHub's API, which says whose a token is.
pub const GITHUB: &str = runner_core::github::API;

/// How long a stopping copy waits for requests to finish.
const DRAIN: Duration = Duration::from_secs(20);
/// How much longer than a refresh takes it then waits for one to be saved.
/// With [`DRAIN`], a copy may take 55 seconds to stop, so Kubernetes has to
/// give it at least a minute.
const SAVING: Duration = Duration::from_secs(5);

pub struct Config {
    /// A `postgres://` URL.
    pub database_url: String,
    /// The token the desktop app sends.
    pub install_token: String,
    /// Seals subscription and GitHub tokens in the database.
    pub token_key: TokenKey,
    /// Where ChatGPT tokens are refreshed and revoked: [`OPENAI`].
    pub openai: String,
    /// The token endpoint for Claude subscription refresh.
    pub claude_token_url: String,
    /// Where GitHub tokens are checked: [`GITHUB`].
    pub github: String,
    /// How long a runner waits for what the user does next, or zero for one
    /// that goes as soon as the run stops.
    pub idle: Duration,
    /// How long a run's disk is kept once nothing happens to the run.
    pub keep_disks: Duration,
    /// Whether runs' calls may reach the user's web servers on a private
    /// network or this machine. Only tests, whose servers are on this
    /// machine, allow it: a run would otherwise reach the cluster and the
    /// cloud's own services.
    pub private_web: bool,
}

/// The server, cheap to clone. It is also the [`Ended`] a launcher tells.
#[derive(Clone)]
pub struct PgServer(Arc<Inner>);

struct Inner {
    pool: PgPool,
    /// Holds a transaction for each launch underway, so a slow one takes no
    /// connection from requests.
    launches: PgPool,
    install_token: [u8; 32],
    pods: Pods,
    login: ByProvider<login::Login>,
    models: Catalog,
    // Fake pod identities must never trigger a real model call.
    #[cfg(any(test, feature = "testing"))]
    review_http: std::sync::OnceLock<rig_core::http_client::DynHttpClient>,
    github: github::Access,
    slack: slack::Connection,
    setup: setup::Kept,
    environments: environments::Environments,
    signals: broadcast::Sender<watch::Signal>,
    idle: Duration,
    keep_disks: Duration,
    /// Cancelled once the server is stopping.
    closing: CancellationToken,
    /// The runs this copy is launching for, and whether to look again.
    launching: Mutex<HashMap<Uuid, bool>>,
    /// Work that must not be cut short: see [`PgServer::finish`].
    unfinished: TaskTracker,
}

impl PgServer {
    /// Connect, bring the database up to date, and start following changes.
    /// Nothing is launched until [`PgServer::launch`].
    pub async fn open(config: Config, pods: Pods) -> anyhow::Result<Self> {
        Self::open_with_slack(config, pods, None).await
    }

    /// Deployment settings, if present, take precedence over the desktop.
    pub async fn open_with_slack(
        config: Config,
        pods: Pods,
        managed: Option<slack::Settings>,
    ) -> anyhow::Result<Self> {
        let options = PgConnectOptions::from_str(&config.database_url)
            .context("DATABASE_URL is not a Postgres URL")?
            .application_name("gratefulagents-server")
            // A copy that vanishes mid-change, with no word to Postgres,
            // does not keep its locks for long. No transaction of ours is
            // idle for more than a minute, waiting for a provider or a launcher.
            .options([("idle_in_transaction_session_timeout", "120s")]);
        let pool = PgPoolOptions::new()
            .max_connections(32)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(options.clone())
            .await
            .context("could not reach the database")?;
        sqlx::migrate!()
            .run(&pool)
            .await
            .context("could not bring the database up to date")?;
        let launches = PgPoolOptions::new()
            .max_connections(launch::AT_ONCE as u32)
            .connect_lazy_with(options.clone());
        let server = Self(Arc::new(Inner {
            pool,
            launches,
            install_token: digest(&config.install_token),
            pods,
            login: ByProvider {
                chatgpt: login::Login::new(Provider::ChatGpt, &config)?,
                claude: login::Login::new(Provider::Claude, &config)?,
                copilot: login::Login::new(Provider::Copilot, &config)?,
            },
            models: Catalog::new(model::http()?),
            #[cfg(any(test, feature = "testing"))]
            review_http: Default::default(),
            github: github::Access::new(&config.github, &config.token_key)?,
            slack: slack::Connection::new(&config.token_key, managed)?,
            setup: setup::Kept::new(&config.token_key, config.private_web)?,
            environments: environments::Environments::new(&config.token_key)?,
            signals: broadcast::channel(4096).0,
            idle: config.idle,
            keep_disks: config.keep_disks,
            closing: CancellationToken::new(),
            launching: Mutex::default(),
            unfinished: TaskTracker::new(),
        }));
        let listening = options.application_name("gratefulagents-listen");
        tokio::spawn(watch::listen(server.clone(), listening));
        tokio::spawn(watch::ping(server.clone()));
        tokio::spawn(automations::schedule(server.clone()));
        tokio::spawn(projects::reports(server.clone()));
        tokio::spawn(slack::watch(server.clone()));
        Ok(server)
    }

    /// Start and stop runners through `launcher` from now on, beginning with
    /// any that were due when a copy stopped.
    pub fn launch(&self, launcher: impl Launcher) {
        tokio::spawn(launch::dispatch(self.clone(), Arc::new(launcher)));
    }

    /// Commit the first poll without staying to take up any work.
    #[cfg(feature = "testing")]
    pub async fn wait_then_disconnect(&self, runner: &Runner) {
        let next = runs::next(self, runner, self.0.idle).await.unwrap();
        assert!(matches!(next, runs::Next::Wait(_)), "expected a wait");
    }

    /// Serve the api, `/healthz` and `/readyz` on `listener` until `shutdown`,
    /// then end watches and give other requests a while to finish. Returns
    /// once no sign-in is being refreshed or revoked.
    pub async fn serve(
        &self,
        listener: TcpListener,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        let health = Router::new()
            .route("/healthz", get(|| async { "ok" }))
            .route("/readyz", get(ready))
            .with_state(self.clone());
        let app = health.merge(api::router(Arc::new(self.clone())));
        let closing = self.0.closing.clone();
        let serving = axum::serve(listener, app).with_graceful_shutdown(async move {
            shutdown.await;
            closing.cancel();
        });
        let closing = self.0.closing.clone();
        let drained = async {
            closing.cancelled().await;
            tokio::time::sleep(DRAIN).await;
        };
        let served = tokio::select! {
            served = serving => served,
            () = drained => {
                warn!("requests were still open {DRAIN:?} after the server began to stop");
                Ok(())
            }
        };
        self.0.unfinished.close();
        let finished = self.0.unfinished.wait();
        if tokio::time::timeout(login::REFRESH_TIME + SAVING, finished)
            .await
            .is_err()
        {
            warn!("stopped in the middle of changing a sign-in");
        }
        served
    }

    /// Do `work` to its end, even if whoever asked hangs up, which drops
    /// their request wherever it has got to.
    async fn finish<T: Send + 'static>(
        &self,
        work: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        match self.0.unfinished.spawn(work).await {
            Ok(done) => done,
            Err(failure) => {
                error!(%failure, "could not finish a change to a sign-in");
                let message = "The server failed; its log says why.";
                Err(Error::new(Code::Internal, message))
            }
        }
    }

    /// Stop following changes, scheduling and launching. Watches end, so
    /// their clients go to another copy.
    pub fn close(&self) {
        self.0.closing.cancel();
    }

    /// Whether the database answers.
    pub async fn is_ready(&self) -> bool {
        let ping = sqlx::query("SELECT 1").execute(&self.0.pool);
        let answer = tokio::time::timeout(Duration::from_secs(2), ping).await;
        matches!(answer, Ok(Ok(_)))
    }
}

async fn ready(State(server): State<PgServer>) -> (StatusCode, &'static str) {
    match server.is_ready().await {
        true => (StatusCode::OK, "ready"),
        false => (
            StatusCode::SERVICE_UNAVAILABLE,
            "The database does not answer.",
        ),
    }
}

impl Ended for PgServer {
    async fn ended(&self, runner: &Runner, why: &str) -> Result<()> {
        runs::ended(self, runner, why).await
    }

    async fn crowded(&self, runner: &Runner) -> Result<()> {
        runs::crowded(self, runner).await
    }
}

impl api::Server for PgServer {
    async fn caller(&self, token: &str) -> Result<Caller> {
        let install = &self.0.install_token;
        if aws_lc_rs::constant_time::verify_slices_are_equal(&digest(token), install).is_ok() {
            return Ok(Caller::User);
        }
        self.0.pods.runner(token).await.map(Caller::Runner)
    }

    async fn login(&self, provider: Provider) -> Result<LoginStatus> {
        self.0.login[provider].status(&self.0.pool).await
    }

    async fn push_login(&self, provider: Provider, login: PushLogin) -> Result<LoginStatus> {
        self.0.login[provider].push(&self.0.pool, login).await
    }

    async fn delete_login(&self, provider: Provider) -> Result<()> {
        let server = self.clone();
        self.finish(async move { server.0.login[provider].delete(&server.0.pool).await })
            .await
    }

    async fn access_after(
        &self,
        provider: Provider,
        rejected: Option<RejectedToken>,
    ) -> Result<AccessToken> {
        if let Some(token) = self.0.login[provider].fresh(&self.0.pool, rejected).await? {
            return Ok(token);
        }
        let server = self.clone();
        self.finish(async move {
            server.0.login[provider]
                .refreshed(&server.0.pool, rejected)
                .await
        })
        .await
    }

    async fn limits(&self, provider: Provider) -> Result<Allowance> {
        if provider == Provider::Copilot {
            return self.0.login.copilot.copilot_limits(&self.0.pool).await;
        }
        let access = |rejected| async move {
            let token = self.access_after(provider, rejected).await?;
            anyhow::Ok(token.into())
        };
        // What was wrong with the sign-in is said as it is.
        let unknown = |error: anyhow::Error| match error.downcast::<Error>() {
            Ok(error) => error,
            Err(error) => Error::new(Code::Unavailable, format!("{error:#}")),
        };
        let http = runner_core::model::http().map_err(unknown)?;
        runner_core::model::limits(provider, access, &http)
            .await
            .map_err(unknown)
    }

    async fn github(&self) -> Result<GitHubStatus> {
        self.0.github.status(&self.0.pool).await
    }

    async fn github_token(&self) -> Result<Option<GitHub>> {
        self.0.github.lend(&self.0.pool).await
    }

    async fn push_github(&self, token: &str) -> Result<GitHubStatus> {
        self.0.github.push(&self.0.pool, token).await
    }

    async fn delete_github(&self) -> Result<()> {
        self.0.github.delete(&self.0.pool).await
    }

    async fn slack(&self, project: Option<&str>) -> Result<api::slack::Status> {
        slack::status(self, project).await
    }

    async fn check_slack(
        &self,
        project: Option<&str>,
        probe: api::slack::Probe,
    ) -> Result<api::slack::Check> {
        slack::check(self, project, probe).await
    }

    async fn save_slack(
        &self,
        project: Option<&str>,
        update: api::slack::Update,
    ) -> Result<api::slack::Status> {
        slack::save(self, project, update).await
    }

    async fn delete_slack(
        &self,
        project: Option<&str>,
        version: i64,
    ) -> Result<api::slack::Status> {
        slack::disconnect(self, project, version).await
    }

    async fn slack_connections(&self) -> Result<Vec<api::slack::Connection>> {
        slack::all(self).await
    }

    async fn move_slack(&self, change: api::slack::Move) -> Result<api::slack::Status> {
        slack::hand_over(self, change).await
    }

    async fn automations(&self) -> Result<Vec<automation::Automation>> {
        automations::list(&self.0.pool).await
    }

    async fn change_automation(&self, change: automation::Change) -> Result<()> {
        automations::change(&self.0.pool, change.checked_cloud()?).await
    }

    async fn project(&self, run: &str) -> Result<Project> {
        projects::get(&self.0.pool, run_id(run)?).await
    }

    async fn save_project(&self, run: &str, update: api::project::Update) -> Result<Project> {
        projects::save(&self.0.pool, run_id(run)?, update).await
    }

    async fn create_coordinator(&self, new: NewRun) -> Result<Run> {
        projects::create(&self.0.pool, new.checked()?, None).await
    }

    async fn create_project_coordinator(&self, project: &str, new: NewRun) -> Result<Run> {
        projects::create(&self.0.pool, new.checked()?, Some(project)).await
    }

    async fn projects(&self) -> Result<Vec<Listing>> {
        projects::list(&self.0.pool).await
    }

    async fn project_by_id(&self, id: &str) -> Result<Project> {
        projects::get_by_id(&self.0.pool, id).await
    }

    async fn save_project_by_id(&self, id: &str, update: api::project::Update) -> Result<Project> {
        projects::save_by_id(&self.0.pool, id, update).await
    }

    async fn organize_project(&self, change: Organize) -> Result<Project> {
        projects::organize(&self.0.pool, change).await
    }

    async fn for_look_back(&self, run: &str) -> Result<(Project, Vec<Run>)> {
        runs::for_look_back(&self.0.pool, run_id(run)?).await
    }

    async fn project_action(&self, runner: &Runner, call: api::project::Call) -> Result<String> {
        projects::act(&self.0.pool, runner, call).await
    }

    async fn review_project(
        &self,
        runner: &Runner,
        after: i64,
        call: api::project::Call,
    ) -> Result<runner_core::project::Reviewed> {
        projects::review(self, runner, after, call).await
    }

    async fn create_run(&self, new: NewRun) -> Result<Run> {
        runs::create(self, new.checked()?).await
    }

    async fn runs(&self) -> Result<Vec<Run>> {
        runs::list(&self.0.pool).await
    }

    async fn run(&self, run: &str) -> Result<Run> {
        Ok(runs::read(&self.0.pool, run_id(run)?).await?.run)
    }

    async fn change_run(&self, run: &str, change: ChangeRun) -> Result<Run> {
        runs::change(self, run_id(run)?, change).await
    }

    async fn delete_run(&self, run: &str) -> Result<()> {
        match run_id(run) {
            Ok(id) => runs::delete(self, id).await,
            // There is no such run.
            Err(_) => Ok(()),
        }
    }

    async fn watch_runs(&self) -> Result<mpsc::Receiver<Vec<Run>>> {
        Ok(watch::runs(self))
    }

    async fn send_message(&self, run: &str, message: Message) -> Result<()> {
        runs::send_message(self, run_id(run)?, message).await
    }

    async fn unsend(&self, run: &str, unsend: Unsend) -> Result<Option<Message>> {
        runs::unsend(self, run_id(run)?, unsend).await
    }

    async fn image(&self, run: &str, id: &str) -> Result<Option<Picture>> {
        match run_id(run) {
            Ok(run) => runs::image(&self.0.pool, run, id).await,
            Err(_) => Ok(None),
        }
    }

    async fn answer(&self, run: &str, answer: AnswerTo) -> Result<()> {
        runs::answer(self, run_id(run)?, answer).await
    }

    async fn cancel_run(&self, run: &str) -> Result<()> {
        runs::cancel(self, run_id(run)?).await
    }

    async fn read_now(&self, run: &str) -> Result<()> {
        runs::read_now(self, run_id(run)?).await
    }

    async fn message_subagent(&self, run: &str, message: MessageSubagent) -> Result<()> {
        runs::message_subagent(self, run_id(run)?, message).await
    }

    async fn stop_subagent(&self, run: &str, call_id: &str) -> Result<()> {
        runs::stop_subagent(self, run_id(run)?, call_id).await
    }

    async fn watch_run(&self, run: &str, after: i64) -> Result<mpsc::Receiver<Update>> {
        let id = run_id(run)?;
        runs::read(&self.0.pool, id).await?;
        Ok(watch::run(self, id, after))
    }

    async fn load(&self, runner: &Runner) -> Result<Loaded> {
        let (mut loaded, allowed) = runs::load(&self.0.pool, runner).await?;
        let setup = &self.0.setup;
        loaded.setup = setup.loaded(&self.0.pool, &loaded.run, &allowed).await?;
        if loaded.run.coordinator {
            return Ok(loaded);
        }
        loaded.github = self.0.github.lend(&self.0.pool).await?;
        if let Some(name) = slack::mcp_name(self, &runner.run).await {
            let setup = loaded.setup.get_or_insert_default();
            setup.servers.insert(
                name,
                api::RunnerServer {
                    address: Some(runner_core::mcp::slack::URL.into()),
                    signed_in: true,
                    ..Default::default()
                },
            );
        }
        if !loaded.run.repo.is_empty() {
            loaded.environment = self
                .0
                .environments
                .lend(&self.0.pool, &loaded.run.repo)
                .await?;
        }
        Ok(loaded)
    }

    async fn leads(&self, runner: &Runner) -> Result<Run> {
        let state = runs::read(&self.0.pool, run_id(&runner.run)?).await?;
        state.leads(runner)?;
        Ok(state.run)
    }

    async fn save(&self, runner: &Runner, save: Save) -> Result<Saved> {
        save.change.check()?;
        runs::save(self, runner, save).await
    }

    async fn live(&self, runner: &Runner, live: LiveText) -> Result<()> {
        runs::live(self, runner, live).await
    }

    async fn left_running(&self, runner: &Runner, left: LeftRunning) -> Result<()> {
        runs::left_running(self, runner, left).await
    }

    async fn stopped(&self, runner: &Runner, known: i64) -> Result<Stop> {
        watch::stopped(self, runner, known).await
    }

    async fn next(&self, runner: &Runner) -> Result<()> {
        watch::next(self, runner).await
    }

    async fn runner_models(&self, provider: Provider, runner: &Runner) -> Result<Vec<ModelChoice>> {
        self.leads(runner).await?;
        if !self.login(provider).await?.signed_in {
            return Ok(Vec::new());
        }
        // Only choices go to the pod, never the credential or a provider error.
        let access =
            |rejected| async move { Ok(self.access_after(provider, rejected).await?.into()) };
        Ok(self
            .0
            .models
            .provider(provider, false, access)
            .await
            .unwrap_or_default())
    }

    async fn runner_token(
        &self,
        provider: Provider,
        runner: &Runner,
        rejected: Option<RejectedToken>,
    ) -> Result<AccessToken> {
        runs::check_provider(&self.0.pool, runner, provider).await?;
        self.access_after(provider, rejected).await
    }

    async fn setup(&self) -> Result<SetupStatus> {
        self.0.setup.status(&self.0.pool).await
    }

    async fn push_setup(&self, push: PushSetup) -> Result<SetupStatus> {
        self.0.setup.push(&self.0.pool, push).await
    }

    async fn setup_changes(&self) -> Result<Vec<SetupChange>> {
        self.0.setup.changes(&self.0.pool).await
    }

    async fn forget_setup_changes(&self, through: i64) -> Result<()> {
        self.0.setup.forget_changes(&self.0.pool, through).await
    }

    async fn push_sign_in(&self, sign_in: PushSignIn) -> Result<SetupStatus> {
        self.0.setup.push_sign_in(&self.0.pool, sign_in).await
    }

    async fn forget_sign_in(&self, url: &str) -> Result<SetupStatus> {
        self.0.setup.forget_sign_in(&self.0.pool, url).await
    }

    async fn environments(&self) -> Result<Vec<EnvironmentStatus>> {
        self.0.environments.all(&self.0.pool).await
    }

    async fn push_environment(&self, push: PushEnvironment) -> Result<EnvironmentStatus> {
        self.0.environments.push(&self.0.pool, push).await
    }

    async fn forget_environment(&self, repo: &str) -> Result<()> {
        self.0.environments.forget(&self.0.pool, repo).await
    }

    async fn change_setup(
        &self,
        runner: &Runner,
        change: runner_core::setup::Change,
    ) -> Result<RunnerSetup> {
        self.0.setup.change(&self.0.pool, runner, change).await
    }

    async fn relay(&self, runner: &Runner, name: &str) -> Result<Relay> {
        if runner_core::mcp::slack::personal(name) {
            return slack::relay(self, runner, name).await;
        }
        self.0.setup.relay(&self.0.pool, runner, name).await
    }

    async fn move_in(&self, moved: MoveIn) -> Result<Run> {
        runs::move_in(self, moved).await
    }

    async fn events(&self, run: &str) -> Result<Vec<Event>> {
        let id = run_id(run)?;
        let mut connection = self.0.pool.acquire().await.map_err(db)?;
        runs::read(&mut *connection, id).await?;
        let events = runs::events_after(&mut connection, id, 0).await?;
        Ok(events.into_iter().map(|(_, event)| event).collect())
    }

    async fn wake(&self, run: &str) -> Result<()> {
        runs::wake(self, run_id(run)?).await
    }

    async fn moved_out(&self, run: &str, moved: MovedOut) -> Result<()> {
        runs::moved_out(self, run_id(run)?, moved).await
    }

    async fn unmove(&self, run: &str) -> Result<()> {
        runs::unmove(self, run_id(run)?).await
    }

    async fn pack(&self, runner: &Runner) -> Result<Option<Pack>> {
        runs::pack(&self.0.pool, runner).await
    }

    async fn ask_work(&self, run: &str, work: Work) -> Result<Worked> {
        work::ask(self, run, work).await
    }

    async fn next_work(&self, runner: &Runner, wait: Duration) -> Result<Option<Asked>> {
        work::next(self, runner, wait).await
    }

    async fn did_work(&self, runner: &Runner, did: Did) -> Result<()> {
        work::did(self, runner, did).await
    }
}

/// A run's id as the database keeps it. A run whose id is not one does not
/// exist.
fn run_id(run: &str) -> Result<Uuid> {
    Uuid::parse_str(run).map_err(|_| Error::not_found(run))
}

fn digest(text: &str) -> [u8; 32] {
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, text.as_bytes());
    digest.as_ref().try_into().expect("SHA-256 is 32 bytes")
}

/// Why a request failed, without its URL's query, which a token might be in.
fn cause(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return "it took too long".into();
    }
    let mut inner: &dyn std::error::Error = error;
    while let Some(source) = inner.source() {
        inner = source;
    }
    inner.to_string()
}

/// What a database failure means for the caller. If the database is out of
/// reach, nothing was done, and the request may be sent again.
fn db(error: sqlx::Error) -> Error {
    let out_of_reach = match &error {
        sqlx::Error::Io(_)
        | sqlx::Error::Tls(_)
        | sqlx::Error::PoolTimedOut
        | sqlx::Error::PoolClosed
        | sqlx::Error::WorkerCrashed
        | sqlx::Error::BeginFailed => true,
        sqlx::Error::Database(failure) => failure.code().is_some_and(|code| {
            code.starts_with("08") || code.starts_with("57P") || code == "53300"
        }),
        _ => false,
    };
    if out_of_reach {
        warn!(%error, "the database is out of reach");
        let message = "The database is out of reach, so nothing was done.";
        return Error::new(Code::Unavailable, message);
    }
    error!(%error, "the database failed");
    Error::new(Code::Internal, "The server failed; its log says why.")
}

/// Text the user gave as Postgres keeps it: without NUL, and not too long.
fn plain(text: &str) -> String {
    const MAX: usize = 4096;
    let text = text.replace('\0', "");
    match text.char_indices().nth(MAX) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Log to standard error at the level `RUST_LOG` sets, `info` by default.
pub fn init_logs() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"))
        // The Socket Mode handshake URL and raw frames are credentials.
        .add_directive("tungstenite=off".parse().unwrap())
        .add_directive("tokio_tungstenite=off".parse().unwrap());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
}
