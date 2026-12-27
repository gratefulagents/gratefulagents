//! ChatGPT sign-in and model configuration.

use std::fmt;
use std::hash::{BuildHasher as _, RandomState};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::StreamExt;
use serde::Deserialize;
use serde::de::DeserializeOwned;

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
use crate::login::{Credential, refresh_refused};
use crate::model::{Allowance, Level, Limits, ModelChoice, ModelStream, Window, when};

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

/// Sign in again, replacing any sign-in in `store`. `prompt` is told what the
/// user has to do. Dropping the future gives up.
pub(crate) async fn sign_in(
    store: FileTokenStore,
    http: &DynHttpClient,
    method: SignInMethod,
    prompt: impl Fn(SignInPrompt) + Send + Sync + 'static,
) -> Result<()> {
    let prompt = Arc::new(prompt);
    let on_code = prompt.clone();
    let codes = DeviceCodeHandler::new(move |code| {
        on_code(SignInPrompt::Code {
            url: code.verification_uri,
            code: code.user_code,
        })
    });
    let auth =
        Authenticator::new(AuthSource::OAuth, store, codes, false).with_app_name("gratefulagents");
    let signed_in = auth.sign_in(http, method, move |step| match step {
        auth::SignInPrompt::Browser(page) => prompt(SignInPrompt::Page {
            url: page.authorize_url,
            opened: page.browser_launched,
        }),
        // A code follows, which says all the user needs to know.
        auth::SignInPrompt::BrowserUnavailable(_) => {}
    });
    signed_in.await.map(drop).map_err(|error| {
        let status = match &error {
            AuthError::Http(reply) | AuthError::Reply { source: reply, .. } => {
                reply.non_success_status()
            }
            _ => None,
        };
        match status {
            // Without what came with it, which can be a whole web page.
            Some(status) => anyhow!("OpenAI answered {status}. Try again."),
            None => error.into(),
        }
    })
}

/// Codex's, which we sign in as.
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
/// Where a sign-in is refreshed and revoked, as Codex does it
/// (codex-rs/login/src/auth/manager.rs).
const OAUTH: &str = "https://auth.openai.com/oauth";
/// As long as Codex waits. The refresh token is spent once this is sent, so
/// giving up too soon ends the sign-in.
const REFRESH_TIME: Duration = Duration::from_secs(45);
const REVOKE_TIME: Duration = Duration::from_secs(10);

/// Shared with the cloud server, which owns refresh after handover.
pub fn refresh_body(refresh: &str) -> Value {
    json!({"client_id": CLIENT_ID, "grant_type": "refresh_token", "refresh_token": refresh})
}

/// Revoking the refresh token ends the whole sign-in.
pub fn revoke_body(refresh: &str) -> Value {
    json!({"token": refresh, "token_type_hint": "refresh_token", "client_id": CLIENT_ID})
}

/// OpenAI's answer to a refresh. No `Debug`: it holds tokens.
#[derive(Deserialize)]
pub struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
    expires_in: Option<i64>,
}

impl TokenResponse {
    /// The sign-in that takes the place of `old`, which keeps what the
    /// answer leaves out.
    pub fn credential(self, old: Credential) -> Credential {
        let expires_at = claims(&self.access_token)
            .and_then(|claims| claims["exp"].as_i64())
            .or_else(|| self.expires_in.map(|seconds| now() + seconds))
            // Every token OpenAI gives says when it expires; keep one that
            // does not for an hour.
            .unwrap_or_else(|| now() + 3600);
        let account_id = account_of(self.id_token.as_deref())
            .or_else(|| account_of(Some(&self.access_token)))
            .or(old.account_id);
        Credential {
            access_token: self.access_token,
            refresh_token: self.refresh_token.unwrap_or(old.refresh_token),
            id_token: self.id_token.or(old.id_token),
            expires_at,
            account_id,
        }
    }
}

/// What a JWT says of itself, unchecked.
pub(crate) fn claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()
}

/// The ChatGPT account a token is for.
pub fn account_of(token: Option<&str>) -> Option<String> {
    let claims = claims(token?)?;
    let account = claims["https://api.openai.com/auth"]["chatgpt_account_id"].as_str()?;
    Some(account.to_owned())
}

pub(crate) fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

/// The sign-in is over: OpenAI no longer takes its refresh token, or there
/// is none.
#[derive(Debug)]
pub(crate) struct Refused;

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Your ChatGPT sign-in has ended. Sign in again.")
    }
}

impl std::error::Error for Refused {}

/// Exchange `old` for a new sign-in, or [`Refused`].
pub(crate) async fn refresh(http: &DynHttpClient, old: Credential) -> Result<Credential> {
    let body = refresh_body(&old.refresh_token);
    let (status, said) = post(http, "token", &body, REFRESH_TIME).await?;
    if refresh_refused(status, &String::from_utf8_lossy(&said)) {
        return Err(Refused.into());
    }
    ensure!(status.is_success(), "OpenAI answered {status}.");
    let new: TokenResponse =
        serde_json::from_slice(&said).map_err(|_| anyhow!("Could not read OpenAI's answer."))?;
    Ok(new.credential(old))
}

pub(crate) async fn revoke(http: &DynHttpClient, refresh: &str) -> Result<()> {
    let (status, _) = post(http, "revoke", &revoke_body(refresh), REVOKE_TIME).await?;
    ensure!(status.is_success(), "OpenAI answered {status}.");
    Ok(())
}

/// What OpenAI answers may repeat a token, so it is read but never shown.
async fn post(
    http: &DynHttpClient,
    path: &str,
    body: &Value,
    time: Duration,
) -> Result<(http::StatusCode, Bytes)> {
    let request = http::Request::post(format!("{OAUTH}/{path}"))
        .header("content-type", "application/json")
        .body(Bytes::from(serde_json::to_vec(body)?))?;
    let asked = async {
        let reply = match http.send(request).await {
            Ok(reply) => reply,
            Err(error) => {
                let status = error
                    .non_success_status()
                    .context("Could not reach OpenAI.")?;
                let said = error.non_success_body().unwrap_or_default().to_owned();
                return Ok((status, said.into()));
            }
        };
        let status = reply.status();
        let said = reply.into_body().await;
        let said = said.map_err(|_| anyhow!("Could not read OpenAI's answer."))?;
        Ok((status, said))
    };
    tokio::time::timeout(time, asked)
        .await
        .unwrap_or_else(|_| Err(anyhow!("OpenAI took too long to answer.")))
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
/// How long ChatGPT may take to list its models, or to say what is left of
/// the plan.
const ASK_TIME: Duration = Duration::from_secs(15);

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

/// A refusal without what came with it, which can be a whole web page.
#[derive(Debug)]
struct Answered(http::StatusCode);

impl fmt::Display for Answered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "it answered {}", self.0)
    }
}

impl std::error::Error for Answered {}

/// Whether `error` is ChatGPT no longer taking the access token, which a new
/// one mends.
pub(crate) fn unauthorized(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<Answered>()
        .is_some_and(|Answered(status)| *status == http::StatusCode::UNAUTHORIZED)
}

async fn get<T: DeserializeOwned>(
    url: &str,
    access: &AuthContext,
    http: &DynHttpClient,
) -> Result<T> {
    let request = authorized(http::Request::get(url), access).body(Bytes::new())?;
    let asked = async {
        let reply = http.send(request).await;
        let reply = reply.map_err(|error| match error.non_success_status() {
            Some(status) => Answered(status).into(),
            None => anyhow::Error::from(error),
        })?;
        Ok(serde_json::from_str(&http_client::text(reply).await?)?)
    };
    tokio::time::timeout(ASK_TIME, asked)
        .await
        .unwrap_or_else(|_| Err(anyhow!("it took too long")))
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
    let list: List = get(&url, access, http)
        .await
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
            // How Codex itself keeps going for hours, not how hard to think.
            .filter(|level| level.effort != "persistent")
            .collect(),
        default_level: model.default_reasoning_level,
    };
    Ok(listed.into_iter().map(choice).collect())
}

/// Ask for a summary to show as the agent works. No level means the model's
/// own. `levels` are those it has, least first, if known.
pub(crate) fn configure(
    request: CompletionRequest,
    effort: Option<&str>,
    levels: &[Level],
) -> CompletionRequest {
    let mut reasoning = json!({"summary": "auto"});
    if let Some(effort) = effort {
        // Listed for Codex, which delegates more with it. The API refuses it, so
        // Codex sends another in its place. Here that is the hardest one.
        let hardest = || levels.iter().rev().find(|level| level.effort != "ultra");
        let effort = match effort {
            "ultra" => hardest().map_or("max", |level| &level.effort),
            _ => effort,
        };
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

/// What holds up a whole ChatGPT workspace, by the `kind` ChatGPT gives it.
/// Someone has to change it: it does not pass.
fn workspace_limit(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "workspace_owner_credits_depleted" => {
            "Your ChatGPT workspace is out of credits. Add some to carry on."
        }
        "workspace_member_credits_depleted" => {
            "Your ChatGPT workspace is out of credits. Ask its owner to add some."
        }
        "workspace_owner_usage_limit_reached" => {
            "Your ChatGPT workspace has reached its spending limit. Raise it to carry on."
        }
        "workspace_member_usage_limit_reached" => {
            "You have reached your spending limit in your ChatGPT workspace. Ask its owner to \
             raise it."
        }
        _ => return None,
    })
}

/// What to tell the user if `error` is ChatGPT saying that the plan or the
/// account allows no more, which asking again does not change. It says so
/// instead of a reply or partway through one, as Codex reads it
/// (codex-rs/codex-api/src/api_bridge.rs and error.rs).
pub(crate) fn limit_reached(error: &ProviderError) -> Option<String> {
    let reply = error.provider_response()?;
    if reply
        .status
        .is_some_and(|status| !status.is_success() && status != http::StatusCode::TOO_MANY_REQUESTS)
    {
        return None;
    }
    let body: Value = serde_json::from_str(&reply.body).ok()?;
    let error = body.pointer("/response/error").unwrap_or(&body["error"]);
    let is = |what: &str| error["type"] == what || error["code"] == what;
    if is("usage_not_included") {
        return Some(
            "Your ChatGPT plan does not include Codex, which the agent needs. Upgrade the plan, \
             or sign in to another account."
                .into(),
        );
    }
    if is("insufficient_quota")
        || is("credit_balance_exhausted")
        || is("organization_usage_limit_exceeded")
    {
        return Some(
            "Your ChatGPT account has nothing left to use. Check its plan and billing to carry on."
                .into(),
        );
    }
    if !is("usage_limit_reached") {
        return None;
    }
    let kind = reply.headers.as_ref().and_then(|headers| {
        let kind = headers.get("x-codex-rate-limit-reached-type")?;
        kind.to_str().ok()
    });
    let kind = match is("spend_limit_reached") {
        true => "workspace_member_usage_limit_reached",
        false => kind.unwrap_or_default(),
    };
    if let Some(why) = workspace_limit(kind) {
        return Some(why.into());
    }
    let mut said =
        "The usage limit of your ChatGPT plan is reached, so the agent stopped.".to_owned();
    let resets = error["resets_at"].as_i64().or_else(|| {
        let after = error["resets_in_seconds"].as_i64()?;
        Some(now() + after)
    });
    if let Some(when) = resets.and_then(when) {
        said.push_str(&format!(
            " It resets at {when}; send a message then to carry on."
        ));
    }
    Some(said)
}

/// What to tell the user of a request that failed for good. What ChatGPT said
/// comes with it only if that is a sentence: it can be a whole web page, or
/// repeat the conversation.
pub(crate) fn failed(error: &ProviderError) -> String {
    if error.report().is_context_overflow() {
        return "The conversation exceeds the model's context window. Start a shorter run.".into();
    }
    let Some(reply) = error.provider_response() else {
        return match error {
            ProviderError::Http(_) => {
                "The connection to ChatGPT failed. Check it, then send a message to carry on."
            }
            _ => "ChatGPT did not return a complete response.",
        }
        .into();
    };
    let what = match reply.status.filter(|status| !status.is_success()) {
        Some(status) => format!("ChatGPT request failed ({status})"),
        None => "ChatGPT did not return a complete response".into(),
    };
    let body: Value = serde_json::from_str(&reply.body).unwrap_or_default();
    let said = ["/response/error/message", "/error/message", "/detail"]
        .into_iter()
        .find_map(|at| body.pointer(at)?.as_str())
        .unwrap_or(if body.is_null() { &reply.body } else { "" })
        .trim();
    if said.is_empty() || said.len() > 300 || said.contains(['<', '\n']) {
        return format!("{what}.");
    }
    format!("{what}: {said}")
}

/// What is left of the plan of the sign-in with `access`, as ChatGPT says,
/// where Codex asks for it (its backend-client, `rate_limit_status_url`).
pub async fn limits(access: &AuthContext, http: &DynHttpClient) -> Result<Allowance> {
    let base = chatgpt::DIALECT.base_url;
    let url = format!("{}/wham/usage", base.strip_suffix("/codex").unwrap_or(base));
    let said = get(&url, access, http)
        .await
        .context("could not ask ChatGPT what is left of the plan")?;
    Ok(read_limits(&said, now()))
}

/// What ChatGPT `said` at `now` is left, in the form of Codex's
/// `RateLimitStatusPayload`.
fn read_limits(said: &Value, now: i64) -> Allowance {
    let window = |window: &Value| {
        let used_percent = window["used_percent"].as_f64()?;
        let seconds = window["limit_window_seconds"].as_i64().filter(|s| *s > 0);
        let resets_at = window["reset_at"].as_i64().filter(|at| *at > 0);
        let after = window["reset_after_seconds"]
            .as_i64()
            .map(|after| now + after);
        Some(Window {
            minutes: seconds.map(|seconds| (seconds + 59) / 60),
            used_percent: used_percent.clamp(0.0, 100.0),
            resets_at: resets_at.or(after),
        })
    };
    let windows = |limit: &Value| {
        let mut windows: Vec<Window> = ["primary_window", "secondary_window"]
            .iter()
            .filter_map(|name| window(&limit[name]))
            .collect();
        windows.sort_by_key(|window| window.minutes.unwrap_or(i64::MAX));
        windows
    };

    // Limits of one model or feature. They do not hold up the others.
    let mut named = Vec::new();
    for limit in said["additional_rate_limits"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let name = limit["limit_name"].as_str().unwrap_or_default().trim();
        if !name.is_empty() {
            let windows = windows(&limit["rate_limit"]).into_iter();
            named.extend(windows.map(|window| (name.to_owned(), window)));
        }
    }
    // What a workspace lets this person spend in a month. One in a unit not
    // known here is left out rather than called something it is not.
    let spending = &said["spend_control"];
    let cap = &spending["individual_limit"];
    let cap_name = match cap["unit"].as_str() {
        None | Some("credit") => Some("Monthly credits"),
        Some("usd") => Some("Monthly spending"),
        Some(_) => None,
    };
    if let Some(name) = cap_name
        && cap["limit"] != "unlimited"
        && let Some(left) = cap["remaining_percent"].as_f64()
    {
        named.push((
            name.into(),
            Window {
                minutes: None,
                used_percent: (100.0 - left).clamp(0.0, 100.0),
                resets_at: cap["reset_at"].as_i64().filter(|at| *at > 0),
            },
        ));
    }

    let limit = &said["rate_limit"];
    let over = match limit["allowed"].as_bool() {
        Some(allowed) => !allowed,
        None => limit["limit_reached"] == true,
    };
    let kind = said["rate_limit_reached_type"]["type"].as_str();
    let why = workspace_limit(kind.unwrap_or_default()).or_else(|| {
        let reached = spending["reached"] == true;
        workspace_limit("workspace_member_usage_limit_reached").filter(|_| reached)
    });
    // Past the plan's own limits, use goes on for as long as there are credits.
    let credits = credits_left(&said["credits"]);
    Allowance {
        limits: Limits {
            windows: windows(limit),
            reached: why.is_some() || (over && credits.is_none()),
            at: now,
        },
        named,
        credits,
        why: why.map(Into::into),
    }
}

/// How many credits are left, as the user reads it. None if there are none.
fn credits_left(credits: &Value) -> Option<String> {
    if credits["unlimited"] == true {
        return Some("Unlimited credits.".into());
    }
    if credits["has_credits"] != true {
        return None;
    }
    let balance = credits["balance"].as_str();
    let balance = balance.and_then(|left| left.trim().parse::<f64>().ok());
    Some(match balance.filter(|left| *left > 0.0) {
        None => "Some credits left.".into(),
        Some(left) if left < 1.0 => "Less than 1 credit left.".into(),
        Some(left) if left < 1.5 => "1 credit left.".into(),
        Some(left) => format!("{} credits left.", left.round()),
    })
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
                "primary_window": {"used_percent": 42, "limit_window_seconds": 17999,
                                   "reset_after_seconds": 120, "reset_at": NOW + 120},
                "secondary_window": {"used_percent": 5, "limit_window_seconds": 604800,
                                     "reset_after_seconds": 43200, "reset_at": NOW + 43200},
            },
            "additional_rate_limits": [{"limit_name": "codex_other", "metered_feature": "codex_other",
                                        "rate_limit": {"allowed": true, "limit_reached": false}}],
            "rate_limit_reset_credits": {"available_count": 3},
        });
        let Allowance {
            limits,
            named,
            credits,
            why,
        } = read_limits(&said, NOW);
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
        assert_eq!((named, credits, why), (vec![], None, None));

        // Only what is known: no window, one, or one of an unknown length.
        let none = json!({"plan_type": "plus", "rate_limit": null});
        assert_eq!(read_limits(&none, NOW).limits.windows, []);
        let odd = json!({"rate_limit": {"allowed": false, "limit_reached": true,
            "secondary_window": {"used_percent": 100, "limit_window_seconds": 0,
                                 "reset_after_seconds": 60}}});
        let odd = read_limits(&odd, NOW).limits;
        assert!(odd.reached);
        let window = Window {
            minutes: None,
            used_percent: 100.0,
            resets_at: Some(NOW + 60),
        };
        assert_eq!(odd.windows, [window]);
    }

    #[test]
    fn credits_carry_on_past_the_plans_own_limits() {
        let read = |credits: Value| {
            let read = read_limits(
                &json!({"credits": credits, "rate_limit": {"allowed": false,
                "limit_reached": true, "primary_window": {"used_percent": 100,
                "limit_window_seconds": 18000, "reset_at": NOW + 60}}}),
                NOW,
            );
            (read.credits, read.limits.reached)
        };
        for (balance, said) in [
            (json!("1234.6"), "1235 credits left."),
            (json!("1.2"), "1 credit left."),
            (json!("0.4"), "Less than 1 credit left."),
            (json!(null), "Some credits left."),
            (json!("lots"), "Some credits left."),
        ] {
            let credits = json!({"has_credits": true, "unlimited": false, "balance": balance});
            assert_eq!(read(credits), (Some(said.into()), false));
        }
        let unlimited = json!({"has_credits": false, "unlimited": true, "balance": null});
        assert_eq!(read(unlimited), (Some("Unlimited credits.".into()), false));
        let none = json!({"has_credits": false, "unlimited": false, "balance": "0"});
        assert_eq!(read(none), (None, true));
        assert_eq!(read(json!(null)), (None, true));
    }

    #[test]
    fn a_workspace_can_be_out_of_what_it_pays_for() {
        // Credits do not help once the workspace itself is held up.
        let read = |kind: Value, reached: bool| {
            let read = read_limits(
                &json!({"rate_limit": {"allowed": true}, "rate_limit_reached_type": kind,
                    "credits": {"has_credits": true, "unlimited": false, "balance": "5"},
                    "spend_control": {"reached": reached}}),
                NOW,
            );
            (read.why, read.limits.reached)
        };
        assert_eq!(read(json!(null), false), (None, false));
        // One that resets by itself needs no other words.
        let passes = json!({"type": "rate_limit_reached"});
        assert_eq!(read(passes, false), (None, false));
        let (why, reached) = read(json!({"type": "workspace_member_credits_depleted"}), false);
        assert!(why.unwrap().contains("Ask its owner to add some"));
        assert!(reached);
        let (why, reached) = read(json!(null), true);
        assert!(why.unwrap().contains("reached your spending limit"));
        assert!(reached);
    }

    #[test]
    fn limits_with_a_name_are_kept_apart_from_the_plans() {
        let read = |unit: Value, limit: &str| {
            read_limits(
                &json!({"rate_limit": {"allowed": true},
                "additional_rate_limits": [{"limit_name": "Fast model", "metered_feature": "fast",
                    "rate_limit": {"allowed": false, "limit_reached": true, "primary_window": {
                    "used_percent": 100, "limit_window_seconds": 18000, "reset_at": NOW + 60}}}],
                "spend_control": {"reached": false, "individual_limit": {"unit": unit,
                    "limit": limit, "used": "8000", "remaining": "17000", "used_percent": 32,
                    "remaining_percent": 68, "reset_after_seconds": 90, "reset_at": NOW + 90}}}),
                NOW,
            )
        };
        let names = |unit, limit| -> Vec<String> {
            let named = read(unit, limit).named.into_iter();
            named.map(|(name, _)| name).collect()
        };
        let window = |minutes, used_percent, after| Window {
            minutes,
            used_percent,
            resets_at: Some(NOW + after),
        };
        let all = read(json!(null), "25000");
        // The limit of one model does not hold up the others.
        assert!(!all.limits.reached);
        assert_eq!(
            all.named,
            [
                ("Fast model".into(), window(Some(300), 100.0, 60)),
                ("Monthly credits".into(), window(None, 32.0, 90)),
            ]
        );
        assert_eq!(
            names(json!("usd"), "250.00"),
            ["Fast model", "Monthly spending"]
        );
        assert_eq!(names(json!("shells"), "25000"), ["Fast model"]);
        assert_eq!(names(json!("credit"), "unlimited"), ["Fast model"]);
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

        // What waiting does not change says what does.
        for (error, what) in [
            (json!({"type": "usage_not_included"}), "Upgrade the plan"),
            (json!({"type": "insufficient_quota"}), "billing"),
            (json!({"code": "credit_balance_exhausted"}), "billing"),
            (
                json!({"type": "usage_limit_reached", "code": "spend_limit_reached"}),
                "spending limit",
            ),
        ] {
            let said = reached(429, &json!({"error": error})).unwrap();
            assert!(said.contains(what), "{said}");
        }
        let mut headers = http::HeaderMap::new();
        let kind = "workspace_owner_credits_depleted";
        headers.insert("x-codex-rate-limit-reached-type", kind.parse().unwrap());
        let status = http::StatusCode::TOO_MANY_REQUESTS;
        let error = ProviderError::from_http_response(status, body.to_string());
        let said = limit_reached(&error.with_response_headers(Some(headers))).unwrap();
        assert!(said.contains("workspace is out of credits"), "{said}");
        // Partway through a reply there is no status, and the error is deeper.
        let partway = json!({"type": "response.failed", "response": {
            "status": "failed", "error": {"code": "insufficient_quota", "message": "no more"}}});
        let said = limit_reached(&ProviderError::from_provider_body(partway.to_string())).unwrap();
        assert!(said.contains("billing"), "{said}");
    }

    #[test]
    fn a_failure_says_what_chatgpt_said_only_if_that_is_a_sentence() {
        let failed = |status: u16, body: &str| {
            let status = http::StatusCode::from_u16(status).unwrap();
            failed(&ProviderError::from_http_response(status, body))
        };
        assert_eq!(
            failed(400, r#"{"detail": "The model is not supported."}"#),
            "ChatGPT request failed (400 Bad Request): The model is not supported."
        );
        assert_eq!(
            failed(400, r#"{"error": {"message": "Unknown parameter."}}"#),
            "ChatGPT request failed (400 Bad Request): Unknown parameter."
        );
        let page = "<html><body>Just a moment</body></html>";
        let long = json!({"error": {"message": "word ".repeat(100)}}).to_string();
        for body in [
            page,
            &long,
            "",
            r#"{"input": "what the user wrote"}"#,
            "a\nb",
        ] {
            assert_eq!(
                failed(403, body),
                "ChatGPT request failed (403 Forbidden).",
                "{body}"
            );
        }
        let full = json!({"error": {"code": "context_length_exceeded",
            "message": "Your input exceeds the context window of this model."}});
        assert!(failed(400, &full.to_string()).contains("Start a shorter run."));
    }
}
