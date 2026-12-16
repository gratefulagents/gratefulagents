use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, FromRequest, FromRequestParts, Path, Request, State};
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post, put};
use futures_util::stream;
use runner_core::mode::Mode;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::mpsc;

use crate::{
    AccessToken, AnswerTo, Code, Empty, Error, HEARTBEAT, LiveText, Loaded, LoginStatus, Message,
    NewRun, PushLogin, Result, Run, RunMode, Runner, STOP_POLL, Save, Saved, Stop, Update, routes,
};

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

    fn login(&self) -> impl Future<Output = Result<LoginStatus>> + Send;
    /// Keep `login`, replacing any other.
    fn push_login(&self, login: PushLogin) -> impl Future<Output = Result<LoginStatus>> + Send;
    /// Revoke the sign-in and forget it. Does nothing if there is none.
    fn delete_login(&self) -> impl Future<Output = Result<()>> + Send;
    /// An access token that works for at least another minute, refreshed
    /// first if need be, or [`Code::SignedOut`].
    fn access_token(&self) -> impl Future<Output = Result<AccessToken>> + Send;

    /// Save `new`, already checked, with its prompt waiting for its agent,
    /// and start its first runner. If a run with its id exists, return that.
    fn create_run(&self, new: NewRun) -> impl Future<Output = Result<Run>> + Send;
    /// Newest activity first.
    fn runs(&self) -> impl Future<Output = Result<Vec<Run>>> + Send;
    fn run(&self, run: &str) -> impl Future<Output = Result<Run>> + Send;
    /// The runs now, and again whenever one changes.
    fn watch_runs(&self) -> impl Future<Output = Result<mpsc::Receiver<Vec<Run>>>> + Send;
    /// Leave `text` for the agent. If the run is not running, it is now, with
    /// a new runner.
    fn send_message(&self, run: &str, text: &str) -> impl Future<Output = Result<()>> + Send;
    /// If the run is asking that question, leave the answer for the agent, as
    /// the user's, and start a new runner. Otherwise do nothing.
    fn answer(&self, run: &str, answer: AnswerTo) -> impl Future<Output = Result<()>> + Send;
    /// Ask a running run's runner to stop. A run that is asking gets a new
    /// runner that is asked to stop from the start, to record how it ended.
    fn cancel_run(&self, run: &str) -> impl Future<Output = Result<()>> + Send;
    /// Change the run's mode. Its runner reads it before its next action.
    fn set_mode(&self, run: &str, mode: Mode) -> impl Future<Output = Result<()>> + Send;
    /// Follow a run from just after the event numbered `after`, as
    /// `service::Service::watch_run` does.
    fn watch_run(
        &self,
        run: &str,
        after: i64,
    ) -> impl Future<Output = Result<mpsc::Receiver<Update>>> + Send;

    // A runner's. Each checks, in the same step as what it does, that
    // `runner` is its run's latest and the run is running, or answers
    // `Code::Replaced`. A repeated save is answered before the status check.

    fn load(&self, runner: &Runner) -> impl Future<Output = Result<Loaded>> + Send;
    /// Apply `save`, already checked, by the rule in the crate's comment.
    fn save(&self, runner: &Runner, save: Save) -> impl Future<Output = Result<Saved>> + Send;
    /// Show `live` to watchers if it follows the run's last event. It may be
    /// dropped.
    fn live(&self, runner: &Runner, live: LiveText) -> impl Future<Output = Result<()>> + Send;
    /// Return once the user has asked `runner` to stop, which may be never.
    fn stopped(&self, runner: &Runner) -> impl Future<Output = Result<()>> + Send;
    fn runner_token(&self, runner: &Runner) -> impl Future<Output = Result<AccessToken>> + Send;
    /// The run's mode now. Never a guess: it limits what the agent does.
    fn mode(&self, runner: &Runner) -> impl Future<Output = Result<Mode>> + Send;
}

/// Starts and stops runners. In the cloud this is the operator, with a pod
/// for each runner. The server calls it once the change that needs it is
/// saved, and in the order the changes were made for each run. If a start
/// fails, the server marks the run interrupted, with the error as the reason
/// the user sees, and the user's next message tries again.
pub trait Launcher: Send + Sync + 'static {
    /// Start `runner` for `run`, as a pod whose identity tells the server
    /// which runner it is. Starting the same runner again starts no second.
    fn start(&self, runner: &Runner, run: &Run) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// Stop `runner` if it is still going. The server calls this before it
    /// starts the next runner of the same run.
    fn stop(&self, runner: &Runner) -> impl Future<Output = anyhow::Result<()>> + Send;
}

/// What a [`Launcher`] tells the server, which is the only way the server
/// learns that a runner is gone.
pub trait Ended: Send + Sync + 'static {
    /// `runner` is gone, or could not get going, and will not come back:
    /// `why`, for the user. If it is still in charge of a running run, the run
    /// is interrupted. Otherwise, as when it had finished, this does nothing,
    /// so a launcher can say it of every runner, and more than once.
    fn ended(&self, runner: &Runner, why: &str) -> impl Future<Output = Result<()>> + Send;
}

/// The largest request body: a save can carry a long reply.
const BODY_LIMIT: usize = 16 << 20;

/// Every route in [`routes`], served from `server`.
pub fn router<S: Server>(server: Arc<S>) -> Router {
    Router::new()
        .route(
            routes::LOGIN,
            get(login::<S>)
                .put(push_login::<S>)
                .delete(delete_login::<S>),
        )
        .route(routes::LOGIN_TOKEN, get(access_token::<S>))
        .route(routes::RUNS, get(runs::<S>).post(create_run::<S>))
        .route(routes::WATCH_RUNS, get(watch_runs::<S>))
        .route(routes::RUN, get(run::<S>))
        .route(routes::WATCH_RUN, get(watch_run::<S>))
        .route(routes::MESSAGES, post(send_message::<S>))
        .route(routes::ANSWER, post(answer::<S>))
        .route(routes::CANCEL, post(cancel_run::<S>))
        .route(routes::MODE, put(set_mode::<S>))
        .route(routes::RUNNER, get(load::<S>))
        .route(routes::SAVE, post(save::<S>))
        .route(routes::LIVE, post(live::<S>))
        .route(routes::STOP, get(stopped::<S>))
        .route(routes::RUNNER_TOKEN, get(runner_token::<S>))
        .route(routes::RUNNER_MODE, get(mode::<S>))
        .fallback(|| async { Error::new(Code::NotFound, "There is no such route.") })
        .method_not_allowed_fallback(|| async {
            Error::new(Code::BadRequest, "That route does not take this method.")
        })
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(server)
}

type Shared<S> = State<Arc<S>>;

async fn login<S: Server>(State(server): Shared<S>, _: User) -> Result<Response> {
    Ok(ok(&server.login().await?))
}

async fn push_login<S: Server>(
    State(server): Shared<S>,
    _: User,
    Json(login): Json<PushLogin>,
) -> Result<Response> {
    Ok(ok(&server.push_login(login).await?))
}

async fn delete_login<S: Server>(State(server): Shared<S>, _: User) -> Result<Response> {
    server.delete_login().await?;
    Ok(ok(&Empty {}))
}

async fn access_token<S: Server>(State(server): Shared<S>, _: User) -> Result<Response> {
    Ok(ok(&server.access_token().await?))
}

async fn runs<S: Server>(State(server): Shared<S>, _: User) -> Result<Response> {
    Ok(ok(&server.runs().await?))
}

async fn create_run<S: Server>(
    State(server): Shared<S>,
    _: User,
    Json(new): Json<NewRun>,
) -> Result<Response> {
    Ok(ok(&server.create_run(new.checked()?).await?))
}

async fn watch_runs<S: Server>(State(server): Shared<S>, _: User) -> Result<Response> {
    Ok(lines(server.watch_runs().await?))
}

async fn run<S: Server>(State(server): Shared<S>, _: User, RunId(run): RunId) -> Result<Response> {
    Ok(ok(&server.run(&run).await?))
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
    server.send_message(&run, message.checked()?).await?;
    Ok(ok(&Empty {}))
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

async fn set_mode<S: Server>(
    State(server): Shared<S>,
    _: User,
    RunId(run): RunId,
    Json(RunMode { mode }): Json<RunMode>,
) -> Result<Response> {
    server.set_mode(&run, mode).await?;
    Ok(ok(&Empty {}))
}

async fn load<S: Server>(State(server): Shared<S>, Own(runner): Own) -> Result<Response> {
    Ok(ok(&server.load(&runner).await?))
}

async fn save<S: Server>(
    State(server): Shared<S>,
    Own(runner): Own,
    Json(save): Json<Save>,
) -> Result<Response> {
    save.change.check()?;
    let saved: Saved = server.save(&runner, save).await?;
    Ok(ok(&saved))
}

async fn live<S: Server>(
    State(server): Shared<S>,
    Own(runner): Own,
    Json(live): Json<LiveText>,
) -> Result<Response> {
    server.live(&runner, live).await?;
    Ok(ok(&Empty {}))
}

async fn stopped<S: Server>(State(server): Shared<S>, Own(runner): Own) -> Result<Response> {
    let stop = match tokio::time::timeout(STOP_POLL, server.stopped(&runner)).await {
        Ok(stopped) => stopped.map(|()| true)?,
        Err(_) => false,
    };
    Ok(ok(&Stop { stop }))
}

async fn runner_token<S: Server>(State(server): Shared<S>, Own(runner): Own) -> Result<Response> {
    Ok(ok(&server.runner_token(&runner).await?))
}

async fn mode<S: Server>(State(server): Shared<S>, Own(runner): Own) -> Result<Response> {
    let mode = server.mode(&runner).await?;
    Ok(ok(&RunMode { mode }))
}

pub(crate) fn json(status: StatusCode, value: &impl Serialize) -> Response {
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
fn lines<T: Serialize + Send + 'static>(receiver: mpsc::Receiver<T>) -> Response {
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
        let Path(run) = Path::<String>::from_request_parts(parts, state)
            .await
            .map_err(|_| Error::new(Code::BadRequest, "The route needs a run's id."))?;
        Ok(Self(run))
    }
}

/// The event number in `?after=`, or 0.
struct After(i64);

impl<S: Send + Sync> FromRequestParts<S> for After {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self> {
        let query = parts.uri.query().unwrap_or_default();
        match query
            .split('&')
            .find_map(|pair| pair.strip_prefix("after="))
        {
            None => Ok(Self(0)),
            Some(after) => after
                .parse()
                .map(Self)
                .map_err(|_| Error::new(Code::BadRequest, "`after` has to be an event number.")),
        }
    }
}

/// A JSON body. Saying what is wrong with one never repeats what it holds,
/// which may be a token.
struct Json<T>(T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for Json<T> {
    type Rejection = Error;

    async fn from_request(request: Request, state: &S) -> Result<Self> {
        let body = Bytes::from_request(request, state)
            .await
            .map_err(|_| Error::new(Code::BadRequest, "The request body could not be read."))?;
        serde_json::from_slice(&body).map(Self).map_err(|error| {
            let message = format!(
                "The request is not in the expected form, at line {} column {}.",
                error.line(),
                error.column()
            );
            Error::new(Code::BadRequest, message)
        })
    }
}
