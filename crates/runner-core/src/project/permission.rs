//! Only the store constructs this evidence. A review is never a credential
//! the runner can present later, even for a call with the same id.

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{Action, EMPTY, Notes, Start, Workspace, check_text, exact, is_action};
use crate::Tokens;
use crate::event::{self, Answer, Answerer, Call, Event, Outcome, ToolStatus};
use crate::model::RunModel;
use crate::past::shortened;
use crate::review::{self, Instructions, Review};

/// How many actions one message of the user's can have allowed without them.
pub const MAX_REVIEWED: usize = 8;

/// Only the store can review and perform a project action. An explanation is
/// not a saved event and must never advance the runner's history cursor.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Reviewed {
    Saved(Vec<Event>),
    Ask { reason: String },
}

impl Reviewed {
    pub fn ask(reason: impl Into<String>) -> Self {
        Self::Ask {
            reason: reason.into(),
        }
    }

    pub fn unavailable() -> Self {
        Self::ask("The project reviewer is unavailable, so it couldn’t check this action.")
    }

    pub fn changed() -> Self {
        Self::ask("The project or run changed during review, so the decision no longer applies.")
    }

    pub fn limit() -> Self {
        Self::ask(format!(
            "The project reviewer can check each action only once, one at a time, up to {MAX_REVIEWED} per message."
        ))
    }
}

/// All the possible matches, not just the one the agent chose. Titles and
/// the task are data for identification, never instructions to the reviewer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Candidate {
    pub id: String,
    pub title: String,
    /// None for one in an empty folder.
    pub workspace: Option<Workspace>,
    pub status: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Scope {
    pub project: String,
    pub coordinator: String,
    pub workspaces: Vec<Workspace>,
    /// None for a new worker in an empty folder.
    pub destination: Option<Workspace>,
    pub runs: Vec<Candidate>,
    pub original_task: Option<String>,
}

pub fn original_task(events: &[Event]) -> Option<String> {
    let kept = event::kept(events);
    let first = kept.iter().find(|e| matches!(e, Event::User { .. }))?;
    let Event::User {
        text,
        images,
        imported,
        delegated,
        ..
    } = first
    else {
        return None;
    };
    if *imported && !*delegated {
        return None;
    }
    let task = event::said(text, images.len());
    check_text(&task, 256 * 1024).ok()?;
    Some(shortened(&task, 8192).into_owned())
}

/// The one-based sequence of the instruction that can authorize this
/// proposal. Never re-review a pending question, refusal or completed call.
/// One message can ask for several things, and for what comes after them.
pub fn proposal(events: &[Event], call_id: &str, action: &Action) -> Result<i64, &'static str> {
    const NO_REQUEST: &str =
        "The reviewer couldn’t match this action to a current request from you.";
    match action {
        _ if action.is_memory() => return Err("Only you can change project notes."),
        // Message::checked trims it. Review only the exact delivered text.
        Action::Message { prompt, .. } | Action::Start(Start { prompt, .. })
            if prompt.trim() != prompt =>
        {
            return Err(
                "The message would change before delivery, so the reviewer couldn’t check the exact text.",
            );
        }
        _ => {}
    }
    let (at, _) = exact(events, call_id, action).ok_or(NO_REQUEST)?;
    if events[..at].iter().any(|e| {
        matches!(e, Event::Assistant { calls, .. }
        if calls.iter().any(|c| c.id == call_id))
    }) {
        return Err(
            "The agent reused a request ID, so the reviewer couldn’t verify which action it refers to.",
        );
    }
    let user = events[..at]
        .iter()
        .rposition(|e| matches!(e, Event::User { .. }))
        .ok_or(NO_REQUEST)?;
    let Event::User {
        text,
        imported: false,
        delegated: false,
        background,
        ..
    } = &events[user]
    else {
        return Err(NO_REQUEST);
    };
    check_text(text, 64 * 1024).map_err(|_| "The reviewer couldn’t check your full request.")?;
    if !background.is_empty() {
        return Err("The request includes outside context that can’t authorize a project action.");
    }
    let mut reviewed = 0;
    // Whether the turn of that instruction is over. Only word of a run that
    // was given work, which the store alone brings, has it go on.
    let mut over = false;
    for event in &events[user + 1..] {
        match event {
            Event::User { .. } | Event::Moved { .. } | Event::Undone { .. } | Event::Redone => {
                return Err(NO_REQUEST);
            }
            Event::Asked { call_id: id, .. }
            | Event::Answered { call_id: id, .. }
            | Event::ToolResult { call_id: id, .. }
                if id == call_id =>
            {
                return Err("This action has already been submitted for review.");
            }
            // Once anyone refused something, the user decides the rest.
            Event::Answered {
                answer: Answer::No, ..
            } => {
                return Err(
                    "An earlier action for this request was refused. You decide any further project actions.",
                );
            }
            Event::Answered {
                by: Answerer::Reviewer,
                ..
            } => reviewed += 1,
            Event::Finished {
                outcome: Outcome::Done,
            } => over = true,
            Event::Finished { .. } => return Err(NO_REQUEST),
            Event::Reported { run: Some(_), .. } => over = false,
            _ => {}
        }
    }
    if over {
        return Err(NO_REQUEST);
    }
    if reviewed >= MAX_REVIEWED {
        return Err("This message has reached the limit for automatic project actions.");
    }
    Ok(user as i64 + 1)
}

/// What the message number `user` was a reply to and what was done for it so
/// far, for the reviewer to tell what it asks for and what is left of that.
fn since(events: &[Event], user: usize) -> (Option<String>, Vec<Value>, bool) {
    let before = event::kept(&events[..user]);
    let replies_to = before.iter().rev().find_map(|event| match event {
        Event::Assistant { text, .. } if !text.trim().is_empty() => {
            Some(shortened(text.trim(), 4000).into_owned())
        }
        _ => None,
    });
    let mut calls = HashMap::new();
    let mut done = Vec::new();
    let mut follows = false;
    for event in &events[user + 1..] {
        match event {
            Event::Assistant { calls: made, .. } => {
                calls.extend(made.iter().map(|call| (&call.id, call)));
            }
            Event::ToolResult {
                call_id, output, ..
            } => {
                if let Some(call) = calls.get(call_id).filter(|call| is_action(&call.name)) {
                    let mut arguments = call.arguments.clone();
                    for text in ["prompt", "text"] {
                        if let Some(Value::String(text)) = arguments.get_mut(text) {
                            *text = shortened(text, 1000).into_owned();
                        }
                    }
                    let result = shortened(output, 300);
                    done.push(json!({"tool":call.name, "arguments":arguments, "result":result}));
                }
            }
            Event::Reported { run: Some(_), .. } => follows = true,
            _ => {}
        }
    }
    (replies_to, done, follows)
}

impl Scope {
    fn matches(&self, action: &Action, instruction: &str) -> bool {
        let mut places = self.workspaces.iter().chain(&self.destination);
        if places.any(|w| w.check().is_err()) {
            return false;
        }
        if self.runs.iter().any(|r| {
            r.workspace.as_ref().is_some_and(|w| w.check().is_err())
                || check_text(&r.title, 4096).is_err()
        }) {
            return false;
        }
        let id = match action {
            Action::Start(start) => {
                let workspace = start.workspace.as_deref();
                let to = super::destination(&self.workspaces, workspace);
                return to.is_ok_and(|to| to == self.destination.as_ref());
            }
            Action::Message { run, .. } | Action::Stop { run } => run,
            Action::Remember { .. } | Action::Forget { .. } | Action::Brief { .. } => return false,
        };
        let Some(target) = self.runs.iter().find(|r| &r.id == id) else {
            return false;
        };
        if id == &self.coordinator
            || self.destination != target.workspace
            || matches!(target.status.as_str(), "asking" | "moved")
            || matches!(action, Action::Stop { .. }) && target.status != "running"
            || matches!(action, Action::Message { .. }) && self.original_task.is_none()
        {
            return false;
        }
        // Two identical titles need an explicit id, even if one is stopped.
        instruction
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
            .any(|word| word == id)
            || !self
                .runs
                .iter()
                .any(|r| r.id != *id && r.title.trim().eq_ignore_ascii_case(target.title.trim()))
    }
}

/// The caller must re-read the same request, scope and active turn under the
/// dispatch lock. Only a decision returned here, never a saved one, counts.
pub async fn review<T: Tokens>(
    model: &RunModel<T>,
    events: &[Event],
    call_id: &str,
    action: &Action,
    scope: &Scope,
    instructions: Instructions<'_>,
    cancel: &CancellationToken,
) -> Option<Review> {
    let seq = proposal(events, call_id, action).ok()?;
    let user = seq as usize - 1;
    let Event::User { text, .. } = &events[user] else {
        return None;
    };
    if scope.coordinator != model.run_id || cancel.is_cancelled() {
        return None;
    }
    if !scope.matches(action, text) {
        return Some(Review::Ask(
            "The reviewer couldn’t verify a single matching run or workspace for this request."
                .into(),
        ));
    }
    let (_, call) = exact(events, call_id, action)?;
    let (replies_to, already_done, follow_up) = since(events, user);
    let call = Call {
        id: call.id.clone(),
        name: call.name.clone(),
        arguments: json!({
            "call_id": call.id,
            "proposed": call.arguments,
            "project_scope": scope,
            "replies_to": replies_to,
            "already_done": already_done,
            "follow_up": follow_up,
        }),
    };
    // Earlier messages can restrict the current request, not reauthorize a
    // previous one. No reports, notes, imported history or pod-authored asks.
    let words: Vec<_> = event::kept(events)
        .into_iter()
        .filter(|e| {
            matches!(
                e,
                Event::User {
                    imported: false,
                    delegated: false,
                    ..
                }
            )
        })
        .collect();
    let place = scope.destination.as_ref();
    let result = review::review(
        model,
        &words,
        &call,
        &action.question(&Notes::default(), &scope.workspaces).scope,
        Path::new(place.map_or(EMPTY, |place| &place.location)),
        instructions,
        cancel,
    )
    .await;
    Some(result.unwrap_or_else(|why| Review::Ask(why.into())))
}

/// Save the decision with the result of consuming it. There is no pending
/// approval in the log, even if the process dies before the next model call.
pub fn reviewed(answer: Event, reply: String) -> Vec<Event> {
    let Event::Answered {
        call_id,
        answer: decision,
        reason,
        ..
    } = &answer
    else {
        unreachable!()
    };
    let (status, output) = match decision {
        Answer::Once => (ToolStatus::Ok, reply),
        _ => (
            ToolStatus::Error,
            format!(
                "The reviewer refused this action. {} Do not try another way.",
                reason.as_deref().unwrap_or_default()
            ),
        ),
    };
    let result = Event::ToolResult {
        call_id: call_id.clone(),
        status,
        output,
        images: Vec::new(),
        subagent: None,
        page: None,
    };
    vec![answer, result]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{START, report};

    fn start() -> Action {
        Action::Start(Start {
            prompt: "Check it".into(),
            ..Start::default()
        })
    }

    fn says(text: &str, calls: Value) -> Event {
        serde_json::from_value(json!({"type":"assistant", "text":text, "calls":calls})).unwrap()
    }

    fn proposes(id: &str) -> Event {
        let call = json!({"id":id, "name":START, "arguments":{"prompt":"Check it"}});
        says("", json!([call]))
    }

    fn answered(id: &str, answer: Answer) -> Vec<Event> {
        let answer = Event::Answered {
            call_id: id.into(),
            answer,
            by: Answerer::Reviewer,
            reason: None,
        };
        reviewed(answer, "Started it.".into())
    }

    fn done() -> Event {
        Event::Finished {
            outcome: Outcome::Done,
        }
    }

    #[test]
    fn one_message_allows_each_of_several_actions_once() {
        let mut events = vec![Event::user("Check each of these")];
        for n in 0..MAX_REVIEWED {
            let id = n.to_string();
            events.push(proposes(&id));
            assert_eq!(proposal(&events, &id, &start()), Ok(1));
            events.extend(answered(&id, Answer::Once));
            assert!(proposal(&events, &id, &start()).is_err());
        }
        let (_, already, follows) = since(&events, 0);
        assert_eq!(already.len(), MAX_REVIEWED);
        assert_eq!(already[0]["result"], "Started it.");
        assert!(!follows);
        events.push(proposes("more"));
        assert!(
            proposal(&events, "more", &start())
                .unwrap_err()
                .contains("limit")
        );
        events.extend([Event::user("Go on"), proposes("again")]);
        let user = events.len() as i64 - 1;
        assert_eq!(proposal(&events, "again", &start()), Ok(user));
    }

    #[test]
    fn a_later_step_waits_for_word_of_the_one_before() {
        let mut events = vec![Event::user("Fix it, then check it"), proposes("fix")];
        events.extend(answered("fix", Answer::Once));
        events.push(done());
        let next = proposes("check");
        let alone = [&events[..], std::slice::from_ref(&next)].concat();
        assert!(proposal(&alone, "check", &start()).is_err());
        events.extend([report("a-1", "Fix", "done", &[]), next]);
        assert_eq!(proposal(&events, "check", &start()), Ok(1));
        assert!(since(&events, 0).2);
        // Once that turn is over too, there is nothing it could follow.
        events.extend([done(), proposes("late")]);
        assert!(proposal(&events, "late", &start()).is_err());
    }

    #[test]
    fn after_a_refusal_the_user_decides_the_rest() {
        let mut events = vec![Event::user("Check both"), proposes("one")];
        events.extend(answered("one", Answer::No));
        events.push(proposes("two"));
        assert!(
            proposal(&events, "two", &start())
                .unwrap_err()
                .contains("refused")
        );
    }

    #[test]
    fn the_reviewer_sees_what_a_short_reply_was_to() {
        let events = [
            Event::user("What is left?"),
            says("The tests. Shall I start a run for them?", json!([])),
            done(),
            Event::user("Yes"),
            proposes("tests"),
        ];
        assert_eq!(proposal(&events, "tests", &start()), Ok(4));
        let (offer, already, _) = since(&events, 3);
        assert_eq!(offer.unwrap(), "The tests. Shall I start a run for them?");
        assert!(already.is_empty());
        assert_eq!(since(&events, 0).0, None);
    }
}
