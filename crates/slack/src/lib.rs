//! Slack protocol and presentation shared by the Mac and cloud listeners.

pub mod actions;
pub mod code;
pub mod context;
pub mod input;
pub mod output;
pub mod probe;
pub mod pulls;
pub mod question;
pub mod read;
pub mod views;
pub mod web;

use api::Run;
pub use runner_core::github::repository;
use serde_json::{Value, json};
pub use web::Web;

/// The project a connection is for, if it is for one alone.
#[derive(Clone, Copy)]
pub struct Project<'a> {
    pub title: &'a str,
    /// Whether the owner's DMs go to its conversation.
    pub conversation: bool,
}

impl Project<'_> {
    /// How the owner reaches the conversation.
    pub fn hint(&self) -> &'static str {
        match self.conversation {
            true => {
                "Messages here go to the project’s conversation, which knows its runs and can start more. Send `!new TASK` to start a run yourself."
            }
            false => {
                "Send `!project MESSAGE` to talk to the project’s conversation, which knows its runs and can start more."
            }
        }
    }
}

/// Whether `run` works on a repository. A project's conversation does not, even
/// one that was begun on one.
pub fn on_repository(run: &Run) -> bool {
    !run.repo.is_empty() && !run.coordinator
}

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub fn literal(text: &str) -> Value {
    json!({"type":"plain_text","text":text,"emoji":false})
}

pub fn button(action: &str, label: &str, value: &str) -> Value {
    json!({"type":"button","text":literal(label),"action_id":action,"value":value})
}

pub fn escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn field<'a>(v: &'a Value, name: &str) -> &'a str {
    v[name].as_str().unwrap_or_default()
}

// Also catch short token fragments and common log formats. Not a general DLP filter.
pub fn sensitive(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    runner_core::setup::looks_secret(text)
        || [
            "xoxb-",
            "xoxp-",
            "xapp-",
            "hooks.slack.com/",
            "bearer ",
            "private key-----",
            "password=",
            "token=",
            "secret=",
            "api_key=",
            "\"password\":",
            "\"token\":",
            "\"secret\":",
            "\"api_key\":",
        ]
        .iter()
        .any(|&key| lower.contains(key))
}

pub fn identifier(s: &str, prefixes: &str) -> bool {
    (2..=32).contains(&s.len())
        && s.starts_with(|c| prefixes.contains(c))
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

pub fn valid_branch(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 255
        && s != "@"
        && !s.starts_with('-')
        && !s.ends_with('.')
        && !s.contains("..")
        && !s.contains("@{")
        && !s.contains(['~', '^', ':', '?', '*', '[', '\\'])
        && !s.chars().any(|c| c.is_control() || c.is_whitespace())
        && s.split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}
