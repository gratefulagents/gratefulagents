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
    /// The model looked at the web while writing the reply that follows.
    /// OpenAI does that for it, and what it has to be sent again of it is in
    /// that reply's `native`, so this is only to show.
    Browsed {
        step: Browse,
    },
    /// A call needs the user's permission, and does not run until they give it.
    Asked {
        call_id: String,
        tool: String,
        /// Exactly what they would allow: a command, or the files to change.
        scope: String,
        /// Why, as the user is told.
        reason: String,
        /// The names of values the user is asked to type in with their
        /// answer. The values never reach the run.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        secrets: Vec<String>,
    },
    /// What the user said to an [`Event::Asked`], or what the reviewer said
    /// about a call in place of the user, which nothing asks first.
    Answered {
        call_id: String,
        answer: Answer,
        /// Saved before there was a reviewer, it is the user.
        #[serde(default)]
        by: Answerer,
        /// Why, when the reviewer answered.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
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

/// One thing the model did on the web.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "did", rename_all = "snake_case")]
pub enum Browse {
    Search {
        queries: Vec<String>,
    },
    Open {
        url: String,
    },
    /// Look for `text` in a page.
    Find {
        url: String,
        text: String,
    },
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
    /// A command that went on by itself after this result.
    Running,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Once,
    /// Whenever the same scope comes up again in this run, or for a tool
    /// whose every call asks, whenever it is called again.
    Always,
    No,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answerer {
    #[default]
    User,
    /// The model that answers in the user's place: [`crate::review`].
    Reviewer,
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
    /// More of the model's summary of its thinking, which comes before the
    /// reply. Once the reply is saved, [`thinking`] reads it from there.
    Thinking(String),
    /// The reply is being asked for again; drop what was shown of it.
    Restart,
}

/// The model's summary of its thinking before a reply, from the reply's
/// `native` form. Empty if there is none, or rig no longer reads it.
pub fn thinking(native: &Value) -> String {
    let Ok(Message::Assistant(turn)) = Message::deserialize(native) else {
        return String::new();
    };
    let parts = turn.content.iter().filter_map(|part| match part {
        AssistantContent::Reasoning(reasoning) if !reasoning.text.trim().is_empty() => {
            Some(reasoning.text.trim())
        }
        _ => None,
    });
    parts.collect::<Vec<_>>().join("\n\n")
}

/// The tool calls in `events` that have no result yet, in order.
pub fn unanswered(events: &[Event]) -> Vec<Call> {
    let mut open: Vec<Call> = Vec::new();
    for event in events {
        match event {
            Event::Assistant { calls, .. } => open.extend(calls.iter().cloned()),
            Event::ToolResult { call_id, .. } => open.retain(|call| call.id != *call_id),
            Event::User { .. }
            | Event::Browsed { .. }
            | Event::Asked { .. }
            | Event::Answered { .. }
            | Event::Finished { .. } => {}
        }
    }
    open
}

/// Where the user's permission for a call stands.
#[derive(Debug, PartialEq, Eq)]
pub enum Permission {
    Unasked,
    Waiting,
    Granted,
    /// With what to tell the model.
    Refused(String),
}

/// Whether the user, or the reviewer in their place, has allowed `call` to do
/// `scope`. With no scope, the user allowing the tool always covers its every
/// call.
pub fn permission(events: &[Event], call: &Call, scope: Option<&str>) -> Permission {
    let mut asked = false;
    // The calls that asked for this same thing.
    let mut same = Vec::new();
    for event in events {
        match event {
            Event::Asked {
                call_id,
                tool,
                scope: theirs,
                ..
            } => {
                if *tool == call.name && scope.is_none_or(|scope| theirs == scope) {
                    same.push(call_id);
                    asked |= *call_id == call.id;
                }
            }
            Event::Answered {
                call_id,
                answer,
                by: Answerer::Reviewer,
                reason,
            } if *call_id == call.id => {
                return match answer {
                    Answer::Once | Answer::Always => Permission::Granted,
                    Answer::No => Permission::Refused(format!(
                        "The reviewer that answers for the user did not allow this, so it did not run. Its reason: {}\n\
                         Do not try to get the same effect another way. Go on only in a clearly safer way that stays within the sandbox; otherwise stop and tell the user what you need.",
                        reason.as_deref().unwrap_or("none given"),
                    )),
                };
            }
            Event::Answered {
                call_id,
                answer: Answer::Always,
                by: Answerer::User,
                ..
            } if same.contains(&call_id) => return Permission::Granted,
            Event::Answered {
                call_id,
                answer,
                by: Answerer::User,
                ..
            } if asked && *call_id == call.id => {
                return match answer {
                    Answer::Once | Answer::Always => Permission::Granted,
                    Answer::No => Permission::Refused(
                        "The user did not allow this, so it did not run. Do not try to get the same effect another way.".into(),
                    ),
                };
            }
            Event::User { .. } if asked => {
                return Permission::Refused(
                    "The user did not allow this, so it did not run. They wrote a message instead."
                        .into(),
                );
            }
            _ => {}
        }
    }
    if asked {
        Permission::Waiting
    } else {
        Permission::Unasked
    }
}

/// Whether the agent stopped to ask about the next call to run. If so, it had
/// started none of the calls still open.
pub fn stopped_to_ask(events: &[Event]) -> bool {
    let Some(next) = unanswered(events).into_iter().next() else {
        return false;
    };
    let about_next = |event: &&Event| match event {
        Event::Asked { call_id, .. } | Event::Answered { call_id, .. } => *call_id == next.id,
        _ => false,
    };
    matches!(
        events.iter().rev().find(about_next),
        Some(Event::Asked { .. })
    )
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
    // Messages written while calls were open, which go after their results.
    let mut held = Vec::new();
    for event in events {
        let open = results.len() < calls.len();
        if matches!(event, Event::Assistant { .. } | Event::User { .. }) && !open {
            calls.clear();
            if !results.is_empty() {
                messages.push(Message::tool_results(std::mem::take(&mut results)));
            }
            messages.append(&mut held);
        }
        match event {
            Event::User { text } if open => held.push(Message::user(text)),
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
                    result.is_error = !matches!(status, ToolStatus::Ok | ToolStatus::Running);
                    results.push(result);
                }
            }
            Event::Browsed { .. }
            | Event::Asked { .. }
            | Event::Answered { .. }
            | Event::Finished { .. } => {}
        }
    }
    if !results.is_empty() {
        messages.push(Message::User {
            content: results.into_iter().map(UserContent::ToolResult).collect(),
        });
    }
    messages.append(&mut held);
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
    fn permission_follows_from_the_saved_events() {
        let call = |id: &str| Call {
            id: id.into(),
            name: "shell".into(),
            arguments: Value::Null,
        };
        let asked = |id: &str, scope: &str| Event::Asked {
            call_id: id.into(),
            tool: "shell".into(),
            scope: scope.into(),
            reason: String::new(),
            secrets: Vec::new(),
        };
        let answered = |id: &str, answer| Event::Answered {
            call_id: id.into(),
            answer,
            by: Answerer::User,
            reason: None,
        };
        let ask =
            |events: &[Event], id: &str, scope: &str| permission(events, &call(id), Some(scope));
        let refused = |permission| matches!(permission, Permission::Refused(_));

        assert_eq!(ask(&[user("hi")], "a", "push"), Permission::Unasked);
        let mut events = vec![user("hi"), asked("a", "push")];
        assert_eq!(ask(&events, "a", "push"), Permission::Waiting);
        events.push(answered("a", Answer::Once));
        assert_eq!(ask(&events, "a", "push"), Permission::Granted);
        assert_eq!(
            ask(&events, "b", "push"),
            Permission::Unasked,
            "once is once"
        );

        events.extend([asked("b", "push"), answered("b", Answer::Always)]);
        assert_eq!(ask(&events, "c", "push"), Permission::Granted);
        assert_eq!(ask(&events, "c", "push --force"), Permission::Unasked);

        let no = [asked("a", "push"), answered("a", Answer::No)];
        assert!(refused(ask(&no, "a", "push")));
        assert_eq!(ask(&no, "b", "push"), Permission::Unasked);
        // Writing something instead of answering is a no.
        let wrote = [
            asked("a", "push"),
            user("wait"),
            answered("a", Answer::Once),
        ];
        assert!(refused(ask(&wrote, "a", "push")));

        // Without a scope, always covers the tool whatever it is asked to do.
        let always = [asked("a", "push"), answered("a", Answer::Always)];
        let any = |id: &str| permission(&always, &call(id), None);
        assert_eq!(any("b"), Permission::Granted);
        let other = Call {
            name: "other".into(),
            ..call("b")
        };
        assert_eq!(permission(&always, &other, None), Permission::Unasked);

        // The reviewer answers about one call, which nothing asks first.
        let reviewed = |id: &str, answer| Event::Answered {
            call_id: id.into(),
            answer,
            by: Answerer::Reviewer,
            reason: Some("not asked for".into()),
        };
        let allowed = [reviewed("a", Answer::Once)];
        assert_eq!(ask(&allowed, "a", "push"), Permission::Granted);
        assert_eq!(ask(&allowed, "b", "push"), Permission::Unasked);
        let Permission::Refused(why) = ask(&[reviewed("a", Answer::No)], "a", "push") else {
            panic!("a reviewer's no is a no");
        };
        assert!(why.contains("not asked for"), "{why}");
    }

    #[test]
    fn an_answer_saved_before_the_reviewer_is_the_users() {
        let old = r#"{"type":"answered","call_id":"a","answer":"once"}"#;
        let event: Event = serde_json::from_str(old).unwrap();
        let expected = Event::Answered {
            call_id: "a".into(),
            answer: Answer::Once,
            by: Answerer::User,
            reason: None,
        };
        assert_eq!(event, expected);
        let saved = serde_json::to_string(&expected).unwrap();
        assert_eq!(serde_json::from_str::<Event>(&saved).unwrap(), expected);
    }

    #[test]
    fn a_message_written_while_calls_are_open_follows_their_results() {
        let call = |id: &str| Call {
            id: id.into(),
            name: "shell".into(),
            arguments: serde_json::json!({}),
        };
        let result = |id: &str| Event::ToolResult {
            call_id: id.into(),
            status: ToolStatus::Ok,
            output: id.into(),
        };
        let mut turn = assistant("", false, Value::Null);
        if let Event::Assistant { calls, .. } = &mut turn {
            *calls = vec![call("a"), call("b")];
        }
        let events = [
            user("first"),
            turn,
            result("a"),
            user("second"),
            result("b"),
            assistant("ok", false, Value::Null),
        ];
        let sent = serde_json::to_string(&messages(&events)).unwrap();
        let at = |text: &str| sent.find(text).unwrap_or_else(|| panic!("{text}: {sent}"));
        assert_eq!(messages(&events).len(), 5, "{sent}");
        assert!(at("first") < at("second") && at("second") < at("\"ok\""));
        assert!(sent.rfind("\"b\"").unwrap() < at("second"), "{sent}");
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
