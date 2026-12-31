//! Slack Web API and Socket Mode. Never log a payload, a response body,
//! or a transport error (the socket URL itself is a credential).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use tokio::time::timeout;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};

use crate::{field, identifier};

pub(crate) const API: &str = "https://slack.com/api";

pub type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

#[derive(Debug)]
pub struct Identity {
    pub im: String,
    pub app_id: String,
    /// The bot's member ID, not the ID used by bots.info.
    pub bot_id: String,
    pub workspace: String,
}

// Never interpolate a Slack error string into a diagnostic. Only distinguish
// cases where it is safe to fall back, finish, or reschedule the request.
#[derive(Debug, PartialEq)]
pub enum Failure {
    Unsupported,
    Stopped,
    /// Slack asked to wait.
    Retry,
    /// Slack did not get the request, or was only asked something. Anything
    /// else may have been done without an answer, and is not sent twice.
    Unreachable,
}

impl Failure {
    pub fn passes(error: &anyhow::Error) -> bool {
        matches!(error.downcast_ref(), Some(Self::Retry | Self::Unreachable))
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Slack request: {self:?}")
    }
}

impl std::error::Error for Failure {}

pub struct Web {
    pub(crate) http: Client,
    pub(crate) bot: String,
    pub user: Option<String>,
    app: String,
    pause: Mutex<HashMap<String, Instant>>,
    /// Only an explicit loopback override selects a fake, even with feature unification.
    #[cfg(any(test, feature = "testing"))]
    pub base: String,
}

#[cfg(any(test, feature = "testing"))]
fn loopback(address: &str) -> bool {
    address
        .parse::<std::net::SocketAddr>()
        .is_ok_and(|addr| addr.ip().is_loopback() && addr.port() != 0)
}

impl Web {
    pub fn new(app: String, bot: String, user: Option<String>) -> Result<Self> {
        ensure!(
            app.starts_with("xapp-")
                && bot.starts_with("xoxb-")
                && user.as_ref().is_none_or(|u| u.starts_with("xoxp-")),
            "Check the Slack app, bot and optional user token types"
        );
        Ok(Self {
            http: Client::builder()
                .timeout(Duration::from_secs(12))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            bot,
            app,
            user,
            pause: Mutex::default(),
            #[cfg(any(test, feature = "testing"))]
            base: API.into(),
        })
    }

    /// Connect with saved settings without repeating the setup probe.
    pub async fn identity(&self, owner: &str, team: &str) -> Result<Identity> {
        let bot = self.call("auth.test", json!({})).await?;
        let bot_id = field(&bot, "user_id");
        ensure!(
            bot["team_id"] == team && identifier(bot_id, "UW") && !field(&bot, "bot_id").is_empty(),
            "Wrong Slack bot or team"
        );
        let info = self
            .bot_read("bots.info", json!({"bot":bot["bot_id"]}))
            .await?;
        let app_id = field(&info["bot"], "app_id");
        ensure!(identifier(app_id, "A"), "Could not identify the Slack app");
        if self.user.is_some() {
            let user = self.as_owner("auth.test", json!({})).await?;
            ensure!(
                user["team_id"] == team && user["user_id"] == owner,
                "Wrong Slack owner or team"
            );
        }
        let im = self
            .call("conversations.open", json!({"users":owner}))
            .await?;
        let im = field(&im["channel"], "id");
        ensure!(identifier(im, "D"), "Could not open the owner's Slack DM");
        Ok(Identity {
            im: im.into(),
            app_id: app_id.into(),
            bot_id: bot_id.into(),
            workspace: field(&bot, "team").into(),
        })
    }

    pub async fn call(&self, method: &str, body: Value) -> Result<Value> {
        let token = if matches!(
            method,
            "apps.connections.open" | "apps.event.authorizations.list"
        ) {
            &self.app
        } else {
            &self.bot
        };
        self.request(method, token, body, false).await
    }

    pub async fn as_owner(&self, method: &str, args: Value) -> Result<Value> {
        let user = self.user.as_deref().context("Missing Slack user token")?;
        self.request(method, user, args, false).await
    }

    pub async fn bot_read(&self, method: &str, args: Value) -> Result<Value> {
        self.request(method, &self.bot, args, true).await
    }

    // A channel can become externally shared while a draft awaits review.
    pub async fn internal(&self, channel: &str) -> Result<Value> {
        ensure!(identifier(channel, "CG"), "Expected a Slack channel");
        let mut reply = self
            .bot_read("conversations.info", json!({"channel":channel}))
            .await?;
        let info = reply["channel"].take();
        ensure!(
            info["id"] == channel && internal_channel(&info),
            "Expected an active, internal Slack channel"
        );
        Ok(info)
    }

    fn base(&self) -> Result<&str> {
        #[cfg(any(test, feature = "testing"))]
        if self.base != API {
            ensure!(
                self.base.strip_prefix("http://").is_some_and(loopback),
                "Invalid Slack test base"
            );
            return Ok(&self.base);
        }
        Ok(API)
    }

    pub(crate) async fn request(
        &self,
        method: &str,
        token: &str,
        body: Value,
        get: bool,
    ) -> Result<Value> {
        let url = format!("{}/{method}", self.base()?);
        ensure!(
            !crate::lock(&self.pause)
                .get(method)
                .is_some_and(|until| *until > Instant::now()),
            Failure::Retry
        );
        let send = if get {
            self.http.get(&url).query(&body)
        } else {
            self.http.post(&url).json(&body)
        };
        let response = match send.bearer_auth(token).send().await {
            Ok(response) => response,
            Err(error) if get || error.is_connect() => bail!(Failure::Unreachable),
            Err(_) => bail!("Slack did not answer"),
        };
        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            let wait = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
                .unwrap_or(60);
            crate::lock(&self.pause).insert(
                method.to_owned(),
                Instant::now() + Duration::from_secs(wait.clamp(1, 86400)),
            );
            bail!(Failure::Retry);
        }
        ensure!(
            !get || !response.status().is_server_error(),
            Failure::Unreachable
        );
        ensure!(response.status().is_success(), "Slack HTTP error");
        let reply = match response.json::<Value>().await {
            Ok(reply) => reply,
            Err(error) if get && !error.is_decode() => bail!(Failure::Unreachable),
            Err(_) => bail!("Invalid Slack response"),
        };
        if reply["ok"] != true {
            match field(&reply, "error") {
                "unknown_method"
                | "channel_type_not_supported"
                | "method_deprecated"
                | "invalid_arguments"
                | "invalid_blocks"
                | "invalid_blocks_format"
                | "missing_scope"
                | "feature_not_enabled"
                | "not_allowed_token_type" => bail!(Failure::Unsupported),
                "message_not_in_streaming_state" => bail!(Failure::Stopped),
                "rate_limited" | "ratelimited" => bail!(Failure::Retry),
                _ => bail!("Slack declined {method}"),
            }
        }
        Ok(reply)
    }

    pub async fn post(
        &self,
        channel: &str,
        thread: &str,
        text: &str,
        blocks: Vec<Value>,
    ) -> Result<String> {
        let mut post =
            json!({"channel":channel,"text":text,"unfurl_links":false,"unfurl_media":false});
        if !blocks.is_empty() {
            post["blocks"] = blocks.into();
        }
        if !thread.is_empty() {
            post["thread_ts"] = json!(thread);
        }
        let sent = self.call("chat.postMessage", post).await?;
        Ok(sent["ts"]
            .as_str()
            .filter(|ts| !ts.is_empty())
            .context("Missing message timestamp")?
            .to_owned())
    }

    pub async fn update(
        &self,
        channel: &str,
        ts: &str,
        text: &str,
        blocks: Vec<Value>,
    ) -> Result<()> {
        self.call(
            "chat.update",
            json!({"channel":channel,"ts":ts,"text":text,"blocks":blocks}),
        )
        .await?;
        Ok(())
    }

    fn valid_socket(&self, url: &str) -> bool {
        #[cfg(any(test, feature = "testing"))]
        if self.base != API {
            return url
                .strip_prefix("ws://")
                .and_then(|s| s.split(['/', '?']).next())
                .is_some_and(loopback);
        }
        url.starts_with("wss://")
    }

    // The socket belongs to the app token, not necessarily the bot's app.
    pub async fn open_socket(&self, app_id: &str) -> Result<Socket> {
        let opened = self.call("apps.connections.open", json!({})).await?;
        let url = field(&opened, "url");
        ensure!(self.valid_socket(url), "Invalid Slack socket URL");
        let config = WebSocketConfig::default().max_message_size(Some(2 << 20));
        let (mut socket, _) = timeout(
            Duration::from_secs(12),
            connect_async_with_config(url, Some(config), false),
        )
        .await?
        .ok()
        .context("Could not open the Slack socket")?;
        let hello = timeout(Duration::from_secs(12), receive(&mut socket))
            .await??
            .context("Slack closed the socket before hello")?;
        ensure!(
            hello["type"] == "hello" && hello["connection_info"]["app_id"] == app_id,
            "Wrong Slack app token"
        );
        Ok(socket)
    }
}

pub(crate) fn internal_channel(info: &Value) -> bool {
    info["is_ext_shared"] == false
        && info["is_pending_ext_shared"] != true
        && info["is_ext_ws_shared"] != true
        && (info["is_shared"] != true || info["is_org_shared"] == true)
        && info["is_archived"] != true
        && info["is_frozen"] != true
        && info["is_file"] != true
        && info["is_im"] != true
        && info["is_mpim"] != true
        && (info["is_channel"] != false || info["is_group"] == true)
        && info["is_member"] != false
}

pub async fn receive(socket: &mut Socket) -> Result<Option<Value>> {
    while let Some(frame) = timeout(Duration::from_secs(90), socket.next()).await? {
        match frame.ok().context("Slack socket read failed")? {
            Message::Text(text) => {
                let envelope = serde_json::from_str(&text)
                    .ok()
                    .context("Invalid Slack message")?;
                return Ok(Some(envelope));
            }
            Message::Close(_) => break,
            // Tungstenite answers pings on the next read.
            _ => continue,
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_explicit_loopback_base_enables_a_fake_socket() {
        let mut web = Web::new("xapp-fake".into(), "xoxb-fake".into(), None).unwrap();
        let socket = "ws://127.0.0.1:1234/socket";
        assert_eq!(web.base().unwrap(), "https://slack.com/api");
        assert!(!web.valid_socket(socket));
        assert!(web.valid_socket("wss://example.com/socket"));

        web.base = "http://127.0.0.1:1235".into();
        assert_eq!(web.base().unwrap(), web.base);
        assert!(web.valid_socket(socket));
        assert!(!web.valid_socket("ws://127.0.0.1:1234@example.com/socket"));
        assert!(!web.valid_socket("wss://example.com/socket"));

        for invalid in ["", "bad", "http://127.0.0.1:1234@example.com"] {
            web.base = invalid.into();
            assert!(web.base().is_err());
        }
    }

    #[tokio::test]
    async fn only_what_slack_did_not_get_is_sent_again() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut web = Web::new("xapp-fake".into(), "xoxb-fake".into(), None).unwrap();
        web.base = format!("http://{}", listener.local_addr().unwrap());
        let read = || web.bot_read("conversations.info", json!({}));
        let post = || web.post("C1", "", "Done", vec![]);

        // It takes each request and hangs up without an answer.
        let hang_up = tokio::spawn(async move {
            loop {
                let (peer, _) = listener.accept().await.unwrap();
                peer.readable().await.unwrap();
            }
        });
        assert!(Failure::passes(&read().await.unwrap_err()));
        assert!(!Failure::passes(&post().await.unwrap_err()));

        hang_up.abort();
        let _ = hang_up.await;
        assert!(Failure::passes(&read().await.unwrap_err()));
        assert!(Failure::passes(&post().await.unwrap_err()));
    }
}
