//! Project saved events, one finished turn at a time. Never stream the
//! model's provisional text, reasoning, tool output or subagent messages.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result};
use api::{Run, Status};
use futures_util::{StreamExt, stream};
use runner_core::event::Event;
use runner_core::github::SITE;
use serde_json::{Value, json};
use slack_kit::output::{NO_ANSWER, card, clear_progress, feedback, final_text, problem, split};
use slack_kit::web::Failure;
use slack_kit::{code, pulls, sensitive};
use tokio::time::{MissedTickBehavior, interval};

use super::{Link, Local};
use crate::db::now;

const REFRESH: i64 = 20 * 60_000;

#[derive(sqlx::FromRow)]
struct Update {
    #[sqlx(flatten)]
    link: Link,
    status: String,
    asks: Option<String>,
    finished: Option<i64>,
    last: i64,
    new_question: bool,
}

impl Local {
    pub(super) async fn updates(&self) -> Result<()> {
        let mut poll = interval(Duration::from_secs(2));
        poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut retry = HashMap::new();
        loop {
            poll.tick().await;
            if let Some(project) = &self.project
                && project.changed(&self.service).await?
            {
                // Its folders are those of its runs. Start again with them.
                return Ok(());
            }
            let at = now();
            retry.retain(|_, until| *until > at);
            // A run can wake up or be interrupted without an event. Don't
            // check channel membership with Slack for every idle run.
            let mut due: Vec<String> = sqlx::query_scalar(
                "SELECT s.run_id FROM slack_runs s JOIN runs r ON r.id=s.run_id
                 WHERE s.installation=? AND s.current_run AND (
                   EXISTS (SELECT 1 FROM events e WHERE e.run_id=s.run_id AND e.seq>s.seen)
                   OR s.shown IS NOT (CASE WHEN r.asks IS NOT NULL THEN 'asking:' || r.asks ELSE r.status END)
                   OR (r.status='running' AND r.asks IS NULL AND s.refreshed<?))
                 ORDER BY s.refreshed LIMIT ?",
            )
            .bind(&self.key)
            .bind(at - REFRESH)
            .bind(32 + retry.len() as i64)
            .fetch_all(self.pool())
            .await?;
            due.retain(|id| !retry.contains_key(id));
            let mut batch = stream::iter(due.into_iter().take(32))
                .map(|id| async move { (self.show(&id).await, id) })
                .buffer_unordered(6);
            while let Some((result, id)) = batch.next().await {
                if result.is_err() {
                    retry.insert(id, now() + 30_000);
                }
            }
        }
    }

    pub(super) async fn show(&self, id: &str) -> Result<()> {
        // Read the cursor, status and first finish in one SQLite snapshot.
        // Another turn may already have finished by the time we get here.
        let Some(update) = sqlx::query_as::<_, Update>(
            "SELECT s.*, r.status, r.asks,
                    min(e.seq) FILTER (WHERE json_extract(e.body,'$.type')='finished') AS finished,
                    coalesce(max(e.seq),s.seen) AS last,
                    count(*) FILTER (WHERE json_extract(e.body,'$.type')='asked')>0 AS new_question
             FROM slack_runs s JOIN runs r ON r.id=s.run_id
             LEFT JOIN events e ON e.run_id=s.run_id AND e.seq>s.seen
             WHERE s.run_id=? AND s.installation=? AND s.current_run GROUP BY s.run_id",
        )
        .bind(id)
        .bind(&self.key)
        .fetch_optional(self.pool())
        .await?
        else {
            return Ok(());
        };
        let link = &update.link;
        let run = self.linked(link).await?;
        if update.finished.is_none()
            && (update.asks != run.asks || update.status != status_name(run.status))
        {
            // The status changed during authorization. Pick it up next poll.
            return Ok(());
        }
        let last = update.finished.unwrap_or(update.last);
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT seq,body FROM events WHERE run_id=? AND seq<=?
               AND json_extract(body,'$.type') IN ('assistant','tool_result','user','finished')
             ORDER BY seq DESC LIMIT 24",
        )
        .bind(id)
        .bind(last)
        .fetch_all(self.pool())
        .await?;
        let recent = rows
            .into_iter()
            .map(|(seq, body)| Ok((seq, serde_json::from_str(&body)?)))
            .collect::<Result<Vec<(i64, Event)>>>()?;
        let status = match (update.finished, recent.first()) {
            (Some(end), Some((seq, Event::Finished { outcome }))) if end == *seq => {
                Status::from(outcome)
            }
            (Some(_), _) => anyhow::bail!("Missing end of Slack turn"),
            (None, _) => run.status,
        };
        let ended = update.finished.is_some();
        let asking = !ended && run.asks.is_some();
        let shown = if asking {
            format!("asking:{}", run.asks.as_deref().unwrap_or_default())
        } else {
            status_name(status).to_owned()
        };
        let changed = shown != link.shown;
        let at = now();
        let refresh = changed
            || ended
            || (asking && update.new_question)
            || (status == Status::Running && !asking && at - link.refreshed >= REFRESH);
        let private = link.channel == self.im;
        let held = !private && !link.code() && !self.direct;
        let title = if link.shown.is_empty() {
            run.title.as_str()
        } else {
            ""
        };
        let mut answer_seq = link.answer_seq;
        let answer = final_text(&recent)
            .filter(|(seq, _)| ended && status == Status::Done && *seq > link.answer_seq);
        let issue = problem(status)
            .or_else(|| (ended && status == Status::Done && answer.is_none()).then_some(NO_ANSWER));
        if asking {
            if refresh {
                self.post_question(link, &run, last).await?;
                self.session(link, "suspended", title).await;
            }
        } else if status == Status::Running {
            if refresh {
                self.session(link, "processing", title).await;
                if link.code() && link.shown.is_empty() && !run.repo.is_empty() {
                    let _ = self.code_properties(link, &run).await;
                }
            }
        } else if changed || ended {
            if let Some((seq, text)) = answer {
                let secret = sensitive(text);
                if !run.repo.is_empty() && !secret && text.contains("/pull/") {
                    self.remember(&run, text).await?;
                }
                if held {
                    self.draft(link, seq).await?;
                } else if secret {
                    self.dm(
                        "I withheld a reply that may contain credentials. Review it in gratefulagents.",
                    )
                    .await?;
                } else {
                    self.deliver(link, &run, seq, text).await?;
                }
                answer_seq = seq;
            } else if let Some(note) = issue {
                self.dm(&format!("Run {} · {note}", run.id)).await?;
            } else if status == Status::Moved || (ended && status == Status::Stopped) {
                let note = if status == Status::Moved {
                    "This run moved to the cloud. Continue there."
                } else {
                    "Stopped. Reply when you want me to continue."
                };
                if held {
                    self.dm(&format!("Run {} · {note}", run.id)).await?;
                } else {
                    self.web
                        .post(&link.channel, &link.thread, note, vec![])
                        .await?;
                }
            }
            let state = if held && answer.is_some() {
                "suspended"
            } else {
                "active"
            };
            self.session(link, state, title).await;
        }

        let mut progress = link.progress_ts.clone();
        if issue.is_some() {
            clear_progress(&self.web, &link.channel, &mut progress).await;
        } else if !held {
            let active = asking || status == Status::Running;
            let (fallback, blocks) = card(&run, &recent, private, asking, status);
            if let Some(ts) = &progress {
                let _ = self.web.update(&link.channel, ts, &fallback, blocks).await;
                if !active {
                    progress = None;
                }
            } else if active {
                progress = self
                    .web
                    .post(&link.channel, &link.thread, &fallback, blocks)
                    .await
                    .ok();
            }
        }
        let saved = sqlx::query(
            "UPDATE slack_runs SET seen=?,shown=?,progress_ts=?,refreshed=?,answer_seq=?
             WHERE run_id=? AND installation=? AND current_run AND channel=? AND thread=?
               AND requester=? AND seen=?",
        )
        .bind(last)
        .bind(shown)
        .bind(progress)
        .bind(if refresh { at } else { link.refreshed })
        .bind(answer_seq)
        .bind(id)
        .bind(&self.key)
        .bind(&link.channel)
        .bind(&link.thread)
        .bind(&link.requester)
        .bind(link.seen)
        .execute(self.pool())
        .await?;
        if saved.rows_affected() == 1 {
            if link.code() && ended && !run.repo.is_empty() {
                self.code_tabs(link, &run, answer.map(|(_, text)| text))
                    .await;
            }
            if changed || ended {
                let _ = self.home().await;
            }
        }
        Ok(())
    }

    pub(super) async fn session(&self, link: &Link, status: &str, title: &str) {
        let mut body =
            json!({"channel_id":link.channel,"status":status,"initiator_user_id":link.requester});
        if !link.code() {
            body["thread_ts"] = json!(link.thread);
        }
        if !title.is_empty() {
            body["title"] = json!(if link.channel == self.im && !sensitive(title) {
                api::title(title)
            } else {
                "gratefulagents run".into()
            });
        }
        let _ = self.web.call("agents.sessions.setStatus", body).await;
    }

    // run.repo is a display alias. Only the selected checkout's verified
    // origin can supply the GitHub URLs for properties and pull tabs.
    async fn code_properties(&self, link: &Link, run: &Run) -> Option<String> {
        let repo = self
            .pull_repo(&run.id, Some(&run.repo))
            .await
            .ok()
            .flatten()?;
        let mut context = run.clone();
        context.repo = format!("{SITE}/{repo}");
        let _ = code::properties(&self.web, &link.channel, &context).await;
        Some(repo)
    }

    async fn code_tabs(&self, link: &Link, run: &Run, answer: Option<&str>) {
        let changes = self.service.changes(&run.id).await;
        let empty = runner_core::changes::Changes::default();
        let updated = code::diff(
            &self.web,
            &link.channel,
            run,
            changes.as_ref().unwrap_or(&empty),
        )
        .await;
        if changes.is_err() || updated.is_err() {
            let _ = self
                .dm("I couldn’t show the complete Code tab diff. Use Review changes in Home.")
                .await;
        }
        if let Some(repo) = self.code_properties(link, run).await
            && let Some(text) = answer.filter(|text| !sensitive(text))
        {
            for n in pulls::numbers(&repo, text) {
                let url = format!("{SITE}/{repo}/pull/{n}");
                if code::pull(&self.web, &link.channel, &url).await.is_err() {
                    let _ = self.dm("Slack couldn’t add the pull request tab. Check the Slack Code GitHub App’s repository access.").await;
                }
            }
        }
    }

    pub(super) async fn markdown(&self, link: &Link, part: &str) -> Result<()> {
        let mut body = json!({"channel":link.channel,"markdown_text":part,"unfurl_links":false,"unfurl_media":false});
        if !link.code() {
            body["thread_ts"] = json!(link.thread);
        }
        self.web.call("chat.postMessage", body).await?;
        Ok(())
    }

    async fn deliver(&self, link: &Link, run: &Run, seq: i64, text: &str) -> Result<()> {
        let (sent, mut stream): (i64, Option<String>) = sqlx::query_as(
            "INSERT INTO slack_delivery(run_id,seq,part)
             SELECT run_id,?,0 FROM slack_runs WHERE run_id=? AND installation=? AND current_run
               AND channel=? AND thread=? AND requester=?
             ON CONFLICT(run_id) DO UPDATE SET seq=excluded.seq,
               part=CASE WHEN slack_delivery.seq=excluded.seq THEN slack_delivery.part ELSE 0 END,
               stream_ts=CASE WHEN slack_delivery.seq=excluded.seq THEN slack_delivery.stream_ts END
             WHERE slack_delivery.seq<=excluded.seq RETURNING part,stream_ts",
        )
        .bind(seq)
        .bind(&link.run_id)
        .bind(&self.key)
        .bind(&link.channel)
        .bind(&link.thread)
        .bind(&link.requester)
        .fetch_one(self.pool())
        .await?;
        let parts = split(text);
        for (index, part) in parts.iter().enumerate().skip(sent as usize) {
            let more = index + 1 < parts.len();
            let blocks = if more {
                vec![]
            } else {
                feedback(run, seq, link.channel == self.im)
            };
            if stream.is_none() {
                let mut body = json!({"channel":link.channel,"markdown_text":part});
                if !link.code() {
                    body["thread_ts"] = json!(link.thread);
                }
                if link.channel != self.im {
                    body["recipient_user_id"] = json!(link.requester);
                    body["recipient_team_id"] = json!(self.team);
                }
                match self.web.call("chat.startStream", body).await {
                    Ok(start) => {
                        let ts = start["ts"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .context("Missing stream timestamp")?;
                        sqlx::query(
                            "UPDATE slack_delivery SET stream_ts=? WHERE run_id=? AND seq=?",
                        )
                        .bind(ts)
                        .bind(&link.run_id)
                        .bind(seq)
                        .execute(self.pool())
                        .await?;
                        stream = Some(ts.to_owned());
                    }
                    // A network error does not mean Slack rejected the text.
                    Err(e) if e.downcast_ref() == Some(&Failure::Unsupported) => {
                        self.markdown(link, part).await?;
                    }
                    Err(e) => return Err(e),
                }
            }
            let attached = if let Some(ts) = stream.take() {
                let status = if more { "processing" } else { "active" };
                self.stop_stream(link, &ts, status, &blocks).await?
            } else {
                false
            };
            sqlx::query("UPDATE slack_delivery SET stream_ts=NULL,part=? WHERE run_id=? AND seq=?")
                .bind((index + 1) as i64)
                .bind(&link.run_id)
                .bind(seq)
                .execute(self.pool())
                .await?;
            if !attached && !blocks.is_empty() {
                let _ = self
                    .web
                    .post(&link.channel, &link.thread, "Was this useful?", blocks)
                    .await;
            }
        }
        Ok(())
    }

    async fn stop_stream(
        &self,
        link: &Link,
        ts: &str,
        status: &str,
        blocks: &[Value],
    ) -> Result<bool> {
        let body = json!({"channel":link.channel,"ts":ts,"session_status":status,"blocks":blocks});
        match self.web.call("chat.stopStream", body).await {
            Ok(_) => Ok(true),
            Err(e) if e.downcast_ref() == Some(&Failure::Stopped) => Ok(true),
            Err(e) if e.downcast_ref() == Some(&Failure::Unsupported) => {
                let plain = json!({"channel":link.channel,"ts":ts});
                if let Err(e) = self.web.call("chat.stopStream", plain).await
                    && e.downcast_ref() != Some(&Failure::Stopped)
                {
                    return Err(e);
                }
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }
}

fn status_name(status: Status) -> &'static str {
    match status {
        Status::Running => "running",
        Status::Asking => "asking",
        Status::Done => "done",
        Status::Stopped => "stopped",
        Status::Limit => "limit",
        Status::Failed => "failed",
        Status::Interrupted => "interrupted",
        Status::Moved => "moved",
    }
}
