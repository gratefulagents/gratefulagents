//! Slack requires a pre-registered app. The desktop exchanges the code once;
//! only the resulting user token goes to the selected Slack connection.

use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::Url;
use serde_json::Value;
use tokio::net::TcpListener;

pub const URL: &str = "https://mcp.slack.com/mcp";
const AUTHORIZE: &str = "https://slack.com/oauth/v2_user/authorize";
const ACCESS: &str = "https://slack.com/api/oauth.v2.user.access";
pub const SCOPES: &str =
    "search:read.users,im:write,chat:write,search:read.public,channels:history";

// The double dash cannot occur in a configured server's name. A pending
// approval must not move to a different account, even when the run moves.
pub fn personal(name: &str) -> bool {
    name.starts_with("slack--")
}

pub fn mac(version: i64) -> String {
    format!("slack--mac-{version}")
}

pub fn cloud(version: i64) -> String {
    format!("slack--cloud-{version}")
}

pub struct SignIn {
    pub client_id: String,
    pub secret: String,
    pub app: String,
    pub team: String,
    pub owner: String,
}

impl SignIn {
    pub async fn authorize(self, open: impl FnOnce(String)) -> Result<String> {
        tokio::time::timeout(Duration::from_secs(300), self.exchange(open, ACCESS))
            .await
            .context("Slack sign-in timed out. Start again.")?
    }

    async fn exchange(self, open: impl FnOnce(String), endpoint: &str) -> Result<String> {
        let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        ensure!(
            self.client_id
                .split_once('.')
                .is_some_and(|(a, b)| number(a) && number(b))
                && !self.secret.is_empty(),
            "Enter the Client ID and Client Secret from Basic Information in your Slack app."
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let back = format!("http://{}", listener.local_addr()?);
        let redirect = format!("{back}/callback");
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes)
            .map_err(|_| anyhow::anyhow!("Couldn't start Slack sign-in."))?;
        let state = URL_SAFE_NO_PAD.encode(bytes);
        let mut url = Url::parse(AUTHORIZE)?;
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.client_id)
            .append_pair("team", &self.team)
            .append_pair("scope", SCOPES)
            .append_pair("redirect_uri", &redirect)
            .append_pair("state", &state);
        open(url.into());
        let answer = Url::parse(&super::callback(listener, &back).await?)?;
        let mut code = None;
        let mut matched = false;
        for (key, value) in answer.query_pairs() {
            match key.as_ref() {
                "state" if !matched && value == state => matched = true,
                "code" if code.is_none() && !value.is_empty() => code = Some(value),
                "error" => {
                    bail!("Slack didn't grant access. Check the app permissions and try again.")
                }
                "state" | "code" => bail!("Slack sign-in didn't match. Start again."),
                _ => {}
            }
        }
        ensure!(matched, "Slack sign-in didn't match. Start again.");
        let code = code.context("Slack didn't return a sign-in code. Start again.")?;
        let body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "authorization_code")
            .append_pair("code", &code)
            .append_pair("redirect_uri", &redirect)
            .finish();
        let response = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()?
            .post(endpoint)
            .basic_auth(self.client_id.as_str(), Some(&self.secret))
            .header(
                http::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|_| {
                anyhow::anyhow!(
                    "Couldn't finish signing in with Slack. Check your Slack app credentials."
                )
            })?;
        let bytes = response
            .bytes()
            .await
            .context("Couldn't read Slack's answer.")?;
        let grant: Value = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("Slack returned an unexpected answer."))?;
        self.token(&grant)
    }

    fn token(&self, grant: &Value) -> Result<String> {
        ensure!(
            grant["ok"] == true,
            "Slack couldn't sign you in. Check the Client ID, Client Secret and redirect URL."
        );
        ensure!(
            grant["app_id"] == self.app
                && grant["team"]["id"] == self.team
                && grant["user_id"] == self.owner,
            "Sign in as the owner of this Slack connection, using the same app and workspace."
        );
        let scopes = grant["scope"].as_str().unwrap_or_default();
        ensure!(
            SCOPES
                .split(',')
                .all(|scope| scopes.split([',', ' ']).any(|s| s == scope)),
            "Slack didn't grant all the requested user permissions. Check OAuth & Permissions in your Slack app."
        );
        // The bot integration also requires non-rotating tokens. Never keep
        // the app's client secret or silently discard a refresh token.
        ensure!(
            grant["expires_in"].is_null() && grant["refresh_token"].is_null(),
            "This Slack app uses rotating tokens. Use an internal app without token rotation."
        );
        let token = grant["access_token"].as_str().unwrap_or_default();
        ensure!(
            token.starts_with("xoxp-"),
            "Slack didn't return a user token."
        );
        Ok(token.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Call;
    use crate::mcp::{Servers, check_name};
    use serde_json::json;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    fn login() -> SignIn {
        SignIn {
            client_id: "123.456".into(),
            secret: "made-up-secret".into(),
            app: "A1".into(),
            team: "T1".into(),
            owner: "U1".into(),
        }
    }

    fn grant() -> Value {
        json!({"ok":true, "team":{"id":"T1"}, "app_id":"A1", "user_id":"U1",
            "scope":SCOPES.replace(','," "), "access_token":"xoxp-made-up"})
    }

    #[test]
    fn accepts_only_the_expected_app_team_and_owner_with_user_permissions() {
        for (path, bad) in [
            ("/team/id", json!("T2")),
            ("/app_id", json!("A2")),
            ("/user_id", json!("U2")),
            ("/scope", json!("search:read.public")),
            ("/access_token", json!("xoxb-bot")),
            ("/ok", json!(false)),
        ] {
            let mut reply = grant();
            *reply.pointer_mut(path).unwrap() = bad;
            let error = login().token(&reply).unwrap_err();
            assert!(!error.to_string().contains("xox"));
        }
        let mut rotating = grant();
        rotating["refresh_token"] = json!("keep-this-private");
        assert!(login().token(&rotating).is_err());
    }

    #[test]
    fn a_personal_tool_cannot_be_registered_by_a_project_or_approved_for_other_messages() {
        let servers = Servers::default();
        assert_ne!(mac(4), cloud(4));
        assert_ne!(mac(4), mac(5));
        assert!(check_name(&mac(4)).is_err() && check_name(&cloud(4)).is_err());
        servers.set(&mac(4), Some(Err("offline".into())));
        servers.set("other", Some(Err("offline".into())));
        let child = servers.for_subagent();
        assert_eq!(child.status().len(), 1);
        assert_eq!(child.status()[0].0, "other");
        let ask = |to| {
            servers.question(&Call {
                id: "1".into(),
                name: format!("mcp__{}__slack_send_message", mac(4)),
                arguments: json!({"channel":to, "text":"Ping"}),
            })
        };
        assert_ne!(ask("U2").always(), ask("U3").always());
    }

    #[tokio::test]
    async fn slack_user_oauth_uses_loopback_state_and_a_confidential_exchange() -> Result<()> {
        let slack = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}/api/oauth.v2.user.access", slack.local_addr()?);
        for valid in [false, true] {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let sign_in = login().exchange(move |url| tx.send(url).unwrap(), &endpoint);
            let browser = async {
                let url = Url::parse(&rx.await?)?;
                assert_eq!(url.path(), "/oauth/v2_user/authorize");
                assert_eq!(url.host_str(), Some("slack.com"));
                assert!(!url.as_str().contains("made-up-secret"));
                let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
                assert_eq!(query["scope"], SCOPES);
                assert_eq!(query["team"], "T1");
                let mut redirect = Url::parse(&query["redirect_uri"])?;
                assert_eq!(redirect.host_str(), Some("127.0.0.1"));
                let state = if valid { &*query["state"] } else { "wrong" };
                redirect
                    .query_pairs_mut()
                    .append_pair("state", state)
                    .append_pair("code", "test code");
                reqwest::Client::new()
                    .get(redirect)
                    .send()
                    .await?
                    .error_for_status()?;
                if valid {
                    let (mut request, _) = slack.accept().await?;
                    let mut bytes = vec![0u8; 8192];
                    let n = request.read(&mut bytes).await?;
                    let text = std::str::from_utf8(&bytes[..n])?;
                    assert!(text.starts_with("POST /api/oauth.v2.user.access "));
                    let (head, body) = text.split_once("\r\n\r\n").unwrap();
                    let auth =
                        base64::engine::general_purpose::STANDARD.encode("123.456:made-up-secret");
                    assert!(head.contains(&format!("Basic {auth}")));
                    let fields: std::collections::HashMap<_, _> =
                        url::form_urlencoded::parse(body.as_bytes()).collect();
                    assert_eq!(fields["code"], "test code");
                    assert_eq!(fields["redirect_uri"], query["redirect_uri"]);
                    assert!(!body.contains("secret"));
                    let body = grant().to_string();
                    let answer = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    request.write_all(answer.as_bytes()).await?;
                }
                anyhow::Ok(())
            };
            let (result, sent) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(sign_in, browser)
            })
            .await?;
            sent?;
            if valid {
                assert_eq!(result?, "xoxp-made-up");
            } else {
                assert!(result.unwrap_err().to_string().contains("didn't match"));
            }
        }
        Ok(())
    }
}
