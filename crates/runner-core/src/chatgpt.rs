//! ChatGPT sign-in and model configuration.

use std::hash::{BuildHasher as _, RandomState};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, ensure};
use futures_util::StreamExt;
use serde::Deserialize;

use rig_core::Model;
use rig_core::completion::CompletionRequest;
use rig_core::error::ProviderError;
use rig_core::http_client::{self, Bytes, DynHttpClient, HttpClientExt as _};
use rig_core::providers::auth::{AuthContext, AuthError, DeviceCodeHandler, FileTokenStore};
use rig_core::providers::chatgpt;
use rig_core::providers::chatgpt::auth::{self, AuthSource, Authenticator};
use rig_core::providers::openai::OpenAIConfig;
use rig_core::providers::openai::wire::OpenAiWire;
use serde_json::{Value, json};

use crate::event::Browse;
use crate::model::{Level, Limits, ModelChoice, ModelStream, Window, when};

pub use rig_core::providers::chatgpt::DEFAULT_MODEL;
pub use rig_core::providers::chatgpt::auth::{SignInMethod, SignedOut};

/// What the user has to do to sign in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignInPrompt {
    /// Finish on this page, which `opened` says is already in their browser.
    Page { url: String, opened: bool },
    /// Enter `code` at `url`, on any device.
    Code { url: String, code: String },
}

pub(crate) fn authenticator(store: FileTokenStore) -> Authenticator {
    Authenticator::new(
        AuthSource::OAuth,
        store,
        DeviceCodeHandler::default(),
        false,
    )
    .with_app_name("gratefulagents")
}

/// Sign in again, replacing any stored sign-in. `prompt` is told what the
/// user has to do. Dropping the future gives up.
pub(crate) async fn sign_in(
    auth: &Authenticator,
    http: &DynHttpClient,
    method: SignInMethod,
    prompt: impl Fn(SignInPrompt) + Send + Sync + 'static,
) -> Result<(), AuthError> {
    let prompt = Arc::new(prompt);
    let on_code = prompt.clone();
    let auth = auth
        .clone()
        .with_device_code_handler(DeviceCodeHandler::new(move |code| {
            on_code(SignInPrompt::Code {
                url: code.verification_uri,
                code: code.user_code,
            })
        }));
    auth.sign_in(http, method, move |step| match step {
        auth::SignInPrompt::Browser(page) => prompt(SignInPrompt::Page {
            url: page.authorize_url,
            opened: page.browser_launched,
        }),
        // A code follows, which says all the user needs to know.
        auth::SignInPrompt::BrowserUnavailable(_) => {}
    })
    .await?;
    Ok(())
}

/// The model `id`, called with `access` alone. Local and cloud runs both come
/// through here, and neither needs the refresh token to do so.
pub fn model(access: &AuthContext, id: &str, http: DynHttpClient) -> Model<OpenAiWire> {
    let mut config = OpenAIConfig::with_key(&chatgpt::DIALECT, access.api_key.clone());
    if let Some(account_id) = &access.account_id {
        config = config.with_account_id(account_id);
    }
    config.connect(http).completion(id)
}

/// The version of Codex whose list of models this reads. ChatGPT leaves out
/// the models that need a newer one, so with a low one it lists none.
const CODEX_VERSION: &str = "0.178.0";
/// How long ChatGPT may take to list its models.
const LIST_TIME: Duration = Duration::from_secs(15);

fn authorized(request: http::request::Builder, access: &AuthContext) -> http::request::Builder {
    let mut request = request
        .header(
            "authorization",
            format!("Bearer {}", access.api_key.expose()),
        )
        .header("originator", "rig");
    if let Some(account) = &access.account_id {
        request = request.header("chatgpt-account-id", account);
    }
    request
}

/// Codex's standalone search (codex-rs/codex-api/src/search.rs). Its `input`
/// is optional: don't send recent messages along with the approved command.
pub(crate) async fn search(
    access: &AuthContext,
    http: &DynHttpClient,
    session: &str,
    model: &str,
    commands: Value,
) -> Result<Value> {
    let body = json!({
        "id":session, "model":model, "commands":commands,
        "settings":{"external_web_access":true}, "max_output_tokens":4096,
    });
    let url = format!("{}/alpha/search", chatgpt::DIALECT.base_url);
    let request = authorized(http::Request::post(url), access)
        .header("content-type", "application/json")
        .body(Bytes::from(serde_json::to_vec(&body)?))?;
    let response = http.send_streaming(request).await?;
    ensure!(response.status().is_success(), "ChatGPT search failed.");
    let mut body = response.into_body();
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        ensure!(
            bytes.len() + chunk.len() <= 512 * 1024,
            "Search response too large."
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&bytes)?)
}

/// The models the user's plan offers, best first, as Codex offers them.
pub async fn models(access: &AuthContext, http: &DynHttpClient) -> Result<Vec<ModelChoice>> {
    #[derive(Deserialize)]
    struct List {
        models: Vec<serde_json::Value>,
    }
    #[derive(Deserialize)]
    struct Listed {
        slug: String,
        display_name: String,
        #[serde(default)]
        description: Option<String>,
        visibility: String,
        #[serde(default)]
        priority: i64,
        #[serde(default)]
        context_window: Option<u32>,
        #[serde(default)]
        supported_reasoning_levels: Vec<serde_json::Value>,
        #[serde(default)]
        default_reasoning_level: Option<String>,
        /// Left out for a model that takes text and images, as Codex reads it.
        #[serde(default)]
        input_modalities: Option<Vec<String>>,
    }
    let url = format!(
        "{}/models?client_version={CODEX_VERSION}",
        chatgpt::DIALECT.base_url
    );
    let request = authorized(http::Request::get(url), access);
    let list = async {
        let reply = http.send(request.body(Bytes::new())?).await;
        // Without what came with it, which can be a whole web page.
        let reply = reply.map_err(|error| match error.non_success_status() {
            Some(status) => anyhow::anyhow!("it answered {status}"),
            None => error.into(),
        })?;
        let text = http_client::text(reply).await?;
        Ok(serde_json::from_str::<List>(&text)?)
    };
    let list = tokio::time::timeout(LIST_TIME, list)
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("it took too long")))
        .context("could not ask ChatGPT which models there are")?;
    let mut listed: Vec<Listed> = list
        .models
        .into_iter()
        // One in a form not known here hides no other.
        .filter_map(|model| serde_json::from_value(model).ok())
        .filter(|model: &Listed| model.visibility == "list")
        .filter(|model| crate::Provider::for_model(&model.slug) == crate::Provider::ChatGpt)
        // A smaller window would be full before the conversation is condensed.
        .filter(|model| {
            model
                .context_window
                .is_none_or(|window| window > COMPACT_AT)
        })
        .collect();
    listed.sort_by_key(|model| model.priority);
    let choice = |model: Listed| ModelChoice {
        id: model.slug,
        compact_at: Some(COMPACT_AT),
        max_output_tokens: None,
        thinking_budget: false,
        name: model.display_name,
        about: model.description.unwrap_or_default(),
        images: model
            .input_modalities
            .is_none_or(|kinds| kinds.iter().any(|kind| kind == "image")),
        levels: model
            .supported_reasoning_levels
            .into_iter()
            // Again, one in a form not known here hides no other.
            .filter_map(|level| serde_json::from_value(level).ok())
            .filter(|level: &Level| !level.effort.trim().is_empty())
            .collect(),
        default_level: model.default_reasoning_level,
    };
    Ok(listed.into_iter().map(choice).collect())
}

/// Ask for a summary to show as the agent works. No level means the model's own.
pub(crate) fn configure(request: CompletionRequest, effort: Option<&str>) -> CompletionRequest {
    let mut reasoning = json!({"summary": "auto"});
    if let Some(effort) = effort {
        reasoning["effort"] = json!(effort);
    }
    request.additional_params(json!({"reasoning": reasoning}))
}

/// The tokens of conversation at which OpenAI condenses it. Every model we can
/// use has a window of at least 272,000, and above that each token costs more.
pub const COMPACT_AT: u32 = 240_000;

/// Waits before asking again after a failure that may pass.
const RETRIES: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(10),
    Duration::from_secs(30),
];
/// The longest wait ChatGPT may ask for that is waited out.
const MAX_WAIT: Duration = Duration::from_secs(5 * 60);

/// How long to wait where `planned` is ours and `asked` what ChatGPT asked
/// for, if it did. Up to a quarter more, by `chance` from 0 to 1, so that
/// agents that failed together do not all come back at once. None if it asks
/// for too long a wait.
fn wait(planned: Duration, asked: Option<Duration>, chance: f64) -> Option<Duration> {
    let least = asked.map_or(planned, |asked| asked.max(planned));
    (least <= MAX_WAIT).then(|| least.mul_f64(1.0 + chance / 4.0))
}

/// A number from 0 to 1, another each time.
pub(crate) fn retry_delay(error: &ProviderError, attempt: usize) -> Option<Duration> {
    let planned = RETRIES.get(attempt).filter(|_| error.is_retryable())?;
    wait(
        *planned,
        error.report().retry_after(SystemTime::now()),
        chance(),
    )
}

fn chance() -> f64 {
    RandomState::new().hash_one(()) as f64 / u64::MAX as f64
}

/// What to tell the user if `error` is ChatGPT saying that the plan's limit
/// is reached, which asking again does not change until it resets.
pub(crate) fn limit_reached(error: &ProviderError) -> Option<String> {
    if error.provider_response_status()? != http::StatusCode::TOO_MANY_REQUESTS {
        return None;
    }
    let body: Value = serde_json::from_str(error.provider_response_body()?).ok()?;
    let error = &body["error"];
    if error["type"] != "usage_limit_reached" {
        return None;
    }
    let mut said =
        "The usage limit of your ChatGPT plan is reached, so the agent stopped.".to_owned();
    let resets = error["resets_at"].as_i64().or_else(|| {
        let after = error["resets_in_seconds"].as_i64()?;
        Some(jiff::Timestamp::now().as_second() + after)
    });
    if let Some(when) = resets.and_then(when) {
        said.push_str(&format!(
            " It resets at {when}; send a message then to carry on."
        ));
    }
    Some(said)
}

/// How long ChatGPT may take to say what is left of the plan.
const LIMITS_TIME: Duration = Duration::from_secs(15);

/// What is left of the plan of the sign-in with `access`, its access token,
/// in `account`, as ChatGPT says, where Codex asks for it (its
/// backend-client, `rate_limit_status_url`).
pub async fn limits(access: &str, account: Option<&str>, http: &DynHttpClient) -> Result<Limits> {
    let base = chatgpt::DIALECT.base_url;
    let url = format!("{}/wham/usage", base.strip_suffix("/codex").unwrap_or(base));
    let mut request = http::Request::get(url).header("authorization", format!("Bearer {access}"));
    if let Some(account) = account {
        request = request.header("chatgpt-account-id", account);
    }
    let asked = async {
        let reply = http.send(request.body(Bytes::new())?).await;
        let reply = reply.map_err(|error| match error.non_success_status() {
            Some(status) => anyhow::anyhow!("it answered {status}"),
            None => error.into(),
        })?;
        let text = http_client::text(reply).await?;
        anyhow::Ok(serde_json::from_str::<Value>(&text)?)
    };
    let said = tokio::time::timeout(LIMITS_TIME, asked)
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("it took too long")))
        .context("could not ask ChatGPT what is left of the plan")?;
    Ok(read_limits(&said, jiff::Timestamp::now().as_second()))
}

/// The limits in what ChatGPT `said` at `now`: its `rate_limit`, in the form
/// of Codex's `RateLimitStatusPayload`.
fn read_limits(said: &Value, now: i64) -> Limits {
    let limit = &said["rate_limit"];
    let window = |window: &Value| {
        let used_percent = window["used_percent"].as_f64()?;
        let seconds = window["limit_window_seconds"].as_i64().filter(|s| *s > 0);
        let resets_at = window["reset_at"].as_i64().filter(|at| *at > 0);
        let after = window["reset_after_seconds"]
            .as_i64()
            .map(|after| now + after);
        Some(Window {
            minutes: seconds.map(|seconds| seconds / 60),
            used_percent: used_percent.clamp(0.0, 100.0),
            resets_at: resets_at.or(after),
        })
    };
    let mut windows: Vec<Window> = ["primary_window", "secondary_window"]
        .iter()
        .filter_map(|name| window(&limit[name]))
        .collect();
    windows.sort_by_key(|window| window.minutes.unwrap_or(i64::MAX));
    Limits {
        windows,
        reached: limit["limit_reached"] == true || limit["allowed"] == false,
        at: now,
    }
}

/// What the model did on the web, if `item` is about that and it worked.
pub(crate) fn browsed(item: &Value) -> Option<Browse> {
    if item["type"] != "web_search_call" || item["status"] == "failed" {
        return None;
    }
    let action = &item["action"];
    let text = |name: &str| action[name].as_str().unwrap_or_default().to_owned();
    let step = match action["type"].as_str()? {
        "search" => {
            let queries = action["queries"].as_array().into_iter().flatten();
            let mut queries: Vec<String> = queries
                .filter_map(|query| Some(query.as_str()?.to_owned()))
                .collect();
            if queries.is_empty() {
                queries.push(text("query"));
            }
            Browse::Search { queries }
        }
        "open_page" => Browse::Open { url: text("url") },
        "find_in_page" => Browse::Find {
            url: text("url"),
            text: text("pattern"),
        },
        _ => return None,
    };
    Some(step)
}

pub(crate) fn review(request: CompletionRequest, schema: Value) -> CompletionRequest {
    request
        .model::<&str>(crate::review::MODEL)
        .additional_params(json!({"text": {"format": {
            "type": "json_schema", "name": "review", "strict": true, "schema": schema
        }}}))
}

pub(crate) fn stream_request(request: CompletionRequest) -> CompletionRequest {
    request.additional_params(json!({
        "context_management": [{"type": "compaction", "compact_threshold": COMPACT_AT}],
    }))
}

pub(crate) fn stream(
    access: &AuthContext,
    id: &str,
    http: DynHttpClient,
    request: CompletionRequest,
) -> ModelStream {
    model(access, id, http)
        .stream(stream_request(request))
        .map_err(Box::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_is_as_long_as_chatgpt_asks_and_never_the_same_for_all() {
        let seconds = Duration::from_secs;
        assert_eq!(wait(seconds(1), None, 0.0), Some(seconds(1)));
        assert_eq!(wait(seconds(4), None, 1.0), Some(seconds(5)));
        assert_eq!(wait(seconds(1), Some(seconds(60)), 0.0), Some(seconds(60)));
        assert_eq!(wait(seconds(30), Some(seconds(2)), 0.0), Some(seconds(30)));
        assert_eq!(wait(seconds(1), Some(seconds(3600)), 0.0), None);
        let some: Vec<f64> = (0..20).map(|_| chance()).collect();
        assert!(some.iter().all(|chance| (0.0..=1.0).contains(chance)));
        assert!(some.iter().any(|chance| *chance != some[0]));
    }

    const NOW: i64 = 1_798_700_000;

    #[test]
    fn the_plan_is_read_as_codex_reads_it() {
        // As Codex's app-server tests give it (codex-rs/app-server/tests/suite/v2/rate_limits.rs).
        let said = json!({
            "plan_type": "pro",
            "rate_limit": {
                "allowed": true, "limit_reached": false,
                "primary_window": {"used_percent": 42, "limit_window_seconds": 18000,
                                   "reset_after_seconds": 120, "reset_at": NOW + 120},
                "secondary_window": {"used_percent": 5, "limit_window_seconds": 604800,
                                     "reset_after_seconds": 43200, "reset_at": NOW + 43200},
            },
            "additional_rate_limits": [{"limit_name": "codex_other", "metered_feature": "codex_other",
                                        "rate_limit": {"allowed": true, "limit_reached": false}}],
            "rate_limit_reset_credits": {"available_count": 3},
        });
        let limits = read_limits(&said, NOW);
        let windows: Vec<(Option<i64>, f64, Option<i64>)> = limits
            .windows
            .iter()
            .map(|window| (window.minutes, window.used_percent, window.resets_at))
            .collect();
        assert_eq!(
            windows,
            [
                (Some(300), 42.0, Some(NOW + 120)),
                (Some(10_080), 5.0, Some(NOW + 43200))
            ]
        );
        assert!(!limits.reached);
        assert_eq!(limits.at, NOW);

        // Only what is known: no window, one, or one of an unknown length.
        let none = json!({"plan_type": "plus", "rate_limit": null});
        assert_eq!(read_limits(&none, NOW).windows, []);
        let odd = json!({"rate_limit": {"allowed": false, "limit_reached": true,
            "secondary_window": {"used_percent": 100, "limit_window_seconds": 0,
                                 "reset_after_seconds": 60}}});
        let odd = read_limits(&odd, NOW);
        assert!(odd.reached);
        let window = Window {
            minutes: None,
            used_percent: 100.0,
            resets_at: Some(NOW + 60),
        };
        assert_eq!(odd.windows, [window]);
    }

    #[test]
    fn a_reached_limit_is_told_plainly() {
        // As Codex's own test has ChatGPT say it (codex-rs/core/tests/suite/client.rs).
        let body = json!({"error": {"type": "usage_limit_reached", "message": "limit reached",
                                    "resets_at": 1704067242, "plan_type": "pro"}});
        let reached = |status: u16, body: &Value| {
            let status = http::StatusCode::from_u16(status).unwrap();
            limit_reached(&ProviderError::from_http_response(status, body.to_string()))
        };
        let said = reached(429, &body).unwrap();
        assert!(
            said.starts_with("The usage limit of your ChatGPT plan is reached"),
            "{said}"
        );
        assert!(said.contains(&when(1704067242).unwrap()), "{said}");
        assert!(reached(429, &json!({"error": {"type": "rate_limit_exceeded"}})).is_none());
        assert!(reached(500, &body).is_none());
        let unknown = json!({"error": {"type": "usage_limit_reached"}});
        assert!(!reached(429, &unknown).unwrap().contains("resets"));
    }
}
