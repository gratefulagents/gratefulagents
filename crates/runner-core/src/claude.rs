//! Claude subscription OAuth. Only a sign-in in progress holds the PKCE
//! verifier. It is consumed on completion and never stored with the tokens.

pub(crate) mod messages;

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rig_core::http_client::{DynHttpClient, HttpClientExt};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use crate::login::Credential;
use crate::model::{Level, Limits, ModelChoice, Window};

pub use rig_core::providers::anthropic::CLAUDE_SONNET_4_6 as DEFAULT_MODEL;

/// The input-token trigger for the Messages compact edit.
pub const COMPACT_AT: u32 = 150_000;

pub fn compacts(model: &str) -> bool {
    matches!(
        model,
        DEFAULT_MODEL | rig_core::providers::anthropic::CLAUDE_OPUS_4_6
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

fn choice(id: &str, name: &str, capabilities: &Value) -> ModelChoice {
    let levels: Vec<_> = ["low", "medium", "high"]
        .into_iter()
        .filter(|&key| {
            capabilities["thinking"]["supported"] != false
                && capabilities["effort"][key]["supported"] != false
        })
        .map(|effort| Level {
            effort: effort.into(),
            about: String::new(),
        })
        .collect();
    ModelChoice {
        id: id.into(),
        name: name.into(),
        about: "Claude Code subscription".into(),
        images: capabilities["image_input"]["supported"] != false,
        default_level: levels.last().map(|level| level.effort.clone()),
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
        let pasted = pasted.trim().trim_matches('"').trim();
        let (code, state) = pasted
            .split_once('#')
            .context("Paste the full code#state from Claude.")?;
        ensure!(
            !code.is_empty() && !pasted.contains(char::is_whitespace) && state == self.state,
            "The code does not match this Claude sign-in. Start again."
        );
        request(
            http,
            json!({
                "grant_type": "authorization_code",
                "client_id": CLIENT_ID,
                "code": code,
                "code_verifier": self.verifier,
                "redirect_uri": REDIRECT_URI,
                "state": state,
            }),
        )
        .await?
        .credential(None)
    }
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
                if !id.starts_with("claude-")
                    || id.len() <= 7
                    || !id
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"-._".contains(&c))
                    || !seen.insert(id.to_owned())
                {
                    continue;
                }
                let name = item["display_name"]
                    .as_str()
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or(id);
                models.push(choice(id, name, &item["capabilities"]));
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
