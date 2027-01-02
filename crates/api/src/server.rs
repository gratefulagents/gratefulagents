use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, FromRequest, FromRequestParts, Path, Request, State};
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::response::Response;
use axum::routing::{any, get, post};
use axum::{Extension, Router};
use futures_util::stream;
use runner_core::event::{Event, Place, Sender, kept};
use runner_core::github::GitHub;
use runner_core::model::ModelChoice;
use runner_core::past::{self, About, Look};
use runner_core::picture::Picture;
use runner_core::project::{Listing, Organize, Project, Reviewed};
use runner_core::{Provider, RejectedToken};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::mpsc;

use crate::automation;
use crate::work::{Asked, Did, NextAsked, Work, Worked};
use crate::{
    ANSWER_FIRST, AccessToken, Allowance, AnswerTo, ChangeRun, Code, Empty, EnvironmentStatus,
    Error, ForgetEnvironment, ForgetSignIn, GitHubStatus, HEARTBEAT, LeftRunning, LentGitHub,
    LiveText, Loaded, LoginStatus, LookedBack, MakeChange, Message, MessageSubagent, MoveIn,
    MoveOut, MovedOut, NewRun, NextWork, Pack, Packed, PushEnvironment, PushGitHub, PushLogin,
    PushSetup, PushSignIn, Relay, Result, Run, Runner, RunnerSetup, STOP_POLL, Save, Saved,
    SetupChange, SetupStatus, Status, Stop, StopSubagent, Unsend, Update, WAKE_TIME, checked,
    gone_from, moved_away, project, routes, setup, slack,
};

/// What a server says to a route, or a method on one, that it does not have.
pub(crate) const NO_ROUTE: &str = "There is no such route.";
pub(crate) const NO_METHOD: &str = "That route does not take this method.";
/// The start of what it says to a body it can't read.
pub(crate) const NO_FORM: &str = "The request is not in the expected form";

/// Servers without Slack support answer just as older servers do.
async fn no_slack<T>() -> Result<T> {
    Err(Error::new(Code::NotFound, NO_ROUTE))
}

/// What `message` leaves for a subagent in a run with these `events`.
pub fn message_to(events: &[Event], message: &MessageSubagent) -> Result<Event> {
    let MessageSubagent { call_id, text } = message;
    runner_core::subagents::message(&kept(events), call_id, text, Sender::User)
        .map_err(|error| Error::new(Code::BadRequest, capital(&error.to_string())))
}

/// `text` as a sentence of its own.
fn capital(text: &str) -> String {
    let mut chars = text.chars();
    let first = chars.next().map(|first| first.to_uppercase().to_string());
    format!("{}{}.", first.unwrap_or_default(), chars.as_str())
}

/// Who sent a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Caller {
    /// The desktop app, with the install token.
    User,
    /// A pod, by its own identity.
    Runner(Runner),
}

/// What a server does, whatever it keeps its data in. [`router`] serves it
/// over HTTP once it knows the caller: the app's methods are called only for
/// the install token, and a runner's only for its own run.
pub trait Server: Send + Sync + 'static {
    /// Who holds `token`, or [`Code::Unauthorized`].
    fn caller(&self, token: &str) -> impl Future<Output = Result<Caller>> + Send;

    fn login(&self, provider: Provider) -> impl Future<Output = Result<LoginStatus>> + Send;
    /// Keep `login`, replacing only this provider's sign-in.
    fn push_login(
        &self,
        provider: Provider,
        login: PushLogin,
    ) -> impl Future<Output = Result<LoginStatus>> + Send;
    /// Forget this sign-in and revoke it when supported. Does nothing if there is none.
    fn delete_login(&self, provider: Provider) -> impl Future<Output = Result<()>> + Send;
    /// An access token that works for at least another minute, refreshed
    /// first if need be, or [`Code::SignedOut`].
    fn access_token(&self, provider: Provider) -> impl Future<Output = Result<AccessToken>> + Send {
        self.access_after(provider, None)
    }

    fn access_after(
        &self,
        provider: Provider,
        rejected: Option<RejectedToken>,
    ) -> impl Future<Output = Result<AccessToken>> + Send;
    /// What is left of the plan the sign-in is on, or [`Code::Unavailable`]
    /// if the provider could not say.
    fn limits(&self, provider: Provider) -> impl Future<Output = Result<Allowance>> + Send;

    fn github(&self) -> impl Future<Output = Result<GitHubStatus>> + Send;
    /// The access to GitHub it is, if there is any.
    fn github_token(&self) -> impl Future<Output = Result<Option<GitHub>>> + Send;
    /// Keep the GitHub token `token`, already checked, replacing any other,
    /// if GitHub takes it.
    fn push_github(&self, token: &str) -> impl Future<Output = Result<GitHubStatus>> + Send;
    /// Forget the GitHub token. Does nothing if there is none.
    fn delete_github(&self) -> impl Future<Output = Result<()>> + Send;

    /// The Slack settings, never the tokens: those of the project's own Slack
    /// or, without one, of the Slack for all other runs.
    fn slack(&self, _project: Option<&str>) -> impl Future<Output = Result<slack::Status>> + Send {
        no_slack()
    }
    /// Check the tokens and owner without saving anything.
    fn check_slack(
        &self,
        _project: Option<&str>,
        _probe: slack::Probe,
    ) -> impl Future<Output = Result<slack::Check>> + Send {
        no_slack()
    }
    /// Save the settings and token changes if the version still matches.
    fn save_slack(
        &self,
        _project: Option<&str>,
        _update: slack::Update,
    ) -> impl Future<Output = Result<slack::Status>> + Send {
        no_slack()
    }
    /// Forget the settings and tokens if the version still matches.
    fn delete_slack(
        &self,
        _project: Option<&str>,
        _version: i64,
    ) -> impl Future<Output = Result<slack::Status>> + Send {
        no_slack()
    }
    /// Every Slack that is set up, the one for all other runs first.
    fn slack_connections(&self) -> impl Future<Output = Result<Vec<slack::Connection>>> + Send {
        no_slack()
    }
    /// Use a Slack for something else if the version still matches and there
    /// is none for that yet.
    fn move_slack(
        &self,
        _change: slack::Move,
    ) -> impl Future<Output = Result<slack::Status>> + Send {
        no_slack()
    }

    /// The user's setup, as it holds it.
    fn setup(&self) -> impl Future<Output = Result<SetupStatus>> + Send;
    /// Keep `push`, already checked, in place of the setup and the values it
    /// holds, with the changes the app has not made yet made on it again.
    fn push_setup(&self, push: PushSetup) -> impl Future<Output = Result<SetupStatus>> + Send;
    /// The changes runs made that the app has not made yet, oldest first.
    fn setup_changes(&self) -> impl Future<Output = Result<Vec<SetupChange>>> + Send;
    /// Forget the changes up to `through`, which the app has made too.
    fn forget_setup_changes(&self, through: i64) -> impl Future<Output = Result<()>> + Send;
    /// Keep the cloud's sign-in to a server, replacing any to the same one.
    fn push_sign_in(&self, sign_in: PushSignIn)
    -> impl Future<Output = Result<SetupStatus>> + Send;
    /// Forget the cloud's sign-in to the server at `url`, if there is one.
    fn forget_sign_in(&self, url: &str) -> impl Future<Output = Result<SetupStatus>> + Send;

    /// The environment of each repository that has one.
    fn environments(&self) -> impl Future<Output = Result<Vec<EnvironmentStatus>>> + Send;
    /// Keep `push`, already checked, as its repository's environment. A
    /// secret given as None keeps the value it had, if it had one.
    fn push_environment(
        &self,
        push: PushEnvironment,
    ) -> impl Future<Output = Result<EnvironmentStatus>> + Send;
    /// Forget the environment of `repo`, in [`crate::repository`]'s form, if
    /// there is one.
    fn forget_environment(&self, repo: &str) -> impl Future<Output = Result<()>> + Send;

    fn automations(&self) -> impl Future<Output = Result<Vec<automation::Automation>>> + Send;
    fn change_automation(
        &self,
        change: automation::Change,
    ) -> impl Future<Output = Result<()>> + Send;

    /// That of a run by the project it was started for, or else by its
    /// repository. One with neither is in none.
    fn project(&self, run: &str) -> impl Future<Output = Result<Project>> + Send;
    fn save_project(
        &self,
        run: &str,
        update: project::Update,
    ) -> impl Future<Output = Result<Project>> + Send;
    /// Start a new project conversation, never promote an existing run.
    fn create_coordinator(&self, new: NewRun) -> impl Future<Output = Result<Run>> + Send;
    /// The same for `project`, which may have no repository. If the run names
    /// one, that has to be in the project in the same step.
    fn create_project_coordinator(
        &self,
        project: &str,
        new: NewRun,
    ) -> impl Future<Output = Result<Run>> + Send;
    /// Every project, the oldest first.
    fn projects(&self) -> impl Future<Output = Result<Vec<Listing>>> + Send;
    fn project_by_id(&self, id: &str) -> impl Future<Output = Result<Project>> + Send;
    fn save_project_by_id(
        &self,
        id: &str,
        update: project::Update,
    ) -> impl Future<Output = Result<Project>> + Send;
    /// Make `change`, checked with [`project::organized`]. A repository is in
    /// one project at most, and leaves it only while no run is on it.
    fn organize_project(&self, change: Organize) -> impl Future<Output = Result<Project>> + Send;
    /// Save `new`, already checked, with its prompt waiting for its agent,
    /// and start its first runner. If a run with its id exists, return that.
    fn create_run(&self, new: NewRun) -> impl Future<Output = Result<Run>> + Send;
    /// A run of the Mac to go on here, or the one it made already.
    fn move_in(&self, moved: MoveIn) -> impl Future<Output = Result<Run>> + Send;
    /// All the run saved.
    fn events(&self, run: &str) -> impl Future<Output = Result<Vec<Event>>> + Send;
    /// Start a runner for the run, unless one is there, with no turn to work
    /// on: it does the user's work on the files until it is let go.
    fn wake(&self, run: &str) -> impl Future<Output = Result<()>> + Send;
    /// End the run, which the Mac has now, if it still has `seq` events and
    /// is not at work. Done if it was so ended already.
    fn moved_out(&self, run: &str, moved: MovedOut) -> impl Future<Output = Result<()>> + Send;
    /// The files the runner's run moved here with, if it did.
    fn pack(&self, runner: &Runner) -> impl Future<Output = Result<Option<Pack>>> + Send;
    /// Forget the run, which moved here, if it never started; otherwise
    /// [`Code::Conflict`].
    fn unmove(&self, run: &str) -> impl Future<Output = Result<()>> + Send;
    /// Newest activity first.
    fn runs(&self) -> impl Future<Output = Result<Vec<Run>>> + Send;
    fn run(&self, run: &str) -> impl Future<Output = Result<Run>> + Send;
    /// Make `change`, already checked. It does not count as activity.
    fn change_run(&self, run: &str, change: ChangeRun) -> impl Future<Output = Result<Run>> + Send;
    /// Delete the run and all it saved, then stop its runner and delete its
    /// disk. Does nothing if there is no such run.
    fn delete_run(&self, run: &str) -> impl Future<Output = Result<()>> + Send;
    /// The runs now, and again whenever one changes.
    fn watch_runs(&self) -> impl Future<Output = Result<mpsc::Receiver<Vec<Run>>>> + Send;
    /// Leave `message`, already checked, for the agent. If the run is not
    /// running, it is now, with the runner that waits for it, or else a new
    /// one.
    fn send_message(&self, run: &str, message: Message) -> impl Future<Output = Result<()>> + Send;
    /// Take back a message the agent has not read, with its images, and have
    /// a running run's runner look again. None if there is no such message
    /// ([`runner_core::event::unread`]), or if it alone set the run going, so
    /// that its agent has nothing else to do ([`runner_core::event::goes_on`]).
    fn unsend(
        &self,
        run: &str,
        unsend: Unsend,
    ) -> impl Future<Output = Result<Option<Message>>> + Send;
    /// The image `id` of the run's, if there are such a run and image.
    fn image(&self, run: &str, id: &str) -> impl Future<Output = Result<Option<Picture>>> + Send;
    /// If the run [`Run::asks`] that question, leave the answer for the agent,
    /// as the user's, and set the run going as a message does. Otherwise do
    /// nothing.
    fn answer(&self, run: &str, answer: AnswerTo) -> impl Future<Output = Result<()>> + Send;
    /// Ask a running run's runner to stop. A run that is asking is set going
    /// as by a message, with its runner asked to stop from the start, to
    /// record how it ended. Any other that left commands running has its runner
    /// go, and them with it.
    fn cancel_run(&self, run: &str) -> impl Future<Output = Result<()>> + Send;
    /// Have a running run's runner cut short what its agent does, as the user
    /// wants what they wrote read now.
    fn read_now(&self, run: &str) -> impl Future<Output = Result<()>> + Send;
    /// Leave `message`, checked to have text, for a subagent of the run, and
    /// set the run going again if it is idle. [`message_to`] says what is
    /// left. The subagent is no longer stopped.
    fn message_subagent(
        &self,
        run: &str,
        message: MessageSubagent,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Have a running run's runner stop the subagent that the call `call_id`
    /// started.
    fn stop_subagent(&self, run: &str, call_id: &str) -> impl Future<Output = Result<()>> + Send;
    /// Follow a run from just after the event numbered `after`, as
    /// `service::Service::watch_run` does.
    fn watch_run(
        &self,
        run: &str,
        after: i64,
    ) -> impl Future<Output = Result<mpsc::Receiver<Update>>> + Send;

    // A runner's. Each checks, in the same step as what it does, that
    // `runner` is its run's latest and the run is running, or answers
    // `Code::Replaced`, as [`router`] does if the run was deleted. A repeated
    // save is answered before the status check. An image never changes, so
    // any runner of its run may see it, and the router asks `image` for it.

    fn load(&self, runner: &Runner) -> impl Future<Output = Result<Loaded>> + Send;
    /// The run that `runner` is in charge of.
    fn leads(&self, runner: &Runner) -> impl Future<Output = Result<Run>> + Send;
    /// The project of `run` and the candidates for looking back, before
    /// [`project::look_back`] picks those it may see. Leave out runs of a
    /// Slack other than the project's own, and return none if `run` is one.
    fn for_look_back(&self, run: &str) -> impl Future<Output = Result<(Project, Vec<Run>)>> + Send;
    /// Check the user's approval and make the change once, in the same step.
    fn project_action(
        &self,
        runner: &Runner,
        call: project::Call,
    ) -> impl Future<Output = Result<String>> + Send;
    /// Only the server reviews and performs this call. A server without a
    /// trusted reviewer (including the in-memory stand-in) defers to the user.
    fn review_project(
        &self,
        runner: &Runner,
        _after: i64,
        _call: project::Call,
    ) -> impl Future<Output = Result<Reviewed>> + Send {
        async { self.leads(runner).await.map(|_| Reviewed::unavailable()) }
    }
    /// Apply `save`, already checked, by the rule in the crate's comment.
    fn save(&self, runner: &Runner, save: Save) -> impl Future<Output = Result<Saved>> + Send;
    /// Show `live` to watchers if it follows the run's last event. It may be
    /// dropped.
    fn live(&self, runner: &Runner, live: LiveText) -> impl Future<Output = Result<()>> + Send;
    /// Keep what `runner` left running for [`Run::commands`], whether or not
    /// the run is running. If one ended and the run is done, it is running
    /// again, and `runner` is told so by [`Server::next`].
    fn left_running(
        &self,
        runner: &Runner,
        left: LeftRunning,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Return once the user has asked `runner` to stop, or has written to its
    /// run or stopped subagents of it more than `known` times, which may be
    /// never.
    fn stopped(&self, runner: &Runner, known: i64) -> impl Future<Output = Result<Stop>> + Send;
    /// Return once the run is running, which may be never, and until then
    /// keep what the user does next for `runner`. [`Code::Replaced`] if
    /// another runner is in charge, or once this one is to go. Unlike the
    /// rest, `runner` may ask this while the run is not running.
    fn next(&self, runner: &Runner) -> impl Future<Output = Result<()>> + Send;
    /// Discovery alone must not authorize a runner to use the subscription.
    fn runner_models(
        &self,
        provider: Provider,
        runner: &Runner,
    ) -> impl Future<Output = Result<Vec<ModelChoice>>> + Send;
    fn runner_token(
        &self,
        provider: Provider,
        runner: &Runner,
        rejected: Option<RejectedToken>,
    ) -> impl Future<Output = Result<AccessToken>> + Send;
    /// Make `change` for `runner`, once for each call of its run that asked
    /// for it and that the user allowed ([`crate::allowed`]), and keep it for
    /// the app.
    fn change_setup(
        &self,
        runner: &Runner,
        change: runner_core::setup::Change,
    ) -> impl Future<Output = Result<RunnerSetup>> + Send;
    /// Where `runner`'s call to the user's web server `name` goes, signed in.
    fn relay(&self, runner: &Runner, name: &str) -> impl Future<Output = Result<Relay>> + Send;

    // The user's own work on a run's files, which only its runner can reach.

    /// Have a runner of `run` do `work`, and say what came of it within
    /// [`crate::work::WORK_TIME`]. [`Code::Unavailable`] at once if no runner of the run
    /// has asked for work lately, and if none answers in time.
    fn ask_work(&self, run: &str, work: Work) -> impl Future<Output = Result<Worked>> + Send;
    /// The next work asked of `runner`'s run, waiting up to `wait` for it.
    /// Any runner of the run may ask, also while it is not running.
    fn next_work(
        &self,
        runner: &Runner,
        wait: Duration,
    ) -> impl Future<Output = Result<Option<Asked>>> + Send;
    /// Pass what came of work `runner` took on to whoever asked.
    fn did_work(&self, runner: &Runner, did: Did) -> impl Future<Output = Result<()>> + Send;
}

/// Starts and stops runners. In the cloud this is the operator, with a pod
/// for each runner and a disk for each run. The server calls it once the
/// change that needs it is saved, and in the order the changes were made for
/// each run. If a start fails, the server marks the run interrupted, with the
/// error as the reason the user sees, and the user's next message tries
/// again.
pub trait Launcher: Send + Sync + 'static {
    /// Start `runner` for `run`, as a pod whose identity tells the server
    /// which runner it is. Starting the same runner again starts no second.
    /// It works on the run's own disk, made now if there is none.
    ///
    /// If that fails with [`NoRoom`], the server lets a waiting runner go and
    /// tries again for a while.
    fn start(&self, runner: &Runner, run: &Run) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// Stop `runner` if it is still going. The server calls this before it
    /// starts the next runner of the same run.
    fn stop(&self, runner: &Runner) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// Delete the disk of the run with the id `run`, which has been unused
    /// for long and has no runner. Deleting none is fine.
    fn forget(&self, run: &str) -> impl Future<Output = anyhow::Result<()>> + Send;
}

/// Why a [`Launcher`] could not start a runner, when another one going away
/// would help.
#[derive(Debug)]
pub struct NoRoom;

impl std::fmt::Display for NoRoom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("There is no room for another runner now: the runners' quota is used up.")
    }
}

impl std::error::Error for NoRoom {}

/// What a [`Launcher`] tells the server, which is the only way the server
/// learns that a runner is gone.
pub trait Ended: Send + Sync + 'static {
    /// `runner` is gone, or could not get going, and will not come back:
    /// `why`, for the user. If it was at work on its run, the run is
    /// interrupted. If it was waiting and had not taken up what the user did
    /// since, the run gets a new runner. Otherwise, as when it had finished,
    /// nothing changes for the user, so a launcher can say it of every
    /// runner, and more than once.
    fn ended(&self, runner: &Runner, why: &str) -> impl Future<Output = Result<()>> + Send;
    /// `runner` was started, but there is no machine with room for it yet.
    /// The server lets a waiting runner go, if there is one. A launcher says
    /// it again for as long as it is so.
    fn crowded(&self, runner: &Runner) -> impl Future<Output = Result<()>> + Send;
}

/// The largest request body: a save can carry a long reply, or as many images
/// as go together.
const BODY_LIMIT: usize = 16 << 20;
/// The largest move: a run's events, images and packed files.
const MOVE_LIMIT: usize = 96 << 20;

/// Every route in [`routes`], served from `server`.
pub fn router<S: Server>(server: Arc<S>) -> Router {
    let sign_in = |provider| {
        let paths = routes::sign_in(provider);
        Router::new()
            .route(
                paths.login,
                get(login::<S>)
                    .put(push_login::<S>)
                    .delete(delete_login::<S>),
            )
            .route(paths.limits, get(limits::<S>))
            .route(
                paths.token,
                get(access_token::<S>).post(rejected_token::<S>),
            )
            .route(
                paths.runner_token,
                get(runner_token::<S>).post(rejected_runner_token::<S>),
            )
            .route(paths.runner_models, get(runner_models::<S>))
            .layer(Extension(provider))
    };
    Provider::ALL
        .into_iter()
        .fold(Router::new(), |router, p| router.merge(sign_in(p)))
        .route(routes::GITHUB_TOKEN, get(github_token::<S>))
        .route(
            routes::GITHUB,
            get(github::<S>)
                .put(push_github::<S>)
                .delete(delete_github::<S>),
        )
        .route(
            routes::SLACK,
            get(slack::<S>)
                .put(save_slack::<S>)
                .delete(delete_slack::<S>),
        )
        .route(routes::SLACK_CHECK, post(check_slack::<S>))
        .route(
            routes::SLACK_CONNECTIONS,
            get(slack_connections::<S>).post(move_slack::<S>),
        )
        .route(
            routes::PROJECT_SLACK,
            get(slack::<S>)
                .put(save_slack::<S>)
                .delete(delete_slack::<S>),
        )
        .route(routes::PROJECT_SLACK_CHECK, post(check_slack::<S>))
        .route(
            routes::AUTOMATIONS,
            get(automations::<S>).post(change_automation::<S>),
        )
        .route(routes::RUNS, get(runs::<S>).post(create_run::<S>))
        .route(routes::COORDINATORS, post(create_coordinator::<S>))
        .route(routes::PROJECT, get(project::<S>).put(save_project::<S>))
        .route(
            routes::PROJECTS,
            get(projects::<S>).post(organize_project::<S>),
        )
        .route(
            routes::PROJECT_BY_ID,
            get(project_by_id::<S>).put(save_project_by_id::<S>),
        )
        .route(
            routes::PROJECT_COORDINATORS,
            post(create_project_coordinator::<S>),
        )
        .route(routes::PROJECT_RUNS, post(create_project_run::<S>))
        .route(routes::WATCH_RUNS, get(watch_runs::<S>))
        .route(
            routes::RUN,
            get(run::<S>).patch(change_run::<S>).delete(delete_run::<S>),
        )
        .route(routes::WATCH_RUN, get(watch_run::<S>))
        .route(routes::MESSAGES, post(send_message::<S>))
        .route(routes::UNSEND, post(unsend::<S>))
        .route(routes::IMAGE, get(image::<S>))
        .route(routes::ANSWER, post(answer::<S>))
        .route(routes::CANCEL, post(cancel_run::<S>))
        .route(routes::READ_NOW, post(read_now::<S>))
        .route(routes::MESSAGE_SUBAGENT, post(message_subagent::<S>))
        .route(routes::STOP_SUBAGENT, post(stop_subagent::<S>))
        .route(routes::RUNNER, get(load::<S>))
        .route(routes::SAVE, post(save::<S>))
        .route(routes::RUNNER_IMAGE, get(runner_image::<S>))
        .route(routes::LIVE, post(live::<S>))
        .route(routes::COMMANDS, post(left_running::<S>))
        .route(routes::STOP, get(stopped::<S>))
        .route(routes::NEXT, post(next::<S>))
        .route(routes::LOOK_BACK, post(look_back::<S>))
        .route(routes::PROJECT_ACTION, post(project_action::<S>))
        .route(routes::PROJECT_REVIEW, post(review_project::<S>))
        .route(routes::SETUP, get(setup::<S>).put(push_setup::<S>))
        .route(
            routes::SETUP_CHANGES,
            get(setup_changes::<S>).delete(forget_setup_changes::<S>),
        )
        .route(
            routes::SIGN_INS,
            axum::routing::put(push_sign_in::<S>).delete(forget_sign_in::<S>),
        )
        .route(routes::RUNNER_SETUP, post(change_setup::<S>))
        .route(
            routes::ENVIRONMENTS,
            get(environments::<S>)
                .put(push_environment::<S>)
                .delete(forget_environment::<S>),
        )
        .route(routes::RUNNER_MCP, any(relay::<S>))
        .route(routes::WORK, post(ask_work::<S>))
        .route(routes::RUNNER_WORK, get(next_work::<S>))
        .route(
            routes::RUNNER_DID,
            post(did_work::<S>).layer(DefaultBodyLimit::max(MOVE_LIMIT)),
        )
        .route(
            routes::MOVED_IN,
            post(move_in::<S>).layer(DefaultBodyLimit::max(MOVE_LIMIT)),
        )
        .route(routes::MOVE_OUT, post(move_out::<S>))
        .route(routes::MOVED_OUT, post(moved_out::<S>))
        .route(routes::RUNNER_PACK, get(runner_pack::<S>))
        .route(routes::UNMOVE, post(unmove::<S>))
        .fallback(|| async { Error::new(Code::NotFound, NO_ROUTE) })
        .method_not_allowed_fallback(|| async { Error::new(Code::BadRequest, NO_METHOD) })
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(server)
}

type Shared<S> = State<Arc<S>>;

async fn login<S: Server>(
    Extension(provider): Extension<Provider>,
    State(server): Shared<S>,
    _: User,
) -> Result<Response> {
    Ok(ok(&server.login(provider).await?))
}

async fn push_login<S: Server>(
    Extension(provider): Extension<Provider>,
    State(server): Shared<S>,
    _: User,
    Json(login): Json<PushLogin>,
) -> Result<Response> {
    Ok(ok(&server.push_login(provider, login).await?))
}

async fn delete_login<S: Server>(
    Extension(provider): Extension<Provider>,
    State(server): Shared<S>,
    _: User,
) -> Result<Response> {
    server.delete_login(provider).await?;
    Ok(ok(&Empty {}))
}

async fn access_token<S: Server>(
    Extension(provider): Extension<Provider>,
    State(server): Shared<S>,
    _: User,
) -> Result<Response> {
    Ok(ok(&server.access_token(provider).await?))
}

async fn rejected_token<S: Server>(
    Extension(provider): Extension<Provider>,
    State(server): Shared<S>,
    _: User,
    Json(bad): Json<RejectedToken>,
) -> Result<Response> {
    Ok(ok(&server.access_after(provider, Some(bad)).await?))
}

async fn rejected_runner_token<S: Server>(
    Extension(provider): Extension<Provider>,
    State(server): Shared<S>,
    Own(runner): Own,
    Json(bad): Json<RejectedToken>,
) -> Result<Response> {
    Ok(ok(&server
        .runner_token(provider, &runner, Some(bad))
        .await
        .map_err(deleted)?))
}

async fn limits<S: Server>(
    State(server): Shared<S>,
    Extension(provider): Extension<Provider>,
    _: User,
) -> Result<Response> {
    Ok(ok(&server.limits(provider).await?))
}

async fn github<S: Server>(State(server): Shared<S>, _: User) -> Result<Response> {
    Ok(ok(&server.github().await?))
}

async fn github_token<S: Server>(State(server): Shared<S>, _: User) -> Result<Response> {
    let github = server.github_token().await?;
    Ok(ok(&LentGitHub { github }))
}

async fn push_github<S: Server>(
    State(server): Shared<S>,
    _: User,
    Json(github): Json<PushGitHub>,
) -> Result<Response> {
    Ok(ok(&server.push_github(github.checked()?).await?))
}

async fn delete_github<S: Server>(State(server): Shared<S>, _: User) -> Result<Response> {
    server.delete_github().await?;
    Ok(ok(&Empty {}))
}

async fn slack<S: Server>(
    State(server): Shared<S>,
    _: User,
    InProject(project): InProject,
) -> Result<Response> {
    Ok(ok(&server.slack(project.as_deref()).await?))
}

async fn check_slack<S: Server>(
    State(server): Shared<S>,
    _: User,
    InProject(project): InProject,
    Json(probe): Json<slack::Probe>,
) -> Result<Response> {
    Ok(ok(&server.check_slack(project.as_deref(), probe).await?))
}

async fn save_slack<S: Server>(
    State(server): Shared<S>,
    _: User,
    InProject(project): InProject,
    Json(update): Json<slack::Update>,
) -> Result<Response> {
    Ok(ok(&server.save_slack(project.as_deref(), update).await?))
}

async fn delete_slack<S: Server>(
    State(server): Shared<S>,
    _: User,
    InProject(project): InProject,
    Version(version): Version,
) -> Result<Response> {
    Ok(ok(&server
        .delete_slack(project.as_deref(), version)
        .await?))
}

async fn slack_connections<S: Server>(State(server): Shared<S>, _: User) -> Result<Response> {
    Ok(ok(&server.slack_connections().await?))
}

async fn move_slack<S: Server>(
    State(server): Shared<S>,
    _: User,
    Json(change): Json<slack::Move>,
) -> Result<Response> {
    Ok(ok(&server.move_slack(change).await?))
}

async fn automations<S: Server>(State(server): Shared<S>, _: User) -> Result<Response> {
    Ok(ok(&server.automations().await?))
}

async fn change_automation<S: Server>(
    State(server): Shared<S>,
    _: User,
    Json(change): Json<automation::Change>,
) -> Result<Response> {
    server.change_automation(change.checked_cloud()?).await?;
    Ok(ok(&Empty {}))
}

async fn runs<S: Server>(State(server): Shared<S>, _: User) -> Result<Response> {
    Ok(ok(&server.runs().await?))
}

async fn project<S: Server>(
    State(server): Shared<S>,
    _: User,
    RunId(run): RunId,
) -> Result<Response> {
    Ok(ok(&server.project(&run).await?))
}

async fn save_project<S: Server>(
    State(server): Shared<S>,
    _: User,
    RunId(run): RunId,
    Json(update): Json<project::Update>,
) -> Result<Response> {
    Ok(ok(&server.save_project(&run, update).await?))
}

async fn create_coordinator<S: Server>(
    State(server): Shared<S>,
    _: User,
    Json(new): Json<NewRun>,
) -> Result<Response> {
    Ok(ok(&server.create_coordinator(new.checked()?).await?))
}

async fn create_project_coordinator<S: Server>(
    State(server): Shared<S>,
    _: User,
    ProjectId(id): ProjectId,
    Json(new): Json<NewRun>,
) -> Result<Response> {
    let new = new.checked()?;
    Ok(ok(&server.create_project_coordinator(&id, new).await?))
}

async fn projects<S: Server>(State(server): Shared<S>, _: User) -> Result<Response> {
    Ok(ok(&server.projects().await?))
}

async fn organize_project<S: Server>(
    State(server): Shared<S>,
    _: User,
    Json(change): Json<Organize>,
) -> Result<Response> {
    Ok(ok(&server.organize_project(change).await?))
}

async fn project_by_id<S: Server>(
    State(server): Shared<S>,
    _: User,
    ProjectId(id): ProjectId,
) -> Result<Response> {
    Ok(ok(&server.project_by_id(&id).await?))
}

async fn save_project_by_id<S: Server>(
    State(server): Shared<S>,
    _: User,
    ProjectId(id): ProjectId,
    Json(update): Json<project::Update>,
) -> Result<Response> {
    Ok(ok(&server.save_project_by_id(&id, update).await?))
}

async fn create_run<S: Server>(
    State(server): Shared<S>,
    _: User,
    Json(new): Json<NewRun>,
) -> Result<Response> {
    Ok(ok(&server.create_run(new.checked()?).await?))
}

async fn create_project_run<S: Server>(
    State(server): Shared<S>,
    _: User,
    ProjectId(id): ProjectId,
    Json(mut new): Json<NewRun>,
) -> Result<Response> {
    new.project = Some(id);
    Ok(ok(&server.create_run(new.checked()?).await?))
}

async fn watch_runs<S: Server>(State(server): Shared<S>, _: User) -> Result<Response> {
    Ok(lines(server.watch_runs().await?))
}

async fn run<S: Server>(State(server): Shared<S>, _: User, RunId(run): RunId) -> Result<Response> {
    Ok(ok(&server.run(&run).await?))
}

async fn change_run<S: Server>(
    State(server): Shared<S>,
    _: User,
    RunId(run): RunId,
    Json(change): Json<ChangeRun>,
) -> Result<Response> {
    Ok(ok(&server.change_run(&run, change.checked()?).await?))
}

async fn delete_run<S: Server>(
    State(server): Shared<S>,
    _: User,
    RunId(run): RunId,
) -> Result<Response> {
    server.delete_run(&run).await?;
    Ok(ok(&Empty {}))
}

async fn watch_run<S: Server>(
    State(server): Shared<S>,
    _: User,
    RunId(run): RunId,
    After(after): After,
) -> Result<Response> {
    Ok(lines(server.watch_run(&run, after).await?))
}

async fn send_message<S: Server>(
    State(server): Shared<S>,
    _: User,
    RunId(run): RunId,
    Json(message): Json<Message>,
) -> Result<Response> {
    server.send_message(&run, checked(message)?).await?;
    Ok(ok(&Empty {}))
}

async fn unsend<S: Server>(
    State(server): Shared<S>,
    _: User,
    RunId(run): RunId,
    Json(unsend): Json<Unsend>,
) -> Result<Response> {
    Ok(ok(&server.unsend(&run, unsend).await?))
}

async fn image<S: Server>(
    State(server): Shared<S>,
    _: User,
    RunId(run): RunId,
    ImageId(image): ImageId,
) -> Result<Response> {
    Ok(ok(&server.image(&run, &image).await?))
}

async fn answer<S: Server>(
    State(server): Shared<S>,
    _: User,
    RunId(run): RunId,
    Json(answer): Json<AnswerTo>,
) -> Result<Response> {
    server.answer(&run, answer).await?;
    Ok(ok(&Empty {}))
}

async fn cancel_run<S: Server>(
    State(server): Shared<S>,
    _: User,
    RunId(run): RunId,
) -> Result<Response> {
    server.cancel_run(&run).await?;
    Ok(ok(&Empty {}))
}

async fn read_now<S: Server>(
    State(server): Shared<S>,
    _: User,
    RunId(run): RunId,
) -> Result<Response> {
    server.read_now(&run).await?;
    Ok(ok(&Empty {}))
}

async fn message_subagent<S: Server>(
    State(server): Shared<S>,
    _: User,
    RunId(run): RunId,
    Json(message): Json<MessageSubagent>,
) -> Result<Response> {
    server.message_subagent(&run, message).await?;
    Ok(ok(&Empty {}))
}

async fn stop_subagent<S: Server>(
    State(server): Shared<S>,
    _: User,
    RunId(run): RunId,
    Json(StopSubagent { call_id }): Json<StopSubagent>,
) -> Result<Response> {
    server.stop_subagent(&run, &call_id).await?;
    Ok(ok(&Empty {}))
}

/// Old pods ignore new fields. A regular run can never become a coordinator,
/// so this check need not hold the lock through the load or save.
async fn check_pod(server: &impl Server, run: &str, uri: &axum::http::Uri) -> Result<()> {
    if uri.query() == Some(routes::PROJECT_SUPPORT) {
        return Ok(());
    }
    if server.run(run).await.map_err(deleted)?.coordinator {
        return Err(Error::new(
            Code::Conflict,
            "Update the cloud runner to use the project conversation.",
        ));
    }
    Ok(())
}

async fn load<S: Server>(
    State(server): Shared<S>,
    Own(runner): Own,
    uri: axum::http::Uri,
) -> Result<Response> {
    check_pod(server.as_ref(), &runner.run, &uri).await?;
    Ok(ok(&server.load(&runner).await.map_err(deleted)?))
}

async fn project_action<S: Server>(
    State(server): Shared<S>,
    Own(runner): Own,
    Json(call): Json<project::Call>,
) -> Result<Response> {
    Ok(ok(&server
        .project_action(&runner, call)
        .await
        .map_err(deleted)?))
}

async fn review_project<S: Server>(
    State(server): Shared<S>,
    Own(runner): Own,
    uri: axum::http::Uri,
    Json(project::Review { after, call }): Json<project::Review>,
) -> Result<Response> {
    let reviewed = server
        .review_project(&runner, after, call)
        .await
        .map_err(deleted)?;
    if uri.query() != Some(routes::REVIEW_REASON) && matches!(reviewed, Reviewed::Ask { .. }) {
        return Ok(ok(&Vec::<Event>::new()));
    }
    Ok(ok(&reviewed))
}

async fn save<S: Server>(
    State(server): Shared<S>,
    Own(runner): Own,
    uri: axum::http::Uri,
    Json(save): Json<Save>,
) -> Result<Response> {
    check_pod(server.as_ref(), &runner.run, &uri).await?;
    save.change.check()?;
    let saved: Saved = server.save(&runner, save).await.map_err(deleted)?;
    Ok(ok(&saved))
}

async fn runner_image<S: Server>(
    State(server): Shared<S>,
    Own(runner): Own,
    ImageId(image): ImageId,
) -> Result<Response> {
    Ok(ok(&server.image(&runner.run, &image).await?))
}

async fn live<S: Server>(
    State(server): Shared<S>,
    Own(runner): Own,
    Json(live): Json<LiveText>,
) -> Result<Response> {
    server.live(&runner, live).await.map_err(deleted)?;
    Ok(ok(&Empty {}))
}

async fn left_running<S: Server>(
    State(server): Shared<S>,
    Own(runner): Own,
    Json(left): Json<LeftRunning>,
) -> Result<Response> {
    let left = server.left_running(&runner, left).await;
    left.map_err(deleted)?;
    Ok(ok(&Empty {}))
}

async fn stopped<S: Server>(
    State(server): Shared<S>,
    Own(runner): Own,
    Known(known): Known,
) -> Result<Response> {
    let stop = match tokio::time::timeout(STOP_POLL, server.stopped(&runner, known)).await {
        Ok(stopped) => stopped.map_err(deleted)?,
        Err(_) => Stop::default(),
    };
    Ok(ok(&stop))
}

async fn next<S: Server>(State(server): Shared<S>, Own(runner): Own) -> Result<Response> {
    let work = match tokio::time::timeout(STOP_POLL, server.next(&runner)).await {
        Ok(next) => next.map(|()| true).map_err(deleted)?,
        Err(_) => false,
    };
    Ok(ok(&NextWork { work }))
}

/// Look back for the runner's agent in the other runs on its repository or,
/// for the project's conversation, on every repository of the project.
async fn look_back<S: Server>(
    State(server): Shared<S>,
    Own(runner): Own,
    Json(look): Json<Look>,
) -> Result<Response> {
    let own = server.leads(&runner).await.map_err(deleted)?;
    let (project, runs) = server.for_look_back(&own.id).await?;
    let others: Vec<About> = runs
        .into_iter()
        .filter_map(|run| {
            Some(About {
                title: project::look_back(&own, &project, &run)?,
                id: run.id,
                status: if run.asks.is_some() || run.status == Status::Asking {
                    "needs the user’s answer".into()
                } else {
                    format!("{:?}", run.status).to_lowercase()
                },
                updated_at: run.updated_at,
            })
        })
        .collect();
    let load = |id: String| {
        let server = server.clone();
        async move { server.events(&id).await }
    };
    let text = past::find(&look, &others, load).await?;
    Ok(ok(&LookedBack { text }))
}

async fn runner_models<S: Server>(
    Extension(provider): Extension<Provider>,
    State(server): Shared<S>,
    Own(runner): Own,
) -> Result<Response> {
    Ok(ok(&server
        .runner_models(provider, &runner)
        .await
        .map_err(deleted)?))
}

async fn runner_token<S: Server>(
    Extension(provider): Extension<Provider>,
    State(server): Shared<S>,
    Own(runner): Own,
) -> Result<Response> {
    Ok(ok(&server
        .runner_token(provider, &runner, None)
        .await
        .map_err(deleted)?))
}

async fn setup<S: Server>(State(server): Shared<S>, _: User) -> Result<Response> {
    Ok(ok(&server.setup().await?))
}

async fn push_setup<S: Server>(
    State(server): Shared<S>,
    _: User,
    Json(push): Json<PushSetup>,
) -> Result<Response> {
    let push = PushSetup {
        setup: push.setup.checked()?,
        ..push
    };
    Ok(ok(&server.push_setup(push).await?))
}

async fn setup_changes<S: Server>(State(server): Shared<S>, _: User) -> Result<Response> {
    Ok(ok(&server.setup_changes().await?))
}

async fn forget_setup_changes<S: Server>(
    State(server): Shared<S>,
    _: User,
    Through(through): Through,
) -> Result<Response> {
    server.forget_setup_changes(through).await?;
    Ok(ok(&Empty {}))
}

async fn push_sign_in<S: Server>(
    State(server): Shared<S>,
    _: User,
    Json(sign_in): Json<PushSignIn>,
) -> Result<Response> {
    Ok(ok(&server.push_sign_in(sign_in).await?))
}

async fn forget_sign_in<S: Server>(
    State(server): Shared<S>,
    _: User,
    Json(ForgetSignIn { url }): Json<ForgetSignIn>,
) -> Result<Response> {
    Ok(ok(&server.forget_sign_in(&url).await?))
}

async fn environments<S: Server>(State(server): Shared<S>, _: User) -> Result<Response> {
    Ok(ok(&server.environments().await?))
}

async fn push_environment<S: Server>(
    State(server): Shared<S>,
    _: User,
    Json(push): Json<PushEnvironment>,
) -> Result<Response> {
    Ok(ok(&server.push_environment(push.checked()?).await?))
}

async fn forget_environment<S: Server>(
    State(server): Shared<S>,
    _: User,
    Json(ForgetEnvironment { repo }): Json<ForgetEnvironment>,
) -> Result<Response> {
    server.forget_environment(&crate::repository(&repo)).await?;
    Ok(ok(&Empty {}))
}

async fn change_setup<S: Server>(
    State(server): Shared<S>,
    Own(runner): Own,
    Json(MakeChange { change }): Json<MakeChange>,
) -> Result<Response> {
    let changed = server.change_setup(&runner, change).await;
    Ok(ok(&changed.map_err(deleted)?))
}

async fn relay<S: Server>(
    State(server): Shared<S>,
    Own(runner): Own,
    ServerName(name): ServerName,
    request: Request,
) -> Result<Response> {
    let relay = server.relay(&runner, &name).await.map_err(deleted)?;
    Ok(setup::pass(relay, request).await)
}

async fn ask_work<S: Server>(
    State(server): Shared<S>,
    _: User,
    RunId(run): RunId,
    Json(work): Json<Work>,
) -> Result<Response> {
    Ok(ok(&server.ask_work(&run, work).await?))
}

async fn move_in<S: Server>(
    State(server): Shared<S>,
    _: User,
    Json(moved): Json<MoveIn>,
) -> Result<Response> {
    Ok(ok(&server.move_in(moved.checked()?).await?))
}

/// Have the run's runner pack its files, starting one if none is there.
async fn move_out<S: Server>(
    State(server): Shared<S>,
    _: User,
    RunId(run): RunId,
) -> Result<Response> {
    let at_work = || {
        Error::new(
            Code::Conflict,
            "The run is at work in the cloud. Wait until it is done, or stop it first.",
        )
    };
    let found = server.run(&run).await?;
    found.check_move_out()?;
    match found.status {
        Status::Running => return Err(at_work()),
        Status::Asking => return Err(Error::new(Code::Conflict, ANSWER_FIRST)),
        _ => {}
    }
    let events = server.events(&run).await?;
    if moved_away(&events, Place::Cloud) {
        return Err(gone_from(Place::Cloud));
    }
    let until = tokio::time::Instant::now() + WAKE_TIME;
    let mut woken = false;
    let pack = loop {
        match server.ask_work(&run, Work::Pack).await {
            Ok(Worked::Packed { pack }) => break pack,
            Ok(Worked::Failed { why }) => return Err(Error::new(Code::BadRequest, why)),
            Ok(_) => return Err(Error::internal("the runner answered with something else")),
            Err(error)
                if error.code == Code::Unavailable && tokio::time::Instant::now() < until =>
            {
                if !woken {
                    server.wake(&run).await?;
                    woken = true;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Err(error) => return Err(error),
        }
    };
    // What it saved while packing is not in the pack.
    let events_now = server.events(&run).await?;
    if events_now.len() != events.len() || server.run(&run).await?.status == Status::Running {
        return Err(at_work());
    }
    Ok(ok(&MoveOut {
        run: server.run(&run).await?,
        events,
        pack,
    }))
}

async fn moved_out<S: Server>(
    State(server): Shared<S>,
    _: User,
    RunId(run): RunId,
    Json(moved): Json<MovedOut>,
) -> Result<Response> {
    server.moved_out(&run, moved).await?;
    Ok(ok(&Empty {}))
}

async fn unmove<S: Server>(
    State(server): Shared<S>,
    _: User,
    RunId(run): RunId,
) -> Result<Response> {
    server.unmove(&run).await?;
    Ok(ok(&Empty {}))
}

async fn runner_pack<S: Server>(State(server): Shared<S>, Own(runner): Own) -> Result<Response> {
    let pack = server.pack(&runner).await.map_err(deleted)?;
    Ok(ok(&Packed { pack }))
}

async fn next_work<S: Server>(State(server): Shared<S>, Own(runner): Own) -> Result<Response> {
    let asked = server
        .next_work(&runner, STOP_POLL)
        .await
        .map_err(deleted)?;
    Ok(ok(&NextAsked { asked }))
}

async fn did_work<S: Server>(
    State(server): Shared<S>,
    Own(runner): Own,
    Json(did): Json<Did>,
) -> Result<Response> {
    server.did_work(&runner, did).await.map_err(deleted)?;
    Ok(ok(&Empty {}))
}

/// What a runner hears about its own run: that the run is gone means that it
/// is to go too.
fn deleted(error: Error) -> Error {
    match error.code {
        Code::NotFound => Error::replaced(),
        _ => error,
    }
}

pub fn json(status: StatusCode, value: &impl Serialize) -> Response {
    let body = serde_json::to_vec(value).expect("replies are plain data");
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    let json = header::HeaderValue::from_static("application/json");
    response.headers_mut().insert(header::CONTENT_TYPE, json);
    response
}

fn ok(value: &impl Serialize) -> Response {
    json(StatusCode::OK, value)
}

/// One JSON value per line as `receiver` gives them, and a blank line after
/// each [`HEARTBEAT`] without one.
pub fn lines<T: Serialize + Send + 'static>(receiver: mpsc::Receiver<T>) -> Response {
    let frames = stream::unfold(receiver, |mut receiver| async move {
        let frame = match tokio::time::timeout(HEARTBEAT, receiver.recv()).await {
            Ok(Some(item)) => {
                let mut line = serde_json::to_vec(&item).expect("updates are plain data");
                line.push(b'\n');
                Bytes::from(line)
            }
            Ok(None) => return None,
            Err(_) => Bytes::from_static(b"\n"),
        };
        Some((Ok::<_, Infallible>(frame), receiver))
    });
    let mut response = Response::new(Body::from_stream(frames));
    let headers = response.headers_mut();
    let value = header::HeaderValue::from_static;
    headers.insert(header::CONTENT_TYPE, value(LINES));
    headers.insert(header::CACHE_CONTROL, value("no-cache"));
    // Or nginx, as in front of a cluster, holds each line back.
    headers.insert("x-accel-buffering", value("no"));
    response
}

pub(crate) const LINES: &str = "application/x-ndjson";

/// The app, which sent the install token.
struct User;

impl<S: Server> FromRequestParts<Arc<S>> for User {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, server: &Arc<S>) -> Result<Self> {
        match caller(parts, server.as_ref()).await? {
            Caller::User => Ok(Self),
            Caller::Runner(_) => Err(Error::new(Code::Forbidden, "This route is for the app.")),
        }
    }
}

/// A runner, asking about its own run.
struct Own(Runner);

impl<S: Server> FromRequestParts<Arc<S>> for Own {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, server: &Arc<S>) -> Result<Self> {
        let Caller::Runner(runner) = caller(parts, server.as_ref()).await? else {
            return Err(Error::new(Code::Forbidden, "This route is for runners."));
        };
        let RunId(run) = RunId::from_request_parts(parts, server).await?;
        if run != runner.run {
            let message = "A runner may only reach its own run.";
            return Err(Error::new(Code::Forbidden, message));
        }
        Ok(Self(runner))
    }
}

async fn caller(parts: &Parts, server: &impl Server) -> Result<Caller> {
    let token = parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or_else(|| Error::new(Code::Unauthorized, "The request has no token."))?;
    server.caller(token).await
}

struct RunId(String);

impl<S: Send + Sync> FromRequestParts<S> for RunId {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self> {
        named(parts, state, "run").await.map(Self)
    }
}

struct ProjectId(String);

impl<S: Send + Sync> FromRequestParts<S> for ProjectId {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self> {
        named(parts, state, "project").await.map(Self)
    }
}

/// The project of a route that is also there without one.
struct InProject(Option<String>);

impl<S: Send + Sync> FromRequestParts<S> for InProject {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self> {
        // An id it can't read must not pass for none.
        let found = Path::<HashMap<String, String>>::from_request_parts(parts, state).await;
        let Path(mut found) = found.map_err(|_| unnamed("project"))?;
        Ok(Self(found.remove("project")))
    }
}

struct ServerName(String);

impl<S: Send + Sync> FromRequestParts<S> for ServerName {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self> {
        named(parts, state, "server").await.map(Self)
    }
}

/// The Slack settings to delete must be named by version, even at version zero.
struct Version(i64);

impl<S: Send + Sync> FromRequestParts<S> for Version {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self> {
        number(parts, "version")?
            .map(Self)
            .ok_or_else(|| Error::new(Code::BadRequest, "Give the version of the Slack settings."))
    }
}

/// The change number in `?through=`.
struct Through(i64);

impl<S: Send + Sync> FromRequestParts<S> for Through {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self> {
        let query = parts.uri.query().unwrap_or_default();
        let through = query
            .split('&')
            .find_map(|pair| pair.strip_prefix("through="));
        through
            .and_then(|through| through.parse().ok())
            .map(Self)
            .ok_or_else(|| Error::new(Code::BadRequest, "`through` has to be a change number."))
    }
}

struct ImageId(String);

impl<S: Send + Sync> FromRequestParts<S> for ImageId {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self> {
        named(parts, state, "image").await.map(Self)
    }
}

/// The part of the route called `name`.
async fn named(parts: &mut Parts, state: &(impl Send + Sync), name: &str) -> Result<String> {
    let found = Path::<HashMap<String, String>>::from_request_parts(parts, state).await;
    let found = found.ok().and_then(|Path(mut parts)| parts.remove(name));
    found.ok_or_else(|| unnamed(name))
}

fn unnamed(name: &str) -> Error {
    Error::new(
        Code::BadRequest,
        format!("The route needs the {name}'s id."),
    )
}

/// The event number in `?after=`, or 0.
struct After(i64);

impl<S: Send + Sync> FromRequestParts<S> for After {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self> {
        let after = number(parts, "after")?;
        Ok(Self(after.unwrap_or(0)))
    }
}

/// How many [`Stop::changes`] a runner knows of, in `?changes=`. One from
/// before there were any does not say, and is never told of them.
struct Known(i64);

impl<S: Send + Sync> FromRequestParts<S> for Known {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self> {
        let known = number(parts, "changes")?;
        Ok(Self(known.unwrap_or(i64::MAX)))
    }
}

/// The number `name` of the request's query, if it is there.
fn number<N: FromStr>(parts: &Parts, name: &str) -> Result<Option<N>> {
    let query = parts.uri.query().unwrap_or_default();
    let mut pairs = query.split('&').filter_map(|pair| pair.split_once('='));
    let Some((_, value)) = pairs.find(|(key, _)| *key == name) else {
        return Ok(None);
    };
    let wrong = |_| Error::new(Code::BadRequest, format!("`{name}` has to be a number."));
    value.parse().map(Some).map_err(wrong)
}

/// A JSON body. Saying what is wrong with one never repeats what it holds,
/// which may be a token.
pub struct Json<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for Json<T> {
    type Rejection = Error;

    async fn from_request(request: Request, state: &S) -> Result<Self> {
        let body = Bytes::from_request(request, state)
            .await
            .map_err(|_| Error::new(Code::BadRequest, "The request body could not be read."))?;
        serde_json::from_slice(&body).map(Self).map_err(|error| {
            let (line, column) = (error.line(), error.column());
            let message = format!("{NO_FORM}, at line {line} column {column}.");
            Error::new(Code::BadRequest, message)
        })
    }
}
