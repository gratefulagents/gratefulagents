//! GitHub's device grant renews a short-lived Copilot session. Only that
//! session goes to the model, or to a runner after cloud handover.

mod limits;
pub use limits::limits;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use rig_core::catalog::ModelSpec;
use rig_core::completion::CompletionRequest;
use rig_core::http_client::{Bytes, DynHttpClient, HttpClientExt as _};
use rig_core::providers::auth::{
    AuthContext, AuthError, DeviceCodeHandler, MemoryTokenStore, TokenStore,
};
use rig_core::providers::copilot::{
    self,
    auth::{AuthSource, Authenticator},
};
use rig_core::providers::openai::OpenAIConfig;
use rig_core::providers::openai::wire::{Models, OpenAiWire};
use rig_core::wire::{Mode, Wire};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::RejectedToken;
use crate::chatgpt::SignInPrompt;
use crate::event::Event;
use crate::login::Credential;
use crate::model::{Answered, Level, ModelChoice, ModelStream};

pub const PREFIX: &str = "copilot/";
pub const DEFAULT_MODEL: &str = "copilot/gpt-5.3-codex";

#[derive(Debug)]
pub struct Refused;

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GitHub rejected the Copilot sign-in. Sign in again.")
    }
}

impl std::error::Error for Refused {}

pub(crate) async fn sign_in(
    http: &DynHttpClient,
    prompt: impl Fn(SignInPrompt) + Send + Sync + 'static,
) -> Result<Credential> {
    let codes = DeviceCodeHandler::new(move |code| {
        prompt(SignInPrompt::Code {
            // The desktop opens this URL. Only the GitHub.com flow is supported.
            url: "https://github.com/login/device".into(),
            code: code.user_code,
        });
    });
    tokio::time::timeout(Duration::from_secs(900), exchange(http, None, codes))
        .await
        .context("The GitHub code expired. Start sign-in again.")?
}

pub async fn refresh(
    http: &DynHttpClient,
    github: &str,
    rejected: Option<RejectedToken>,
) -> Result<Credential> {
    let fresh = tokio::time::timeout(
        Duration::from_secs(30),
        exchange(http, Some(github), DeviceCodeHandler::default()),
    )
    .await
    .context("GitHub took too long to renew the Copilot session.")??;
    // GitHub can return a cached session. This is not a grant refusal.
    ensure!(
        !rejected.is_some_and(|bad| bad.matches(&fresh.access_token)),
        "GitHub returned the Copilot session that was just rejected. Try again later."
    );
    Ok(fresh)
}

async fn exchange(
    http: &DynHttpClient,
    github: Option<&str>,
    codes: DeviceCodeHandler,
) -> Result<Credential> {
    // Rig saves the GitHub grant before it knows whether Copilot accepts it.
    // Don't replace a working sign-in until both steps have succeeded.
    let store = Arc::new(MemoryTokenStore::default());
    let source = match github {
        None => AuthSource::OAuth,
        Some(token) => AuthSource::GitHubAccessToken(token.to_owned()),
    };
    let auth = Authenticator::new(source, store.clone(), codes, github.is_none());
    let session = auth.auth_context(http).await.map_err(|error| {
        // Neither the reply nor OAuth's error_description is safe to show.
        let status = match error {
            AuthError::Message(message) if message == "GitHub device authorization was denied" => {
                return anyhow!("GitHub authorization was denied.");
            }
            AuthError::Message(message)
                if message == "GitHub device authorization expired before it completed" =>
            {
                return anyhow!("The GitHub code expired. Start sign-in again.");
            }
            AuthError::Http(reply) | AuthError::Reply { source: reply, .. } => {
                reply.non_success_status()
            }
            _ => None,
        };
        match status {
            Some(http::StatusCode::UNAUTHORIZED) => Refused.into(),
            Some(http::StatusCode::FORBIDDEN) => {
                anyhow!("GitHub denied access. Check that your account can use Copilot.")
            }
            Some(status) => anyhow!("GitHub answered {status}. Try again."),
            None => anyhow!("Could not finish GitHub Copilot sign-in. Try again."),
        }
    })?;
    #[derive(Deserialize)]
    struct Record {
        github_token: Option<String>,
        expires_at: i64,
    }
    let record = store.load(copilot::PROVIDER_NAME).await.ok().flatten();
    let record: Record = record
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .context("Missing GitHub Copilot session.")?;
    let grant = github
        .or(record.github_token.as_deref())
        .filter(|s| !s.trim().is_empty())
        .context("Missing GitHub authorization.")?;
    let token = session.api_key.expose().trim();
    ensure!(
        !token.is_empty() && token != grant.trim(),
        "GitHub did not return a separate Copilot session."
    );
    ensure!(
        record.expires_at > jiff::Timestamp::now().as_second() + 60,
        "GitHub returned a Copilot session with less than a minute left. Try again."
    );
    Ok(Credential {
        access_token: token.to_owned(),
        refresh_token: grant.to_owned(),
        expires_at: record.expires_at,
        account_id: None,
        id_token: None,
    })
}

/// The prefix is ours. Rig and GitHub both use the bare id.
pub(crate) fn bare(model: &str) -> &str {
    let model = model.trim();
    model.strip_prefix(PREFIX).unwrap_or(model)
}

pub(crate) fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
}

fn spec(id: &str) -> Option<&'static ModelSpec> {
    use rig_core::{catalog::Catalog, providers::registry::ProviderId};
    Some(
        Catalog::builtin()
            .get(ProviderId::catalog(copilot::PROVIDER_NAME)?, id)?
            .spec,
    )
}

/// Leave room for the reply and the next batch of tool results. The picker
/// and the runner use the same threshold even before discovery finishes.
pub fn compact_at(model: &str) -> u32 {
    let limit = spec(bare(model))
        .and_then(ModelSpec::input_limit)
        .unwrap_or(100_000);
    limit.min(300_000) * 4 / 5
}

#[derive(Debug)]
pub(crate) struct Full;

impl std::fmt::Display for Full {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "The conversation exceeds GitHub Copilot's context window. Start a shorter run.",
        )
    }
}

impl std::error::Error for Full {}

/// An oversized tool result or a switch to a smaller window may have left no
/// chance to compact. Preserve the latest input and any calls it answers.
pub(crate) fn split(events: &[Event], model: &str) -> Option<usize> {
    let at = events
        .iter()
        .rposition(|e| matches!(e, Event::Assistant { .. }))?;
    let calls = matches!(&events[at], Event::Assistant { calls, .. } if !calls.is_empty());
    let start = at + usize::from(!calls);
    // Don't prepend a second summary to a turn already condensed here.
    let first = events.len() - crate::event::history(events, model).len();
    (start > first && start < events.len()).then_some(start)
}

/// Chat Completions has no compaction item. Also cover Responses deployments
/// which ignore the option. Keep this turn (including any open calls) whole.
pub(crate) fn compact(model: &str, events: &[Event], turn: &mut Event, recovered: bool) {
    let Event::Assistant {
        compacted,
        native,
        usage,
        ..
    } = turn
    else {
        return;
    };
    if !*compacted
        && native["origin"]["provider"] == copilot::PROVIDER_NAME
        && (recovered
            || usage.input_tokens.saturating_add(usage.output_tokens)
                >= u64::from(compact_at(model)))
    {
        native["copilot_summary"] = crate::past::digest(events).into();
        *compacted = true;
    }
}

/// Only Responses supports the hosted web tool. For a Chat Completions
/// run the separate, reviewed lookup still uses the same Copilot account.
pub(crate) fn web_model(model: &str) -> &str {
    match offline(model) {
        OpenAiWire::Responses(_) => model,
        OpenAiWire::Chat(_) => DEFAULT_MODEL,
    }
}

fn efforts(id: &str, advertised: &Value) -> Vec<&'static str> {
    // Copilot can list a new model or a smaller set of levels than Rig knows.
    if let Some(list) = advertised.as_array() {
        return ["none", "minimal", "low", "medium", "high", "xhigh", "max"]
            .into_iter()
            .filter(|&name| list.iter().any(|value| value == name))
            .collect();
    }
    if advertised == false {
        return Vec::new();
    }
    match spec(id).and_then(|s| s.reasoning.levels()) {
        Some(levels) => levels.iter().map(|e| e.as_str()).collect(),
        // Both shipped after Rig's catalogue. Older replies omit the list.
        None if matches!(id, "claude-opus-5.6" | "claude-sonnet-5.6") => {
            vec!["low", "medium", "high", "xhigh", "max"]
        }
        None => Vec::new(),
    }
}

fn choice(id: &str, name: &str, supports: &Value) -> ModelChoice {
    let known = spec(id);
    let levels = efforts(id, &supports["reasoning_effort"]);
    ModelChoice {
        id: format!("{PREFIX}{id}"),
        name: format!("{name} (Copilot)"),
        about: "GitHub Copilot subscription".into(),
        compact_at: Some(compact_at(id)),
        images: supports["vision"]
            .as_bool()
            .unwrap_or_else(|| known.is_none_or(|s| s.input.image)),
        default_level: known
            .and_then(|s| s.reasoning.default_effort())
            .filter(|e| levels.contains(&e.as_str()))
            .map(|e| e.as_str().into()),
        levels: levels
            .into_iter()
            .map(|effort| Level {
                effort: effort.into(),
                about: String::new(),
            })
            .collect(),
        ..ModelChoice::default()
    }
}

pub fn models() -> Vec<ModelChoice> {
    vec![choice(bare(DEFAULT_MODEL), "GPT-5.3 Codex", &Value::Null)]
}

pub(crate) async fn list_models(
    access: &AuthContext,
    http: &DynHttpClient,
) -> Result<Vec<ModelChoice>> {
    // Use Rig's endpoint and editor headers. Its generic ModelList omits
    // account policy, picker visibility and which routes a model accepts.
    let read = async {
        let config = OpenAIConfig::with_key(&copilot::DIALECT, access.api_key.clone());
        let encoded = Models::new(config).encode(None, Mode::Unary)?;
        let reply = http
            .send(encoded.request.map(|_| Bytes::new()))
            .await
            .map_err(|e| match e.non_success_status() {
                Some(status) => Answered(status).into(),
                None => anyhow!("Could not list GitHub Copilot models."),
            })?;
        if !reply.status().is_success() {
            return Err(Answered(reply.status()).into());
        }
        Ok::<Value, anyhow::Error>(serde_json::from_slice(&reply.into_body().await?)?)
    };
    let list = match tokio::time::timeout(Duration::from_secs(10), read).await {
        Ok(Ok(list)) => list,
        Ok(Err(error)) if crate::model::unauthorized(&error) => {
            return Err(error.context("GitHub Copilot rejected the session"));
        }
        _ => return Ok(models()),
    };
    let mut seen = std::collections::HashSet::new();
    let mut choices = Vec::new();
    for item in list["data"].as_array().into_iter().flatten() {
        let id = item["id"].as_str().unwrap_or_default();
        let supports = &item["capabilities"]["supports"];
        if item["capabilities"]["type"] != "chat"
            || supports["tool_calls"] == false
            || supports["streaming"] == false
            || matches!(
                item["policy"]["state"].as_str(),
                Some("disabled" | "unconfigured")
            )
            || (item["model_picker_enabled"] == false && item["model_picker_category"].is_null())
            || !valid_id(id)
        {
            continue;
        }
        if let Some(endpoints) = item["supported_endpoints"].as_array() {
            let path = match offline(id) {
                OpenAiWire::Chat(_) => "/chat/completions",
                OpenAiWire::Responses(_) => "/responses",
            };
            if !endpoints.iter().any(|endpoint| endpoint == path) {
                continue;
            }
        }
        if seen.insert(id) {
            choices.push(choice(id, item["name"].as_str().unwrap_or(id), supports));
        }
    }
    Ok(if choices.is_empty() {
        models()
    } else {
        choices
    })
}

pub(crate) fn configure(
    mut request: CompletionRequest,
    model: &str,
    effort: Option<&str>,
    models: &[ModelChoice],
) -> CompletionRequest {
    let responses = matches!(offline(model), OpenAiWire::Responses(_));
    let listed = models.iter().find(|m| m.id == model);
    if let Some(level) = effort.filter(|level| match listed {
        Some(choice) => choice.has_effort(level),
        None => efforts(bare(model), &Value::Null).contains(level),
    }) {
        // Rig rejects typed reasoning on Chat and some advertised levels on Responses.
        request = request.additional_params(if responses {
            json!({"reasoning": {"effort": level}})
        } else {
            json!({"reasoning_effort": level})
        });
    }
    if responses && bare(model).starts_with("gpt-") {
        request = request.additional_params(json!({
            "context_management": [{"type":"compaction", "compact_threshold":compact_at(model)}]
        }));
    }
    request
}

pub(crate) fn offline(model: &str) -> OpenAiWire {
    OpenAiWire::new(
        OpenAIConfig::with_key(&copilot::DIALECT, "offline"),
        bare(model),
    )
}

pub(crate) fn stream(
    access: &AuthContext,
    model: &str,
    http: DynHttpClient,
    request: CompletionRequest,
) -> ModelStream {
    // Rig validates the session's proxy-ep before using it as the API host.
    OpenAIConfig::with_key(&copilot::DIALECT, access.api_key.clone())
        .connect(http)
        .completion(bare(model))
        .stream(request)
        .map_err(Box::new)
}
