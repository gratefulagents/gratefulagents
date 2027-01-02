//! Permission belongs to the owner, even for work requested in a channel.
//! The button names an immutable event. A later ask can reuse its call ID.

use anyhow::Result;
use api::{Run, Status};
use runner_core::event::{Answer, Event};
use runner_core::project::asks_about;
use runner_core::tools::visible;
use serde_json::{Value, json};
use slack_kit::{button, identifier, literal, sensitive};

use super::{Link, Local};
use crate::project;

impl Local {
    pub(super) async fn question(&self, run: &Run) -> Result<()> {
        if run.asks.is_none() {
            return Ok(());
        }
        let Some(link) = self.link(&run.id).await?.filter(|l| l.current_run) else {
            return Ok(());
        };
        let current = self.checked(&link).await?;
        if current.asks == run.asks {
            self.post_question(&link, &current, i64::MAX).await?;
        }
        Ok(())
    }

    // The progress loop has already checked the link and its channel.
    pub(super) async fn post_question(&self, link: &Link, run: &Run, through: i64) -> Result<()> {
        let Some(mut card) = self.approval(link, run).await? else {
            return Ok(());
        };
        if card.seq > through {
            return Ok(()); // A newer ask belongs to the next update.
        }
        let thread = if link.channel == self.im {
            &link.thread
        } else {
            ""
        };
        card.buttons(&run.id);
        self.web
            .post(
                &self.im,
                thread,
                "gratefulagents needs your permission.",
                card.blocks,
            )
            .await?;
        Ok(())
    }

    // Only routed here for an action by the owner in the owner's DM.
    pub(super) async fn decide(&self, value: &str, yes: bool, message_ts: &str) -> Result<()> {
        let Some((id, seq)) = value.split_once(':') else {
            return Ok(());
        };
        let Ok(seq) = seq.parse::<i64>() else {
            return Ok(());
        };
        if seq <= 0 || message_ts.is_empty() || id.is_empty() {
            return Ok(());
        }
        let Some(link) = self.link(id).await?.filter(|l| l.current_run) else {
            return Ok(());
        };
        let run = self.checked(&link).await?;
        let Some(mut card) = self.approval(&link, &run).await? else {
            return Ok(());
        };
        let Some(answer) = card.answer(seq, yes) else {
            return Ok(());
        };
        // The transaction rechecks both the sequence and the exact call. A
        // stale click or a retry after a failed chat.update changes nothing.
        if self.answer(&link, seq, &card.call_id, answer).await? {
            let decision = if yes { "Allowed once." } else { "Denied." };
            card.blocks.push(section(decision));
            self.web
                .update(&self.im, message_ts, decision, card.blocks)
                .await?;
        }
        Ok(())
    }

    async fn approval(&self, link: &Link, run: &Run) -> Result<Option<Card>> {
        let Some(call) = &run.asks else {
            return Ok(None);
        };
        if run.status == Status::Moved || !link.current_run || !identifier(&self.im, "D") {
            return Ok(None);
        }
        // Subagents can keep writing while the main agent waits. Look at the
        // last event of its own, not the last question in the history.
        let row: Option<(i64, String)> = sqlx::query_as(
            "SELECT e.seq,e.body FROM events e JOIN slack_runs s USING(run_id)
             JOIN runs r ON r.id=s.run_id
             WHERE s.run_id=? AND s.installation=? AND s.current_run
               AND s.channel=? AND s.thread=? AND s.requester=? AND r.asks=?
               AND r.status<>'moved' AND json_extract(e.body,'$.type') IS NOT 'subagent'
             ORDER BY e.seq DESC LIMIT 1",
        )
        .bind(&run.id)
        .bind(&self.key)
        .bind(&link.channel)
        .bind(&link.thread)
        .bind(&link.requester)
        .bind(call)
        .fetch_optional(self.pool())
        .await?;
        let Some((seq, body)) = row else {
            return Ok(None);
        };
        let event: Event = serde_json::from_str(&body)?;
        let other = match &event {
            Event::Asked { tool, scope, .. } => asks_about(tool, scope),
            _ => None,
        };
        let title = match other {
            Some(other) => project::title_of(self.pool(), &run.id, other).await?,
            None => None,
        };
        let mut card = Card::new(run, link, &self.im, seq, event);
        if let (Some(card), Some(title)) = (&mut card, title) {
            card.about(&title);
        }
        Ok(card)
    }
}

struct Card {
    seq: i64,
    call_id: String,
    allow: bool,
    blocks: Vec<Value>,
}

fn section(text: &str) -> Value {
    json!({"type":"section", "expand":true, "text":literal(text)})
}

fn safe(text: &str, limit: usize) -> bool {
    text.len() <= limit && !text.trim().is_empty() && visible(text) == text && !sensitive(text)
}

impl Card {
    fn new(run: &Run, link: &Link, im: &str, seq: i64, event: Event) -> Option<Self> {
        let Event::Asked {
            call_id,
            tool,
            scope,
            reason,
            reviewer,
            secrets,
        } = event
        else {
            return None;
        };
        if run.id != link.run_id
            || run.asks.as_deref() != Some(&call_id)
            || call_id.is_empty()
            || !identifier(&link.requester, "UW")
            || !identifier(&link.channel, "CGD")
            || link.thread.len() > 32
            || !link.thread.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        {
            return None;
        }
        let origin = if link.channel == im {
            format!("your private DM ({})", link.channel)
        } else if link.code() {
            format!("Slack Code channel {}", link.channel)
        } else {
            format!("channel {}, thread {}", link.channel, link.thread)
        };
        let title = if safe(&run.title, 320) && !run.title.contains('\n') {
            &run.title
        } else {
            "See gratefulagents for the task"
        };
        // checked() supplies the configured alias, not the Mac workspace.
        let repo = run.repo.trim_start_matches("https://github.com/");
        let repo = if run.coordinator {
            "Project conversation"
        } else if run.repo.is_empty() {
            "No repository selected"
        } else if safe(repo, 140) && !repo.starts_with('/') && !repo.contains('\n') {
            repo
        } else {
            "Local repository"
        };
        let mut blocks = vec![section(&format!(
            "Task: {title}\n{repo} · Run {}\nRequested by {} from {origin}",
            run.id, link.requester
        ))];
        let reason = runner_core::words::question(reason, reviewer.as_deref());
        // Never approve a preview, a secret prompt, or text that Slack
        // might display differently from what the runner would execute.
        let allow = !runner_core::computer::is_tool(&tool)
            && secrets.is_empty()
            && safe(&tool, 256)
            && !tool.contains('\n')
            && safe(&scope, 2500)
            && safe(&reason, 2000)
            && !scope.contains('…')
            && !scope.trim_end().ends_with("...")
            && !scope.to_ascii_lowercase().contains("truncated");
        if allow {
            blocks.push(section(&format!("Tool: {tool}\nReason given: {reason}")));
            blocks.extend(slack_kit::preview::approval(&tool, &scope));
            blocks.push(json!({"type":"rich_text", "elements":[
                {"type":"rich_text_section", "elements":[{"type":"text", "text":"Exact scope:"}]},
                {"type":"rich_text_preformatted", "elements":[{"type":"text", "text":scope}]}
            ]}));
        } else if !secrets.is_empty() {
            blocks.push(section("This request needs private values. Review it in gratefulagents. Never send secrets in Slack."));
        } else {
            blocks.push(section("This request can’t be shown safely in full here. Review it in gratefulagents before allowing it."));
        }
        Some(Self {
            seq,
            call_id,
            allow,
            blocks,
        })
    }

    /// Say what the run is called that the question is about, of which its scope
    /// has only the id.
    fn about(&mut self, title: &str) {
        if safe(title, 320) && !title.contains('\n') {
            let text = format!("The run it is about: {title}");
            self.blocks.insert(1, section(&text));
        }
    }

    fn buttons(&mut self, id: &str) {
        let value = format!("{id}:{}", self.seq);
        let mut buttons = Vec::new();
        if self.allow {
            buttons.push(button("allow", "Allow once", &value));
        }
        buttons.push(button("deny", "Deny", &value));
        self.blocks
            .push(json!({"type":"actions", "elements":buttons}));
    }

    fn answer(&self, seq: i64, yes: bool) -> Option<Answer> {
        if self.seq != seq || (yes && !self.allow) {
            return None;
        }
        Some(if yes { Answer::Once } else { Answer::No })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt(call: &str, scope: &str, secrets: Vec<String>) -> Option<Card> {
        let run: Run = serde_json::from_value(json!({
            "id":"run", "repo":"app", "branch":"main", "title":"Check the build",
            "model":"test", "status":"asking", "asks":"same-call", "updated_at":0
        }))
        .unwrap();
        let link = Link {
            run_id: run.id.clone(),
            installation: "here".into(),
            channel: "C1".into(),
            thread: "10.1".into(),
            requester: "U1".into(),
            current_run: true,
            last_message: None,
            seen: 0,
            answer_seq: 0,
            shown: String::new(),
            progress_ts: None,
            refreshed: 0,
        };
        let ask = Event::Asked {
            call_id: call.into(),
            tool: "shell".into(),
            scope: scope.into(),
            reason: "Check the build.".into(),
            reviewer: Some("You asked to confirm each build.".into()),
            secrets,
        };
        let mut card = Card::new(&run, &link, "D1", 7, ask)?;
        card.buttons(&run.id);
        Some(card)
    }

    #[test]
    fn the_button_names_one_literal_question() {
        let scope = "printf '``` <@U1> & %s' foo\nmake check";
        assert!(prompt("another-call", scope, vec![]).is_none());
        let card = prompt("same-call", scope, vec![]).unwrap();
        assert!(
            card.blocks[1]
                .to_string()
                .contains("Why you’re being asked: You asked to confirm each build.")
        );
        assert_eq!(card.blocks[2]["elements"][1]["elements"][0]["text"], scope);
        assert_eq!(card.blocks[3]["elements"][0]["value"], "run:7");
        assert!(!json!(card.blocks).to_string().contains("same-call"));
        assert_eq!(card.answer(7, true), Some(Answer::Once));
        assert_eq!(card.answer(7, false), Some(Answer::No));
        assert_eq!(card.answer(6, true), None);
        assert_eq!(card.answer(6, false), None);
    }

    #[test]
    fn a_question_about_another_run_says_what_that_is_called() {
        let mut card = prompt("same-call", "Run 7a\n\nHurry", vec![]).unwrap();
        card.about("Fix the login");
        let said = card.blocks[1].to_string();
        assert!(said.contains("The run it is about: Fix the login"));
        let blocks = card.blocks.len();
        card.about("xoxb-example");
        card.about("two\nlines");
        assert_eq!(card.blocks.len(), blocks, "neither is safe to show");
    }

    #[test]
    fn a_forged_allow_cannot_approve_a_hidden_scope() {
        for (scope, secrets) in [
            ("hidden", vec!["PRIVATE_NAME".into()]),
            ("hidden xoxb-example", vec![]),
            ("hidden\u{202e}text", vec![]),
            ("hidden… (truncated)", vec![]),
        ] {
            let card = prompt("same-call", scope, secrets).unwrap();
            let sent = json!(card.blocks).to_string();
            assert!(!sent.contains("hidden") && !sent.contains("PRIVATE_NAME"));
            let buttons = card.blocks.last().unwrap()["elements"].as_array().unwrap();
            assert_eq!(buttons.len(), 1);
            assert_eq!(buttons[0]["action_id"], "deny");
            assert_eq!(card.answer(7, true), None);
            assert_eq!(card.answer(7, false), Some(Answer::No));
        }
    }
}
