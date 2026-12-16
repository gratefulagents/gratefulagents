//! The user's GitHub token: kept sealed, and lent to the pods of their runs
//! and to their app.
//! GitHub is asked once whose it is, before it is kept. Nothing refreshes
//! it: when it expires, or the user revokes it, they give another.

use api::{Code, Error, GitHubAccount, GitHubStatus, Result};
use runner_core::github::{Api, GitHub, Problem, SITE};
use sqlx::PgPool;
use tracing::{error, info};

use crate::db;
use crate::seal::{Sealer, TokenKey};

const TOKEN: &str = "github.token";

pub(crate) struct Access {
    api: Api,
    sealer: Sealer,
}

/// The github row: the sealed token, whose it is, and when it expires.
type Row = (Vec<u8>, String, i64, Option<i64>);

impl Access {
    /// `github` is GitHub's API.
    pub(crate) fn new(github: &str, key: &TokenKey) -> anyhow::Result<Self> {
        Ok(Self {
            api: Api::new(github)?,
            sealer: Sealer::new(key)?,
        })
    }

    pub(crate) async fn status(&self, pool: &PgPool) -> Result<GitHubStatus> {
        let kept = self.read(pool).await?;
        let account = kept.map(|(github, expires_at)| GitHubAccount::of(&github, expires_at));
        Ok(GitHubStatus { account })
    }

    /// The access itself, for a pod or the user's app.
    pub(crate) async fn lend(&self, pool: &PgPool) -> Result<Option<GitHub>> {
        Ok(self.read(pool).await?.map(|(github, _)| github))
    }

    /// Keep `token` in place of any other, once GitHub says whose it is.
    pub(crate) async fn push(&self, pool: &PgPool, token: &str) -> Result<GitHubStatus> {
        let (github, expires_at) = self.api.whose(token).await.map_err(|problem| {
            let code = match problem {
                Problem::Refused(_) => Code::BadRequest,
                Problem::Away(_) => Code::Unavailable,
            };
            Error::new(code, problem.to_string())
        })?;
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
            account: Some(GitHubAccount::of(&github, expires_at)),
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
}
