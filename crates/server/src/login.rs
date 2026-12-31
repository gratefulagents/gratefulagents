//! Each provider’s sign-in: kept sealed, and refreshed here only, one refresh at
//! a time across every copy.
//!
//! Some refresh tokens work once. A refresh holds the login row's lock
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
use rig_core::http_client::DynHttpClient;
use runner_core::login::Credential;
use runner_core::{Provider, RejectedToken, chatgpt, claude, copilot};
use sqlx::{PgExecutor, PgPool};
use tracing::{error, info, warn};

use crate::runs::{begin, commit};
use crate::seal::Sealer;
use crate::{Config, cause, db, digest};

/// Refresh once fewer seconds than this are left, so that a token handed
/// out works for at least another minute, whatever the clocks say.
const FRESH_FOR: i64 = 300;
pub(crate) const REFRESH_TIME: Duration = Duration::from_secs(30);
/// How long after a refresh fails before this copy tries the same token
/// again.
const TRY_AGAIN: Duration = Duration::from_secs(10);
const REVOKE_TIME: Duration = Duration::from_secs(10);

enum Issuer {
    ChatGpt { http: reqwest::Client, base: String },
    Claude { http: reqwest::Client, url: String },
    Copilot(DynHttpClient),
}

pub(crate) struct Login {
    issuer: Issuer,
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

    async fn copilot_limits(&self, http: &DynHttpClient) -> Result<api::Allowance> {
        copilot::limits(http, &self.refresh)
            .await
            .map_err(|error| Error::new(Code::Unavailable, error.to_string()))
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
    pub(crate) fn new(provider: Provider, config: &Config) -> anyhow::Result<Self> {
        let http = || {
            reqwest::Client::builder()
                // What is sent holds tokens, so it goes nowhere else.
                .redirect(reqwest::redirect::Policy::none())
                .build()
        };
        let issuer = match provider {
            Provider::ChatGpt => Issuer::ChatGpt {
                http: http()?,
                base: config.openai.trim_end_matches('/').into(),
            },
            Provider::Claude => Issuer::Claude {
                http: http()?,
                url: config.claude_token_url.trim_end_matches('/').into(),
            },
            Provider::Copilot => Issuer::Copilot(runner_core::model::http()?),
        };
        Ok(Self {
            issuer,
            sealer: Sealer::new(&config.token_key)?,
            refreshing: tokio::sync::Mutex::new(None),
        })
    }

    fn provider(&self) -> Provider {
        match self.issuer {
            Issuer::ChatGpt { .. } => Provider::ChatGpt,
            Issuer::Claude { .. } => Provider::Claude,
            Issuer::Copilot(_) => Provider::Copilot,
        }
    }

    pub(crate) async fn status(&self, pool: &PgPool) -> Result<LoginStatus> {
        let account: Option<Option<String>> =
            sqlx::query_scalar("SELECT account_id FROM provider_logins WHERE provider = $1")
                .bind(self.provider().key())
                .fetch_optional(pool)
                .await
                .map_err(db)?;
        Ok(LoginStatus {
            signed_in: account.is_some(),
            account_id: account.flatten(),
        })
    }

    pub(crate) async fn push(&self, pool: &PgPool, login: PushLogin) -> Result<LoginStatus> {
        login.check(self.provider())?;
        let account_id = match self.provider() {
            Provider::ChatGpt => login
                .account_id
                .or_else(|| chatgpt::account_of(login.id_token.as_deref()))
                .or_else(|| chatgpt::account_of(Some(&login.access_token))),
            Provider::Claude | Provider::Copilot => login.account_id,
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
        info!("kept a new {} sign-in", self.provider().name());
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
        .bind(self.provider().key())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some(kept) = kept else {
            return Ok(());
        };
        if let Issuer::ChatGpt { http, base } = &self.issuer {
            match self.open_row(kept) {
                Ok(tokens) => Self::revoke(http, base, &tokens.refresh).await,
                Err(_) => warn!("forgetting a ChatGPT sign-in this key cannot open, unrevoked"),
            }
        }
        sqlx::query("DELETE FROM provider_logins WHERE provider = $1")
            .bind(self.provider().key())
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        commit(tx).await?;
        info!("forgot the {} sign-in", self.provider().name());
        Ok(())
    }

    /// Even if the session expired, the GitHub grant can still read usage.
    pub(crate) async fn copilot_limits(&self, pool: &PgPool) -> Result<api::Allowance> {
        let Issuer::Copilot(http) = &self.issuer else {
            unreachable!("only the Copilot login holds a GitHub grant");
        };
        let tokens = self
            .read(pool)
            .await?
            .ok_or_else(|| signed_out("The server has no GitHub Copilot sign-in."))?;
        tokens.copilot_limits(http).await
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
        .bind(self.provider().key())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some(tokens) = kept.map(|row| self.open_row(row)).transpose()? else {
            return Err(signed_out(&format!(
                "The server has no {} sign-in.",
                self.provider().name()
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
            self.refresh(&tokens, rejected).await
        };
        match result {
            Ok(fresh) => {
                *failed = None;
                self.keep(&mut tx, &fresh).await?;
                commit(tx).await?;
                info!("refreshed the {} sign-in", self.provider().name());
                Ok(fresh.access_token())
            }
            Err(Refresh::Refused(why)) => {
                sqlx::query("DELETE FROM provider_logins WHERE provider = $1")
                    .bind(self.provider().key())
                    .execute(&mut *tx)
                    .await
                    .map_err(db)?;
                commit(tx).await?;
                warn!(
                    "The provider refused to refresh the {} sign-in ({why}), so it is forgotten",
                    self.provider().name()
                );
                Err(signed_out(&format!(
                    "{} no longer accepts the server's sign-in. Sign in again.",
                    self.provider().name()
                )))
            }
            Err(Refresh::Failed(why)) => {
                if !recently_failed {
                    *failed = Some((spent, Instant::now()));
                    warn!(
                        "could not refresh the {} sign-in: {why}",
                        self.provider().name()
                    );
                }
                if rejected.is_some_and(|bad| bad.matches(&tokens.access)) {
                    // A 401 invalidates this token on every copy, even
                    // when the issuer cannot refresh it just now.
                    sqlx::query("UPDATE provider_logins SET expires_at = 0 WHERE provider = $1")
                        .bind(self.provider().key())
                        .execute(&mut *tx)
                        .await
                        .map_err(db)?;
                    commit(tx).await?;
                } else if tokens.expires_at > now() + 60 {
                    // Allow a proactive refresh to fail while there is
                    // still a minute of usable access for the caller.
                    return Ok(tokens.access_token());
                }
                let message = format!(
                    "Could not refresh the {} sign-in just now: {why}",
                    self.provider().name()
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
        .bind(self.provider().key())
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
        .bind(self.provider().key())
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
                self.provider().name()
            );
            return Err(signed_out(&format!(
                "The server cannot read its {} sign-in. Sign in again.",
                self.provider().name()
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
        match (self.provider(), what) {
            (Provider::Claude, ACCESS) => "claude.access_token",
            (Provider::Claude, REFRESH) => "claude.refresh_token",
            (Provider::Copilot, ACCESS) => "copilot.access_token",
            (Provider::Copilot, REFRESH) => "copilot.refresh_token",
            _ => what,
        }
    }

    /// Exchange the refresh token with its issuer.
    async fn refresh(
        &self,
        tokens: &Tokens,
        rejected: Option<RejectedToken>,
    ) -> Result<Tokens, Refresh> {
        let fresh = match &self.issuer {
            Issuer::Copilot(http) => {
                let refused = (tokens.expires_at == 0).then(|| RejectedToken::of(&tokens.access));
                let mut fresh = copilot::refresh(http, &tokens.refresh, refused.or(rejected))
                    .await
                    .map_err(|error| {
                        // Neither logs nor callers should see the issuer's response body.
                        if error.is::<copilot::Refused>() {
                            Refresh::Refused("GitHub refused the sign-in".into())
                        } else {
                            Refresh::Failed("GitHub could not issue a Copilot session".into())
                        }
                    })?;
                fresh.account_id = fresh.account_id.or_else(|| tokens.account_id.clone());
                fresh
            }
            Issuer::Claude { http, url } => {
                let request = http.post(url).json(&claude::refresh_body(&tokens.refresh));
                self.exchange(request)
                    .await?
                    .json::<claude::TokenResponse>()
                    .await
                    .map_err(|_| Refresh::Failed("Claude's answer could not be read".into()))?
                    .credential(Some((&tokens.refresh, tokens.account_id.as_deref())))
                    .map_err(|_| Refresh::Failed("Claude returned incomplete tokens".into()))?
            }
            Issuer::ChatGpt { http, base } => {
                let request = http
                    .post(format!("{base}/oauth/token"))
                    .json(&chatgpt::refresh_body(&tokens.refresh));
                self.exchange(request)
                    .await?
                    .json::<chatgpt::TokenResponse>()
                    .await
                    .map_err(|_| Refresh::Failed("OpenAI's answer could not be read".into()))?
                    .credential(Credential {
                        access_token: tokens.access.clone(),
                        refresh_token: tokens.refresh.clone(),
                        id_token: None,
                        expires_at: tokens.expires_at,
                        account_id: tokens.account_id.clone(),
                    })
            }
        };
        Ok(Tokens {
            access: fresh.access_token,
            refresh: fresh.refresh_token,
            expires_at: fresh.expires_at,
            account_id: fresh.account_id,
        })
    }

    async fn exchange(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, Refresh> {
        let reply = request
            .timeout(REFRESH_TIME)
            .send()
            .await
            .map_err(|error| {
                Refresh::Failed(format!(
                    "{} did not answer ({})",
                    self.provider().name(),
                    cause(&error)
                ))
            })?;
        let status = reply.status();
        if !status.is_success() {
            // Never the body itself, which may repeat a token.
            let body = reply.text().await.unwrap_or_default();
            let refused = runner_core::login::refresh_refused(status, &body);
            let why = format!("{} answered {status}", self.provider().name());
            return Err(match refused {
                true => Refresh::Refused(why),
                false => Refresh::Failed(why),
            });
        }
        Ok(reply)
    }

    /// Ask OpenAI to revoke `refresh`, as Codex does when signing out. Its
    /// failing does not keep the sign-in.
    async fn revoke(http: &reqwest::Client, base: &str, refresh: &str) {
        let sent = http
            .post(format!("{base}/oauth/revoke"))
            .json(&chatgpt::revoke_body(refresh))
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

fn signed_out(message: &str) -> Error {
    Error::new(Code::SignedOut, message)
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use reqwest::StatusCode;
    use rig_core::http_client::DynHttpClient;
    use rig_core::test_utils::{MockHttpResponse, SequencedHttpClient};
    use runner_core::login::refresh_refused;

    use super::{Issuer, Login, Refresh, Tokens};
    use crate::seal::{Sealer, TokenKey};

    #[tokio::test]
    async fn copilot_usage_uses_only_the_grant_and_never_returns_it() {
        let mock = SequencedHttpClient::new([
            MockHttpResponse::success(
                r#"{"login":"private-grant","quota_snapshots":{"chat":{"percent_remaining":15}}}"#,
            ),
            MockHttpResponse::error(StatusCode::FORBIDDEN, "private-grant"),
        ]);
        let http = DynHttpClient::new(mock.clone());
        let tokens = Tokens {
            access: "expired".into(),
            refresh: "private-grant".into(),
            expires_at: 0,
            account_id: None,
        };
        let plan = tokens.copilot_limits(&http).await.unwrap();
        assert_eq!(plan.named[0].1.used_percent, 85.0);
        assert!(
            !serde_json::to_string(&plan)
                .unwrap()
                .contains("private-grant")
        );
        let error = tokens.copilot_limits(&http).await.unwrap_err();
        assert_eq!(error.code, api::Code::Unavailable);
        assert!(!error.message.contains("private-grant"));
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        for request in requests {
            assert_eq!(request.uri, "https://api.github.com/copilot_internal/user");
            assert_eq!(request.headers["authorization"], "token private-grant");
        }
    }

    fn copilot_login(http: SequencedHttpClient) -> Login {
        let key = TokenKey::from_base64("KioqKioqKioqKioqKioqKioqKioqKioqKioqKioqKio=").unwrap();
        Login {
            issuer: Issuer::Copilot(DynHttpClient::new(http)),
            sealer: Sealer::new(&key).unwrap(),
            refreshing: Default::default(),
        }
    }

    #[tokio::test]
    async fn copilot_rejects_refused_and_expiring_sessions() {
        let mut old = Tokens {
            access: "rejected".into(),
            refresh: "private-grant".into(),
            expires_at: super::now() + 3600,
            account_id: None,
        };
        let cached = r#"{"token":"rejected","expires_at":4102444800}"#;
        let brief = serde_json::json!({"token": "brief", "expires_at": super::now() + 30});
        let login = copilot_login(SequencedHttpClient::new([
            MockHttpResponse::success(cached),
            MockHttpResponse::success(cached),
            MockHttpResponse::success(brief.to_string()),
        ]));
        let bad = runner_core::RejectedToken::of(&old.access);
        let refused = login.refresh(&old, Some(bad)).await;
        assert!(matches!(refused, Err(Refresh::Failed(_))));
        // The next caller may not know about the rejection.
        old.expires_at = 0;
        let retry = login.refresh(&old, None).await;
        assert!(matches!(retry, Err(Refresh::Failed(_))));
        let short = login.refresh(&old, None).await;
        assert!(matches!(short, Err(Refresh::Failed(_))));
    }

    #[tokio::test]
    async fn copilot_renews_the_session_without_lending_the_grant() {
        let http = SequencedHttpClient::new([
            MockHttpResponse::success(r#"{"token":"session","expires_at":4102444800}"#),
            MockHttpResponse::error(StatusCode::SERVICE_UNAVAILABLE, "private-grant"),
            MockHttpResponse::error(StatusCode::UNAUTHORIZED, "private-grant"),
        ]);
        let login = copilot_login(http.clone());
        let old = Tokens {
            access: "expired".into(),
            refresh: "private-grant".into(),
            expires_at: 0,
            account_id: Some("account".into()),
        };
        let Ok(fresh) = login.refresh(&old, None).await else {
            panic!("expected a new session");
        };
        assert_eq!(fresh.refresh, old.refresh);
        let access = fresh.access_token();
        assert_eq!(access.access_token, "session");
        assert_eq!(access.account_id, old.account_id);
        assert_eq!(access.expires_at, 4_102_444_800);
        assert!(matches!(
            login.refresh(&fresh, None).await,
            Err(Refresh::Failed(why)) if !why.contains(&old.refresh)
        ));
        assert!(matches!(
            login.refresh(&fresh, None).await,
            Err(Refresh::Refused(why)) if !why.contains(&old.refresh)
        ));
        let requests = http.requests();
        assert_eq!(requests.len(), 3);
        for request in requests {
            assert_eq!(request.headers["authorization"], "token private-grant");
        }
    }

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
