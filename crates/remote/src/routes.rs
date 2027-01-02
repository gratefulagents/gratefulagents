//! The phone's routes, over any [`Place`].

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use api::automation::{self, Action};
use api::{Code, Error, Json, Result, Update, lines};
use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, FromRequestParts, Path, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use runner_core::Provider;
use runner_core::changes::{self, Comment};
use runner_core::model::{Allowance, ModelChoice, level_name};
use runner_core::page::{POLICY, cut_off};
use runner_core::picture::{Message, Picture};
use runner_core::told::commands::plain;
use runner_core::tools::visible;
use runner_core::words::quoted;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::beside::{Beside, Command, How};
use crate::push::Notification;
use crate::rows::{self, opened, page_of};
use crate::{
    Automation, Change, Commit, Conversation, Folder, Models, NewRun, Place, Project, Row, Run,
    Subscription, digest, not_paired, page, secret,
};

/// The cookie with a phone's sign-in, whose name begins like that. Browsers keep
/// one of such a name only for the very machine that set it, over HTTPS.
pub const COOKIE: &str = "__Host-phone";
/// How long one is kept unless the phone is used: as long as browsers allow.
const KEPT: Duration = Duration::from_secs(400 * 24 * 60 * 60);
/// How often a run that changes all the time is sent again.
const EVERY: Duration = Duration::from_millis(120);
/// How often it is looked at what a command printed meanwhile.
const PRINTS: Duration = Duration::from_secs(1);
/// How many runs are listed.
const RUNS: usize = 100;
/// More than anyone writes on a phone, and with as many images as a message
/// takes, which the page makes small before it sends them.
const LONGEST: usize = 1 << 20;
const WITH_IMAGES: usize = 32 << 20;
/// How many bytes of a file's diff are sent with the others, and of all of
/// them. What is longer goes out by itself, once it is opened.
const DIFF: usize = 64 << 10;
const DIFFS: usize = 512 << 10;

/// The page and its routes, for the runs of `place`. It has to be reached over
/// HTTPS, or a browser neither keeps the sign-in nor says who asks.
pub fn router<P: Place>(place: Arc<P>) -> Router {
    let more = || DefaultBodyLimit::max(WITH_IMAGES);
    let phone = Router::new()
        .route("/remote/pair", post(pair::<P>))
        .route("/remote/leave", post(leave::<P>))
        .route("/remote/push", get(push_key::<P>).post(subscribe::<P>))
        .route("/remote/push/gone", post(gone::<P>))
        .route("/remote/models", get(models::<P>))
        .route("/remote/usage", get(usage::<P>))
        .route("/remote/folders", get(folders::<P>))
        .route("/remote/projects", get(projects::<P>))
        .route("/remote/automations", get(automations::<P>))
        .route("/remote/automations/{id}", post(automate::<P>))
        .route(
            "/remote/runs",
            get(runs::<P>).post(start::<P>).layer(more()),
        )
        .route("/remote/runs/{run}", get(run::<P>))
        .route("/remote/runs/{run}/turns/{turn}", get(turn::<P>))
        .route("/remote/runs/{run}/calls/{call}", get(call::<P>))
        .route("/remote/runs/{run}/pages/{call}", get(shown::<P>))
        .route("/remote/runs/{run}/images/{image}", get(image::<P>))
        .route("/remote/runs/{run}/seen", post(saw::<P>))
        .route("/remote/runs/{run}/shown", post(shows::<P>))
        .route("/remote/runs/{run}/name", post(rename::<P>))
        .route("/remote/runs/{run}/model", post(choose::<P>))
        .route(
            "/remote/runs/{run}/messages",
            post(message::<P>).layer(more()),
        )
        .route("/remote/runs/{run}/hurry", post(hurry::<P>))
        .route("/remote/runs/{run}/unsend", post(unsend::<P>))
        .route("/remote/runs/{run}/answer", post(answer::<P>))
        .route("/remote/runs/{run}/stop", post(stop::<P>))
        .route("/remote/runs/{run}/subagents/{call}", get(subagent::<P>))
        .route(
            "/remote/runs/{run}/subagents/{call}/messages",
            post(tell::<P>),
        )
        .route(
            "/remote/runs/{run}/subagents/{call}/name",
            post(rename_subagent::<P>),
        )
        .route(
            "/remote/runs/{run}/subagents/{call}/stop",
            post(stop_subagent::<P>),
        )
        .route("/remote/runs/{run}/commands/{call}", get(printed::<P>))
        .route(
            "/remote/runs/{run}/commands/{call}/stop",
            post(stop_command::<P>),
        )
        .route("/remote/runs/{run}/undo", get(undoing::<P>).post(undo::<P>))
        .route("/remote/runs/{run}/redo", post(redo::<P>))
        .route("/remote/runs/{run}/changes", get(changed::<P>))
        .route("/remote/runs/{run}/changes/{file}", get(diff::<P>))
        .route("/remote/runs/{run}/shipping", get(shipping::<P>))
        .route("/remote/runs/{run}/commit", post(commit::<P>))
        .route("/remote/runs/{run}/push", post(push::<P>))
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
        let own = place.cookie();
        let cookies = parts.headers.get_all(header::COOKIE).iter();
        let sign_in = cookies
            .filter_map(|cookies| cookies.to_str().ok())
            .flat_map(|cookies| cookies.split(';'))
            .filter_map(|cookie| cookie.trim().split_once('='))
            .find_map(|(name, value)| (name == own).then(|| value.to_owned()))
            .ok_or_else(not_paired)?;
        let id = place.phone(&digest(&sign_in)).await?;
        Ok(Self { id, sign_in })
    }
}

/// Has the browser keep `sign_in` to `place` for that long, from now on.
fn keep(place: &impl Place, sign_in: &str, long: Duration, response: &mut Response) {
    let cookie = format!(
        "{}={sign_in}; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age={}",
        place.cookie(),
        long.as_secs()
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
    keep(&*place, &sign_in, KEPT, &mut response);
    Ok(response)
}

async fn leave<P: Place>(State(place): State<Arc<P>>, phone: Phone) -> Result<Response> {
    place.forget(&phone.id).await?;
    let mut response = done();
    keep(&*place, "", Duration::ZERO, &mut response);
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
        let hello = Notification {
            title: "Notifications are on",
            body: "This is how you hear of your runs, also while this is closed.",
            run: None,
        };
        place.push().send(to, &hello).await?;
    }
    place.subscribe(&phone.id, to.as_ref()).await?;
    Ok(done())
}

/// The runs whose notifications the phone shows.
#[derive(Deserialize)]
struct There {
    runs: Vec<String>,
}

/// Which it shows no more. That is how the page finds out what was tapped, as
/// Safari does not say it to one that was only out of sight.
async fn gone<P: Place>(
    State(place): State<Arc<P>>,
    phone: Phone,
    Json(there): Json<There>,
) -> Response {
    let gone = place.push().heard.gone(&phone.id, &there.runs);
    api::json(StatusCode::OK, &gone)
}

/// What the list of runs is told by: with the first one all of it, and then
/// what changed.
#[derive(Serialize)]
struct Listed {
    #[serde(flatten)]
    at: Option<At>,
    /// Those that are new or changed.
    runs: Vec<ListedRun>,
    /// The ids of those that are listed no more.
    gone: Vec<String>,
    /// What the user is to hear of any, if they are at the page.
    news: Vec<Told>,
}

#[derive(Serialize)]
struct Told {
    run: String,
    text: String,
}

#[derive(Serialize)]
struct At {
    /// Where they are, as the user calls it.
    place: String,
    /// Whose they are, if others have theirs there too.
    user: Option<String>,
    /// Which build of the page fits this one.
    page: &'static str,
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

    /// What there is to hear of it, which was as `before`.
    fn news(&self, before: &Self) -> Option<Told> {
        let news = self.run.news((before.run.status, before.run.asks))?;
        Some(Told {
            run: self.run.id.clone(),
            text: news.told(self.run.says.as_deref()),
        })
    }
}

async fn runs<P: Place>(State(place): State<Arc<P>>, phone: Phone) -> Result<Response> {
    let mut runs = place.watch_runs().await?;
    let (sender, receiver) = mpsc::channel(1);
    let mut at = Some(At {
        place: place.name(),
        user: place.user(),
        page: page::build(),
    });
    let list = {
        let sender = sender.clone();
        let open = place.push().heard.open();
        async move {
            let _open = open;
            let mut known: HashMap<String, ListedRun> = HashMap::new();
            while let Some(runs) = runs.recv().await {
                let runs = runs.into_iter().take(RUNS).map(ListedRun::new);
                let now: HashMap<String, ListedRun> =
                    runs.map(|run| (run.run.id.clone(), run)).collect();
                let new = now.iter().filter(|(id, run)| known.get(*id) != Some(*run));
                let new: Vec<ListedRun> = new.map(|(_, run)| run.clone()).collect();
                let gone = known.keys().filter(|id| !now.contains_key(*id));
                let news = new
                    .iter()
                    .filter_map(|now| now.news(known.get(&now.run.id)?));
                let listed = Listed {
                    at: at.take(),
                    gone: gone.cloned().collect(),
                    news: news.collect(),
                    runs: new,
                };
                known = now;
                let changed =
                    listed.at.is_some() || !listed.runs.is_empty() || !listed.gone.is_empty();
                if changed && sender.send(listed).await.is_err() {
                    return;
                }
            }
        }
    };
    follow(place.clone(), phone.id, sender, list);
    let mut response = lines(receiver);
    // A phone that is used stays signed in.
    keep(&*place, &phone.sign_in, KEPT, &mut response);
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
    converse(place, phone, run, Conversation::new(from)).await
}

/// Follow what `shown` shows of `run`.
async fn converse<P: Place>(
    place: Arc<P>,
    phone: Phone,
    run: String,
    mut shown: Conversation,
) -> Result<Response> {
    let mut updates = place.watch_run(&run).await?;
    let mut runs = place.watch_runs().await?;
    let (sender, receiver) = mpsc::channel(1);
    let watch = {
        let sender = sender.clone();
        async move {
            let (mut known, mut news): (Option<ListedRun>, _) = (None, false);
            let mut next = Instant::now();
            loop {
                tokio::select! {
                    // How the run is comes first: its calls are told by that.
                    biased;
                    listed = runs.recv() => {
                        let listed = listed.unwrap_or_default();
                        shown.named(&listed);
                        // It is gone with the rest, or was deleted.
                        let now = listed.into_iter().find(|listed| listed.id == run);
                        let Some(mut now) = now.map(ListedRun::new) else {
                            return;
                        };
                        // Its rows say that.
                        now.run.says = None;
                        shown.listed(&now.run);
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

/// The call that started the subagent which is shown as `part` of `run`.
async fn subagent_of(place: &impl Place, run: &str, part: &str) -> Result<String> {
    let events = place.events(run).await?;
    let missing = || Error::new(Code::NotFound, "The run has no such subagent.");
    rows::subagent(&events, part).ok_or_else(missing)
}

async fn subagent<P: Place>(
    State(place): State<Arc<P>>,
    phone: Phone,
    Named { run, part }: Named,
    Start(from): Start,
) -> Result<Response> {
    let call = subagent_of(&*place, &run, &part).await?;
    converse(place, phone, run, Conversation::of(call, from)).await
}

#[derive(Deserialize)]
struct Said {
    text: String,
}

async fn tell<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, part }: Named,
    Json(Said { text }): Json<Said>,
) -> Result<Response> {
    let call = subagent_of(&*place, &run, &part).await?;
    place.tell_subagent(&run, &call, &text).await?;
    Ok(done())
}

async fn rename_subagent<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, part }: Named,
    Json(Name { name }): Json<Name>,
) -> Result<Response> {
    let call = subagent_of(&*place, &run, &part).await?;
    place.rename_subagent(&run, &call, &name).await?;
    Ok(done())
}

async fn stop_subagent<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, part }: Named,
) -> Result<Response> {
    let call = subagent_of(&*place, &run, &part).await?;
    place.stop_subagent(&run, &call).await?;
    Ok(done())
}

/// The call of the command that is shown as `part` of `run`, and what it goes
/// on as.
async fn command_of(place: &impl Place, run: &str, part: &str) -> Result<(String, u32)> {
    let events = place.events(run).await?;
    let missing = || Error::new(Code::NotFound, "The run left no such command running.");
    rows::left_running(&events, part).ok_or_else(missing)
}

/// What a command that was left running printed, as it does.
#[derive(Serialize)]
struct Printed {
    /// How it stands, if that changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<Command>,
    /// Whether only what its agent saw of it is left.
    seen: bool,
    #[serde(flatten)]
    text: Rolled,
}

/// What a text is by now: the one before without its first letters, up to
/// where the two differ, and then more. It counts letters as JavaScript does.
#[derive(Debug, PartialEq, Serialize)]
struct Rolled {
    drop: usize,
    keep: usize,
    more: String,
}

impl Rolled {
    fn new(before: &str, now: &str) -> Self {
        // Only so much is kept, so the start of a long one goes as more comes.
        // Its last line may be another one by now.
        let whole = before.rfind('\n').map_or(0, |end| end + 1);
        let first = now.split_inclusive('\n').next().unwrap_or_default();
        let mut starts = before[..whole].match_indices(first).map(|(at, _)| at);
        let drop = starts.find(|at| now.starts_with(&before[*at..whole]));
        let (dropped, rest) = before.split_at(drop.unwrap_or(0));
        let both = rest.chars().zip(now.chars());
        let kept: String = both
            .take_while(|(was, is)| was == is)
            .map(|(was, _)| was)
            .collect();
        let letters = |text: &str| text.encode_utf16().count();
        Self {
            drop: letters(dropped),
            keep: letters(&kept),
            more: now[kept.len()..].to_owned(),
        }
    }
}

async fn printed<P: Place>(
    State(place): State<Arc<P>>,
    phone: Phone,
    Named { run, part }: Named,
) -> Result<Response> {
    let (call, _) = command_of(&*place, &run, &part).await?;
    let mut updates = place.watch_run(&run).await?;
    let mut runs = place.watch_runs().await?;
    let (sender, receiver) = mpsc::channel(1);
    let watch = {
        let (place, sender) = (place.clone(), sender.clone());
        async move {
            let mut beside = Beside::default();
            // Whether all that was saved before is in, and whether this is
            // over, with nothing more to come of it.
            let (mut whole, mut over) = (false, false);
            let mut known: Option<(Command, bool, String)> = None;
            let mut next = Instant::now();
            loop {
                tokio::select! {
                    biased;
                    listed = runs.recv() => {
                        let now = listed.into_iter().flatten().find(|listed| listed.id == run);
                        let Some(now) = now else { return };
                        beside.listed(&now);
                    }
                    update = updates.recv() => match update {
                        Some(Update::Saved { event, at, .. }) => {
                            beside.saved(&event, at);
                            // It may say how it ended.
                            over = false;
                        }
                        Some(Update::Waiting(_)) => whole = true,
                        Some(Update::Live(_)) => {}
                        None => return,
                    },
                    () = tokio::time::sleep_until(next), if whole && !over => {
                        let Some((command, seen)) = beside.command(&call) else {
                            return;
                        };
                        // As it was before this is read, so that its last words are.
                        over = command.how != How::Working;
                        let kept = place.printed(&run, &call).await.ok().flatten();
                        let text = plain(kept.as_deref().unwrap_or(seen));
                        let now = (command, kept.is_none(), text);
                        if known.as_ref() != Some(&now) {
                            let (was, before) = match &known {
                                Some((command, _, text)) => (Some(command), &**text),
                                None => (None, ""),
                            };
                            let printed = Printed {
                                command: (was != Some(&now.0)).then(|| now.0.clone()),
                                seen: now.1,
                                text: Rolled::new(before, &now.2),
                            };
                            if sender.send(printed).await.is_err() {
                                return;
                            }
                            known = Some(now);
                        }
                        next = Instant::now() + PRINTS;
                    }
                }
            }
        }
    };
    follow(place, phone.id, sender, watch);
    Ok(lines(receiver))
}

async fn stop_command<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, part }: Named,
) -> Result<Response> {
    let (_, session) = command_of(&*place, &run, &part).await?;
    place.stop_command(&run, session).await?;
    Ok(done())
}

async fn undoing<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, .. }: Named,
) -> Result<Response> {
    Ok(api::json(StatusCode::OK, &place.undoing(&run).await?))
}

/// What to undo: just what the user was shown.
#[derive(Deserialize)]
struct Undo {
    from: i64,
}

async fn undo<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, .. }: Named,
    Json(Undo { from }): Json<Undo>,
) -> Result<Response> {
    let message = place.undo(&run, from).await?;
    Ok(api::json(StatusCode::OK, &message))
}

#[derive(Serialize)]
struct Redone {
    told: Option<String>,
}

async fn redo<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, .. }: Named,
) -> Result<Response> {
    let told = place.redo(&run).await?;
    Ok(api::json(StatusCode::OK, &Redone { told }))
}

#[derive(Serialize)]
struct Projects {
    projects: Vec<Project>,
}

async fn projects<P: Place>(State(place): State<Arc<P>>, _: Phone) -> Result<Response> {
    let projects = place.projects().await?;
    Ok(api::json(StatusCode::OK, &Projects { projects }))
}

#[derive(Serialize)]
struct Automations {
    automations: Vec<Automation>,
}

async fn automations<P: Place>(State(place): State<Arc<P>>, _: Phone) -> Result<Response> {
    let automations = place.automations().await?;
    Ok(api::json(StatusCode::OK, &Automations { automations }))
}

/// What to do with an automation, as the user was shown it.
#[derive(Deserialize)]
struct Automate {
    version: i64,
    what: Does,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Does {
    /// Start a run by this id, which makes no second one if it is sent again.
    Run(String),
    Pause,
    Resume,
}

async fn automate<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { part: id, .. }: Named,
    Json(Automate { version, what }): Json<Automate>,
) -> Result<Response> {
    let action = match what {
        Does::Run(run) => Action::Run { run },
        Does::Pause => Action::Pause,
        Does::Resume => Action::Resume,
    };
    let change = automation::Change {
        id,
        version,
        action,
    };
    place.change_automation(change.checked()?).await?;
    Ok(done())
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

/// What the user wrote, with their images as files in base64.
#[derive(Deserialize)]
struct Written {
    text: String,
    #[serde(default)]
    images: Vec<String>,
    /// What they say about the run's changes.
    #[serde(default)]
    comments: Vec<Comment>,
}

impl Written {
    async fn read(self) -> Result<Message> {
        let mut images = Vec::new();
        for image in self.images {
            let made = async { Picture::make(STANDARD.decode(image)?).await };
            let (image, _) = made.await.map_err(|error| {
                let message = format!("An image can’t be sent: {error:#}.");
                Error::new(Code::BadRequest, message)
            })?;
            images.push(image);
        }
        let text = changes::commented(&self.comments, &self.text);
        Ok(Message { text, images })
    }
}

/// A run to start, as [`NewRun`].
#[derive(Deserialize)]
struct Wish {
    id: String,
    folder: Option<String>,
    #[serde(default)]
    project: Option<String>,
    copy: bool,
    model: String,
    effort: Option<String>,
    #[serde(flatten)]
    prompt: Written,
}

async fn start<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Json(wish): Json<Wish>,
) -> Result<Response> {
    // By itself, as this is dropped once the phone goes away.
    let starting = tokio::spawn(async move {
        let new = NewRun {
            id: wish.id,
            folder: wish.folder,
            project: wish.project,
            copy: wish.copy,
            model: wish.model,
            effort: wish.effort,
            prompt: wish.prompt.read().await?,
        };
        place.start(new).await
    });
    let crashed = |_| Error::new(Code::Internal, "The run could not be started.");
    starting.await.map_err(crashed)??;
    Ok(done())
}

/// How much is used of a subscription.
#[derive(Serialize)]
struct Plan {
    name: &'static str,
    windows: Vec<Window>,
    /// Why nothing more can be asked for now, if so.
    reached: Option<String>,
    credits: Option<String>,
    /// Why this is not known.
    problem: Option<String>,
}

/// A window of time over which use is counted.
#[derive(Serialize)]
struct Window {
    name: String,
    /// From 0 to 100.
    used: f64,
    /// When it starts over, in milliseconds since 1970, if known.
    resets_at: Option<i64>,
}

impl Plan {
    fn new(provider: Provider, left: Result<Allowance>) -> Self {
        let (left, problem) = match left {
            Ok(left) => (left, None),
            Err(error) => (Allowance::default(), Some(error.message)),
        };
        let windows = left.windows().map(|(name, window)| Window {
            name,
            used: window.used_percent.clamp(0.0, 100.0),
            resets_at: window.resets_at.map(|at| at * 1000),
        });
        Self {
            name: provider.name(),
            windows: windows.collect(),
            reached: left.reached(),
            credits: left.credits_left(),
            problem,
        }
    }
}

#[derive(Serialize)]
struct Usage {
    plans: Vec<Plan>,
}

async fn usage<P: Place>(State(place): State<Arc<P>>, _: Phone) -> Response {
    let used = place.usage().await.into_iter();
    let plans = used.map(|(provider, left)| Plan::new(provider, left));
    let plans = plans.collect();
    api::json(StatusCode::OK, &Usage { plans })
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

/// What was done in a turn that is over.
#[derive(Serialize)]
struct Turn {
    rows: Vec<Row>,
}

async fn turn<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, part }: Named,
) -> Result<Response> {
    let events = place.events(&run).await?;
    let rows = rows::work(events, &part)
        .ok_or_else(|| Error::new(Code::NotFound, "The run has no such turn."))?;
    Ok(api::json(StatusCode::OK, &Turn { rows }))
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

async fn message<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, .. }: Named,
    Json(written): Json<Written>,
) -> Result<Response> {
    place.send(&run, written.read().await?).await?;
    Ok(done())
}

async fn hurry<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, .. }: Named,
) -> Result<Response> {
    place.read_now(&run).await?;
    Ok(done())
}

/// One of the messages that wait for the agent.
#[derive(Deserialize)]
struct Waits {
    at: usize,
    text: String,
}

async fn unsend<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, .. }: Named,
    Json(Waits { at, text }): Json<Waits>,
) -> Result<Response> {
    let message = place.unsend(&run, at, &text).await?;
    let read = || Error::new(Code::Conflict, "The agent has read this already.");
    Ok(api::json(StatusCode::OK, &message.ok_or_else(read)?))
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

/// The user has the run before them.
async fn saw<P: Place>(
    State(place): State<Arc<P>>,
    phone: Phone,
    Named { run, .. }: Named,
) -> Result<Response> {
    let heard = &place.push().heard;
    heard.opened(&phone.id, &run);
    heard.show(run.clone(), true);
    place.saw(&run).await?;
    Ok(done())
}

/// Whether the user saw what the page shows of a run that is not open.
#[derive(Deserialize)]
struct Shown {
    seen: bool,
}

async fn shows<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, .. }: Named,
    Json(Shown { seen }): Json<Shown>,
) -> Response {
    place.push().heard.show(run, seen);
    done()
}

#[derive(Deserialize)]
struct Name {
    name: String,
}

async fn rename<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, .. }: Named,
    Json(Name { name }): Json<Name>,
) -> Result<Response> {
    place.rename(&run, &name).await?;
    Ok(done())
}

/// A file that a run changed.
#[derive(Serialize)]
struct Changed {
    path: String,
    /// Lines added and removed, unless it is no text.
    lines: Option<(usize, usize)>,
    /// Whether it was there when the run started, and is there now.
    was: bool,
    is: bool,
    /// Whether someone else changed it too.
    others: bool,
    /// Its diff as Git writes it, unless it is too long to show.
    diff: Option<String>,
    /// Whether that is left out, to be asked for by itself.
    long: bool,
}

impl Changed {
    /// With its diff if there are at most `most` bytes of that.
    fn new(file: changes::Changed, most: usize) -> Self {
        let diff = file.patch;
        let long = diff.as_ref().is_some_and(|diff| diff.len() > most);
        Self {
            path: visible(&file.path),
            lines: file.lines,
            was: file.was,
            is: file.is,
            others: file.others,
            diff: diff.filter(|_| !long).map(|diff| visible(&diff)),
            long,
        }
    }
}

#[derive(Serialize)]
struct AllChanged {
    files: Vec<Changed>,
}

async fn changed<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, .. }: Named,
) -> Result<Response> {
    let changes = place.changes(&run).await?;
    let mut left = DIFFS;
    let files = changes.files.into_iter().map(|file| {
        let file = Changed::new(file, left.min(DIFF));
        left -= file.diff.as_ref().map_or(0, |diff| diff.len().min(left));
        file
    });
    let files = files.collect();
    Ok(api::json(StatusCode::OK, &AllChanged { files }))
}

/// All of one of the files, by its place among them.
async fn diff<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, part }: Named,
) -> Result<Response> {
    let mut changes = place.changes(&run).await?;
    let at = part.parse().ok().filter(|at| *at < changes.files.len());
    let at = at.ok_or_else(|| Error::new(Code::NotFound, "The run changed no such file."))?;
    let file = Changed::new(changes.files.swap_remove(at), usize::MAX);
    Ok(api::json(StatusCode::OK, &file))
}

async fn shipping<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, .. }: Named,
) -> Result<Response> {
    Ok(api::json(StatusCode::OK, &place.shipping(&run).await?))
}

async fn commit<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, .. }: Named,
    Json(commit): Json<Commit>,
) -> Result<Response> {
    place.commit(&run, commit).await?;
    Ok(done())
}

/// What to push: just what the user was shown.
#[derive(Deserialize)]
struct Pushed {
    shown: String,
}

async fn push<P: Place>(
    State(place): State<Arc<P>>,
    _: Phone,
    Named { run, .. }: Named,
    Json(Pushed { shown }): Json<Pushed>,
) -> Result<Response> {
    place.push_work(&run, &shown).await?;
    Ok(done())
}

fn done() -> Response {
    api::json(StatusCode::OK, &api::Empty {})
}

/// The run a route is about, and which of its turns, calls, images or files,
/// if any.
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
        Ok(Self {
            run: named.remove("run").unwrap_or_default(),
            part: named.into_values().next().unwrap_or_default(),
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

#[cfg(test)]
mod tests {
    use super::Rolled;

    /// What a phone makes of what it is sent for `now` in place of `before`,
    /// and how much of that was sent.
    fn rolled(before: &str, now: &str) -> (String, usize) {
        let Rolled { drop, keep, more } = Rolled::new(before, now);
        let letters: Vec<u16> = before.encode_utf16().collect();
        let kept = String::from_utf16(&letters[drop..drop + keep]).unwrap();
        (kept + &more, more.len())
    }

    #[test]
    fn only_what_is_new_of_an_output_is_sent() {
        for (before, now, sent) in [
            ("", "", 0),
            ("", "a\nb", 3),
            ("a\nb", "a\nb\nc", 2),
            ("a\nb", "a\nb", 0),
            // The start of it is gone, and letters can take two places.
            ("🎉 a\nb\nc\nd", "b\nc\nd\ne", 2),
            ("a\na\nb\nc", "a\nb\nc\nd", 2),
            // Its last line was written over.
            ("a\nb\n10%", "b\n100%\nc", 4),
            ("10%", "20%", 3),
            ("a\nb", "x\ny", 3),
            ("a\nb", "", 0),
        ] {
            assert_eq!(
                rolled(before, now),
                (now.into(), sent),
                "{before:?} {now:?}"
            );
        }
    }
}
