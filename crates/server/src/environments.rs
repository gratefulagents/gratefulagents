//! What the user set for each repository's runs, sealed, and lent whole only
//! to a runner of a run on that repository.

use api::{Environment, EnvironmentStatus, PushEnvironment, Result, repository};
use sqlx::{PgExecutor, PgPool};
use tracing::error;

use crate::db;
use crate::seal::{Sealer, TokenKey};

/// What it is sealed under, so one repository's cannot stand for another's.
fn sealed_as(repo: &str) -> String {
    format!("environment {repo}")
}

pub(crate) struct Environments {
    sealer: Sealer,
}

impl Environments {
    pub(crate) fn new(key: &TokenKey) -> anyhow::Result<Self> {
        Ok(Self {
            sealer: Sealer::new(key)?,
        })
    }

    fn open(&self, repo: &str, sealed: &[u8]) -> Option<Environment> {
        let Some(text) = self.sealer.open(&sealed_as(repo), sealed) else {
            error!("the environment of {repo} cannot be opened: GRATEFUL_TOKEN_KEY is not its key");
            return None;
        };
        serde_json::from_str(&text).ok()
    }

    async fn read(&self, executor: impl PgExecutor<'_>, repo: &str) -> Result<Option<Environment>> {
        let sealed: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT sealed FROM environments WHERE repo = $1")
                .bind(repo)
                .fetch_optional(executor)
                .await
                .map_err(db)?;
        Ok(sealed.and_then(|sealed| self.open(repo, &sealed)))
    }

    pub(crate) async fn all(&self, pool: &PgPool) -> Result<Vec<EnvironmentStatus>> {
        let rows: Vec<(String, Vec<u8>)> =
            sqlx::query_as("SELECT repo, sealed FROM environments ORDER BY repo")
                .fetch_all(pool)
                .await
                .map_err(db)?;
        let kept = rows
            .iter()
            .filter_map(|(repo, sealed)| self.open(repo, sealed));
        Ok(kept.map(|environment| (&environment).into()).collect())
    }

    /// The environment of the repository `repo` names, for a runner.
    pub(crate) async fn lend(&self, pool: &PgPool, repo: &str) -> Result<Option<Environment>> {
        self.read(pool, &repository(repo)).await
    }

    pub(crate) async fn push(
        &self,
        pool: &PgPool,
        push: PushEnvironment,
    ) -> Result<EnvironmentStatus> {
        let mut tx = pool.begin().await.map_err(db)?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 31))")
            .bind(&push.repo)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        let old = self.read(&mut *tx, &push.repo).await?.unwrap_or_default();
        let secrets = push.secrets.into_iter().filter_map(|(name, value)| {
            let value = value.or_else(|| old.secrets.get(&name).cloned())?;
            Some((name, value))
        });
        let environment = Environment {
            repo: push.repo,
            script: push.script,
            variables: push.variables,
            secrets: secrets.collect(),
        };
        let text = serde_json::to_string(&environment).expect("plain data");
        sqlx::query(
            "INSERT INTO environments (repo, sealed) VALUES ($1, $2) \
             ON CONFLICT (repo) DO UPDATE SET sealed = EXCLUDED.sealed",
        )
        .bind(&environment.repo)
        .bind(self.sealer.seal(&sealed_as(&environment.repo), &text))
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok((&environment).into())
    }

    pub(crate) async fn forget(&self, pool: &PgPool, repo: &str) -> Result<()> {
        sqlx::query("DELETE FROM environments WHERE repo = $1")
            .bind(repo)
            .execute(pool)
            .await
            .map_err(db)?;
        Ok(())
    }
}
