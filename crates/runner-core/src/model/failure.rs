//! A provider can echo credentials or the whole conversation, even in
//! `error.message`. Use it for matching, never as log or event text.

use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

use rig_core::error::ProviderError;
use serde_json::{Value, json};

use super::RunModel;
use crate::{Provider, claude::messages};

pub(crate) struct Failure<'a> {
    pub error: &'a ProviderError,
    pub why: String,
    body: Value,
}

impl<'a> Failure<'a> {
    pub fn new(error: &'a ProviderError) -> Self {
        let body = error.provider_response_json().ok().flatten();
        // A ChatGPT reply that fails partway has the error one level deeper.
        let body = body.map(|mut body| match body["response"]["error"].is_object() {
            true => body["response"].take(),
            false => body,
        });
        let why = match &body {
            Some(body) => body["error"]["message"]
                .as_str()
                .or_else(|| body["message"].as_str()),
            None => error.provider_response_body(),
        };
        Self {
            error,
            why: why.unwrap_or_default().to_ascii_lowercase(),
            body: body.unwrap_or_default(),
        }
    }

    pub fn code(&self) -> Option<&str> {
        let error = &self.body["error"];
        error["details"]["error_code"]
            .as_str()
            .or_else(|| error["error_code"].as_str())
            .or_else(|| error["code"].as_str())
            .or_else(|| self.body["error_code"].as_str())
    }

    fn entry<T>(&self, model: &RunModel<T>, operation: &'static str) -> Value {
        let provider = model.provider();
        let mut entry = json!({
            "at": jiff::Timestamp::now(), "run_id": model.run_id,
            "provider": provider.key(), "operation": operation,
            "kind": self.error.kind().code(),
            "status": self.error.provider_response_status().map(|s| s.as_u16()),
        });
        // The CLI also accepts arbitrary text as a model name.
        if (model.model.starts_with("claude-") || model.model.starts_with("gpt-"))
            && model.model.len() <= 128
            && model
                .model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
        {
            entry["model"] = json!(model.model);
        }
        if let Some(id) = self
            .error
            .provider_request_id()
            .or_else(|| self.body["request_id"].as_str())
            .filter(|id| valid_request_id(id))
        {
            entry["request_id"] = json!(id);
        }
        if let Some(kind) = self.body["error"]["type"]
            .as_str()
            .filter(|s| known_code(s))
        {
            entry["error_type"] = json!(kind);
        }
        if let Some(code) = self.code().filter(|s| known_code(s)) {
            entry["error_code"] = json!(code);
        }
        if provider == Provider::Claude {
            entry["user_agent"] = json!(messages::USER_AGENT);
            if messages::needs_update(self) {
                entry["error_code"] = json!(messages::VERSION_ERROR);
                if let Some(message) = version_message(&self.why) {
                    entry["message"] = json!(message);
                }
            }
        }
        let fields = [
            "anthropic-beta",
            "cache_control",
            "context_management",
            "input_schema",
            "max_tokens",
            "messages",
            "output_config",
            "thinking",
            "tool_use",
            "tool_result",
            "tool_choice",
            "temperature",
            "effort",
            "display",
            "image",
            "system",
        ]
        .into_iter()
        .filter(|field| self.why.contains(field))
        .collect::<Vec<_>>();
        if !fields.is_empty() {
            entry["fields"] = json!(fields);
        }
        if let Some(problem) = [
            "extra inputs are not permitted",
            "unsupported value",
            "not supported",
            "not available",
            "no such model",
            "invalid model",
            "prompt is too long",
            "only authorized for use with claude code",
            "insufficient permissions",
            "credit balance",
            "billing",
            "usage limit",
            "rate limit",
        ]
        .into_iter()
        .find(|problem| self.why.contains(problem))
        {
            entry["problem"] = json!(problem);
        }
        entry
    }

    /// Record each failed attempt, including the ones a retry hides.
    pub async fn log<T>(&self, model: &RunModel<T>, operation: &'static str) {
        let Some(path) = model.log.clone() else {
            return;
        };
        // A missing or unwritable log must not change the result of a call.
        let line = format!("{}\n", self.entry(model, operation));
        let _ = tokio::task::spawn_blocking(move || {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
                .open(path)?;
            let meta = file.metadata()?;
            if !meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o077 != 0 {
                return Ok(());
            }
            file.write_all(line.as_bytes())
        })
        .await;
    }
}

fn known_code(code: &str) -> bool {
    matches!(
        code,
        "invalid_request_error"
            | "invalid_value"
            | "unsupported_parameter"
            | "unsupported_value"
            | "authentication_error"
            | "permission_error"
            | "not_found_error"
            | "billing_error"
            | "rate_limit_error"
            | "rate_limit_exceeded"
            | "overloaded_error"
            | "api_error"
            | "model_not_found"
            | "usage_limit_reached"
            | "context_length_exceeded"
            | "request_too_large"
            | "server_error"
            | "invalid_api_key"
            | "insufficient_quota"
            | "invalid_prompt"
            | "server_is_overloaded"
            | "slow_down"
            | "usage_not_included"
            | "credit_balance_exhausted"
            | "organization_usage_limit_exceeded"
            | "spend_limit_reached"
    )
}

fn valid_request_id(id: &str) -> bool {
    if let Some(suffix) = id.strip_prefix("req_") {
        return (8..=64).contains(&suffix.len())
            && suffix.bytes().all(|b| b.is_ascii_alphanumeric());
    }
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// Keep both version numbers but nothing else from the reply.
fn version_message(why: &str) -> Option<String> {
    let (sent, rest) = why
        .strip_prefix("claude code ")?
        .split_once(" does not support this model; version ")?;
    let (required, _) = rest.split_once(" or newer is required")?;
    for version in [sent, required] {
        if version.split('.').count() != 3
            || !version
                .split('.')
                .all(|n| n.len() <= 5 && n.parse::<u16>().is_ok())
        {
            return None;
        }
    }
    Some(format!(
        "Claude Code {sent} does not support this model; version {required} or newer is required."
    ))
}
