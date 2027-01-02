//! A Slack button names an immutable question, not just a tool call. A later
//! question can reuse the same call ID, even within one run.

use anyhow::Result;
use api::{AnswerTo, Run, Status};
use runner_core::event::{Answer, Event};
use runner_core::project::asks_about;
use runner_core::tools::visible;
use serde_json::{Value, json};
use uuid::Uuid;

use super::actions::{button, literal};
use super::input::Link;
use super::{Slack, identifier};
use crate::projects;
use crate::runs::{self, State, Tx};

impl Slack<'_> {
    pub(super) async fn question(&self, run: &Run) -> Result<()> {
        let Some(asked) = &run.asks else {
            return Ok(());
        };
        let id = run.id.parse()?;
        let Some((tx, _, mut card)) = self.pending_approval(id).await? else {
            return Ok(());
        };
        runs::commit(tx).await?;
        if &card.call_id != asked {
            return Ok(());
        }
        card.buttons(id);
        self.web
            .post(
                &self.im,
                &card.thread,
                "gratefulagents needs your permission.",
                card.blocks,
            )
            .await?;
        Ok(())
    }

    pub(super) async fn decide(&self, value: &str, yes: bool, message_ts: &str) -> Result<()> {
        let Some((id, seq)) = value.split_once(':') else {
            return Ok(());
        };
        let (Ok(id), Ok(seq)) = (id.parse::<Uuid>(), seq.parse::<i64>()) else {
            return Ok(());
        };
        if seq <= 0 || message_ts.is_empty() {
            return Ok(());
        }
        if yes && let Some(link) = self.link(id).await? {
            if link.code() {
                super::code::check(&self.web, &link.channel).await?;
            } else if link.channel != self.im {
                self.web.internal(&link.channel).await?;
            }
        }
        let Some((mut tx, state, mut card)) = self.pending_approval(id).await? else {
            return Ok(());
        };
        let Some(answer) = card.answer(seq, yes) else {
            return Ok(());
        };
        runs::answer_in(&mut tx, &state, answer).await?;
        runs::commit(tx).await?;

        // Never hold the lock across a Slack request, or change the decision
        // on a retry if updating the original message failed.
        let decision = if yes { "Allowed once." } else { "Denied." };
        card.blocks.push(section(decision));
        self.web
            .update(&self.im, message_ts, decision, card.blocks)
            .await
    }

    async fn pending_approval(&self, id: Uuid) -> Result<Option<(Tx, State, Card)>> {
        let Some(link) = self.link(id).await? else {
            return Ok(None);
        };
        if !link.current_run || !self.allowed(&link) {
            return Ok(None);
        }
        let mut tx = runs::begin(&self.server.0.pool).await?;
        let state = runs::lock(&mut tx, id).await?;
        if state.stop
            || state.run.status == Status::Moved
            || state.run.asks.is_none()
            || !self.permitted(&state.run)
        {
            return Ok(None);
        }
        // Pin the same link we authorized. Subagents can still write while
        // the main run waits, so take its last own event, not the last ask.
        let row: Option<(i64, String)> = sqlx::query_as(
            r#"SELECT e.seq, e.body FROM slack_runs s JOIN events e USING (run_id)
               WHERE s.run_id=$1 AND s.team=$2 AND s.bot=$3 AND s.owner=$4 AND s.current_run
                 AND s.channel=$5 AND s.thread=$6 AND s.requester=$7
                 AND NOT starts_with(e.body, '{"type":"subagent",')
               ORDER BY e.seq DESC LIMIT 1 FOR SHARE OF s"#,
        )
        .bind(id)
        .bind(&self.team)
        .bind(&self.bot_id)
        .bind(&self.owner)
        .bind(&link.channel)
        .bind(&link.thread)
        .bind(&link.requester)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((seq, body)) = row else {
            return Ok(None);
        };
        let event: Event = serde_json::from_str(&body)?;
        let other = match &event {
            Event::Asked { tool, scope, .. } => asks_about(tool, scope),
            _ => None,
        };
        let title = match other.and_then(|run| run.parse().ok()) {
            Some(other) => projects::title_of(&mut tx, &state.run, other).await?,
            None => None,
        };
        let Some(mut card) = Card::new(&state.run, &link, &self.im, seq, event) else {
            return Ok(None);
        };
        if let Some(title) = title {
            card.about(&title);
        }
        Ok(Some((tx, state, card)))
    }
}

struct Card {
    thread: String,
    seq: i64,
    call_id: String,
    allow: bool,
    blocks: Vec<Value>,
}

fn section(text: &str) -> Value {
    json!({"type":"section", "expand":true, "text":literal(text)})
}

// Do not offer to approve a preview or text that would read differently
// in Slack. Never put credential-shaped values into a message.
fn safe(text: &str, limit: usize) -> bool {
    text.len() <= limit
        && !text.trim().is_empty()
        && visible(text) == text
        && !super::sensitive(text)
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
        if run.asks.as_deref() != Some(&call_id)
            || call_id.is_empty()
            || !identifier(&link.requester, "UW")
            || !identifier(&link.channel, "CGD")
            || link.thread.len() > 32
            || !link.thread.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        {
            return None;
        }
        let direct = link.channel == im;
        let origin = if direct {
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
        let repo = api::repository(&run.repo);
        let repo = repo
            .strip_prefix("https://github.com/")
            .filter(|s| super::repository(s) && safe(s, 140) && !run.coordinator)
            .unwrap_or(if run.coordinator {
                "Project conversation"
            } else if run.repo.is_empty() {
                "No repository attached"
            } else {
                "GitHub"
            });
        let mut blocks = vec![section(&format!(
            "Task: {title}\n{repo} · Run {}\nRequested by {} from {origin}",
            run.id, link.requester
        ))];
        let reason = runner_core::words::question(reason, reviewer.as_deref());
        let allow = secrets.is_empty()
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
            // Literal text, not a Markdown fence that the command could close.
            blocks.push(json!({"type":"rich_text", "elements":[
                {"type":"rich_text_section", "elements":[{"type":"text", "text":"Exact scope:"}]},
                {"type":"rich_text_preformatted", "elements":[{"type":"text", "text":scope}]}
            ]}));
        } else if !secrets.is_empty() {
            blocks.push(section("This request needs private values. Review it in gratefulagents. Never send secrets in Slack."));
        } else {
            blocks.push(section("This request can't be shown safely in full here. Review it in gratefulagents before allowing it."));
        }
        Some(Self {
            thread: if direct {
                link.thread.clone()
            } else {
                String::new()
            },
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

    fn buttons(&mut self, id: Uuid) {
        let value = format!("{id}:{}", self.seq);
        let mut buttons = Vec::new();
        if self.allow {
            buttons.push(button("allow", "Allow once", &value));
        }
        buttons.push(button("deny", "Deny", &value));
        self.blocks
            .push(json!({"type":"actions", "elements":buttons}));
    }

    fn answer(&self, seq: i64, yes: bool) -> Option<AnswerTo> {
        if self.seq != seq || (yes && !self.allow) {
            return None;
        }
        Some(AnswerTo {
            call_id: self.call_id.clone(),
            answer: if yes { Answer::Once } else { Answer::No },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(scope: &str, secrets: Vec<String>) -> Event {
        Event::Asked {
            call_id: "reused-call".into(),
            tool: "shell".into(),
            scope: scope.into(),
            reason: "Check the build.".into(),
            reviewer: Some("You asked to confirm each build.".into()),
            secrets,
        }
    }

    fn card(channel: &str, event: Event) -> Card {
        let link = Link {
            run_id: Uuid::now_v7(),
            channel: channel.into(),
            thread: "10.123".into(),
            requester: "U1".into(),
            current_run: true,
            last_message: None,
            seen: 0,
            answer_seq: 0,
            shown: String::new(),
            progress_ts: None,
            refreshed: 0,
        };
        let run: Run = serde_json::from_value(json!({
            "id": link.run_id.to_string(), "repo":"https://github.com/team/api", "branch":"main",
            "title":"Fix sign-in", "model":"test", "status":"asking", "asks":"reused-call", "updated_at":0
        })).unwrap();
        let mut card = Card::new(&run, &link, "D1", 7, event).unwrap();
        card.buttons(link.run_id);
        card
    }

    #[test]
    fn only_the_im_keeps_its_thread_and_the_scope_is_literal() {
        let scope = "printf '``` <@U1> & %s' foo\nmake check";
        let prompt = card("D1", ask(scope, vec![]));
        assert_eq!(prompt.thread, "10.123");
        assert!(
            prompt.blocks[1]
                .to_string()
                .contains("Why you’re being asked: You asked to confirm each build.")
        );
        assert_eq!(
            prompt.blocks[2]["elements"][1]["elements"][0]["text"],
            scope
        );
        let buttons = prompt.blocks.last().unwrap()["elements"]
            .as_array()
            .unwrap();
        assert_eq!(buttons.len(), 2);
        assert_eq!(buttons[0]["action_id"], "allow");
        assert_eq!(buttons[1]["action_id"], "deny");
        assert_eq!(buttons[0]["value"], buttons[1]["value"]);
        assert!(buttons[0]["value"].as_str().unwrap().ends_with(":7"));
        assert!(
            !serde_json::to_string(&prompt.blocks)
                .unwrap()
                .contains("reused-call")
        );
        assert!(prompt.answer(6, true).is_none());
        assert!(prompt.answer(6, false).is_none());
        assert_eq!(prompt.answer(7, true).unwrap().answer, Answer::Once);
        assert!(card("C1", ask(scope, vec![])).thread.is_empty());
    }

    #[test]
    fn unsafe_questions_cannot_be_allowed_even_by_a_forged_action() {
        for event in [
            ask("hidden scope", vec!["PRIVATE_NAME".into()]),
            ask("hidden \u{202e}example", vec![]),
            ask("hidden xoxb-example", vec![]),
            ask("hidden… (truncated)", vec![]),
            ask(&"hidden".repeat(600), vec![]),
        ] {
            let prompt = card("C1", event);
            let sent = serde_json::to_string(&prompt.blocks).unwrap();
            assert!(!sent.contains("PRIVATE_NAME") && !sent.contains("hidden"));
            let buttons = prompt.blocks.last().unwrap()["elements"]
                .as_array()
                .unwrap();
            assert_eq!(buttons.len(), 1);
            assert_eq!(buttons[0]["action_id"], "deny");
            assert!(prompt.answer(7, true).is_none());
            assert_eq!(prompt.answer(7, false).unwrap().answer, Answer::No);
        }
    }

    #[cfg(all(test_database, feature = "testing"))]
    #[tokio::test]
    async fn an_old_button_cannot_answer_a_reused_call_id() -> Result<()> {
        use super::super::tests::{Fixture, accept, drain};
        use api::{Change, NewRun, Runner, Save, Server};
        use runner_core::event::Sender;
        use runner_core::project::{Organize, STOP, Workspace};

        let test = Fixture::new().await?;
        let slack = test.connect().await?;
        accept(&slack, json!({"type":"app_mention", "channel":"C1", "user":"U1", "ts":"10.1", "text":"<@UB> Build it"})).await?;
        drain(&slack).await?;
        let id = test.server.runs().await?.remove(0).id;
        let runner = Runner {
            run: id.clone(),
            attempt: 1,
        };
        let save = async |after, change| test.server.save(&runner, Save { after, change }).await;
        let append = |events| Change::Append {
            events,
            images: Vec::new(),
        };
        save(0, Change::TAKE_INPUTS).await?;
        let sub = Event::Subagent {
            call_id: "sub".into(),
            event: Box::new(Event::user("Still working")),
            from: Sender::Itself,
        };
        save(1, append(vec![ask("make", vec![]), sub])).await?;
        slack.question(&test.server.run(&id).await?).await?;
        let sent = test.calls("chat.postMessage");
        let post = sent.last().unwrap();
        assert_eq!(post["channel"], "D1");
        assert!(post.get("thread_ts").is_none());
        let card = post["blocks"].to_string();
        let old = format!("{id}:2");
        assert!(card.contains("U1") && card.contains("C1") && card.contains(&old));
        slack.decide(&old, false, "90.1").await?;
        let taken = save(3, Change::TAKE_INPUTS).await?;
        assert!(matches!(
            &taken.inputs[..],
            [Event::Answered {
                answer: Answer::No,
                ..
            }]
        ));
        save(4, append(vec![ask("make deploy", vec![])])).await?;
        slack.decide(&old, true, "90.1").await?;
        assert_eq!(
            test.server.run(&id).await?.asks.as_deref(),
            Some("reused-call")
        );
        assert_eq!(test.calls("chat.update").len(), 1);
        slack.decide(&format!("{id}:5"), true, "90.2").await?;
        let taken = save(5, Change::TAKE_INPUTS).await?;
        assert!(matches!(
            &taken.inputs[..],
            [Event::Answered {
                answer: Answer::Once,
                ..
            }]
        ));
        let updates = test.calls("chat.update");
        assert_eq!(updates[1]["channel"], "D1");
        assert_eq!(updates[1]["ts"], "90.2");
        assert!(!updates[1]["blocks"].to_string().contains("action_id"));

        // One about a run says what that is called, not just its id, but only
        // if it is in the same project.
        let create = Organize::Create {
            name: "Acme".into(),
            workspace: Some(Workspace {
                location: "https://github.com/team/api".into(),
                branch: "main".into(),
            }),
        };
        test.server.organize_project(create).await?;
        for (after, repo, known) in [(6, "api", true), (8, "web", false)] {
            let repo = format!("https://github.com/team/{repo}");
            let about = NewRun::new(&repo, "main", "Fix the login", "gpt-test");
            let about = test.server.create_run(about).await?.id;
            let stop = Event::Asked {
                call_id: "stop".into(),
                tool: STOP.into(),
                scope: format!("Run {about}"),
                reason: "Stop this run?".into(),
                reviewer: None,
                secrets: vec![],
            };
            save(after, append(vec![stop])).await?;
            slack.question(&test.server.run(&id).await?).await?;
            let sent = test.calls("chat.postMessage");
            let card = sent.last().unwrap()["blocks"].to_string();
            assert!(card.contains(&about), "{card}");
            let title = "The run it is about: Fix the login";
            assert_eq!(card.contains(title), known, "{card}");
            let value = format!("{id}:{}", after + 1);
            slack.decide(&value, false, "90.3").await?;
            save(after + 1, Change::TAKE_INPUTS).await?;
        }
        Ok(())
    }
}
