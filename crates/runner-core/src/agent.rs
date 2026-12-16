//! The loop.
//!
//! Each pass looks at what is saved and takes the first step that applies, so
//! a run continues the same way whether the last step was a moment ago or
//! before a crash.

use anyhow::Result;
use rig_core::completion::CompletionRequest;
use tokio_util::sync::CancellationToken;

use crate::chatgpt::{ChatGpt, Reply};
use crate::event::{self, Call, Event, Outcome, Permission, ToolStatus};
use crate::mode::Mode;
use crate::tools::{self, Question, Reach, Tools};
use crate::{Store, Tokens, review, sandbox};

/// Model calls one turn may make before it stops and asks the user.
const MAX_CALLS: usize = 200;

pub struct Agent<S, T> {
    pub store: S,
    pub model: ChatGpt<T>,
    pub tools: Tools,
}

/// Whether a call that needs permission may run.
enum Allowed {
    Yes,
    No(ToolStatus, String),
    /// The run waits for the user. True if they already answered or wrote.
    Waiting(bool),
}

#[derive(Debug, PartialEq)]
enum Step {
    Run(Vec<Call>),
    Ask,
    Finish(Outcome),
}

/// What to do next, from the saved events alone.
fn next(events: &[Event]) -> Step {
    let calls = event::unanswered(events);
    if !calls.is_empty() {
        return Step::Run(calls);
    }
    match events.last() {
        // A question or its answer comes last only beside an open call, above,
        // or when the user answers again after the call is over.
        Some(
            Event::User { .. }
            | Event::ToolResult { .. }
            | Event::Asked { .. }
            | Event::Answered { .. },
        ) => {
            let asked = events
                .iter()
                .rev()
                .take_while(|event| !matches!(event, Event::User { .. }))
                .filter(|event| matches!(event, Event::Assistant { .. }))
                .count();
            if asked < MAX_CALLS {
                Step::Ask
            } else {
                Step::Finish(Outcome::Limit)
            }
        }
        Some(Event::Assistant { .. } | Event::Finished { .. }) | None => {
            Step::Finish(Outcome::Done)
        }
    }
}

impl<S: Store, T: Tokens> Agent<S, T> {
    /// Work until the turn ends or the user has to allow something. An error
    /// here means the run could not be saved; every other failure is saved as
    /// the turn's outcome.
    pub async fn run(&self, cancel: &CancellationToken) -> Result<()> {
        let mut events = self.store.load().await?;

        // Calls left open by a crash may have run in part. Running them again
        // could repeat their effects, so let the model look and decide.
        let open = if event::stopped_to_ask(&events) {
            Vec::new()
        } else {
            event::unanswered(&events)
        };
        let cut_off: Vec<Event> = open
            .into_iter()
            .map(|call| Event::ToolResult {
                call_id: call.id,
                status: ToolStatus::Interrupted,
                output: "The runner stopped before this finished. It may have run in part; check before repeating it.".into(),
            })
            .collect();
        self.save(&mut events, cut_off).await?;

        loop {
            events.extend(self.store.take_inputs().await?);
            let step = match next(&events) {
                // Even when stopping, so that each call gets a result saying so.
                Step::Run(calls) => Step::Run(calls),
                _ if cancel.is_cancelled() => Step::Finish(Outcome::Stopped),
                step => step,
            };
            match step {
                Step::Run(calls) => {
                    if !self.act(&mut events, calls, cancel).await? {
                        return Ok(());
                    }
                }
                Step::Ask => match self.ask(&events, cancel).await {
                    Ok(new) => self.save(&mut events, new).await?,
                    Err(error) => {
                        let error = format!("{error:#}");
                        self.store.finish(Outcome::Failed { error }).await?;
                        return Ok(());
                    }
                },
                Step::Finish(outcome) => {
                    let more = self.store.finish(outcome).await?;
                    if more.is_empty() {
                        return Ok(());
                    }
                    events.extend(more);
                }
            }
        }
    }

    /// Run `calls` in order, up to one the user has to allow first. Returns
    /// false if the run now waits for them.
    async fn act(
        &self,
        events: &mut Vec<Event>,
        calls: Vec<Call>,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        for call in calls {
            let mode = self.store.mode().await?;
            let question = self
                .tools
                .question(&call)
                .filter(|_| !cancel.is_cancelled());
            let (status, output) = match question {
                None if mode == Mode::Plan => self.tools.run(&call, Reach::ReadOnly, cancel).await,
                None => self.tools.run(&call, Reach::Sandbox, cancel).await,
                // Not even the user's permission takes a call beyond plan mode.
                Some(_) if mode == Mode::Plan => (ToolStatus::Error, tools::PLAN_MODE.into()),
                Some(question) => {
                    match self.allowed(events, &call, question, mode, cancel).await? {
                        Allowed::Yes => self.tools.run(&call, Reach::Full, cancel).await,
                        Allowed::No(status, why) => (status, why),
                        Allowed::Waiting(answered) => return Ok(answered),
                    }
                }
            };
            let result = Event::ToolResult {
                call_id: call.id,
                status,
                output,
            };
            self.save(events, vec![result]).await?;
        }
        Ok(true)
    }

    /// Whether `call` may do what `question` asks, from what is saved or, in
    /// auto mode, from the reviewer. If neither can say, the user is asked.
    async fn allowed(
        &self,
        events: &mut Vec<Event>,
        call: &Call,
        question: Question,
        mode: Mode,
        cancel: &CancellationToken,
    ) -> Result<Allowed> {
        let mut permission = event::permission(events, call, question.always());
        if permission == Permission::Unasked
            && mode == Mode::Auto
            && !review::refused_too_often(events)
        {
            let workspace = &self.tools.workspace;
            let project = tokio::fs::read_to_string(workspace.join("AGENTS.md")).await;
            let review = loop {
                let project = project.as_deref().ok();
                let review = review::review(
                    &self.model,
                    events,
                    call,
                    &question.scope,
                    workspace,
                    project,
                    cancel,
                );
                let review = review.await;
                // What the user wrote meanwhile may change the answer.
                let more = self.store.take_inputs().await?;
                let wrote = more.iter().any(|event| matches!(event, Event::User { .. }));
                events.extend(more);
                if !wrote {
                    break review;
                }
            };
            // A review takes a while, and the user may have left auto mode.
            match (self.store.mode().await?, review) {
                (_, Ok(None)) => {
                    let stopped = "The user stopped the run before this started.";
                    return Ok(Allowed::No(ToolStatus::Interrupted, stopped.into()));
                }
                (Mode::Plan, _) => {
                    return Ok(Allowed::No(ToolStatus::Error, tools::PLAN_MODE.into()));
                }
                (Mode::Auto, Ok(Some(answered))) => {
                    self.save(events, vec![answered]).await?;
                    permission = event::permission(events, call, question.always());
                }
                // The user decides instead.
                (Mode::Ask, _) | (Mode::Auto, Err(_)) => {}
            }
        }
        Ok(match permission {
            Permission::Granted => Allowed::Yes,
            Permission::Refused(why) => Allowed::No(ToolStatus::Error, why),
            Permission::Waiting | Permission::Unasked => {
                let question = (permission == Permission::Unasked).then(|| Event::Asked {
                    call_id: call.id.clone(),
                    tool: call.name.clone(),
                    scope: question.scope,
                    reason: question.reason,
                });
                let more = self.store.wait(question.clone()).await?;
                let answered = !more.is_empty();
                events.extend(question);
                events.extend(more);
                Allowed::Waiting(answered)
            }
        })
    }

    async fn save(&self, events: &mut Vec<Event>, new: Vec<Event>) -> Result<()> {
        if !new.is_empty() {
            self.store.append(&new).await?;
            events.extend(new);
        }
        Ok(())
    }

    /// The model's next turn, as events to save.
    async fn ask(&self, events: &[Event], cancel: &CancellationToken) -> Result<Vec<Event>> {
        let mut history = event::messages(events);
        let last = history.pop().expect("a step that asks follows a message");
        let mode = self.store.mode().await?;
        // Servers still starting have until their time limit.
        tokio::select! {
            () = cancel.cancelled() => {}
            () = self.tools.mcp.ready() => {}
        }
        let request = CompletionRequest::new(last)
            .messages(history)
            .preamble(self.instructions(mode).await)
            .tools(self.tools.definitions(events));
        let reply = self
            .model
            .ask(request, cancel, |live| self.store.live(live))
            .await?;
        Ok(match reply {
            // Keep what the user already read of a reply they stopped.
            Reply::Stopped(text) if text.is_empty() => Vec::new(),
            Reply::Stopped(text) => vec![Event::Assistant {
                text,
                calls: Vec::new(),
                usage: Default::default(),
                compacted: false,
                native: Default::default(),
            }],
            Reply::Whole { turn, cut_off } => {
                let mut new = vec![turn];
                new.extend(cut_off.into_iter().map(|call_id| Event::ToolResult {
                    call_id,
                    status: ToolStatus::Error,
                    output: "The reply was cut off before this call was complete, so it did not run.".into(),
                }));
                new
            }
        })
    }

    async fn instructions(&self, mode: Mode) -> String {
        let mut text = format!(
            "You are Grateful, an agent that does software work by using tools on a real machine.\n\
             \n\
             - Work in {workspace} unless the user points elsewhere. The system is {os}.\n\
             - Read the relevant code before changing it, and follow the conventions you find.\n\
             - Edit files with apply_patch rather than shell redirection.\n\
             - Check your work by running the project's own tests or build when there are any.\n\
             - Do what was asked and no more. Ask before anything destructive or hard to undo.\n\
             - Finish with a short plain summary: what changed, what you checked, and anything that failed.",
            workspace = self.tools.workspace.display(),
            os = std::env::consts::OS,
        );
        if self.tools.sandbox.is_some() && mode != Mode::Plan {
            text.push_str(if sandbox::ENFORCED {
                "\n\n\
                 Commands run in a sandbox. They can read files, change files in the workspace \
                 except in .git, and use temporary folders. They cannot reach the network, only \
                 servers on this machine. When the task needs more, such as installing packages, \
                 committing, pushing, or calling a remote service, run that command with \
                 sandbox_permissions set to require_escalated and put a short question for the \
                 user in justification. Do that as soon as you know it is needed, or when a \
                 command fails because of the sandbox. Do not ask in a message first. Keep such a \
                 command to the part that needs it, and never look for a way around the sandbox or \
                 a refusal."
            } else {
                "\n\nThe user is asked to approve every command, so run few, each with a short \
                 question for the user in justification."
            });
        }
        text.push_str(mode.instructions());
        if let Some(servers) = self.tools.mcp.instructions() {
            text.push_str(&format!("\n\n{servers}"));
        }
        let path = self.tools.workspace.join("AGENTS.md");
        if let Ok(project) = tokio::fs::read_to_string(&path).await {
            text.push_str(&format!(
                "\n\nInstructions from {}:\n\n{project}",
                path.display()
            ));
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user() -> Event {
        Event::User { text: "hi".into() }
    }

    fn assistant(ids: &[&str]) -> Event {
        Event::Assistant {
            text: String::new(),
            calls: ids.iter().map(|id| call(id)).collect(),
            usage: Default::default(),
            compacted: false,
            native: Default::default(),
        }
    }

    fn call(id: &str) -> Call {
        Call {
            id: id.into(),
            name: "shell".into(),
            arguments: json!({}),
        }
    }

    fn result(id: &str) -> Event {
        Event::ToolResult {
            call_id: id.into(),
            status: ToolStatus::Ok,
            output: String::new(),
        }
    }

    #[test]
    fn the_next_step_follows_from_the_saved_events() {
        let finished = Event::Finished {
            outcome: Outcome::Done,
        };
        for (events, step) in [
            (vec![], Step::Finish(Outcome::Done)),
            (vec![user()], Step::Ask),
            (vec![user(), assistant(&[])], Step::Finish(Outcome::Done)),
            (
                vec![user(), assistant(&["a", "b"]), result("a")],
                Step::Run(vec![call("b")]),
            ),
            // A message sent while tools run waits for every result.
            (
                vec![user(), assistant(&["a"]), user()],
                Step::Run(vec![call("a")]),
            ),
            (vec![user(), assistant(&["a"]), result("a")], Step::Ask),
            (vec![user(), assistant(&[]), finished, user()], Step::Ask),
        ] {
            assert_eq!(next(&events), step, "{events:?}");
        }
    }

    #[test]
    fn a_turn_stops_at_its_limit_and_a_new_message_allows_more() {
        let mut events = vec![user()];
        for _ in 0..MAX_CALLS {
            events.extend([assistant(&["a"]), result("a")]);
        }
        assert_eq!(next(&events), Step::Finish(Outcome::Limit));
        events.push(user());
        assert_eq!(next(&events), Step::Ask);
    }
}
