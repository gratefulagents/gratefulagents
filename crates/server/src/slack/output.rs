//! Project the saved run events into Slack. A cursor survives reconnects;
//! only finished answers leave the server, never reasoning, raw tool output,
//! subagent transcripts, or provisional text that the model can retract.

use std::time::Duration;

use anyhow::{Context, Result};
use api::{Run, Status};
use futures_util::{StreamExt, stream};
use runner_core::event::{Event, ToolStatus};
use serde_json::{Value, json};
use tokio::time::interval;
use tracing::warn;
use uuid::Uuid;

use super::actions::{button, literal};
use super::input::Link;
use super::web::Failure;
use super::{Slack, code, field, pulls, sensitive};
use crate::runs;

impl Slack<'_> {
    pub(super) fn allowed(&self, link: &Link) -> bool {
        if link.code() {
            self.code && link.requester == self.owner
        } else {
            self.can_use(&link.requester, &link.channel)
        }
    }

    pub(super) async fn session(&self, link: &Link, status: &str, title: &str) {
        let mut body =
            json!({"channel_id":link.channel,"status":status,"initiator_user_id":link.requester});
        if !link.code() {
            body["thread_ts"] = json!(link.thread);
        }
        if !title.is_empty() {
            body["title"] = json!(if link.channel == self.im || link.code() {
                api::title(title)
            } else {
                "Grateful run".into()
            });
        }
        let _ = self.web.call("agents.sessions.setStatus", body).await;
    }

    pub(super) async fn updates(&self) -> Result<()> {
        let mut poll = interval(Duration::from_secs(2));
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            poll.tick().await;
            // A changed status without an event is significant: the runner
            // can go away, or wake on an input it hasn't saved yet.
            let due: Vec<Uuid> = sqlx::query_scalar(
                "SELECT s.run_id FROM slack_runs s JOIN runs r ON r.id=s.run_id
                WHERE s.team=$1 AND s.bot=$2 AND s.owner=$3 AND current_run AND retry_at <= now_ms() AND (
                  EXISTS (SELECT FROM events e WHERE e.run_id=s.run_id AND e.seq>s.seen)
                  OR s.shown IS DISTINCT FROM (CASE WHEN r.asks IS NOT NULL THEN 'asking:' || r.asks ELSE r.status END)
                  OR (r.status='running' AND r.asks IS NULL AND s.refreshed < now_ms()-1200000))
                ORDER BY s.refreshed LIMIT 32",
            )
            .bind(&self.team)
            .bind(&self.bot_id)
            .bind(&self.owner)
            .fetch_all(&self.server.0.pool)
            .await?;
            stream::iter(due)
                .for_each_concurrent(6, |id| async move {
                    if self.show(id).await.is_err() {
                        warn!("Could not deliver a Slack update. Retrying.");
                        let _ = sqlx::query(
                            "UPDATE slack_runs SET retry_at=now_ms()+30000 WHERE run_id=$1",
                        )
                        .bind(id)
                        .execute(&self.server.0.pool)
                        .await;
                    }
                })
                .await;
        }
    }

    pub(super) async fn show(&self, id: Uuid) -> Result<()> {
        let Some(link) = self.link(id).await? else {
            return Ok(());
        };
        // Snapshot status and the next turn boundary together. Otherwise a
        // finish between reading the boundary and MAX(seq) can be skipped.
        let pool = &self.server.0.pool;
        let mut tx = runs::begin(pool).await?;
        let run = runs::lock(&mut tx, id).await?.run;
        let (end, new_question, now): (Option<i64>, bool, i64) = sqlx::query_as(
            r#"SELECT min(seq) FILTER (WHERE starts_with(body,'{"type":"finished"')),
                      count(*) FILTER (WHERE starts_with(body,'{"type":"asked"')) > 0, now_ms()
               FROM events WHERE run_id=$1 AND seq>$2"#,
        )
        .bind(id)
        .bind(link.seen)
        .fetch_one(&mut *tx)
        .await?;
        let last = match end {
            Some(end) => end,
            None => runs::last_seq(&mut tx, id).await?,
        };
        runs::commit(tx).await?;
        if !link.current_run || !self.allowed(&link) || !self.permitted(&run) {
            sqlx::query("UPDATE slack_runs SET retry_at=now_ms()+60000 WHERE run_id=$1")
                .bind(id)
                .execute(&self.server.0.pool)
                .await?;
            return Ok(());
        }
        if link.code() {
            code::check(&self.web, &link.channel).await?;
        } else if link.channel != self.im {
            self.web.internal(&link.channel).await?;
        }
        // Stop at the first completed turn, even if another has already begun.
        let latest: Vec<(i64, String)> = sqlx::query_as(
            r#"SELECT seq,body FROM events WHERE run_id=$1 AND seq<=$2
               AND (starts_with(body,'{"type":"assistant"') OR starts_with(body,'{"type":"tool_result"')
                 OR starts_with(body,'{"type":"user"') OR starts_with(body,'{"type":"finished"'))
               ORDER BY seq DESC LIMIT 24"#,
        )
        .bind(id)
        .bind(last)
        .fetch_all(pool)
        .await?;
        let recent = latest
            .iter()
            .map(|(seq, s)| Ok((*seq, serde_json::from_str(s)?)))
            .collect::<Result<Vec<(i64, Event)>>>()?;
        let outcome = match recent.first() {
            Some((seq, Event::Finished { outcome })) if Some(*seq) == end => Some(outcome),
            _ => None,
        };
        let status = outcome.map(Status::from).unwrap_or(run.status);
        let asking = outcome.is_none() && run.asks.is_some();
        let shown = if asking {
            format!("asking:{}", run.asks.as_deref().unwrap_or_default())
        } else {
            runs::status_name(status).into()
        };
        let changed = link.shown != shown;
        let refresh = changed
            || (asking && new_question)
            || end.is_some()
            || (status == Status::Running && !asking && now - link.refreshed >= 1_200_000);
        let mut progress = link.progress_ts.clone();
        let held = link.channel != self.im && !link.code() && !self.direct;
        let mut answer_seq = link.answer_seq;
        let title = if link.shown.is_empty() {
            run.title.as_str()
        } else {
            ""
        };
        if asking {
            if refresh {
                self.question(&run).await?;
                self.session(&link, "suspended", title).await;
            }
        } else if status == Status::Running {
            if refresh {
                self.session(&link, "processing", title).await;
                if link.code() {
                    let _ = code::properties(&self.web, &link.channel, &run).await;
                }
            }
        } else if changed || end.is_some() {
            let mut suspended = false;
            if let Some((seq, text)) = final_text(&recent).filter(|(seq, _)| {
                status == Status::Done && end.is_some() && *seq > link.answer_seq
            }) {
                pulls::remember(self, &run, text).await?;
                if held {
                    self.draft(&link, seq, text).await?;
                    suspended = true;
                } else if sensitive(text) {
                    self.dm(
                        "I withheld a reply that may contain credentials. Review it in Grateful.",
                    )
                    .await?;
                } else {
                    self.deliver(&link, &run, seq, text).await?;
                }
                answer_seq = seq;
            } else if end.is_some() || matches!(status, Status::Interrupted | Status::Moved) {
                let note = match status {
                    Status::Moved => "This run moved to your Mac. Continue there.",
                    Status::Limit => "Reached the turn limit. Send another message to continue.",
                    Status::Interrupted => "The runner disconnected. Reply to restart it.",
                    Status::Stopped => "Stopped. Reply when you want me to continue.",
                    Status::Failed => {
                        "The run failed. Check the sign-in and checkout in Grateful, then reply to retry."
                    }
                    _ => "Finished without a written answer. Reply to continue.",
                };
                if held {
                    self.dm(&format!("{} · {note}", super::actions::escaped(&run.title)))
                        .await?;
                } else {
                    self.web
                        .post(&link.channel, &link.thread, note, vec![])
                        .await?;
                }
            }
            self.session(&link, if suspended { "suspended" } else { "active" }, title)
                .await;
        }
        if !held {
            let active = asking || status == Status::Running;
            let private = link.channel == self.im;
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
        sqlx::query(
            "UPDATE slack_runs SET seen=$2,shown=$3,progress_ts=$4,refreshed=$8,answer_seq=$5,retry_at=0
             WHERE run_id=$1 AND channel=$6 AND thread=$7 AND current_run",
        )
        .bind(id)
        .bind(last)
        .bind(shown)
        .bind(progress)
        .bind(answer_seq)
        .bind(&link.channel)
        .bind(&link.thread)
        .bind(if refresh { now } else { link.refreshed })
        .execute(pool)
        .await?;
        if changed || end.is_some() {
            let _ = self.home().await;
        }
        if link.code() && end.is_some() {
            let _ = code::properties(&self.web, &link.channel, &run).await;
            let changes = self.changes(&run).await;
            let empty = runner_core::changes::Changes { files: vec![] };
            let updated = code::diff(
                &self.web,
                &link.channel,
                &run,
                changes.as_ref().unwrap_or(&empty),
            )
            .await;
            if changes.is_err() || updated.is_err() {
                let _ = self
                    .dm("I couldn’t show the complete Code tab diff. Use Review changes in Home.")
                    .await;
            }
            if let Some((_, text)) =
                final_text(&recent).filter(|(_, text)| status == Status::Done && !sensitive(text))
            {
                let repo = run.repo.trim_start_matches("https://github.com/");
                for n in pulls::numbers(repo, text) {
                    if code::pull(
                        &self.web,
                        &link.channel,
                        &format!("https://github.com/{repo}/pull/{n}"),
                    )
                    .await
                    .is_err()
                    {
                        let _ = self.dm("The PR link works, but Slack couldn’t add a tab. Check the Slack Code GitHub App’s repository access.").await;
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) async fn publish(&self, channel: &str, thread: &str, text: &str) -> Result<()> {
        for part in split(text) {
            let mut body = json!({"channel":channel,"markdown_text":part,"unfurl_links":false,"unfurl_media":false});
            if !thread.is_empty() {
                body["thread_ts"] = json!(thread);
            }
            self.web.call("chat.postMessage", body).await?;
        }
        Ok(())
    }

    async fn deliver(&self, link: &Link, run: &Run, seq: i64, text: &str) -> Result<()> {
        let pool = &self.server.0.pool;
        let (sent, mut stream): (i32, Option<String>) = sqlx::query_as(
            "INSERT INTO slack_delivery(run_id,seq,part) VALUES($1,$2,0)
             ON CONFLICT(run_id) DO UPDATE SET seq=$2,
               part=CASE WHEN slack_delivery.seq=$2 THEN slack_delivery.part ELSE 0 END,
               stream_ts=CASE WHEN slack_delivery.seq=$2 THEN slack_delivery.stream_ts END
             RETURNING part,stream_ts",
        )
        .bind(link.run_id)
        .bind(seq)
        .fetch_one(pool)
        .await?;
        let pieces = split(text);
        for (index, part) in pieces.iter().enumerate().skip(sent as usize) {
            let more = index + 1 < pieces.len();
            let mut body = json!({"channel":link.channel,"markdown_text":part});
            if !link.code() {
                body["thread_ts"] = json!(link.thread);
            }
            if link.channel != self.im {
                body["recipient_user_id"] = json!(link.requester);
                body["recipient_team_id"] = json!(self.team);
            }
            let blocks = if more {
                vec![]
            } else {
                feedback(run, seq, link.channel == self.im)
            };
            if stream.is_none() {
                match self.web.call("chat.startStream", body).await {
                    Ok(start) => {
                        let ts = start["ts"].as_str().context("No stream timestamp")?;
                        sqlx::query(
                            "UPDATE slack_delivery SET stream_ts=$2 WHERE run_id=$1 AND seq=$3",
                        )
                        .bind(link.run_id)
                        .bind(ts)
                        .bind(seq)
                        .execute(pool)
                        .await?;
                        stream = Some(ts.into());
                    }
                    // Never fall back on a network error: Slack may have already
                    // accepted the text even though its response was lost.
                    Err(error) if error.downcast_ref() == Some(&Failure::Unsupported) => {
                        self.publish(&link.channel, &link.thread, part).await?;
                    }
                    Err(error) => return Err(error),
                }
            }
            let ts = stream.take();
            if let Some(ts) = &ts {
                let status = if more { "processing" } else { "active" };
                let mut stopped = self.web.call("chat.stopStream",
                    json!({"channel":link.channel,"ts":ts,"session_status":status,"blocks":blocks})).await;
                if stopped
                    .as_ref()
                    .is_err_and(|e| e.downcast_ref() == Some(&Failure::Unsupported))
                {
                    stopped = self
                        .web
                        .call("chat.stopStream", json!({"channel":link.channel,"ts":ts}))
                        .await;
                }
                if let Err(error) = stopped
                    && error.downcast_ref() != Some(&Failure::Stopped)
                {
                    return Err(error);
                }
            }
            sqlx::query(
                "UPDATE slack_delivery SET stream_ts=NULL,part=$2 WHERE run_id=$1 AND seq=$3",
            )
            .bind(link.run_id)
            .bind((index + 1) as i32)
            .bind(seq)
            .execute(pool)
            .await?;
            if ts.is_none() && !blocks.is_empty() {
                let _ = self
                    .web
                    .post(&link.channel, &link.thread, "Was this useful?", blocks)
                    .await;
            }
        }
        Ok(())
    }
}

fn final_text(events: &[(i64, Event)]) -> Option<(i64, &str)> {
    let mut events = events.iter();
    if matches!(events.clone().next(), Some((_, Event::Finished { .. }))) {
        events.next();
    }
    match events.next()? {
        (
            seq,
            Event::Assistant {
                text,
                calls,
                paused: false,
                ..
            },
        ) if calls.is_empty() && !text.trim().is_empty() => Some((*seq, text)),
        _ => None,
    }
}

fn feedback(run: &Run, seq: i64, private: bool) -> Vec<Value> {
    let mut blocks = vec![
        json!({"type":"context_actions","elements":[{"type":"feedback_buttons","action_id":"feedback",
        "positive_button":{"text":literal("Helpful"),"value":format!("{}:{seq}:yes",run.id)},
        "negative_button":{"text":literal("Not helpful"),"value":format!("{}:{seq}:no",run.id)}}]}),
    ];
    if private {
        blocks.push(json!({"type":"actions","elements":[button("changes","Review changes",&run.id),button("resume","Follow up",&run.id),button("test","Run tests",&run.id),button("pr","Draft PR",&run.id)]}));
    }
    blocks
}

// 12,000 characters is the limit across the entire stream, not per append.
fn split(mut text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    while let Some((n, _)) = text.char_indices().nth(12_000) {
        let n = text[..n]
            .rfind('\n')
            .filter(|i| *i > n / 2)
            .map_or(n, |i| i + 1);
        parts.push(&text[..n]);
        text = &text[n..];
    }
    if !text.is_empty() {
        parts.push(text);
    }
    parts
}

fn card(
    run: &Run,
    events: &[(i64, Event)],
    private: bool,
    asking: bool,
    status: Status,
) -> (String, Vec<Value>) {
    let label = match status {
        _ if asking => "Waiting for permission",
        Status::Running => "Working",
        Status::Done => "Finished",
        Status::Failed => "Failed",
        _ => "Stopped",
    };
    let heading = if private {
        format!(
            "{label}  ·  {} on {}",
            run.repo.trim_start_matches("https://github.com/"),
            run.branch
        )
    } else {
        format!("Grateful  ·  {label}")
    };
    let mut steps = Vec::new();
    for (index, (seq, event)) in events.iter().enumerate() {
        if matches!(event, Event::Finished { .. })
            && (index > 0 || status == Status::Running || asking)
        {
            break;
        }
        let Event::Assistant { calls, .. } = event else {
            continue;
        };
        for (n, call) in calls.iter().enumerate().rev().take(6 - steps.len()) {
            let done = events.iter().find_map(|(_, result)| match result {
                Event::ToolResult {
                    call_id, status, ..
                } if call_id == &call.id => Some(status),
                _ => None,
            });
            let mark = match done {
                Some(ToolStatus::Ok) => "complete",
                Some(ToolStatus::Error | ToolStatus::Interrupted) => "error",
                Some(ToolStatus::Running) => "in_progress",
                None if asking || status == Status::Running => "in_progress",
                None => "error",
            };
            let label = match call.name.as_str() {
                "shell" | "write_stdin" => "Run command",
                "read_file" => "Read file",
                "apply_patch" => "Edit files",
                "subagent" => "Delegate work",
                "update_plan" => "Update plan",
                "view_image" => "Inspect image",
                _ => "Use tool",
            };
            let desc = field(&call.arguments, "description");
            let detail = if private && !desc.trim().is_empty() && !sensitive(desc) {
                api::title(desc)
            } else {
                label.into()
            };
            steps.push(json!({"task_id":format!("{seq}-{n}"),"title":detail,"status":mark}));
        }
        if steps.len() == 6 {
            break;
        }
    }
    steps.reverse();
    let mut blocks = vec![if steps.is_empty() {
        json!({"type":"section","text":literal(&heading)})
    } else {
        json!({"type":"plan","title":heading,"tasks":steps})
    }];
    if private && (asking || status == Status::Running) {
        blocks.push(json!({"type":"actions","elements":[button("stop","Stop",&run.id),button("resume","Steer",&run.id),button("changes","Review changes",&run.id)]}));
    }
    (heading, blocks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paused_provider_turn_is_not_a_final_answer() {
        let event = serde_json::from_value(json!({
            "type":"assistant", "calls":[], "text":"Still searching", "paused":true
        }))
        .unwrap();
        assert!(final_text(&[(1, event)]).is_none());
    }

    #[test]
    fn slack_limits_apply_to_whole_streams_and_preserve_unicode() {
        let long = format!("{}\n{}", "🐙".repeat(11000), "î".repeat(26000));
        let parts = split(&long);
        assert!(parts.iter().all(|s| s.chars().count() <= 12000));
        assert_eq!(parts.concat(), long);
        assert!(parts[0].ends_with('\n'));
    }
}
