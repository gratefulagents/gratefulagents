//! The shared streaming, retry and cancellation loop for all providers.

mod catalog;
mod failure;

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use anyhow::{Context, Result};
use futures_util::StreamExt;
use rig_core::completion::CompletionRequest;
use rig_core::completion::message::{AssistantContent, SourceLocation, StopReason};
use rig_core::error::ProviderError;
use rig_core::http_client::DynHttpClient;
use rig_core::operation::Completion;
use rig_core::providers::auth::AuthContext;
use rig_core::streaming::{Item, StreamEvent, Streamed};
use tokio_util::sync::CancellationToken;

use crate::event::{Browse, Call, Event, Live, Usage};
use crate::{ByProvider, Provider, RejectedToken, Tokens, chatgpt, claude, copilot};
pub use catalog::Catalog;
pub(crate) use failure::Failure;

/// `at`, in seconds since 1970, as the user reads a time.
pub fn when(at: i64) -> Option<String> {
    let at = jiff::Timestamp::from_second(at).ok()?;
    let zoned = at.to_zoned_datetime(jiff::tz::TimeZone::system());
    let utc = zoned.offset() == jiff::tz::Offset::UTC;
    let time = zoned.strftime(if utc { "%H:%M UTC" } else { "%H:%M" });
    Some(format!("{time} on {}", zoned.strftime("%A %-d %B")))
}

/// The day of `at`, in milliseconds since 1970, such as "2 January 2027".
pub fn day(at: i64) -> Option<String> {
    let at = jiff::Timestamp::from_millisecond(at).ok()?;
    let zoned = at.to_zoned_datetime(jiff::tz::TimeZone::system());
    Some(zoned.strftime("%-d %B %Y").to_string())
}

/// Only a subscription refusal with a known reset can be waited out. Keep
/// the time separate from the safe explanation shown if the run stops.
#[derive(Debug)]
pub(crate) struct PlanLimit {
    pub reason: &'static str,
    pub resets_at: Option<i64>,
}

impl PlanLimit {
    pub fn next_reset(&self) -> Option<i64> {
        let at = jiff::Timestamp::from_second(self.resets_at?).ok()?;
        (at > jiff::Timestamp::now()).then(|| at.as_second())
    }
}

impl From<&'static str> for PlanLimit {
    fn from(reason: &'static str) -> Self {
        Self {
            reason,
            resets_at: None,
        }
    }
}

impl std::fmt::Display for PlanLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason)?;
        if let Some(when) = self.resets_at.and_then(when) {
            write!(f, " It resets at {when}. Send a message then to carry on.")?;
        }
        Ok(())
    }
}

impl std::error::Error for PlanLimit {}

/// What is left of the user's plan, as last found out.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    /// The windows of time over which use is counted, the shortest first.
    /// Any of them may be missing.
    pub windows: Vec<Window>,
    /// Whether a limit is reached, so nothing more can be asked for now.
    pub reached: bool,
    /// When this was found out, in seconds since 1970.
    pub at: i64,
}

/// A window of time over which use is counted, such as five hours.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Window {
    /// How long it is, if known.
    pub minutes: Option<i64>,
    /// How much of it is used, from 0 to 100.
    pub used_percent: f64,
    /// When it starts over, in seconds since 1970, if known.
    pub resets_at: Option<i64>,
}

/// [`Limits`] and any named allowances or extra credits the plan reports.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Allowance {
    #[serde(flatten)]
    pub limits: Limits,
    /// Windows with a name: those of one model, or of a month's credits.
    #[serde(default)]
    pub named: Vec<(String, Window)>,
    /// How many credits are left, which pay for use past the limits.
    #[serde(default)]
    pub credits: Option<String>,
    /// Why nothing more can be asked for, if that does not pass by itself.
    #[serde(default)]
    pub why: Option<String>,
}

impl From<Limits> for Allowance {
    fn from(limits: Limits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }
}

impl Allowance {
    /// Each window over which use is counted, with what it is called.
    pub fn windows(&self) -> impl Iterator<Item = (String, &Window)> {
        let plan = self.limits.windows.iter();
        let plan = plan.map(|window| (window_name(window.minutes), window));
        let named = self.named.iter().map(|(name, window)| {
            let name = match window.minutes {
                Some(_) => format!("{name} · {}", window_name(window.minutes)),
                None => name.clone(),
            };
            (name, window)
        });
        plan.chain(named)
    }

    /// Why nothing more can be asked for now, if so.
    pub fn reached(&self) -> Option<String> {
        if !self.limits.reached {
            return None;
        }
        let full = self.limits.windows.iter().filter(|w| w.is_full());
        let resets = full.filter_map(|window| window.resets_at).max();
        Some(match (&self.why, resets.and_then(when)) {
            (Some(why), _) => why.clone(),
            (None, Some(at)) => format!("The limit is reached. It resets at {at}."),
            (None, None) => "The limit is reached.".into(),
        })
    }

    /// What is left of the credits, and whether they are being used now.
    pub fn credits_left(&self) -> Option<String> {
        let credits = self.credits.clone()?;
        let used_up = self.limits.windows.iter().any(Window::is_full);
        Some(match used_up && !self.limits.reached {
            true => format!("{credits} Runs use them until the limit resets."),
            false => credits,
        })
    }
}

impl Window {
    fn is_full(&self) -> bool {
        self.used_percent >= 100.0
    }
}

/// What a window of `minutes` is called.
fn window_name(minutes: Option<i64>) -> String {
    let Some(minutes) = minutes.filter(|minutes| *minutes > 0) else {
        return "Plan".into();
    };
    let count = |n: i64, one: &str| match n {
        1 => format!("1 {one}"),
        _ => format!("{n} {one}s"),
    };
    // ChatGPT's can be a few minutes off, which Codex allows for too.
    let about = |length: i64| (minutes - length).abs() * 20 <= length;
    match minutes {
        _ if about(300) => "5 hours".into(),
        _ if about(1_440) => "Day".into(),
        _ if about(10_080) => "Week".into(),
        _ if about(43_200) => "Month".into(),
        _ if about(525_600) => "Year".into(),
        _ if minutes % 1_440 == 0 => count(minutes / 1_440, "day"),
        _ if minutes % 60 == 0 => count(minutes / 60, "hour"),
        _ => count(minutes, "minute"),
    }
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

/// A model the user can choose.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelChoice {
    /// What runs know it by, such as `gpt-6.2-sol`.
    pub id: String,
    /// What the user knows it by.
    pub name: String,
    /// What it is for, in a few words.
    pub about: String,
    /// Whether it can see images.
    pub images: bool,
    /// The input-token threshold for automatic compaction, if supported.
    pub compact_at: Option<u32>,
    /// The most tokens the model can write in one reply, if known.
    pub max_output_tokens: Option<u32>,
    /// Some Messages models take a token budget rather than adaptive thinking.
    pub thinking_budget: bool,
    /// How hard it can think, least first.
    pub levels: Vec<Level>,
    /// The level it thinks at when none is chosen, if known.
    pub default_level: Option<String>,
}

impl ModelChoice {
    pub fn has_effort(&self, effort: &str) -> bool {
        self.levels.iter().any(|level| level.effort == effort)
    }

    /// The level it takes in place of one it does not have.
    pub fn default_effort(&self) -> Option<String> {
        self.default_level
            .clone()
            .filter(|own| self.has_effort(own))
    }

    /// The level it thinks at while none is chosen, to show the user. Claude
    /// does not say, so its own is only ever a fallback.
    pub fn usual_effort(&self) -> Option<&str> {
        let says = Provider::for_model(&self.id) == Provider::ChatGpt;
        self.default_level.as_deref().filter(|_| says)
    }
}

/// How hard a model thinks, as the provider lists it. The name is sent as it is,
/// but for ChatGPT's `ultra`, so a new level needs nothing new here.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Level {
    /// Such as `high`.
    pub effort: String,
    /// What it is for, in a few words.
    #[serde(default, rename = "description")]
    pub about: String,
}

/// What the user knows a level of thinking by.
pub fn level_name(effort: &str) -> String {
    match effort {
        "xhigh" => "Extra high".into(),
        _ => {
            let effort = effort.replace(['_', '-'], " ");
            let mut letters = effort.chars();
            let first = letters.next().map(|first| first.to_uppercase());
            first.into_iter().flatten().chain(letters).collect()
        }
    }
}

/// Only Copilot names carry a routing prefix. Leave custom model names alone.
pub fn valid_id(model: &str) -> bool {
    let model = model.trim();
    !model.is_empty()
        && model
            .strip_prefix(copilot::PREFIX)
            .is_none_or(copilot::valid_id)
}

/// What the user can choose from: the models `listed` for the subscriptions
/// that are `available`. If only one list came through there is still a way
/// back to the other account, and `now` is there even if it is on neither.
pub fn choices(
    listed: &[ModelChoice],
    available: &ByProvider<bool>,
    now: &str,
) -> Vec<ModelChoice> {
    let whose = |choice: &ModelChoice| Provider::for_model(&choice.id);
    let missing =
        |provider| available[provider] && !listed.iter().any(|choice| whose(choice) == provider);
    let mut choices = listed.to_vec();
    choices.retain(|choice| available[whose(choice)]);
    if missing(Provider::ChatGpt) {
        let default = ModelChoice {
            id: Provider::ChatGpt.default_model().into(),
            name: "ChatGPT default".into(),
            ..ModelChoice::default()
        };
        choices.insert(0, default);
    }
    if missing(Provider::Claude) {
        choices.extend(claude::models());
    }
    if missing(Provider::Copilot) {
        choices.extend(copilot::models());
    }
    if !now.is_empty() && !choices.iter().any(|choice| choice.id == now) {
        let unlisted = ModelChoice {
            id: now.into(),
            name: now.into(),
            images: true,
            ..ModelChoice::default()
        };
        choices.insert(0, unlisted);
    }
    choices
}

/// The level `model` is to think at when `wanted` was the last one chosen:
/// that one if the model has it, else the model's own. One that is not
/// listed, or a list that could not be read, keeps `wanted`. None sends no
/// level, so the model thinks as it does by default.
pub fn effort_for(models: &[ModelChoice], model: &str, wanted: Option<&str>) -> Option<String> {
    let Some(choice) = models.iter().find(|choice| choice.id == model) else {
        return wanted.map(Into::into);
    };
    match wanted {
        Some(wanted) if choice.has_effort(wanted) => Some(wanted.into()),
        Some(_) => choice.default_effort(),
        None => None,
    }
}

/// Keep the status for refresh, not the provider's response body.
#[derive(Debug)]
pub(crate) struct Answered(pub http::StatusCode);

impl std::fmt::Display for Answered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "it answered {}", self.0)
    }
}

impl std::error::Error for Answered {}

pub(crate) fn unauthorized(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<Answered>()
        .is_some_and(|Answered(status)| *status == http::StatusCode::UNAUTHORIZED)
}

/// If the provider no longer takes the token, ask once more with a new one.
pub(crate) async fn asked<T, A, F>(
    access: impl Fn(Option<RejectedToken>) -> A,
    ask: impl Fn(AuthContext) -> F,
) -> Result<T>
where
    A: Future<Output = Result<AuthContext>>,
    F: Future<Output = Result<T>>,
{
    let first = access(None).await?;
    let token = RejectedToken::of(first.api_key.expose());
    match ask(first).await {
        Err(error) if unauthorized(&error) => ask(access(Some(token)).await?).await,
        learned => learned,
    }
}

/// The picker and the agent must agree on what each model can see.
pub async fn models(
    provider: Provider,
    access: &AuthContext,
    http: &DynHttpClient,
) -> Result<Vec<ModelChoice>> {
    match provider {
        Provider::ChatGpt => chatgpt::models(access, http).await,
        // Model discovery is not available on every plan. Use the same
        // built-in choices for the picker, agent and cloud subagents.
        Provider::Claude => Ok(claude::list_models(access.api_key.expose(), http)
            .await
            .unwrap_or_else(|_| claude::models())),
        Provider::Copilot => copilot::list_models(access, http).await,
    }
}

/// A model the agent can ask.
#[derive(Clone)]
pub struct RunModel<T> {
    pub tokens: T,
    pub http: DynHttpClient,
    pub model: String,
    pub run_id: String,
    pub effort: Option<String>,
    /// Private to this machine, never part of a run's history.
    pub log: Option<PathBuf>,
}

/// What came of asking the model.
pub enum Reply {
    /// The finished turn and the reason each rejected call must not run.
    Whole {
        turn: Event,
        rejected: BTreeMap<String, &'static str>,
    },
    /// The user stopped it, having read this much.
    Stopped(String),
}

pub(crate) type ModelStream = Result<Streamed<Completion>, Box<ProviderError>>;

/// What there is to tell while the model writes its reply.
pub enum Heard {
    Live(Live),
    /// It looked at the web. Unlike the text, that happened even if the
    /// reply has to be asked for again.
    Browsed(Browse),
}

impl<T> RunModel<T> {
    pub fn provider(&self) -> Provider {
        Provider::for_model(&self.model)
    }

    /// Apply the active model's capabilities, even if the run last used a
    /// different subscription or the picker had not yet loaded its list.
    pub fn configure(
        &self,
        request: CompletionRequest,
        models: &[ModelChoice],
    ) -> CompletionRequest {
        match self.provider() {
            Provider::ChatGpt => {
                let effort = effort_for(models, &self.model, self.effort.as_deref());
                let listed = models.iter().find(|m| m.id == self.model);
                let levels = listed.map_or(&[][..], |choice| &choice.levels);
                chatgpt::configure(request, effort.as_deref(), levels)
            }
            Provider::Claude => {
                let fallback;
                let choice = match models.iter().find(|m| m.id == self.model) {
                    Some(choice) => choice,
                    None => {
                        fallback = claude::unlisted(&self.model);
                        &fallback
                    }
                };
                claude::messages::configure(choice, self.effort.as_deref(), request)
            }
            Provider::Copilot => {
                copilot::configure(request, &self.model, self.effort.as_deref(), models)
            }
        }
    }
}

impl<T: Tokens> RunModel<T> {
    /// Ask for the next turn, passing on the text as it is written. A reply
    /// is saved only once whole, so a failed attempt can simply start over.
    pub async fn ask(
        &self,
        mut request: CompletionRequest,
        cancel: &CancellationToken,
        heard: impl Fn(Heard) + Send + Sync,
    ) -> Result<Reply> {
        let provider = Provider::for_model(&self.model);
        let mut retries = 0;
        let mut rejected = None;
        let mut refreshed = false;
        loop {
            let access = self
                .tokens
                .access_token(provider, rejected.take())
                .await
                .with_context(|| format!("could not get a {} access token", provider.name()))?;
            let http = self.http.clone();
            let stream = match provider {
                Provider::ChatGpt => chatgpt::stream(&access, &self.model, http, request.clone()),
                Provider::Copilot => copilot::stream(&access, &self.model, http, request.clone()),
                Provider::Claude => claude::messages::stream(
                    &access,
                    &self.model,
                    &self.run_id,
                    http,
                    request.clone(),
                ),
            };
            let mut text = String::new();
            let attempt = attempt(stream, &mut text, &heard);
            let error = tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(Reply::Stopped(text)),
                reply = attempt => match reply {
                    Ok(reply) => return Ok(reply),
                    Err(error) => error,
                },
            };
            let failure = Failure::new(&error);
            failure.log(self, "model").await;
            if error.provider_response_status() == Some(http::StatusCode::UNAUTHORIZED) {
                anyhow::ensure!(
                    !refreshed,
                    "{} rejected the refreshed sign-in. Sign in again.",
                    provider.name()
                );
                rejected = Some(RejectedToken::of(access.api_key.expose()));
                refreshed = true;
                heard(Heard::Live(Live::Restart));
                continue;
            }
            if provider == Provider::ChatGpt {
                if let Some(reason) = chatgpt::limit_reached(&error) {
                    anyhow::bail!(reason);
                }
            } else if provider == Provider::Claude {
                if claude::messages::rejected(&failure, &mut request)? {
                    continue;
                }
                if let Some(reason) = claude::messages::limit_reached(&error) {
                    anyhow::bail!(reason);
                }
            } else if error.provider_response_status() == Some(http::StatusCode::BAD_REQUEST)
                && (failure.why.contains("context_management")
                    || failure.why.contains("compact_threshold"))
                && request
                    .additional_params
                    .as_mut()
                    .and_then(serde_json::Value::as_object_mut)
                    .and_then(|params| params.remove("context_management"))
                    .is_some()
            {
                // Some Copilot deployments reject native compaction. The
                // agent can still condense the turn from its saved events.
                continue;
            }
            let wait = match provider {
                Provider::ChatGpt | Provider::Copilot => chatgpt::retry_delay(&error, retries),
                Provider::Claude => claude::messages::retry_delay(&error, retries),
            };
            let Some(wait) = wait else {
                // The provider error can include the entire response. A run
                // stores this message and shares it with other clients.
                if provider != Provider::ChatGpt {
                    let name = provider.name();
                    if provider == Provider::Copilot
                        && (error.report().is_context_overflow()
                            || failure.code() == Some("context_length_exceeded"))
                    {
                        return Err(copilot::Full.into());
                    }
                    if provider == Provider::Copilot
                        && failure.why.contains("image")
                        && error.provider_response_status() == Some(http::StatusCode::BAD_REQUEST)
                    {
                        anyhow::bail!("GitHub Copilot rejected the image input.");
                    }
                    if error.report().is_context_overflow() {
                        anyhow::bail!(
                            "The conversation exceeds {name}'s context window. Start a shorter run."
                        );
                    }
                    if let Some(status) =
                        error.provider_response_status().filter(|s| !s.is_success())
                    {
                        anyhow::bail!("{name} request failed ({status}).");
                    }
                    anyhow::bail!("{name} did not return a complete response.");
                }
                anyhow::bail!(chatgpt::failed(&error));
            };
            retries += 1;
            heard(Heard::Live(Live::Restart));
            tokio::select! {
                () = cancel.cancelled() => return Ok(Reply::Stopped(String::new())),
                () = tokio::time::sleep(wait) => {}
            }
        }
    }
}

async fn attempt(
    stream: ModelStream,
    text: &mut String,
    heard: &(impl Fn(Heard) + Sync),
) -> Result<Reply, Box<ProviderError>> {
    let mut stream = stream?;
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
                if let Some(step) =
                    chatgpt::browsed(&item.item).or_else(|| claude::messages::browsed(&item.item))
                {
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
    // A stream can end cleanly with a refusal or a failed turn. In particular
    // neither its tool calls nor a partial reviewer verdict may take effect.
    let stop = response.stop();
    if stop.is_failure() {
        return Err(Box::new(ProviderError::Response(
            "The model did not complete the turn.".into(),
        )));
    }
    let paused = response.origin.provider == rig_core::providers::anthropic::PROVIDER_NAME
        && response.raw["stop_reason"] == "pause_turn";
    if paused && (response.choice.is_empty() || response.tool_calls().next().is_some()) {
        return Err(Box::new(ProviderError::Response(
            "Invalid paused turn.".into(),
        )));
    }
    // A cut-off call can also have invalid JSON. Answer it only once, and
    // leave any completed calls in the same reply for the agent to run.
    let invalid = response
        .tool_calls()
        .filter(|call| call.function.invalid_arguments.is_some());
    let mut rejected = BTreeMap::new();
    for call in response.cut_off_calls().chain(invalid) {
        let why = match (&stop, call.function.name.as_str()) {
            (StopReason::Length, "apply_patch" | "shell" | "monitor") => {
                "The reply reached its output limit, so this call did not run. Split the work into \
                 smaller calls, one per reply. For file edits, use smaller patches and update the \
                 file in place instead of deleting it first."
            }
            (StopReason::Length, _) => {
                "The reply reached its output limit, so this call did not run. Split the work into \
                 smaller calls, one per reply."
            }
            _ => "This call did not run because its arguments were not a valid JSON object.",
        };
        rejected.insert(call.id.to_string(), why);
    }
    Ok(Reply::Whole {
        turn: Event::Assistant {
            paused,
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
                cached_input_tokens: response.usage.cached_input_tokens.unwrap_or(0),
                reasoning_tokens: response.usage.reasoning_tokens.unwrap_or(0),
            },
            compacted: response.choice.iter().any(|block| {
                matches!(block, AssistantContent::Opaque(item) if item.replay && item.kind() == Some("compaction"))
            }),
            native: response
                .message()
                .and_then(|message| serde_json::to_value(message).ok())
                .unwrap_or_default(),
        },
        rejected,
    })
}

/// The HTTP client every request shares.
pub fn http() -> Result<DynHttpClient> {
    // A 307 or 308 can forward the entire POST body, including OAuth
    // credentials, even if Authorization is stripped on a change of origin.
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    Ok(DynHttpClient::new(rig_reqwest::ReqwestClient::from(client)))
}

/// Read the allowance from the issuer of the selected subscription, with the
/// access tokens that `access` gives.
pub async fn limits<F: Future<Output = Result<AuthContext>>>(
    provider: Provider,
    access: impl Fn(Option<RejectedToken>) -> F,
    http: &DynHttpClient,
) -> Result<Allowance> {
    match provider {
        Provider::ChatGpt => asked(access, async |a| chatgpt::limits(&a, http).await).await,
        Provider::Claude => {
            asked(access, async |a| {
                Ok(claude::limits(a.api_key.expose(), http).await?.into())
            })
            .await
        }
        // Do not request or renew a model session for an account-only API.
        Provider::Copilot => {
            anyhow::bail!("Only the owner of the Copilot sign-in can check usage.")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_is_called_by_how_long_it_is() {
        for (minutes, name) in [
            (Some(300), "5 hours"),
            (Some(299), "5 hours"),
            (Some(10_080), "Week"),
            (Some(10_081), "Week"),
            (Some(1_440), "Day"),
            (Some(4_320), "3 days"),
            (Some(43_800), "Month"),
            (Some(525_600), "Year"),
            (Some(120), "2 hours"),
            (Some(90), "90 minutes"),
            (None, "Plan"),
        ] {
            assert_eq!(window_name(minutes), name);
        }
    }

    #[test]
    fn what_is_left_names_each_limit_and_says_when_credits_are_used() {
        let window = |minutes, used_percent| Window {
            minutes,
            used_percent,
            resets_at: None,
        };
        let mut left = Allowance {
            limits: Limits {
                windows: vec![window(Some(300), 40.0)],
                ..Limits::default()
            },
            named: vec![
                ("Fast model".into(), window(Some(10_080), 5.0)),
                ("Monthly credits".into(), window(None, 32.0)),
            ],
            credits: Some("12 credits left.".into()),
            why: None,
        };
        let names: Vec<String> = left.windows().map(|(name, _)| name).collect();
        assert_eq!(names, ["5 hours", "Fast model · Week", "Monthly credits"]);
        assert_eq!(left.credits_left().unwrap(), "12 credits left.");
        assert_eq!(left.reached(), None);
        left.limits.windows[0].used_percent = 100.0;
        assert_eq!(
            left.credits_left().unwrap(),
            "12 credits left. Runs use them until the limit resets."
        );
        // Not if something else holds everything up.
        left.limits.reached = true;
        assert_eq!(left.credits_left().unwrap(), "12 credits left.");
        assert_eq!(left.reached().unwrap(), "The limit is reached.");
        left.limits.windows[0].resets_at = Some(1_700_000_000);
        assert!(left.reached().unwrap().contains("It resets at "));
        left.why = Some("Your plan ended.".into());
        assert_eq!(left.reached().unwrap(), "Your plan ended.");
    }

    #[test]
    fn there_is_a_way_back_to_an_account_whose_list_did_not_come_through() {
        let both = ByProvider::new(|p| p != Provider::Copilot);
        let mut listed = claude::models();
        let offered = choices(&listed, &both, claude::DEFAULT_MODEL);
        assert_eq!(offered[0].id, Provider::ChatGpt.default_model());
        assert_eq!(offered[1..], listed);

        let gpt = ModelChoice {
            id: "gpt-test".into(),
            ..ModelChoice::default()
        };
        listed.push(gpt.clone());
        assert_eq!(choices(&listed, &both, "gpt-test"), listed);
        let only = ByProvider::new(|provider| provider == Provider::Claude);
        let offered = choices(&listed, &only, claude::DEFAULT_MODEL);
        assert_eq!(offered, claude::models());
        let offered = choices(&[gpt], &both, "gpt-test");
        assert_eq!(offered[1..], claude::models());

        // One that is in use is there, though neither account lists it.
        let offered = choices(&listed, &both, "gpt-own");
        assert_eq!((&*offered[0].id, &*offered[0].name), ("gpt-own", "gpt-own"));
        assert_eq!(offered[1..], listed);
    }

    #[test]
    fn levels_have_plain_names() {
        let names = ["low", "medium", "xhigh", "none", "deep_think"].map(level_name);
        assert_eq!(names, ["Low", "Medium", "Extra high", "None", "Deep think"]);
    }

    #[test]
    fn only_a_level_that_the_provider_says_is_shown_when_none_is_chosen() {
        let mut choice = ModelChoice {
            id: "gpt-test".into(),
            default_level: Some("medium".into()),
            ..ModelChoice::default()
        };
        assert_eq!(choice.usual_effort(), Some("medium"));
        choice.id = "claude-test".into();
        assert_eq!(choice.usual_effort(), None);
    }
}
