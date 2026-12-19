//! Anthropic Messages over a Claude Code subscription. Rig encodes the
//! conversation, tools and cache points and decodes the streaming reply.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use http::HeaderValue;
use rig_core::Model;
use rig_core::completion::CompletionRequest;
use rig_core::error::ProviderError;
use rig_core::http_client::{
    Bytes, DynHttpClient, HttpClientExt, LazyBody, MultipartForm, Request, Response, Result,
    StreamingResponse, Uri,
};
use rig_core::providers::anthropic::{AnthropicConfig, ToolInputStreaming, wire::Auth};
use rig_core::providers::auth::AuthContext;
use rig_core::wasm_compat::WasmCompatSend;
use serde_json::{Value, json};

use crate::model::{ModelChoice, ModelStream};

pub(super) const IDENTITY: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

/// Earlier models use a token budget. Newer models use adaptive
/// thinking and a separate effort setting. Reviews do not request either.
pub(crate) fn thinking(model: &ModelChoice, effort: Option<&str>) -> Value {
    if model.levels.is_empty() {
        return json!({});
    }
    let effort = effort.and_then(|wanted| {
        if model.has_effort(wanted) {
            Some(wanted)
        } else {
            model.default_level.as_deref()
        }
    });
    if model.thinking_budget {
        let budget = match effort {
            Some("low") => 2048,
            Some("medium") => 4096,
            Some("high") => 8192,
            _ => return json!({}),
        };
        return json!({"thinking":{"type":"enabled","budget_tokens":budget}});
    }
    let mut params = json!({"thinking":{"type":"adaptive","display":"summarized"}});
    if let Some(effort) = effort {
        params["output_config"] = json!({"effort": effort});
    }
    params
}

/// Only the model's own search tool. Never offer the page-fetch tool.
/// Limit each turn independently, including turns run by subagents.
pub(crate) fn configure(
    model: &ModelChoice,
    effort: Option<&str>,
    request: CompletionRequest,
) -> CompletionRequest {
    let mut params = thinking(model, effort);
    params["tools"] = json!([{"type":"web_search_20250305","name":"web_search","max_uses":5}]);
    if let Some(at) = model.compact_at {
        params["context_management"] = json!({"edits":[{
            "type":"compact_20260112","trigger":{"type":"input_tokens","value":at}
        }]});
    }
    request.additional_params(params)
}

/// Only inspect the error message. Other fields can echo the entire request.
/// Neither the message nor the body is safe to put in an event.
fn reason(error: &ProviderError) -> String {
    match error.provider_response_json() {
        Ok(Some(body)) => body["error"]["message"]
            .as_str()
            .or_else(|| body["message"].as_str())
            .unwrap_or_default()
            .to_ascii_lowercase(),
        _ => error
            .provider_response_body()
            .unwrap_or_default()
            .to_ascii_lowercase(),
    }
}

/// Some plans and models reject optional tools or a beta. Remove just
/// the rejected option, once. Leave local tools and the review schema alone.
fn without_unsupported(why: &str, request: &mut CompletionRequest) -> bool {
    let Some(params) = request
        .additional_params
        .as_mut()
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    if why.contains("compact")
        || why.contains("context_management")
        || why.contains("context-management")
    {
        return params.remove("context_management").is_some();
    }
    if why.contains("web_search") || why.contains("web search") {
        return params.remove("tools").is_some();
    }
    if why.contains("display")
        && let Some(thinking) = params.get_mut("thinking").and_then(Value::as_object_mut)
    {
        return thinking.remove("display").is_some();
    }
    if why.contains("effort") && params.contains_key("thinking") {
        return params.remove("output_config").is_some();
    }
    // Never remove a review's required JSON schema.
    if why.contains("thinking") && params.remove("thinking").is_some() {
        params.remove("output_config");
        return true;
    }
    false
}

/// A bad request can be a sign-in restriction, not a malformed message.
/// Only retry a specific optional field, never a denied credential.
pub(crate) fn rejected(
    error: &ProviderError,
    request: &mut CompletionRequest,
) -> anyhow::Result<bool> {
    use http::StatusCode;
    let Some(status @ (StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND)) =
        error.provider_response_status()
    else {
        return Ok(false);
    };
    let why = reason(error);
    match why.as_str() {
        "grateful_cli_missing" => anyhow::bail!(
            "Install Claude Code in ~/.local/bin or with Homebrew, or check the permissions on the installed executable."
        ),
        "grateful_cli_start" => anyhow::bail!(
            "Grateful found Claude Code but could not start it. Check the executable and its permissions."
        ),
        "grateful_cli_failed" => anyhow::bail!(
            "Claude Code did not complete the request. Check that Claude Code is up to date."
        ),
        "grateful_cli_model" => anyhow::bail!(
            "Claude Code did not use the selected model. Choose another model or update Claude Code."
        ),
        "grateful_cli_login" => {
            anyhow::bail!("Claude Code needs a subscription sign-in. Sign in again from Settings.")
        }
        _ => {}
    }
    let detail = if why.contains("only authorized for use with claude code")
        || why.contains("only be used with claude code")
    {
        "This sign-in is restricted to the Claude Code app. It cannot be used for requests from Grateful."
    } else if why.contains("oauth") || why.contains("credential") || why.contains("user:inference")
    {
        "Claude did not allow this sign-in to send messages from Grateful."
    } else if why.contains("credit balance")
        || why.contains("billing")
        || why.contains("extra usage")
    {
        "Claude reported a billing or usage restriction. Check the account's plan and usage."
    } else if why.contains("model")
        && (why.contains("not found")
            || why.contains("not available")
            || why.contains("access to")
            || why.contains("invalid model")
            || why.contains("retired")
            || status == StatusCode::NOT_FOUND)
    {
        "This model is unavailable to this account. Choose another Claude model."
    } else if status == StatusCode::FORBIDDEN {
        "Claude denied access to this request. Check the account's permissions."
    } else if status != StatusCode::BAD_REQUEST || error.report().is_context_overflow() {
        return Ok(false);
    } else if without_unsupported(&why, request) {
        return Ok(true);
    } else if why.contains("input_schema")
        || why.contains("tools.")
        || why.contains("tool definition")
    {
        "Claude rejected a tool definition."
    } else if why.contains("image") {
        "Claude could not read an image."
    } else if why.contains("anthropic-beta") || why.contains("beta flag") {
        "Claude rejected a beta feature in the request headers."
    } else if why.contains("max_tokens") {
        "Claude rejected the requested reply length."
    } else if why.contains("cache_control") {
        "Claude rejected the prompt caching settings."
    } else if why.contains("system") {
        "Claude rejected the system instructions."
    } else if why.contains("messages.") || why.contains("tool_result") || why.contains("tool_use") {
        "Claude rejected the conversation history. Try starting a new run."
    } else {
        return Ok(false);
    };
    anyhow::bail!("Claude Code request failed ({status}). {detail}")
}

pub(crate) fn browsed(item: &Value) -> Option<crate::event::Browse> {
    if item["type"] != "server_tool_use" || item["name"] != "web_search" {
        return None;
    }
    let query = item["input"]["query"].as_str()?;
    Some(crate::event::Browse::Search {
        queries: vec![query.into()],
    })
}

pub(crate) fn review(request: CompletionRequest, schema: Value) -> CompletionRequest {
    request.additional_params(json!({"output_config": {"format": {
        "type": "json_schema", "schema": schema
    }}}))
}

pub(crate) fn stream(
    access: &AuthContext,
    id: &str,
    session: &str,
    http: DynHttpClient,
    mut request: CompletionRequest,
) -> ModelStream {
    let mut config = AnthropicConfig::new(access.api_key.clone())
        .with_beta("oauth-2025-04-20")
        .with_beta("claude-code-20250219");
    // Derive optional headers from this attempt, including after a retry.
    if let Some(params) = &request.additional_params {
        if params.get("context_management").is_some() {
            config = config
                .with_beta("context-management-2025-06-27")
                .with_beta("compact-2026-01-12");
        }
        if params["thinking"]["type"] == "enabled" && !id.starts_with("claude-3-") {
            config = config.with_beta("interleaved-thinking-2025-05-14");
        }
    }
    config.dialect.quirks.auth = Auth::OptionalBearer;
    config.dialect.quirks.session_header = Some("x-claude-code-session-id");
    // Rig uses the cache key as the session header. Keep it stable across
    // retries, tool calls, reviews and later messages in this run.
    request.options.cache_key = Some(session.to_owned());
    // We consume tool arguments only once complete. No per-tool streaming
    // extension is needed to stream text or receive tool calls.
    let wire = config
        .completion(id)
        .with_prompt_caching()
        .with_tool_input_streaming(ToolInputStreaming::Off);
    Model::new(wire, DynHttpClient::new(MessagesHttp(http)))
        .stream(request.preamble(IDENTITY).max_tokens(16_384))
        .map_err(Box::new)
}

/// A rejected subscription cannot make progress by retrying the turn.
/// Other 429 responses can be short-lived request or token throttles.
pub(crate) fn limit_reached(error: &ProviderError) -> Option<String> {
    if error.provider_response_status()? != http::StatusCode::TOO_MANY_REQUESTS {
        return None;
    }
    let headers = error.provider_response_headers()?;
    let status = headers
        .get("anthropic-ratelimit-unified-status")?
        .to_str()
        .ok()?;
    if !status.trim().eq_ignore_ascii_case("rejected") {
        return None;
    }
    let reset = headers
        .get("anthropic-ratelimit-unified-reset")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .and_then(|s| {
            s.parse::<i64>()
                .ok()
                .or_else(|| s.parse::<jiff::Timestamp>().ok().map(|t| t.as_second()))
        })
        .and_then(crate::model::when);
    let mut reason =
        "Your Claude Code plan has reached its usage limit, so the agent stopped.".to_owned();
    if let Some(when) = reset {
        reason.push_str(&format!(
            " It resets at {when}. Send a message then to carry on."
        ));
    }
    Some(reason)
}

/// Respect Claude's explicit retry advice and subscription reset time.
/// Like the SDK, never wait longer than five minutes on a single retry.
pub(crate) fn retry_delay(error: &ProviderError, attempt: usize) -> Option<Duration> {
    if attempt >= 3 {
        return None;
    }
    let header = |key: &str| {
        error
            .provider_response_headers()?
            .get(key)?
            .to_str()
            .ok()
            .map(str::trim)
    };
    let report = error.report();
    let limited = matches!(report.http_status, Some(429 | 529))
        || matches!(
            report.code.as_deref(),
            Some("rate_limit_error" | "overloaded_error")
        );
    let retry = header("x-should-retry")
        .and_then(|value| value.to_ascii_lowercase().parse::<bool>().ok())
        .unwrap_or(match report.http_status {
            Some(status) if status >= 400 => status == 429 || status >= 500,
            _ => limited || report.retryable,
        });
    if !retry {
        return None;
    }
    let now = SystemTime::now();
    let advised = report
        .retry_after(now)
        .filter(|d| !d.is_zero())
        .or_else(|| {
            // The subscription reset may be epoch seconds or RFC 3339.
            // The first future reset across buckets is the next retry point.
            [
                "anthropic-ratelimit-unified-reset",
                "anthropic-ratelimit-requests-reset",
                "anthropic-ratelimit-input-tokens-reset",
                "anthropic-ratelimit-output-tokens-reset",
                "anthropic-ratelimit-tokens-reset",
            ]
            .into_iter()
            .filter_map(header)
            .filter_map(|value| {
                let at = match value.parse::<u64>() {
                    Ok(seconds) => UNIX_EPOCH.checked_add(Duration::from_secs(seconds))?,
                    Err(_) => SystemTime::try_from(value.parse::<jiff::Timestamp>().ok()?).ok()?,
                };
                at.duration_since(now).ok().filter(|wait| !wait.is_zero())
            })
            .min()
        });
    let fallback = if limited { 5 } else { 1 };
    let wait = advised.unwrap_or(Duration::from_secs(fallback << attempt));
    Some(wait.min(Duration::from_secs(300)))
}

/// The SDK uses Beta.Messages. Keep the query and extra CLI headers scoped
/// to this transport, away from token exchanges and OpenAI requests.
struct MessagesHttp(DynHttpClient);

fn beta(mut request: Request<Bytes>) -> Request<Bytes> {
    *request.uri_mut() = Uri::from_static("https://api.anthropic.com/v1/messages?beta=true");
    let headers = request.headers_mut();
    headers.insert("x-app", HeaderValue::from_static("cli"));
    headers.insert(
        "user-agent",
        HeaderValue::from_static("claude-cli/2.1.280 (external, cli)"),
    );
    headers.insert(
        "anthropic-dangerous-direct-browser-access",
        HeaderValue::from_static("true"),
    );
    request
}

impl HttpClientExt for MessagesHttp {
    fn send(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = Result<Response<LazyBody>>> + WasmCompatSend + 'static {
        self.0.send(beta(request))
    }

    fn send_multipart(
        &self,
        request: Request<MultipartForm>,
    ) -> impl Future<Output = Result<Response<LazyBody>>> + WasmCompatSend + 'static {
        self.0.send_multipart(request)
    }

    fn send_streaming(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = Result<StreamingResponse>> + WasmCompatSend {
        self.0.send_streaming(beta(request))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::{HeaderMap, StatusCode};

    #[test]
    fn a_zero_retry_after_still_observes_the_first_future_reset() {
        let limited = ProviderError::from_http_response(StatusCode::TOO_MANY_REQUESTS, "");
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", HeaderValue::from_static("0"));
        headers.insert(
            "anthropic-ratelimit-unified-reset",
            HeaderValue::from_static("4102444800"),
        );
        headers.insert(
            "anthropic-ratelimit-requests-reset",
            HeaderValue::from_static("2000-01-01T00:00:00Z"),
        );
        let soon = jiff::Timestamp::try_from(SystemTime::now() + Duration::from_secs(90)).unwrap();
        headers.insert(
            "anthropic-ratelimit-tokens-reset",
            soon.to_string().parse().unwrap(),
        );
        let delay = retry_delay(&limited.with_response_headers(Some(headers)), 0).unwrap();
        assert!((85..=90).contains(&delay.as_secs()), "{delay:?}");
    }

    #[test]
    fn only_a_rejected_subscription_stops_at_the_plan_limit() {
        let limited = ProviderError::from_http_response(StatusCode::TOO_MANY_REQUESTS, "private");
        let mut headers = HeaderMap::new();
        headers.insert(
            "anthropic-ratelimit-unified-reset",
            HeaderValue::from_static("4102444800"),
        );
        assert_eq!(
            limit_reached(&limited.clone().with_response_headers(Some(headers.clone()))),
            None
        );
        headers.insert(
            "anthropic-ratelimit-unified-status",
            HeaderValue::from_static("rejected"),
        );
        let reason = limit_reached(&limited.with_response_headers(Some(headers))).unwrap();
        assert!(reason.contains(&crate::model::when(4102444800).unwrap()));
        assert!(!reason.contains("private"));
    }

    #[test]
    fn subscription_limits_honor_provider_retry_advice() {
        let limited = ProviderError::from_http_response(StatusCode::TOO_MANY_REQUESTS, "");
        assert_eq!(retry_delay(&limited, 0), Some(Duration::from_secs(5)));
        assert_eq!(retry_delay(&limited, 1), Some(Duration::from_secs(10)));
        assert_eq!(retry_delay(&limited, 3), None);
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", HeaderValue::from_static("12"));
        assert_eq!(
            retry_delay(
                &limited.clone().with_response_headers(Some(headers.clone())),
                1
            ),
            Some(Duration::from_secs(12))
        );
        headers.insert("retry-after", HeaderValue::from_static("600"));
        assert_eq!(
            retry_delay(
                &limited.clone().with_response_headers(Some(headers.clone())),
                0
            ),
            Some(Duration::from_secs(300))
        );
        headers.insert("x-should-retry", HeaderValue::from_static("false"));
        assert_eq!(
            retry_delay(&limited.with_response_headers(Some(headers)), 0),
            None
        );
    }
}
