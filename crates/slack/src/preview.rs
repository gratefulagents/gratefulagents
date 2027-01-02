//! How a Slack send will read. This never changes the call or the scope of an approval.

use markdown::{Options, mdast::Node};
use runner_core::{event::Call, mcp, model::is_web, tools::visible, words::quoted};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Preview {
    pub title: String,
    pub html: String,
}

impl Preview {
    pub fn of(call: &Call) -> Option<Self> {
        if !is_send(&call.name) {
            return None;
        }
        // A malformed message should leave the ordinary tool details, not break the chat.
        std::panic::catch_unwind(|| {
            let (title, body, options) = message(&call.arguments)?;
            let html = markdown::to_html_with_options(&body, &options).ok()?;
            // Emoji sequences can have joiners. Don't hide other invisible characters.
            (!html.is_empty() && html.split('\u{200d}').all(|s| visible(s) == s))
                .then_some(Self { title, html })
        })
        .ok()?
    }
}

/// For a private approval DM, alongside (never instead of) the exact scope.
/// Only literal text runs: no active links, user tags or channel notifications.
pub fn approval(tool: &str, scope: &str) -> Option<Value> {
    if !is_send(tool) {
        return None;
    }
    std::panic::catch_unwind(|| {
        let (title, body, options) = message(&serde_json::from_str(scope).ok()?)?;
        let root = markdown::to_mdast(&body, &options.parse).ok()?;
        let mut runs = Vec::new();
        quote(&root, Value::Null, &mut runs);
        let text: String = runs.iter().filter_map(|run| run["text"].as_str()).collect();
        if text.trim().is_empty() || runs.len() > 100 || visible(&text) != text || super::sensitive(&text) {
            return None;
        }
        Some(json!({"type":"rich_text", "elements":[
            {"type":"rich_text_section", "elements":[{"type":"text", "text":format!("Preview: {title}")}]},
            {"type":"rich_text_quote", "elements":runs}
        ]}))
    }).ok()?
}

fn quote(node: &Node, mut style: Value, runs: &mut Vec<Value>) {
    match node {
        Node::Strong(_) | Node::Heading(_) => style["bold"] = true.into(),
        Node::Emphasis(_) => style["italic"] = true.into(),
        Node::Delete(_) => style["strike"] = true.into(),
        Node::Code(_) | Node::InlineCode(_) => style["code"] = true.into(),
        _ => {}
    }
    if let Some(children) = node.children() {
        for (i, child) in children.iter().enumerate() {
            if i > 0
                && matches!(
                    node,
                    Node::Root(_) | Node::Blockquote(_) | Node::List(_) | Node::ListItem(_)
                )
            {
                runs.push(json!({"type":"text", "text":"\n"}));
            }
            if let Node::List(list) = node {
                let marker = match list.start {
                    Some(n) => format!("{}. ", n + i as u32),
                    None => "• ".to_owned(),
                };
                runs.push(json!({"type":"text", "text":marker}));
            }
            quote(child, style.clone(), runs);
        }
    } else {
        let text = match node {
            Node::Break(_) => "\n".to_owned(),
            Node::ThematicBreak(_) => "—".to_owned(),
            _ => node.to_string(),
        };
        if !text.is_empty() {
            let mut run = json!({"type":"text", "text":text});
            if !style.is_null() {
                run["style"] = style;
            }
            runs.push(run);
        }
    }
}

fn is_send(name: &str) -> bool {
    matches!(mcp::parts(name), Some((server, "slack_send_message"))
        if mcp::slack::personal(server) || server == "slack")
}

fn message(args: &Value) -> Option<(String, String, Options)> {
    // With blocks the text can be just a notification fallback, not what gets posted.
    if !args["blocks"].is_null() || !args["attachments"].is_null() || args["mrkdwn"] == false {
        return None;
    }
    // The hosted tool takes standard Markdown. Older `text` calls use mrkdwn.
    let (text, legacy) = match (&args["message"], &args["text"]) {
        (Value::String(text), Value::Null) => (text, false),
        (Value::Null, Value::String(text)) => (text, true),
        _ => return None,
    };
    if text.trim().is_empty() || text.len() > 40_000 {
        return None;
    }
    let get = |key: &str| args[key].as_str().filter(|s| !s.trim().is_empty());
    let mut title = "Slack message".to_owned();
    if let Some(to) = get("channel_id").or_else(|| get("channel")) {
        title.push_str(&format!(" to {}", quoted(&visible(to))));
    }
    if let Some(thread) = get("thread_ts") {
        title.push_str(&format!(" · Reply in thread {}", quoted(&visible(thread))));
        if args["reply_broadcast"] == true {
            title.push_str(" and in the channel");
        }
    }
    if let Some(id) = get("draft_id") {
        title.push_str(&format!(" · Deletes draft {}", quoted(&visible(id))));
    }
    if args["unfurl_app_links"] == true {
        title.push_str(" · Includes app link previews");
    }

    let mut options = Options::gfm();
    // No images, raw HTML or footnotes that can reach outside this message.
    let syntax = &mut options.parse.constructs;
    syntax.label_start_image = false;
    syntax.html_flow = false;
    syntax.html_text = false;
    syntax.gfm_footnote_definition = false;
    syntax.gfm_label_start_footnote = false;
    options.parse.gfm_strikethrough_single_tilde = legacy;
    // Recognize Slack's <url|link text> before Markdown can turn part of it
    // into an automatic link. Keep ordinary [label](url) destinations intact.
    options.parse.constructs.autolink = false;
    options.parse.constructs.gfm_autolink_literal = false;
    let tree = markdown::to_mdast(text, &options.parse).ok()?;
    options.parse.constructs.autolink = true;
    options.parse.constructs.gfm_autolink_literal = true;
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    rewrite(&tree, text, legacy, &mut at, &mut out);
    out.push_str(&text[at..]);
    Some((title, out, options))
}

// Work on the source ranges of prose only. An emoji in a command or a URL
// must stay literal, and Markdown's escapes must not be decoded twice.
fn rewrite(node: &Node, text: &str, legacy: bool, at: &mut usize, out: &mut String) {
    let Some(pos) = node.position() else { return };
    let (start, end) = (pos.start.offset, pos.end.offset);
    let source = &text[start..end];
    if matches!(node, Node::Text(_)) {
        out.push_str(&text[*at..start]);
        prose(source, out);
        *at = end;
        return;
    }
    let bold = legacy && matches!(node, Node::Emphasis(_)) && source.starts_with('*');
    if bold {
        out.push_str(&text[*at..start]);
        out.push('*');
        *at = start;
    }
    for child in node.children().into_iter().flatten() {
        rewrite(child, text, legacy, at, out);
    }
    if bold {
        out.push_str(&text[*at..end]);
        out.push('*');
        *at = end;
    }
}

fn prose(mut text: &str, out: &mut String) {
    while let Some(i) = text.find([':', '<', '\n']) {
        out.push_str(&text[..i]);
        let mark = &text[i..i + 1];
        text = &text[i + 1..];
        match mark {
            "\n" => out.push_str("  \n"),
            ":" if text.starts_with("//") => {
                let end = text
                    .find(|c: char| c.is_whitespace() || c == '>')
                    .unwrap_or(text.len());
                out.push(':');
                out.push_str(&text[..end]);
                text = &text[end..];
            }
            ":" if let Some((name, rest)) = text.split_once(':')
                && let Some(emoji) = emoji(name) =>
            {
                out.push_str(emoji);
                text = rest;
            }
            "<" if let Some(end) = text.find(['<', '>'])
                && text.as_bytes()[end] == b'>'
                && let Some(tag) = tag(&text[..end]) =>
            {
                out.push_str(&tag);
                text = &text[end + 1..];
            }
            _ => out.push_str(mark),
        }
    }
    out.push_str(text);
}

fn emoji(name: &str) -> Option<&'static str> {
    let shortcode = match name {
        "thinking_face" => "thinking",
        "rolling_on_the_floor_laughing" => "rofl",
        "skin-tone-2" => return Some("🏻"),
        "skin-tone-3" => return Some("🏼"),
        "skin-tone-4" => return Some("🏽"),
        "skin-tone-5" => return Some("🏾"),
        "skin-tone-6" => return Some("🏿"),
        _ => name,
    };
    Some(emojis::get_by_shortcode(shortcode)?.as_str())
}

fn tag(name: &str) -> Option<String> {
    let (id, label) = name
        .split_once('|')
        .map_or((name, None), |(id, label)| (id, Some(label)));
    if is_web(id)
        && !id.contains(char::is_whitespace)
        && let Some(label) = label
        && !label.is_empty()
        && !label.contains(['[', ']', '\\', '\n'])
    {
        return Some(format!("[{label}](<{id}>)"));
    }
    let (prefix, id) = match id {
        "!channel" | "!here" | "!everyone" => return Some(format!("@{}", &id[1..])),
        _ if id.starts_with('@') && super::identifier(&id[1..], "UW") => ('@', &id[1..]),
        _ if id.starts_with('#') && super::identifier(&id[1..], "CG") => ('#', &id[1..]),
        _ => return None,
    };
    let label = label
        .map(|s| s.trim_start_matches(prefix))
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || "-_. ".contains(c)));
    Some(format!("{prefix}{}", label.unwrap_or(id)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn send(args: Value) -> Call {
        Call {
            id: "post".into(),
            name: "mcp__slack--cloud-7__slack_send_message".into(),
            arguments: args,
        }
    }

    #[test]
    fn a_send_uses_standard_markdown_and_slack_emoji_outside_code() {
        let call = send(
            json!({"channel_id":"C123", "thread_ts":"135.2", "reply_broadcast":true,
            "message":"**Ready** :tada::rocket: *today* ~~tomorrow~~\n<@U1> in <#C2|releases> <!here>\n\n- :+1::skin-tone-4: `:wave:`\n- [Notes](https://example.org/:eyes:) 🥳 :team_logo:\n\n```\n:smile: **literal**\n```"}),
        );
        let preview = Preview::of(&call).unwrap();
        assert_eq!(
            preview.title,
            "Slack message to C123 · Reply in thread 135.2 and in the channel"
        );
        let html = preview.html;
        for part in [
            "<strong>Ready</strong> 🎉🚀 <em>today</em> <del>tomorrow</del><br",
            "@U1 in #releases @here",
            "<li>👍🏽 <code>:wave:</code>",
            r#"<a href="https://example.org/:eyes:">Notes</a> 🥳 :team_logo:"#,
            "<pre><code>:smile: **literal**",
        ] {
            assert!(html.contains(part), "missing {part} in {html}");
        }
        assert!(
            call.arguments["message"]
                .as_str()
                .unwrap()
                .contains(":tada:")
        );
    }

    #[test]
    fn older_text_calls_use_slack_bold_and_links() {
        let mut call = send(
            json!({"channel":"U2", "text":"*Hey* _there_ ~old~ <https://example.org|notes> :thinking_face:"}),
        );
        call.name = "mcp__slack--mac-2__slack_send_message".into();
        let preview = Preview::of(&call).unwrap();
        assert_eq!(preview.title, "Slack message to U2");
        assert_eq!(
            preview.html,
            r#"<p><strong>Hey</strong> <em>there</em> <del>old</del> <a href="https://example.org">notes</a> 🤔</p>"#
        );
    }

    #[test]
    fn slack_links_can_have_a_phrase_as_a_label() {
        let call = send(
            json!({"message":"👩‍💻 <https://example.org/:wave:|Release notes> :white_check_mark:"}),
        );
        assert_eq!(
            Preview::of(&call).unwrap().html,
            r#"<p>👩‍💻 <a href="https://example.org/:wave:">Release notes</a> ✅</p>"#
        );
    }

    #[test]
    fn an_approval_dm_quotes_styled_text_without_notifying_anyone() {
        let call = send(
            json!({"channel_id":"C1", "message":"**Ready** :tada:\n<@U1> <!here> [notes](https://example.org/) `:wave:`"}),
        );
        let block = approval(&call.name, &call.arguments.to_string()).unwrap();
        let quote = &block["elements"][1];
        assert_eq!(quote["type"], "rich_text_quote");
        let runs = quote["elements"].as_array().unwrap();
        assert!(runs.iter().all(|run| run["type"] == "text"));
        assert_eq!(runs[0]["style"]["bold"], true);
        assert_eq!(runs.last().unwrap()["style"]["code"], true);
        let text: String = runs
            .iter()
            .map(|run| run["text"].as_str().unwrap())
            .collect();
        assert_eq!(text, "Ready 🎉\n@U1 @here notes :wave:");
        assert!(approval(&call.name, "not a scope").is_none());
    }

    #[test]
    fn the_preview_cannot_load_images_or_insert_markup() {
        let call = send(
            json!({"message":"<img src='file:///tmp/file'> ![look](https://example.org/pixel) [bad](javascript:alert) <script>hello</script>"}),
        );
        let html = Preview::of(&call).unwrap().html;
        assert!(html.contains("&lt;img") && html.contains("look"), "{html}");
        assert!(
            !html.contains("<img") && !html.contains("<script") && !html.contains("javascript:")
        );
    }

    #[test]
    fn only_unambiguous_message_calls_get_a_preview() {
        for args in [
            json!(null),
            json!({"message":" "}),
            json!({"text":42}),
            json!({"text":"fallback", "blocks":[{}]}),
            json!({"text":"yes", "message":"no"}),
            json!({"message":"hi\u{202e}there"}),
            json!({"message":"&#x202e;hi"}),
        ] {
            assert_eq!(Preview::of(&send(args)), None);
        }
        let mut call = send(json!({"message":"hi"}));
        for name in [
            "mcp__notes__slack_send_message",
            "mcp__slack--mac-1__slack_send_message_draft",
            "mcp__slack--mac-1__slack_read_thread",
            "shell",
        ] {
            call.name = name.to_owned();
            assert_eq!(Preview::of(&call), None);
        }
    }
}
