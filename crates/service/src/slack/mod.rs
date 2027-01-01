//! The local Slack listener belongs to the process holding the service lock.
//! It uses the same agents, reviewer and saved events as the desktop.

mod actions;
mod approval;
mod connection;
mod drafts;
mod input;
mod output;
mod project;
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
use runner_core::mcp::{Server, Servers, Start as McpStart, slack};
use slack_kit::{Web, code, context, sensitive, valid_branch};
use tokio::sync::Notify;

use crate::db::Db;
use crate::{Credentials, Service};
pub(crate) use connection::{Manager, Request};

struct Local {
    service: Service,
    store: Credentials,
    config: Config,
    /// None for all runs of no project with a Slack of its own.
    project: Option<project::Own>,
    web: Web,
    im: String,
    bot_id: String,
    app_id: String,
    key: String,
    seal: RandomizedNonceKey,
    arrived: Notify,
    asking: tokio::sync::Mutex<()>,
}

pub(crate) struct Personal {
    version: i64,
    installation: String,
    owner: String,
    token: String,
    #[cfg(test)]
    url: String,
}

/// The connection `run` belongs to: that of its project if it has one, or that
/// of all other runs. With who asked for it in Slack, and where, if it is from
/// there.
async fn connection_of(
    service: &crate::Inner,
    run: &str,
) -> Result<(String, Option<(String, String)>)> {
    let mut db = service.db.pool().acquire().await?;
    let link = sqlx::query_as("SELECT installation, requester FROM slack_runs WHERE run_id=?")
        .bind(run)
        .fetch_optional(&mut *db)
        .await?;
    let found = Db::run_in(&mut db, run).await?.context("No such run")?;
    let own: Option<String> = sqlx::query_scalar(
        "SELECT project FROM slack_connections WHERE project=? AND installation<>''",
    )
    .bind(crate::project::of(&mut db, &found).await?)
    .fetch_optional(&mut *db)
    .await?;
    Ok((own.unwrap_or_default(), link))
}

/// Give a run the owner's own sign-in to the Slack it belongs to, never to
/// another one.
pub(crate) async fn add_to_run(service: &crate::Inner, run: &str, servers: &Servers) {
    let found = connection_of(service, run).await;
    let personal = found.ok().and_then(|(connection, link)| {
        let personal = crate::lock(&service.slack).get(&connection).cloned()?;
        let allowed = link.is_none_or(|(installation, requester)| {
            installation == personal.installation && requester == personal.owner
        });
        allowed.then_some(personal)
    });
    let name = personal.as_ref().map(|p| slack::mac(p.version));
    let mut given = false;
    for (server, _) in servers.status() {
        if Some(&server) == name.as_ref() {
            given = true;
        } else if slack::personal(&server) {
            // A run waiting on approval can still have its previous servers.
            servers.set(&server, None);
        }
    }
    let (Some(current), Some(name)) = (personal, name) else {
        return;
    };
    if given {
        return;
    }
    let personal = Arc::downgrade(&current);
    #[cfg(not(test))]
    let url = slack::URL;
    #[cfg(test)]
    let url = &current.url;
    servers.set(
        &name,
        Some(Ok(McpStart {
            server: Server::url(url),
            dir: service.home.clone(),
            values: Default::default(),
            // Disconnect drops the only strong reference, even during a run.
            bearer: Some(Arc::new(move || {
                personal
                    .upgrade()
                    .map(|p| p.token.clone())
                    .ok_or_else(|| std::io::Error::other("Slack disconnected"))
            })),
        })),
    );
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
    installation: String,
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
    question: Option<i64>,
    channel: &'a str,
    thread: &'a str,
    ts: Option<&'a str>,
    checkout: Option<(&'a Path, &'a str)>,
    choice: Option<slack_kit::input::Choice>,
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

    fn base(&self) -> &str {
        if self.repos.is_empty() {
            ""
        } else {
            &self.branch
        }
    }

    // Recheck even a form that Slack accepted before the settings changed.
    fn checkout<'a>(
        &'a self,
        repo: &str,
        branch: &'a str,
    ) -> Result<Option<(&'a Path, &'a str)>, &'static str> {
        if self.repos.is_empty() {
            if !repo.is_empty() || !branch.is_empty() {
                return Err(match self.project {
                    Some(_) => {
                        "This project has no Git folder. Leave out `repo=` and `branch=` or add a folder to the project on your Mac."
                    }
                    None => {
                        "No repository is selected. Leave out `repo=` and `branch=` or choose a repository in Slack settings on your Mac."
                    }
                });
            }
            return Ok(None);
        }
        let folder = self
            .folder(repo)
            .ok_or("Choose a repository from Home. Use the folder name, not the full path.")?;
        if !valid_branch(branch) || sensitive(branch) {
            return Err("Choose HEAD or a valid local branch.");
        }
        Ok(Some((folder, branch)))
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
        self.store.github().await.ok()?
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
        let run = self
            .service
            .0
            .db
            .run(&link.run_id)
            .await?
            .context("No such run")?;
        let run = self.describe(run, Some(link))?;
        self.channel(&link.channel, link.code()).await?;
        Ok(run)
    }

    fn available(&self, run: crate::Run, link: Option<&Link>) -> Result<api::Run> {
        let run = self.describe(run, link)?;
        here(&run)?;
        Ok(run)
    }

    fn describe(&self, run: crate::Run, link: Option<&Link>) -> Result<api::Run> {
        if let Some(link) = link {
            ensure!(
                link.installation == self.key
                    && link.requester == self.owner
                    && link.run_id == run.id
            );
        }
        let copied = Path::new(&run.workspace).starts_with(&self.service.0.copies);
        ensure!(copied || run.coordinator);
        let own = self.project_id();
        let (repo, branch) = if run.coordinator {
            // The owner spoke to it here, and only its project's own Slack
            // links one.
            ensure!(link.is_some() && own.is_some() && run.project.as_ref() == own);
            (String::new(), String::new())
        } else if run.plain {
            // A private folder alone never grants Slack access to a desktop run.
            ensure!(link.is_some() && run.worktree.is_none());
            // Nor does having been this Slack's while it was for another project.
            ensure!(own.is_none() || run.project.as_ref() == own);
            (String::new(), String::new())
        } else {
            // Selecting a new location with the same name must not give it
            // the old one's runs.
            let copy = run.worktree.context("Slack requires a separate worktree")?;
            ensure!(self.repos.contains(&copy.folder) && run.workspace == copy.root);
            let repo = alias(&copy.folder).context("No repository name")?;
            (repo.to_owned(), copy.from)
        };
        ensure!(
            ![&run.title, &run.model, &branch]
                .iter()
                .any(|s| sensitive(s))
        );
        Ok(api::Run {
            id: run.id,
            title: run.title,
            coordinator: run.coordinator,
            project: run.project,
            delegated: run.delegated,
            repo,
            branch,
            model: run.model,
            effort: run.effort,
            status: run.status.into(),
            asks: run.asks,
            problem: None,
            commands: run.commands,
            subagent_names: run.subagent_names,
            updated_at: run.updated_at,
        })
    }
}
