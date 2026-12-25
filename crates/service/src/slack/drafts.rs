//! A channel draft lives in the owner's DM. The buttons and edit form carry
//! only a draft ID; recover the original destination and answer from SQLite.

use anyhow::{Context, Result, ensure};
use runner_core::event::Event;
use runner_core::tools::visible;
use serde_json::{Value, json};
use slack_kit::output::split;
use slack_kit::{button, identifier, literal, sensitive};
use tokio::sync::Mutex;

use super::{Link, Local};

// The Mac has one listener. Serialize its sends and reminders without
// holding SQLite's single writer lock across network requests.
static SENDING: Mutex<()> = Mutex::const_new(());

#[derive(sqlx::FromRow)]
struct Draft {
    id: i64,
    card_ts: Option<String>,
    body: String,
}

fn answer(body: &str) -> Result<String> {
    match serde_json::from_str::<Event>(body)? {
        Event::Assistant {
            text,
            calls,
            paused: false,
            ..
        } if calls.is_empty() && !text.trim().is_empty() => Ok(text),
        _ => anyhow::bail!("This draft has no reply to review."),
    }
}

fn reply<'a>(original: &'a str, edited: Option<&'a str>) -> Result<&'a str> {
    let text = edited.unwrap_or(original);
    ensure!(!text.trim().is_empty(), "Write a reply before sending.");
    ensure!(!sensitive(text), "Remove credentials before sending.");
    Ok(text)
}

impl Local {
    // Called with the link just authorized by show(). Save the reference
    // before sending, so a failed DM can also be retried from Home.
    pub(super) async fn draft(&self, link: &Link, seq: i64) -> Result<()> {
        if !self.draft_channel(link) {
            return Ok(());
        }
        sqlx::query(
            "INSERT INTO slack_drafts(run_id,seq,channel,thread)
             SELECT s.run_id,e.seq,s.channel,s.thread FROM slack_runs s JOIN events e USING(run_id)
             WHERE s.installation=? AND s.run_id=? AND s.current_run AND s.channel=?
               AND s.thread=? AND s.requester=? AND e.seq=?
             ON CONFLICT(run_id,seq) DO NOTHING",
        )
        .bind(&self.key)
        .bind(&link.run_id)
        .bind(&link.channel)
        .bind(&link.thread)
        .bind(&link.requester)
        .bind(seq)
        .execute(self.pool())
        .await?;
        self.previews(link, Some(seq)).await
    }

    fn draft_channel(&self, link: &Link) -> bool {
        link.current_run
            && !link.code()
            && link.channel != self.im
            && identifier(&self.im, "D")
            && identifier(&link.channel, "CG")
    }

    pub(super) async fn reminders(&self, id: &str) -> Result<()> {
        if let Some(link) = self.link(id).await?.filter(|l| self.draft_channel(l)) {
            self.previews(&link, None).await?;
        }
        Ok(())
    }

    async fn previews(&self, link: &Link, seq: Option<i64>) -> Result<()> {
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM slack_drafts WHERE run_id=? AND channel=? AND thread=?
               AND resolved IS NULL AND (? IS NULL OR seq=?) ORDER BY seq",
        )
        .bind(&link.run_id)
        .bind(&link.channel)
        .bind(&link.thread)
        .bind(seq)
        .bind(seq)
        .fetch_all(self.pool())
        .await?;
        if seq.is_none() && !ids.is_empty() {
            // Check once for the entire reminder, not once per draft.
            self.checked(link).await?;
        }
        let mut result = Ok(());
        for id in ids {
            if let Err(e) = self.preview(link, id, seq.is_none()).await {
                result = Err(e);
            }
        }
        result
    }

    async fn preview(&self, link: &Link, id: i64, remind: bool) -> Result<()> {
        let _sending = SENDING.lock().await;
        let Some(draft) = self.pending(link, id).await? else {
            return Ok(());
        };
        if !remind && draft.card_ts.is_some() {
            return Ok(());
        }
        let text = answer(&draft.body)?;
        let fallback = format!("Review a draft reply to <#{}>.", link.channel);
        let mut ts = None;
        for blocks in cards(link, draft.id, &text) {
            ts = Some(self.web.post(&self.im, "", &fallback, blocks).await?);
        }
        let ts = ts.context("Missing draft preview")?;
        sqlx::query("UPDATE slack_drafts SET card_ts=? WHERE id=? AND resolved IS NULL")
            .bind(&ts)
            .bind(id)
            .execute(self.pool())
            .await?;
        if draft.card_ts.as_ref() != Some(&ts) {
            self.retire(&draft, "A newer copy of this draft is below.")
                .await;
        }
        Ok(())
    }

    // Recheck the workspace, repository and Slack channel sharing on every
    // action, including submission of a modal that may have been open a while.
    async fn draft_link(&self, id: i64) -> Result<Option<Link>> {
        let link = sqlx::query_as::<_, Link>(
            "SELECT s.* FROM slack_drafts d JOIN slack_runs s USING(run_id)
             WHERE d.id=? AND d.resolved IS NULL AND d.channel=s.channel AND d.thread=s.thread
               AND s.installation=? AND s.current_run",
        )
        .bind(id)
        .bind(&self.key)
        .fetch_optional(self.pool())
        .await?
        .filter(|l| self.draft_channel(l));
        if let Some(link) = &link {
            self.checked(link).await?;
        }
        Ok(link)
    }

    // Pin the checked link again after conversations.info. A run can move
    // to another thread or be superseded in the meantime.
    async fn pending(&self, link: &Link, id: i64) -> Result<Option<Draft>> {
        Ok(sqlx::query_as(
            "SELECT d.id,d.card_ts,e.body FROM slack_drafts d JOIN slack_runs s USING(run_id)
             JOIN events e ON e.run_id=d.run_id AND e.seq=d.seq
             WHERE d.id=? AND d.resolved IS NULL AND d.channel=s.channel AND d.thread=s.thread
               AND s.installation=? AND s.run_id=? AND s.current_run
               AND s.channel=? AND s.thread=? AND s.requester=?",
        )
        .bind(id)
        .bind(&self.key)
        .bind(&link.run_id)
        .bind(&link.channel)
        .bind(&link.thread)
        .bind(&link.requester)
        .fetch_optional(self.pool())
        .await?)
    }

    pub(super) async fn edit(&self, id: i64, trigger: &str) -> Result<()> {
        let Some(link) = self.draft_link(id).await? else {
            return Ok(());
        };
        let Some(draft) = self.pending(&link, id).await? else {
            return Ok(());
        };
        let view = editor(&link, id, &answer(&draft.body)?);
        self.web
            .call("views.open", json!({"trigger_id":trigger,"view":view}))
            .await?;
        Ok(())
    }

    pub(super) async fn resolve(&self, id: i64, edited: Option<&str>, dismiss: bool) -> Result<()> {
        let sending = SENDING.lock().await;
        let Some(link) = self.draft_link(id).await? else {
            return Ok(());
        };
        let Some(draft) = self.pending(&link, id).await? else {
            return Ok(());
        };
        let (state, note) = if dismiss {
            ("dismissed", "Draft dismissed. Nothing was posted.")
        } else {
            let original = answer(&draft.body)?;
            for part in split(reply(&original, edited)?) {
                self.markdown(&link, part).await?;
            }
            ("published", "Reply posted in the original thread.")
        };
        sqlx::query("UPDATE slack_drafts SET resolved=? WHERE id=? AND resolved IS NULL")
            .bind(state)
            .bind(id)
            .execute(self.pool())
            .await?;
        drop(sending);
        self.retire(&draft, note).await;
        let idle = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM slack_runs s JOIN runs r ON r.id=s.run_id
             WHERE s.installation=? AND s.run_id=? AND s.current_run AND s.channel=? AND s.thread=?
               AND r.status NOT IN ('running','asking','moved') AND r.asks IS NULL
               AND NOT EXISTS (SELECT 1 FROM slack_drafts WHERE run_id=s.run_id AND resolved IS NULL))",
        )
        .bind(&self.key)
        .bind(&link.run_id)
        .bind(&link.channel)
        .bind(&link.thread)
        .fetch_one(self.pool())
        .await
        .unwrap_or(false);
        if idle {
            self.session(&link, "active", "gratefulagents").await;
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
    json!({"type":"rich_text", "elements":[{"type":"rich_text_section", "elements":[
        {"type":"text", "text":"Draft reply for ", "style":{"bold":true}},
        {"type":"channel", "channel_id":link.channel},
        {"type":"text", "text":"  ·  "},
        {"type":"message_mention", "channel_id":link.channel, "message_ts":link.thread,
         "text":"Original thread"}
    ]}]})
}

const HIDDEN: &str = "This draft may contain credentials. Write a replacement or dismiss it.";

fn cards(link: &Link, id: i64, text: &str) -> Vec<Vec<Value>> {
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
    let id = id.to_string();
    let mut buttons = Vec::new();
    if !hidden {
        let mut send = button("publish", "Post reply", &id);
        send["style"] = json!("primary");
        buttons.push(send);
    }
    let edit = if hidden { "Write replacement" } else { "Edit" };
    buttons.push(button("edit", edit, &id));
    buttons.push(button("dismiss", "Dismiss", &id));

    // Only offer the controls after the complete, literal preview.
    let count = parts.len().div_ceil(8);
    let mut pages = Vec::new();
    for (i, page) in parts.chunks(8).enumerate() {
        let mut blocks = vec![destination(link)];
        if count > 1 {
            let label = format!("Draft · part {} of {count}", i + 1);
            blocks.push(json!({"type":"context", "elements":[literal(&label)]}));
        }
        for part in page {
            blocks.push(json!({"type":"section", "text":literal(part)}));
        }
        if i + 1 == count {
            blocks.push(json!({"type":"actions", "elements":buttons}));
        }
        pages.push(blocks);
    }
    pages
}

fn editor(link: &Link, id: i64, text: &str) -> Value {
    let mut input = json!({
        "type":"plain_text_input", "action_id":"value", "multiline":true,
        "focus_on_load":true, "max_length":3000, "placeholder":literal("Write the reply to post")
    });
    let mut blocks = vec![destination(link)];
    if sensitive(text) {
        blocks.push(json!({"type":"section", "text":literal(HIDDEN)}));
    } else if text.chars().count() > 3000 {
        blocks.push(json!({"type":"section", "text":literal(
            "The draft is too long for Slack’s editor. Only the replacement you write here will be posted."
        )}));
    } else {
        input["initial_value"] = json!(text);
    }
    blocks.push(
        json!({"type":"input", "block_id":"task", "label":literal("Reply"), "element":input}),
    );
    json!({
        "type":"modal", "callback_id":"edit", "private_metadata":id.to_string(),
        "title":literal("Edit reply"), "submit":literal("Post reply"), "close":literal("Cancel"),
        "blocks":blocks
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel() -> Link {
        Link {
            run_id: "run".into(),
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
        }
    }

    #[test]
    fn a_draft_only_uses_the_finished_assistant_text() {
        let mut body =
            json!({"type":"assistant", "text":"Reply", "calls":[], "native":{"private":"details"}});
        assert_eq!(answer(&body.to_string()).unwrap(), "Reply");
        body["paused"] = json!(true);
        assert!(answer(&body.to_string()).is_err());
        assert!(answer(r#"{"type":"user","text":"Task"}"#).is_err());
        assert_eq!(reply("Reply", Some("Edited")).unwrap(), "Edited");
        assert!(reply("Reply", Some(" \n")).is_err());
    }

    #[test]
    fn hidden_replies_require_a_safe_replacement() {
        let secret = "Authorization: Bearer example";
        let link = channel();
        let sent = json!(cards(&link, 42, secret)).to_string();
        assert!(!sent.contains(secret) && !sent.contains("publish"));
        assert!(sent.contains("edit") && sent.contains("dismiss"));
        let modal = editor(&link, 42, secret);
        assert_eq!(modal["private_metadata"], "42");
        assert!(!modal.to_string().contains(secret));
        assert!(reply(secret, None).is_err());
        assert!(reply("Reply", Some(secret)).is_err());
        assert_eq!(reply(secret, Some("Replacement")).unwrap(), "Replacement");
    }

    #[test]
    fn only_the_last_page_of_a_literal_preview_has_controls() {
        let original = format!("<!here> {}", "界".repeat(24_000));
        let pages = cards(&channel(), 42, &original);
        assert_eq!(pages.len(), 2);
        let mut shown = String::new();
        for (index, page) in pages.iter().enumerate() {
            let dest = &page[0]["elements"][0]["elements"];
            assert_eq!(dest[1]["channel_id"], "C1");
            assert_eq!(dest[3]["message_ts"], "10.1");
            for block in page {
                if block["type"] == "section" {
                    let part = block["text"]["text"].as_str().unwrap();
                    assert!(part.chars().count() <= 3000);
                    assert_eq!(block["text"], literal(part));
                    shown.push_str(part);
                }
                if block["type"] == "actions" {
                    assert_eq!(index, 1);
                }
            }
        }
        assert_eq!(shown, original);
        assert_eq!(
            pages[1].last().unwrap()["elements"][0]["action_id"],
            "publish"
        );
    }
}
