//! Socket Mode is the only ingress. Never log a payload, a response body,
//! or a transport error (the socket URL itself is a credential).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt, stream::FuturesUnordered};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};
use tracing::{info, warn};

use super::{Slack, field, identifier};

// Never interpolate a Slack error string into a diagnostic. Only distinguish
// cases where it is safe to fall back, finish, or reschedule the request.
#[derive(Debug, PartialEq)]
pub(super) enum Failure {
    Unsupported,
    Stopped,
    Retry,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Slack request: {self:?}")
    }
}

impl std::error::Error for Failure {}

pub(super) struct Web {
    pub(super) http: Client,
    pub(super) bot: String,
    pub(super) user: Option<String>,
    app: String,
    pause: Mutex<HashMap<String, Instant>>,
    #[cfg(test)]
    pub(super) base: String,
}

impl Web {
    pub(super) fn new(app: String, bot: String, user: Option<String>) -> Result<Self> {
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
            #[cfg(test)]
            base: String::new(),
        })
    }

    pub(super) async fn call(&self, method: &str, body: Value) -> Result<Value> {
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

    pub(super) async fn as_owner(&self, method: &str, args: Value) -> Result<Value> {
        let user = self.user.as_deref().context("Missing Slack user token")?;
        self.request(method, user, args, false).await
    }

    pub(super) async fn bot_read(&self, method: &str, args: Value) -> Result<Value> {
        self.request(method, &self.bot, args, true).await
    }

    // A channel can become externally shared while a draft awaits review.
    pub(super) async fn internal(&self, channel: &str) -> Result<()> {
        ensure!(identifier(channel, "CG"), "Expected a Slack channel");
        let reply = self
            .bot_read("conversations.info", json!({"channel":channel}))
            .await?;
        let info = &reply["channel"];
        ensure!(
            info["id"] == channel
                && info["is_ext_shared"] == false
                && info["is_pending_ext_shared"] != true
                && info["is_archived"] != true
                && info["is_mpim"] != true
                && info["is_member"] != false,
            "Expected an active, internal Slack channel"
        );
        Ok(())
    }

    async fn request(&self, method: &str, token: &str, body: Value, get: bool) -> Result<Value> {
        #[cfg(not(test))]
        let base = "https://slack.com/api";
        #[cfg(test)]
        let base = &self.base;
        let url = format!("{base}/{method}");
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
        let response = send
            .bearer_auth(token)
            .send()
            .await
            .ok()
            .context("Slack did not answer")?;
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
        ensure!(response.status().is_success(), "Slack HTTP error");
        let reply = response
            .json::<Value>()
            .await
            .ok()
            .context("Invalid Slack response")?;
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

    pub(super) async fn post(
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

    pub(super) async fn update(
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
}

impl Slack<'_> {
    pub(super) async fn listen(&self) -> Result<()> {
        let mut delay = 1;
        loop {
            let before = Instant::now();
            if self.socket().await.is_err() {
                warn!("Slack Socket Mode connection lost. Reconnecting.");
            }
            if before.elapsed().as_secs() > 60 {
                delay = 1;
            }
            sleep(Duration::from_secs(delay)).await;
            delay = (delay * 2).min(60);
        }
    }

    async fn socket(&self) -> Result<()> {
        let opened = self.web.call("apps.connections.open", json!({})).await?;
        let url = field(&opened, "url");
        let secure = url.starts_with("wss://");
        #[cfg(test)]
        let secure = secure || url.starts_with("ws://127.0.0.1:");
        ensure!(secure, "Invalid Slack socket URL");
        let config = WebSocketConfig::default().max_message_size(Some(2 << 20));
        let (mut socket, _) = timeout(
            Duration::from_secs(12),
            connect_async_with_config(url, Some(config), false),
        )
        .await??;
        let mut openings = FuturesUnordered::new();
        let mut verified = false;
        loop {
            let next = tokio::select! {
                done = openings.next(), if !openings.is_empty() => {
                    if let Some(Err(_)) = done { warn!("Could not open a Slack form"); }
                    continue;
                }
                received = timeout(Duration::from_secs(90), socket.next()) => received?,
            };
            let Some(frame) = next else { return Ok(()) };
            let text = match frame? {
                Message::Text(text) => text,
                Message::Close(_) => return Ok(()),
                // Tungstenite answers pings on the next read.
                _ => continue,
            };
            let envelope: Value = serde_json::from_str(&text)?;
            if envelope["type"] == "disconnect" {
                return Ok(());
            }
            // The app token opens the socket; it must belong to the same
            // app as the bot token that publishes results and approves work.
            if !verified {
                ensure!(
                    envelope["type"] == "hello"
                        && envelope["connection_info"]["app_id"] == self.app_id,
                    "Wrong Slack app token"
                );
                verified = true;
                info!("Slack connected");
                continue;
            }
            let Some(id) = envelope["envelope_id"].as_str() else {
                continue;
            };
            let mut ack = json!({"envelope_id":id});
            // Fail closed: losing the connection without an ACK lets Slack retry.
            let open = timeout(Duration::from_secs(2), self.accept(&envelope, &mut ack)).await??;
            timeout(
                Duration::from_secs(2),
                socket.send(Message::text(ack.to_string())),
            )
            .await??;
            // Opening a modal needs an unexpired trigger, not a place in a job queue.
            if open && openings.len() < 12 {
                openings.push(self.open(envelope["payload"].clone()));
            }
        }
    }
}
