//! The ChatGPT sign-in: kept sealed, and refreshed here only, one refresh at
//! a time across every copy.
//!
//! OpenAI's refresh tokens work once. A refresh holds the login row's lock
//! from before it asks OpenAI until what OpenAI answered is saved, in one
//! transaction, so no two copies spend the same token. Once begun it runs to
//! its end, whether its caller hangs up or the server is told to stop. If
//! this server dies after OpenAI answers and before that commits, the new
//! tokens are lost with it and the old refresh token is spent: the next
//! refresh is refused, and the sign-in ends, so the user signs in again.
//! Nothing can close that window, which is one UPDATE long; this keeps it
//! that short, and never tries a refused token again.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, anyhow};
use api::{AccessToken, Code, Error, LoginStatus, PushLogin, Result};
use aws_lc_rs::aead::{AES_256_GCM, Aad, NONCE_LEN, Nonce, RandomizedNonceKey};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgExecutor, PgPool};
use tracing::{error, info, warn};

use crate::runs::{begin, commit};
use crate::{db, digest};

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

/// The key that seals the tokens in the database: 32 bytes.
pub struct TokenKey([u8; 32]);

impl TokenKey {
    /// The key written in base64.
    pub fn from_base64(text: &str) -> anyhow::Result<Self> {
        let bytes = STANDARD
            .decode(text.trim())
            .context("the token key is not base64")?;
        let key = bytes
            .try_into()
            .map_err(|_| anyhow!("the token key has to be 32 bytes"))?;
        Ok(Self(key))
    }
}

impl std::fmt::Debug for TokenKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TokenKey(..)")
    }
}

pub(crate) struct Login {
    http: reqwest::Client,
    refresh_url: String,
    revoke_url: String,
    key: RandomizedNonceKey,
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
    fn is_fresh(&self) -> bool {
        self.expires_at - now() > FRESH_FOR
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
    /// OpenAI will not take the refresh token again.
    Refused(String),
    /// It may work later.
    Failed(String),
}

impl Login {
    pub(crate) fn new(openai: &str, key: &TokenKey) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            // What is sent holds tokens, so it goes nowhere else.
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let openai = openai.trim_end_matches('/');
        Ok(Self {
            http,
            refresh_url: format!("{openai}/oauth/token"),
            revoke_url: format!("{openai}/oauth/revoke"),
            key: RandomizedNonceKey::new(&AES_256_GCM, &key.0)
                .map_err(|_| anyhow!("the token key does not fit AES-256-GCM"))?,
            refreshing: tokio::sync::Mutex::new(None),
        })
    }

    pub(crate) async fn status(&self, pool: &PgPool) -> Result<LoginStatus> {
        let account: Option<Option<String>> = sqlx::query_scalar("SELECT account_id FROM login")
            .fetch_optional(pool)
            .await
            .map_err(db)?;
        Ok(LoginStatus {
            signed_in: account.is_some(),
            account_id: account.flatten(),
        })
    }

    pub(crate) async fn push(&self, pool: &PgPool, login: PushLogin) -> Result<LoginStatus> {
        if login.access_token.is_empty() || login.refresh_token.is_empty() {
            let message = "The sign-in needs both an access token and a refresh token.";
            return Err(Error::new(Code::BadRequest, message));
        }
        let account_id = login
            .account_id
            .or_else(|| account_of(login.id_token.as_deref()))
            .or_else(|| account_of(Some(&login.access_token)));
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
        info!("kept a new ChatGPT sign-in");
        Ok(LoginStatus {
            signed_in: true,
            account_id: tokens.account_id,
        })
    }

    /// Revoke the sign-in, as far as OpenAI will, and forget it.
    pub(crate) async fn delete(&self, pool: &PgPool) -> Result<()> {
        let mut tx = begin(pool).await?;
        let kept = sqlx::query_as::<_, Row>(
            "SELECT access_token, refresh_token, expires_at, account_id FROM login FOR UPDATE",
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some(kept) = kept else {
            return Ok(());
        };
        match self.open_row(kept) {
            Ok(tokens) => self.revoke(&tokens.refresh).await,
            Err(_) => warn!("forgetting a ChatGPT sign-in this key cannot open, unrevoked"),
        }
        sqlx::query("DELETE FROM login")
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        commit(tx).await?;
        info!("forgot the ChatGPT sign-in");
        Ok(())
    }

    /// The access token kept, if it works for at least another minute.
    pub(crate) async fn fresh(&self, pool: &PgPool) -> Result<Option<AccessToken>> {
        let kept = self.read(pool).await?.filter(Tokens::is_fresh);
        Ok(kept.map(|tokens| tokens.access_token()))
    }

    /// An access token that works for at least another minute, refreshed
    /// first if need be. Not to be dropped before it is done, which would
    /// lose the tokens OpenAI answers with.
    pub(crate) async fn refreshed(&self, pool: &PgPool) -> Result<AccessToken> {
        let mut failed = self.refreshing.lock().await;
        if let Some(tokens) = self.read(pool).await?.filter(Tokens::is_fresh) {
            return Ok(tokens.access_token());
        }
        let mut tx = begin(pool).await?;
        let kept = sqlx::query_as(
            "SELECT access_token, refresh_token, expires_at, account_id FROM login FOR UPDATE",
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some(tokens) = kept.map(|row| self.open_row(row)).transpose()? else {
            return Err(signed_out("The server has no ChatGPT sign-in."));
        };
        // Another copy refreshed it while this one waited for the lock.
        if tokens.is_fresh() {
            return Ok(tokens.access_token());
        }
        let spent = digest(&tokens.refresh);
        if let Some((token, at)) = *failed
            && token == spent
            && at.elapsed() < TRY_AGAIN
        {
            let message = "Could not refresh the ChatGPT sign-in just now.";
            return Err(Error::new(Code::Unavailable, message));
        }
        match self.refresh(&tokens).await {
            Ok(fresh) => {
                *failed = None;
                self.keep(&mut tx, &fresh).await?;
                commit(tx).await?;
                info!("refreshed the ChatGPT sign-in");
                Ok(fresh.access_token())
            }
            Err(Refresh::Refused(why)) => {
                sqlx::query("DELETE FROM login")
                    .execute(&mut *tx)
                    .await
                    .map_err(db)?;
                commit(tx).await?;
                warn!("OpenAI refused to refresh the ChatGPT sign-in ({why}), so it is forgotten");
                Err(signed_out(
                    "ChatGPT no longer accepts the server's sign-in. Sign in again.",
                ))
            }
            Err(Refresh::Failed(why)) => {
                *failed = Some((spent, Instant::now()));
                warn!("could not refresh the ChatGPT sign-in: {why}");
                let message = format!("Could not refresh the ChatGPT sign-in just now: {why}");
                Err(Error::new(Code::Unavailable, message))
            }
        }
    }

    async fn read(&self, executor: impl PgExecutor<'_>) -> Result<Option<Tokens>> {
        let kept =
            sqlx::query_as("SELECT access_token, refresh_token, expires_at, account_id FROM login")
                .fetch_optional(executor)
                .await
                .map_err(db)?;
        kept.map(|row| self.open_row(row)).transpose()
    }

    /// Save `tokens` in place of any sign-in.
    async fn keep(&self, tx: &mut crate::runs::Tx, tokens: &Tokens) -> Result<()> {
        sqlx::query(
            "INSERT INTO login (only_one, access_token, refresh_token, expires_at, account_id) \
             VALUES (TRUE, $1, $2, $3, $4) ON CONFLICT (only_one) DO UPDATE SET \
             access_token = EXCLUDED.access_token, refresh_token = EXCLUDED.refresh_token, \
             expires_at = EXCLUDED.expires_at, account_id = EXCLUDED.account_id",
        )
        .bind(self.seal(ACCESS, &tokens.access))
        .bind(self.seal(REFRESH, &tokens.refresh))
        .bind(tokens.expires_at)
        .bind(&tokens.account_id)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
        Ok(())
    }

    fn open_row(&self, (access, refresh, expires_at, account_id): Row) -> Result<Tokens> {
        let opened = self.open(ACCESS, &access).zip(self.open(REFRESH, &refresh));
        let Some((access, refresh)) = opened else {
            error!(
                "the ChatGPT sign-in cannot be opened: GRATEFUL_TOKEN_KEY is not the key it was sealed with"
            );
            return Err(signed_out(
                "The server cannot read its ChatGPT sign-in. Sign in again.",
            ));
        };
        Ok(Tokens {
            access,
            refresh,
            expires_at,
            account_id,
        })
    }

    /// `plain`, encrypted and signed: the nonce, then the ciphertext and tag.
    /// `what` is signed with it, so one token cannot stand in for another.
    fn seal(&self, what: &str, plain: &str) -> Vec<u8> {
        let mut sealed = plain.as_bytes().to_vec();
        let nonce = self
            .key
            .seal_in_place_append_tag(Aad::from(what), &mut sealed)
            .expect("a token is small enough to seal");
        [nonce.as_ref().as_slice(), &sealed].concat()
    }

    fn open(&self, what: &str, sealed: &[u8]) -> Option<String> {
        let (nonce, sealed) = sealed.split_at_checked(NONCE_LEN)?;
        let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
        let mut data = sealed.to_vec();
        let plain = self
            .key
            .open_in_place(nonce, Aad::from(what), &mut data)
            .ok()?;
        String::from_utf8(plain.to_vec()).ok()
    }

    /// Spend `tokens`' refresh token on new tokens, as Codex does.
    async fn refresh(&self, tokens: &Tokens) -> Result<Tokens, Refresh> {
        let body = json!({
            "client_id": CLIENT_ID,
            "grant_type": "refresh_token",
            "refresh_token": tokens.refresh,
        });
        let reply = self
            .http
            .post(&self.refresh_url)
            .json(&body)
            .timeout(REFRESH_TIME)
            .send()
            .await
            .map_err(|error| {
                Refresh::Failed(format!("OpenAI did not answer ({})", cause(&error)))
            })?;
        let status = reply.status();
        if !status.is_success() {
            // Never the body itself, which may repeat a token.
            let body = reply.text().await.unwrap_or_default();
            let code = oauth_error(&body);
            let refused = status == StatusCode::UNAUTHORIZED
                || matches!(
                    code.as_str(),
                    "refresh_token_expired" | "refresh_token_reused" | "refresh_token_invalidated"
                )
                || (status == StatusCode::BAD_REQUEST && code == "invalid_grant");
            let why = format!("OpenAI answered {status} {code}");
            return Err(match refused {
                true => Refresh::Refused(why),
                false => Refresh::Failed(why),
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

/// The error code in an OAuth error's body, in either form OpenAI uses.
fn oauth_error(body: &str) -> String {
    let body: Value = serde_json::from_str(body).unwrap_or_default();
    let code = [&body["error"], &body["error"]["code"], &body["code"]]
        .into_iter()
        .find_map(Value::as_str)
        .unwrap_or_default();
    // A code is a word; anything else is not passed on.
    match code.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        true => code.to_ascii_lowercase(),
        false => String::new(),
    }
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

/// Why a request failed, without its URL's query, which a token might be in.
fn cause(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return "it took too long".into();
    }
    let mut inner: &dyn std::error::Error = error;
    while let Some(source) = inner.source() {
        inner = source;
    }
    inner.to_string()
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login(key: [u8; 32]) -> Login {
        Login::new("http://127.0.0.1:9", &TokenKey(key)).unwrap()
    }

    #[test]
    fn tokens_are_sealed_and_cannot_be_swapped_or_changed() {
        let login = login([7; 32]);
        let sealed = login.seal(REFRESH, "refresh-secret");
        assert!(!sealed.windows(6).any(|part| part == b"secret"));
        assert_eq!(
            login.open(REFRESH, &sealed).as_deref(),
            Some("refresh-secret")
        );
        // Each seal differs, by its nonce.
        assert_ne!(login.seal(REFRESH, "refresh-secret"), sealed);
        assert_eq!(login.open(ACCESS, &sealed), None);
        let mut changed = sealed.clone();
        *changed.last_mut().unwrap() ^= 1;
        assert_eq!(login.open(REFRESH, &changed), None);
        assert_eq!(login.open(REFRESH, &sealed[..5]), None);
        assert_eq!(self::login([8; 32]).open(REFRESH, &sealed), None);
    }

    #[test]
    fn a_key_is_32_bytes_of_base64() {
        assert!(TokenKey::from_base64(&STANDARD.encode([1; 32])).is_ok());
        assert!(TokenKey::from_base64(&STANDARD.encode([1; 16])).is_err());
        assert!(TokenKey::from_base64("not base64!").is_err());
        assert_eq!(format!("{:?}", TokenKey([1; 32])), "TokenKey(..)");
    }

    #[test]
    fn oauth_errors_are_read_but_never_repeated() {
        assert_eq!(oauth_error(r#"{"error":"invalid_grant"}"#), "invalid_grant");
        let reused = r#"{"error":{"code":"refresh_token_reused","message":"m"}}"#;
        assert_eq!(oauth_error(reused), "refresh_token_reused");
        assert_eq!(
            oauth_error(r#"{"code":"Refresh_Token_Expired"}"#),
            "refresh_token_expired"
        );
        assert_eq!(oauth_error(r#"{"error":"token rt-123 is bad"}"#), "");
        assert_eq!(oauth_error("<html>"), "");
    }
}
