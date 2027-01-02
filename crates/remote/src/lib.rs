//! The web app for a phone or tablet: its page, the routes that page calls,
//! and how a run is told there. All of it is the same wherever the runs are.
//! What differs is their [`Place`]: this Mac now, and later the cloud.
//!
//! The rules the types cannot say:
//!
//! - **Phones.** A phone trades a pairing code, good once, for a sign-in of
//!   its own: a cookie no script can read, of which a place keeps only the
//!   [`digest`]. Without one it learns nothing of any run, and there is no
//!   other route anywhere that takes it. A browser keeps those of several
//!   users of a Mac side by side ([`Place::cookie`]).
//! - **Only the page asks.** A request that its browser does not say comes
//!   from the page itself is refused, so no other site can act for a phone.
//! - **Answers** name their question by the number of its event, as a later
//!   one can be about a call with the same id. They allow it once or deny it.
//!   What only the app can show or fill in ([`only_in_app`]) can be denied.
//! - **New runs** start only in folders that runs worked in before, or in none,
//!   so it takes the app to open a new one to them. One that is starting goes
//!   on when its phone goes away, as they do when they are locked.
//! - **Images** are made anew where the runs are, as those from the app, so
//!   that none keeps where a photo was taken or is larger than a run can use.
//! - **Rows.** A phone is sent what is shown of a run ([`Conversation`]), not
//!   its events, which carry the provider's own copy of each reply and long
//!   outputs. What a call came to, what was done in a turn that is over, what a
//!   subagent said and what a command left running printed go out when they are
//!   opened.
//! - **Commits and pushes** happen only as the user was shown them, at their
//!   own tap: the phone says what it showed, and nothing is done if that is no
//!   longer so. The same goes for undoing, and for an automation.
//! - **Pages** that an agent made open in a frame that is cut off from all
//!   else, as if they came from another site: they have no sign-in, load
//!   nothing, and cannot lead anywhere.
//! - **Notifications** say what a run is called and what became of it. What it
//!   said, wants or failed of goes with that, unless the user would rather not
//!   have it on a locked screen. They go to a phone that asked for them, about
//!   what it asked for, by the way of its browser's own push service and no
//!   other ([`SERVICES`]), until it is let in no more. Only that browser can
//!   open them.
//! - **Once.** Nobody is told what they see anyway: at the app
//!   ([`Place::seen`]) or on a page that is open and touched. What was answered
//!   or read before a phone could be told is not told any more.

mod beside;
mod gist;
mod news;
mod page;
mod push;
mod routes;
mod rows;

use std::collections::BTreeMap;
use std::future::Future;

use api::automation::{self, Occurrence};
use api::{Code, Error, News, Result, Status, Update};
use aws_lc_rs::{digest::SHA256, rand};
use runner_core::Provider;
use runner_core::changes::Changes;
use runner_core::event::Event;
use runner_core::model::{Allowance, ModelChoice};
use runner_core::picture::{Message, Picture};
use runner_core::setup;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

pub use beside::{Command, How, Pull, Subagent, When};
pub use gist::Gist;
pub use news::tell;
pub use push::{Push, SERVICES, Subscription};
pub use routes::{COOKIE, router};
pub use rows::{Change, Conversation, Now, Row, Tail};

/// Where runs are, as far as a phone may reach into it.
pub trait Place: Send + Sync + 'static {
    /// What the user calls it, such as the name of their Mac.
    fn name(&self) -> String;
    /// Whose runs these are, if others have theirs in a place of that name.
    fn user(&self) -> Option<String>;
    /// The name of the cookie with a phone's sign-in here: [`COOKIE`], and more
    /// if another place shares the machine. Browsers tell apart its ports, but
    /// not their cookies, so one sign-in would take the place of the other.
    fn cookie(&self) -> String;

    /// The runs, newest activity first: now, and again whenever one changes.
    fn watch_runs(&self) -> impl Future<Output = Result<mpsc::Receiver<Vec<Run>>>> + Send;
    /// All of a run from its start, as [`api::Server::watch_run`] sends it.
    fn watch_run(&self, run: &str) -> impl Future<Output = Result<mpsc::Receiver<Update>>> + Send;
    /// What a run saved so far, from its event number 1 on.
    fn events(&self, run: &str) -> impl Future<Output = Result<Vec<Event>>> + Send;
    fn image(&self, run: &str, id: &str) -> impl Future<Output = Result<Picture>> + Send;

    fn models(&self) -> impl Future<Output = Result<Models>> + Send;
    /// Where a new run can work, the last used first.
    fn folders(&self) -> impl Future<Output = Result<Vec<Folder>>> + Send;
    /// Start `new` in one of the [`Place::folders`], unless it was already.
    fn start(&self, new: NewRun) -> impl Future<Output = Result<()>> + Send;
    /// Have a run use `model`, or think as hard as `effort` says, from its next
    /// turn on. What is not given stays, as far as the model has it.
    fn choose(
        &self,
        run: &str,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> impl Future<Output = Result<()>> + Send;

    /// Leave `message` for the agent, setting the run going again if it is idle.
    fn send(&self, run: &str, message: Message) -> impl Future<Output = Result<()>> + Send;
    /// Have the agent read what waits for it now, rather than once it is done
    /// with what it does.
    fn read_now(&self, run: &str) -> impl Future<Output = Result<()>> + Send;
    /// Give back the message that waits for the agent as `text`, at `at` of
    /// those that do. None if the agent has it by now.
    fn unsend(
        &self,
        run: &str,
        at: usize,
        text: &str,
    ) -> impl Future<Output = Result<Option<Message>>> + Send;
    /// Allow once what the run asks in its event number `event`, or deny it.
    /// [`Code::Conflict`] if that is not what it waits for now, and
    /// [`Code::Forbidden`] for a yes that only the app can give.
    fn answer(&self, run: &str, event: i64, yes: bool) -> impl Future<Output = Result<()>> + Send;
    fn stop(&self, run: &str) -> impl Future<Output = Result<()>> + Send;
    fn rename(&self, run: &str, name: &str) -> impl Future<Output = Result<()>> + Send;
    /// Note that the user looked at a run, which then is no longer unread.
    fn saw(&self, run: &str) -> impl Future<Output = Result<()>> + Send;

    /// Say `text` to the subagent that the call `call` of the run started. One
    /// that ended goes on with that.
    fn tell_subagent(
        &self,
        run: &str,
        call: &str,
        text: &str,
    ) -> impl Future<Output = Result<()>> + Send;
    fn stop_subagent(&self, run: &str, call: &str) -> impl Future<Output = Result<()>> + Send;
    /// Give a subagent another name, or with an empty one that of its task.
    fn rename_subagent(
        &self,
        run: &str,
        call: &str,
        name: &str,
    ) -> impl Future<Output = Result<()>> + Send;
    /// The end of what the command of the call `call` printed so far. None if
    /// that is not kept.
    fn printed(&self, run: &str, call: &str)
    -> impl Future<Output = Result<Option<String>>> + Send;
    /// Stop the command that goes on as `session`, and leave the rest be.
    fn stop_command(&self, run: &str, session: u32) -> impl Future<Output = Result<()>> + Send;

    /// What undoing the user's last message to a run would do.
    fn undoing(&self, run: &str) -> impl Future<Output = Result<Undoing>> + Send;
    /// Undo it and all that followed, and give it back. [`Code::Conflict`] if
    /// it is not number `from`, as they were shown.
    fn undo(&self, run: &str, from: i64) -> impl Future<Output = Result<Message>> + Send;
    /// Bring back what was undone last. Returns what the user is to know of
    /// the files that did not come back, if there are any.
    fn redo(&self, run: &str) -> impl Future<Output = Result<Option<String>>> + Send;

    /// What a run changed in its folder.
    fn changes(&self, run: &str) -> impl Future<Output = Result<Changes>> + Send;
    fn shipping(&self, run: &str) -> impl Future<Output = Result<Shipping>> + Send;
    /// Commit a run's work, as the user and as they were shown it.
    fn commit(&self, run: &str, commit: Commit) -> impl Future<Output = Result<()>> + Send;
    /// Push what was `shown` as [`ToPush::shown`].
    fn push_work(&self, run: &str, shown: &str) -> impl Future<Output = Result<()>> + Send;

    /// How much is used of each subscription the user is signed in to.
    fn usage(&self) -> impl Future<Output = Vec<(Provider, Result<Allowance>)>> + Send;

    fn projects(&self) -> impl Future<Output = Result<Vec<Project>>> + Send;
    fn automations(&self) -> impl Future<Output = Result<Vec<Automation>>> + Send;
    /// Start a run of an automation, or pause or resume it.
    fn change_automation(
        &self,
        change: automation::Change,
    ) -> impl Future<Output = Result<()>> + Send;

    /// Use up the pairing `code`, and let in a phone called `name` that has the
    /// sign-in with this `digest`. [`Code::Unauthorized`] if the code is not good.
    fn pair(&self, code: &str, name: &str, digest: &str)
    -> impl Future<Output = Result<()>> + Send;
    /// The id of the phone that has the sign-in with this `digest`, noting that
    /// it was seen, or [`Code::Unauthorized`].
    fn phone(&self, digest: &str) -> impl Future<Output = Result<String>> + Send;
    /// Let the phone `id` in no more, as its user asked.
    fn forget(&self, id: &str) -> impl Future<Output = Result<()>> + Send;
    /// Returns once the phone `id` is not let in any more.
    fn gone(&self, id: &str) -> impl Future<Output = ()> + Send;

    /// What sends notifications from here.
    fn push(&self) -> &Push;
    /// Notify the phone `id` by the way of `to` from now on, or no longer.
    fn subscribe(
        &self,
        id: &str,
        to: Option<&Subscription>,
    ) -> impl Future<Output = Result<()>> + Send;
    /// The ids of the phones to notify, and how.
    fn subscribed(&self) -> impl Future<Output = Result<Vec<(String, Subscription)>>> + Send;
    /// Whether the user saw at the app what a run did just now. Returns once
    /// that is known, which it may not be at first.
    fn seen(&self) -> impl Future<Output = bool> + Send;
}

/// A run in the list of them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub title: String,
    /// The name of the folder or repository it is about, or empty for none.
    pub project: String,
    /// Where exactly its commands run.
    pub folder: String,
    pub status: Status,
    /// Whether it asks the user something, which it may do while it runs.
    pub asks: bool,
    /// Whether it ended by itself and the user has not looked at it since.
    pub unread: bool,
    /// What it does now, or did or said last: [`Gist`].
    pub says: Option<String>,
    pub model: String,
    /// How hard its model thinks, or None for as it does by default.
    pub effort: Option<String>,
    /// Milliseconds since 1970.
    pub updated_at: i64,
    /// The commands its agents left running, each in a line, and what the user
    /// calls its subagents, by the calls that started them. Its conversation
    /// has more on both.
    #[serde(skip)]
    pub commands: Vec<String>,
    #[serde(skip)]
    pub subagents: BTreeMap<String, String>,
    /// Whether the conversation of its project gave it its work, and so tells
    /// the user how it ended.
    #[serde(skip)]
    pub reports: bool,
}

impl Run {
    /// What the user is to hear of it, which was as `before`.
    fn news(&self, before: (Status, bool)) -> Option<News> {
        let news = News::of(before, (self.status, self.asks));
        news.filter(|news| !news.is_reported() || !self.reports)
    }
}

/// What runs can think with.
#[derive(Clone, Debug, Default)]
pub struct Models {
    pub list: Vec<ModelChoice>,
    /// What a new run uses, unless the user says otherwise.
    pub model: String,
    pub effort: Option<String>,
}

/// A folder that runs worked in or that is in a project, where a new one can
/// work, or none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Folder {
    pub name: String,
    /// Where it is, as the user is shown it. A phone names it by that. There
    /// is none for no folder.
    pub path: Option<String>,
    /// Whether a run can work in a copy of it, rather than in it.
    pub copies: bool,
    /// Whether the last one did, as the next then does too.
    pub copy: bool,
    /// Whether a run is at work in the folder itself.
    pub busy: bool,
}

impl Folder {
    /// The choice to start a run without one.
    pub fn none() -> Self {
        Self {
            name: "No folder".into(),
            path: None,
            copies: false,
            copy: false,
            busy: false,
        }
    }
}

/// A run to start. The phone chooses its id, so that sending it again makes
/// no second run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewRun {
    pub id: String,
    /// The [`Folder::path`]. None if it is to have no folder.
    pub folder: Option<String>,
    /// The [`Project::id`] of what it is part of, if no folder says that.
    pub project: Option<String>,
    pub copy: bool,
    pub model: String,
    pub effort: Option<String>,
    pub prompt: Message,
}

/// Where a run's work stands, and what the user can do with it, each with what
/// they are told before.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Shipping {
    /// In a line.
    pub told: String,
    pub commit: Option<ToCommit>,
    pub push: Option<ToPush>,
    /// The page to open a pull request on.
    pub pull: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ToCommit {
    pub about: String,
    pub files: Vec<String>,
    /// A name for the branch it goes on, if that is one the user names.
    pub branch: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ToPush {
    pub about: String,
    pub branch: String,
    /// Stands for all that this says.
    pub shown: String,
}

/// What to commit: exactly the [`ToCommit::files`] that were shown.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Commit {
    pub message: String,
    pub branch: Option<String>,
    pub files: Vec<String>,
}

/// What the user is told before they undo their last message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Undoing {
    /// The number of its event.
    pub from: i64,
    pub about: String,
}

/// What several runs are part of: their folders and what all of them know.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    /// Where they are, as the user is shown it.
    pub folders: Vec<String>,
    /// The ids of its runs, and of the one that steers the others, if any.
    pub runs: Vec<String>,
    pub coordinator: Option<String>,
    pub brief: String,
    pub decisions: Vec<Decision>,
    /// Files and pages worth knowing.
    pub pins: Vec<Pin>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Decision {
    pub text: String,
    /// The run it is from, if one.
    pub run: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Pin {
    pub to: String,
    /// What the user calls it, if they named it.
    pub name: Option<String>,
}

/// A task that a new run gets again and again, or the conversation of a project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Automation {
    pub id: String,
    /// Which edit of it this is, for a change to it.
    pub version: i64,
    pub name: String,
    pub prompt: String,
    /// When, in words, and where: none for in no folder.
    pub every: String,
    pub folder: Option<String>,
    /// Whether each works in a copy of that.
    pub copy: bool,
    pub model: String,
    pub effort: Option<String>,
    /// None while it is paused.
    pub next_at: Option<i64>,
    /// Whether it is passed over for now, as its project is archived.
    pub rests: bool,
    /// Why the last run could not start.
    pub problem: Option<String>,
    /// The last runs, the newest first.
    pub recent: Vec<Occurrence>,
}

/// Why a phone may only deny a question about `tool`, if so.
pub fn only_in_app(tool: &str, secrets: &[String]) -> Option<&'static str> {
    match () {
        _ if runner_core::computer::is_tool(tool) => {
            Some("Review this Computer Use request on your Mac.")
        }
        _ if tool == setup::CHANGE => {
            Some("This changes your setup, so only the gratefulagents app can allow it.")
        }
        _ if !secrets.is_empty() => {
            Some("This needs private values, which only the gratefulagents app can take.")
        }
        _ => None,
    }
}

/// What a phone hears that has no sign-in, or one that was ended.
pub fn not_paired() -> Error {
    Error::new(Code::Unauthorized, "This device is not connected.")
}

/// 32 bytes nobody can guess, in hex: a pairing code or a phone's sign-in.
pub fn secret() -> String {
    let mut bytes = [0; 32];
    rand::fill(&mut bytes).expect("the system has random numbers");
    hex(&bytes)
}

/// What is kept of a [`secret`]: enough to know it again, and of no use to
/// anyone who reads it.
pub fn digest(secret: &str) -> String {
    hex(aws_lc_rs::digest::digest(&SHA256, secret.as_bytes()).as_ref())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
