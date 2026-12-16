//! What a run saves, and how it reads back as a conversation.
//!
//! Events are stored for good and will cross the network in the cloud, so
//! they are our own types. Changing one means reading the old form too.

use rig_core::completion::message::{
    AssistantContent, Message, ToolCall, ToolResultContent, UserContent,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    User {
        text: String,
    },
    Assistant {
        text: String,
        calls: Vec<Call>,
        #[serde(default)]
        usage: Usage,
        /// The provider condensed the conversation so far into items that
        /// `native` holds, so nothing before this reply is sent again.
        #[serde(default)]
        compacted: bool,
        /// The reply as rig holds it, which keeps the provider's own items
        /// (such as encrypted reasoning) for the next request. If rig stops
        /// reading it, `text` and `calls` still tell the conversation.
        #[serde(default)]
        native: Value,
    },
    ToolResult {
        call_id: String,
        status: ToolStatus,
        output: String,
    },
    /// A turn ended. The next user message starts another.
    Finished {
        outcome: Outcome,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Call {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Ok,
    Error,
    /// Stopped partway, by the user or a crash. It may have had effects.
    Interrupted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Outcome {
    Done,
    Stopped,
    /// The agent used all the model calls one turn may make.
    Limit,
    Failed {
        error: String,
    },
}

/// Progress shown while it happens and never saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Live {
    /// More of the reply being written.
    Text(String),
    /// The reply is being asked for again; drop what was shown of it.
    Restart,
}

/// The tool calls in `events` that have no result yet, in order.
pub fn unanswered(events: &[Event]) -> Vec<Call> {
    let mut open: Vec<Call> = Vec::new();
    for event in events {
        match event {
            Event::Assistant { calls, .. } => open.extend(calls.iter().cloned()),
            Event::ToolResult { call_id, .. } => open.retain(|call| call.id != *call_id),
            Event::User { .. } | Event::Finished { .. } => {}
        }
    }
    open
}

/// The conversation `events` tell, as the model is sent it.
pub fn messages(events: &[Event]) -> Vec<Message> {
    // Without a readable `native` the condensed history is lost, so go back
    // to the events it was made from.
    let start = events.iter().rposition(|event| {
        matches!(event, Event::Assistant { compacted: true, native, .. }
            if Message::deserialize(native).is_ok())
    });
    let events = &events[start.unwrap_or(0)..];

    let mut messages = Vec::new();
    let mut calls: Vec<ToolCall> = Vec::new();
    let mut results = Vec::new();
    for event in events {
        if !matches!(event, Event::ToolResult { .. }) && !results.is_empty() {
            messages.push(Message::tool_results(std::mem::take(&mut results)));
        }
        match event {
            Event::User { text } => messages.push(Message::user(text)),
            Event::Assistant {
                text,
                calls: own,
                native,
                ..
            } => {
                let message =
                    serde_json::from_value(native.clone()).unwrap_or_else(|_| rebuilt(text, own));
                if let Message::Assistant(turn) = &message {
                    calls = turn.tool_calls().cloned().collect();
                    if !turn.content.is_empty() {
                        messages.push(message);
                    }
                }
            }
            Event::ToolResult {
                call_id,
                status,
                output,
            } => {
                if let Some(call) = calls.iter().find(|call| call.id.to_string() == *call_id) {
                    let mut result = call.result(vec![ToolResultContent::text(output)]);
                    result.is_error = *status != ToolStatus::Ok;
                    results.push(result);
                }
            }
            Event::Finished { .. } => {}
        }
    }
    if !results.is_empty() {
        messages.push(Message::User {
            content: results.into_iter().map(UserContent::ToolResult).collect(),
        });
    }
    messages
}

fn rebuilt(text: &str, calls: &[Call]) -> Message {
    let mut content = Vec::new();
    if !text.is_empty() {
        content.push(AssistantContent::text(text));
    }
    for call in calls {
        if let Ok(name) = call.name.as_str().try_into() {
            content.push(AssistantContent::tool_call(
                &call.id,
                name,
                call.arguments.clone(),
            ));
        }
    }
    Message::from(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> Event {
        Event::User { text: text.into() }
    }

    fn assistant(text: &str, compacted: bool, native: Value) -> Event {
        Event::Assistant {
            text: text.into(),
            calls: Vec::new(),
            usage: Usage::default(),
            compacted,
            native,
        }
    }

    #[test]
    fn a_conversation_starts_at_its_last_readable_compaction() {
        let native = |text| serde_json::to_value(rebuilt(text, &[])).unwrap();
        let events = [
            user("one"),
            assistant("two", true, native("two")),
            user("three"),
            assistant("four", true, native("four")),
            user("five"),
        ];
        let rest = [rebuilt("four", &[]), Message::user("five")];
        assert_eq!(messages(&events), rest);

        let mut events = events.to_vec();
        events[3] = assistant("four", true, Value::Null);
        assert_eq!(messages(&events).len(), 4, "from the one before");
        events[1] = assistant("two", true, Value::Null);
        assert_eq!(messages(&events).len(), 5, "from the beginning");
    }
}
