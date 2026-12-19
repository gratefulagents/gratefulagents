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
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};
use tracing::{info, warn};

use super::{Slack, field, identifier};

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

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
    pub(super) async fn internal(&self, channel: &str) -> Result<Value> {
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

    // The socket belongs to the app token, not necessarily the bot's app.
    pub(super) async fn open_socket(&self, app_id: &str) -> Result<Socket> {
        let opened = self.call("apps.connections.open", json!({})).await?;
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

pub(super) fn internal_channel(info: &Value) -> bool {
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

async fn receive(socket: &mut Socket) -> Result<Option<Value>> {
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

impl Slack<'_> {
    pub(super) async fn listen(&self) -> Result<()> {
        let mut delay = 1;
        loop {
            let before = Instant::now();
            if self.socket().await.is_err() {
                warn!("Slack Socket Mode connection lost. Reconnecting.");
            }
            let _ = self.connected(false).await;
            if before.elapsed().as_secs() > 60 {
                delay = 1;
            }
            sleep(Duration::from_secs(delay)).await;
            delay = (delay * 2).min(60);
        }
    }

    async fn socket(&self) -> Result<()> {
        let mut socket = self.web.open_socket(&self.app_id).await?;
        self.connected(true).await?;
        info!("Slack connected");
        let mut openings = FuturesUnordered::new();
        loop {
            let next = tokio::select! {
                done = openings.next(), if !openings.is_empty() => {
                    if let Some(Err(_)) = done { warn!("Could not open a Slack form"); }
                    continue;
                }
                received = receive(&mut socket) => received?,
            };
            let Some(envelope) = next else { return Ok(()) };
            if envelope["type"] == "disconnect" {
                return Ok(());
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
            .await?
            .ok()
            .context("Could not acknowledge a Slack event")?;
            // Opening a modal needs an unexpired trigger, not a place in a job queue.
            if open && openings.len() < 12 {
                openings.push(self.open(envelope["payload"].clone()));
            }
        }
    }
}
