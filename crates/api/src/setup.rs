//! The user's own setup, which runs in the cloud use as runs on the Mac do:
//! their standing instructions, their skills and their MCP servers. The app
//! keeps the server's copy in step with the files on the Mac. A run in the
//! cloud may change it too, once the user allows each change, and the app
//! then makes the same change on the Mac ([`SetupChange`]).
//!
//! The values that the servers' `${NAME}`s stand for, and the cloud's own
//! sign-ins to servers, go in and never come out: a pod reaches a web server
//! only through the server, which adds them ([`pass`]). A server that is a
//! command stays on the Mac.

use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderName, header};
use axum::response::{IntoResponse, Response};
use runner_core::event::{Answer, Answerer, Event, Place};
use runner_core::mcp::{self, Allowed, Server};
use runner_core::public::Unreached;
use runner_core::setup::{self, Change};
use runner_core::skills;
use serde::{Deserialize, Serialize};

use crate::{Code, Error, Result, Run, automation};

/// The largest setup a server keeps: skills are text, and every request of
/// every run in the cloud carries the instructions.
const MAX: usize = 4 << 20;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Setup {
    /// The standing instructions, for every project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Personal instructions for tool reviews only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<String>,
    /// Wait for a usage reset instead of ending the turn.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_resume: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<SkillFiles>,
    /// The user's own servers, as `mcp.json` has them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub servers: BTreeMap<String, Server>,
}

/// One skill: the files in its folder, `SKILL.md` among them, by path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillFiles {
    pub name: String,
    pub files: BTreeMap<String, String>,
}

/// The setup as the app gives it, with the values the servers' `${NAME}`s
/// stand for.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct PushSetup {
    pub setup: Setup,
    #[serde(default)]
    pub values: BTreeMap<String, String>,
}

impl std::fmt::Debug for PushSetup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PushSetup")
            .field("setup", &self.setup)
            .field("values", &self.values.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// What the server holds of the setup, as the app and its runners see it:
/// never a value or a sign-in itself.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SetupStatus {
    pub setup: Setup,
    /// The names of the values it holds.
    #[serde(default)]
    pub values: Vec<String>,
    /// The addresses of the servers it has a sign-in to.
    #[serde(default)]
    pub signed_in: Vec<String>,
}

/// The user's setup as a runner gets it: what its agent and reviewer may be told, and
/// nothing that signs a server in. A whole [`Server`] never goes to a pod: a
/// key can be written straight into its headers, address, args or `env`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RunnerSetup {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_resume: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<SkillFiles>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub servers: BTreeMap<String, RunnerServer>,
    /// The names of the values the server holds.
    #[serde(default)]
    pub values: Vec<String>,
}

/// One of the user's servers, as a runner knows it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerServer {
    /// A web server's address, without user, password or query, to show.
    /// None for a command, which runs on the Mac alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// The name of the program a command runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    #[serde(default)]
    pub disabled: bool,
    /// Whether that is so as the project of the run does without it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub left_out: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_timeout_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
    /// Whether the cloud has a sign-in to it.
    #[serde(default)]
    pub signed_in: bool,
}

impl RunnerSetup {
    /// What `run` gets of it, whose project uses the `allowed` servers. The
    /// project conversation has no workspace or connected tools.
    pub fn for_run(mut self, run: &Run, allowed: &Allowed) -> Self {
        if run.coordinator {
            return Self {
                instructions: self.instructions,
                auto_resume: self.auto_resume,
                ..Self::default()
            };
        }
        for (name, server) in &mut self.servers {
            server.left_out = !allowed.has(name);
            server.disabled |= server.left_out;
        }
        self
    }

    /// What a runner gets of `setup`, whose `values` and sign-ins (by
    /// address) only the server holds.
    pub fn of(setup: &Setup, values: &BTreeMap<String, String>, signed_in: &[String]) -> Self {
        let servers = setup.servers.iter().map(|(name, server)| {
            let address = server.url.as_deref().map(|url| {
                // As written: a value filled into its path is no runner's.
                let filled = mcp::address(server, values).map(|(url, _)| url);
                let signed = filled.as_ref().is_ok_and(|url| signed_in.contains(url));
                (shown(url), signed)
            });
            let program = server.command.as_deref().map(program);
            let known = RunnerServer {
                signed_in: address.as_ref().is_some_and(|(_, signed)| *signed),
                address: address.map(|(shown, _)| shown),
                program: program.filter(|_| server.url.is_none()),
                disabled: server.disabled,
                left_out: false,
                startup_timeout_seconds: server.startup_timeout_seconds,
                timeout_seconds: server.timeout_seconds,
            };
            (name.clone(), known)
        });
        Self {
            instructions: setup.instructions.clone(),
            reviewer: setup.reviewer.clone(),
            auto_resume: setup.auto_resume,
            skills: setup.skills.clone(),
            servers: servers.collect(),
            values: values.keys().cloned().collect(),
        }
    }
}

/// `url` as written, without what may sign it in: a user, a password, a
/// query or a fragment.
fn shown(url: &str) -> String {
    let url = url.split(['?', '#']).next().unwrap_or_default();
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = authority.rsplit('@').next().unwrap_or(authority);
    match scheme {
        "" => format!("{host}{path}"),
        scheme => format!("{scheme}://{host}{path}"),
    }
}

/// The name of the program `command` runs, without the folders it is in.
pub fn program(command: &str) -> String {
    let name = command.rsplit('/').next().unwrap_or(command);
    name.split_whitespace()
        .next()
        .unwrap_or_default()
        .to_owned()
}

/// A change a run in the cloud made, which the app has yet to make on the
/// Mac. Numbered in the order they were made.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SetupChange {
    pub id: i64,
    pub change: Change,
}

/// A runner's request to make `change`, which the server makes only for a
/// call of the run that asked for it and that the user allowed, once.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MakeChange {
    pub change: Change,
}

/// The cloud's own sign-in to the server at `url`, made in the app: rmcp's
/// saved credentials, as JSON.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushSignIn {
    pub url: String,
    pub sign_in: String,
}

impl std::fmt::Debug for PushSignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PushSignIn")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

/// Forget the cloud's sign-in to the server at `url`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgetSignIn {
    pub url: String,
}

/// Where a pod's call to one of the user's web servers goes, with the
/// headers that sign it in. Only the server ever has this.
#[derive(Clone)]
pub struct Relay {
    pub url: String,
    pub headers: Vec<(String, String)>,
    /// The only addresses its host may be reached at, if they were checked:
    /// on the public internet, where a run may send the server.
    pub pinned: Vec<std::net::SocketAddr>,
}

impl Setup {
    /// This setup, or what is wrong with it.
    pub fn checked(self) -> Result<Self> {
        let bad = |message: String| Error::new(Code::BadRequest, message);
        if let Some(text) = &self.reviewer {
            runner_core::review::check_settings(text).map_err(|error| bad(error.to_string()))?;
        }
        for (name, server) in &self.servers {
            mcp::check_name(name).map_err(|error| bad(format!("{error:#}")))?;
            server
                .check()
                .map_err(|error| bad(format!("The server {name}: {error:#}")))?;
        }
        for skill in &self.skills {
            skills::check_name(&skill.name).map_err(|error| bad(format!("{error:#}")))?;
            let plain = |path: &String| {
                !path.is_empty()
                    && !path.starts_with('/')
                    && path
                        .split('/')
                        .all(|part| !part.is_empty() && part != "." && part != "..")
            };
            if !skill.files.contains_key("SKILL.md") || !skill.files.keys().all(plain) {
                return Err(bad(format!(
                    "The skill {} is not a folder of files with a SKILL.md.",
                    skill.name
                )));
            }
        }
        if serde_json::to_vec(&self).map_or(0, |all| all.len()) > MAX {
            return Err(bad(format!("The setup is larger than {} MB.", MAX >> 20)));
        }
        Ok(self)
    }

    /// Make `change`, which a run in the cloud asked for. What needs the
    /// user's browser or the Mac cannot be made here.
    pub fn apply(&mut self, change: &Change) -> anyhow::Result<()> {
        use anyhow::{Context as _, bail};
        match change {
            Change::AddServer { name, server } => {
                mcp::check_name(name)?;
                server.check()?;
                self.servers.insert(name.clone(), server.clone());
            }
            Change::RemoveServer { name } => {
                self.servers
                    .remove(name)
                    .with_context(|| format!("there is no server named {name}"))?;
            }
            Change::SwitchServer { name, on } => {
                let server = self.servers.get_mut(name);
                server
                    .with_context(|| format!("there is no server named {name}"))?
                    .disabled = !on;
            }
            Change::Remember { text } => {
                let now = self.instructions.as_deref().unwrap_or_default();
                self.instructions = Some(setup::remembered(now, text));
            }
            Change::Forget { text } => {
                let now = self.instructions.as_deref().unwrap_or_default();
                let left = setup::forgotten(now, text)
                    .context("the standing instructions have no such paragraph")?;
                self.instructions = Some(left).filter(|left| !left.trim().is_empty());
            }
            Change::WriteSkill {
                name,
                description,
                text,
                files,
            } => {
                skills::check_name(name)?;
                let mut all = files.clone();
                all.insert("SKILL.md".into(), skills::skill_md(name, description, text));
                self.skills.retain(|skill| skill.name != *name);
                self.skills.push(SkillFiles {
                    name: name.clone(),
                    files: all,
                });
                self.skills.sort_by(|a, b| a.name.cmp(&b.name));
            }
            Change::RemoveSkill { name } => {
                let before = self.skills.len();
                self.skills.retain(|skill| skill.name != *name);
                if self.skills.len() == before {
                    bail!("there is no skill named {name}");
                }
            }
            Change::CreateAutomation(_) => bail!("Automations are not part of the synced setup."),
            Change::Connect { .. }
            | Change::SignIn { .. }
            | Change::SetDefaults { .. }
            | Change::AllowCommand { .. }
            | Change::ForgetCommand { .. } => bail!("{}", cloud_refuses()),
        }
        Ok(())
    }
}

/// Why a runner cannot reach the server `name`.
pub fn no_server(name: &str) -> String {
    format!("The user has no web server named {name} that is switched on.")
}

/// Why a run in the cloud cannot make some changes.
pub fn cloud_refuses() -> &'static str {
    "This change is made in the app, under Plugins or Settings: it needs the user's browser or \
     this Mac, which a run in the cloud cannot reach."
}

/// A cloud automation stays on the server. Resolve the same settings the
/// user saw before consuming their approval, even if the run has changed.
/// `project` is the saved one it is in.
pub fn approved(
    run: &Run,
    project: Option<&str>,
    events: &[Event],
    change: &Change,
) -> Result<(Vec<String>, Option<automation::Change>)> {
    let spec = match change {
        Change::CreateAutomation(schedule) => {
            Some(automation::Spec::in_cloud(schedule, run, project)?)
        }
        _ if run.coordinator => {
            return Err(Error::new(Code::Forbidden, setup::ONLY_SCHEDULES));
        }
        _ => None,
    };
    let scope = spec.as_ref().map(|spec| spec.scope(Place::Cloud));
    let calls = allowed(events, change, scope.as_deref());
    if calls.is_empty() {
        return Err(not_allowed());
    }
    Ok((calls, spec.map(automation::Change::create)))
}

/// The calls in `events` that asked for exactly `change` and that the user
/// allowed, latest first: only their own answer to that very call counts,
/// and none in what they undid.
pub fn allowed(events: &[Event], change: &Change, scope: Option<&str>) -> Vec<String> {
    // What the user undid counts for nothing.
    let events = &runner_core::event::kept(events)[..];
    let mut found = Vec::new();
    for (at, event) in events.iter().enumerate().rev() {
        let Event::Assistant { calls, .. } = event else {
            continue;
        };
        let asking = calls.iter().filter(|call| call.name == setup::CHANGE);
        for call in asking {
            let same = setup::parse(call).is_ok_and(|asked| asked == *change);
            if same && answered(&events[at + 1..], &call.id, scope) {
                found.push(call.id.clone());
            }
        }
    }
    found
}

/// Whether the user said yes when asked about the call `call_id`, in
/// `events`, which follow the reply that made it.
fn answered(events: &[Event], call_id: &str, scope: Option<&str>) -> bool {
    let mut asked = false;
    for event in events {
        match event {
            Event::Asked {
                call_id: id,
                tool,
                scope: shown,
                ..
            } if id == call_id => {
                asked = tool == setup::CHANGE && scope.is_none_or(|scope| scope == shown);
            }
            Event::Answered {
                call_id: id,
                answer,
                by: Answerer::User,
                ..
            } if id == call_id && asked => return *answer != Answer::No,
            Event::User { .. } if asked => return false,
            _ => {}
        }
    }
    false
}

/// Why a runner may not make a change.
pub fn not_allowed() -> Error {
    Error::new(
        Code::Forbidden,
        "The user has not allowed this change in this run.",
    )
}

/// The client that passes pods' calls on. What it sends holds secrets, so it
/// follows no redirect.
static WEB: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(30))
        .build()
        .expect("a plain client")
});

/// What of a pod's request, or a server's answer, is passed on: what MCP's
/// streamable HTTP needs, and never the pod's own token.
const PASSED: [HeaderName; 5] = [
    header::CONTENT_TYPE,
    header::ACCEPT,
    HeaderName::from_static("mcp-session-id"),
    HeaderName::from_static("mcp-protocol-version"),
    HeaderName::from_static("last-event-id"),
];
const ANSWERED: [HeaderName; 4] = [
    header::CONTENT_TYPE,
    header::CACHE_CONTROL,
    header::WWW_AUTHENTICATE,
    HeaderName::from_static("mcp-session-id"),
];

/// Pass a pod's `request` on to the server `relay` says, and its answer back.
pub(crate) async fn pass(relay: Relay, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let web = match pinned(&relay) {
        Ok(web) => web,
        Err(error) => return error.into_response(),
    };
    let mut forwarded = web.request(parts.method, &relay.url);
    for (name, value) in &parts.headers {
        if PASSED.contains(name) {
            forwarded = forwarded.header(name, value);
        }
    }
    for (name, value) in &relay.headers {
        forwarded = forwarded.header(name, value);
    }
    // Whole, with its length, as some servers take no other: a message is
    // small.
    let Ok(body) = axum::body::to_bytes(body, MAX).await else {
        return Error::new(Code::BadRequest, "The request could not be read.").into_response();
    };
    let answer = match forwarded.body(body).send().await {
        Ok(answer) => answer,
        Err(error) => {
            let message = format!("The server could not reach it: {}", cause(&error));
            return Error::new(Code::Unavailable, message).into_response();
        }
    };
    let mut response = Response::builder().status(answer.status().as_u16());
    for (name, value) in answer.headers() {
        if ANSWERED.contains(name) {
            response = response.header(name, value);
        }
    }
    let body = Body::from_stream(answer.bytes_stream());
    response.body(body).unwrap_or_else(|_| {
        Error::new(Code::Internal, "The answer could not be passed on.").into_response()
    })
}

/// The addresses the host of the server `name`, at `url`, has now, all on the
/// public internet unless `private` allows others: a run must not reach the
/// cluster, the cloud's own services or the server's machine through here.
/// The call goes to these alone.
pub async fn reachable(name: &str, url: &str, private: bool) -> Result<Vec<std::net::SocketAddr>> {
    let bad = |message: String| Error::new(Code::BadRequest, message);
    let url = reqwest::Url::parse(url).map_err(|_| bad(format!("{name} has no address.")))?;
    runner_core::public::addresses(&url, private)
        .await
        .map_err(|unreached| match unreached {
            Unreached::NotFound(host) => Error::new(
                Code::Unavailable,
                format!("Could not find {host}, the host of {name}."),
            ),
            Unreached::Private(host) => bad(format!(
                "{host}, the host of {name}, is not on the public internet, so runs in the \
                 cloud cannot reach it."
            )),
            Unreached::NoHost => bad(format!("{name}'s address names no host.")),
        })
}

/// The client that reaches `relay`'s host at its pinned addresses alone.
fn pinned(relay: &Relay) -> Result<reqwest::Client> {
    let host = reqwest::Url::parse(&relay.url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned));
    match (host, relay.pinned.is_empty()) {
        (_, true) => Ok(WEB.clone()),
        (Some(host), false) => reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(30))
            .resolve_to_addrs(&host, &relay.pinned)
            .build()
            .map_err(Error::internal),
        (None, false) => Err(Error::new(Code::BadRequest, "The address names no host.")),
    }
}

fn cause(error: &reqwest::Error) -> String {
    let mut error: &dyn std::error::Error = error;
    while let Some(under) = error.source() {
        error = under;
    }
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_the_user_undid_is_not_allowed() {
        use runner_core::event::Call;
        let call = Call {
            id: "c1".into(),
            name: setup::CHANGE.into(),
            arguments: serde_json::json!({"change": "remember", "text": "Indent with tabs."}),
        };
        let change = Change::Remember {
            text: "Indent with tabs.".into(),
        };
        let mut events = vec![
            Event::user("Remember that I use tabs"),
            Event::Assistant {
                text: String::new(),
                calls: vec![call],
                usage: Default::default(),
                compacted: false,
                paused: false,
                native: Default::default(),
            },
            Event::Asked {
                call_id: "c1".into(),
                tool: setup::CHANGE.into(),
                scope: "Indent with tabs.".into(),
                reason: "Add this?".into(),
                reviewer: None,
                secrets: Vec::new(),
            },
            Event::Answered {
                call_id: "c1".into(),
                answer: Answer::Once,
                by: Answerer::User,
                reason: None,
            },
        ];
        assert_eq!(allowed(&events, &change, None), ["c1"]);
        assert!(allowed(&events, &change, Some("other settings")).is_empty());
        events.push(Event::Undone {
            from: 1,
            files: Vec::new(),
            tree: None,
        });
        assert!(allowed(&events, &change, None).is_empty());
        events.push(Event::Redone);
        assert_eq!(allowed(&events, &change, None), ["c1"]);
    }

    #[tokio::test]
    async fn only_the_public_internet_is_reached() {
        for url in [
            "http://localhost:9/mcp",
            "http://127.0.0.1:9/mcp",
            "http://169.254.169.254/latest/meta-data",
            "http://10.1.2.3/mcp",
            "http://[::1]:9/mcp",
            "http://[fe80::1]/mcp",
            "http://[::ffff:169.254.169.254]/mcp",
        ] {
            let refused = reachable("notes", url, false).await.unwrap_err();
            assert_eq!(refused.code, Code::BadRequest, "{url}: {refused:?}");
            assert!(
                refused.message.contains("not on the public internet"),
                "{url}"
            );
            assert!(reachable("notes", url, true).await.is_ok(), "{url}");
        }
        let pinned = reachable("notes", "https://140.82.112.3/mcp", false).await;
        assert_eq!(pinned.unwrap(), ["140.82.112.3:443".parse().unwrap()]);
    }
}
