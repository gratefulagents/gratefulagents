//! The owner's personal Slack app, and one for each project that has its own. The
//! connections belong here, not in a runner: they outlive pods and never lend
//! them their tokens.

mod actions;
mod approval;
mod connection;
mod delegation;
mod drafts;
mod input;
mod output;
mod project;
mod pulls;
mod web;

use std::env;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use api::slack::Config;
use runner_core::model::{self, Catalog};
use slack_kit::{
    code, context, field, identifier, probe, read, repository, sensitive, valid_branch, views,
};
use tokio::time::interval;
use tracing::warn;

use self::web::Web;
use crate::seal::Sealer;
use crate::{PgServer, TokenKey};
pub(crate) use connection::{
    Connection, all, check, disconnect, hand_over, mcp_name, relay, save, status, watch,
};

pub struct Settings {
    web: Web,
    seal: Arc<Sealer>,
    config: Config,
    version: i64,
    /// None for all runs of no project with a Slack of its own.
    project: Option<project::Own>,
}

impl std::ops::Deref for Settings {
    type Target = Config;
    fn deref(&self) -> &Config {
        &self.config
    }
}

impl Settings {
    fn idle(&self) -> i64 {
        self.idle_minutes * 60_000
    }

    /// Without an override the desktop can manage the installation.
    pub fn from_env(key: &TokenKey) -> Result<Option<Self>> {
        if !env::vars_os().any(|(k, _)| k.to_string_lossy().starts_with("GRATEFUL_SLACK_")) {
            return Ok(None);
        }
        let value = |name: &str| -> Result<Option<String>> {
            let name = format!("GRATEFUL_SLACK_{name}");
            match env::var(&name) {
                Ok(v) if !v.trim().is_empty() => Ok(Some(v.trim().to_owned())),
                Err(env::VarError::NotPresent) => Ok(None),
                _ => bail!("{name} must be non-empty text"),
            }
        };
        let need = |name: &str| value(name)?.with_context(|| format!("Set GRATEFUL_SLACK_{name}"));
        let list = |name: &str| -> Result<Vec<String>> {
            Ok(value(name)?
                .iter()
                .flat_map(|s| s.split(','))
                .map(|s| s.trim().to_owned())
                .collect())
        };
        let boolean = |name: &str| -> Result<bool> {
            match value(name)?.as_deref() {
                Some("true") => Ok(true),
                None | Some("false") => Ok(false),
                _ => bail!("GRATEFUL_SLACK_{name} must be true or false"),
            }
        };
        let repos = list("REPOS")?;
        ensure!(
            repos.len() <= 100 && repos.iter().all(|s| repository(s)),
            "Use up to 100 GitHub repositories in GRATEFUL_SLACK_REPOS, owner/name separated by commas"
        );
        let team = need("TEAM")?;
        let owner = need("OWNER")?;
        let commanders = list("COMMANDERS")?;
        let channels = list("CHANNELS")?;
        let channel_repos = list("CHANNEL_REPOS")?
            .iter()
            .map(|pair| {
                let (channel, repo) = pair.split_once('=')?;
                Some((channel.trim().to_owned(), repo.trim().to_owned()))
            })
            .collect::<Option<_>>()
            .context(
                "Set GRATEFUL_SLACK_CHANNEL_REPOS to pairs like C0123=owner/name, separated by commas",
            )?;
        ensure!(
            identifier(&team, "T")
                && identifier(&owner, "UW")
                && commanders.iter().all(|id| identifier(id, "UW"))
                && channels.iter().all(|id| identifier(id, "CG")),
            "Use Slack IDs for the workspace, owner, commanders and channels"
        );
        let branch = value("BRANCH")?.unwrap_or_else(|| "main".into());
        ensure!(
            valid_branch(&branch),
            "GRATEFUL_SLACK_BRANCH is not a branch name"
        );
        let idle_minutes = value("IDLE_MINUTES")?
            .as_deref()
            .unwrap_or("720")
            .parse::<i64>()
            .ok()
            .filter(|m| (1..=525600).contains(m))
            .context("GRATEFUL_SLACK_IDLE_MINUTES must be between 1 and 525600")?;
        let web = Web::new(need("APP_TOKEN")?, need("BOT_TOKEN")?, value("USER_TOKEN")?)?;
        let config = Config {
            team,
            owner,
            repos,
            branch,
            channels,
            channel_repos,
            commanders,
            model: value("MODEL")?
                .unwrap_or_else(|| runner_core::chatgpt::DEFAULT_MODEL.to_owned()),
            effort: value("EFFORT")?,
            direct: boolean("DIRECT_REPLIES")?,
            draft_runs: boolean("DRAFT_RUNS")?,
            code: boolean("CODE")?,
            conversation: false,
            idle_minutes,
        };
        ensure!(
            config.channel_repos_chosen(),
            "GRATEFUL_SLACK_CHANNEL_REPOS must only name listed channels and repositories"
        );
        ensure!(
            !config
                .repos
                .iter()
                .chain([&config.branch, &config.model])
                .chain(&config.effort)
                .any(|s| sensitive(s)),
            "Keep credentials out of Slack repository, branch and model settings"
        );
        Ok(Some(Self {
            web,
            seal: Arc::new(Sealer::new(key)?),
            config,
            version: connection::MANAGED,
            project: None,
        }))
    }

    async fn connect<'a>(&'a self, server: &PgServer) -> Result<Slack<'a>> {
        let identity = self.web.identity(&self.owner, &self.team).await?;
        Ok(Slack {
            server: server.clone(),
            models: Catalog::new(model::http()?),
            settings: self,
            bot_id: identity.bot_id,
            app_id: identity.app_id,
            workspace: identity.workspace,
            im: identity.im,
            arrived: tokio::sync::Notify::new(),
            asking: Default::default(),
        })
    }
}

struct Slack<'a> {
    server: PgServer,
    models: Catalog,
    settings: &'a Settings,
    bot_id: String,
    app_id: String,
    workspace: String,
    im: String,
    arrived: tokio::sync::Notify,
    asking: tokio::sync::Mutex<()>,
}

fn checkout_url(repo: &str) -> String {
    if repo.is_empty() {
        String::new()
    } else {
        format!("https://github.com/{repo}")
    }
}

impl std::ops::Deref for Slack<'_> {
    type Target = Settings;
    fn deref(&self) -> &Settings {
        self.settings
    }
}

impl Slack<'_> {
    async fn maintenance(&self) -> Result<()> {
        let mut minute = interval(Duration::from_secs(60));
        loop {
            minute.tick().await;
            sqlx::query("DELETE FROM slack_proposals WHERE created < now_ms() - 86400000")
                .execute(&self.server.0.pool)
                .await?;
            sqlx::query("UPDATE slack_inbox SET draft=NULL WHERE draft IS NOT NULL AND received < now_ms() - 86400000")
                .execute(&self.server.0.pool)
                .await?;
            sqlx::query(
                "DELETE FROM slack_inbox WHERE sealed IS NULL AND received < now_ms() - 604800000",
            )
            .execute(&self.server.0.pool)
            .await?;
            if pulls::poll(self).await.is_err() {
                warn!("Could not refresh pull requests for Slack");
            }
        }
    }

    async fn dm(&self, text: &str) -> Result<()> {
        self.web.post(&self.im, "", text, vec![]).await?;
        Ok(())
    }

    fn can_use(&self, user: &str, channel: &str) -> bool {
        slack_kit::input::can_use(&self.config, &self.im, user, channel)
    }

    fn repo(&self, requested: &str) -> Option<&str> {
        let mut matches = self.repos.iter().filter(|repo| {
            repo.eq_ignore_ascii_case(requested)
                || repo
                    .split_once('/')
                    .is_some_and(|(_, name)| name.eq_ignore_ascii_case(requested))
        });
        let name = matches.next()?;
        matches.next().is_none().then_some(name)
    }
}

#[cfg(test)]
mod tests;
