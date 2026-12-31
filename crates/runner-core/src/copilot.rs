//! GitHub's device grant renews a short-lived Copilot session. Only that
//! session goes to the model, or to a runner after cloud handover.

mod limits;
pub use limits::limits;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use rig_core::catalog::ModelSpec;
use rig_core::completion::CompletionRequest;
use rig_core::http_client::DynHttpClient;
use rig_core::providers::auth::{
    AuthContext, AuthError, DeviceCodeHandler, MemoryTokenStore, TokenStore,
};
use rig_core::providers::copilot::{
    self,
    auth::{AuthSource, Authenticator},
};
use rig_core::providers::openai::{OpenAIConfig, wire::OpenAiWire};
use serde::Deserialize;

use crate::chatgpt::SignInPrompt;
use crate::event::Event;
use crate::login::Credential;
use crate::model::{Level, ModelChoice, ModelStream};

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

pub async fn refresh(http: &DynHttpClient, github: &str) -> Result<Credential> {
    tokio::time::timeout(
        Duration::from_secs(30),
        exchange(http, Some(github), DeviceCodeHandler::default()),
    )
    .await
    .context("GitHub took too long to renew the Copilot session.")?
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
    ensure!(
        session.api_key.expose().trim() != grant.trim(),
        "GitHub did not return a separate Copilot session."
    );
    ensure!(
        record.expires_at > jiff::Timestamp::now().as_second(),
        "GitHub returned an expired Copilot session."
    );
    Ok(Credential {
        access_token: session.api_key.expose().to_owned(),
        refresh_token: grant.to_owned(),
        expires_at: record.expires_at,
        account_id: None,
        id_token: None,
    })
}

/// The prefix is ours. Rig and GitHub both use the bare id.
pub(crate) fn bare(model: &str) -> &str {
    model.trim().strip_prefix(PREFIX).unwrap_or(model)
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
pub(crate) fn split(events: &[Event]) -> Option<usize> {
    let at = events
        .iter()
        .rposition(|e| matches!(e, Event::Assistant { .. }))?;
    let calls = matches!(&events[at], Event::Assistant { calls, .. } if !calls.is_empty());
    let start = at + usize::from(!calls);
    (start > 0 && start < events.len()).then_some(start)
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

fn choice(id: &str, name: &str) -> ModelChoice {
    let known = spec(id);
    let levels = known.and_then(|s| s.reasoning.levels()).unwrap_or_default();
    ModelChoice {
        id: format!("{PREFIX}{id}"),
        name: format!("{name} (Copilot)"),
        about: "GitHub Copilot subscription".into(),
        compact_at: Some(compact_at(id)),
        images: known.is_none_or(|s| s.input.image),
        levels: levels
            .iter()
            .map(|e| Level {
                effort: e.as_str().into(),
                about: String::new(),
            })
            .collect(),
        default_level: known
            .and_then(|s| s.reasoning.default_effort())
            .map(|e| e.as_str().into()),
        ..ModelChoice::default()
    }
}

pub fn models() -> Vec<ModelChoice> {
    vec![choice(bare(DEFAULT_MODEL), "GPT-5.3 Codex")]
}

pub(crate) async fn list_models(access: &AuthContext, http: &DynHttpClient) -> Vec<ModelChoice> {
    let client =
        OpenAIConfig::with_key(&copilot::DIALECT, access.api_key.clone()).connect(http.clone());
    let Ok(Ok(list)) = tokio::time::timeout(Duration::from_secs(10), client.list_models()).await
    else {
        return models();
    };
    let mut seen = std::collections::HashSet::new();
    let mut choices = Vec::new();
    for item in list {
        let id = &item.id;
        if item.r#type.as_deref() != Some("chat")
            || item.supports_tool_calls == Some(false)
            || id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
            || !seen.insert(id.clone())
        {
            continue;
        }
        choices.push(choice(id, item.name.as_deref().unwrap_or(id)));
    }
    if choices.is_empty() {
        models()
    } else {
        choices
    }
}

pub(crate) fn configure(
    mut request: CompletionRequest,
    model: &str,
    effort: Option<&str>,
) -> CompletionRequest {
    if let Some(level) = spec(bare(model))
        .and_then(|s| s.reasoning.levels())
        .and_then(|levels| levels.iter().find(|level| Some(level.as_str()) == effort))
    {
        request.options.reasoning = Some((*level).into());
    }
    if bare(model).starts_with("gpt-") && matches!(offline(model), OpenAiWire::Responses(_)) {
        request = request.additional_params(serde_json::json!({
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
