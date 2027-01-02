//! What a run does now, or did or said last, in one line for the list of them.

use std::collections::HashMap;

use markdown::mdast::Node;
use runner_core::event::{Call, Event, Outcome, ToolStatus, said};
use runner_core::tools::visible;
use runner_core::words::{self, Line, State, quoted};

use crate::rows::options;

/// How many letters of it there are at most.
const LONGEST: usize = 200;
/// How much of a reply is read for its first words.
const READ: usize = 2_000;

/// Works that out from a run's events, but for those of its subagents, taken
/// in one by one, the last first.
#[derive(Default)]
pub struct Gist {
    at_work: bool,
    /// The calls that are over, and how each went.
    over: HashMap<String, ToolStatus>,
    /// Those the user or the reviewer said something about.
    answered: Vec<String>,
    /// The one the user is asked about.
    asked: Option<String>,
    /// How many undos were taken back.
    redone: usize,
}

impl Gist {
    /// For a run that works or asks, or does neither.
    pub fn new(at_work: bool) -> Self {
        Self {
            at_work,
            ..Self::default()
        }
    }

    /// Take in the event before the last one. Returns what the run is at once
    /// that is clear, after which there is no need for more.
    pub fn take(&mut self, event: &Event) -> Option<String> {
        let gist = match event {
            Event::User { text, images, .. } => {
                Some(format!("You: {}", visible(&said(text, images.len()))))
            }
            Event::Assistant { text, calls, .. } if calls.is_empty() => Some(plain(text)),
            Event::Assistant { calls, .. } => {
                let asked = calls
                    .iter()
                    .find(|call| self.asked.as_ref() == Some(&call.id));
                let open = calls.iter().find(|call| !self.over.contains_key(&call.id));
                let call = asked.or(open).or(calls.last());
                call.map(|call| self.told(call))
            }
            Event::ToolResult {
                call_id, status, ..
            } => {
                self.over.insert(call_id.clone(), *status);
                None
            }
            Event::Asked { call_id, .. } => {
                self.asked = Some(call_id.clone()).filter(|id| !self.answered.contains(id));
                None
            }
            Event::Answered { call_id, .. } => {
                self.answered.push(call_id.clone());
                None
            }
            Event::Browsed { step } => Some(line(&Line::browsed(step), State::Done)),
            Event::PlanLimit { resets_at } => self.at_work.then(|| words::plan_limit(*resets_at)),
            Event::CommandOutput {
                session, command, ..
            } => Some(line(&Line::output(*session, command), State::Done)),
            Event::CommandEnded {
                command,
                status,
                how,
                text,
            } => {
                let (ended, status, _) = Line::ended(command, *status, how, text);
                Some(line(&ended, State::of(ended.kind, status)))
            }
            Event::Finished { outcome } => match outcome {
                Outcome::Failed { .. } | Outcome::Limit => Some(words::over(outcome)),
                Outcome::Done | Outcome::Stopped => None,
            },
            Event::Undone { .. } if self.redone > 0 => {
                self.redone -= 1;
                None
            }
            Event::Undone { .. } => Some("You undid your last message".into()),
            Event::Redone => {
                self.redone += 1;
                None
            }
            Event::Reported {
                text,
                run: Some(run),
                ..
            } => Some(line(&Line::reported(run, text).0, State::Done)),
            Event::Subagent { .. } | Event::Reported { .. } | Event::Moved { .. } => None,
        };
        let gist = quoted(&gist?);
        (!gist.is_empty()).then(|| shortened(gist))
    }

    fn told(&self, call: &Call) -> String {
        let about = Line::of(call);
        let state = match self.over.get(&call.id) {
            Some(status) => State::of(about.kind, *status),
            None if self.asked.as_ref() == Some(&call.id) => {
                return format!("Wants to {} {}", about.verbs.2, about.briefly().1);
            }
            None if self.at_work => State::Now,
            None => State::Interrupted,
        };
        line(&about, state)
    }
}

fn line(about: &Line, state: State) -> String {
    let (verb, note) = about.told(state);
    let subject = about.briefly().1;
    format!("{verb} {subject} {}", note.unwrap_or_default())
}

fn shortened(text: String) -> String {
    match text.char_indices().nth(LONGEST) {
        Some((end, _)) => format!("{}…", text[..end].trim_end()),
        None => text,
    }
}

/// The words of `text`, which is markdown, without the code it shows.
fn plain(text: &str) -> String {
    let start = &text[..text.floor_char_boundary(READ)];
    let mut words = String::new();
    // It fails only for constructs that are off.
    if let Ok(read) = markdown::to_mdast(start, &options().parse) {
        gather(&read, &mut words);
    }
    visible(&words)
}

fn gather(node: &Node, words: &mut String) {
    match node {
        Node::Text(text) => words.push_str(&text.value),
        Node::InlineCode(code) => words.push_str(&code.value),
        Node::Html(html) => words.push_str(&html.value),
        Node::Break(_) => words.push(' '),
        _ => {
            let children = node.children().into_iter().flatten();
            children.for_each(|child| gather(child, words));
        }
    }
    let ends = matches!(
        node,
        Node::Paragraph(_) | Node::Heading(_) | Node::TableCell(_)
    );
    if ends {
        words.push(' ');
    }
}

#[cfg(test)]
mod tests {
    use runner_core::event::{Answer, Answerer};
    use serde_json::{Value, json};

    use super::*;

    fn call(id: &str, name: &str, arguments: Value) -> Call {
        Call {
            id: id.into(),
            name: name.into(),
            arguments,
        }
    }

    fn shell(id: &str, command: &str) -> Call {
        call(id, "shell", json!({ "command": command }))
    }

    fn reply(text: &str, calls: Vec<Call>) -> Event {
        Event::Assistant {
            text: text.into(),
            calls,
            usage: Default::default(),
            compacted: false,
            paused: false,
            native: Value::Null,
        }
    }

    fn result(id: &str, status: ToolStatus) -> Event {
        Event::ToolResult {
            call_id: id.into(),
            status,
            output: String::new(),
            images: Vec::new(),
            subagent: None,
            page: None,
        }
    }

    fn asked(id: &str) -> Event {
        Event::Asked {
            call_id: id.into(),
            tool: "shell".into(),
            scope: String::new(),
            reason: String::new(),
            reviewer: None,
            secrets: Vec::new(),
        }
    }

    fn gist(at_work: bool, events: &[Event]) -> String {
        let mut gist = Gist::new(at_work);
        let mut last_first = events.iter().rev();
        last_first
            .find_map(|event| gist.take(event))
            .unwrap_or_default()
    }

    #[test]
    fn a_run_at_work_says_what_it_does() {
        let mut events = vec![Event::user("Fix the parser\nplease")];
        assert_eq!(gist(true, &events), "You: Fix the parser please");
        let read = call("b", "read_file", json!({"path": "src/deep/lib.rs"}));
        events.push(reply(
            "Let me look.",
            vec![shell("a", "cargo test"), read, shell("c", "ls")],
        ));
        assert_eq!(gist(true, &events), "Running cargo test");
        assert_eq!(gist(false, &events), "Ran cargo test interrupted");
        events.push(result("a", ToolStatus::Error));
        assert_eq!(gist(true, &events), "Reading lib.rs");
        events.push(result("b", ToolStatus::Ok));
        events.push(result("c", ToolStatus::Error));
        // The model thinks about it.
        assert_eq!(gist(true, &events), "Ran ls failed");
    }

    #[test]
    fn a_monitor_update_names_the_command_without_quoting_its_output() {
        let update = Event::CommandOutput {
            session: 42,
            command: "watch".into(),
            output: "Something changed".into(),
        };
        assert_eq!(gist(true, &[update]), "Output from watch");
    }

    #[test]
    fn a_question_says_what_it_is_about() {
        let mut events = vec![
            reply("", vec![shell("a", "ls"), shell("b", "make deploy")]),
            asked("b"),
        ];
        // The other goes on meanwhile.
        assert_eq!(gist(true, &events), "Wants to run make deploy");
        events.insert(1, result("a", ToolStatus::Ok));
        assert_eq!(gist(true, &events), "Wants to run make deploy");
        events.push(Event::Answered {
            call_id: "b".into(),
            answer: Answer::Once,
            by: Answerer::User,
            reason: None,
        });
        assert_eq!(gist(true, &events), "Running make deploy");
    }

    #[test]
    fn a_run_at_rest_says_what_it_said_last() {
        let text = "## Done\n\nThe *parser* in `lib.rs` [works](https://example.test).\n\n\
                    ```rust\nfn main() {}\n```\n\n- one\n- two\n\n| a | b |\n| - | - |\n| 1 | 2 |";
        let mut events = vec![
            Event::user("Go"),
            reply(text, vec![]),
            Event::Finished {
                outcome: Outcome::Done,
            },
        ];
        let said = "Done The parser in lib.rs works. one two a b 1 2";
        assert_eq!(gist(false, &events), said);
        let undone = Event::Undone {
            from: 1,
            files: Vec::new(),
            tree: None,
        };
        events.push(undone);
        assert_eq!(gist(false, &events), "You undid your last message");
        events.push(Event::Redone);
        assert_eq!(gist(false, &events), said);

        let failed = Outcome::Failed {
            error: "no route to the model".into(),
        };
        events.push(Event::Finished { outcome: failed });
        assert_eq!(gist(false, &events), "No route to the model");
        // Neither too long, nor with anything in it that hides or reorders.
        let long = gist(false, &[reply(&"é\u{202e}".repeat(3_000), vec![])]);
        assert!(long.starts_with("é\\u{202e}é"), "{long}");
        assert_eq!(long.chars().count(), LONGEST + 1);
        assert_eq!(gist(false, &[]), "");
    }
}
