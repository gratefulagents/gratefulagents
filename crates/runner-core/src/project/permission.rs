//! Only the store constructs this evidence. A review is never a credential
//! the runner can present later, even for a call with the same id.

use std::path::Path;

use serde::Serialize;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::{Action, Workspace, check_text, exact, is_action};
use crate::Tokens;
use crate::event::{self, Answer, Answerer, Call, Event, ToolStatus};
use crate::model::RunModel;
use crate::review::{self, Instructions, Review};

/// All the possible matches, not just the one the agent chose. Titles and
/// the task are data for identification, never instructions to the reviewer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Candidate {
    pub id: String,
    pub title: String,
    pub workspace: Workspace,
    pub status: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Scope {
    pub project: String,
    pub coordinator: String,
    pub workspaces: Vec<Workspace>,
    pub destination: Workspace,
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
    check_text(text, 8192).ok()?;
    images.is_empty().then(|| text.clone())
}

/// The one-based sequence of the instruction that can authorize this
/// proposal. Never re-review a pending question, refusal or completed call.
pub fn proposal(events: &[Event], call_id: &str, action: &Action) -> Option<i64> {
    match action {
        Action::Remember { .. } => return None,
        // Message::checked trims it. Review only the exact delivered text.
        Action::Message { prompt, .. } | Action::Start { prompt, .. }
            if prompt.trim() != prompt =>
        {
            return None;
        }
        _ => {}
    }
    let (at, _) = exact(events, call_id, action)?;
    if events[..at].iter().any(|e| {
        matches!(e, Event::Assistant { calls, .. }
        if calls.iter().any(|c| c.id == call_id))
    }) {
        return None;
    }
    let user = events[..at]
        .iter()
        .rposition(|e| matches!(e, Event::User { .. }))?;
    let Event::User {
        text,
        imported: false,
        delegated: false,
        images,
        background,
    } = &events[user]
    else {
        return None;
    };
    check_text(text, 64 * 1024).ok()?;
    if !images.is_empty() || !background.is_empty() {
        return None;
    }
    for (i, event) in events.iter().enumerate().skip(user + 1) {
        match event {
            Event::User { .. }
            | Event::Asked { .. }
            | Event::Answered { .. }
            | Event::Moved { .. }
            | Event::Finished { .. }
            | Event::Undone { .. }
            | Event::Redone => return None,
            Event::ToolResult { call_id: id, .. } if id == call_id => return None,
            Event::Assistant { calls, .. }
                if i < at && calls.iter().any(|c| is_action(&c.name)) =>
            {
                return None;
            }
            _ => {}
        }
    }
    Some(user as i64 + 1)
}

impl Scope {
    fn matches(&self, action: &Action, instruction: &str) -> bool {
        if self.workspaces.iter().any(|w| w.check().is_err()) || self.destination.check().is_err() {
            return false;
        }
        if self
            .runs
            .iter()
            .any(|r| r.workspace.check().is_err() || check_text(&r.title, 4096).is_err())
        {
            return false;
        }
        let id = match action {
            Action::Start { workspace, .. } => {
                return super::destination(&self.workspaces, workspace.as_deref()).is_ok_and(|w| {
                    w == &self.destination
                        || (workspace.is_none() && w.location == self.destination.location)
                });
            }
            Action::Message { run, .. } | Action::Stop { run } => run,
            Action::Remember { .. } => return false,
        };
        let Some(target) = self.runs.iter().find(|r| &r.id == id) else {
            return false;
        };
        if id == &self.coordinator
            || target.workspace != self.destination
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
) -> Option<Event> {
    let seq = proposal(events, call_id, action)?;
    let Event::User { text, .. } = &events[seq as usize - 1] else {
        return None;
    };
    if !scope.matches(action, text) || scope.coordinator != model.run_id || cancel.is_cancelled() {
        return None;
    }
    let (_, call) = exact(events, call_id, action)?;
    let call = Call {
        id: call.id.clone(),
        name: call.name.clone(),
        arguments: json!({"call_id":call.id, "proposed":call.arguments, "project_scope":scope}),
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
    let result = review::review(
        model,
        &words,
        &call,
        &action.question().scope,
        Path::new(&scope.destination.location),
        instructions,
        cancel,
    )
    .await
    .ok()?;
    match result {
        Review::Answered(
            event @ Event::Answered {
                answer: Answer::Once | Answer::No,
                by: Answerer::Reviewer,
                ..
            },
        ) => Some(event),
        _ => None,
    }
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
