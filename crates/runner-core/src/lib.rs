//! The agent: our loop, its tools, and the model behind it.
//!
//! The agent reaches the rest of the system only through [`Store`] and
//! [`Tokens`]. On a laptop both are the desktop app's own database and
//! sign-in; in a pod both will be calls to the server. Nothing in here may
//! assume which.

pub mod agent;
pub mod changes;
pub mod chatgpt;
pub mod claude;
pub mod commands;
pub mod computer;
pub mod connectors;
pub mod copilot;
pub mod event;
pub mod github;
pub mod login;
pub mod mcp;
pub mod model;
pub mod pack;
pub mod page;
pub mod past;
pub mod patch;
pub mod picture;
pub mod plan;
pub mod project;
pub mod prompts;
mod provider;
pub mod public;
pub mod review;
pub mod rules;
pub mod sandbox;
pub mod setup;
pub mod skills;
pub mod subagents;
pub mod told;
pub mod tools;
pub mod words;

use std::future::Future;
use std::sync::Arc;

use anyhow::Result;
use rig_core::http_client::DynHttpClient;
use rig_core::providers::auth::AuthContext;

use event::{Event, Image, Live, Outcome};
use picture::Picture;
pub use provider::{ByProvider, Provider};

/// One run's saved state, as its agent sees it. The agent is the only writer
/// of a run's events, so their order is the order things happened.
pub trait Store: Send + Sync {
    /// An id for this conversation alone, the same whenever it goes on. The
    /// provider finds what it kept of the conversation by it.
    fn id(&self) -> String;

    /// Everything saved so far.
    fn load(&self) -> impl Future<Output = Result<Vec<Event>>> + Send;

    /// Move the user's waiting messages to the end of the saved events, and
    /// return them.
    fn take_inputs(&self) -> impl Future<Output = Result<Vec<Event>>> + Send;

    /// As [`Store::take_inputs`], but only what the user wrote to subagents.
    /// Also returns what goes on waiting for the agent itself.
    fn take_for_subagents(&self) -> impl Future<Output = Result<(Vec<Event>, Vec<Event>)>> + Send;

    /// Return once the user wrote something after this last returned, which
    /// may be never. It may return without that, too.
    fn wrote(&self) -> impl Future<Output = ()> + Send;

    /// Return once the user wants what they wrote to the agent read at once,
    /// not after what it does now. This may be never.
    fn hurried(&self) -> impl Future<Output = ()> + Send;

    /// Save `events` with the `pictures` of their images, all or none.
    fn append(
        &self,
        events: &[Event],
        pictures: &[Picture],
    ) -> impl Future<Output = Result<()>> + Send;

    /// An image that one of the saved events names. None if it was never
    /// saved, which must not keep the run from going on.
    fn picture(&self, image: &Image) -> impl Future<Output = Result<Option<Picture>>> + Send;

    /// End the turn. If it is [`Outcome::Done`] but the user wrote again in
    /// the meantime, nothing ends: those messages are saved and returned, and
    /// the agent carries on with them.
    fn finish(&self, outcome: Outcome) -> impl Future<Output = Result<Vec<Event>>> + Send;

    /// Save `question`, if there is one, and leave the run idle until the user
    /// answers or writes, which starts it again from what is saved. If they
    /// did so in the meantime it does not go idle: those events are saved and
    /// returned, and the agent carries on with them.
    fn wait(&self, question: Option<Event>) -> impl Future<Output = Result<Vec<Event>>> + Send;

    /// Show progress that is not saved. It may be dropped.
    fn live(&self, live: Live);

    /// Only local runs with the Mac app present can offer this.
    fn can_share_window(&self) -> bool {
        false
    }

    /// Offering the window picker alone never offers the whole desktop.
    fn can_share_desktop(&self) -> bool {
        false
    }

    /// A local message can offer on-demand desktop access, with or without control.
    fn automatic_desktop(&self) -> Option<bool> {
        None
    }

    /// Contact the Mac only after the reviewer allowed this exact request.
    fn start_desktop(
        &self,
        _call: &event::Call,
        _model: &str,
    ) -> impl Future<Output = Result<()>> + Send {
        async { anyhow::bail!("Automatic desktop access is unavailable.") }
    }

    /// The window or desktop shared for this turn. Never inherited by a subagent.
    fn window(&self) -> Option<Arc<computer::Window>> {
        None
    }

    /// Return once the user stops the subagent that the call `call_id`
    /// started, which may be never.
    fn subagent_stopped(&self, call_id: &str) -> impl Future<Output = ()> + Send;

    /// What the user and the reviewer have said until now in the run this
    /// agent works for as a subagent. None for the run's own agent.
    fn works_for(&self) -> Option<Arc<Vec<Event>>> {
        None
    }
}

/// Where the agent gets its provider’s access token. Asked before every model
/// call, so a long run outlives any one token.
pub trait Tokens: Send + Sync {
    fn access_token(
        &self,
        provider: Provider,
        rejected: Option<RejectedToken>,
    ) -> impl Future<Output = Result<AuthContext>> + Send;

    /// The agent's own subscription. On the Mac the menu keeps a recent list.
    fn models(
        &self,
        provider: Provider,
        http: &DynHttpClient,
    ) -> impl Future<Output = Result<Vec<model::ModelChoice>>> + Send {
        model::asked(
            move |rejected| self.access_token(provider, rejected),
            move |access| async move { model::models(provider, &access, http).await },
        )
    }

    /// Choices for delegation. A pod can list another subscription's models
    /// without being allowed to get its access token.
    fn other_models(
        &self,
        _provider: Provider,
        _http: &DynHttpClient,
    ) -> impl Future<Output = Result<Vec<model::ModelChoice>>> + Send {
        async { Ok(Vec::new()) }
    }
}

/// A fingerprint of the access token the provider just refused. A second
/// caller reporting the same refusal must not rotate a new token again.
/// Only this digest goes back to the server, never a bearer credential.
#[derive(Clone, Copy, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
pub struct RejectedToken([u8; 32]);

impl RejectedToken {
    pub fn of(token: &str) -> Self {
        use sha2::{Digest, Sha256};
        Self(Sha256::digest(token.as_bytes()).into())
    }

    pub fn matches(self, token: &str) -> bool {
        self == Self::of(token)
    }
}
