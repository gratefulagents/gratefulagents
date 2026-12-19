//! One personal Slack app per Grateful installation. The connection belongs
//! here, not in a runner: it outlives pods and never lends them its tokens.

mod actions;
mod approval;
mod code;
mod connection;
mod context;
mod delegation;
mod drafts;
mod input;
mod output;
mod probe;
mod pulls;
mod read;
mod views;
mod web;

use std::env;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use api::slack::Config;
use serde_json::{Value, json};
use tokio::time::interval;
use tracing::warn;

use self::web::Web;
use crate::seal::Sealer;
use crate::{PgServer, TokenKey};
pub(crate) use connection::{Connection, check, disconnect, save, status, watch};

pub struct Settings {
    web: Web,
    seal: Arc<Sealer>,
    config: Config,
    version: i64,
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
            (1..=100).contains(&repos.len()) && repos.iter().all(|s| repository(s)),
            "Set GRATEFUL_SLACK_REPOS to one to 100 GitHub repositories, owner/name separated by commas"
        );
        let team = need("TEAM")?;
        let owner = need("OWNER")?;
        let commanders = list("COMMANDERS")?;
        let channels = list("CHANNELS")?;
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
            commanders,
            model: value("MODEL")?
                .unwrap_or_else(|| runner_core::chatgpt::DEFAULT_MODEL.to_owned()),
            effort: value("EFFORT")?,
            direct: boolean("DIRECT_REPLIES")?,
            code: boolean("CODE")?,
            idle_minutes,
        };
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
        }))
    }

    async fn connect<'a>(&'a self, server: &PgServer) -> Result<Slack<'a>> {
        let bot = self.web.call("auth.test", json!({})).await?;
        ensure!(
            bot["team_id"] == self.team
                && identifier(field(&bot, "user_id"), "UW")
                && !field(&bot, "bot_id").is_empty(),
            "Wrong Slack bot or team"
        );
        let info = self
            .web
            .bot_read("bots.info", json!({"bot":bot["bot_id"]}))
            .await?;
        let app_id = field(&info["bot"], "app_id");
        ensure!(identifier(app_id, "A"), "Could not identify the Slack app");
        if self.web.user.is_some() {
            let user = self.web.as_owner("auth.test", json!({})).await?;
            ensure!(
                user["team_id"] == self.team && user["user_id"] == self.owner,
                "Wrong Slack owner or team"
            );
        }
        let im = self
            .web
            .call("conversations.open", json!({"users":self.owner}))
            .await?;
        let im = field(&im["channel"], "id");
        ensure!(identifier(im, "D"), "Could not open the owner's Slack DM");
        Ok(Slack {
            server: server.clone(),
            settings: self,
            bot_id: field(&bot, "user_id").into(),
            app_id: app_id.into(),
            workspace: field(&bot, "team").into(),
            im: im.into(),
            arrived: tokio::sync::Notify::new(),
        })
    }
}

struct Slack<'a> {
    server: PgServer,
    settings: &'a Settings,
    bot_id: String,
    app_id: String,
    workspace: String,
    im: String,
    arrived: tokio::sync::Notify,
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
        if channel == self.im {
            return user == self.owner;
        }
        self.channels.iter().any(|c| c == channel)
            && (user == self.owner || self.commanders.iter().any(|c| c == user))
    }

    fn repo(&self, requested: &str) -> Option<&str> {
        if requested.is_empty() {
            return Some(&self.repos[0]);
        }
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

fn field<'a>(v: &'a Value, name: &str) -> &'a str {
    v[name].as_str().unwrap_or_default()
}

// Also catch Slack webhook URLs, short token fragments and common log formats
// that aren't among the runner's known key formats. Not a general DLP filter.
fn sensitive(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    runner_core::setup::looks_secret(text)
        || [
            "xoxb-",
            "xoxp-",
            "xapp-",
            "hooks.slack.com/",
            "bearer ",
            "private key-----",
            "password=",
            "token=",
            "secret=",
            "api_key=",
            "\"password\":",
            "\"token\":",
            "\"secret\":",
            "\"api_key\":",
        ]
        .iter()
        .any(|&key| lower.contains(key))
}

fn identifier(s: &str, prefixes: &str) -> bool {
    (2..=32).contains(&s.len())
        && s.starts_with(|c| prefixes.contains(c))
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn repository(name: &str) -> bool {
    let Some((owner, repo)) = name.split_once('/') else {
        return false;
    };
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'-';
    (1..=39).contains(&owner.len())
        && owner.bytes().all(plain)
        && (1..=100).contains(&repo.len())
        && !matches!(repo, "." | "..")
        && repo.bytes().all(|b| plain(b) || matches!(b, b'.' | b'_'))
}

fn valid_branch(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 255
        && s != "@"
        && !s.starts_with('-')
        && !s.ends_with('.')
        && !s.contains("..")
        && !s.contains("@{")
        && !s.contains(['~', '^', ':', '?', '*', '[', '\\'])
        && !s.chars().any(|c| c.is_control() || c.is_whitespace())
        && s.split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

#[cfg(test)]
mod tests;
