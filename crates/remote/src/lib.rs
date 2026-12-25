//! The web app for a phone or tablet: its page, the routes that page calls,
//! and how a run is told there. All of it is the same wherever the runs are.
//! What differs is their [`Place`]: this Mac now, and later the cloud.
//!
//! The rules the types cannot say:
//!
//! - **Phones.** A phone trades a pairing code, good once, for a sign-in of
//!   its own: a cookie no script can read, of which a place keeps only the
//!   [`digest`]. Without one it learns nothing of any run, and there is no
//!   other route anywhere that takes it.
//! - **Only the page asks.** A request that its browser does not say comes
//!   from the page itself is refused, so no other site can act for a phone.
//! - **Answers** name their question by the number of its event, as a later
//!   one can be about a call with the same id. They allow it once or deny it.
//!   What only the app can show or fill in ([`only_in_app`]) can be denied.
//! - **New runs** start only in folders that runs worked in before, or in none,
//!   so it takes the app to open a new one to them. One that is starting goes
//!   on when its phone goes away, as they do when they are locked.
//! - **Rows.** A phone is sent what is shown of a run ([`Conversation`]), not
//!   its events, which carry the provider's own copy of each reply and long
//!   outputs. What a call came to goes out when it is opened.
//! - **Pages** that an agent made open in a frame that is cut off from all
//!   else, as if they came from another site: they have no sign-in, load
//!   nothing, and cannot lead anywhere.
//! - **Notifications** say what a run is called and what became of it, and
//!   never what it does. They go to a phone that asked for them, by the way of
//!   its browser's own push service and no other ([`SERVICES`]), until it is
//!   let in no more.

mod news;
mod page;
mod push;
mod routes;
mod rows;

use std::future::Future;

use api::{Code, Error, Result, Status, Update};
use aws_lc_rs::{digest::SHA256, rand};
use runner_core::event::Event;
use runner_core::model::ModelChoice;
use runner_core::picture::Picture;
use runner_core::setup;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

pub use news::tell;
pub use push::{Push, SERVICES, Subscription};
pub use routes::router;
pub use rows::{Change, Conversation, Row, Tail};

/// Where runs are, as far as a phone may reach into it.
pub trait Place: Send + Sync + 'static {
    /// What the user calls it, such as the name of their Mac.
    fn name(&self) -> String;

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

    /// Leave `text` for the agent, setting the run going again if it is idle.
    fn send(&self, run: &str, text: &str) -> impl Future<Output = Result<()>> + Send;
    /// Allow once what the run asks in its event number `event`, or deny it.
    /// [`Code::Conflict`] if that is not what it waits for now, and
    /// [`Code::Forbidden`] for a yes that only the app can give.
    fn answer(&self, run: &str, event: i64, yes: bool) -> impl Future<Output = Result<()>> + Send;
    fn stop(&self, run: &str) -> impl Future<Output = Result<()>> + Send;

    /// Use up the pairing `code`, and let in a phone called `name` that has the
    /// sign-in with this `digest`. [`Code::Unauthorized`] if the code is not good.
    fn pair(&self, code: &str, name: &str, digest: &str)
    -> impl Future<Output = Result<()>> + Send;
    /// The id of the phone that has the sign-in with this `digest`, noting that
    /// it was seen, or [`Code::Unauthorized`].
    fn phone(&self, digest: &str) -> impl Future<Output = Result<String>> + Send;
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
    /// Whether the user saw for themselves what a run did just now. Returns
    /// once that is known, which it may not be at first.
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
    pub model: String,
    /// How hard its model thinks, or None for as it does by default.
    pub effort: Option<String>,
    /// Milliseconds since 1970.
    pub updated_at: i64,
}

/// What runs can think with.
#[derive(Clone, Debug, Default)]
pub struct Models {
    pub list: Vec<ModelChoice>,
    /// What a new run uses, unless the user says otherwise.
    pub model: String,
    pub effort: Option<String>,
}

/// A folder that runs worked in, where a new one can, or none.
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
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewRun {
    pub id: String,
    /// The [`Folder::path`]. None if it is to have no folder.
    pub folder: Option<String>,
    pub copy: bool,
    pub model: String,
    pub effort: Option<String>,
    pub text: String,
}

/// Why a phone may only deny a question about `tool`, if so.
pub fn only_in_app(tool: &str, secrets: &[String]) -> Option<&'static str> {
    match () {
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
