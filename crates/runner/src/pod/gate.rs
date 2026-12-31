//! The agent's only way to write to GitHub with the user's token.
//!
//! In a pod nothing else limits what a command does, so a command must not
//! hold the token: it would push or merge whatever a repository or a web page
//! talked the agent into. The token stays in this process, which nothing the
//! agent runs can read, and commands reach GitHub through it: `git` through a
//! proxy on this machine (a remote on GitHub reads `http://github.com/…`, which
//! git sends here), and `gh` through a socket its settings name, with only a
//! stand-in in `GH_TOKEN`. The gate adds the token on the way.
//!
//! Reading passes. A push, and any change made through GitHub's API (a pull
//! request, a comment, a merge), waits for the reviewer, which judges it by
//! the user's own words as it does on the Mac. What it refuses never reaches
//! GitHub, and git or gh says why. When it cannot decide, the change is
//! refused and the agent is told to ask the user, whose next message is what
//! the reviewer then goes by. What it allowed is not asked again until the
//! user writes.
//!
//! This stops a change on GitHub that the user did not allow. It does not stop
//! a command reading what the token reaches, or a commit in the pod's clone.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::Result;
use api::RunnerClient;
use axum::Router;
use axum::body::{Body, BodyDataStream, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures_util::{StreamExt, stream};
use runner_core::event::{Answer, Call, Event};
use runner_core::github::{API, GitHub, SITE};
use runner_core::model::RunModel;
use runner_core::review::{self, Review};
use runner_core::tools::visible;
use serde_json::{Value, json};
use tokio::net::{TcpListener, UnixListener};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

/// What `GH_TOKEN` holds for commands: `gh` needs a token to try at all, and
/// the gate puts the real one in its place.
pub const STAND_IN: &str = "added-by-gratefulagents";
/// Most of the start of a push read to find what it changes. Its pack follows.
const MAX_COMMANDS: usize = 1 << 20;
/// The most a change through the API may send, all of which the reviewer is
/// shown. As much as it takes at once.
const MAX_BODY: usize = 256 << 10;
/// Refusals in a row, since the user last wrote, after which the user decides.
const MAX_REFUSED: usize = 3;
/// What one band of a push's answer may hold, as git's oldest side band has it.
const BAND: usize = 995;
/// Headers that say a request is another method, which GitHub's kind of
/// server may go by: the reviewer would be shown one thing, and another done.
const OVERRIDES: [&str; 3] = [
    "x-http-method-override",
    "x-http-method",
    "x-method-override",
];

/// The run's events as this runner loaded them, and each message and answer
/// of the user's since. The reviewer reads only what the user said of them.
pub type Said = Arc<Mutex<Vec<Event>>>;

/// The gate, for as long as the pod runs.
pub struct Gate {
    port: u16,
    folder: PathBuf,
    /// Where `gh` reaches it, if it can.
    socket: Option<PathBuf>,
    shared: Arc<Shared>,
    _serving: Vec<AbortOnDropHandle<()>>,
}

/// What the gate goes by in the turn the runner is at.
pub struct Turn {
    pub github: GitHub,
    /// The reviewer's.
    pub model: RunModel<RunnerClient>,
    pub workspace: PathBuf,
    /// The repository and branch the run started from, if any.
    pub repo: String,
    pub branch: String,
    pub said: Said,
    /// The user's standing instructions.
    pub instructions: Option<String>,
    /// The same reviewer instructions as for tool calls.
    pub reviewer: Option<Arc<review::Guidance>>,
}

struct Shared {
    http: reqwest::Client,
    turn: Mutex<Option<Arc<Turn>>>,
    memory: Mutex<Memory>,
}

/// What the reviewer decided since the user last wrote.
#[derive(Default)]
struct Memory {
    /// How many messages the user had written then.
    messages: usize,
    allowed: HashSet<String>,
    refused: usize,
    reviews: usize,
}

impl Gate {
    /// Open the gate on this machine, with what it needs in `work`.
    pub async fn start(work: &Path) -> Result<Self> {
        let folder = work.join("gate");
        std::fs::create_dir_all(folder.join("gh"))?;
        let http = reqwest::Client::builder()
            // What is sent holds the token, so it goes nowhere else.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(30))
            .build()?;
        let shared = Arc::new(Shared {
            http,
            turn: Mutex::default(),
            memory: Mutex::default(),
        });
        let app = Router::new().fallback(pass).with_state(shared.clone());
        let tcp = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = tcp.local_addr()?.port();
        let mut serving = vec![AbortOnDropHandle::new(tokio::spawn({
            let app = app.clone();
            async move {
                let _ = axum::serve(tcp, app).await;
            }
        }))];
        // Short, as a socket's path has to be.
        let name = format!("gratefulagents-{}.sock", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::remove_file(&path);
        let socket = match UnixListener::bind(&path) {
            Ok(listener) => {
                serving.push(AbortOnDropHandle::new(tokio::spawn(async move {
                    let _ = axum::serve(listener, app).await;
                })));
                let shown = serde_json::to_string(&path.to_string_lossy())?;
                std::fs::write(
                    folder.join("gh").join("config.yml"),
                    format!("http_unix_socket: {shown}\n"),
                )?;
                Some(path)
            }
            Err(error) => {
                eprintln!("runner pod: gh cannot reach GitHub: {error}");
                None
            }
        };
        Ok(Self {
            port,
            folder,
            socket,
            shared,
            _serving: serving,
        })
    }

    /// Go by `turn` from now on.
    pub fn turn(&self, turn: Turn) {
        *lock(&self.shared.turn) = Some(Arc::new(turn));
    }

    /// The variables that send the commands' `git` and `gh` to GitHub through
    /// the gate. Commits are the account's, under the address GitHub gives it
    /// in place of its own.
    pub fn variables(&self, github: &GitHub) -> Vec<(String, String)> {
        let base = git_base(&github.site);
        let site = format!("{}/", github.site.trim_end_matches('/'));
        let instead = format!("url.{base}.insteadOf");
        let settings = [
            (instead.clone(), site),
            (instead.clone(), "git@github.com:".into()),
            (instead, "ssh://git@github.com/".into()),
            (format!("http.{base}.proxy"), self.address()),
            // None of any settings file's: the gate signs in.
            (format!("credential.{base}.helper"), String::new()),
            ("user.name".into(), github.login.clone()),
            (
                "user.email".into(),
                format!("{}+{}@users.noreply.github.com", github.id, github.login),
            ),
        ];
        let mut variables = vec![
            ("GH_TOKEN".into(), STAND_IN.into()),
            ("GH_PROMPT_DISABLED".into(), "1".into()),
            ("GH_NO_UPDATE_NOTIFIER".into(), "1".into()),
            ("GIT_TERMINAL_PROMPT".into(), "0".into()),
            ("GIT_CONFIG_COUNT".into(), settings.len().to_string()),
        ];
        if self.socket.is_some() {
            let gh = self.folder.join("gh").to_string_lossy().into_owned();
            variables.push(("GH_CONFIG_DIR".into(), gh));
        }
        for (at, (key, value)) in settings.into_iter().enumerate() {
            variables.push((format!("GIT_CONFIG_KEY_{at}"), key));
            variables.push((format!("GIT_CONFIG_VALUE_{at}"), value));
        }
        variables
    }

    fn address(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        if let Some(path) = &self.socket {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Where git is told GitHub is: plain HTTP, which only the gate is the way to.
fn git_base(site: &str) -> String {
    format!("http://{}/", authority(site).unwrap_or_default())
}

/// The host of `url`, with its port if it has one of its own.
fn authority(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

/// The part of GitHub a request is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    /// Its website, which git speaks to.
    Site,
    Api,
    Uploads,
}

/// Where on GitHub a request for `host` goes, if anywhere.
fn place(host: &str, github: &GitHub) -> Option<(Part, String)> {
    let site = github.site.trim_end_matches('/');
    let public = site == SITE;
    let host = host.to_ascii_lowercase();
    if Some(&host) == authority(site).as_ref() {
        return Some((Part::Site, site.into()));
    }
    // As GitHub Enterprise has them, which tests stand in for.
    match host.as_str() {
        "api.github.com" if public => Some((Part::Api, API.into())),
        "api.github.com" => Some((Part::Api, format!("{site}/api/v3"))),
        "uploads.github.com" if public => {
            Some((Part::Uploads, "https://uploads.github.com".into()))
        }
        "uploads.github.com" => Some((Part::Uploads, format!("{site}/api/uploads"))),
        _ => None,
    }
}

/// `path` at `base`, if that is still where `base` is: what a command asks
/// for must not send the token elsewhere.
fn target(base: &str, path: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(&format!("{base}{path}")).ok()?;
    let same = path.starts_with('/') && authority(url.as_str()) == authority(base);
    same.then_some(url)
}

async fn pass(State(shared): State<Arc<Shared>>, request: Request) -> Response {
    let turn = lock(&shared.turn).clone();
    let Some(turn) = turn else {
        return refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "gratefulagents is not ready yet.",
        );
    };
    match shared.forward(&turn, request).await {
        Ok(response) | Err(response) => response,
    }
}

impl Shared {
    /// Take `request` to GitHub with the token, if it may go.
    async fn forward(&self, turn: &Turn, request: Request) -> Result<Response, Response> {
        let (parts, body) = request.into_parts();
        let host = parts
            .uri
            .authority()
            .map(|authority| authority.as_str().to_owned())
            .or_else(|| {
                let host = parts.headers.get(header::HOST)?;
                host.to_str().ok().map(str::to_owned)
            })
            .unwrap_or_default();
        let only = "The gratefulagents GitHub proxy only accepts requests to GitHub.";
        let (part, base) =
            place(&host, &turn.github).ok_or_else(|| refusal(StatusCode::FORBIDDEN, only))?;
        let path = parts.uri.path_and_query().map_or("/", |path| path.as_str());
        let url = target(&base, path)
            .ok_or_else(|| refusal(StatusCode::BAD_REQUEST, "That is not an address on GitHub."))?;
        let method = parts.method.clone();
        if OVERRIDES
            .iter()
            .any(|name| parts.headers.contains_key(*name))
        {
            let message =
                "gratefulagents does not pass on a request that says it is another method.";
            return Err(refusal(StatusCode::BAD_REQUEST, message));
        }
        let graphql = part == Part::Api && url.path().ends_with("/graphql");
        if graphql && method != Method::POST {
            let message = "gratefulagents passes on GraphQL only as GitHub takes it: posted.";
            return Err(refusal(StatusCode::BAD_REQUEST, message));
        }
        let mut body = body.into_data_stream();
        let mut read = Vec::new();
        // Whether `read` is written out again, with a length of its own.
        let mut rewritten = false;
        let mut told = None;
        let pushing = part == Part::Site
            && method == Method::POST
            && parts.uri.path().ends_with("/git-receive-pack");
        if pushing {
            let unread = || {
                refusal(
                    StatusCode::FORBIDDEN,
                    "gratefulagents could not read this push, so it did not let it through.",
                )
            };
            if parts.headers.contains_key(header::CONTENT_ENCODING) {
                return Err(unread());
            }
            read = take(&mut body, MAX_COMMANDS, |read| commands(read).is_some()).await;
            let push = commands(&read).and_then(Result::ok).ok_or_else(unread)?;
            if !push.updates.is_empty() {
                let repository = repository(parts.uri.path());
                let action = push_action(&repository, &push, &turn.workspace).await;
                match self.judge(turn, action).await {
                    Ok(reason) => told = reason.filter(|_| push.side_band),
                    Err(why) => {
                        while body.next().await.is_some() {}
                        return Err(refused_push(&push, &why));
                    }
                }
            }
        } else if writes(part, &method, parts.uri.path()) {
            let action = match part {
                Part::Uploads => Some(upload_action(&method, &url, &parts.headers)),
                Part::Site | Part::Api => {
                    // All of it, as the reviewer must see all that is sent.
                    read = take(&mut body, MAX_BODY + 1, |_| false).await;
                    if read.len() > MAX_BODY {
                        let message =
                            "gratefulagents did not let this through: it is too large to check.";
                        return Err(refusal(StatusCode::PAYLOAD_TOO_LARGE, message));
                    }
                    if let Some(again) = again(&read, graphql)? {
                        (read, rewritten) = (again, true);
                    }
                    api_action(&method, &url, &read)
                }
            };
            if let Some(action) = action
                && let Err(why) = self.judge(turn, action).await
            {
                let message = format!("gratefulagents did not let this through. {why}");
                return Err(refusal(StatusCode::FORBIDDEN, &message));
            }
        }

        let mut forwarded = self.http.request(method, url);
        for (name, value) in &parts.headers {
            let sized = rewritten && name == header::CONTENT_LENGTH;
            if !hop(name)
                && !sized
                && name != header::AUTHORIZATION
                && name != header::ACCEPT_ENCODING
            {
                forwarded = forwarded.header(name, value);
            }
        }
        if rewritten {
            forwarded = forwarded.header(header::CONTENT_LENGTH, read.len());
        }
        let token = &turn.github.token;
        let signed = match part {
            Part::Site => format!(
                "Basic {}",
                STANDARD.encode(format!("x-access-token:{token}"))
            ),
            Part::Api | Part::Uploads => format!("Bearer {token}"),
        };
        let rest = stream::once(async move { Ok(Bytes::from(read)) }).chain(body);
        let answer = forwarded
            .header(header::AUTHORIZATION, signed)
            .body(reqwest::Body::wrap_stream(rest))
            .send()
            .await
            .map_err(|error| {
                let message = format!("Could not reach GitHub: {}", cause(&error));
                refusal(StatusCode::BAD_GATEWAY, &message)
            })?;

        let status = answer.status();
        let mut response = Response::builder().status(status.as_u16());
        for (name, value) in answer.headers() {
            if !hop(name) && name != header::CONTENT_LENGTH {
                response = response.header(name, value);
            }
        }
        let told = told.filter(|_| status.is_success()).map(|reason| {
            band(
                2,
                &format!("The gratefulagents reviewer allowed this push: {reason}\n"),
            )
        });
        let first = stream::iter(told.map(|told| Ok::<_, reqwest::Error>(Bytes::from(told))));
        let body = Body::from_stream(first.chain(answer.bytes_stream()));
        Ok(response.body(body).unwrap_or_else(|_| {
            refusal(
                StatusCode::BAD_GATEWAY,
                "GitHub's answer could not be passed on.",
            )
        }))
    }

    /// Whether the reviewer lets `action` go: Ok with its reason, if it gave
    /// one now, or Err with why not, for the agent.
    async fn judge(&self, turn: &Turn, action: Action) -> Result<Option<String>, String> {
        // What the user undid is not their word any more.
        let said = runner_core::event::kept(&lock(&turn.said));
        let messages = said
            .iter()
            .filter(|event| matches!(event, Event::User { .. }))
            .count();
        let id = {
            let mut memory = lock(&self.memory);
            if memory.messages != messages {
                *memory = Memory {
                    messages,
                    ..Memory::default()
                };
            }
            // Instructions can ask about every write, even to the same branch.
            if turn.reviewer.is_none() && action.keys.iter().all(|key| memory.allowed.contains(key))
            {
                return Ok(None);
            }
            if memory.refused >= MAX_REFUSED {
                return Err(
                    "The reviewer that answers for the user refused several times in a \
                    row, so this is the user's to decide now. Ask them, and do it once they \
                    say so."
                        .into(),
                );
            }
            memory.reviews += 1;
            format!("github-{}", memory.reviews)
        };
        let call = Call {
            id,
            name: action.tool.into(),
            arguments: action.arguments,
        };
        let project = tokio::fs::read_to_string(turn.workspace.join("AGENTS.md")).await;
        let about = turn.about();
        let instructions = review::Instructions {
            frame: None,
            workspace: Some(&about),
            data: None,
            user: turn.instructions.as_deref(),
            project: project.as_deref().ok(),
            reviewer: turn.reviewer.as_deref(),
            within_limits: false,
        };
        // A change cut off with its command is never made, so nothing stops this.
        let never = CancellationToken::new();
        let reviewed = review::review(
            &turn.model,
            &said,
            &call,
            &action.scope,
            &turn.workspace,
            instructions,
            &never,
        );
        let reviewed = reviewed.await;
        let mut memory = lock(&self.memory);
        let fresh = memory.messages == messages;
        match reviewed {
            Ok(Review::Answered(Event::Answered { answer, reason, .. })) => {
                let reason = reason.unwrap_or_else(|| "none given".into());
                if answer == Answer::No {
                    memory.refused += usize::from(fresh);
                    return Err(format!(
                        "The reviewer that answers for the user refused it: {reason} Do not try \
                         to get the same effect another way; tell the user what you need."
                    ));
                }
                if fresh {
                    memory.refused = 0;
                    if turn.reviewer.is_none() {
                        memory.allowed.extend(action.keys);
                    }
                }
                Ok(Some(reason))
            }
            // Git waits here, so the agent asks in its answer instead.
            Ok(Review::Ask(_)) => {
                memory.refused += usize::from(fresh);
                Err(
                    "This is the user's to decide. Ask them whether to go ahead, and do it once \
                     they say so."
                        .into(),
                )
            }
            Ok(_) => Err(
                "The reviewer gave no answer. Ask the user whether to go ahead, and \
                do it once they say so."
                    .into(),
            ),
            Err(error) => Err(format!(
                "It could not be checked against what the user said ({error:#}). Ask the user \
                 whether to go ahead, and do it once they say so."
            )),
        }
    }
}

impl Turn {
    /// What gratefulagents tells the reviewer of where the run works.
    fn about(&self) -> String {
        if self.repo.is_empty() && self.branch.is_empty() {
            return "This run started without a repository, on a cloud machine of its own. A \
                    command is trying to write to GitHub with the user's token. Asking to clone \
                    or read a repository is not permission to write to it. Allow a push to a \
                    new branch for changes the user asked for in that repository unless they \
                    or their instructions said otherwise. Every other change on GitHub needs \
                    the user's own word."
                .into();
        }
        format!(
            "This run works in the cloud, in a clone of {repo} made from its branch {branch}, on \
             a machine of its own where commands run without a sandbox. They cannot write to \
             GitHub except through gratefulagents, which asks you first: the action is such a write, \
             which a command the agent ran is making with the user's GitHub token. gratefulagents \
             tells the agent that the files there are deleted some days after the run was last \
             used, so that when the user has not said what to do with finished changes, it is to \
             commit them to a new branch and push that: allow that unless the user or their \
             instructions said otherwise. Pushing to \
             {branch} or another branch the run did not make, replacing a branch's history, \
             deleting branches or tags, and every other change on GitHub need the user's own \
             word.",
            repo = visible(&self.repo),
            branch = visible(&self.branch),
        )
    }
}

/// A change on GitHub, as the reviewer is shown it.
struct Action {
    tool: &'static str,
    arguments: Value,
    /// Exactly what it would do, in words.
    scope: String,
    /// What allowing it allows until the user writes again.
    keys: Vec<String>,
}

/// One branch or tag a push changes.
#[derive(Debug, PartialEq, Eq)]
struct Update {
    old: String,
    new: String,
    name: String,
}

#[derive(Debug, PartialEq, Eq)]
struct Push {
    updates: Vec<Update>,
    /// Whether git takes messages beside the answer, which it shows.
    side_band: bool,
}

/// The changes at the start of a push, once all of them are in `read`. Err if
/// they cannot be read as git writes them.
fn commands(read: &[u8]) -> Option<Result<Push, ()>> {
    let mut push = Push {
        updates: Vec::new(),
        side_band: false,
    };
    let mut at = 0;
    loop {
        let length = read.get(at..at + 4)?;
        let length = std::str::from_utf8(length).ok();
        let Some(length) = length.and_then(|hex| usize::from_str_radix(hex, 16).ok()) else {
            return Some(Err(()));
        };
        if length == 0 {
            return Some(Ok(push));
        }
        if length < 4 {
            return Some(Err(()));
        }
        let line = read.get(at + 4..at + length)?;
        at += length;
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        if line.starts_with(b"shallow ") {
            continue;
        }
        let (line, capabilities) = match line.iter().position(|byte| *byte == 0) {
            Some(nul) => (&line[..nul], Some(&line[nul + 1..])),
            None => (line, None),
        };
        if let Some(capabilities) = capabilities {
            let capabilities = String::from_utf8_lossy(capabilities);
            push.side_band = capabilities
                .split(' ')
                .any(|capability| capability == "side-band-64k" || capability == "side-band");
        }
        let line = String::from_utf8_lossy(line);
        let mut words = line.splitn(3, ' ');
        let (Some(old), Some(new), Some(name)) = (words.next(), words.next(), words.next()) else {
            return Some(Err(()));
        };
        let id =
            |id: &str| matches!(id.len(), 40 | 64) && id.chars().all(|c| c.is_ascii_hexdigit());
        if !id(old) || !id(new) || name.is_empty() {
            return Some(Err(()));
        }
        push.updates.push(Update {
            old: old.into(),
            new: new.into(),
            name: name.into(),
        });
    }
}

/// The repository a request of git's is for, such as `octocat/hello-world`.
fn repository(path: &str) -> String {
    let path = path
        .rsplit_once('/')
        .map_or(path, |(repository, _)| repository);
    let path = path.trim_matches('/');
    visible(path.strip_suffix(".git").unwrap_or(path))
}

fn zero(id: &str) -> bool {
    id.bytes().all(|byte| byte == b'0')
}

/// What the reviewer is shown of `push` to `repository`.
async fn push_action(repository: &str, push: &Push, workspace: &Path) -> Action {
    let mut changes = Vec::new();
    let mut keys = Vec::new();
    for update in &push.updates {
        let what = match (
            update.name.strip_prefix("refs/heads/"),
            update.name.strip_prefix("refs/tags/"),
        ) {
            (Some(branch), _) => format!("the branch {}", visible(branch)),
            (_, Some(tag)) => format!("the tag {}", visible(tag)),
            _ => format!("the ref {}", visible(&update.name)),
        };
        let (old, new) = (short(&update.old), short(&update.new));
        let (kind, change) = if zero(&update.new) {
            ("delete", format!("delete {what}"))
        } else if zero(&update.old) {
            ("create", format!("create {what} at {new}"))
        } else {
            match kept(workspace, &update.old, &update.new).await {
                Some(true) => ("add", format!("add commits to {what} ({old}..{new})")),
                Some(false) => (
                    "replace",
                    format!(
                        "replace the history of {what}, dropping commits: a force push from {old} to {new}"
                    ),
                ),
                None => (
                    "replace",
                    format!(
                        "move {what} from {old} to {new}, perhaps dropping commits, as a force push does"
                    ),
                ),
            }
        };
        keys.push(format!("push {repository} {} {kind}", update.name));
        // A branch it may make, it may add to.
        if kind == "create" {
            keys.push(format!("push {repository} {} add", update.name));
        }
        changes.push(change);
    }
    let scope = format!(
        "Push to {repository} on GitHub:\n- {}",
        changes.join("\n- ")
    );
    Action {
        tool: "git_push",
        arguments: json!({"repository": repository, "changes": changes}),
        scope,
        keys,
    }
}

fn short(id: &str) -> &str {
    id.get(..10).unwrap_or(id)
}

/// Whether `new` keeps all of `old`'s history, as the clone in `workspace`
/// knows it. None if it does not have both.
async fn kept(workspace: &Path, old: &str, new: &str) -> Option<bool> {
    // A command may be pushing from a clone in a subfolder.
    if !workspace.join(".git").exists() {
        return None;
    }
    let status = tokio::process::Command::new("git")
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "protocol.allow=never",
            "merge-base",
            "--is-ancestor",
            old,
            new,
        ])
        .current_dir(workspace)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        // A partial clone would fetch what it lacks, through the gate.
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await
        .ok()?;
    match status.code() {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None,
    }
}

/// Whether a request with `method` for `path` on `part` of GitHub may change
/// something. Fetching is a request to post, but only reads.
fn writes(part: Part, method: &Method, path: &str) -> bool {
    let reads = [Method::GET, Method::HEAD, Method::OPTIONS];
    !reads.contains(method) && !(part == Part::Site && path.ends_with("/git-upload-pack"))
}

/// What the reviewer is shown of a request through GitHub's API with all of
/// its `body`, if it may change something.
fn api_action(method: &Method, url: &reqwest::Url, body: &[u8]) -> Option<Action> {
    let json: Option<Value> = serde_json::from_slice(body).ok();
    let text = String::from_utf8_lossy(body);
    if url.path().ends_with("/graphql") {
        let query = json.as_ref().and_then(|json| json["query"].as_str());
        if query.is_some_and(|query| !changes(query)) {
            return None;
        }
        return Some(Action {
            tool: "github_graphql",
            arguments: json!({"url": url.as_str(), "request": json.clone().unwrap_or(Value::String(text.clone().into()))}),
            scope: format!(
                "A change through GitHub's GraphQL API:\n{}",
                visible(query.unwrap_or(&text))
            ),
            keys: vec![format!("graphql {text}")],
        });
    }
    let scope = format!("{method} {}", visible(url.as_str()));
    Some(Action {
        tool: "github_api",
        arguments: json!({
            "method": method.as_str(),
            "url": url.as_str(),
            "body": json.unwrap_or_else(|| Value::String(text.clone().into())),
        }),
        keys: vec![format!("{scope} {text}")],
        scope,
    })
}

/// What the reviewer is shown of a file sent to GitHub, by where it goes.
fn upload_action(method: &Method, url: &reqwest::Url, headers: &axum::http::HeaderMap) -> Action {
    let size = headers.get(header::CONTENT_LENGTH);
    let size = size
        .and_then(|size| size.to_str().ok())
        .unwrap_or("unknown");
    let scope = format!("{method} {}", visible(url.as_str()));
    Action {
        tool: "github_upload",
        arguments: json!({"method": method.as_str(), "url": url.as_str(), "bytes": size}),
        keys: vec![scope.clone()],
        scope,
    }
}

/// `body` written out again as what it parses to, if it is JSON, so that
/// GitHub reads what the reviewer was shown: a key given twice is then given
/// once, as it was read. GraphQL has to come as one JSON object.
fn again(body: &[u8], graphql: bool) -> Result<Option<Vec<u8>>, Response> {
    let parsed: Option<Value> = serde_json::from_slice(body).ok();
    match parsed {
        Some(object @ Value::Object(_)) => Ok(serde_json::to_vec(&object).ok()),
        Some(value) if !graphql => Ok(serde_json::to_vec(&value).ok()),
        _ if graphql => Err(refusal(
            StatusCode::BAD_REQUEST,
            "gratefulagents passes on GraphQL only as one JSON object, which it checks.",
        )),
        _ => Ok(None),
    }
}

/// Whether a GraphQL document may change something. One that names a
/// mutation or a subscription anywhere counts, even in a string or a comment:
/// a parser here that a document could fool would let a change pass.
fn changes(query: &str) -> bool {
    let mut words = query.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'));
    words.any(|word| word == "mutation" || word == "subscription")
}

/// Read from `body` until `enough` says so, it has `most`, or it ends.
async fn take(body: &mut BodyDataStream, most: usize, enough: impl Fn(&[u8]) -> bool) -> Vec<u8> {
    let mut read = Vec::new();
    while read.len() < most && !enough(&read) {
        match body.next().await {
            Some(Ok(chunk)) => read.extend_from_slice(&chunk),
            _ => break,
        }
    }
    read
}

/// git's answer to `push`, refusing each of its changes for `why`, which git
/// shows above them if it takes messages, and beside them if not.
fn refused_push(push: &Push, why: &str) -> Response {
    let why: String = why.split_whitespace().collect::<Vec<_>>().join(" ");
    let beside = match push.side_band {
        true => String::new(),
        false => format!(": {}", why.chars().take(200).collect::<String>()),
    };
    let mut report = pkt(b"unpack ok\n");
    for update in &push.updates {
        let line = format!("ng {} refused by gratefulagents{beside}\n", update.name);
        report.extend(pkt(line.as_bytes()));
    }
    report.extend(b"0000");
    let body = match push.side_band {
        true => {
            let mut body = band(
                2,
                &format!("gratefulagents did not let this push through. {why}\n"),
            );
            for chunk in report.chunks(BAND) {
                body.extend(pkt(&[&[1u8][..], chunk].concat()));
            }
            body.extend(b"0000");
            body
        }
        false => report,
    };
    let kind = HeaderValue::from_static("application/x-git-receive-pack-result");
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(header::CONTENT_TYPE, kind);
    response
}

/// `text` as messages on side band `number` of git's answer.
fn band(number: u8, text: &str) -> Vec<u8> {
    let mut lines = Vec::new();
    for chunk in text.as_bytes().chunks(BAND) {
        lines.extend(pkt(&[&[number][..], chunk].concat()));
    }
    lines
}

/// `data` as one of git's packet lines.
fn pkt(data: &[u8]) -> Vec<u8> {
    let mut line = format!("{:04x}", data.len() + 4).into_bytes();
    line.extend_from_slice(data);
    line
}

/// An answer saying what the gate would not do, as GitHub's API words one,
/// which both git and gh show.
fn refusal(status: StatusCode, message: &str) -> Response {
    let body = json!({"message": message}).to_string();
    let kind = HeaderValue::from_static("application/json; charset=utf-8");
    (status, [(header::CONTENT_TYPE, kind)], body).into_response()
}

/// Whether a header is about one connection only, so not passed on.
fn hop(name: &header::HeaderName) -> bool {
    [
        header::CONNECTION,
        header::HOST,
        header::PROXY_AUTHORIZATION,
        header::TE,
        header::TRAILER,
        header::TRANSFER_ENCODING,
        header::UPGRADE,
        header::EXPECT,
    ]
    .contains(name)
        || ["keep-alive", "proxy-connection"].contains(&name.as_str())
}

/// What lies under `error`, which says more than it does itself.
fn cause(error: &reqwest::Error) -> String {
    let mut error: &dyn std::error::Error = error;
    while let Some(under) = error.source() {
        error = under;
    }
    error.to_string()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn github(site: &str) -> GitHub {
        GitHub {
            token: "github_pat_secret".into(),
            login: "octocat".into(),
            id: 583231,
            site: site.into(),
        }
    }

    #[test]
    fn requests_go_to_github_alone() {
        let public = github(SITE);
        let to = |host: &str| place(host, &public).map(|(_, base)| base);
        assert_eq!(to("github.com").as_deref(), Some(SITE));
        assert_eq!(to("GitHub.com").as_deref(), Some(SITE));
        assert_eq!(to("api.github.com").as_deref(), Some(API));
        for other in [
            "example.com",
            "github.com.example.com",
            "gist.github.com",
            "github.com:8080",
            "",
        ] {
            assert!(to(other).is_none(), "{other}");
        }
        let test = github("http://127.0.0.1:4000");
        let to = |host: &str| place(host, &test).map(|(_, base)| base);
        assert_eq!(
            to("127.0.0.1:4000").as_deref(),
            Some("http://127.0.0.1:4000")
        );
        assert_eq!(
            to("api.github.com").as_deref(),
            Some("http://127.0.0.1:4000/api/v3")
        );
        assert!(to("127.0.0.1:4001").is_none());

        assert_eq!(
            target(SITE, "/o/r.git/info/refs?service=git-receive-pack")
                .unwrap()
                .as_str(),
            "https://github.com/o/r.git/info/refs?service=git-receive-pack"
        );
        for elsewhere in ["@example.com/x", ".example.com/x", ":8080/x"] {
            assert!(target(SITE, elsewhere).is_none(), "{elsewhere}");
        }
        let still = target(SITE, "//example.com/x").unwrap();
        assert_eq!(still.host_str(), Some("github.com"));
        assert_eq!(git_base(SITE), "http://github.com/");
        assert_eq!(git_base("http://127.0.0.1:4000"), "http://127.0.0.1:4000/");
    }

    fn line(old: char, new: char, name: &str, more: &str) -> Vec<u8> {
        let ids = (old.to_string().repeat(40), new.to_string().repeat(40));
        pkt(format!("{} {} {name}{more}\n", ids.0, ids.1).as_bytes())
    }

    #[test]
    fn a_push_says_what_it_changes_before_its_pack() {
        let mut read = pkt(format!("shallow {}\n", "c".repeat(40)).as_bytes());
        read.extend(line(
            '0',
            'a',
            "refs/heads/fix",
            "\0report-status side-band-64k agent=git/2",
        ));
        read.extend(line('a', '0', "refs/tags/v1", ""));
        assert_eq!(commands(&read), None, "it waits for the rest");
        read.extend(b"0000PACK...");
        let push = commands(&read).unwrap().unwrap();
        assert!(push.side_band);
        let names: Vec<&str> = push.updates.iter().map(|update| &*update.name).collect();
        assert_eq!(names, ["refs/heads/fix", "refs/tags/v1"]);

        assert_eq!(
            commands(b"0000"),
            Some(Ok(Push {
                updates: Vec::new(),
                side_band: false
            }))
        );
        for bad in [&b"zzzz"[..], b"0003", b"0009a b c\n0000"] {
            assert_eq!(
                commands(bad),
                Some(Err(())),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[tokio::test]
    async fn a_force_push_is_told_from_one_that_adds() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "T")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "T")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap();
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "one"]);
        let one = git(&["rev-parse", "HEAD"]);
        git(&["commit", "-q", "--allow-empty", "-m", "two"]);
        let two = git(&["rev-parse", "HEAD"]);
        let push = |old: &str, new: &str| Push {
            updates: vec![Update {
                old: old.into(),
                new: new.into(),
                name: "refs/heads/fix".into(),
            }],
            side_band: false,
        };
        let shown =
            async |old: &str, new: &str| push_action("o/r", &push(old, new), dir.path()).await;
        let added = shown(&one, &two).await;
        assert!(
            added.scope.contains("add commits to the branch fix"),
            "{}",
            added.scope
        );
        assert_eq!(added.keys, ["push o/r refs/heads/fix add"]);
        let replaced = shown(&two, &one).await;
        assert!(
            replaced.scope.contains("a force push"),
            "{}",
            replaced.scope
        );
        let unknown = shown(&"1".repeat(40), &one).await;
        assert!(
            unknown.scope.contains("perhaps dropping commits"),
            "{}",
            unknown.scope
        );
        let made = shown(&"0".repeat(40), &one).await;
        assert!(
            made.scope
                .starts_with("Push to o/r on GitHub:\n- create the branch fix at ")
        );
        // A branch it was allowed to make, it may add to.
        assert!(
            made.keys
                .contains(&"push o/r refs/heads/fix add".to_owned())
        );
        let deleted = shown(&one, &"0".repeat(40)).await;
        assert!(
            deleted.scope.contains("delete the branch fix"),
            "{}",
            deleted.scope
        );
    }

    #[test]
    fn a_refused_push_is_answered_as_git_reads_it() {
        let push = Push {
            updates: vec![Update {
                old: "0".repeat(40),
                new: "a".repeat(40),
                name: "refs/heads/fix".into(),
            }],
            side_band: false,
        };
        let response = refused_push(&push, "The user said\nnot to.");
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/x-git-receive-pack-result"
        );
        let plain = b"000eunpack ok\n0047ng refs/heads/fix refused by gratefulagents: The user said not to.\n0000";
        let body = futures_util::FutureExt::now_or_never(axum::body::to_bytes(
            response.into_body(),
            usize::MAX,
        ));
        assert_eq!(&body.unwrap().unwrap()[..], &plain[..]);
    }

    #[test]
    fn only_a_graphql_mutation_changes_anything() {
        for read in [
            "query { viewer { login } }",
            "{ repository(owner: \"o\", name: \"r\") { id } }",
            "# Look.\nquery Q($m: String) { search(query: $m) { issueCount } }",
        ] {
            assert!(!changes(read), "{read}");
        }
        for change in [
            "mutation { addStar(input: {}) { clientMutationId } }",
            "query A { viewer { login } } mutation B { x }",
            "subscription { x }",
            // What a parser might take for a string, or skip.
            "query { x(a: \"\"\" \" \"\"\") } mutation { y }",
            "query { a } \u{feff}mutation { b }",
            "query { a } émutation { b }",
            // Not a change, but counted as one, which is only asked about.
            "{ repository(owner: \"o\", name: \"mutation\") { id } }",
        ] {
            assert!(changes(change), "{change}");
        }
        let url = reqwest::Url::parse("https://api.github.com/graphql").unwrap();
        let read = br#"{"query": "query { viewer { login } }"}"#;
        assert!(api_action(&Method::POST, &url, read).is_none());
        let change = br#"{"query": "mutation { addStar(input: {}) { x } }"}"#;
        let action = api_action(&Method::POST, &url, change).unwrap();
        assert!(action.scope.contains("addStar"), "{}", action.scope);
        let url = reqwest::Url::parse("https://api.github.com/repos/o/r/pulls").unwrap();
        let action = api_action(&Method::POST, &url, br#"{"title": "Fix"}"#).unwrap();
        assert_eq!(action.scope, "POST https://api.github.com/repos/o/r/pulls");
        assert_eq!(action.arguments["body"]["title"], "Fix");
        assert!(writes(Part::Api, &Method::DELETE, "/repos/o/r"));
        assert!(!writes(Part::Api, &Method::GET, "/repos/o/r"));
        assert!(!writes(
            Part::Site,
            &Method::POST,
            "/o/r.git/git-upload-pack"
        ));
        assert!(writes(
            Part::Site,
            &Method::POST,
            "/o/r.git/git-receive-pack"
        ));
    }

    /// GitHub's API, standing in: what it was sent, as method, path, length
    /// and body.
    async fn github_api() -> (String, Arc<Mutex<Vec<String>>>) {
        let heard: Arc<Mutex<Vec<String>>> = Arc::default();
        let kept = heard.clone();
        let app = Router::new().fallback(move |request: Request| {
            let kept = kept.clone();
            async move {
                let (parts, body) = request.into_parts();
                let length = parts.headers.get(header::CONTENT_LENGTH);
                let length = length.and_then(|value| value.to_str().ok()).unwrap_or("-");
                let line = format!("{} {} {length}", parts.method, parts.uri.path());
                let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                let body = String::from_utf8_lossy(&body);
                kept.lock().unwrap().push(format!("{line} {body}"));
                "{}"
            }
        });
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (url, heard)
    }

    /// The gate in `work`, going by a turn on the GitHub at `site`. Its
    /// reviewer cannot be reached: what these tests send needs none.
    async fn gate(work: &Path, site: &str) -> Gate {
        let gate = Gate::start(work).await.unwrap();
        let client = RunnerClient::new("http://127.0.0.1:9", "run", "token").unwrap();
        let model = RunModel {
            tokens: client,
            http: runner_core::model::http().unwrap(),
            run_id: "test".into(),
            model: "gpt-test".into(),
            effort: None,
            log: None,
        };
        gate.turn(Turn {
            github: github(site),
            model,
            workspace: work.into(),
            repo: "https://github.com/o/r".into(),
            branch: "main".into(),
            said: Said::default(),
            instructions: None,
            reviewer: None,
        });
        gate
    }

    /// A request for GitHub's API, as `gh` sends one.
    fn to_api(method: &str, path: &str, headers: &[(&str, String)], body: &str) -> Request {
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "api.github.com");
        for (name, value) in headers {
            request = request.header(*name, value);
        }
        request.body(Body::from(body.to_owned())).unwrap()
    }

    #[tokio::test]
    async fn github_gets_what_was_checked_and_nothing_else() {
        let work = tempfile::tempdir().unwrap();
        let (site, heard) = github_api().await;
        let gate = gate(work.path(), &site).await;
        let turn = lock(&gate.shared.turn).clone().unwrap();
        let send = async |request: Request| match gate.shared.forward(&turn, request).await {
            Ok(response) | Err(response) => response.status().as_u16(),
        };

        // A header that makes it another method is refused, whatever the
        // request's own, a read too.
        for (method, name) in [
            ("POST", "X-HTTP-Method-Override"),
            ("GET", "X-HTTP-Method"),
            ("GET", "X-Method-Override"),
        ] {
            let request = to_api(method, "/repos/o/r", &[(name, "DELETE".into())], "");
            assert_eq!(send(request).await, 400, "{method} {name}");
        }

        // GraphQL comes posted, as one JSON object, and goes on as it was
        // read: here the last of two queries, which is only a read.
        let twice =
            r#"{"query": "mutation { deleteRepository }", "query": "query { viewer { login } }"}"#;
        let length = [("content-length", twice.len().to_string())];
        assert_eq!(send(to_api("POST", "/graphql", &length, twice)).await, 200);
        for (method, body) in [
            ("POST", r#"[{"query": "mutation { x }"}]"#),
            ("POST", "mutation { x }"),
            ("GET", ""),
        ] {
            let request = to_api(method, "/graphql?query=mutation%7Bx%7D", &[], body);
            assert_eq!(send(request).await, 400, "{method} {body}");
        }
        let sent = r#"{"query":"query { viewer { login } }"}"#;
        let heard = heard.lock().unwrap().clone();
        assert_eq!(
            heard,
            [format!("POST /api/v3/graphql {} {sent}", sent.len())]
        );
    }
}
