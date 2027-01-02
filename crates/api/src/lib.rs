//! The one contract between the desktop app, the server and the runners in
//! pods: plain HTTP and JSON. [`routes`] names every route, [`router`] serves
//! them from any [`Server`], and [`Client`] and [`RunnerClient`] call them.
//!
//! The rules the types cannot say:
//!
//! - **Callers.** The app sends the install token. A runner sends its pod's own
//!   token and reaches only its own run, which the router checks. A runner may
//!   act only while it is its run's latest [`Runner`] and the run is running:
//!   the server checks this in the same step as each change and otherwise
//!   answers [`Code::Replaced`], after which the runner must stop.
//! - **Looking back.** Of other runs, a runner learns only what its agent looks
//!   for in those on the same repository ([`RunnerClient::look_back`]).
//! - **Projects** follow the run's repository, not its branch. A runner gets
//!   its notes and whether it coordinates. An action needs the user's own
//!   answer or a server-side review, and takes effect at most once.
//! - **Waiting.** A runner whose run is no longer running may ask for what is
//!   next ([`RunnerClient::next`]) instead of going away. From then on the
//!   user's next message, answer or Stop is for that same runner. The server
//!   tells it to go once it has waited long enough, or when another runner
//!   needs its room. With no runner waiting, the run gets a new one, and the
//!   one before is stopped. A waiting runner that turns out to be gone is
//!   replaced the same way, without a word to the user.
//! - **Commands** the agent left running go on beside a waiting runner, and end
//!   with it. The runner says which there are ([`LeftRunning`]), also between
//!   turns. Stop while the run is idle lets the runner go, and them with it.
//! - **A runner that goes away** without ending its run leaves it interrupted,
//!   with [`Run::problem`] saying why. The launcher tells the server through
//!   [`Ended`]. The user's next message starts a new runner.
//! - **A deleted run** is gone at once, with all it saved. Its runner is
//!   stopped and its disk deleted after that, and whatever the runner still
//!   asks for is answered [`Code::Replaced`].
//! - **The model** of a run is read as each turn starts, so a change made
//!   while its runner is at work counts from the next one.
//! - **Events** are numbered from 1 without gaps, and only ever added by a
//!   runner or a server-side review. The user's message waits until the runner
//!   takes it, or the user takes a message back. Changes to one run happen one
//!   at a time.
//! - **Saving** is safe to repeat. Each [`Save`] names `after`, the last event
//!   the runner knows is saved. If that is the run's last event, the change is
//!   made. If there are more, they can only be from this same save, sent
//!   before and its reply lost: if they are what it saves
//!   ([`Change::repeated`]), the server answers as it did then and changes
//!   nothing; otherwise [`Code::Conflict`].
//! - `finish` with `done`, and `wait`, end or idle nothing if the user wrote in
//!   the meantime: those inputs are saved and returned instead.
//! - **Images** go with the message or the save that names them, as
//!   [`Picture`]s, and are saved in the same step. The events hold only what
//!   each [`Image`] is, and whoever shows one asks for its bytes by its id,
//!   which is made from them and so never means another. A server keeps
//!   nothing but what [`Picture::kept`] takes, and no image without an event
//!   that names it. They go with their run.
//! - **Answers** from the app are always the user's. Only an ordinary runner
//!   saves its reviewer's answers, and it can never save the user's.
//! - **A question** to the user stays open, as [`Run::asks`] says, until they
//!   answer or write to the agent instead, or the agent goes on without them.
//!   What subagents save does not change that, nor does a runner that goes
//!   away: the answer then starts a new one.
//! - **Watching** a run sends the events after `after`, then what is waiting
//!   (always, even if nothing), then the reply so far as one piece of live
//!   text, then each change. Live text only ever follows the last event sent.
//! - **Errors.** [`Code::Unavailable`] means nothing was done, so anything may
//!   be sent again. With no complete reply, send again only what is safe to
//!   repeat. In particular, do not resend a message, the taking back of one,
//!   live text, or a Slack check or change. Any other code answers the same
//!   every time.
//! - The desktop hands off refresh tokens through `PUT /v1/login` for
//!   ChatGPT, `PUT /v1/claude/login` for Claude Code and `PUT /v1/copilot/login`
//!   for GitHub Copilot. After that, only the server refreshes. A runner can
//!   only get an access token for the active turn's provider or the provider
//!   of a working subagent.
//! - **The user's setup**, as the app keeps it on the Mac, goes in with
//!   `PUT /v1/setup`. The values its servers' `${NAME}`s stand for, and the
//!   cloud's sign-ins to servers, never come out: a runner's call to one of
//!   the user's web servers goes through the server, which adds them. A
//!   runner changes the setup only as the user allowed a call of its run to,
//!   and the app makes the same change on the Mac.
//! - **A repository's environment** goes in with `PUT /v1/environments`. Its
//!   secrets come out only to a runner of a run on that repository, with
//!   [`Loaded`].
//! - The GitHub token goes in with `PUT /v1/github` and comes out only to a
//!   runner in charge of its run, with [`Loaded`], which adds it to what its
//!   agent's commands send GitHub, once a change is allowed, and to the user's
//!   app, which lists and clones repositories with it.
//! - **Slack** tokens go from the app to the server for a check or a change.
//!   Neither the app nor a runner can read them back.

pub mod automation;
mod client;
#[cfg(feature = "test-server")]
pub mod contract;
mod environments;
mod error;
#[cfg(feature = "test-server")]
mod memory;
mod moving;
pub mod pod;
pub mod project;
pub mod routes;
mod server;
mod setup;
pub mod slack;
#[cfg(feature = "test-server")]
pub mod testing;
pub mod work;

use std::collections::BTreeMap;
use std::time::Duration;

use runner_core::event::{Answer, Answerer, Event, Image, Live, Outcome, Sender, is_report};
use runner_core::github::GitHub;
use runner_core::picture::{MAX_IMAGES, Picture};
use serde::{Deserialize, Serialize};

pub use client::{Client, RunnerClient, Told};
pub use environments::{
    Environment, EnvironmentStatus, ForgetEnvironment, PushEnvironment, repository,
};
pub use error::{Code, Error};
pub use moving::{
    ANSWER_FIRST, MoveIn, MoveOut, MovedOut, Packed, WAKE_TIME, gone_from, moved_away,
    waits_for_answer,
};
pub use runner_core::model::{Allowance, Limits};
pub use runner_core::pack::Pack;
pub use runner_core::picture::Message;
pub use server::{Caller, Ended, Json, Launcher, NoRoom, Server, json, lines, message_to, router};
pub use setup::{
    ForgetSignIn, MakeChange, PushSetup, PushSignIn, Relay, RunnerServer, RunnerSetup, Setup,
    SetupChange, SetupStatus, SkillFiles, allowed, approved, cloud_refuses, no_server, not_allowed,
    program, reachable,
};

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// How long the server holds a runner's request for Stop, or for what is
/// next, open before answering that nothing happened yet.
pub const STOP_POLL: Duration = Duration::from_secs(20);

/// How often a stream sends a blank line when there is nothing else to send.
pub const HEARTBEAT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub title: String,
    /// Assigned at creation, never by changing a run's title or setup.
    #[serde(default)]
    pub coordinator: bool,
    /// The project it was started for, where its repository doesn't say: one
    /// without a repository, or a project's conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Whether its last task came from the project's conversation, which hears
    /// how it ends.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delegated: bool,
    /// A Git repository by its https URL, or empty with `branch` when the
    /// run starts in an empty workspace.
    pub repo: String,
    pub branch: String,
    pub model: String,
    /// How hard its model thinks, as the provider names the level, or None for as
    /// it does by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub status: Status,
    /// The call its agent asks the user about, until they answer. Its
    /// subagents may be at work meanwhile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asks: Option<String>,
    /// Why its runner went away, for the user, if it is interrupted.
    #[serde(default)]
    pub problem: Option<String>,
    /// The commands its agent left running, each in a line.
    #[serde(default)]
    pub commands: Vec<String>,
    /// What the user calls its subagents, by the calls that started them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub subagent_names: BTreeMap<String, String>,
    /// Milliseconds since 1970.
    pub updated_at: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Running,
    /// Idle until the user answers the question it [`Run::asks`].
    Asking,
    Done,
    Stopped,
    Limit,
    Failed,
    /// Its runner went away while it was running.
    Interrupted,
    /// It moved to the user's Mac, and goes on there.
    Moved,
}

impl From<&Outcome> for Status {
    fn from(outcome: &Outcome) -> Self {
        match outcome {
            Outcome::Done => Self::Done,
            Outcome::Stopped => Self::Stopped,
            Outcome::Limit => Self::Limit,
            Outcome::Failed { .. } => Self::Failed,
        }
    }
}

impl Status {
    /// How a run is, in words, when it is not simply done. `asks` says whether
    /// it asks the user something, which it may do while it runs.
    pub fn words(self, asks: bool) -> Option<&'static str> {
        match self {
            Self::Running if !asks => Some("working"),
            Self::Running | Self::Asking => Some("needs your answer"),
            Self::Failed => Some("failed"),
            Self::Interrupted => Some("stopped unexpectedly"),
            Self::Limit => Some("stopped, as it kept repeating itself"),
            Self::Stopped => Some("stopped"),
            Self::Moved => Some("moved"),
            Self::Done => None,
        }
    }

    /// Whether a project's conversation that is like this goes on with how the
    /// work it gave a run ended. One that was stopped or failed waits for the
    /// user.
    pub fn goes_on(self) -> bool {
        matches!(self, Self::Running | Self::Asking | Self::Done)
    }
}

/// What the user is to hear of a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum News {
    Asks,
    Done,
    Failed,
    Interrupted,
    Limit,
}

impl News {
    /// What there is to hear, if anything: `before` and `now` say how it was
    /// and is, and whether it asks the user something. It has to have been at
    /// work, and then to end by itself or to ask what it did not ask already.
    pub fn of(before: (Status, bool), now: (Status, bool)) -> Option<Self> {
        let ((Status::Running, asked), (status, asks)) = (before, now) else {
            return None;
        };
        match status {
            // Told when it asked, while its subagents went on.
            _ if asks => (!asked).then_some(Self::Asks),
            Status::Done => Some(Self::Done),
            Status::Failed => Some(Self::Failed),
            Status::Interrupted => Some(Self::Interrupted),
            Status::Limit => Some(Self::Limit),
            // The user stopped or moved it, or it is still at work.
            Status::Asking | Status::Stopped | Status::Moved | Status::Running => None,
        }
    }

    /// Whether the conversation that gave a run its work tells the user this.
    /// What a run asks or was cut off at, they hear from the run itself.
    pub fn is_reported(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Limit)
    }

    pub fn words(self) -> &'static str {
        match self {
            Self::Asks => "Needs your answer.",
            Self::Done => "Done.",
            Self::Failed => "Failed.",
            Self::Interrupted => "Stopped unexpectedly.",
            Self::Limit => "Stopped, as it kept repeating the same step.",
        }
    }

    /// The same with what the run `says`: what it wants to do, what it answered
    /// or why it ended. One that was cut off has said nothing to that.
    pub fn told(self, says: Option<&str>) -> String {
        let words = self.words();
        match says.filter(|_| self != Self::Interrupted) {
            // It often starts with the same words.
            Some(says) if says.starts_with(words.trim_end_matches('.')) => says.into(),
            Some(says) => format!("{words} {says}"),
            None => words.into(),
        }
    }
}

/// A run to start. The client chooses its id, so that sending it again makes
/// no second run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewRun {
    pub id: String,
    /// Leave both `repo` and `branch` empty to start without a checkout.
    pub repo: String,
    pub branch: String,
    pub prompt: String,
    /// Those that come with the prompt, which may then be empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Picture>,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// The project it is for, if it has no repository to say so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

impl NewRun {
    pub fn new(repo: &str, branch: &str, prompt: &str, model: &str) -> Self {
        Self {
            id: uuid::Uuid::now_v7().to_string(),
            repo: repo.into(),
            branch: branch.into(),
            prompt: prompt.into(),
            images: Vec::new(),
            model: model.into(),
            effort: None,
            project: None,
        }
    }

    /// What its agent is to read first.
    pub fn message(&self) -> Message {
        Message {
            text: self.prompt.clone(),
            images: self.images.clone(),
        }
    }

    /// This run trimmed, or what is wrong with it. Every server checks a new
    /// run with this.
    pub fn checked(self) -> Result<Self> {
        let bad = |message: &str| Err(Error::new(Code::BadRequest, message));
        let (repo, branch, model) = (self.repo.trim(), self.branch.trim(), self.model.trim());
        if uuid::Uuid::parse_str(&self.id).is_err() {
            return bad("The run's id must be a UUID.");
        }
        if !repo.is_empty() || !branch.is_empty() {
            check_place(repo, branch)?;
            if self.project.is_some() {
                return bad("A run on a repository is in the project of that.");
            }
        }
        if self.prompt.trim().is_empty() && self.images.is_empty() {
            return bad("Say what you want done.");
        }
        let Message { text, images } = checked(self.message())?;
        if !valid_model(model) {
            return bad("Choose a model.");
        }
        let effort = self.effort.as_deref().map(str::trim);
        if effort.is_some_and(|effort| !plain(effort)) {
            return bad("Choose how hard the model thinks.");
        }
        Ok(Self {
            repo: repo.into(),
            branch: branch.into(),
            prompt: text,
            images,
            model: model.into(),
            effort: effort.map(Into::into),
            ..self
        })
    }
}

fn plain(text: &str) -> bool {
    !text.is_empty() && !text.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Whether a run could work on `branch` of `repo`.
pub(crate) fn check_place(repo: &str, branch: &str) -> Result<()> {
    let bad = |message: &str| Err(Error::new(Code::BadRequest, message));
    let host = repo
        .strip_prefix("https://")
        .and_then(|rest| rest.split('/').next());
    if !plain(repo) || host.is_none_or(str::is_empty) || repo.len() > 2048 {
        return bad("The repository must be a Git address starting with https://.");
    }
    if !plain(branch) || branch.starts_with('-') || branch.contains("..") {
        return bad("That is not a branch name.");
    }
    Ok(())
}

fn valid_model(model: &str) -> bool {
    plain(model) && runner_core::model::valid_id(model)
}

/// What to change about a run. What is left out stays as it is.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeRun {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// For its turns from the next one on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// How hard the model thinks, from the next turn on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent: Option<SubagentName>,
}

/// What the user calls the subagent that the call `call_id` started. An empty
/// name brings back what its agent called it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentName {
    pub call_id: String,
    pub name: String,
}

impl ChangeRun {
    /// This change as it is made, or what is wrong with it.
    pub fn checked(self) -> Result<Self> {
        let title = self.title.map(|text| title(text.trim()));
        let model = self.model.map(|model| model.trim().to_owned());
        let effort = self.effort.map(|effort| effort.trim().to_owned());
        let bad = |message: &str| Err(Error::new(Code::BadRequest, message));
        if title.as_ref().is_some_and(String::is_empty) {
            return bad("Give the run a name.");
        }
        if model.as_ref().is_some_and(|model| !valid_model(model)) {
            return bad("Choose a model.");
        }
        if effort.as_ref().is_some_and(|effort| !plain(effort)) {
            return bad("Choose how hard the model thinks.");
        }
        Ok(Self {
            title,
            model,
            effort,
            subagent: self.subagent,
        })
    }
}

/// A run's title: the first line of its prompt, or of the name the user gave
/// it, shortened.
pub fn title(prompt: &str) -> String {
    const MAX: usize = 80;
    let line = prompt.lines().next().unwrap_or_default().trim();
    if line.chars().count() <= MAX {
        return line.to_owned();
    }
    let short: String = line.chars().take(MAX - 1).collect();
    format!("{}…", short.trim_end())
}

/// `message` as it is left for the agent, or what is wrong with it.
pub(crate) fn checked(message: Message) -> Result<Message> {
    let wrong = |error: anyhow::Error| Error::new(Code::BadRequest, error.to_string());
    message.checked().map_err(wrong)
}

/// What the user says to the question a run waits at. It is always saved
/// as the user's: only a runner's reviewer answers for them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnswerTo {
    pub call_id: String,
    pub answer: Answer,
}

/// Which of the messages the agent has not read the user takes back, as
/// [`Update::Waiting`] had it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unsend {
    /// Where it was among them, from 0. It may be further up by now.
    pub at: usize,
    pub text: String,
}

/// What watching a run reports, in order, as `service::Update` does locally.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Update {
    /// An event was saved, at `at` in milliseconds since 1970 if that is
    /// known. Any live text before it is now part of it, unless it is of a
    /// subagent.
    Saved {
        seq: i64,
        event: Event,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<i64>,
    },
    /// Progress that is not saved yet.
    Live(#[serde(with = "LiveForm")] Live),
    /// The messages the agent has not read yet, with their images only
    /// counted, replacing any reported before. The first of these, which can
    /// be empty, comes once all that was saved before has.
    Waiting(Vec<String>),
}

#[derive(Serialize, Deserialize)]
#[serde(
    remote = "Live",
    tag = "type",
    content = "text",
    rename_all = "snake_case"
)]
enum LiveForm {
    Text(String),
    Thinking(String),
    Restart,
}

/// How much a watcher has been shown of the reply being written: the event
/// it follows, how often it had started again, and how many bytes of its
/// thinking and of its text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Shown {
    pub after: i64,
    pub restarts: i64,
    pub thinking: usize,
    pub text: usize,
}

/// What shows a watcher who saw `shown`, or nothing yet, the reply that
/// follows event `after` as it is now, and how much it is shown then. A watch
/// always starts with the reply so far.
pub fn catch_up(
    shown: Option<Shown>,
    after: i64,
    restarts: i64,
    thinking: &str,
    text: &str,
) -> (Vec<Update>, Shown) {
    let now = Shown {
        after,
        restarts,
        thinking: thinking.len(),
        text: text.len(),
    };
    let rest = |all: &str, from: usize| all.get(from..).map(str::to_owned);
    let mut updates = Vec::new();
    let more = shown.filter(|shown| shown.after == after && shown.restarts == restarts);
    match more.and_then(|shown| Some((rest(thinking, shown.thinking)?, rest(text, shown.text)?))) {
        Some((thinking, text)) => {
            if !thinking.is_empty() {
                updates.push(Update::Live(Live::Thinking(thinking)));
            }
            if !text.is_empty() {
                updates.push(Update::Live(Live::Text(text)));
            }
        }
        None => {
            if shown.is_some_and(|shown| shown.after == after) {
                updates.push(Update::Live(Live::Restart));
            }
            if !thinking.is_empty() {
                updates.push(Update::Live(Live::Thinking(thinking.into())));
            }
            if shown.is_none() || !text.is_empty() {
                updates.push(Update::Live(Live::Text(text.into())));
            }
        }
    }
    (updates, now)
}

/// What the server holds for one subscription. Never the tokens.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginStatus {
    pub signed_in: bool,
    pub account_id: Option<String>,
}

/// A sign-in made on the desktop, handed to the server for good.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushLogin {
    /// For Copilot, the short-lived session token.
    pub access_token: String,
    /// For Copilot, the GitHub OAuth grant, separate from repository access.
    pub refresh_token: String,
    pub id_token: Option<String>,
    /// When the access token expires, in seconds since 1970.
    pub expires_at: i64,
    pub account_id: Option<String>,
}

impl PushLogin {
    pub fn check(&self, provider: runner_core::Provider) -> Result<()> {
        let access = self.access_token.trim();
        let refresh = self.refresh_token.trim();
        if access.is_empty() || refresh.is_empty() {
            let message = "The sign-in needs both an access token and a refresh token.";
            return Err(Error::new(Code::BadRequest, message));
        }
        if provider == runner_core::Provider::Copilot {
            // The pod gets the session. The unsealed account ID appears in login status.
            let account = self.account_id.as_deref().map(str::trim);
            if access == refresh || account == Some(refresh) || account == Some(access) {
                let message = "Keep the Copilot session, GitHub grant and account ID separate.";
                return Err(Error::new(Code::BadRequest, message));
            }
        }
        Ok(())
    }
}

impl std::fmt::Debug for PushLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PushLogin")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// An access token that works for at least another minute. Ask again
/// before each model call rather than keeping it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessToken {
    pub access_token: String,
    pub account_id: Option<String>,
    /// Seconds since 1970.
    pub expires_at: i64,
}

impl std::fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccessToken")
            .field("account_id", &self.account_id)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// What the server holds of the user's access to GitHub. Never the token.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubStatus {
    pub account: Option<GitHubAccount>,
}

/// Whose token it is, and how far it goes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubAccount {
    /// The account's name, such as `octocat`.
    pub login: String,
    /// Whether it is a fine-grained token, which reaches only what the user
    /// chose for it. Any other reaches all that the account does.
    pub limited: bool,
    /// When it expires, in seconds since 1970, if it does.
    pub expires_at: Option<i64>,
}

impl GitHubAccount {
    pub fn of(github: &GitHub, expires_at: Option<i64>) -> Self {
        Self {
            login: github.login.clone(),
            limited: github.limited(),
            expires_at,
        }
    }
}

/// The user's access to GitHub itself, if they gave the server any. Ask
/// again for each use rather than keeping it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LentGitHub {
    pub github: Option<GitHub>,
}

/// A GitHub token for the user's runs, replacing any other.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushGitHub {
    pub token: String,
}

impl PushGitHub {
    /// The token, or why it cannot be one.
    pub fn checked(&self) -> Result<&str> {
        let token = self.token.trim();
        if token.is_empty() {
            return Err(Error::new(Code::BadRequest, "Give a GitHub token."));
        }
        if token.len() > 1024 || !token.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            let message = "That is not a GitHub token.";
            return Err(Error::new(Code::BadRequest, message));
        }
        Ok(token)
    }
}

impl std::fmt::Debug for PushGitHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PushGitHub").finish_non_exhaustive()
    }
}

/// One start of a run's agent. Each start of a run has a higher `attempt`
/// than the one before, and only the latest may change the run.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Runner {
    pub run: String,
    pub attempt: i64,
}

/// What a runner starts from. Its events are numbered from 1.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Loaded {
    pub run: Run,
    pub events: Vec<Event>,
    /// The user's access to GitHub, if they gave the server any.
    #[serde(default)]
    pub github: Option<GitHub>,
    /// The user's own setup, if the server has it.
    #[serde(default)]
    pub setup: Option<RunnerSetup>,
    /// What the user set for the run's repository, if anything.
    #[serde(default)]
    pub environment: Option<Environment>,
    /// The saved project it is in, by its id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// None without a repository, or on a server from before projects.
    #[serde(default)]
    pub project_notes: Option<runner_core::project::Notes>,
    /// Where the project's conversation can start workers. Empty for every
    /// other run, or on a server from before projects had several.
    #[serde(default)]
    pub project_workspaces: Vec<runner_core::project::Workspace>,
    /// Whether the run moved here from the Mac, with files to fetch.
    #[serde(default)]
    pub moved: bool,
}

/// One change a runner makes, following the event numbered `after`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Save {
    pub after: i64,
    pub change: Change,
}

/// The changes of [`runner_core::Store`], one for each of its methods.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Change {
    TakeInputs {
        /// Take only what the user wrote to subagents.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        only_for_subagents: bool,
    },
    Append {
        events: Vec<Event>,
        /// The images the events name, and no others.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<Picture>,
    },
    Wait {
        question: Option<Event>,
    },
    Finish {
        outcome: Outcome,
    },
}

impl Change {
    /// Take all that the user wrote.
    pub const TAKE_INPUTS: Self = Self::TakeInputs {
        only_for_subagents: false,
    };

    /// Only the server records reviews for the project conversation.
    pub fn check_coordinator(&self) -> Result<()> {
        fn reviewer(event: &Event) -> bool {
            match event {
                Event::Answered {
                    by: Answerer::Reviewer,
                    ..
                } => true,
                Event::Subagent { event, .. } => reviewer(event),
                _ => false,
            }
        }
        if let Self::Append { events, .. } = self
            && events.iter().any(reviewer)
        {
            return Err(Error::new(
                Code::BadRequest,
                "A runner cannot save that event.",
            ));
        }
        Ok(())
    }

    /// Whether a runner may make this change. It never saves what the user
    /// said, so it cannot speak for them, and that lets [`Change::repeated`]
    /// tell its events from the user's inputs.
    pub fn check(&self) -> Result<()> {
        let fits = match self {
            Self::TakeInputs { .. } | Self::Finish { .. } | Self::Wait { question: None } => true,
            Self::Append { events, images } => {
                let named: Vec<&Image> = events.iter().flat_map(Event::all_images).collect();
                let given = |image: &Image| images.iter().any(|picture| picture.image == *image);
                if events
                    .iter()
                    .any(|event| event.all_images().len() > MAX_IMAGES)
                    || !named.iter().all(|image| given(image))
                    || !images.iter().all(|picture| named.contains(&&picture.image))
                {
                    let message = "The images are too many, or not those the events name.";
                    return Err(Error::new(Code::BadRequest, message));
                }
                events.iter().all(|event| match event {
                    Event::Subagent { event, from, .. } => match from {
                        // Its task, from the agent, and how its turn ended, too.
                        Sender::Itself => {
                            matches!(**event, Event::User { .. } | Event::Finished { .. })
                                || by_runner(event)
                        }
                        Sender::Agent => matches!(**event, Event::User { .. }),
                        Sender::User => false,
                    },
                    // While its subagents go on, the agent asks without
                    // ending anything.
                    event => matches!(event, Event::Asked { .. }) || by_runner(event),
                })
            }
            Self::Wait {
                question: Some(question),
            } => matches!(question, Event::Asked { .. }),
        };
        if !fits {
            return Err(Error::new(
                Code::BadRequest,
                "A runner cannot save that event.",
            ));
        }
        Ok(())
    }

    /// The last events that this change saved, if its reply returned `inputs`.
    pub fn saves(&self, inputs: &[Event]) -> Vec<Event> {
        let inputs = inputs.to_vec();
        match self {
            Self::TakeInputs { .. } => inputs,
            Self::Append { events, .. } => events.clone(),
            Self::Wait { question } => question.iter().cloned().chain(inputs).collect(),
            // The turn goes on with them instead.
            Self::Finish { .. } if !inputs.is_empty() => inputs,
            Self::Finish { outcome } => vec![Event::Finished {
                outcome: outcome.clone(),
            }],
        }
    }

    /// Whether a run at `status` is as this change leaves it, though it saves
    /// no event that would tell: it was sent before, and its reply lost.
    pub fn made_already(&self, status: Status) -> bool {
        status == Status::Asking && matches!(self, Self::Wait { question: None })
    }

    /// If `saved`, the events after the save's `after`, are what this change
    /// saves, the inputs its reply returned. None if they are not: the save
    /// conflicts with the run.
    pub fn repeated(&self, saved: &[Event]) -> Option<Vec<Event>> {
        let inputs = |events: &[Event]| events.iter().all(is_input).then(|| events.to_vec());
        match self {
            Self::TakeInputs { .. } => inputs(saved),
            Self::Append { events, .. } => (saved == events.as_slice()).then(Vec::new),
            Self::Wait { question } => inputs(saved.strip_prefix(question.as_slice())?),
            Self::Finish { outcome } => match saved.split_last()? {
                (Event::Finished { outcome: ended }, before) if ended == outcome => {
                    inputs(before).map(|_| Vec::new())
                }
                _ if *outcome == Outcome::Done => inputs(saved),
                _ => None,
            },
        }
    }
}

/// Whether a runner may append `event` to its run's conversation: what the
/// agent and the reviewer say, never what the user does.
fn by_runner(event: &Event) -> bool {
    matches!(
        event,
        Event::Assistant { .. }
            | Event::Browsed { .. }
            | Event::PlanLimit { .. }
            | Event::ToolResult { .. }
            | Event::Reported { run: None, .. }
            | Event::CommandOutput { .. }
            | Event::CommandEnded { .. }
            | Event::Answered {
                by: Answerer::Reviewer,
                ..
            }
    )
}

/// Whether `event` is one the user sends, or how another run ended, which waits
/// as an input.
pub fn is_input(event: &Event) -> bool {
    matches!(
        event,
        Event::User { .. }
            | Event::Answered {
                by: Answerer::User,
                ..
            }
            | Event::Subagent {
                from: Sender::User,
                ..
            }
    ) || is_report(event)
}

/// The reply to a [`Save`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    /// The number of the run's last event now.
    pub last: i64,
    /// What the [`runner_core::Store`] method returns: the user's inputs this
    /// change moved into the events, for the agent to read now.
    pub inputs: Vec<Event>,
    /// What the user wrote that goes on waiting for the agent, as it took only
    /// what is for its subagents.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting: Vec<Event>,
}

/// Progress on the reply that follows the event numbered `after`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LiveText {
    pub after: i64,
    pub live: Vec<LiveItem>,
}

/// One piece of [`Live`] progress, as it crosses the network.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveItem(#[serde(with = "LiveForm")] pub Live);

/// The commands a runner's agent left running, each in a line, replacing any
/// it told of before.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftRunning {
    pub commands: Vec<String>,
    /// A command exited or a monitor has new output. If the turn is done,
    /// set it going again for this runner. Keep the original wire name.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ended: bool,
}

/// Which of a run's subagents the user stops.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopSubagent {
    /// The call that started it.
    pub call_id: String,
}

/// What the user writes to one of a run's subagents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSubagent {
    /// The call that started it.
    pub call_id: String,
    pub text: String,
}

/// The reply to a runner asking whether to stop.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stop {
    pub stop: bool,
    /// The subagents the user stopped and nobody wrote to since, by the calls
    /// that started them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<String>,
    /// How often those changed, or the user wrote, until now.
    #[serde(default)]
    pub changes: i64,
    /// What that was when the user last wanted what they wrote read now.
    #[serde(default)]
    pub read_now: i64,
}

/// The reply to a runner whose agent looks back in other runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LookedBack {
    /// What it found, as its model reads it.
    pub text: String,
}

/// The reply to a runner asking what is next.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextWork {
    /// Whether its run has work for it now. If not, it asks again.
    pub work: bool,
}

/// An empty JSON object, the reply when there is nothing more to say.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Empty {}

#[cfg(test)]
mod tests {
    use runner_core::event::ToolStatus;

    use super::*;

    fn user(text: &str) -> Event {
        Event::user(text)
    }

    fn result() -> Event {
        Event::ToolResult {
            call_id: "c1".into(),
            status: ToolStatus::Ok,
            output: String::new(),
            images: Vec::new(),
            subagent: None,
            page: None,
        }
    }

    fn asked() -> Event {
        Event::Asked {
            call_id: "c1".into(),
            tool: "shell".into(),
            scope: "ls".into(),
            reason: String::new(),
            reviewer: None,
            secrets: Vec::new(),
        }
    }

    fn answered(by: Answerer) -> Event {
        Event::Answered {
            call_id: "c1".into(),
            answer: Answer::Once,
            by,
            reason: None,
        }
    }

    #[test]
    fn a_runner_saves_only_its_own_events() {
        let append = |event| Change::Append {
            events: vec![event],
            images: Vec::new(),
        };
        for own in [answered(Answerer::Reviewer), asked()] {
            assert!(append(own).check().is_ok());
        }
        // The user is only ever asked by the run's own agent.
        let by_subagent = |from| Event::Subagent {
            call_id: "h1".into(),
            event: Box::new(asked()),
            from,
        };
        let by_subagent = [Sender::Itself, Sender::Agent].map(by_subagent);
        let by_user = [answered(Answerer::User), user("hi")];
        for theirs in by_user.into_iter().chain(by_subagent) {
            assert_eq!(append(theirs).check().unwrap_err().code, Code::BadRequest);
        }
        let question = Change::Wait {
            question: Some(user("hi")),
        };
        assert!(question.check().is_err());
    }

    #[test]
    fn a_repeat_is_told_by_the_events_it_saved() {
        let finished = |outcome| Event::Finished { outcome };
        let append = Change::Append {
            events: vec![result()],
            images: Vec::new(),
        };
        assert_eq!(append.repeated(&[result()]), Some(vec![]));
        assert_eq!(append.repeated(&[result(), result()]), None);
        let take = Change::TAKE_INPUTS;
        assert_eq!(take.repeated(&[user("a")]), Some(vec![user("a")]));
        assert_eq!(take.repeated(&[result()]), None);

        let wait = Change::Wait {
            question: Some(asked()),
        };
        assert_eq!(wait.repeated(&[asked()]), Some(vec![]));
        assert_eq!(wait.repeated(&[asked(), user("a")]), Some(vec![user("a")]));
        assert_eq!(wait.repeated(&[user("a")]), None);
        assert_eq!(wait.saves(&[user("a")]), [asked(), user("a")]);

        let done = Change::Finish {
            outcome: Outcome::Done,
        };
        assert_eq!(done.repeated(&[user("a")]), Some(vec![user("a")]));
        assert_eq!(done.saves(&[user("a")]), [user("a")]);
        assert_eq!(done.saves(&[]), [finished(Outcome::Done)]);
        assert_eq!(done.repeated(&[finished(Outcome::Done)]), Some(vec![]));
        assert_eq!(done.repeated(&[finished(Outcome::Stopped)]), None);
        let stopped = Change::Finish {
            outcome: Outcome::Stopped,
        };
        let ended = [user("a"), finished(Outcome::Stopped)];
        assert_eq!(stopped.repeated(&ended), Some(vec![]));
        // Not an append whose reply was lost and then given up on.
        let after_append = [result(), finished(Outcome::Stopped)];
        assert_eq!(stopped.repeated(&after_append), None);
        assert_eq!(stopped.repeated(&[user("a")]), None);
        // Nor is the reviewer's answer, which the runner saves.
        let reviewed = [answered(Answerer::Reviewer)];
        assert_eq!(Change::TAKE_INPUTS.repeated(&reviewed), None);
        let mine = [answered(Answerer::User)];
        assert_eq!(Change::TAKE_INPUTS.repeated(&mine), Some(mine.to_vec()));
    }

    #[test]
    fn updates_read_back_as_they_were_written() {
        for update in [
            Update::Saved {
                seq: 1,
                event: user("hi"),
                at: None,
            },
            Update::Saved {
                seq: 2,
                event: user("ho"),
                at: Some(1_797_000_000_000),
            },
            Update::Live(Live::Text("so far".into())),
            Update::Live(Live::Restart),
            Update::Waiting(vec!["more".into()]),
        ] {
            let json = serde_json::to_string(&update).unwrap();
            assert_eq!(
                serde_json::from_str::<Update>(&json).unwrap(),
                update,
                "{json}"
            );
        }
        let json = serde_json::to_string(&Update::Live(Live::Text("x".into()))).unwrap();
        assert_eq!(json, r#"{"live":{"type":"text","text":"x"}}"#);
    }

    #[test]
    fn the_user_hears_what_became_of_a_run_and_what_it_says() {
        let works = (Status::Running, false);
        let asks = (Status::Running, true);
        for (before, now, news) in [
            (works, asks, Some(News::Asks)),
            (works, (Status::Asking, true), Some(News::Asks)),
            (works, (Status::Done, false), Some(News::Done)),
            (works, (Status::Limit, false), Some(News::Limit)),
            // It asked that before, or was stopped by the user.
            (asks, (Status::Asking, true), None),
            (works, (Status::Stopped, false), None),
            (works, works, None),
            // It was at rest.
            ((Status::Failed, false), (Status::Done, false), None),
        ] {
            assert_eq!(News::of(before, now), news, "{before:?} {now:?}");
        }
        for (news, says, told) in [
            (News::Done, None, "Done."),
            (
                News::Done,
                Some("Round is right now."),
                "Done. Round is right now.",
            ),
            (News::Done, Some("Done: it is right."), "Done: it is right."),
            (
                News::Asks,
                Some("Wants to run make"),
                "Needs your answer. Wants to run make",
            ),
            (News::Failed, Some("No network"), "Failed. No network"),
            (News::Interrupted, Some("Ran make"), "Stopped unexpectedly."),
        ] {
            assert_eq!(news.told(says), told);
        }
        let limit = runner_core::words::over(&Outcome::Limit);
        assert_eq!(News::Limit.told(Some(&limit)), limit);
    }

    #[test]
    fn a_new_run_is_checked() {
        let good = NewRun::new("https://github.com/o/r", "main", " Fix it ", "gpt-5");
        assert_eq!(good.clone().checked().unwrap().prompt, "Fix it");
        let empty = NewRun::new("", "", "Clone the project", "gpt-test");
        assert_eq!(empty.clone().checked().unwrap(), empty);
        for bad in [
            NewRun {
                repo: String::new(),
                ..good.clone()
            },
            NewRun {
                branch: String::new(),
                ..good.clone()
            },
            NewRun {
                id: "1".into(),
                ..good.clone()
            },
            NewRun {
                repo: "file:///etc".into(),
                ..good.clone()
            },
            NewRun {
                repo: "https:///x".into(),
                ..good.clone()
            },
            NewRun {
                branch: "--upload-pack=x".into(),
                ..good.clone()
            },
            NewRun {
                prompt: " ".into(),
                ..good.clone()
            },
        ] {
            assert_eq!(bad.checked().unwrap_err().code, Code::BadRequest);
        }
        let reviewer = r#"{"call_id":"c1","answer":"once","by":"reviewer"}"#;
        assert!(serde_json::from_str::<AnswerTo>(reviewer).is_err());
    }
}
