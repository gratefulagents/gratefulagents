//! A local sign-in. A refresh token is kept by exactly one machine at a
//! time. The same handover protocol applies to all providers.

use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use rig_core::http_client::DynHttpClient;
use rig_core::providers::auth::{AuthContext, FileTokenStore, TokenStore};
use serde::{Deserialize, Serialize};

use crate::chatgpt::{SignInMethod, SignInPrompt, SignedOut};
use crate::{Provider, RejectedToken, chatgpt, claude, copilot};

#[derive(Clone)]
pub struct Login {
    provider: Provider,
    store: FileTokenStore,
    http: DynHttpClient,
}

impl Login {
    pub fn open(provider: Provider, dir: impl Into<PathBuf>, http: DynHttpClient) -> Self {
        Self {
            provider,
            store: FileTokenStore::new(dir),
            http,
        }
    }

    pub fn provider(&self) -> Provider {
        self.provider
    }

    fn key(&self) -> &'static str {
        self.provider.key()
    }

    fn pending_key(&self) -> &'static str {
        match self.provider {
            Provider::ChatGpt => "chatgpt-handover",
            Provider::Claude => "claude-handover",
            Provider::Copilot => "copilot-handover",
        }
    }

    pub async fn sign_in(
        &self,
        method: SignInMethod,
        prompt: impl Fn(SignInPrompt) + Send + Sync + 'static,
    ) -> Result<()> {
        match self.provider {
            Provider::ChatGpt => {
                chatgpt::sign_in(self.store.clone(), &self.http, method, prompt).await
            }
            Provider::Claude => anyhow::bail!("Use a Claude sign-in code for this account."),
            Provider::Copilot => {
                let credential = copilot::sign_in(&self.http, prompt).await?;
                let _held = self.store.lock(self.key()).await.map_err(store)?;
                self.save(&credential).await
            }
        }
    }

    /// A label for the settings window, never a credential or an auth decision.
    pub async fn account_label(&self) -> Result<Option<String>> {
        let Some(record) = self.read(self.key()).await? else {
            return Ok(None);
        };
        let email = record.id_token.as_deref().and_then(id_email);
        Ok(email.or_else(|| account_label(record.account_id.as_deref()?)))
    }

    pub async fn complete_claude(&self, pending: claude::SignIn, code: &str) -> Result<()> {
        ensure!(
            self.provider == Provider::Claude,
            "Expected a Claude sign-in."
        );
        let _held = self.store.lock(self.key()).await.map_err(store)?;
        let credential = pending.complete(&self.http, code).await?;
        self.save(&credential).await
    }

    /// Ask before each call. Re-read under the same lock as handover, so
    /// concurrent calls never spend the same refresh token.
    pub async fn access_token(&self) -> Result<AuthContext> {
        self.access_after(None).await
    }

    pub async fn access_after(&self, rejected: Option<RejectedToken>) -> Result<AuthContext> {
        if self.provider == Provider::ChatGpt {
            // A refresh spends the refresh token, so it goes on to the end
            // even if the caller gives up, or the new one would be lost.
            let login = self.clone();
            return tokio::spawn(async move { login.chatgpt_access(rejected).await }).await?;
        }
        let _held = self.store.lock(self.key()).await.map_err(store)?;
        let name = self.provider.name();
        let mut record = self
            .read(self.key())
            .await?
            .with_context(|| format!("Sign in to {name} first."))?;
        let access = record
            .access_token
            .as_deref()
            .filter(|a| !a.trim().is_empty());
        let refused = access.is_some_and(|a| rejected.is_some_and(|bad| bad.matches(a)));
        // A rejected Copilot session must not be used again, even if the
        // server is down or GitHub returns the same cached token.
        if self.provider == Provider::Copilot && refused {
            record.expires_at = Some(0);
            self.save(&record).await?;
        }
        let expires = record.expires_at.unwrap_or_default();
        let usable = || !refused && expires > jiff::Timestamp::now().as_second();
        let context = |token: &str| AuthContext {
            api_key: token.to_owned().into(),
            account_id: record.account_id.clone(),
            api_base: None,
        };
        let refresh = record
            .refresh_token
            .as_deref()
            .filter(|r| !r.trim().is_empty());
        // Refresh two minutes early. An access-only copy can be used until
        // its expiry while the server is unavailable.
        if let Some(token) = access
            && usable()
            && (expires > jiff::Timestamp::now().as_second() + 120 || refresh.is_none())
        {
            return Ok(context(token));
        }
        let refresh =
            refresh.with_context(|| format!("The {name} sign-in has expired. Sign in again."))?;
        let result = match self.provider {
            Provider::Claude => {
                claude::refresh(&self.http, refresh, record.account_id.as_deref()).await
            }
            Provider::Copilot => {
                let refused = access.filter(|_| expires == 0).map(RejectedToken::of);
                copilot::refresh(&self.http, refresh, refused.or(rejected)).await
            }
            Provider::ChatGpt => unreachable!("handled above"),
        };
        match result {
            Ok(updated) => {
                self.save(&updated).await?;
                Ok(AuthContext {
                    api_key: updated.access_token.into(),
                    account_id: updated.account_id,
                    api_base: None,
                })
            }
            Err(error) if error.is::<claude::Refused>() || error.is::<copilot::Refused>() => {
                self.store.delete(self.key()).await.map_err(store)?;
                Err(error)
            }
            Err(error) => {
                // A temporary failure does not invalidate an unexpired token.
                if let Some(token) = access
                    && usable()
                {
                    return Ok(context(token));
                }
                if refused && expires > jiff::Timestamp::now().as_second() {
                    record.expires_at = Some(0);
                    self.store
                        .save(self.key(), &serde_json::to_string(&record)?)
                        .await
                        .map_err(store)?;
                }
                Err(error)
            }
        }
    }

    /// As Codex does it (codex-rs/login/src/auth/manager.rs): refresh a few
    /// minutes early, and use what is left of a token if that fails.
    async fn chatgpt_access(&self, rejected: Option<RejectedToken>) -> Result<AuthContext> {
        const EARLY: i64 = 5 * 60;
        let _held = self.store.lock(self.key()).await.map_err(store)?;
        let mut record = self
            .read(self.key())
            .await?
            .context("Sign in to ChatGPT first.")?;
        let token = record.access_token.clone().unwrap_or_default();
        if rejected.is_some_and(|bad| bad.matches(&token)) {
            // Nothing here uses it again, even if no new one can be had now.
            record.expires_at = Some(0);
            self.save(&record).await?;
        }
        let left = record.expires_at.unwrap_or_default() - chatgpt::now();
        let account_id = record
            .account_id
            .clone()
            .or_else(|| chatgpt::account_of(record.id_token.as_deref()))
            .or_else(|| chatgpt::account_of(Some(&token)));
        let kept = AuthContext {
            api_key: token.into(),
            account_id,
            api_base: None,
        };
        let whole = record.whole();
        // One from a server cannot be refreshed here, and works to its end.
        if left > EARLY || (left > 0 && whole.is_none()) {
            return Ok(kept);
        }
        match chatgpt::refresh(&self.http, whole.context(chatgpt::Refused)?).await {
            Ok(new) => {
                self.save(&new).await?;
                Ok(AuthContext {
                    api_key: new.access_token.into(),
                    account_id: new.account_id,
                    api_base: None,
                })
            }
            Err(error) if error.is::<chatgpt::Refused>() => {
                self.store.delete(self.key()).await.map_err(store)?;
                Err(error)
            }
            Err(_) if left > 0 => Ok(kept),
            Err(error) => Err(error),
        }
    }

    /// `record`, whole or not, in place of the sign-in here.
    async fn save(&self, record: &impl Serialize) -> Result<()> {
        let text = serde_json::to_string(record)?;
        self.store.save(self.key(), &text).await.map_err(store)
    }

    /// Whether there is a sign-in here that works.
    pub fn is_signed_in(&self) -> bool {
        if self.provider == Provider::Claude {
            return self.is_kept();
        }
        std::fs::read(self.store.path(self.key()))
            .ok()
            .and_then(|text| serde_json::from_slice::<Record>(&text).ok())
            .is_some_and(|record| {
                record.expires_at.unwrap_or_default() > chatgpt::now() || record.whole().is_some()
            })
    }

    /// Whether anything of a sign-in is here, if only an access token from a
    /// server that has run out. That helps no one once the server is gone.
    pub fn is_kept(&self) -> bool {
        self.store.path(self.key()).exists()
    }

    /// Only ChatGPT also attempts revocation.
    pub async fn sign_out(&self) -> Result<SignedOut> {
        if self.provider == Provider::ChatGpt {
            return self.chatgpt_sign_out().await;
        }
        let present = self.is_signed_in();
        self.forget().await?;
        Ok(if present {
            SignedOut::Forgotten { revoked: Ok(()) }
        } else {
            SignedOut::NotSignedIn
        })
    }

    /// Forgotten here first, so that it is gone even if OpenAI does not
    /// answer. A server's access token is not revoked: runs there use it.
    async fn chatgpt_sign_out(&self) -> Result<SignedOut> {
        let held = self.store.lock(self.key()).await.map_err(store)?;
        if !self.is_kept() {
            return Ok(SignedOut::NotSignedIn);
        }
        // One that cannot be read is forgotten all the same.
        let whole = self.whole().await.ok().flatten();
        self.forget_held().await?;
        drop(held);
        let revoked = match whole {
            Some(whole) => chatgpt::revoke(&self.http, &whole.refresh_token).await,
            None => Ok(()),
        };
        Ok(SignedOut::Forgotten {
            revoked: revoked.map_err(|error| error.to_string()),
        })
    }

    /// The sign-in kept here if it is whole, so it refreshes itself here.
    pub async fn whole(&self) -> Result<Option<Credential>> {
        Ok(self.read(self.key()).await?.and_then(Record::whole))
    }

    /// The sign-in being handed to a server, until [`Login::handed`] or
    /// [`Login::take_back`].
    pub async fn handing(&self) -> Result<Option<Credential>> {
        Ok(self.read(self.pending_key()).await?.and_then(Record::whole))
    }

    /// Start handing the whole sign-in to a server, which refreshes it from
    /// then on: a refresh token is used once, so only one place may. Only
    /// the access token stays here, and the rest waits apart until the
    /// server is known to have it. A refresh already under way here
    /// finishes first. None if there is no whole sign-in here.
    pub async fn hand_over(&self) -> Result<Option<Credential>> {
        let _held = self.store.lock(self.key()).await.map_err(store)?;
        let Some(text) = self.store.load(self.key()).await.map_err(store)? else {
            return Ok(None);
        };
        let record: Record = serde_json::from_str(&text)?;
        let Some(whole) = record.clone().whole() else {
            return Ok(None);
        };
        self.store
            .save(self.pending_key(), &text)
            .await
            .map_err(store)?;
        let access = serde_json::to_string(&record.access_only())?;
        self.store.save(self.key(), &access).await.map_err(store)?;
        Ok(Some(whole))
    }

    /// The server has the sign-in that was being handed over, so it is
    /// forgotten here.
    pub async fn handed(&self) -> Result<()> {
        self.store.delete(self.pending_key()).await.map_err(store)
    }

    /// The server surely did not get the sign-in being handed over, so it is
    /// kept here again, unless a newer whole one took its place meanwhile.
    pub async fn take_back(&self) -> Result<()> {
        let _held = self.store.lock(self.key()).await.map_err(store)?;
        let Some(text) = self.store.load(self.pending_key()).await.map_err(store)? else {
            return Ok(());
        };
        if self.whole().await?.is_none() {
            self.store.save(self.key(), &text).await.map_err(store)?;
        }
        self.store.delete(self.pending_key()).await.map_err(store)
    }

    /// Keep `access`, from the server that keeps the sign-in, for when it
    /// cannot be reached. Never in place of a whole sign-in.
    pub async fn keep_access(&self, access: &AuthContext, expires_at: i64) -> Result<()> {
        let _held = self.store.lock(self.key()).await.map_err(store)?;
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
        self.store.save(self.key(), &text).await.map_err(store)
    }

    /// Forget every sign-in here, whole or not, and one being handed over,
    /// without revoking them: a server may be using them.
    pub async fn forget(&self) -> Result<()> {
        let _held = self.store.lock(self.key()).await.map_err(store)?;
        self.forget_held().await
    }

    async fn forget_held(&self) -> Result<()> {
        self.store.delete(self.key()).await.map_err(store)?;
        self.store.delete(self.pending_key()).await.map_err(store)
    }

    async fn read(&self, key: &str) -> Result<Option<Record>> {
        let text = self.store.load(key).await.map_err(store)?;
        Ok(text.map(|text| serde_json::from_str(&text)).transpose()?)
    }
}

fn store(error: rig_core::error::BoxError) -> anyhow::Error {
    anyhow::Error::from_boxed(error).context("could not use the stored sign-in")
}

fn safe_email(text: &str) -> bool {
    let Some((name, domain)) = text.split_once('@') else {
        return false;
    };
    text.len() <= 254
        && !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
        && domain.contains('.')
        && domain.split('.').all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn id_email(token: &str) -> Option<String> {
    let claims = chatgpt::claims(token)?;
    let email = claims["email"].as_str()?;
    safe_email(email).then(|| email.to_owned())
}

/// Shared logins may only report an opaque account ID. Show its suffix.
pub fn account_label(id: &str) -> Option<String> {
    if safe_email(id) {
        return Some(id.to_owned());
    }
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        return None;
    }
    let suffix = &id[id.len().saturating_sub(6)..];
    let prefix = if id.len() > 6 { "…" } else { "" };
    Some(format!("Account {prefix}{suffix}"))
}

/// A whole sign-in, its refresh token included, as it is handed to
/// the server that keeps it.
#[derive(Clone, PartialEq, Eq, Serialize)]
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

/// Issuers send OAuth failures in several shapes. Only a
/// definitive rejection ends the sign-in. Never echo a provider's body.
pub fn refresh_refused(status: http::StatusCode, body: &str) -> bool {
    use serde_json::Value;
    if status == http::StatusCode::UNAUTHORIZED {
        return true;
    }
    if !status.is_client_error() {
        return false;
    }
    let body: Value = serde_json::from_str(body).unwrap_or_default();
    [
        &body["error"],
        &body["error"]["code"],
        &body["error"]["type"],
        &body["code"],
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .any(|code| match code.to_ascii_lowercase().as_str() {
        "refresh_token_expired" | "refresh_token_reused" | "refresh_token_invalidated" => true,
        "invalid_grant" => status == http::StatusCode::BAD_REQUEST,
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use rig_core::test_utils::SequencedHttpClient;

    #[tokio::test]
    async fn account_labels_are_local_and_never_display_a_token() {
        let home = tempfile::tempdir().unwrap();
        let http = SequencedHttpClient::default();
        let login = Login::open(
            Provider::ChatGpt,
            home.path(),
            DynHttpClient::new(http.clone()),
        );
        let record = home.path().join("chatgpt.json");
        let save = |email| {
            let payload = URL_SAFE_NO_PAD.encode(serde_json::json!({"email":email}).to_string());
            let data = serde_json::json!({
                "id_token": format!("e30.{payload}.sig"), "access_token":"private",
                "refresh_token":"private", "account_id":"acct_123456"
            });
            std::fs::write(&record, data.to_string()).unwrap();
        };
        assert!(login.account_label().await.unwrap().is_none());
        save("person@example.invalid");
        assert_eq!(
            login.account_label().await.unwrap().as_deref(),
            Some("person@example.invalid")
        );
        save("not an email\nprivate");
        assert_eq!(
            login.account_label().await.unwrap().as_deref(),
            Some("Account …123456")
        );
        assert!(account_label("Bearer private").is_none());
        assert!(account_label("e30.abc.sig").is_none());
        assert!(http.requests().is_empty());
    }
}
