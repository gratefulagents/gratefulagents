//! The subagents of a run, as its saved events tell: whether each waits for a
//! place, works or is over, what it does now, and for how long. Fed one event
//! at a time, as the transcript is, so nothing is read twice.

use std::collections::HashMap;

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex};
use gpui_kit::*;
use runner_core::event::{Call, Event, Outcome, ToolStatus};
use runner_core::subagents::{self as engine, TOOL};
use runner_core::tools::visible;

use crate::theme;
use crate::tool::Tool;

/// A strip of steps covers at least this many milliseconds, so the first
/// steps are not drawn as wide as the whole.
const SPAN: i64 = 12_000;

#[derive(Default)]
pub struct Subagents {
    /// Each conversation, in the order it was first asked for.
    all: Vec<Subagent>,
    /// Which conversation each call is a part of.
    of: HashMap<String, usize>,
    /// The run's turns so far: a message that comes while the agent is not
    /// at work starts one.
    turns: usize,
    busy: bool,
    /// The calls asked for so far, which keeps rows in that order.
    asked: usize,
}

/// One subagent: what it did for the call that started it, and for each that
/// had it go on.
#[derive(Clone)]
pub struct Subagent {
    pub parts: Vec<Part>,
    /// The turn its latest part was asked for in.
    turn: usize,
}

/// What a subagent did for one call. Once it is over it only rests, and can
/// work again under the same call, as when the user writes to it. How it
/// stands comes from what it saved itself: its call's result can come before
/// or after that.
#[derive(Clone)]
pub struct Part {
    pub call: String,
    pub name: SharedString,
    asked: usize,
    /// Whether it saved anything of its own yet.
    began: bool,
    /// How its latest work ended, if what it saved last says.
    finished: Option<Outcome>,
    /// When its latest work began and ended, in milliseconds since 1970.
    started: Option<i64>,
    ended: Option<i64>,
    /// The first line of what it said last, with no call after it.
    said: Option<SharedString>,
    /// What its call came to, the first line of it, and whether that came
    /// after the last it saved of its own.
    result: Option<(ToolStatus, SharedString)>,
    result_last: bool,
    steps: Vec<Step>,
    tokens: u64,
}

#[derive(Clone)]
struct Step {
    id: String,
    doing: (SharedString, SharedString, bool),
    started: Option<i64>,
    ended: Option<i64>,
    over: bool,
    failed: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    /// Asked for, but more than [`engine::AT_ONCE`] are at work.
    Waiting,
    Working,
    Done,
    Failed(SharedString),
    /// Over without a report: stopped, cut short or never begun, as it says.
    Ended(SharedString),
}

/// What a row says of where one stands.
pub struct Told {
    pub words: SharedString,
    /// What its step is done to, which is code.
    pub code: Option<SharedString>,
    pub failed: bool,
}

impl Told {
    /// All of it in words, as it is read aloud.
    pub fn plain(&self) -> String {
        match &self.code {
            Some(code) => format!("{} {code}", self.words),
            None => self.words.to_string(),
        }
    }
}

/// A piece of the strip that shows a subagent's steps over time: where it
/// starts and how wide it is, as parts of the whole.
#[derive(Debug, PartialEq)]
pub struct Mark {
    pub from: f32,
    pub width: f32,
    pub how: Look,
}

#[derive(Debug, PartialEq)]
pub enum Look {
    Over,
    Now,
    Failed,
}

impl Subagents {
    /// Take in `event`, saved at `at`.
    pub fn saved(&mut self, event: &Event, at: Option<i64>) {
        match event {
            Event::User { .. } => {
                if !std::mem::replace(&mut self.busy, true) {
                    self.turns += 1;
                }
            }
            Event::Finished { .. } => self.busy = false,
            Event::Assistant { calls, .. } => {
                self.busy = true;
                for call in calls.iter().filter(|call| call.name == TOOL) {
                    self.ask(call);
                }
            }
            Event::ToolResult {
                call_id,
                status,
                output,
                ..
            } => {
                if let Some(part) = self.part_mut(call_id) {
                    part.result = Some((*status, first_line(output)));
                    part.result_last = true;
                }
            }
            Event::Subagent { call_id, event, .. } => {
                if let Some(part) = self.part_mut(call_id) {
                    part.saved(event, at);
                }
            }
            _ => {}
        }
    }

    fn ask(&mut self, call: &Call) {
        let part = Part::new(call, self.asked);
        self.asked += 1;
        let earlier = goes_on(call).and_then(|from| Some((from, *self.of.get(from)?)));
        let at = match earlier {
            Some((from, at)) if self.all[at].latest().call == from => at,
            // From a part that had already gone on: as the engine tells it,
            // a conversation of its own from there.
            Some((from, at)) => {
                let parts = &self.all[at].parts;
                let kept = parts.iter().position(|part| part.call == from);
                let parts = parts[..=kept.unwrap_or_default()].to_vec();
                self.all.push(Subagent { parts, turn: 0 });
                self.all.len() - 1
            }
            None => {
                let parts = Vec::new();
                self.all.push(Subagent { parts, turn: 0 });
                self.all.len() - 1
            }
        };
        self.of.insert(call.id.clone(), at);
        let subagent = &mut self.all[at];
        subagent.parts.push(part);
        subagent.turn = self.turns;
    }

    fn part_mut(&mut self, call: &str) -> Option<&mut Part> {
        let subagent = self.all.get_mut(*self.of.get(call)?)?;
        subagent
            .parts
            .iter_mut()
            .rev()
            .find(|part| part.call == call)
    }

    /// Whether the run's own agent is in a turn, rather than resting while
    /// only a subagent works.
    pub fn busy(&self) -> bool {
        self.busy
    }

    /// The subagent that the call `call` is a part of.
    pub fn get(&self, call: &str) -> Option<&Subagent> {
        self.all.get(*self.of.get(call)?)
    }

    pub fn part(&self, call: &str) -> Option<&Part> {
        let parts = &self.get(call)?.parts;
        parts.iter().rev().find(|part| part.call == call)
    }

    /// Those asked for in the run's latest turn and those at work, in the
    /// order they were asked for.
    pub fn shown(&self, at_work: bool) -> Vec<&Subagent> {
        let shown = |one: &&Subagent| {
            one.turn == self.turns || matches!(one.state(at_work), State::Working | State::Waiting)
        };
        let mut these: Vec<&Subagent> = self.all.iter().filter(shown).collect();
        these.sort_by_key(|one| one.latest().asked);
        these
    }
}

impl Subagent {
    pub fn latest(&self) -> &Part {
        self.parts
            .last()
            .expect("a subagent is asked for by a call")
    }

    /// The calls of its parts, the first first.
    pub fn calls(&self) -> Vec<String> {
        self.parts.iter().map(|part| part.call.clone()).collect()
    }

    pub fn state(&self, at_work: bool) -> State {
        self.latest().state(at_work)
    }

    /// How long its latest work took, in milliseconds, if that is known.
    pub fn took(&self, now: i64, at_work: bool) -> Option<i64> {
        self.latest().took(now, at_work)
    }

    /// How many calls of tools it made.
    pub fn steps(&self) -> usize {
        self.parts.iter().map(|part| part.steps.len()).sum()
    }

    /// What its model calls read and wrote, added up, as the plan counts
    /// it: each call reads all of the conversation again.
    pub fn tokens(&self) -> u64 {
        self.parts.iter().map(|part| part.tokens).sum()
    }
}

impl Part {
    fn new(call: &Call, asked: usize) -> Self {
        let name = visible(call.arguments["description"].as_str().unwrap_or_default());
        let name = match name.trim() {
            "" => "A subagent".to_owned(),
            name => sentence(name),
        };
        Self {
            call: call.id.clone(),
            name: name.into(),
            asked,
            began: false,
            finished: None,
            started: None,
            ended: None,
            said: None,
            result: None,
            result_last: false,
            steps: Vec::new(),
            tokens: 0,
        }
    }

    fn saved(&mut self, event: &Event, at: Option<i64>) {
        // What the user wrote to the run meanwhile is no work of its own.
        if let Event::User { text, .. } = event
            && engine::wrote(text).is_some()
        {
            return;
        }
        // Work again after it rested: its time is that of this work.
        if !self.began || self.finished.is_some() {
            self.started = at;
            self.ended = None;
        }
        self.began = true;
        self.finished = None;
        self.result_last = false;
        match event {
            Event::Assistant {
                text, calls, usage, ..
            } => {
                self.tokens += usage.input_tokens + usage.output_tokens;
                if calls.is_empty() && !text.trim().is_empty() {
                    self.said = Some(first_line(text));
                }
                let steps = calls.iter().map(|call| Step {
                    id: call.id.clone(),
                    doing: Tool::new(call.clone()).briefly(),
                    started: at,
                    ended: None,
                    over: false,
                    failed: false,
                });
                self.steps.extend(steps);
            }
            Event::ToolResult {
                call_id, status, ..
            } => {
                let step = self.steps.iter_mut().rev().find(|step| step.id == *call_id);
                if let Some(step) = step {
                    step.ended = at;
                    step.over = true;
                    step.failed = *status == ToolStatus::Error;
                }
            }
            Event::Browsed { step } => self.steps.push(Step {
                id: String::new(),
                doing: Tool::browsed(0, step).briefly(),
                started: at,
                ended: at,
                over: true,
                failed: false,
            }),
            Event::Finished { outcome } => {
                self.finished = Some(outcome.clone());
                self.ended = at;
            }
            _ => {}
        }
    }

    /// Where it stands, `at_work` saying whether the run is: if it is not,
    /// what has not ended never will.
    pub fn state(&self, at_work: bool) -> State {
        let cut = || State::Ended("Cut short: the run stopped unexpectedly".into());
        match (&self.finished, &self.result) {
            (Some(Outcome::Done), _) => State::Done,
            (Some(Outcome::Stopped), _) => State::Ended("You stopped it".into()),
            (Some(Outcome::Failed { error }), _) => State::Failed(first_line(error)),
            (Some(Outcome::Limit), _) => State::Ended("Cut short: it used all its steps".into()),
            // Stopped alone or with the run, or refused, before it started.
            (None, Some((ToolStatus::Interrupted, _))) if !self.began => {
                State::Ended("Stopped before it started".into())
            }
            (None, Some((ToolStatus::Error, why))) if !self.began => State::Failed(why.clone()),
            (None, _) if !self.began && at_work => State::Waiting,
            (None, _) if !self.began => State::Ended("Stopped before it started".into()),
            // Over without saying so: its runner stopped, or it could not go on.
            (None, Some((ToolStatus::Interrupted, _))) if self.result_last => cut(),
            (None, Some((ToolStatus::Error, why))) if self.result_last => {
                State::Failed(why.clone())
            }
            (None, _) if at_work => State::Working,
            (None, _) => cut(),
        }
    }

    /// What it is doing now, if it is at work: the verb, what it is done to,
    /// and whether that is code. Thinking, between steps.
    pub fn doing(&self, at_work: bool) -> Option<(SharedString, SharedString, bool)> {
        if self.state(at_work) != State::Working {
            return None;
        }
        let open = self.steps.iter().rev().find(|step| !step.over);
        let thinking = ("Thinking".into(), SharedString::default(), false);
        Some(open.map_or(thinking, |step| step.doing.clone()))
    }

    /// What its row says of where it stands.
    pub fn told(&self, at_work: bool) -> Told {
        let said = |words: &str| Told {
            words: words.to_owned().into(),
            code: None,
            failed: false,
        };
        match self.state(at_work) {
            State::Waiting => said("Waiting for a place"),
            State::Working => match self.doing(at_work) {
                Some((verb, what, true)) if !what.is_empty() => Told {
                    words: verb,
                    code: Some(what),
                    failed: false,
                },
                Some((verb, what, _)) => said(format!("{verb} {what}").trim_end()),
                None => said("Working"),
            },
            State::Done => said(self.report().map_or("Done", |report| report)),
            State::Failed(why) => Told {
                failed: true,
                ..said(&format!("Failed: {why}"))
            },
            State::Ended(words) => said(&words),
        }
    }

    /// The first line of its report, once it is done.
    pub fn report(&self) -> Option<&SharedString> {
        let said = self.said.as_ref().filter(|said| !said.is_empty());
        said.filter(|_| self.finished == Some(Outcome::Done))
    }

    /// How long its latest work took, in milliseconds: until now while it
    /// works.
    pub fn took(&self, now: i64, at_work: bool) -> Option<i64> {
        let end = match self.state(at_work) {
            State::Working => Some(now),
            _ => self.ended,
        };
        Some((end? - self.started?).max(0))
    }
}

impl Part {
    /// Its steps over the time it took, if that is known.
    pub fn strip(&self, now: i64, at_work: bool) -> Vec<Mark> {
        let working = self.state(at_work) == State::Working;
        let (Some(start), Some(took)) = (self.started, self.took(now, at_work)) else {
            return Vec::new();
        };
        let end = start + took;
        let span = took.max(SPAN) as f32;
        let timed = self
            .steps
            .iter()
            .filter_map(|step| Some((step, step.started?)));
        // Only the steps of its latest work.
        let timed = timed.filter(|(_, from)| *from >= start);
        let marks = timed.map(|(step, from)| {
            let until = step.ended.unwrap_or(end).clamp(from, end);
            let how = match step {
                _ if step.failed => Look::Failed,
                _ if !step.over && working => Look::Now,
                _ => Look::Over,
            };
            Mark {
                from: (from - start).max(0) as f32 / span,
                width: (until - from) as f32 / span,
                how,
            }
        });
        marks.collect()
    }
}

/// The sign of where one stands: waiting, at work, done, failed or ended.
pub fn glyph(state: &State, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let icon = |icon: Icon, color: Hsla| icon.xsmall().text_color(color).into_any_element();
    let sign = match state {
        State::Waiting => icon(Icon::new(Extra::CircleDashed), theme.muted_foreground),
        State::Working => Spinner::new().xsmall().into_any_element(),
        State::Done => icon(Icon::new(IconName::Check), theme.muted_foreground),
        State::Failed(_) => icon(Icon::new(IconName::CircleX), theme.danger),
        State::Ended(_) => icon(Icon::new(Extra::CircleStop), theme.muted_foreground),
    };
    div()
        .flex()
        .flex_none()
        .w(px(14.))
        .justify_center()
        .child(sign)
        .into_any_element()
}

/// What one says of where it stands, in a line that gives way at its end.
pub fn told(told: &Told, cx: &App) -> Div {
    let theme = cx.theme();
    let words = div().child(told.words.clone());
    let words = match told.code {
        Some(_) => words.flex_none(),
        None => words.min_w_0().truncate(),
    };
    h_flex()
        .min_w_0()
        .gap_1()
        .text_color(match told.failed {
            true => theme.danger,
            false => theme.muted_foreground,
        })
        .child(words)
        .children(
            told.code
                .clone()
                .map(|code| theme::mono(cx).min_w_0().truncate().child(code)),
        )
}

/// The subagent `call` has go on, by the call that started it.
fn goes_on(call: &Call) -> Option<&str> {
    let id = call.arguments["goes_on"].as_str()?.trim();
    (!id.is_empty()).then_some(id)
}

/// The first line of what an agent wrote that says something, without the
/// marks of Markdown: not a heading, unless all are, nor a table, nor what
/// the engine adds after a report, such as the commands it left running.
pub fn first_line(text: &str) -> SharedString {
    let text = text.split("\n\n[").next().unwrap_or_default();
    let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let mut lines = lines.filter(|line| !line.starts_with('|')).peekable();
    let heading = lines.peek().copied().unwrap_or_default();
    let line = lines.find(|line| !line.starts_with('#')).unwrap_or(heading);
    let line = line.trim_start_matches(['#', '>', '-', '*', ' ']);
    let line: String = line
        .chars()
        .filter(|letter| !matches!(letter, '*' | '`'))
        .collect();
    let line = crate::theme::quoted(&visible(&line));
    line.into()
}

/// `text` with a capital letter first.
fn sentence(text: &str) -> String {
    let mut rest = text.chars();
    let first = rest.next().into_iter().flat_map(char::to_uppercase);
    first.chain(rest).collect()
}

#[cfg(test)]
mod tests {
    use runner_core::event::{Call, Event, Outcome, ToolStatus, Usage};
    use serde_json::json;

    use super::{Look, State, Subagents, first_line};

    fn asked(ids: &[&str]) -> Event {
        let calls = ids.iter().map(|id| Call {
            id: (*id).into(),
            name: "subagent".into(),
            arguments: json!({"description": format!("do {id}"), "task": "Do it."}),
        });
        said("Handing it out.", calls.collect())
    }

    fn said(text: &str, calls: Vec<Call>) -> Event {
        Event::Assistant {
            text: text.into(),
            calls,
            usage: Usage {
                input_tokens: 1000,
                output_tokens: 10,
                ..Usage::default()
            },
            compacted: false,
            native: serde_json::Value::Null,
        }
    }

    fn theirs(id: &str, event: Event) -> Event {
        Event::Subagent {
            call_id: id.into(),
            event: Box::new(event),
            from: Default::default(),
        }
    }

    fn ran(id: &str, command: &str) -> Event {
        let call = Call {
            id: id.into(),
            name: "shell".into(),
            arguments: json!({"command": command}),
        };
        said("", vec![call])
    }

    fn result(id: &str, status: ToolStatus, output: &str) -> Event {
        Event::ToolResult {
            call_id: id.into(),
            status,
            output: output.into(),
            images: Vec::new(),
        }
    }

    fn finished(outcome: Outcome) -> Event {
        Event::Finished { outcome }
    }

    fn fed(events: &[(Event, Option<i64>)]) -> Subagents {
        let mut subagents = Subagents::default();
        for (event, at) in events {
            subagents.saved(event, *at);
        }
        subagents
    }

    fn state(subagents: &Subagents, call: &str, at_work: bool) -> State {
        subagents.get(call).unwrap().state(at_work)
    }

    #[test]
    fn each_says_whether_it_waits_works_or_is_over() {
        let events = [
            Event::user("Look into six things"),
            asked(&["a", "b", "c", "d", "e", "f"]),
            theirs("a", Event::user("Do it.")),
            theirs("b", Event::user("Do it.")),
            theirs("c", Event::user("Do it.")),
            theirs("d", Event::user("Do it.")),
            theirs("a", ran("a1", "cargo test -p runner-core")),
            theirs("b", ran("b1", "ls")),
            theirs("b", result("b1", ToolStatus::Ok, "")),
            theirs("c", said("Two places matter.", Vec::new())),
            theirs("c", finished(Outcome::Done)),
            result(
                "c",
                ToolStatus::Ok,
                "## What I found\n\n**Two** places matter.",
            ),
            theirs(
                "d",
                finished(Outcome::Failed {
                    error: "The model is overloaded.".into(),
                }),
            ),
            result(
                "d",
                ToolStatus::Error,
                "The subagent failed: The model is overloaded.",
            ),
        ];
        let subagents = fed(&events.map(|event| (event, None)));
        assert_eq!(state(&subagents, "a", true), State::Working);
        let doing = |call| subagents.part(call).unwrap().doing(true).unwrap();
        let (verb, what, code) = doing("a");
        assert_eq!(
            (&*verb, &*what, code),
            ("Running", "cargo test -p runner-core", true)
        );
        assert_eq!(&*doing("b").0, "Thinking", "between steps");
        assert_eq!(state(&subagents, "c", true), State::Done);
        let report = subagents.part("c").unwrap().report().unwrap();
        assert_eq!(&**report, "Two places matter.");
        assert_eq!(
            state(&subagents, "d", true),
            State::Failed("The model is overloaded.".into())
        );
        assert_eq!(state(&subagents, "e", true), State::Waiting, "no place yet");
        let names: Vec<_> = subagents
            .shown(true)
            .iter()
            .map(|one| one.latest().name.clone())
            .collect();
        assert_eq!(names, ["Do a", "Do b", "Do c", "Do d", "Do e", "Do f"]);
    }

    #[test]
    fn one_cut_off_is_not_shown_at_work() {
        let events = [
            Event::user("Look"),
            asked(&["a", "b"]),
            theirs("a", Event::user("Do it.")),
            theirs("a", ran("a1", "cargo build")),
        ];
        let subagents = fed(&events.map(|event| (event, Some(1_000))));
        // The run stopped unexpectedly: what has no result never gets one.
        let cut = State::Ended("Cut short: the run stopped unexpectedly".into());
        assert_eq!(state(&subagents, "a", false), cut);
        assert_eq!(subagents.part("a").unwrap().doing(false), None);
        let unbegun = State::Ended("Stopped before it started".into());
        assert_eq!(state(&subagents, "b", false), unbegun);
        assert_eq!(
            subagents.part("a").unwrap().took(9_000, false),
            None,
            "no time made up"
        );
        // As the run tells its agent once it starts again.
        let mut subagents = subagents;
        subagents.saved(
            &result("a", ToolStatus::Interrupted, "The runner stopped."),
            Some(9_000),
        );
        assert_eq!(state(&subagents, "a", true), cut);
    }

    #[test]
    fn one_the_user_stopped_says_so() {
        let events = [
            Event::user("Look"),
            asked(&["a", "b"]),
            theirs("a", Event::user("Do it.")),
            theirs("a", finished(Outcome::Stopped)),
            result("a", ToolStatus::Interrupted, "The user stopped the run."),
            result(
                "b",
                ToolStatus::Interrupted,
                "The user stopped the run first.",
            ),
            finished(Outcome::Stopped),
        ];
        let subagents = fed(&events.map(|event| (event, None)));
        assert_eq!(
            state(&subagents, "a", false),
            State::Ended("You stopped it".into())
        );
        let unbegun = State::Ended("Stopped before it started".into());
        assert_eq!(state(&subagents, "b", false), unbegun);
    }

    #[test]
    fn one_that_goes_on_is_one_conversation() {
        let mut goes_on = asked(&["b"]);
        if let Event::Assistant { calls, .. } = &mut goes_on {
            calls[0].arguments["goes_on"] = json!("a");
            calls[0].arguments["description"] = json!("fix what it found");
        }
        let events = [
            (Event::user("Look"), Some(0)),
            (asked(&["a"]), Some(0)),
            (theirs("a", Event::user("Do it.")), Some(1_000)),
            (theirs("a", ran("a1", "ls")), Some(2_000)),
            (theirs("a", result("a1", ToolStatus::Ok, "")), Some(3_000)),
            (theirs("a", finished(Outcome::Done)), Some(4_000)),
            (result("a", ToolStatus::Ok, "Found it."), Some(5_000)),
            (finished(Outcome::Done), Some(6_000)),
            (Event::user("Fix it"), Some(10_000)),
            (goes_on, Some(11_000)),
        ];
        let mut subagents = fed(&events);
        let one = subagents.get("b").unwrap();
        assert_eq!(one.parts.len(), 2);
        assert_eq!(&*one.latest().name, "Fix what it found");
        assert_eq!(one.state(true), State::Waiting);
        assert_eq!(subagents.shown(true).len(), 1, "the turn it goes on in");
        subagents.saved(&theirs("b", Event::user("Fix it.")), Some(12_000));
        subagents.saved(&theirs("b", ran("b1", "cargo test")), Some(13_000));
        let one = subagents.get("a").unwrap();
        assert_eq!(one.calls(), ["a", "b"]);
        assert_eq!(one.state(true), State::Working);
        assert_eq!(one.parts[0].took(20_000, true), Some(3_000));
        assert_eq!(one.took(20_000, true), Some(8_000), "its latest work");
        assert_eq!((one.steps(), one.tokens()), (2, 2020));
    }

    #[test]
    fn times_count_while_it_works_and_stop_when_it_ends() {
        let events = [
            (Event::user("Look"), Some(0)),
            (asked(&["a"]), Some(0)),
            (theirs("a", Event::user("Do it.")), Some(10_000)),
            (theirs("a", ran("a1", "cargo test")), Some(12_000)),
            (
                theirs("a", result("a1", ToolStatus::Error, "failed")),
                Some(16_000),
            ),
            (theirs("a", ran("a2", "cargo test")), Some(18_000)),
        ];
        let mut subagents = fed(&events);
        let part = subagents.part("a").unwrap();
        assert_eq!(part.took(25_000, true), Some(15_000));
        let strip = part.strip(25_000, true);
        let looks: Vec<&Look> = strip.iter().map(|mark| &mark.how).collect();
        assert_eq!(looks, [&Look::Failed, &Look::Now]);
        assert_eq!((strip[0].from, strip[0].width), (2. / 15., 4. / 15.));
        subagents.saved(&theirs("a", finished(Outcome::Done)), Some(30_000));
        subagents.saved(&result("a", ToolStatus::Ok, "Done."), Some(31_000));
        let part = subagents.part("a").unwrap();
        assert_eq!(part.took(90_000, true), Some(20_000), "not counting on");
        assert_eq!(part.strip(90_000, true)[1].how, Look::Over);
        assert_eq!(
            subagents.part("a").unwrap().took(90_000, false),
            Some(20_000)
        );
        let unknown = fed(&[
            (asked(&["a"]), None),
            (theirs("a", Event::user("Do it.")), None),
        ]);
        assert_eq!(unknown.part("a").unwrap().took(90_000, true), None);
    }

    #[test]
    fn they_leave_with_the_next_message_not_one_written_meanwhile() {
        let mut subagents = fed(&[
            (Event::user("Look"), None),
            (asked(&["a"]), None),
            (theirs("a", Event::user("Do it.")), None),
            (Event::user("Also look at the tests"), None),
        ]);
        assert_eq!(subagents.shown(true).len(), 1);
        subagents.saved(&theirs("a", finished(Outcome::Done)), None);
        subagents.saved(&result("a", ToolStatus::Ok, "Done."), None);
        subagents.saved(&finished(Outcome::Done), None);
        assert_eq!(subagents.shown(true).len(), 1, "until the next message");
        subagents.saved(&Event::user("Thanks"), None);
        assert!(subagents.shown(true).is_empty());
        assert!(subagents.get("a").is_some(), "kept for the conversation");
    }

    #[test]
    fn one_that_rested_works_again_when_woken() {
        let mut subagents = fed(&[
            (Event::user("Look"), Some(0)),
            (asked(&["a"]), Some(0)),
            // Its call's result may come first.
            (result("a", ToolStatus::Ok, "Started."), Some(500)),
            (theirs("a", Event::user("Do it.")), Some(1_000)),
            (theirs("a", said("Found it.", Vec::new())), Some(3_000)),
            (theirs("a", finished(Outcome::Done)), Some(4_000)),
            (finished(Outcome::Done), Some(5_000)),
            (Event::user("Thanks"), Some(6_000)),
        ]);
        assert_eq!(state(&subagents, "a", true), State::Done);
        assert!(subagents.shown(true).is_empty(), "it rests");
        subagents.saved(&theirs("a", Event::user("Look again")), Some(60_000));
        assert_eq!(state(&subagents, "a", true), State::Working);
        assert_eq!(subagents.shown(true).len(), 1, "at work again");
        let one = subagents.get("a").unwrap();
        assert_eq!(one.took(70_000, true), Some(10_000), "since it was woken");
        assert_eq!(one.latest().report(), None);
    }

    #[test]
    fn what_the_user_wrote_meanwhile_is_no_task() {
        let note = "The user just wrote this to the agent you work for. Keep to any limit it \
                    sets and stop what it tells you to stop. The rest is for that agent, so go on \
                    with your part:\n\nAlso the tests";
        assert_eq!(runner_core::subagents::wrote(note), Some("Also the tests"));
        assert_eq!(runner_core::subagents::wrote("Do it."), None);
    }

    #[test]
    fn a_report_is_told_by_its_first_line_that_says_something() {
        assert_eq!(
            &*first_line("## What I found\n\nTokens are **refreshed** in `login.rs`.\nMore."),
            "Tokens are refreshed in login.rs."
        );
        assert_eq!(
            &*first_line("| a | b |\n|---|---|\n- One place"),
            "One place"
        );
        assert_eq!(&*first_line("# Only a title"), "Only a title");
        assert_eq!(&*first_line(""), "");
        let left =
            "Started the server.\n\n[It left these commands running:\n- session_id 3: npm run dev]";
        assert_eq!(&*first_line(left), "Started the server.");
    }
}
