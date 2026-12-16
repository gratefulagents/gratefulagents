//! Each provider’s sign-in: kept sealed, and refreshed here only, one refresh at
//! a time across every copy.
//!
//! Refresh tokens work once. A refresh holds the login row's lock
//! from before it asks the provider until the answer is saved, in one
//! transaction, so no two copies spend the same token. Once begun it runs to
//! its end, whether its caller hangs up or the server is told to stop. If
//! this server dies after the provider answers and before that commits, the new
//! tokens are lost with it and the old refresh token is spent: the next
//! refresh is refused, and the sign-in ends, so the user signs in again.
//! Nothing can close that window, which is one UPDATE long; this keeps it
//! that short, and never tries a refused token again.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use api::{AccessToken, Code, Error, LoginStatus, PushLogin, Result};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use runner_core::{Provider, RejectedToken, claude};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgExecutor, PgPool};
use tracing::{error, info, warn};

use crate::runs::{begin, commit};
use crate::seal::{Sealer, TokenKey};
use crate::{cause, db, digest};

/// Refresh once fewer seconds than this are left, so that a token handed
/// out works for at least another minute, whatever the clocks say.
const FRESH_FOR: i64 = 300;
/// Codex's, which the desktop signs in as.
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub(crate) const REFRESH_TIME: Duration = Duration::from_secs(30);
/// How long after a refresh fails before this copy tries the same token
/// again.
const TRY_AGAIN: Duration = Duration::from_secs(10);
const REVOKE_TIME: Duration = Duration::from_secs(10);

pub(crate) struct Login {
    provider: Provider,
    http: reqwest::Client,
    refresh_url: String,
    revoke_url: String,
    sealer: Sealer,
    /// One caller on this copy waits for the row's lock; the rest wait here.
    /// It holds the refresh token that last failed to refresh, by its digest,
    /// and when, so that those waiting do not each try it again at once.
    refreshing: tokio::sync::Mutex<Option<([u8; 32], Instant)>>,
}

/// The login row: the sealed tokens, when the access token expires, and
/// the account.
type Row = (Vec<u8>, Vec<u8>, i64, Option<String>);

/// A sign-in as it is kept. No `Debug`: it holds the tokens.
struct Tokens {
    access: String,
    refresh: String,
    /// Seconds since 1970.
    expires_at: i64,
    account_id: Option<String>,
}

impl Tokens {
    fn is_fresh(&self, rejected: Option<RejectedToken>) -> bool {
        self.expires_at > now() + FRESH_FOR
            && !rejected.is_some_and(|bad| bad.matches(&self.access))
    }

    fn access_token(&self) -> AccessToken {
        AccessToken {
            access_token: self.access.clone(),
            account_id: self.account_id.clone(),
            expires_at: self.expires_at,
        }
    }
}

/// How a refresh failed.
enum Refresh {
    /// The provider refused the refresh token.
    Refused(String),
    /// It may work later.
    Failed(String),
}

impl Login {
    pub(crate) fn new(provider: Provider, endpoint: &str, key: &TokenKey) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            // What is sent holds tokens, so it goes nowhere else.
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let endpoint = endpoint.trim_end_matches('/');
        Ok(Self {
            provider,
            http,
            refresh_url: match provider {
                Provider::ChatGpt => format!("{endpoint}/oauth/token"),
                Provider::Claude => endpoint.to_owned(),
            },
            revoke_url: format!("{endpoint}/oauth/revoke"),
            sealer: Sealer::new(key)?,
            refreshing: tokio::sync::Mutex::new(None),
        })
    }

    pub(crate) async fn status(&self, pool: &PgPool) -> Result<LoginStatus> {
        let account: Option<Option<String>> =
            sqlx::query_scalar("SELECT account_id FROM provider_logins WHERE provider = $1")
                .bind(self.provider.key())
                .fetch_optional(pool)
                .await
                .map_err(db)?;
        Ok(LoginStatus {
            signed_in: account.is_some(),
            account_id: account.flatten(),
        })
    }

    pub(crate) async fn push(&self, pool: &PgPool, login: PushLogin) -> Result<LoginStatus> {
        if login.access_token.trim().is_empty() || login.refresh_token.trim().is_empty() {
            let message = "The sign-in needs both an access token and a refresh token.";
            return Err(Error::new(Code::BadRequest, message));
        }
        let account_id = match self.provider {
            Provider::ChatGpt => login
                .account_id
                .or_else(|| account_of(login.id_token.as_deref()))
                .or_else(|| account_of(Some(&login.access_token))),
            Provider::Claude => login.account_id,
        };
        let tokens = Tokens {
            access: login.access_token,
            refresh: login.refresh_token,
            expires_at: login.expires_at,
            account_id,
        };
        let mut tx = begin(pool).await?;
        self.keep(&mut tx, &tokens).await?;
        // Whoever pushes takes its sign-in back if told that nothing was
        // done, so this says so only when it is certain.
        tx.commit().await.map_err(|error| match db(error) {
            error if error.code == Code::Unavailable => Error::new(
                Code::Internal,
                "The database stopped answering as the sign-in was saved, so it may or may not \
                 have been.",
            ),
            error => error,
        })?;
        info!("kept a new {} sign-in", self.provider.name());
        Ok(LoginStatus {
            signed_in: true,
            account_id: tokens.account_id,
        })
    }

    /// Forget the sign-in, asking for revocation where supported.
    pub(crate) async fn delete(&self, pool: &PgPool) -> Result<()> {
        let mut tx = begin(pool).await?;
        let kept = sqlx::query_as::<_, Row>(
            "SELECT access_token, refresh_token, expires_at, account_id \
             FROM provider_logins WHERE provider = $1 FOR UPDATE",
        )
        .bind(self.provider.key())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some(kept) = kept else {
            return Ok(());
        };
        if self.provider == Provider::ChatGpt {
            match self.open_row(kept) {
                Ok(tokens) => self.revoke(&tokens.refresh).await,
                Err(_) => warn!("forgetting a ChatGPT sign-in this key cannot open, unrevoked"),
            }
        }
        sqlx::query("DELETE FROM provider_logins WHERE provider = $1")
            .bind(self.provider.key())
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        commit(tx).await?;
        info!("forgot the {} sign-in", self.provider.name());
        Ok(())
    }

    /// The access token kept, if it works for at least another minute.
    pub(crate) async fn fresh(
        &self,
        pool: &PgPool,
        rejected: Option<RejectedToken>,
    ) -> Result<Option<AccessToken>> {
        let kept = self.read(pool).await?.filter(|t| t.is_fresh(rejected));
        Ok(kept.map(|tokens| tokens.access_token()))
    }

    /// An access token that works for at least another minute, refreshed
    /// first if need be. Not to be dropped before it is done, which would
    /// lose the tokens the provider returns.
    pub(crate) async fn refreshed(
        &self,
        pool: &PgPool,
        rejected: Option<RejectedToken>,
    ) -> Result<AccessToken> {
        let mut failed = self.refreshing.lock().await;
        if let Some(tokens) = self.read(pool).await?.filter(|t| t.is_fresh(rejected)) {
            return Ok(tokens.access_token());
        }
        let mut tx = begin(pool).await?;
        let kept = sqlx::query_as(
            "SELECT access_token, refresh_token, expires_at, account_id \
             FROM provider_logins WHERE provider = $1 FOR UPDATE",
        )
        .bind(self.provider.key())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some(tokens) = kept.map(|row| self.open_row(row)).transpose()? else {
            return Err(signed_out(&format!(
                "The server has no {} sign-in.",
                self.provider.name()
            )));
        };
        // Another copy refreshed it while this one waited for the lock.
        if tokens.is_fresh(rejected) {
            return Ok(tokens.access_token());
        }
        let spent = digest(&tokens.refresh);
        let recently_failed =
            failed.is_some_and(|(token, at)| token == spent && at.elapsed() < TRY_AGAIN);
        let result = if recently_failed {
            Err(Refresh::Failed("waiting to retry".into()))
        } else {
            self.refresh(&tokens).await
        };
        match result {
            Ok(fresh) => {
                *failed = None;
                self.keep(&mut tx, &fresh).await?;
                commit(tx).await?;
                info!("refreshed the {} sign-in", self.provider.name());
                Ok(fresh.access_token())
            }
            Err(Refresh::Refused(why)) => {
                sqlx::query("DELETE FROM provider_logins WHERE provider = $1")
                    .bind(self.provider.key())
                    .execute(&mut *tx)
                    .await
                    .map_err(db)?;
                commit(tx).await?;
                warn!(
                    "The provider refused to refresh the {} sign-in ({why}), so it is forgotten",
                    self.provider.name()
                );
                Err(signed_out(&format!(
                    "{} no longer accepts the server's sign-in. Sign in again.",
                    self.provider.name()
                )))
            }
            Err(Refresh::Failed(why)) => {
                if !recently_failed {
                    *failed = Some((spent, Instant::now()));
                    warn!(
                        "could not refresh the {} sign-in: {why}",
                        self.provider.name()
                    );
                }
                if self.provider == Provider::Claude {
                    if rejected.is_some_and(|bad| bad.matches(&tokens.access)) {
                        // A 401 invalidates this token on every copy, even
                        // when the issuer cannot refresh it just now.
                        sqlx::query(
                            "UPDATE provider_logins SET expires_at = 0 WHERE provider = $1",
                        )
                        .bind(self.provider.key())
                        .execute(&mut *tx)
                        .await
                        .map_err(db)?;
                        commit(tx).await?;
                    } else if tokens.expires_at > now() + 60 {
                        // Allow a proactive refresh to fail while there is
                        // still a minute of usable access for the caller.
                        return Ok(tokens.access_token());
                    }
                }
                let message = format!(
                    "Could not refresh the {} sign-in just now: {why}",
                    self.provider.name()
                );
                Err(Error::new(Code::Unavailable, message))
            }
        }
    }

    async fn read(&self, executor: impl PgExecutor<'_>) -> Result<Option<Tokens>> {
        let kept = sqlx::query_as(
            "SELECT access_token, refresh_token, expires_at, account_id \
             FROM provider_logins WHERE provider = $1",
        )
        .bind(self.provider.key())
        .fetch_optional(executor)
        .await
        .map_err(db)?;
        kept.map(|row| self.open_row(row)).transpose()
    }

    /// Save `tokens` in place of any sign-in.
    async fn keep(&self, tx: &mut crate::runs::Tx, tokens: &Tokens) -> Result<()> {
        sqlx::query(
            "INSERT INTO provider_logins (provider, access_token, refresh_token, expires_at, account_id) \
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT (provider) DO UPDATE SET \
             access_token = EXCLUDED.access_token, refresh_token = EXCLUDED.refresh_token, \
             expires_at = EXCLUDED.expires_at, account_id = EXCLUDED.account_id",
        )
        .bind(self.provider.key())
        .bind(self.sealer.seal(self.aad(ACCESS), &tokens.access))
        .bind(self.sealer.seal(self.aad(REFRESH), &tokens.refresh))
        .bind(tokens.expires_at)
        .bind(&tokens.account_id)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
        Ok(())
    }

    fn open_row(&self, (access, refresh, expires_at, account_id): Row) -> Result<Tokens> {
        let opened = self
            .sealer
            .open(self.aad(ACCESS), &access)
            .zip(self.sealer.open(self.aad(REFRESH), &refresh));
        let Some((access, refresh)) = opened else {
            error!(
                "the {} sign-in cannot be opened: GRATEFUL_TOKEN_KEY is not the key it was sealed with",
                self.provider.name()
            );
            return Err(signed_out(&format!(
                "The server cannot read its {} sign-in. Sign in again.",
                self.provider.name()
            )));
        };
        Ok(Tokens {
            access,
            refresh,
            expires_at,
            account_id,
        })
    }

    // Bind ciphertext to its provider as well as to the token's purpose.
    // The ChatGPT values predate the second provider and must stay unchanged.
    fn aad<'a>(&self, what: &'a str) -> &'a str {
        match (self.provider, what) {
            (Provider::Claude, ACCESS) => "claude.access_token",
            (Provider::Claude, REFRESH) => "claude.refresh_token",
            _ => what,
        }
    }

    /// Exchange the refresh token with its issuer.
    async fn refresh(&self, tokens: &Tokens) -> Result<Tokens, Refresh> {
        let body = match self.provider {
            Provider::ChatGpt => json!({
                "client_id": CLIENT_ID,
                "grant_type": "refresh_token",
                "refresh_token": tokens.refresh,
            }),
            Provider::Claude => claude::refresh_body(&tokens.refresh),
        };
        let reply = self
            .http
            .post(&self.refresh_url)
            .json(&body)
            .timeout(REFRESH_TIME)
            .send()
            .await
            .map_err(|error| {
                Refresh::Failed(format!(
                    "{} did not answer ({})",
                    self.provider.name(),
                    cause(&error)
                ))
            })?;
        let status = reply.status();
        if !status.is_success() {
            // Never the body itself, which may repeat a token.
            let body = reply.text().await.unwrap_or_default();
            let refused = runner_core::login::refresh_refused(status, &body);
            let why = format!("{} answered {status}", self.provider.name());
            return Err(match refused {
                true => Refresh::Refused(why),
                false => Refresh::Failed(why),
            });
        }
        if self.provider == Provider::Claude {
            let fresh = reply
                .json::<claude::TokenResponse>()
                .await
                .map_err(|_| Refresh::Failed("Claude's answer could not be read".into()))?
                .credential(Some((&tokens.refresh, tokens.account_id.as_deref())))
                .map_err(|_| Refresh::Failed("Claude returned incomplete tokens".into()))?;
            return Ok(Tokens {
                access: fresh.access_token,
                refresh: fresh.refresh_token,
                expires_at: fresh.expires_at,
                account_id: fresh.account_id,
            });
        }
        let fresh: Refreshed = reply
            .json()
            .await
            .map_err(|_| Refresh::Failed("OpenAI's answer could not be read".into()))?;
        let expires_at = claims(&fresh.access_token)
            .and_then(|claims| claims.get("exp")?.as_i64())
            .or_else(|| fresh.expires_in.map(|seconds| now() + seconds))
            // Every token OpenAI gives says when it expires; keep one that
            // does not for an hour.
            .unwrap_or_else(|| now() + 3600);
        let account_id = account_of(fresh.id_token.as_deref())
            .or_else(|| account_of(Some(&fresh.access_token)))
            .or_else(|| tokens.account_id.clone());
        Ok(Tokens {
            refresh: fresh
                .refresh_token
                .unwrap_or_else(|| tokens.refresh.clone()),
            access: fresh.access_token,
            expires_at,
            account_id,
        })
    }

    /// Ask OpenAI to revoke `refresh`, as Codex does when signing out. Its
    /// failing does not keep the sign-in.
    async fn revoke(&self, refresh: &str) {
        let body = json!({
            "token": refresh,
            "token_type_hint": "refresh_token",
            "client_id": CLIENT_ID,
        });
        let sent = self
            .http
            .post(&self.revoke_url)
            .json(&body)
            .timeout(REVOKE_TIME)
            .send()
            .await;
        match sent {
            Ok(reply) if reply.status().is_success() => info!("OpenAI revoked the ChatGPT sign-in"),
            Ok(reply) => warn!(
                "OpenAI did not revoke the ChatGPT sign-in: {}",
                reply.status()
            ),
            Err(error) => warn!(
                "could not ask OpenAI to revoke the ChatGPT sign-in: {}",
                cause(&error)
            ),
        }
    }
}

const ACCESS: &str = "login.access_token";
const REFRESH: &str = "login.refresh_token";

/// OpenAI's answer to a refresh. No `Debug`: it holds tokens.
#[derive(Deserialize)]
struct Refreshed {
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
    expires_in: Option<i64>,
}

fn signed_out(message: &str) -> Error {
    Error::new(Code::SignedOut, message)
}

/// What a JWT says of itself, unchecked.
fn claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()
}

/// The ChatGPT account a token is for.
fn account_of(token: Option<&str>) -> Option<String> {
    let claims = claims(token?)?;
    let account = claims["https://api.openai.com/auth"]["chatgpt_account_id"].as_str()?;
    Some(account.to_owned())
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use reqwest::StatusCode;
    use runner_core::login::refresh_refused;

    #[test]
    fn only_definitive_oauth_failures_end_the_sign_in() {
        for body in [
            r#"{"error":"invalid_grant"}"#,
            r#"{"error":{"code":"refresh_token_reused","message":"m"}}"#,
            r#"{"code":"Refresh_Token_Expired"}"#,
            r#"{"error":{"type":"refresh_token_invalidated"}}"#,
        ] {
            assert!(refresh_refused(StatusCode::BAD_REQUEST, body));
            assert!(!refresh_refused(StatusCode::SERVICE_UNAVAILABLE, body));
        }
        assert!(!refresh_refused(
            StatusCode::BAD_REQUEST,
            r#"{"error":"token rt-123 is bad"}"#
        ));
        assert!(!refresh_refused(StatusCode::BAD_REQUEST, "<html>"));
    }
}
