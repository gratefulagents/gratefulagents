//! ChatGPT sign-in and models.
//!
//! This is the only module that knows how we sign in, so another sign-in
//! route only has to replace what is here.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use futures_util::StreamExt;
use rig_core::Model;
use rig_core::completion::CompletionRequest;
use rig_core::completion::message::AssistantContent;
use rig_core::error::ProviderError;
use rig_core::http_client::DynHttpClient;
use rig_core::providers::auth::{AuthContext, AuthError, DeviceCodeHandler, FileTokenStore};
use rig_core::providers::chatgpt;
use rig_core::providers::chatgpt::auth::{self, AuthSource, Authenticator};
use rig_core::providers::openai::OpenAIConfig;
use rig_core::providers::openai::wire::OpenAiWire;
use rig_core::streaming::{Item, StreamEvent};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::Tokens;
use crate::event::{Call, Event, Live, Usage};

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

/// A ChatGPT sign-in kept on this machine. It holds the refresh token, so it
/// exists only where the user signed in, never in a pod.
#[derive(Clone)]
pub struct Login {
    auth: Authenticator,
    store: FileTokenStore,
    http: DynHttpClient,
}

impl Login {
    /// The sign-in stored in `dir`, which need not exist yet.
    pub fn open(dir: impl Into<PathBuf>, http: DynHttpClient) -> Self {
        let store = FileTokenStore::new(dir);
        let auth = Authenticator::new(
            AuthSource::OAuth,
            store.clone(),
            DeviceCodeHandler::default(),
            // Only `sign_in` may ask the user for anything.
            false,
        )
        .with_app_name("Grateful");
        Self { auth, store, http }
    }

    /// Sign in again, replacing any stored sign-in. `prompt` is told what the
    /// user has to do. Dropping the future gives up.
    pub async fn sign_in(
        &self,
        method: SignInMethod,
        prompt: impl Fn(SignInPrompt) + Send + Sync + 'static,
    ) -> Result<(), AuthError> {
        let prompt = Arc::new(prompt);
        let on_code = prompt.clone();
        let auth = self
            .auth
            .clone()
            .with_device_code_handler(DeviceCodeHandler::new(move |code| {
                on_code(SignInPrompt::Code {
                    url: code.verification_uri,
                    code: code.user_code,
                })
            }));
        auth.sign_in(&self.http, method, move |step| match step {
            auth::SignInPrompt::Browser(page) => prompt(SignInPrompt::Page {
                url: page.authorize_url,
                opened: page.browser_launched,
            }),
            // A code follows, which says all the user needs to know.
            auth::SignInPrompt::BrowserUnavailable(_) => {}
        })
        .await?;
        Ok(())
    }

    /// An access token that works now, refreshed first if it has expired.
    /// Ask again before each model call rather than holding on to one.
    pub async fn access_token(&self) -> Result<AuthContext, AuthError> {
        self.auth.auth_context(&self.http).await
    }

    /// Whether there is a sign-in to use. Does not ask ChatGPT.
    pub fn is_signed_in(&self) -> bool {
        self.store.path(chatgpt::PROVIDER_NAME).exists()
    }

    /// Revoke the sign-in and delete it from this machine.
    pub async fn sign_out(&self) -> Result<SignedOut, AuthError> {
        self.auth.sign_out(&self.http).await
    }
}

impl Tokens for Login {
    async fn access_token(&self) -> Result<AuthContext> {
        Ok(Login::access_token(self).await?)
    }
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

/// A ChatGPT model the agent can ask.
pub struct ChatGpt<T> {
    pub tokens: T,
    pub http: DynHttpClient,
    pub model: String,
}

/// What came of asking the model.
pub enum Reply {
    /// The finished turn, with the ids of calls cut off partway.
    Whole { turn: Event, cut_off: Vec<String> },
    /// The user stopped it, having read this much.
    Stopped(String),
}

/// The tokens of conversation at which OpenAI condenses it. Every model we can
/// use has a window of at least 272,000, and above that each token costs more.
const COMPACT_AT: u32 = 240_000;

/// Waits before asking again after a failure that may pass.
const RETRIES: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(10),
    Duration::from_secs(30),
];

impl<T: Tokens> ChatGpt<T> {
    /// Ask for the next turn, passing on the text as it is written. A reply
    /// is saved only once whole, so a failed attempt can simply start over.
    pub async fn ask(
        &self,
        request: CompletionRequest,
        cancel: &CancellationToken,
        live: impl Fn(Live) + Send + Sync,
    ) -> Result<Reply> {
        // rig has no typed option for this on the ChatGPT route.
        let request = request.additional_params(json!({
            "context_management": [{"type": "compaction", "compact_threshold": COMPACT_AT}],
        }));
        let mut waits = RETRIES.iter();
        loop {
            let access = self
                .tokens
                .access_token()
                .await
                .context("could not get a ChatGPT access token")?;
            let model = model(&access, &self.model, self.http.clone());
            let mut text = String::new();
            let attempt = attempt(&model, request.clone(), &mut text, &live);
            let error = tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(Reply::Stopped(text)),
                reply = attempt => match reply {
                    Ok(reply) => return Ok(reply),
                    Err(error) => error,
                },
            };
            let wait = match waits.next() {
                Some(wait) if error.is_retryable() => *wait,
                _ => return Err(error).context("the model call failed"),
            };
            live(Live::Restart);
            tokio::select! {
                () = cancel.cancelled() => return Ok(Reply::Stopped(String::new())),
                () = tokio::time::sleep(wait) => {}
            }
        }
    }
}

async fn attempt(
    model: &Model<OpenAiWire>,
    request: CompletionRequest,
    text: &mut String,
    live: &(impl Fn(Live) + Sync),
) -> Result<Reply, Box<ProviderError>> {
    let mut stream = model.stream(request).map_err(Box::new)?;
    while let Some(item) = stream.next().await {
        if let Item::Event(StreamEvent::Text { text: more, .. }) = item.map_err(Box::new)? {
            text.push_str(&more);
            live(Live::Text(more));
        }
    }
    let response = stream.finish().await.map_err(Box::new)?;
    Ok(Reply::Whole {
        turn: Event::Assistant {
            text: response.text(),
            calls: response
                .tool_calls()
                .map(|call| Call {
                    id: call.id.to_string(),
                    name: call.function.name.to_string(),
                    arguments: call.function.arguments_value(),
                })
                .collect(),
            usage: Usage {
                input_tokens: response.usage.input_tokens.unwrap_or(0),
                output_tokens: response.usage.output_tokens.unwrap_or(0),
            },
            compacted: response.choice.iter().any(|block| {
                matches!(block, AssistantContent::Opaque(item) if item.kind() == Some("compaction"))
            }),
            native: response
                .message()
                .and_then(|message| serde_json::to_value(message).ok())
                .unwrap_or_default(),
        },
        cut_off: response
            .cut_off_calls()
            .map(|call| call.id.to_string())
            .collect(),
    })
}

/// The HTTP client every request shares.
pub fn http() -> DynHttpClient {
    rig_reqwest::shared()
}
