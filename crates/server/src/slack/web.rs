//! Socket Mode is the only ingress. Never log a payload or a transport error.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt, stream::FuturesUnordered};
use serde_json::json;
pub(super) use slack_kit::web::{Failure, Web, receive};
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};

use super::Slack;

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
