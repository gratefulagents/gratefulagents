//! ChatGPT sign-in and models.
//!
//! This is the only module that knows how we sign in, so another sign-in
//! route only has to replace what is here.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, Result};
use futures_util::StreamExt;
use rig_core::Model;
use rig_core::completion::message::{AssistantContent, SourceLocation};
use rig_core::completion::{CompletionRequest, ProviderToolDefinition};
use rig_core::error::ProviderError;
use rig_core::http_client::{self, Bytes, DynHttpClient, HttpClientExt as _};
use rig_core::providers::auth::{
    AuthContext, AuthError, DeviceCodeHandler, FileTokenStore, TokenStore,
};
use rig_core::providers::chatgpt;
use rig_core::providers::chatgpt::auth::{self, AuthSource, Authenticator};
use rig_core::providers::openai::OpenAIConfig;
use rig_core::providers::openai::wire::OpenAiWire;
use rig_core::streaming::{Item, StreamEvent};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::Tokens;
use crate::event::{Browse, Call, Event, Live, Usage};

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

    /// The sign-in kept here if it is whole, so it refreshes itself here.
    pub async fn whole(&self) -> Result<Option<Credential>> {
        Ok(self.read(STORE).await?.and_then(Record::whole))
    }

    /// The sign-in being handed to a server, until [`Login::handed`] or
    /// [`Login::take_back`].
    pub async fn handing(&self) -> Result<Option<Credential>> {
        Ok(self.read(HANDING).await?.and_then(Record::whole))
    }

    /// Start handing the whole sign-in to a server, which refreshes it from
    /// then on: a refresh token is used once, so only one place may. Only
    /// the access token stays here, and the rest waits apart until the
    /// server is known to have it. A refresh already under way here
    /// finishes first. None if there is no whole sign-in here.
    pub async fn hand_over(&self) -> Result<Option<Credential>> {
        let _held = self.store.lock(STORE).await.map_err(store)?;
        let Some(text) = self.store.load(STORE).await.map_err(store)? else {
            return Ok(None);
        };
        let record: Record = serde_json::from_str(&text)?;
        let Some(whole) = record.clone().whole() else {
            return Ok(None);
        };
        self.store.save(HANDING, &text).await.map_err(store)?;
        let access = serde_json::to_string(&record.access_only())?;
        self.store.save(STORE, &access).await.map_err(store)?;
        Ok(Some(whole))
    }

    /// The server has the sign-in that was being handed over, so it is
    /// forgotten here.
    pub async fn handed(&self) -> Result<()> {
        self.store.delete(HANDING).await.map_err(store)
    }

    /// The server surely did not get the sign-in being handed over, so it is
    /// kept here again, unless a newer whole one took its place meanwhile.
    pub async fn take_back(&self) -> Result<()> {
        let _held = self.store.lock(STORE).await.map_err(store)?;
        let Some(text) = self.store.load(HANDING).await.map_err(store)? else {
            return Ok(());
        };
        if self.whole().await?.is_none() {
            self.store.save(STORE, &text).await.map_err(store)?;
        }
        self.store.delete(HANDING).await.map_err(store)
    }

    /// Keep `access`, from the server that keeps the sign-in, for when it
    /// cannot be reached. Never in place of a whole sign-in.
    pub async fn keep_access(&self, access: &AuthContext, expires_at: i64) -> Result<()> {
        let _held = self.store.lock(STORE).await.map_err(store)?;
        if self.whole().await?.is_some() {
            return Ok(());
        }
        let record = Record {
            access_token: Some(access.api_key.expose().to_owned()),
            expires_at: Some(expires_at),
            account_id: access.account_id.clone(),
            ..Record::default()
        };
        let text = serde_json::to_string(&record)?;
        self.store.save(STORE, &text).await.map_err(store)
    }

    /// Forget every sign-in here, whole or not, and one being handed over,
    /// without revoking them: a server may be using them.
    pub async fn forget(&self) -> Result<()> {
        let _held = self.store.lock(STORE).await.map_err(store)?;
        self.store.delete(STORE).await.map_err(store)?;
        self.store.delete(HANDING).await.map_err(store)?;
        self.auth.forget();
        Ok(())
    }

    async fn read(&self, key: &str) -> Result<Option<Record>> {
        let text = self.store.load(key).await.map_err(store)?;
        Ok(text.map(|text| serde_json::from_str(&text)).transpose()?)
    }
}

/// Where rig keeps the sign-in.
const STORE: &str = chatgpt::PROVIDER_NAME;
/// Where a sign-in being handed to a server waits.
const HANDING: &str = "chatgpt-handover";

fn store(error: rig_core::error::BoxError) -> anyhow::Error {
    anyhow::Error::from_boxed(error).context("could not use the stored ChatGPT sign-in")
}

/// A whole ChatGPT sign-in, its refresh token included, as it is handed to
/// the server that keeps it.
#[derive(Clone, PartialEq, Eq)]
pub struct Credential {
    pub access_token: String,
    pub refresh_token: String,
    pub id_token: Option<String>,
    /// When the access token expires, in seconds since 1970.
    pub expires_at: i64,
    pub account_id: Option<String>,
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential")
            .field("expires_at", &self.expires_at)
            .field("account_id", &self.account_id)
            .finish_non_exhaustive()
    }
}

/// A sign-in as rig keeps it.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Record {
    access_token: Option<String>,
    refresh_token: Option<String>,
    id_token: Option<String>,
    expires_at: Option<i64>,
    account_id: Option<String>,
}

impl Record {
    fn whole(self) -> Option<Credential> {
        Some(Credential {
            access_token: self.access_token?,
            refresh_token: self.refresh_token?,
            id_token: self.id_token,
            expires_at: self.expires_at.unwrap_or_default(),
            account_id: self.account_id,
        })
    }

    fn access_only(self) -> Self {
        Self {
            refresh_token: None,
            id_token: None,
            ..self
        }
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

/// A model the user can choose.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelChoice {
    /// What runs know it by, such as `gpt-6.2-sol`.
    pub id: String,
    /// What the user knows it by.
    pub name: String,
    /// What it is for, in a few words.
    pub about: String,
    /// Whether it can see images.
    pub images: bool,
    /// How hard it can think, least first.
    pub levels: Vec<Level>,
    /// The level it thinks at when none is chosen, if ChatGPT says.
    pub default_level: Option<String>,
}

/// How hard a model thinks, as ChatGPT lists it. The name is sent as it is,
/// so a level ChatGPT adds needs nothing new here.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Level {
    /// Such as `high`.
    pub effort: String,
    /// What it is for, in a few words.
    #[serde(default, rename = "description")]
    pub about: String,
}

/// The level `model` is to think at when `wanted` was the last one chosen:
/// that one if the model has it, else the model's own. One that is not
/// listed, or a list that could not be read, keeps `wanted`. None sends no
/// level, so the model thinks as it does by default.
pub fn effort_for(models: &[ModelChoice], model: &str, wanted: Option<&str>) -> Option<String> {
    let Some(choice) = models.iter().find(|choice| choice.id == model) else {
        return wanted.map(Into::into);
    };
    let has = |effort: &str| choice.levels.iter().any(|level| level.effort == effort);
    match wanted {
        Some(wanted) if has(wanted) => Some(wanted.into()),
        Some(_) => choice.default_level.clone().filter(|own| has(own)),
        None => None,
    }
}

/// The version of Codex whose list of models this reads. ChatGPT leaves out
/// the models that need a newer one, so with a low one it lists none.
const CODEX_VERSION: &str = "0.178.0";
/// How long ChatGPT may take to list its models.
const LIST_TIME: Duration = Duration::from_secs(15);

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
    let mut request = http::Request::get(url)
        .header(
            "authorization",
            format!("Bearer {}", access.api_key.expose()),
        )
        .header("originator", "rig");
    if let Some(account) = &access.account_id {
        request = request.header("chatgpt-account-id", account);
    }
    let list = async {
        let reply = http.send(request.body(Bytes::new())?).await;
        // Without what came with it, which can be a whole web page.
        let reply = reply.map_err(|error| match error.non_success_status() {
            Some(status) => anyhow::anyhow!("it answered {status}"),
            None => error.into(),
        })?;
        let text = http_client::text(reply).await?;
        Ok(serde_json::from_str::<List>(&text)?)
    };
    let list = tokio::time::timeout(LIST_TIME, list)
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("it took too long")))
        .context("could not ask ChatGPT which models there are")?;
    let mut listed: Vec<Listed> = list
        .models
        .into_iter()
        // One in a form not known here hides no other.
        .filter_map(|model| serde_json::from_value(model).ok())
        .filter(|model: &Listed| model.visibility == "list")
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
            .collect(),
        default_level: model.default_reasoning_level,
    };
    Ok(listed.into_iter().map(choice).collect())
}

/// A ChatGPT model the agent can ask.
pub struct ChatGpt<T> {
    pub tokens: T,
    pub http: DynHttpClient,
    pub model: String,
    /// How hard it thinks on the agent's turns, or None for as it does by
    /// default. The reviewer always leaves that to the model.
    pub effort: Option<String>,
}

/// What came of asking the model.
pub enum Reply {
    /// The finished turn, with the ids of calls cut off partway.
    Whole { turn: Event, cut_off: Vec<String> },
    /// The user stopped it, having read this much.
    Stopped(String),
}

/// What there is to tell while the model writes its reply.
pub enum Heard {
    Live(Live),
    /// It looked at the web. Unlike the text, that happened even if the
    /// reply has to be asked for again.
    Browsed(Browse),
}

/// OpenAI's own web search, as Codex asks for it. Only pages OpenAI already
/// has: opening any other would send its address, and what a page may have
/// talked the model into putting there, past the sandbox and the reviewer.
pub fn web_search() -> ProviderToolDefinition {
    ProviderToolDefinition::new(WEB_SEARCH).with_config("external_web_access", json!(false))
}

const WEB_SEARCH: &str = "web_search";

/// The models that turned out not to take [`web_search`].
static NO_SEARCH: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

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

impl<T> ChatGpt<T> {
    /// What the agent's requests say about thinking: the level chosen, and
    /// that the model is to sum up its thinking, which is shown as it works.
    pub fn thinking(&self) -> Value {
        let mut reasoning = json!({"summary": "auto"});
        if let Some(effort) = &self.effort {
            reasoning["effort"] = json!(effort);
        }
        json!({"reasoning": reasoning})
    }
}

impl<T: Tokens> ChatGpt<T> {
    /// Whether the model can see images, as ChatGPT lists it. Taken to, if
    /// that cannot be found out: nearly all of them can.
    pub async fn sees_images(&self) -> bool {
        let Ok(access) = self.tokens.access_token().await else {
            return true;
        };
        let models = models(&access, &self.http).await.unwrap_or_default();
        let own = models.into_iter().find(|model| model.id == self.model);
        own.is_none_or(|model| model.images)
    }

    /// Ask for the next turn, passing on what there is to tell of it as it is
    /// written. A reply is saved only once whole, so a failed attempt can
    /// simply start over. If the model does not take [`web_search`], it goes
    /// without.
    pub async fn ask(
        &self,
        request: CompletionRequest,
        cancel: &CancellationToken,
        heard: impl Fn(Heard) + Send + Sync,
    ) -> Result<Reply> {
        // rig has no typed option for this on the ChatGPT route.
        let mut request = request.additional_params(json!({
            "context_management": [{"type": "compaction", "compact_threshold": COMPACT_AT}],
        }));
        if no_search().contains(&self.model) {
            without_search(&mut request);
        }
        let mut searchless = false;
        let mut waits = RETRIES.iter();
        loop {
            let access = self
                .tokens
                .access_token()
                .await
                .context("could not get a ChatGPT access token")?;
            let model = model(&access, &self.model, self.http.clone());
            let mut text = String::new();
            let attempt = attempt(&model, request.clone(), &mut text, &heard);
            let error = tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(Reply::Stopped(text)),
                reply = attempt => match reply {
                    Ok(reply) => {
                        if searchless {
                            no_search().insert(self.model.clone());
                        }
                        return Ok(reply);
                    }
                    Err(error) => error,
                },
            };
            // Which models take the search is nowhere to be read, so one that
            // refuses the request gets it once more without.
            if !searchless && refuses_tools(&error) && without_search(&mut request) {
                searchless = true;
                continue;
            }
            let wait = match waits.next() {
                Some(wait) if error.is_retryable() => *wait,
                _ => return Err(error).context("the model call failed"),
            };
            heard(Heard::Live(Live::Restart));
            tokio::select! {
                () = cancel.cancelled() => return Ok(Reply::Stopped(String::new())),
                () = tokio::time::sleep(wait) => {}
            }
        }
    }
}

fn no_search() -> std::sync::MutexGuard<'static, HashSet<String>> {
    NO_SEARCH.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether `error` says that the request was wrong, and may mean its tools.
fn refuses_tools(error: &ProviderError) -> bool {
    let why = error.to_string();
    !error.is_retryable() && (why.contains("tool") || why.contains(WEB_SEARCH))
}

/// Take the provider's own tools out of `request`. False if it had none.
fn without_search(request: &mut CompletionRequest) -> bool {
    let params = request.additional_params.as_mut();
    let params = params.and_then(Value::as_object_mut);
    params.is_some_and(|params| params.remove("tools").is_some())
}

async fn attempt(
    model: &Model<OpenAiWire>,
    request: CompletionRequest,
    text: &mut String,
    heard: &(impl Fn(Heard) + Sync),
) -> Result<Reply, Box<ProviderError>> {
    let mut stream = model.stream(request).map_err(Box::new)?;
    while let Some(item) = stream.next().await {
        match item.map_err(Box::new)? {
            Item::Event(StreamEvent::Text { text: more, .. }) => {
                text.push_str(&more);
                heard(Heard::Live(Live::Text(more)));
            }
            Item::Event(StreamEvent::End {
                content: AssistantContent::Opaque(item),
                ..
            }) => {
                if let Some(step) = browsed(&item.item) {
                    heard(Heard::Browsed(step));
                    // So that it is saved before any text after it is shown.
                    tokio::task::yield_now().await;
                }
            }
            Item::Event(StreamEvent::Reasoning { text: more, .. }) => {
                heard(Heard::Live(Live::Thinking(more)));
            }
            _ => {}
        }
    }
    let response = stream.finish().await.map_err(Box::new)?;
    Ok(Reply::Whole {
        turn: Event::Assistant {
            text: with_sources(response.text(), &response.choice),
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

/// What the model did on the web, if `item` is about that and it worked.
fn browsed(item: &Value) -> Option<Browse> {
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

/// `text` with links to the web pages cited for it that it does not link to
/// itself. Only to show: the model is sent its own words again.
fn with_sources(mut text: String, choice: &[AssistantContent]) -> String {
    let mut links: Vec<String> = Vec::new();
    let sources = choice
        .iter()
        .filter_map(|content| match content {
            AssistantContent::Text(text) => Some(text.citations()),
            _ => None,
        })
        .flatten()
        .flat_map(|citation| &citation.sources);
    for source in sources {
        let SourceLocation::Url { url } = &source.location else {
            continue;
        };
        let odd = |c: char| c.is_whitespace() || c.is_control() || "<>\"`".contains(c);
        if !is_web(url) || url.contains(odd) || text.contains(url.as_str()) {
            continue;
        }
        // The page chose its title, so nothing in it may format the list, and
        // where it really is stands beside it.
        let title = source.title.as_deref().unwrap_or_default().chars();
        let title: String = title
            .map(|c| match c {
                c if c.is_alphanumeric() || " .,:;-–—'/&()".contains(c) => c,
                _ => ' ',
            })
            .take(100)
            .collect();
        let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
        let site = url.split(['/', '?', '#']).nth(2).unwrap_or_default();
        let site = site.rsplit('@').next().unwrap_or_default();
        let title = match title.as_str() {
            "" => site,
            title => title,
        };
        let url = url.replace('(', "%28").replace(')', "%29");
        let link = format!("\n- [{title}]({url}), {site}");
        if !links.contains(&link) {
            links.push(link);
        }
    }
    if !links.is_empty() {
        text.push_str(&format!("\n\nSources:{}", links.concat()));
    }
    text
}

/// Whether `url` is of a web page, rather than something on this machine.
pub fn is_web(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

/// The HTTP client every request shares.
pub fn http() -> DynHttpClient {
    rig_reqwest::shared()
}
