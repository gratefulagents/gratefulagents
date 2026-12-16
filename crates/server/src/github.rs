//! The user's GitHub token: kept sealed, and lent to the pods of their runs.
//! GitHub is asked once whose it is, before it is kept. Nothing refreshes
//! it: when it expires, or the user revokes it, they give another.

use std::time::Duration;

use api::{Code, Error, GitHubAccount, GitHubStatus, Result};
use reqwest::StatusCode;
use reqwest::header::HeaderMap;
use runner_core::github::{GitHub, SITE};
use serde::Deserialize;
use sqlx::PgPool;
use tracing::{error, info};

use crate::db;
use crate::seal::{Sealer, TokenKey};

const TOKEN: &str = "github.token";
const TIME: Duration = Duration::from_secs(15);

pub(crate) struct Access {
    http: reqwest::Client,
    /// Who holds a token, from GitHub.
    user_url: String,
    sealer: Sealer,
}

/// The github row: the sealed token, whose it is, and when it expires.
type Row = (Vec<u8>, String, i64, Option<i64>);

#[derive(Deserialize)]
struct User {
    login: String,
    id: i64,
}

impl Access {
    /// `github` is GitHub's API.
    pub(crate) fn new(github: &str, key: &TokenKey) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            // What is sent holds the token, so it goes nowhere else.
            .redirect(reqwest::redirect::Policy::none())
            // GitHub answers nobody who does not say what they are.
            .user_agent("grateful-server")
            .timeout(TIME)
            .build()?;
        Ok(Self {
            http,
            user_url: format!("{}/user", github.trim_end_matches('/')),
            sealer: Sealer::new(key)?,
        })
    }

    pub(crate) async fn status(&self, pool: &PgPool) -> Result<GitHubStatus> {
        let kept = self.read(pool).await?;
        let account = kept.map(|(github, expires_at)| account(&github, expires_at));
        Ok(GitHubStatus { account })
    }

    /// The access itself, for a pod.
    pub(crate) async fn lend(&self, pool: &PgPool) -> Result<Option<GitHub>> {
        Ok(self.read(pool).await?.map(|(github, _)| github))
    }

    /// Keep `token` in place of any other, once GitHub says whose it is.
    pub(crate) async fn push(&self, pool: &PgPool, token: &str) -> Result<GitHubStatus> {
        let (user, expires_at) = self.ask(token).await?;
        let github = GitHub {
            token: token.into(),
            login: user.login,
            id: user.id,
            site: SITE.into(),
        };
        sqlx::query(
            "INSERT INTO github (only_one, token, login, account, expires_at) \
             VALUES (TRUE, $1, $2, $3, $4) ON CONFLICT (only_one) DO UPDATE SET \
             token = EXCLUDED.token, login = EXCLUDED.login, account = EXCLUDED.account, \
             expires_at = EXCLUDED.expires_at",
        )
        .bind(self.sealer.seal(TOKEN, &github.token))
        .bind(&github.login)
        .bind(github.id)
        .bind(expires_at)
        .execute(pool)
        .await
        .map_err(db)?;
        info!("kept a new GitHub token");
        Ok(GitHubStatus {
            account: Some(account(&github, expires_at)),
        })
    }

    pub(crate) async fn delete(&self, pool: &PgPool) -> Result<()> {
        sqlx::query("DELETE FROM github")
            .execute(pool)
            .await
            .map_err(db)?;
        info!("forgot the GitHub token");
        Ok(())
    }

    async fn read(&self, pool: &PgPool) -> Result<Option<(GitHub, Option<i64>)>> {
        let kept: Option<Row> =
            sqlx::query_as("SELECT token, login, account, expires_at FROM github")
                .fetch_optional(pool)
                .await
                .map_err(db)?;
        let Some((sealed, login, id, expires_at)) = kept else {
            return Ok(None);
        };
        let Some(token) = self.sealer.open(TOKEN, &sealed) else {
            error!(
                "the GitHub token cannot be opened: GRATEFUL_TOKEN_KEY is not the key it was sealed with"
            );
            return Ok(None);
        };
        let github = GitHub {
            token,
            login,
            id,
            site: SITE.into(),
        };
        Ok(Some((github, expires_at)))
    }

    /// Whose `token` is, and when it expires.
    async fn ask(&self, token: &str) -> Result<(User, Option<i64>)> {
        let away = |why: String| {
            let message = format!("Could not check the token with GitHub: {why}");
            Error::new(Code::Unavailable, message)
        };
        let reply = self
            .http
            .get(&self.user_url)
            .bearer_auth(token)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .map_err(|error| away(crate::cause(&error)))?;
        match reply.status() {
            status if status.is_success() => {}
            StatusCode::UNAUTHORIZED => {
                let message = "GitHub does not accept this token. Check that all of it was pasted, and that \
                     it has not expired.";
                return Err(Error::new(Code::BadRequest, message));
            }
            status if status.is_server_error() => {
                return Err(away(format!("it answered {status}.")));
            }
            status => {
                let message = format!("GitHub would not say whose token this is: {status}.");
                return Err(Error::new(Code::BadRequest, message));
            }
        }
        let expires_at = expiry(reply.headers());
        let user: User = reply
            .json()
            .await
            .map_err(|_| away("its answer could not be read.".into()))?;
        // It goes into git's settings and the agent's instructions.
        let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        if user.login.is_empty() || !user.login.chars().all(plain) {
            return Err(away("its answer names no account.".into()));
        }
        Ok((user, expires_at))
    }
}

fn account(github: &GitHub, expires_at: Option<i64>) -> GitHubAccount {
    GitHubAccount {
        login: github.login.clone(),
        // What every fine-grained token starts with.
        limited: github.token.starts_with("github_pat_"),
        expires_at,
    }
}

/// When a token expires, in seconds since 1970, as GitHub says with every
/// answer to one that does: `2026-12-31 09:30:00 UTC`, or with an offset.
fn expiry(headers: &HeaderMap) -> Option<i64> {
    let said = headers
        .get("github-authentication-token-expiration")?
        .to_str()
        .ok()?
        .replace("UTC", "+0000");
    let at = jiff::Timestamp::strptime("%Y-%m-%d %H:%M:%S %z", said).ok()?;
    Some(at.as_second())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tokens_expiry_is_read_in_either_form() {
        let at = |said: &'static str| {
            let mut headers = HeaderMap::new();
            let value = reqwest::header::HeaderValue::from_static(said);
            headers.insert("github-authentication-token-expiration", value);
            expiry(&headers)
        };
        assert_eq!(at("2026-12-31 09:30:00 UTC"), Some(1_798_709_400));
        assert_eq!(at("2026-12-31 10:30:00 +0100"), Some(1_798_709_400));
        assert_eq!(at("soon"), None);
        assert_eq!(expiry(&HeaderMap::new()), None);
    }
}
