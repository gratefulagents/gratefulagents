//! The loop.
//!
//! Each pass looks at what is saved and takes the first step that applies, so
//! a run continues the same way whether the last step was a moment ago or
//! before a crash.

use std::path::PathBuf;

use anyhow::Result;
use rig_core::completion::CompletionRequest;
use tokio_util::sync::CancellationToken;

use crate::chatgpt::{ChatGpt, Reply};
use crate::event::{self, Call, Event, Outcome, ToolStatus};
use crate::{Store, Tokens, tools};

/// Model calls one turn may make before it stops and asks the user.
const MAX_CALLS: usize = 200;

pub struct Agent<S, T> {
    pub store: S,
    pub model: ChatGpt<T>,
    /// The directory the agent works in.
    pub workspace: PathBuf,
    /// Where the full output of commands is kept.
    pub outputs: PathBuf,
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
        Some(Event::User { .. } | Event::ToolResult { .. }) => {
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
    /// Work until the turn ends. An error here means the run could not be
    /// saved; every other failure is saved as the turn's outcome.
    pub async fn run(&self, cancel: &CancellationToken) -> Result<()> {
        let mut events = self.store.load().await?;

        // Calls left open by a crash may have run in part. Running them again
        // could repeat their effects, so let the model look and decide.
        let cut_off: Vec<Event> = event::unanswered(&events)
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
            let step = if cancel.is_cancelled() {
                Step::Finish(Outcome::Stopped)
            } else {
                next(&events)
            };
            match step {
                Step::Run(calls) => {
                    for call in calls {
                        let (status, output) =
                            tools::run(&call, &self.workspace, &self.outputs, cancel).await;
                        let call_id = call.id;
                        let result = Event::ToolResult {
                            call_id,
                            status,
                            output,
                        };
                        self.save(&mut events, vec![result]).await?;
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
        let request = CompletionRequest::new(last)
            .messages(history)
            .preamble(self.instructions().await)
            .tools(tools::definitions());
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

    async fn instructions(&self) -> String {
        let mut text = format!(
            "You are Grateful, an agent that does software work by using tools on a real machine.\n\
             \n\
             - Work in {workspace} unless the user points elsewhere. The system is {os}.\n\
             - Read the relevant code before changing it, and follow the conventions you find.\n\
             - Edit files with apply_patch rather than shell redirection.\n\
             - Check your work by running the project's own tests or build when there are any.\n\
             - Do what was asked and no more. Ask before anything destructive or hard to undo.\n\
             - Finish with a short plain summary: what changed, what you checked, and anything that failed.",
            workspace = self.workspace.display(),
            os = std::env::consts::OS,
        );
        let path = self.workspace.join("AGENTS.md");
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
