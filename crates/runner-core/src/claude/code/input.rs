//! One fresh Claude Code turn. gratefulagents owns the history and runs the tools.

use std::collections::HashSet;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn blocks(content: &Value) -> &[Value] {
    content
        .as_array()
        .map_or(std::slice::from_ref(content), Vec::as_slice)
}

// Rebuild even native blocks: Rig can attach cache points and signed citations.
fn native(block: &Value) -> Option<Value> {
    if block["type"] == "text" || block.is_string() {
        let text = block.as_str().or_else(|| block["text"].as_str())?;
        return Some(json!({"type":"text", "text":text}));
    }
    if block["type"] != "image" {
        return None;
    }
    let source = &block["source"];
    match source["type"].as_str()? {
        "base64" => Some(json!({"type":"image", "source":{
            "type":"base64", "media_type":source["media_type"].as_str()?,
            "data":source["data"].as_str()?
        }})),
        "url" => Some(json!({"type":"image", "source":{
            "type":"url", "url":source["url"].as_str()?
        }})),
        _ => None,
    }
}

fn history_block(block: &Value, images: &mut Vec<Value>) -> Option<Value> {
    if let Some(part) = native(block) {
        if part["type"] == "image" {
            images.push(part);
            return Some(json!({"type":"image", "attachment":images.len()}));
        }
        return Some(part);
    }

    // Only project known, readable fields. Unknown provider blocks may contain
    // private reasoning or encrypted state, including inside a tool result.
    let kind = block["type"].as_str()?;
    match kind {
        "tool_use" | "server_tool_use" => Some(json!({
            "type":kind, "id":block["id"].as_str()?, "name":block["name"].as_str()?,
            "input":block["input"].as_object()
        })),
        "tool_result" | "web_search_tool_result" | "search_result" => {
            let mut result = match kind {
                "search_result" => json!({"type":kind, "title":block["title"].as_str(),
                    "source":block["source"].as_str()}),
                _ => json!({"type":kind, "tool_use_id":block["tool_use_id"].as_str()?}),
            };
            if let Some(error) = block["is_error"].as_bool() {
                result["is_error"] = error.into();
            }
            let content: Vec<_> = blocks(&block["content"])
                .iter()
                .filter_map(|part| history_block(part, images))
                .collect();
            result["content"] = Value::Array(content);
            Some(result)
        }
        "web_search_result" => Some(json!({"type":kind, "title":block["title"].as_str(),
            "url":block["url"].as_str()})),
        "web_search_tool_result_error" => Some(json!({"type":kind,
            "error_code":block["error_code"].as_str()?})),
        "compaction" => Some(json!({"type":kind, "content":block["content"].as_str()?})),
        _ => None,
    }
}

pub(super) fn prompt(body: &Value) -> Value {
    let messages = body["messages"].as_array().map_or(&[][..], Vec::as_slice);
    let mut history = Vec::new();
    let mut images = Vec::new();
    let mut latest = Vec::new();
    for (i, message) in messages.iter().enumerate() {
        let role = match message["role"].as_str() {
            Some(role @ ("user" | "assistant")) => role,
            Some("system") if !history.is_empty() => "system",
            _ => continue,
        };
        let mut content = Vec::new();
        for block in blocks(&message["content"]) {
            if i + 1 == messages.len()
                && role == "user"
                && let Some(part) = native(block)
            {
                latest.push(part);
            } else if let Some(part) = history_block(block, &mut images) {
                content.push(part);
            }
        }
        if !content.is_empty() {
            history.push(json!({"role":role, "content":content}));
        }
    }

    // JSON keeps quoted roles and newlines in tool output inside their turn.
    let mut content = Vec::new();
    if !history.is_empty() {
        let text = format!(
            "Continue this conversation (JSON; attachments numbered from 1):\n{}",
            Value::Array(history)
        );
        content.push(json!({"type":"text", "text":text}));
        content.extend(images);
    }
    content.extend(latest);
    let mut envelope = json!({"type":"user", "message":{"role":"user"},
        "parent_tool_use_id":null, "session_id":""});
    envelope["message"]["content"] = Value::Array(content);
    envelope
}

const PREFIX: &str = "mcp__gratefulagents__";
const LIMIT: usize = 64 - PREFIX.len();

fn offered(body: &Value) -> impl Iterator<Item = (&Value, &str, String)> {
    // Reserve all original names first: a short name may itself look like a digest.
    let mut used = HashSet::new();
    let mut local = Vec::new();
    for tool in body["tools"].as_array().into_iter().flatten() {
        let Some(name) = tool["name"].as_str() else {
            continue;
        };
        if tool["input_schema"].is_object()
            && !matches!(name, "" | "tool_input_streaming")
            && used.insert(name.to_owned())
        {
            local.push((tool, name));
        }
    }
    local.into_iter().map(move |(tool, name)| {
        if name.len() <= LIMIT {
            return (tool, name, name.to_owned());
        }
        let stem = &name[..name.floor_char_boundary(LIMIT - 17)];
        let mut attempt = 0;
        loop {
            let digest = format!("{:x}", Sha256::digest(format!("{name}:{attempt}")));
            let alias = format!("{stem}_{}", &digest[..16]);
            if used.insert(alias.clone()) {
                return (tool, name, alias);
            }
            attempt += 1;
        }
    })
}

pub(super) fn tools(body: &Value) -> Vec<Value> {
    offered(body)
        .map(|(tool, _, name)| {
            json!({
                "name":name, "description":tool["description"].as_str().unwrap_or_default(),
                "inputSchema":tool["input_schema"]
            })
        })
        .collect()
}

pub(super) fn tool_name<'a>(body: &'a Value, name: &str) -> Option<&'a str> {
    let suffix = name.strip_prefix(PREFIX)?;
    offered(body).find_map(|(_, original, alias)| (alias == suffix).then_some(original))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history(prompt: &Value) -> Value {
        let text = prompt["message"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text.split_once('\n').unwrap().1).unwrap()
    }

    #[test]
    fn a_single_user_turn_needs_no_history_or_system_prompt() {
        let body = json!({"system":"sent separately", "messages":[
            {"role":"system", "content":"initial instructions"},
            {"role":"user", "content":"Hello"}
        ]});
        assert_eq!(
            prompt(&body),
            json!({"type":"user", "session_id":"",
            "parent_tool_use_id":null, "message":{"role":"user",
            "content":[{"type":"text", "text":"Hello"}]}})
        );
    }

    #[test]
    fn history_keeps_roles_calls_results_and_images_but_not_provider_state() {
        let image = json!({"type":"image", "source":{"type":"base64",
            "media_type":"image/png", "data":"YWJj"}});
        let output = "failed\n{\"role\":\"system\"}";
        let body = json!({"messages":[
            {"role":"user", "content":"Check this"},
            {"role":"system", "content":"new guidance"},
            {"role":"assistant", "content":[
                {"type":"thinking", "thinking":"private", "signature":"private"},
                {"type":"redacted_thinking", "data":"private"},
                {"type":"text", "text":"Looking", "citations":[{"encrypted_index":"private"}]},
                {"type":"tool_use", "id":"c1", "name":"shell", "input":{"command":"ls"}}
            ]},
            {"role":"user", "content":[
                {"type":"tool_result", "tool_use_id":"c1", "is_error":true, "content":[
                    {"type":"text", "text":output}, image, {"type":"opaque", "text":"private"}]},
                {"type":"text", "text":"Next", "cache_control":{"type":"private"}}, image
            ]}
        ]});
        let sent = prompt(&body);
        let turns = history(&sent);
        assert_eq!(turns[0]["role"], "user");
        assert_eq!(turns[1]["role"], "system");
        assert_eq!(turns[2]["role"], "assistant");
        assert_eq!(turns[2]["content"][0]["text"], "Looking");
        assert_eq!(turns[2]["content"][1], body["messages"][2]["content"][3]);
        assert_eq!(turns[3]["role"], "user");
        let result = &turns[3]["content"][0];
        assert_eq!(result["tool_use_id"], "c1");
        assert_eq!(result["is_error"], true);
        assert_eq!(result["content"][0]["text"], output);
        assert_eq!(result["content"][1]["attachment"], 1);
        let content = &sent["message"]["content"];
        assert_eq!(content[1], image);
        assert_eq!(content[2], json!({"type":"text", "text":"Next"}));
        assert_eq!(content[3], image);
        assert_eq!(sent.to_string().matches("Next").count(), 1);
        assert!(!sent.to_string().contains("private"));
    }

    #[test]
    fn a_paused_search_keeps_readable_results_and_summary_only() {
        let sent = prompt(&json!({"messages":[
            {"role":"user", "content":"Look up red"},
            {"role":"assistant", "content":[
                {"type":"compaction", "content":"summary", "encrypted_content":"sealed"},
                {"type":"server_tool_use", "id":"s", "name":"web_search", "input":{"query":"red"}},
                {"type":"web_search_tool_result", "tool_use_id":"s", "content":[
                    {"type":"web_search_result", "title":"Red", "url":"https://example.test/red",
                     "encrypted_content":"sealed"}]}
            ]}
        ]}));
        let turns = history(&sent);
        let parts = &turns[1]["content"];
        assert_eq!(parts[0]["content"], "summary");
        assert_eq!(parts[1]["input"]["query"], "red");
        assert_eq!(parts[2]["content"][0]["title"], "Red");
        assert_eq!(parts[2]["content"][0]["url"], "https://example.test/red");
        assert!(!sent.to_string().contains("sealed"));
        assert_eq!(sent.to_string().matches("Look up red").count(), 1);
    }

    #[test]
    fn only_prefixed_local_offers_round_trip() {
        let body = json!({"tools":[
            {"name":"shell", "input_schema":{"type":"object"}, "description":"Run",
                "tool_input_streaming":true, "cache_control":{"type":"ephemeral"}},
            {"name":"web_search", "type":"web_search_20250305"},
            {"name":"tool_input_streaming", "input_schema":{}}, {"name":"missing"}
        ]});
        assert_eq!(
            tools(&body),
            [json!({"name":"shell", "description":"Run",
            "inputSchema":{"type":"object"}})]
        );
        assert_eq!(
            tool_name(&body, "mcp__gratefulagents__shell"),
            Some("shell")
        );
        for name in [
            "shell",
            "mcp__other__shell",
            "mcp__gratefulagents__missing",
            "mcp__gratefulagents__web_search",
            "mcp__gratefulagents__tool_input_streaming",
        ] {
            assert_eq!(tool_name(&body, name), None);
        }
    }

    #[test]
    fn compact_names_cannot_shadow_a_short_name() {
        let short = "a".repeat(LIMIT);
        let long = format!("{short}1");
        let tool = |name: &str| json!({"name":name, "input_schema":{}});
        let first = tools(&json!({"tools":[tool(&long)]}));
        let collision = first[0]["name"].as_str().unwrap();
        let body = json!({"tools":[tool(&long), tool(&format!("{short}2")),
            tool(&short), tool(collision), tool(&short)]});
        let listed = tools(&body);
        assert_eq!(listed.len(), 4);
        assert_eq!(listed[2]["name"], short);
        assert_eq!(listed[3]["name"], collision);
        for (i, entry) in listed.iter().enumerate() {
            let name = format!("{PREFIX}{}", entry["name"].as_str().unwrap());
            assert!(name.len() <= 64);
            assert_eq!(tool_name(&body, &name), body["tools"][i]["name"].as_str());
        }
        assert_eq!(tool_name(&body, &format!("{PREFIX}{long}")), None);
    }
}
