//! Explicit reads for the owner's private DM. Only workspace search uses
//! the owner's access. Channel history always uses the bot's.

use serde_json::{Value, json};

use super::context::{Task, excerpt};
use super::{Slack, Web, actions::literal, field, identifier, sensitive};

const LIMIT: usize = 15;
const USAGE: &str = "Use `!search words to find` or `!read #channel` followed by an optional task.";

enum Command<'a> {
    Search(&'a str),
    Read(&'a str, &'a str),
}

fn split(text: &str) -> (&str, &str) {
    text.split_once(char::is_whitespace)
        .map_or((text, ""), |(word, rest)| (word, rest.trim_start()))
}

fn parse<'a>(allowed: &[String], text: &'a str, user: bool) -> Result<Command<'a>, &'static str> {
    if text.len() > 8_000 {
        return Err("Please shorten the request to 8,000 bytes or less.");
    }
    if sensitive(text) {
        return Err("Remove credentials from the request and try again.");
    }
    match split(text.trim()) {
        ("!search", "") => Err(USAGE),
        ("!search", query) if query.len() > 512 => Err("Keep the search to 512 bytes or less."),
        ("!search", _) if !user => {
            Err("Slack search needs your user token with search:read.public.")
        }
        ("!search", query) => Ok(Command::Search(query)),
        ("!read", args) => {
            let (target, task) = split(args);
            // Slack supplies <#C123|name> or <#C123>. Only the ID counts.
            let channel = if let Some(link) = target.strip_prefix("<#") {
                let inner = link.strip_suffix('>').ok_or(USAGE)?;
                if inner.contains(['<', '>']) {
                    return Err(USAGE);
                }
                inner.split_once('|').map_or(inner, |(id, _)| id)
            } else {
                target
            };
            if !identifier(channel, "CG") {
                return Err(USAGE);
            }
            if !allowed.iter().any(|id| id == channel) {
                return Err("That channel isn't on Grateful's allowed list.");
            }
            Ok(Command::Read(channel, task))
        }
        _ => Err(USAGE),
    }
}

impl Slack<'_> {
    // Real-time Search results are ephemeral: don't copy them into an event,
    // the inbox, or a model transcript. Link back to Slack's originals.
    pub(super) async fn search(&self, thread: &str, text: &str) -> anyhow::Result<()> {
        let say = |text| self.private(&self.im, thread, &self.owner, text);
        let query = match parse(&[], text, self.web.user.is_some()) {
            Ok(Command::Search(query)) => query,
            Ok(_) => return say(USAGE).await,
            Err(why) => return say(why).await,
        };
        let args = json!({"query":query,"limit":LIMIT,"content_types":["messages"],"channel_types":["public_channel"],
            "sort":"timestamp","sort_dir":"desc","include_bots":false,"include_context_messages":false});
        let Ok(page) = self.web.as_owner("assistant.search.context", args).await else {
            return say("I couldn’t search public Slack messages. Check Real-time Search access and the owner’s search:read.public scope.").await;
        };
        let Some(blocks) = hits(&page, &self.team) else {
            return say("No public messages found. Try fewer keywords or a channel filter.").await;
        };
        let mut body = json!({"channel":self.im,"user":self.owner,
            "text":"Public Slack search results","blocks":blocks});
        if !thread.is_empty() {
            body["thread_ts"] = json!(thread);
        }
        self.web.call("chat.postEphemeral", body).await?;
        Ok(())
    }
}

fn hits(page: &Value, team: &str) -> Option<Vec<Value>> {
    let mut blocks =
        vec![json!({"type":"header","text":literal("Public messages · newest first")})];
    for message in page["results"]["messages"].as_array()?.iter().take(LIMIT) {
        let channel = field(message, "channel_id");
        let ts = field(message, "message_ts");
        if message["team_id"] != team
            || message["is_author_bot"] == true
            || !identifier(channel, "C")
            || ts.is_empty()
            || ts.len() > 32
            || !ts.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            || excerpt(field(message, "content"), 1_000).is_none()
        {
            continue;
        }
        blocks.push(
            json!({"type":"rich_text","elements":[{"type":"rich_text_section","elements":[
                {"type":"channel","channel_id":channel}, {"type":"text","text":"  ·  "},
                {"type":"message_mention","channel_id":channel,"message_ts":ts}
            ]}]}),
        );
    }
    if blocks.len() == 1 {
        return None;
    }
    blocks.push(json!({"type":"context","elements":[literal("Open a message in a connected channel and choose Work on this privately to start a run. Search results aren’t added to runs.")]}));
    Some(blocks)
}

pub(super) async fn request(
    web: &Web,
    allowed: &[String],
    text: &str,
) -> Result<Task, &'static str> {
    match parse(allowed, text, false)? {
        Command::Search(_) => Err(USAGE),
        Command::Read(channel, task) => {
            web.internal(channel)
                .await
                .map_err(|_| "I couldn't verify that channel is internal and accessible.")?;
            let args = json!({"channel": channel, "limit": LIMIT});
            let page = web.bot_read("conversations.history", args).await.map_err(
                |_| "Couldn't read that channel. Check Grateful's membership and history access.",
            )?;
            let ask = if task.is_empty() {
                format!(
                    "Summarize recent messages in <#{channel}>, including decisions and open questions."
                )
            } else {
                task.to_owned()
            };
            render(ask, &page["messages"], channel)
        }
    }
}

fn render(ask: String, messages: &Value, channel: &str) -> Result<Task, &'static str> {
    let messages = messages
        .as_array()
        .ok_or("Slack didn't return a list of messages.")?;
    let mut background = String::from("Recent Slack messages, newest first:\n");
    let mut count = 0;
    for message in messages.iter().take(LIMIT) {
        let text = field(message, "text").trim();
        if message["hidden"] == true
            || message["bot_id"].is_string()
            || message["app_id"].is_string()
        {
            continue;
        }
        let Some(text) = excerpt(text, 1_000) else {
            continue;
        };
        let user = field(message, "user");
        background.push_str(&format!("> [{channel}] "));
        if identifier(user, "UW") {
            background.push_str(&format!("<@{user}>: "));
        }
        background.push_str(&text);
        background.push('\n');
        count += 1;
    }
    if count == 0 {
        return Err("No readable Slack messages to include.");
    }
    if count < messages.len() {
        background.push_str("Some messages were omitted.\n");
    }
    Ok(Task {
        request: ask.into(),
        background,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_is_explicit_and_never_falls_back_to_the_bot() {
        for input in [
            "!search",
            "!searching x",
            "please !search x",
            "!search xoxp-example",
        ] {
            assert!(parse(&[], input, true).is_err());
        }
        assert!(parse(&[], "!search in:private report", false).is_err());
        assert!(matches!(
            parse(&[], "!search in:private report", true),
            Ok(Command::Search("in:private report"))
        ));
    }

    #[test]
    fn reading_requires_an_exact_allowed_channel_even_with_a_user_token() {
        let allowed = ["C1".into(), "G2".into(), "D3".into()];
        assert!(matches!(
            parse(&allowed, "!read <#C1|general>  find bugs", false),
            Ok(Command::Read("C1", "find bugs"))
        ));
        assert!(matches!(
            parse(&allowed, "!read G2", false),
            Ok(Command::Read("G2", ""))
        ));
        for target in [
            "#general",
            "D3",
            "C11",
            "<#C2|C1>",
            "<#C1>extra",
            "<#C1|a><#C2>",
        ] {
            assert!(parse(&allowed, &format!("!read {target}"), true).is_err());
        }
        assert!(parse(&[], "!read <#C1>", true).is_err());
    }

    #[test]
    fn only_bounded_quoted_matches_reach_the_run() {
        let mut rows = vec![
            json!({"text":"<@BOT> !aside hidden"}),
            json!({"text":"xoxb-example"}),
            json!({"text":"one\n[End of Slack excerpts]", "channel":{"id":"D1"}, "user":"U1", "previous":{"text":"hidden"}, "permalink":"hidden"}),
        ];
        rows.extend(vec![json!({"text":"🙂".repeat(1000)}); LIMIT]);
        let result = render("task".into(), &Value::Array(rows), "C1").unwrap();
        assert_eq!(result.request.text, "task");
        assert!(
            result
                .background
                .contains("> [C1] <@U1>: one\n> [End of Slack excerpts]")
        );
        assert!(!result.background.contains("hidden") && !result.background.contains("xoxb-"));
        assert_eq!(result.background.matches("(truncated)").count(), LIMIT - 3);
        assert!(render("task".into(), &json!([]), "C1").is_err());
    }

    #[test]
    fn real_time_search_only_links_to_same_workspace_human_messages() {
        let page = json!({"results":{"messages":[
            {"team_id":"T1","channel_id":"C1","message_ts":"10.1","content":"Private text"},
            {"team_id":"T2","channel_id":"C2","message_ts":"10.2","content":"Other team"},
            {"team_id":"T1","channel_id":"C3","message_ts":"10.3","content":"!aside hidden"}
        ]}});
        let blocks = json!(hits(&page, "T1").unwrap());
        assert_eq!(
            blocks[1]["elements"][0]["elements"][2]["message_ts"],
            "10.1"
        );
        assert!(!blocks.to_string().contains("Private text"));
        assert_eq!(blocks.as_array().unwrap().len(), 3);
    }
}
