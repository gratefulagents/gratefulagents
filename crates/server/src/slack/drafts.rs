//! A channel reply stays in the owner's DM until they choose to send it.
//! The buttons identify a draft, never its destination or its contents.

use anyhow::{Context, Result, ensure};
use runner_core::event::Event;
use runner_core::tools::visible;
use serde_json::{Value, json};
use sqlx::FromRow;
use uuid::Uuid;

use super::actions::{button, literal};
use super::{Slack, identifier, input::Link, sensitive};
use crate::runs::{self, Tx};

#[derive(FromRow)]
struct Draft {
    id: i64,
    #[sqlx(flatten)]
    link: Link,
    card_ts: Option<String>,
    body: String,
}

fn answer(body: &str) -> Result<String> {
    match serde_json::from_str::<Event>(body) {
        Ok(Event::Assistant { text, .. }) if !text.trim().is_empty() => Ok(text),
        _ => anyhow::bail!("This draft has no reply to review."),
    }
}

fn reply<'a>(original: &'a str, edited: Option<&'a str>) -> Result<&'a str> {
    let text = edited.unwrap_or(original);
    ensure!(!text.trim().is_empty(), "Write a reply before sending.");
    ensure!(!sensitive(text), "Remove credentials before sending.");
    Ok(text)
}

impl Slack<'_> {
    async fn allowed_draft(&self, tx: &mut Tx, link: &Link) -> Result<bool> {
        if link.code()
            || link.channel == self.im
            || !identifier(&link.channel, "CG")
            || !self.can_use(&link.requester, &link.channel)
        {
            return Ok(false);
        }
        let run = runs::read(&mut **tx, link.run_id).await?.run;
        Ok(self.permitted(&run))
    }

    pub(super) async fn draft(&self, link: &Link, seq: i64, text: &str) -> Result<()> {
        let mut tx = self.server.0.pool.begin().await?;
        if text.trim().is_empty() || !self.allowed_draft(&mut tx, link).await? {
            return Ok(());
        }
        sqlx::query(
            "INSERT INTO slack_drafts (run_id, seq, channel, thread)
             SELECT s.run_id, e.seq, channel, thread FROM slack_runs s
             JOIN events e ON e.run_id=s.run_id AND e.seq=$2
             WHERE s.run_id=$1 AND team=$3 AND bot=$4 AND owner=$5
               AND channel=$6 AND thread=$7 AND requester=$8
             ON CONFLICT (run_id, seq) DO NOTHING",
        )
        .bind(link.run_id)
        .bind(seq)
        .bind(&self.team)
        .bind(&self.bot_id)
        .bind(&self.owner)
        .bind(&link.channel)
        .bind(&link.thread)
        .bind(&link.requester)
        .execute(&mut *tx)
        .await?;
        // Even if the DM fails, Home can ask for the draft again.
        tx.commit().await?;
        self.previews(link.run_id, Some(seq)).await
    }

    // Recheck even on modal submission. A run can move to a private thread
    // and a new installation can have a different owner or allowlist.
    async fn pending(&self, tx: &mut Tx, id: i64) -> Result<Option<Draft>> {
        let Some(draft) = sqlx::query_as::<_, Draft>(
            "SELECT d.id, d.card_ts, s.*, e.body FROM slack_drafts d
             JOIN slack_runs s ON s.run_id=d.run_id AND s.channel=d.channel AND s.thread=d.thread
             JOIN events e ON e.run_id=d.run_id AND e.seq=d.seq
             WHERE d.id=$1 AND d.resolved IS NULL AND s.team=$2 AND s.bot=$3 AND s.owner=$4
             FOR UPDATE OF d FOR SHARE OF s",
        )
        .bind(id)
        .bind(&self.team)
        .bind(&self.bot_id)
        .bind(&self.owner)
        .fetch_optional(&mut **tx)
        .await?
        else {
            return Ok(None);
        };
        if !self.allowed_draft(tx, &draft.link).await? {
            return Ok(None);
        }
        Ok(Some(draft))
    }

    pub(super) async fn reminders(&self, run: Uuid) -> Result<()> {
        self.previews(run, None).await
    }

    async fn previews(&self, run: Uuid, seq: Option<i64>) -> Result<()> {
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT d.id FROM slack_drafts d JOIN slack_runs s USING (run_id)
             WHERE d.run_id=$1 AND s.team=$2 AND s.bot=$3 AND s.owner=$4
               AND d.resolved IS NULL AND ($5::bigint IS NULL OR d.seq=$5) ORDER BY d.seq",
        )
        .bind(run)
        .bind(&self.team)
        .bind(&self.bot_id)
        .bind(&self.owner)
        .bind(seq)
        .fetch_all(&self.server.0.pool)
        .await?;
        let mut result = Ok(());
        for id in ids {
            if let Err(error) = self.show_draft(id, seq.is_none()).await {
                result = Err(error);
            }
        }
        result
    }

    async fn show_draft(&self, id: i64, remind: bool) -> Result<()> {
        let mut tx = self.server.0.pool.begin().await?;
        let Some(draft) = self.pending(&mut tx, id).await? else {
            return Ok(());
        };
        if !remind && draft.card_ts.is_some() {
            return Ok(());
        }
        let text = answer(&draft.body)?;
        let fallback = format!("Review a draft reply to <#{}>.", draft.link.channel);
        let mut ts = None;
        for blocks in cards(&draft, &text) {
            ts = Some(self.web.post(&self.im, "", &fallback, blocks).await?);
        }
        let ts = ts.context("Missing draft preview")?;
        sqlx::query("UPDATE slack_drafts SET card_ts=$2 WHERE id=$1")
            .bind(id)
            .bind(&ts)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        if draft.card_ts.as_ref() != Some(&ts) {
            self.retire(&draft, "A newer copy of this draft is below.")
                .await;
        }
        Ok(())
    }

    pub(super) async fn edit(&self, id: i64, trigger: &str) -> Result<()> {
        let mut tx = self.server.0.pool.begin().await?;
        let Some(draft) = self.pending(&mut tx, id).await? else {
            return Ok(());
        };
        tx.commit().await?;
        let view = editor(&draft, &answer(&draft.body)?);
        self.web
            .call("views.open", json!({"trigger_id": trigger, "view": view}))
            .await?;
        Ok(())
    }

    pub(super) async fn resolve(&self, id: i64, edited: Option<&str>, dismiss: bool) -> Result<()> {
        let mut tx = self.server.0.pool.begin().await?;
        let Some(draft) = self.pending(&mut tx, id).await? else {
            return Ok(());
        };
        let link = &draft.link;
        // Hold the draft lock through the send. A concurrent click will see
        // resolved; a failed send leaves the draft open for another try.
        let (state, note) = if dismiss {
            ("dismissed", "Draft dismissed. Nothing was posted.")
        } else {
            let original = answer(&draft.body)?;
            self.web.internal(&link.channel).await?;
            self.publish(&link.channel, &link.thread, reply(&original, edited)?)
                .await?;
            ("published", "Reply posted in the original thread.")
        };
        sqlx::query("UPDATE slack_drafts SET resolved=$2 WHERE id=$1")
            .bind(id)
            .bind(state)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.retire(&draft, note).await;
        let idle = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM slack_runs s JOIN runs r ON r.id=s.run_id
             WHERE s.run_id=$1 AND s.current_run AND s.channel=$2 AND s.thread=$3
               AND r.status NOT IN ('running','asking','moved') AND r.asks IS NULL
               AND NOT EXISTS (SELECT FROM slack_drafts WHERE run_id=$1 AND resolved IS NULL))",
        )
        .bind(link.run_id)
        .bind(&link.channel)
        .bind(&link.thread)
        .fetch_one(&self.server.0.pool)
        .await
        .unwrap_or(false);
        if link.current_run && idle {
            self.session(link, "active", "gratefulagents").await;
        }
        Ok(())
    }

    async fn retire(&self, draft: &Draft, note: &str) {
        if let Some(ts) = &draft.card_ts {
            let _ = self.web.update(&self.im, ts, note, vec![]).await;
        }
    }
}

fn destination(link: &Link) -> Value {
    json!({"type": "rich_text", "elements": [{"type": "rich_text_section", "elements": [
        {"type": "text", "text": "Draft reply for ", "style": {"bold": true}},
        {"type": "channel", "channel_id": link.channel},
        {"type": "text", "text": "  ·  "},
        {"type": "message_mention", "channel_id": link.channel, "message_ts": link.thread,
         "text": "Original thread"}
    ]}]})
}

const HIDDEN: &str = "This draft may contain credentials. Write a replacement or dismiss it.";

fn cards(draft: &Draft, text: &str) -> Vec<Vec<Value>> {
    let hidden = sensitive(text);
    let shown = if hidden {
        HIDDEN.to_owned()
    } else {
        visible(text)
    };
    let mut rest = shown.as_str();
    let mut parts = Vec::new();
    while !rest.is_empty() {
        let end = rest.char_indices().nth(3000).map_or(rest.len(), |(i, _)| i);
        let (part, tail) = rest.split_at(end);
        parts.push(part);
        rest = tail;
    }
    // Put the controls on the last message only, after the whole preview.
    let mut pages = Vec::new();
    for (i, page) in parts.chunks(8).enumerate() {
        let mut blocks = vec![destination(&draft.link)];
        if parts.len() > 8 {
            let label = format!("Draft · part {} of {}", i + 1, parts.len().div_ceil(8));
            blocks.push(json!({"type": "context", "elements": [literal(&label)]}));
        }
        for part in page {
            blocks.push(json!({"type": "section", "text": literal(part)}));
        }
        pages.push(blocks);
    }
    let id = draft.id.to_string();
    let mut buttons = Vec::new();
    if !hidden {
        let mut send = button("publish", "Post reply", &id);
        send["style"] = json!("primary");
        buttons.push(send);
    }
    let edit = if hidden { "Write replacement" } else { "Edit" };
    buttons.push(button("edit", edit, &id));
    buttons.push(button("dismiss", "Dismiss", &id));
    pages
        .last_mut()
        .expect("nonempty reply")
        .push(json!({"type": "actions", "elements": buttons}));
    pages
}

fn editor(draft: &Draft, text: &str) -> Value {
    let mut field = json!({
        "type": "plain_text_input", "action_id": "value", "multiline": true,
        "focus_on_load": true, "max_length": 3000, "placeholder": literal("Write the reply to post")
    });
    let mut blocks = vec![destination(&draft.link)];
    if sensitive(text) {
        blocks.push(json!({"type": "section", "text": literal(HIDDEN)}));
    } else if text.chars().count() > 3000 {
        blocks.push(json!({"type": "section", "text": literal(
            "The draft is too long for Slack’s editor. Only the replacement you write here will be posted."
        )}));
    } else {
        field["initial_value"] = json!(text);
    }
    blocks.push(
        json!({"type": "input", "block_id": "task", "label": literal("Reply"), "element": field}),
    );
    json!({
        "type": "modal", "callback_id": "edit", "private_metadata": draft.id.to_string(),
        "title": literal("Edit reply"), "submit": literal("Post reply"), "close": literal("Cancel"),
        "blocks": blocks
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(text: &str) -> Draft {
        Draft {
            id: 42,
            link: Link {
                run_id: Uuid::nil(),
                channel: "C123".into(),
                thread: "1700000000.123456".into(),
                requester: "U234".into(),
                current_run: true,
                last_message: None,
                seen: 0,
                answer_seq: 0,
                shown: String::new(),
                progress_ts: None,
                refreshed: 0,
            },
            card_ts: None,
            body: json!({
                "type": "assistant", "text": text, "calls": [], "native": {"private": "not shared"}
            })
            .to_string(),
        }
    }

    #[test]
    fn only_the_assistant_text_can_be_reviewed() {
        let text = "The fix is in. <!channel> <@U123>";
        let draft = draft(text);
        assert_eq!(answer(&draft.body).unwrap(), text);
        assert!(answer(r#"{"type":"assistant","text":" ","calls":[]}"#).is_err());
        assert!(answer(r#"{"type":"user","text":"not shared"}"#).is_err());
        let pages = cards(&draft, text);
        assert_eq!(pages.len(), 1);
        let blocks = &pages[0];
        let where_to = &blocks[0]["elements"][0]["elements"];
        assert_eq!(where_to[1]["channel_id"], draft.link.channel);
        assert_eq!(where_to[3]["message_ts"], draft.link.thread);
        assert_eq!(blocks[1]["text"], literal(text));
        assert!(!json!(blocks).to_string().contains("not shared"));
        let buttons = blocks[2]["elements"].as_array().unwrap();
        assert_eq!(buttons.len(), 3);
        for (button, action) in buttons.iter().zip(["publish", "edit", "dismiss"]) {
            assert_eq!(button["action_id"], action);
            assert_eq!(button["value"], "42");
        }
    }

    #[test]
    fn the_editor_sends_the_replacement_and_never_falls_back_on_a_blank_edit() {
        let original = "Original message";
        let view = editor(&draft(original), original);
        assert_eq!(view["callback_id"], "edit");
        assert_eq!(view["private_metadata"], "42");
        let task = &view["blocks"][1];
        assert_eq!(task["block_id"], "task");
        assert_eq!(task["element"]["action_id"], "value");
        assert_eq!(task["element"]["initial_value"], original);
        assert_eq!(task["element"]["max_length"], 3000);
        assert_eq!(reply(original, None).unwrap(), original);
        assert_eq!(reply(original, Some("New reply")).unwrap(), "New reply");
        assert!(reply(original, Some(" \n")).is_err());
    }

    #[test]
    fn long_replies_are_shown_in_full_before_the_controls() {
        let text = "界".repeat(24_001);
        let draft = draft(&text);
        let pages = cards(&draft, &text);
        assert_eq!(pages.len(), 2);
        let mut shown = String::new();
        for (i, blocks) in pages.iter().enumerate() {
            assert!(blocks.len() <= 50);
            for block in blocks {
                if block["type"] == "section" {
                    let part = block["text"]["text"].as_str().unwrap();
                    assert!(part.chars().count() <= 3000);
                    shown.push_str(part);
                }
                if block["type"] == "actions" {
                    assert_eq!(i, 1);
                }
            }
        }
        assert_eq!(shown, text);
        assert_eq!(pages[1].last().unwrap()["type"], "actions");
        let view = editor(&draft, &text);
        assert!(view.to_string().contains("replacement"));
        assert!(view["blocks"][2]["element"].get("initial_value").is_none());
    }

    #[test]
    fn a_suspected_credential_can_only_be_replaced_or_dismissed() {
        let text = "Authorization: Bearer example";
        let draft = draft(text);
        let preview = json!(cards(&draft, text)).to_string();
        assert!(!preview.contains(text));
        assert!(!preview.contains("publish"));
        assert!(preview.contains("edit") && preview.contains("dismiss"));
        assert!(!editor(&draft, text).to_string().contains(text));
        assert!(reply(text, None).is_err());
        assert!(reply("ok", Some(text)).is_err());
        assert_eq!(reply(text, Some("Safe reply")).unwrap(), "Safe reply");
    }

    #[cfg(all(test_database, feature = "testing"))]
    #[tokio::test]
    async fn concurrent_clicks_send_the_edit_once_to_the_original_thread() -> Result<()> {
        use super::super::tests::{Fixture, accept, drain};
        use api::{Change, Runner, Save, Server};
        use runner_core::event::Outcome;

        let test = Fixture::new().await?;
        let slack = test.connect().await?;
        let mention = json!({"type":"app_mention", "user":"U1", "channel":"C1",
            "ts":"10.1", "text":"<@UB> Fix the test"});
        accept(&slack, mention).await?;
        drain(&slack).await?;
        let run = test.server.runs().await?.remove(0).id;
        let link = slack.link(run.parse()?).await?.unwrap();
        let runner = Runner { run, attempt: 1 };
        let save = async |after, change| test.server.save(&runner, Save { after, change }).await;
        save(0, Change::TAKE_INPUTS).await?;
        save(
            1,
            Change::Append {
                events: vec![serde_json::from_str(&draft("Original").body)?],
                images: vec![],
            },
        )
        .await?;
        save(
            2,
            Change::Finish {
                outcome: Outcome::Done,
            },
        )
        .await?;
        slack.draft(&link, 2, "Original").await?;
        slack.draft(&link, 2, "Original").await?;
        let posts = test.calls("chat.postMessage");
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0]["channel"], "D1");
        let id = posts[0]["blocks"][2]["elements"][0]["value"]
            .as_str()
            .unwrap()
            .parse()?;
        slack.reminders(link.run_id).await?;
        slack.edit(id, "trigger").await?;
        let view = &test.calls("views.open")[0]["view"];
        assert_eq!(view["blocks"][1]["element"]["initial_value"], "Original");
        tokio::try_join!(
            slack.resolve(id, Some("Edited"), false),
            slack.resolve(id, Some("Edited"), false),
        )?;
        slack.resolve(id, None, false).await?;
        slack.reminders(link.run_id).await?;
        let posts = test.calls("chat.postMessage");
        assert_eq!(posts.len(), 3);
        assert_eq!(posts[1]["channel"], "D1");
        assert_eq!(posts[2]["channel"], "C1");
        assert_eq!(posts[2]["thread_ts"], "10.1");
        assert_eq!(posts[2]["markdown_text"], "Edited");
        assert_eq!(
            test.calls("agents.sessions.setStatus")[0]["status"],
            "active"
        );
        Ok(())
    }
}
