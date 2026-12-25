//! The phone's routes, over any [`Place`].

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use api::{Code, Error, Json, Result, Status, lines};
use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, FromRequestParts, Path, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use runner_core::Provider;
use runner_core::model::{ModelChoice, level_name};
use runner_core::page::{POLICY, cut_off};
use runner_core::tools::visible;
use runner_core::words::quoted;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::push::Notification;
use crate::rows::{opened, page_of};
use crate::{
    Change, Conversation, Folder, Models, NewRun, Place, Run, Subscription, digest, not_paired,
    page, secret,
};

/// The cookie with a phone's sign-in. Browsers keep one of such a name only
/// for the very address that set it, over HTTPS.
const COOKIE: &str = "__Host-phone";
/// How long one is kept unless the phone is used: as long as browsers allow.
const KEPT: Duration = Duration::from_secs(400 * 24 * 60 * 60);
/// How often a run that changes all the time is sent again.
const EVERY: Duration = Duration::from_millis(120);
/// How many runs are listed.
const RUNS: usize = 100;
/// More than anyone writes on a phone.
const LONGEST: usize = 1 << 20;

/// The page and its routes, for the runs of `place`. It has to be reached over
/// HTTPS, or a browser neither keeps the sign-in nor says who asks.
pub fn router<P: Place>(place: Arc<P>) -> Router {
    let phone = Router::new()
        .route("/remote/pair", post(pair::<P>))
        .route("/remote/push", get(push_key::<P>).post(subscribe::<P>))
        .route("/remote/models", get(models::<P>))
        .route("/remote/folders", get(folders::<P>))
        .route("/remote/runs", get(runs::<P>).post(start::<P>))
        .route("/remote/runs/{run}", get(run::<P>))
        .route("/remote/runs/{run}/calls/{call}", get(call::<P>))
        .route("/remote/runs/{run}/pages/{call}", get(shown::<P>))
        .route("/remote/runs/{run}/images/{image}", get(image::<P>))
        .route("/remote/runs/{run}/model", post(choose::<P>))
        .route("/remote/runs/{run}/messages", post(message::<P>))
        .route("/remote/runs/{run}/answer", post(answer::<P>))
        .route("/remote/runs/{run}/stop", post(stop::<P>))
        .layer(DefaultBodyLimit::max(LONGEST))
        .layer(middleware::from_fn(from_the_page))
        .with_state(place);
    phone
        .merge(page::router())
        .layer(middleware::map_response(guarded))
}

/// Refuse what another site had a phone's browser send.
async fn from_the_page(request: Request, next: Next) -> Result<Response> {
    let from = request.headers().get("sec-fetch-site");
    if from.is_none_or(|from| from != "same-origin") {
        let message = "Open this address in a browser over HTTPS.";
        return Err(Error::new(Code::Forbidden, message));
    }
    Ok(next.run(request).await)
}

/// Let the page load nothing from elsewhere, and be shown in no other. In it
/// may be one that an agent made, which has a policy of its own: [`shown`].
async fn guarded(mut response: Response) -> Response {
    let headers = response.headers_mut();
    let mut set = |name: header::HeaderName, value: &'static str| {
        headers
            .entry(name)
            .or_insert(HeaderValue::from_static(value));
    };
    set(
        header::CONTENT_SECURITY_POLICY,
        "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; \
         connect-src 'self'; manifest-src 'self'; worker-src 'self'; frame-src 'self'; \
         base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
    );
    set(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(header::REFERRER_POLICY, "no-referrer");
    set(header::CACHE_CONTROL, "no-store");
    response
}

/// A phone that is let in, with its sign-in.
struct Phone {
    id: String,
    sign_in: String,
}

impl<P: Place> FromRequestParts<Arc<P>> for Phone {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, place: &Arc<P>) -> Result<Self> {
        let cookies = parts.headers.get_all(header::COOKIE).iter();
        let sign_in = cookies
            .filter_map(|cookies| cookies.to_str().ok())
            .flat_map(|cookies| cookies.split(';'))
            .filter_map(|cookie| cookie.trim().split_once('='))
            .find_map(|(name, value)| (name == COOKIE).then(|| value.to_owned()))
            .ok_or_else(not_paired)?;
        let id = place.phone(&digest(&sign_in)).await?;
        Ok(Self { id, sign_in })
    }
}

/// Has the browser keep `sign_in`, from now on.
fn keep(sign_in: &str, response: &mut Response) {
    let cookie = format!(
        "{COOKIE}={sign_in}; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age={}",
        KEPT.as_secs()
    );
    let cookie = HeaderValue::from_str(&cookie).expect("a sign-in is plain letters");
    response.headers_mut().insert(header::SET_COOKIE, cookie);
}

#[derive(Deserialize)]
struct Pair {
    code: String,
    /// What the page thinks the phone is, such as "iPad".
    name: String,
}

async fn pair<P: Place>(
    State(place): State<Arc<P>>,
    Json(Pair { code, name }): Json<Pair>,
) -> Result<Response> {
    let name: String = quoted(&visible(&name)).chars().take(40).collect();
    let name = match name.as_str() {
        "" => "A device",
        name => name,
    };
    let sign_in = secret();
    place.pair(&code, name, &digest(&sign_in)).await?;
    let mut response = done();
    keep(&sign_in, &mut response);
    Ok(response)
}

/// What a browser takes notifications from here with.
#[derive(Serialize)]
struct PushKey {
    key: String,
}

async fn push_key<P: Place>(State(place): State<Arc<P>>, _: Phone) -> Response {
    let key = place.push().key();
    api::json(StatusCode::OK, &PushKey { key })
}

/// Where the phone is to be notified, if it is.
#[derive(Deserialize)]
struct Wanted {
    to: Option<Subscription>,
    /// Whether the user turned that on just now.
    #[serde(default)]
    first: bool,
}

async fn subscribe<P: Place>(
    State(place): State<Arc<P>>,
    phone: Phone,
    Json(Wanted { to, first }): Json<Wanted>,
) -> Result<Response> {
    // The user sees at once whether they arrive.
    if let Some(to) = to.as_ref().filter(|_| first) {
        let what = "You hear when a run is done, fails or needs your answer.";
        let hello = Notification {
            title: "Notifications are on",
            body: what,
            run: None,
        };
        place.push().send(to, &hello).await?;
    }
    place.subscribe(&phone.id, to.as_ref()).await?;
    Ok(done())
}

/// What the list of runs is told by.
#[derive(Clone, PartialEq, Serialize)]
struct Listed {
    /// Where they are, as the user calls it.
    place: String,
    /// Which build of the page fits this one.
    page: &'static str,
    runs: Vec<ListedRun>,
}

#[derive(Clone, PartialEq, Serialize)]
struct ListedRun {
    #[serde(flatten)]
    run: Run,
    /// How it is, when it is not simply done.
    words: Option<&'static str>,
}

impl ListedRun {
    fn new(mut run: Run) -> Self {
        // Each thing it saves changes when, which shows by the minute.
        run.updated_at -= run.updated_at.rem_euclid(60_000);
        for name in [&mut run.title, &mut run.project, &mut run.folder] {
            *name = visible(name);
        }
        let words = run.status.words(run.asks);
        Self { run, words }
    }
}

async fn runs<P: Place>(State(place): State<Arc<P>>, phone: Phone) -> Result<Response> {
    let mut runs = place.watch_runs().await?;
    let (sender, receiver) = mpsc::channel(1);
    let name = place.name();
    let list = {
        let sender = sender.clone();
        async move {
            let mut sent = None;
            while let Some(runs) = runs.recv().await {
                let now = Listed {
                    place: name.clone(),
                    page: page::build(),
                    runs: runs.into_iter().take(RUNS).map(ListedRun::new).collect(),
                };
                if sent.as_ref() != Some(&now) {
                    sent = Some(now.clone());
                    if sender.send(now).await.is_err() {
                        return;
                    }
                }
            }
        }
    };
    follow(place, phone.id, sender, list);
    let mut response = lines(receiver);
    // A phone that is used stays signed in.
    keep(&phone.sign_in, &mut response);
    Ok(response)
}

/// What a run is followed by.
#[derive(Serialize)]
struct Followed {
    /// How it is now, if that changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    run: Option<ListedRun>,
    #[serde(flatten)]
    change: Change,
}

async fn run<P: Place>(
    State(place): State<Arc<P>>,
    phone: Phone,
    Named { run, .. }: Named,
    Start(from): Start,
) -> Result<Response> {
    let mut updates = place.watch_run(&run).await?;
    let mut runs = place.watch_runs().await?;
    let (sender, receiver) = mpsc::channel(1);
    let watch = {
        let sender = sender.clone();
        async move {
            let mut shown = Conversation::new(from);
            let (mut known, mut news): (Option<ListedRun>, _) = (None, false);
            let mut next = Instant::now();
            loop {
                tokio::select! {
                    // How the run is comes first: its calls are told by that.
                    biased;
                    listed = runs.recv() => {
                        // It is gone with the rest, or was deleted.
                        let now = listed.into_iter().flatten().find(|listed| listed.id == run);
                        let Some(now) = now.map(ListedRun::new) else {
                            return;
                        };
                        let status = now.run.status;
                        shown.set_at_work(matches!(status, Status::Running | Status::Asking));
                        news |= known.as_ref() != Some(&now);
                        known = Some(now);
                    }
                    update = updates.recv() => match update {
                        Some(update) => shown.update(update),
                        None => return,
                    },
                    () = tokio::time::sleep_until(next), if shown.is_whole() && (news || shown.is_due()) => {
                        let now = Followed {
                            run: known.clone().filter(|_| std::mem::take(&mut news)),
                            change: shown.change(),
                        };
                        if now.run.is_none() && now.change == Change::default() {
                            continue;
                        }
                        if sender.send(now).await.is_err() {
                            return;
                        }
                        next = Instant::now() + EVERY;
                    }
                }
            }
        }
    };
    follow(place, phone.id, sender, watch);
    Ok(lines(receiver))
}

/// What there is to choose from, as the page shows it.
#[derive(Serialize)]
struct Offered {
    models: Vec<OfferedModel>,
    /// What a new run uses, unless the user says otherwise.
    model: String,
    effort: Option<String>,
}

#[derive(Serialize)]
struct OfferedModel {
    id: String,
    name: String,
    /// Whose it is.
    from: &'static str,
    levels: Vec<OfferedLevel>,
    /// The level it thinks at while none is chosen, if that is known.
    usual: Option<String>,
    /// The one it takes in place of one it does not have.
    own: Option<String>,
}

#[derive(Serialize)]
struct OfferedLevel {
    id: String,
    name: String,
}

impl OfferedModel {
    fn new(choice: ModelChoice) -> Self {
        let levels = choice.levels.iter().map(|level| OfferedLevel {
            id: level.effort.clone(),
            name: level_name(&level.effort),
        });
        Self {
            from: Provider::for_model(&choice.id).name(),
            levels: levels.collect(),
            usual: choice.usual_effort().map(Into::into),
            own: choice.default_effort(),
            id: choice.id,
            name: choice.name,
        }
    }
}

async fn models<P: Place>(State(place): State<Arc<P>>, _: Phone) -> Result<Response> {
    let Models {
        list,
        model,
        effort,
    } = place.models().await?;
    let offered = Offered {
        models: list.into_iter().map(OfferedModel::new).collect(),
        model,
        effort,
    };
    Ok(api::json(StatusCode::OK, &offered))
}

#[derive(Serialize)]
struct Folders {
    folders: Vec<Folder>,
}

async fn folders<P: Place>(State(place): State<Arc<P>>, _: Phone) -> Result<Response> {
    let folders = place.folders().await?;
    Ok(api::json(StatusCode::OK, &Folders { folders }))
}

async fn start<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Json(new): Json<NewRun>,
) -> Result<Response> {
    // By itself, as this is dropped once the phone goes away.
    let starting = tokio::spawn(async move { place.start(new).await });
    let crashed = |_| Error::new(Code::Internal, "The run could not be started.");
    starting.await.map_err(crashed)??;
    Ok(done())
}

/// What to change about a run. What is left out stays as it is.
#[derive(Deserialize)]
struct Chosen {
    model: Option<String>,
    effort: Option<String>,
}

async fn choose<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, .. }: Named,
    Json(Chosen { model, effort }): Json<Chosen>,
) -> Result<Response> {
    let chosen = place.choose(&run, model.as_deref(), effort.as_deref());
    chosen.await?;
    Ok(done())
}

/// Let `work` send what `sender` does until it is done, the phone went away, or
/// it is let in no more.
fn follow<P: Place, T: Send + 'static>(
    place: Arc<P>,
    phone: String,
    sender: mpsc::Sender<T>,
    work: impl Future<Output = ()> + Send + 'static,
) {
    tokio::spawn(async move {
        tokio::select! {
            () = work => {}
            () = sender.closed() => {}
            () = place.gone(&phone) => {}
        }
    });
}

async fn call<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, part }: Named,
) -> Result<Response> {
    let events = place.events(&run).await?;
    let opened = opened(&events, &part)
        .ok_or_else(|| Error::new(Code::NotFound, "The run has no such step."))?;
    Ok(api::json(StatusCode::OK, &opened))
}

/// A page the agent made. Whoever opens this address, it is as if from another
/// site, which has no sign-in and may load nothing.
async fn shown<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, part }: Named,
) -> Result<Response> {
    let events = place.events(&run).await?;
    let page = page_of(&events, &part)
        .ok_or_else(|| Error::new(Code::NotFound, "The run has no such page."))?;
    let mut response = Response::new(Body::from(cut_off(page)));
    let policy = format!("{POLICY}; sandbox allow-scripts allow-forms; frame-ancestors 'self'");
    let policy = HeaderValue::from_str(&policy).expect("a policy is plain letters");
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_SECURITY_POLICY, policy);
    let html = HeaderValue::from_static("text/html; charset=utf-8");
    headers.insert(header::CONTENT_TYPE, html);
    Ok(response)
}

async fn image<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, part }: Named,
) -> Result<Response> {
    let picture = place.image(&run, &part).await?;
    let mut response = Response::new(Body::from(picture.bytes().to_vec()));
    let headers = response.headers_mut();
    let value = HeaderValue::from_static;
    let kind = match picture.is_png() {
        true => "image/png",
        false => "image/jpeg",
    };
    headers.insert(header::CONTENT_TYPE, value(kind));
    // Its id says what is in it, so it never changes.
    headers.insert(header::CACHE_CONTROL, value("private, max-age=86400"));
    Ok(response)
}

#[derive(Deserialize)]
struct Message {
    text: String,
}

async fn message<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, .. }: Named,
    Json(Message { text }): Json<Message>,
) -> Result<Response> {
    place.send(&run, &text).await?;
    Ok(done())
}

#[derive(Deserialize)]
struct Answer {
    event: i64,
    yes: bool,
}

async fn answer<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, .. }: Named,
    Json(Answer { event, yes }): Json<Answer>,
) -> Result<Response> {
    place.answer(&run, event, yes).await?;
    Ok(done())
}

async fn stop<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, .. }: Named,
) -> Result<Response> {
    place.stop(&run).await?;
    Ok(done())
}

fn done() -> Response {
    api::json(StatusCode::OK, &api::Empty {})
}

/// The run a route is about, and which of its calls or images, if any.
struct Named {
    run: String,
    part: String,
}

impl<S: Send + Sync> FromRequestParts<S> for Named {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self> {
        let named = Path::<HashMap<String, String>>::from_request_parts(parts, state).await;
        let Path(mut named) =
            named.map_err(|_| Error::new(Code::BadRequest, "That is not an address here."))?;
        let part = named.remove("call").or_else(|| named.remove("image"));
        Ok(Self {
            run: named.remove("run").unwrap_or_default(),
            part: part.unwrap_or_default(),
        })
    }
}

/// The number of the row to begin with, in `?from=`.
struct Start(Option<usize>);

impl<S: Send + Sync> FromRequestParts<S> for Start {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self> {
        let query = parts.uri.query().unwrap_or_default();
        let from = query.strip_prefix("from=").map(str::parse).transpose();
        from.map(Self)
            .map_err(|_| Error::new(Code::BadRequest, "`from` has to be a number."))
    }
}
