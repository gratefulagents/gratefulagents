//! Claude subscription OAuth. Only a sign-in in progress holds the PKCE
//! verifier. It is consumed on completion and never stored with the tokens.

pub(crate) mod messages;

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rig_core::catalog::{Catalog, ModelSpec};
use rig_core::http_client::{DynHttpClient, HttpClientExt};
use rig_core::providers::registry::ProviderId;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use crate::login::Credential;
use crate::model::{Level, Limits, ModelChoice, Window};

pub use rig_core::providers::anthropic::CLAUDE_SONNET_4_6 as DEFAULT_MODEL;

/// The default trigger for smaller or unknown input windows.
pub const COMPACT_AT: u32 = 150_000;

/// The same fallback as an unlisted run, while the picker loads.
pub fn default_compact_at(id: &str) -> Option<u32> {
    compact_at(id, &Value::Null)
}

fn compact_at(id: &str, model: &Value) -> Option<u32> {
    use rig_core::providers::anthropic::{CLAUDE_OPUS_4_6, CLAUDE_OPUS_4_7, CLAUDE_OPUS_4_8};
    let known = spec(id);
    let context = &model["capabilities"]["context_management"];
    // A model that thinks adaptively need not also support the compact edit.
    let supported = context["compact_20260112"]["supported"]
        .as_bool()
        .unwrap_or_else(|| {
            matches!(
                known.map_or(id, |s| s.id.as_str()),
                DEFAULT_MODEL | CLAUDE_OPUS_4_6 | CLAUDE_OPUS_4_7 | CLAUDE_OPUS_4_8
            )
        });
    if context["supported"] == false || !supported {
        return None;
    }
    let window = model["max_input_tokens"]
        .as_u64()
        .or_else(|| known.and_then(ModelSpec::input_limit).map(u64::from));
    Some(if window.is_some_and(|n| n >= 1_000_000) {
        400_000
    } else {
        COMPACT_AT
    })
}

fn spec(id: &str) -> Option<&'static ModelSpec> {
    Some(
        Catalog::builtin()
            .get(ProviderId::catalog("anthropic")?, id)?
            .spec,
    )
}

const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const AUTHORIZE_URL: &str = "https://claude.ai/oauth/authorize";
const REDIRECT_URI: &str = "https://platform.claude.com/oauth/code/callback";
pub const TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
const SCOPE: &str =
    "user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
const TTL: Duration = Duration::from_secs(600);

/// Built-in choices while listing models or if discovery is unavailable.
pub fn models() -> Vec<ModelChoice> {
    use rig_core::providers::anthropic::{CLAUDE_HAIKU_4_5, CLAUDE_OPUS_4_6};
    [
        (DEFAULT_MODEL, "Claude Sonnet 4.6"),
        (CLAUDE_OPUS_4_6, "Claude Opus 4.6"),
        (CLAUDE_HAIKU_4_5, "Claude Haiku 4.5"),
    ]
    .into_iter()
    .map(|(id, name)| choice(id, name, &Value::Null))
    .collect()
}

pub(crate) fn unlisted(id: &str) -> ModelChoice {
    choice(id, id, &Value::Null)
}

fn choice(id: &str, name: &str, model: &Value) -> ModelChoice {
    let known = spec(id);
    let capabilities = &model["capabilities"];
    let thinking = &capabilities["thinking"];
    let reasons = thinking["supported"]
        .as_bool()
        .unwrap_or_else(|| known.is_none_or(|s| s.reasoning.supported()));
    let adaptive = thinking["types"]["adaptive"]["supported"]
        .as_bool()
        .unwrap_or_else(|| {
            known.map_or_else(
                || !id.starts_with("claude-3-"),
                |s| s.compat.adaptive_thinking,
            )
        });
    let budget = !adaptive && reasons;
    let effort = &capabilities["effort"];
    let mut keys = Vec::new();
    if budget {
        // These are our presets for budget_tokens, not adaptive effort names.
        keys.extend(["low", "medium", "high"]);
    } else if reasons && effort["supported"] != false {
        let order = ["low", "medium", "high", "xhigh", "max"];
        let mut listed = false;
        if let Some(levels) = effort.as_object() {
            for (name, level) in levels {
                if let Some(supported) = level["supported"].as_bool() {
                    listed = true;
                    if supported && !name.trim().is_empty() {
                        keys.push(name.as_str());
                    }
                }
            }
        }
        if listed {
            keys.sort_by_key(|key| order.iter().position(|k| k == key).unwrap_or(order.len()));
        } else {
            let fallback = known.and_then(|s| s.reasoning.levels());
            keys.extend(order.into_iter().filter(|&key| {
                fallback.map_or_else(
                    || matches!(key, "low" | "medium" | "high"),
                    |levels| levels.iter().any(|level| level.as_str() == key),
                )
            }));
        }
    }
    let levels: Vec<_> = keys
        .into_iter()
        .map(|effort| Level {
            effort: effort.into(),
            about: String::new(),
        })
        .collect();
    let default = known
        .and_then(|s| s.reasoning.default_effort())
        .map_or("high", |level| level.as_str());
    ModelChoice {
        id: id.into(),
        name: name.into(),
        about: "Claude Code subscription".into(),
        images: capabilities["image_input"]["supported"]
            .as_bool()
            .unwrap_or_else(|| known.is_none_or(|s| s.input.image)),
        compact_at: compact_at(id, model),
        max_output_tokens: model["max_tokens"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| n > 0)
            .or_else(|| known.and_then(|s| s.max_output_tokens)),
        thinking_budget: budget,
        default_level: levels
            .iter()
            .find(|level| level.effort == default)
            .or_else(|| levels.first())
            .map(|level| level.effort.clone()),
        levels,
    }
}

pub struct SignIn {
    verifier: String,
    state: String,
    started: Instant,
    url: Url,
}

impl SignIn {
    pub fn start() -> Result<Self> {
        fn random<const N: usize>() -> Result<String> {
            let mut bytes = [0; N];
            getrandom::fill(&mut bytes)
                .map_err(|_| anyhow!("Could not generate sign-in randomness."))?;
            Ok(URL_SAFE_NO_PAD.encode(bytes))
        }
        let verifier = random::<64>()?;
        let state = random::<32>()?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut url = Url::parse(AUTHORIZE_URL)?;
        url.query_pairs_mut()
            .append_pair("code", "true")
            .append_pair("client_id", CLIENT_ID)
            .append_pair("response_type", "code")
            .append_pair("redirect_uri", REDIRECT_URI)
            .append_pair("scope", SCOPE)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", &state);
        Ok(Self {
            verifier,
            state,
            started: Instant::now(),
            url,
        })
    }

    pub fn url(&self) -> &str {
        self.url.as_str()
    }

    pub(crate) async fn complete(self, http: &DynHttpClient, pasted: &str) -> Result<Credential> {
        ensure!(
            self.started.elapsed() < TTL,
            "Claude sign-in expired. Start again."
        );
        let code = pasted_code(pasted, &self.state)
            .context("The code or callback URL does not match this Claude sign-in. Start again.")?;
        request(
            http,
            json!({
                "grant_type": "authorization_code",
                "client_id": CLIENT_ID,
                "code": code,
                "code_verifier": self.verifier,
                "redirect_uri": REDIRECT_URI,
                "state": self.state,
            }),
        )
        .await?
        .credential(None)
    }
}

/// A pasted URL is data, never a destination. Both forms must carry our state.
fn pasted_code(pasted: &str, expected: &str) -> Option<String> {
    let text = pasted.trim().trim_matches('"').trim();
    let (code, state) = if text.contains("://") {
        let query = text.strip_prefix(REDIRECT_URI)?.strip_prefix('?')?;
        if query.contains('#') {
            return None;
        }
        let mut code = None;
        let mut state = None;
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            match key.as_ref() {
                "code" if code.is_none() => code = Some(value),
                "state" if state.is_none() => state = Some(value),
                "code" | "state" | "error" => return None,
                _ => {}
            }
        }
        (code?, state?)
    } else {
        let (code, state) = text.split_once('#')?;
        (code.into(), state.into())
    };
    (state == expected && !code.is_empty() && !code.contains(char::is_whitespace))
        .then(|| code.into_owned())
}

/// Shared with the cloud server, which owns refresh after handover.
pub fn refresh_body(refresh: &str) -> Value {
    json!({"grant_type":"refresh_token", "client_id":CLIENT_ID, "refresh_token":refresh, "scope":SCOPE})
}

#[derive(Deserialize)]
pub struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    account: Option<Account>,
}

#[derive(Deserialize)]
struct Account {
    uuid: Option<String>,
    email_address: Option<String>,
}

fn nonempty(text: String) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

impl TokenResponse {
    pub fn credential(self, previous: Option<(&str, Option<&str>)>) -> Result<Credential> {
        let access_token =
            nonempty(self.access_token).context("Claude returned no access token.")?;
        let refresh_token = self
            .refresh_token
            .and_then(nonempty)
            .or_else(|| previous.map(|(refresh, _)| refresh.to_owned()))
            .context("Claude returned no refresh token.")?;
        let account_id = self
            .account
            .and_then(|account| {
                account
                    .uuid
                    .and_then(nonempty)
                    .or_else(|| account.email_address.and_then(nonempty))
            })
            .or_else(|| previous.and_then(|(_, id)| id.map(str::to_owned)));
        // The local store and the server both use Unix seconds. When expiry
        // is omitted, bound the lifetime without reusing an expired timestamp.
        let lifetime = self.expires_in.filter(|s| *s > 0).unwrap_or(3600);
        let expires_at = now()
            .checked_add(lifetime)
            .context("Invalid Claude token lifetime.")?;
        Ok(Credential {
            access_token,
            refresh_token,
            account_id,
            expires_at,
            id_token: None,
        })
    }
}

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub(crate) async fn refresh(
    http: &DynHttpClient,
    refresh: &str,
    account: Option<&str>,
) -> Result<Credential> {
    request(http, refresh_body(refresh))
        .await?
        .credential(Some((refresh, account)))
}

#[derive(Debug)]
pub(crate) struct Refused;

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Claude Code sign-in expired. Sign in again.")
    }
}

impl std::error::Error for Refused {}

fn failure(status: http::StatusCode, body: &str) -> anyhow::Error {
    if crate::login::refresh_refused(status, body) {
        Refused.into()
    } else {
        anyhow!("Claude sign-in failed ({status}).")
    }
}

async fn request(http: &DynHttpClient, body: Value) -> Result<TokenResponse> {
    let req = http::Request::post(TOKEN_URL)
        .header("content-type", "application/json")
        .header("user-agent", "gratefulagents")
        .body(serde_json::to_vec(&body)?.into())?;
    // Neither the error body nor the transport's raw error is safe to show.
    tokio::time::timeout(Duration::from_secs(20), async {
        let response = http
            .send(req)
            .await
            .map_err(|e| match e.non_success_status() {
                Some(status) => failure(status, e.non_success_body().unwrap_or_default()),
                None => anyhow!("Could not reach Claude to sign in."),
            })?;
        let status = response.status();
        let body = response
            .into_body()
            .await
            .map_err(|_| anyhow!("Could not read Claude's reply."))?;
        if !status.is_success() {
            return Err(failure(status, &String::from_utf8_lossy(&body)));
        }
        serde_json::from_slice(&body).map_err(|_| anyhow!("Invalid Claude sign-in reply."))
    })
    .await
    .context("Claude sign-in timed out.")?
}

async fn get(url: &Url, access: &str, http: &DynHttpClient) -> Result<Value> {
    let request = http::Request::get(url.as_str())
        .header("authorization", format!("Bearer {access}"))
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("anthropic-version", "2023-06-01")
        .header("user-agent", "gratefulagents")
        .body(rig_core::http_client::Bytes::new())?;
    let reply = http
        .send(request)
        .await
        .map_err(|_| anyhow!("Could not read the Claude Code plan."))?;
    ensure!(
        reply.status().is_success(),
        "Could not read the Claude Code plan."
    );
    let body = reply
        .into_body()
        .await
        .map_err(|_| anyhow!("Could not read Claude's reply."))?;
    serde_json::from_slice(&body).map_err(|_| anyhow!("Invalid Claude Code reply."))
}

fn valid_id(id: &str) -> bool {
    id.starts_with("claude-")
        && id.len() > 7
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-._".contains(&c))
}

/// Keep the OAuth token on the API host even when following a cursor.
pub async fn list_models(access: &str, http: &DynHttpClient) -> Result<Vec<ModelChoice>> {
    let list = async {
        let mut url = Url::parse("https://api.anthropic.com/v1/models")?;
        let mut models = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..10 {
            let page = get(&url, access, http).await?;
            let data = page["data"].as_array().context("Missing Claude models.")?;
            for item in data {
                let Some(id) = item["id"].as_str() else {
                    continue;
                };
                if !valid_id(id) || !seen.insert(id.to_owned()) {
                    continue;
                }
                let name = item["display_name"]
                    .as_str()
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or(id);
                models.push(choice(id, name, item));
            }
            if page["has_more"] != true {
                break;
            }
            let cursor = page["last_id"]
                .as_str()
                .context("Missing Claude model cursor.")?;
            url.query_pairs_mut()
                .clear()
                .append_pair("after_id", cursor);
        }
        ensure!(!models.is_empty(), "No Claude models were listed.");
        Ok(models)
    };
    tokio::time::timeout(Duration::from_secs(10), list)
        .await
        .context("Listing Claude models timed out.")?
}

/// Claude's subscription endpoint reports percentages and RFC 3339 resets.
pub(crate) async fn limits(access: &str, http: &DynHttpClient) -> Result<Limits> {
    let url = Url::parse("https://api.anthropic.com/api/oauth/usage")?;
    let said = tokio::time::timeout(Duration::from_secs(10), get(&url, access, http))
        .await
        .context("Claude usage check timed out.")??;
    usage(&said)
}

fn usage(said: &Value) -> Result<Limits> {
    let windows: Vec<_> = [("five_hour", 300), ("seven_day", 10080)]
        .into_iter()
        .filter_map(|(key, minutes)| {
            let window = &said[key];
            let used_percent = window["utilization"].as_f64()?.clamp(0.0, 100.0);
            let resets_at = window["resets_at"]
                .as_str()
                .and_then(|s| s.parse::<jiff::Timestamp>().ok())
                .map(|t| t.as_second());
            Some(Window {
                minutes: Some(minutes),
                used_percent,
                resets_at,
            })
        })
        .collect();
    ensure!(!windows.is_empty(), "Claude did not report a usage window.");
    let reached = windows.iter().any(|w| w.used_percent >= 100.0);
    Ok(Limits {
        windows,
        reached,
        at: now(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig_core::test_utils::SequencedHttpClient;

    #[test]
    fn reply_limits_come_from_the_model_list_then_the_catalog() {
        let limit = |id, metadata| {
            let model = choice(id, "Test", &metadata);
            let request = rig_core::completion::CompletionRequest::new("Hello");
            let request = messages::configure(&model, None, request);
            messages::stream_request(request).max_tokens.unwrap()
        };
        assert_eq!(limit("claude-new", json!({"max_tokens":96_000})), 96_000);
        assert_eq!(
            limit("claude-new", json!({"max_input_tokens":1_000_000})),
            16_384
        );
        for invalid in [Value::Null, json!(0), json!(-1), json!(u64::MAX)] {
            assert_eq!(
                limit("claude-opus-4-1", json!({"max_tokens":invalid})),
                32_000
            );
        }
    }

    #[test]
    fn a_small_output_limit_leaves_room_for_more_than_thinking() {
        let thinking = |max| {
            let model = choice("claude-opus-4-1", "Opus", &json!({"max_tokens":max}));
            messages::thinking(&model, Some("high"))
        };
        assert_eq!(thinking(8192)["thinking"]["budget_tokens"], 4096);
        assert_eq!(thinking(1024), json!({}));
    }

    #[test]
    fn thinking_and_compaction_follow_the_chosen_model() {
        let old = unlisted("claude-opus-4-1");
        assert_eq!(
            messages::thinking(&old, Some("medium")),
            json!({"thinking":{"type":"enabled","budget_tokens":4096}})
        );
        assert_eq!(old.compact_at, None);
        let opus = unlisted("claude-opus-4-7");
        assert_eq!(opus.compact_at, Some(400_000));
        for level in ["xhigh", "max"] {
            let params = messages::thinking(&opus, Some(level));
            assert_eq!(params["thinking"]["type"], "adaptive");
            assert_eq!(params["output_config"]["effort"], level);
        }
        let listed = choice(
            DEFAULT_MODEL,
            "Sonnet",
            &json!({"capabilities": {
                "thinking":{"supported":false}, "context_management":{"supported":false}
            }}),
        );
        assert!(listed.levels.is_empty());
        assert_eq!(messages::thinking(&listed, Some("high")), json!({}));
        assert_eq!(listed.compact_at, None);
        let new = choice(
            "claude-new",
            "New",
            &json!({"capabilities": {
                "context_management":{"compact_20260112":{"supported":true}},
                "effort":{"max":{"supported":true}, "low":{"supported":false}}
            }}),
        );
        assert_eq!(new.compact_at, Some(COMPACT_AT));
        assert!(new.has_effort("max") && !new.has_effort("low"));
    }

    #[test]
    fn adaptive_efforts_follow_the_provider_even_for_a_new_level() {
        let model = choice(
            "claude-new",
            "New",
            &json!({"capabilities":{"effort":{
                "supported":true, "low":{"supported":false}, "high":{"supported":true},
                "ultra":{"supported":true}, "medium":{"supported":true}
            }}}),
        );
        let levels: Vec<_> = model.levels.iter().map(|l| l.effort.as_str()).collect();
        assert_eq!(levels, ["medium", "high", "ultra"]);
        assert_eq!(
            messages::thinking(&model, Some("ultra"))["output_config"]["effort"],
            "ultra"
        );
        let none = choice(
            "claude-new",
            "New",
            &json!({"capabilities":{"effort":{"high":{"supported":false}}}}),
        );
        assert!(none.levels.is_empty());
    }

    #[test]
    fn a_large_window_only_raises_the_trigger_if_compaction_is_supported() {
        let mut model = json!({"max_input_tokens": 1_000_000});
        assert_eq!(compact_at("claude-new", &model), None);
        model["capabilities"] =
            json!({"context_management":{"compact_20260112":{"supported":true}}});
        assert_eq!(compact_at("claude-new", &model), Some(400_000));
        model["max_input_tokens"] = json!(999_999);
        assert_eq!(compact_at("claude-new", &model), Some(150_000));
    }

    #[tokio::test]
    async fn an_expired_login_is_rejected_before_exchange() {
        let mock = SequencedHttpClient::default();
        let http = DynHttpClient::new(mock.clone());
        let mut pending = SignIn::start().unwrap();
        pending.started -= TTL;
        let input = format!("code#{}", pending.state);
        let error = pending.complete(&http, &input).await.unwrap_err();
        assert!(error.to_string().contains("expired"));
        assert!(mock.requests().is_empty());
    }
}
