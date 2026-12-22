//! The local Slack listener belongs to the process holding the service lock.
//! It uses the same agents, reviewer and saved events as the desktop.

mod actions;
mod approval;
mod connection;
mod drafts;
mod input;
mod output;
mod pulls;
mod run;
#[cfg(test)]
mod tests;

use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use api::slack::Config;
use aws_lc_rs::aead::RandomizedNonceKey;
use slack_kit::{Web, code, context, sensitive};
use tokio::sync::Notify;

use crate::{Service, Status};
pub use connection::SlackStore;
pub(crate) use connection::{Manager, Request, unavailable};

struct Local {
    service: Service,
    store: Arc<dyn SlackStore>,
    config: Config,
    web: Web,
    im: String,
    bot_id: String,
    app_id: String,
    key: String,
    seal: RandomizedNonceKey,
    arrived: Notify,
}

impl Deref for Local {
    type Target = Config;
    fn deref(&self) -> &Config {
        &self.config
    }
}

#[derive(Clone, sqlx::FromRow)]
struct Link {
    run_id: String,
    channel: String,
    thread: String,
    requester: String,
    current_run: bool,
    last_message: Option<String>,
    seen: i64,
    answer_seq: i64,
    shown: String,
    progress_ts: Option<String>,
    refreshed: i64,
}

impl Link {
    fn code(&self) -> bool {
        self.thread.is_empty()
    }
}

struct Start<'a> {
    run_id: String,
    channel: &'a str,
    thread: &'a str,
    ts: Option<&'a str>,
    repo: &'a str,
    branch: &'a str,
    /// Another than the one in the settings.
    model: Option<String>,
    message: context::Task,
}

fn alias(path: &str) -> Option<&str> {
    Path::new(path).file_name()?.to_str()
}

fn here(run: &api::Run) -> Result<()> {
    ensure!(
        run.status != api::Status::Moved,
        "This run moved to the cloud"
    );
    Ok(())
}

impl Local {
    fn pool(&self) -> &sqlx::SqlitePool {
        self.service.0.db.pool()
    }

    fn folder(&self, repo: &str) -> Option<&Path> {
        self.repos
            .iter()
            .find(|p| alias(p).is_some_and(|a| a.eq_ignore_ascii_case(repo)))
            .map(Path::new)
    }

    fn aliases(&self) -> Vec<String> {
        self.repos
            .iter()
            .filter_map(|p| alias(p).map(str::to_owned))
            .collect()
    }

    async fn dm(&self, text: &str) -> Result<()> {
        self.web.post(&self.im, "", text, vec![]).await?;
        Ok(())
    }

    async fn github(&self) -> Option<runner_core::github::GitHub> {
        let store = self.store.clone();
        let kept = tokio::task::spawn_blocking(move || store.get("github.com"))
            .await
            .ok()?
            .ok()??;
        serde_json::from_str(&kept).ok()
    }

    async fn link(&self, id: &str) -> Result<Option<Link>> {
        Ok(
            sqlx::query_as("SELECT * FROM slack_runs WHERE installation=? AND run_id=?")
                .bind(&self.key)
                .bind(id)
                .fetch_optional(self.pool())
                .await?,
        )
    }

    fn can_use(&self, channel: &str) -> bool {
        channel == self.im || self.channels.iter().any(|c| c == channel)
    }

    async fn channel(&self, channel: &str, code: bool) -> Result<()> {
        if code {
            ensure!(self.code);
            code::check(&self.web, channel).await?;
        } else if channel != self.im {
            ensure!(self.can_use(channel));
            self.web.internal(channel).await?;
        }
        Ok(())
    }

    async fn checked(&self, link: &Link) -> Result<api::Run> {
        let run = self.linked(link).await?;
        here(&run)?;
        Ok(run)
    }

    /// Also one that moved to the cloud, only to say so in its thread.
    async fn linked(&self, link: &Link) -> Result<api::Run> {
        ensure!(link.requester == self.owner);
        let run = self
            .service
            .0
            .db
            .run(&link.run_id)
            .await?
            .context("No such run")?;
        let run = self.describe(run)?;
        self.channel(&link.channel, link.code()).await?;
        Ok(run)
    }

    fn project(&self, run: crate::Run) -> Result<api::Run> {
        let run = self.describe(run)?;
        here(&run)?;
        Ok(run)
    }

    // Both the original folder and the isolated copy matter. Selecting a
    // new location with the same name must not give it the old one's runs.
    fn describe(&self, run: crate::Run) -> Result<api::Run> {
        let copy = run.worktree.context("Slack requires a separate worktree")?;
        ensure!(self.repos.contains(&copy.folder));
        ensure!(
            run.workspace == copy.root && Path::new(&copy.root).starts_with(&self.service.0.copies)
        );
        ensure!(
            ![&run.title, &run.model, &copy.from]
                .iter()
                .any(|s| sensitive(s))
        );
        let status = match run.status {
            Status::Running => api::Status::Running,
            Status::Asking => api::Status::Asking,
            Status::Done => api::Status::Done,
            Status::Stopped => api::Status::Stopped,
            Status::Limit => api::Status::Limit,
            Status::Failed => api::Status::Failed,
            Status::Interrupted => api::Status::Interrupted,
            Status::Moved => api::Status::Moved,
        };
        Ok(api::Run {
            id: run.id,
            title: run.title,
            repo: alias(&copy.folder).context("No repository name")?.into(),
            branch: copy.from,
            model: run.model,
            effort: run.effort,
            status,
            asks: run.asks,
            problem: None,
            commands: run.commands,
            subagent_names: run.subagent_names,
            updated_at: run.updated_at,
        })
    }
}
