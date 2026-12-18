//! The agent's plan: a short list of steps for longer work, which the user
//! sees in the run. It is what the last call of [`TOOL`] set, so it lasts as
//! the run's events do. Once the conversation has been condensed since, the
//! model is told it again, as it may no longer see that call.
//!
//! The tool is Codex's `update_plan`, which OpenAI's models know. Codex and
//! Claude Code now offer theirs to fewer models, as newer ones keep track by
//! themselves; so it is offered for longer work only, and costs a few words
//! a call.

use anyhow::{Result, ensure};
use rig_core::completion::ToolDefinition;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::event::{Call, Event};

pub const TOOL: &str = "update_plan";
/// The most steps a plan may have.
const MOST: usize = 12;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub step: String,
    pub status: Status,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    InProgress,
    Completed,
}

pub fn definition() -> ToolDefinition {
    ToolDefinition::new(
        TOOL.try_into().expect("a valid name"),
        format!(
            "Keep a short plan of the steps of a long task, which the user sees. Use it only for \
             work of several steps that takes a while, never for a quick one. Send the whole \
             plan each time, at most {MOST} steps of a few words, with one in progress at a \
             time, and update it only when a step starts or is done."
        ),
        json!({
            "type": "object",
            "properties": {
                "plan": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "step": {"type": "string"},
                            "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]},
                        },
                        "required": ["step", "status"],
                    },
                },
            },
            "required": ["plan"],
        }),
    )
}

/// The plan `call` sets, if it is a call of [`TOOL`] that sets one.
pub fn of(call: &Call) -> Option<Vec<Step>> {
    (call.name == TOOL).then(|| checked(call).ok()).flatten()
}

/// The plan `call` sets, or why it sets none.
fn checked(call: &Call) -> Result<Vec<Step>> {
    let plan: Vec<Step> = serde_json::from_value(call.arguments["plan"].clone())?;
    ensure!(
        !plan.is_empty() && plan.len() <= MOST,
        "a plan has 1 to {MOST} steps"
    );
    ensure!(
        plan.iter().all(|step| !step.step.trim().is_empty()),
        "every step says what it is"
    );
    let working = plan.iter().filter(|step| step.status == Status::InProgress);
    ensure!(working.count() <= 1, "only one step may be in progress");
    Ok(plan)
}

/// What the model is told of a call of [`TOOL`].
pub fn update(call: &Call) -> Result<String> {
    checked(call)?;
    Ok("Plan updated.".into())
}

/// The plan after `events`, with where the call that set it is.
fn last(events: &[Event]) -> Option<(usize, Vec<Step>)> {
    events
        .iter()
        .enumerate()
        .rev()
        .find_map(|(at, event)| match event {
            Event::Assistant { calls, .. } => {
                calls.iter().rev().find_map(of).map(|plan| (at, plan))
            }
            _ => None,
        })
}

/// The plan after `events`, if the agent made one.
pub fn current(events: &[Event]) -> Option<Vec<Step>> {
    last(events).map(|(_, plan)| plan)
}

/// What to remind the model of, if the conversation was condensed since it
/// last set a plan that is not done.
pub(crate) fn note(events: &[Event], current: &[Event]) -> Option<String> {
    let (at, plan) = last(events)?;
    let since = events.len() - current.len();
    if at >= since || plan.iter().all(|step| step.status == Status::Completed) {
        return None;
    }
    let steps: String = plan
        .iter()
        .map(|step| format!("\n{}", shown(step)))
        .collect();
    Some(format!(
        "[Your plan as you last set it, before the conversation was condensed:{steps}]"
    ))
}

/// A step in a line of text.
pub fn shown(step: &Step) -> String {
    let mark = match step.status {
        Status::Pending => "[ ]",
        Status::InProgress => "[~]",
        Status::Completed => "[x]",
    };
    format!("{mark} {}", step.step.trim())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn plan(id: &str, plan: Value) -> Event {
        Event::Assistant {
            text: String::new(),
            calls: vec![Call {
                id: id.into(),
                name: TOOL.into(),
                arguments: json!({ "plan": plan }),
            }],
            usage: Default::default(),
            compacted: false,
            paused: false,
            native: Value::Null,
        }
    }

    fn condensed() -> Event {
        // What a condensed reply keeps of the conversation before it.
        let native = rig_core::completion::Message::assistant("Condensed.");
        let native = serde_json::to_value(native).unwrap();
        Event::Assistant {
            text: String::new(),
            calls: Vec::new(),
            usage: Default::default(),
            compacted: true,
            paused: false,
            native,
        }
    }

    #[test]
    fn the_plan_is_the_last_one_set_and_lasts_past_condensing() {
        let first = json!([{"step": "Read", "status": "in_progress"}, {"step": "Fix", "status": "pending"}]);
        let second = json!([{"step": "Read", "status": "completed"}, {"step": "Fix", "status": "in_progress"}]);
        let wrong =
            json!([{"step": "A", "status": "in_progress"}, {"step": "B", "status": "in_progress"}]);
        let events = vec![
            Event::user("go"),
            plan("p1", first),
            plan("p2", second),
            plan("p3", wrong.clone()),
        ];
        let now = current(&events).unwrap();
        assert_eq!(now[1].status, Status::InProgress, "not the one refused");
        assert_eq!(
            note(&events, crate::event::current(&events)),
            None,
            "the model still sees it"
        );

        let mut events = events;
        events.push(condensed());
        let told = note(&events, crate::event::current(&events)).unwrap();
        assert!(told.contains("[x] Read\n[~] Fix"), "{told}");

        let refused = Call {
            id: "p3".into(),
            name: TOOL.into(),
            arguments: json!({ "plan": wrong }),
        };
        let why = update(&refused).unwrap_err().to_string();
        assert_eq!(why, "only one step may be in progress");

        let done = json!([{"step": "Read", "status": "completed"}, {"step": "Fix", "status": "completed"}]);
        events.push(plan("p4", done));
        events.push(condensed());
        assert_eq!(
            note(&events, crate::event::current(&events)),
            None,
            "nothing left to do"
        );
    }
}
