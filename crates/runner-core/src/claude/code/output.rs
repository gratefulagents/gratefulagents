//! Keep Claude Code's partial Messages events, not its duplicate assistant
//! transcripts, permission notifications, debug output or error strings.

use rig_core::http_client::{self as http, Bytes, Result, StatusCode};
use serde_json::{Value, json};

use super::{failed, input, problem};

#[derive(Default)]
pub(super) struct Output {
    pub sent: bool,
    pub done: bool,
    review: bool,
    web: bool,
    started: bool,
    local_call: bool,
    search: bool,
    searches: usize,
    offset: u64,
    next_index: u64,
    terminal: Option<Value>,
}

impl Output {
    pub fn new(review: bool, web: bool) -> Self {
        Self {
            review,
            web,
            ..Self::default()
        }
    }

    pub fn read(&mut self, body: &Value, mut message: Value) -> Result<Option<Bytes>> {
        if !message["parent_tool_use_id"].is_null() {
            return Ok(None);
        }
        match message["type"].as_str() {
            Some("system") if message["subtype"] == "init" => {
                check_model(body, &message)?;
                if message["apiKeySource"] != "none" {
                    return Err(failed());
                }
            }
            Some("stream_event") if self.sent => {
                let event = message["event"].take();
                if event["type"] == "message_start" {
                    check_model(body, &event["message"])?;
                }
                if !self.review {
                    return self.event(body, event);
                }
            }
            Some("result") => {
                if message["is_error"] != false || message["subtype"] != "success" || !self.sent {
                    return Err(rejection(&message));
                }
                self.done = true;
                let event = if self.review {
                    // A failed or partial verdict must never authorize a tool.
                    let verdict = &message["structured_output"];
                    if !verdict.is_object() {
                        return Err(failed());
                    }
                    json!({"type":"message", "role":"assistant", "model":body["model"],
                        "content":[{"type":"text", "text":verdict.to_string()}],
                        "usage":message["usage"], "stop_reason":"end_turn"})
                } else {
                    self.terminal.take().ok_or_else(failed)?
                };
                return Ok(Some(frame(&event)));
            }
            _ => {}
        }
        Ok(None)
    }

    fn event(&mut self, body: &Value, mut event: Value) -> Result<Option<Bytes>> {
        let kind = event["type"].as_str().ok_or_else(failed)?;
        match kind {
            "message_start" => {
                if self.started {
                    // A hosted search starts another Messages reply. Rig must
                    // see one turn, with a distinct index for every block.
                    if !self.search {
                        return Err(failed());
                    }
                    self.search = false;
                    self.offset = self.next_index;
                    return Ok(None);
                }
                self.started = true;
            }
            "content_block_start" | "content_block_delta" | "content_block_stop" => {
                let index = event["index"]
                    .as_u64()
                    .filter(|i| *i < 100_000)
                    .ok_or_else(failed)?;
                let index = self.offset + index;
                self.next_index = self.next_index.max(index + 1);
                event["index"] = index.into();
                if event["content_block"]["type"] == "tool_use" {
                    let block = &mut event["content_block"];
                    let name = block["name"].as_str().ok_or_else(failed)?;
                    if name == "WebSearch" && self.web && self.searches < 5 {
                        self.search = true;
                        self.searches += 1;
                        block["type"] = "server_tool_use".into();
                        block["name"] = "web_search".into();
                    } else {
                        let local = input::tool_name(body, name).ok_or_else(failed)?;
                        block["name"] = local.into();
                        self.local_call = true;
                    }
                }
            }
            "message_delta" if event["delta"]["stop_reason"].is_string() => {
                if self.local_call {
                    // A complete tool turn transfers control back to Grateful.
                    // Never let the CLI run another model turn for these calls.
                    if event["delta"]["stop_reason"] != "tool_use" {
                        return Err(failed());
                    }
                    self.done = true;
                } else if self.search && event["delta"]["stop_reason"] == "tool_use" {
                    return Ok(None);
                } else {
                    // Rig finishes at this event, so wait for CLI success first.
                    self.terminal = Some(event);
                    return Ok(None);
                }
            }
            "message_delta" => {}
            "error" => return Err(failed()),
            _ => return Ok(None),
        }
        Ok(Some(frame(&event)))
    }
}

fn frame(event: &Value) -> Bytes {
    let kind = event["type"].as_str().unwrap_or_default();
    format!("event: {kind}\ndata: {event}\n\n").into()
}

fn check_model(body: &Value, message: &Value) -> Result<()> {
    let wanted = body["model"].as_str().ok_or_else(failed)?;
    let actual = message["model"].as_str().ok_or_else(failed)?;
    // An undated name may resolve to a dated release of that same model.
    if actual == wanted
        || actual
            .strip_prefix(wanted)
            .and_then(|s| s.strip_prefix('-'))
            .is_some_and(|date| date.len() == 8 && date.bytes().all(|c| c.is_ascii_digit()))
    {
        return Ok(());
    }
    Err(problem("grateful_cli_model"))
}

fn rejection(message: &Value) -> http::Error {
    let status = message["api_error_status"]
        .as_u64()
        .and_then(|n| u16::try_from(n).ok())
        .and_then(|n| StatusCode::from_u16(n).ok())
        .filter(|s| s.is_client_error() || s.is_server_error());
    let Some(status) = status else {
        return failed();
    };
    // Some CLI errors quote the prompt. Never put them in a transport error.
    let text = message["result"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let reason = if text.contains("model")
        && (text.contains("not available")
            || text.contains("not found")
            || text.contains("access to")
            || text.contains("invalid model"))
    {
        "model not available"
    } else if text.contains("billing")
        || text.contains("extra usage")
        || text.contains("credit balance")
    {
        "billing"
    } else if text.contains("image") {
        "image"
    } else if text.contains("prompt is too long") {
        "prompt is too long"
    } else {
        ""
    };
    http::Error::non_success_with_details(status, Default::default(), reason.into())
}
