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

use serde_json::{Value, json};
pub use web::Web;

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

pub fn repository(name: &str) -> bool {
    let Some((owner, repo)) = name.split_once('/') else {
        return false;
    };
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'-';
    (1..=39).contains(&owner.len())
        && owner.bytes().all(plain)
        && (1..=100).contains(&repo.len())
        && !matches!(repo, "." | "..")
        && repo.bytes().all(|b| plain(b) || matches!(b, b'.' | b'_'))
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
