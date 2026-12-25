//! A menu belongs to a sign-in, not just to a provider. The Mac and the
//! server can be signed in to different accounts on the same plan.

use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use rig_core::http_client::DynHttpClient;
use rig_core::providers::auth::AuthContext;
use tokio::sync::Mutex;

use super::{ModelChoice, effort_for, models};
use crate::{ByProvider, Provider, RejectedToken, claude};

const FRESH: Duration = Duration::from_secs(300);

struct List {
    at: Instant,
    key: RejectedToken,
    account: Option<String>,
    choices: Vec<ModelChoice>,
}

pub struct Catalog {
    http: DynHttpClient,
    lists: ByProvider<Mutex<Option<List>>>,
}

impl Catalog {
    pub fn new(http: DynHttpClient) -> Self {
        Self {
            http,
            lists: ByProvider::default(),
        }
    }

    /// A failed lookup must not hide the other subscription's choices.
    pub async fn list<F: Future<Output = Result<AuthContext>>>(
        &self,
        available: &ByProvider<bool>,
        refresh: bool,
        access: impl Fn(Provider) -> F,
    ) -> Result<Vec<ModelChoice>> {
        ensure!(
            available.chatgpt || available.claude,
            "sign in to list models"
        );
        let read = async |provider| {
            if !available[provider] {
                return Ok(Vec::new());
            }
            self.provider(provider, refresh, access(provider)).await
        };
        let (chatgpt, claude) =
            tokio::join!(biased; read(Provider::ChatGpt), read(Provider::Claude));
        let choices = match (chatgpt, claude) {
            (Ok(mut chatgpt), Ok(claude)) => {
                chatgpt.extend(claude);
                chatgpt
            }
            (Ok(list), Err(_)) | (Err(_), Ok(list)) if !list.is_empty() => list,
            (Err(error), _) | (_, Err(error)) => return Err(error),
        };
        ensure!(!choices.is_empty(), "no models were listed");
        Ok(choices)
    }

    pub async fn provider(
        &self,
        provider: Provider,
        refresh: bool,
        access: impl Future<Output = Result<AuthContext>>,
    ) -> Result<Vec<ModelChoice>> {
        let mut listed = self.lists[provider].lock().await;
        let access = access.await?;
        let key = RejectedToken::of(access.api_key.expose());
        // A ChatGPT token can be used with different account headers.
        if listed
            .as_ref()
            .is_some_and(|list| list.key != key || list.account != access.account_id)
        {
            *listed = None;
        }
        if !refresh
            && let Some(list) = &*listed
            && !list.choices.is_empty()
            && list.at.elapsed() < FRESH
        {
            return Ok(list.choices.clone());
        }
        let choices = models(provider, &access, &self.http).await?;
        *listed = Some(List {
            at: Instant::now(),
            key,
            account: access.account_id,
            choices: choices.clone(),
        });
        Ok(choices)
    }

    /// Starting a run must not wait for discovery. Its first request checks
    /// the level again against the active model.
    pub fn effort(&self, model: &str, wanted: Option<&str>) -> Option<String> {
        let provider = Provider::for_model(model);
        let listed = self.lists[provider].try_lock().ok();
        match listed.as_deref().and_then(Option::as_ref) {
            Some(list) => effort_for(&list.choices, model, wanted),
            None if provider == Provider::Claude => effort_for(&claude::models(), model, wanted),
            None => wanted.map(Into::into),
        }
    }
}
