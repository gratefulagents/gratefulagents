//! A project's own Slack. Its runs are the project's, and the owner can speak
//! to the project's conversation in their DM with the bot. That is one run,
//! which goes on in the thread they last wrote to it in, and in the app.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use api::{Code, NewRun, Server, project, slack};
use runner_core::project::Listing;
use serde_json::Value;
use slack_kit::context::Task;
use slack_kit::input;
use slack_kit::output::clear_progress;
use tokio::time::sleep;
use uuid::Uuid;

use super::input::{Link, root};
use super::web::Failure;
use super::{Slack, connection, field};
use crate::runs::{self, Tx};
use crate::watch::{self, Signal};
use crate::{PgServer, projects};

/// The project a Slack is for, as its listener knows it. The runs of its Slack
/// go by its name and repositories.
pub(super) struct Own {
    pub(super) id: Uuid,
    pub(super) listing: Listing,
    title: String,
}

impl Own {
    /// None if it is gone.
    pub(super) async fn find(server: &PgServer, id: Uuid) -> api::Result<Option<Self>> {
        let found = projects::get_by_id(&server.0.pool, &id.to_string()).await;
        let project = match found {
            Err(error) if error.code == Code::NotFound => return Ok(None),
            project => project?,
        };
        Ok(Some(Self {
            id,
            title: project.title(),
            listing: project.listing().ok_or_else(project::gone)?,
        }))
    }
}

impl Slack<'_> {
    pub(super) fn project_id(&self) -> Option<Uuid> {
        self.project.as_ref().map(|own| own.id)
    }

    /// The project as Slack is told of it.
    pub(super) fn kit_project(&self) -> Option<slack_kit::Project<'_>> {
        self.project.as_ref().map(|own| slack_kit::Project {
            id: &own.listing.id,
            title: &own.title,
            conversation: self.config.conversation,
        })
    }

    /// Returns once its project is not what this listener began with, which
    /// then has to begin again: the repositories are those of its runs. Or
    /// once the deployment has the same app.
    pub(super) async fn outdated(&self) -> Result<()> {
        let Some(own) = &self.project else {
            return std::future::pending().await;
        };
        let mut signals = self.server.0.signals.subscribe();
        loop {
            let now = Own::find(&self.server, own.id).await?;
            if now.is_none_or(|now| now.listing != own.listing)
                || connection::deployed(&self.server, &self.app_id).await?
            {
                return Ok(());
            }
            let again = sleep(Duration::from_secs(60));
            watch::changed(&self.server, &mut signals, again, |s| s == Signal::Slack).await;
        }
    }

    /// The branch new runs on `repo` start from, unless they name another.
    pub(super) fn branch_of(&self, repo: &str) -> String {
        let repos = match &self.project {
            Some(own) => slack::repositories(&own.listing.workspaces),
            None => Vec::new(),
        };
        let own = repos.into_iter().find(|(name, _)| name == repo);
        own.map_or_else(|| self.branch.clone(), |(_, branch)| branch)
    }

    /// The conversation of this Slack's project, if there is one yet.
    pub(super) async fn lead(&self) -> Result<Option<Uuid>> {
        Ok(
            sqlx::query_scalar("SELECT id FROM runs WHERE coordinates = $1")
                .bind(self.project_id())
                .fetch_optional(&self.server.0.pool)
                .await?,
        )
    }

    /// The project whose conversation the owner spoke to in `thread` of the DM.
    /// This Slack can have been for another one then.
    pub(super) async fn spoken(&self, thread: &str) -> Result<Option<Uuid>> {
        Ok(sqlx::query_scalar(
            "SELECT project FROM slack_project_threads
             WHERE team = $1 AND bot = $2 AND owner = $3 AND thread = $4",
        )
        .bind(&self.team)
        .bind(&self.bot_id)
        .bind(&self.owner)
        .bind(thread)
        .fetch_optional(&self.server.0.pool)
        .await?)
    }

    /// Where all that the owner says to the conversation waits, whatever the
    /// thread: it is one run, and reads it in order.
    pub(super) fn lead_lane(&self) -> String {
        format!("{}:", self.im)
    }

    /// Whether what the owner wrote goes to the conversation.
    pub(super) async fn for_lead(&self, event: &Value) -> Result<bool> {
        if self.project.is_none() || field(event, "channel") != self.im {
            return Ok(false);
        }
        if let Some(known) = input::for_conversation(event, &self.bot_id, self.conversation) {
            return Ok(known);
        }
        let thread = root(event);
        // What began the thread can still wait there.
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM slack_project_threads WHERE team = $1 AND bot = $2
                   AND owner = $3 AND thread = $4 AND project = $5)
                 OR EXISTS (SELECT FROM slack_inbox WHERE team = $1 AND bot = $2
                   AND owner = $3 AND delivery = $6 AND lane = $7)",
        )
        .bind(&self.team)
        .bind(&self.bot_id)
        .bind(&self.owner)
        .bind(thread)
        .bind(self.project_id())
        .bind(input::key(&self.im, thread))
        .bind(self.lead_lane())
        .fetch_one(&self.server.0.pool)
        .await?)
    }

    /// The conversation as of `thread` in the DM, where the owner spoke to it.
    pub(super) async fn lead_in(&self, thread: &str) -> Result<Option<Link>> {
        let Some(lead) = self.lead().await? else {
            return Ok(None);
        };
        let link = self.link(lead).await?;
        Ok(link.map(|link| Link {
            // What it said since is in another one.
            last_message: link.last_message.filter(|_| link.thread == thread),
            thread: thread.to_owned(),
            ..link
        }))
    }

    /// Pass on what the owner said to the conversation, which begins with it
    /// if there is none yet.
    pub(super) async fn tell(&self, id: i64, thread: &str, ts: &str, task: Task) -> Result<()> {
        let own = self.project.as_ref().context("No project")?;
        let message = task.request.checked()?;
        let lead = self.lead().await?;
        let before = match lead {
            Some(lead) => self.link(lead).await?,
            None => None,
        };
        let mut tx = self.claim(id).await?;
        let run = match lead {
            Some(run) => {
                runs::send_in(&mut tx, run, message, task.background).await?;
                run
            }
            None => {
                let mut new = NewRun::new("", "", &message.text, &self.model);
                new.effort.clone_from(&self.effort);
                new.images = message.images;
                let made =
                    projects::coordinate(&mut tx, own.id, new.checked()?, task.background).await;
                match made {
                    Ok(run) => run.context("The conversation’s id is taken")?.id.parse()?,
                    // It was begun in the app in this very moment.
                    Err(error) if error.code == Code::Conflict => return Err(Failure::Retry.into()),
                    Err(error) => return Err(error.into()),
                }
            }
        };
        self.go_on_in(&mut tx, run, thread, ts).await?;
        runs::commit(tx).await?;
        let _ = self.server.read_now(&run.to_string()).await;
        if let Some(mut before) = before.filter(|link| link.thread != thread) {
            clear_progress(&self.web, &self.im, &mut before.progress_ts).await;
        }
        Ok(())
    }

    /// Have `run`, the conversation, go on in `thread`, where the owner wrote
    /// the message `ts`. An older run of the thread can still be resumed from
    /// Home.
    async fn go_on_in(&self, tx: &mut Tx, run: Uuid, thread: &str, ts: &str) -> Result<()> {
        sqlx::query(
            "UPDATE slack_runs SET current_run = FALSE WHERE team = $1 AND bot = $2 AND owner = $3
             AND channel = $4 AND thread = $5 AND current_run AND run_id <> $6",
        )
        .bind(&self.team)
        .bind(&self.bot_id)
        .bind(&self.owner)
        .bind(&self.im)
        .bind(thread)
        .bind(run)
        .execute(&mut **tx)
        .await?;
        // What was said in the app before stays there.
        let linked = sqlx::query(
            "INSERT INTO slack_runs AS s
               (run_id, team, bot, owner, requester, channel, thread, last_message, project, seen)
             VALUES ($1, $2, $3, $4, $4, $5, $6, $7, $8,
               COALESCE((SELECT MAX(seq) FROM events WHERE run_id = $1), 0))
             ON CONFLICT (run_id) DO UPDATE SET current_run = TRUE, retry_at = 0,
               last_message = EXCLUDED.last_message, project = EXCLUDED.project,
               progress_ts = CASE WHEN s.thread = EXCLUDED.thread THEN s.progress_ts END,
               shown = CASE WHEN s.thread = EXCLUDED.thread THEN s.shown ELSE '' END,
               thread = EXCLUDED.thread
             WHERE (s.team, s.bot, s.owner, s.requester, s.channel)
               = (EXCLUDED.team, EXCLUDED.bot, EXCLUDED.owner, EXCLUDED.requester, EXCLUDED.channel)",
        )
        .bind(run)
        .bind(&self.team)
        .bind(&self.bot_id)
        .bind(&self.owner)
        .bind(&self.im)
        .bind(thread)
        .bind(ts)
        .bind(self.project_id())
        .execute(&mut **tx)
        .await?;
        ensure!(
            linked.rows_affected() == 1,
            "The conversation is in another Slack."
        );
        sqlx::query(
            "INSERT INTO slack_project_threads (team, bot, owner, thread, project)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
        )
        .bind(&self.team)
        .bind(&self.bot_id)
        .bind(&self.owner)
        .bind(thread)
        .bind(self.project_id())
        .execute(&mut **tx)
        .await?;
        Ok(())
    }
}
