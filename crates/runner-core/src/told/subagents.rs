//! The subagents of a run: whether each waits for a place, works or is over,
//! what it does now, and for how long.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use crate::Provider;
use crate::commands::session_of;
use crate::event::{Call, Event, Outcome, Sender, ToolStatus};
use crate::subagents::{self as engine, TOOL};
use crate::tools::visible;
use crate::words::{Line, quoted, sentence};

/// A strip of steps covers at least this many milliseconds, so the first
/// steps are not drawn as wide as the whole.
const SPAN: i64 = 12_000;

#[derive(Default)]
pub struct Subagents {
    /// Each, in the order it was asked for.
    all: Vec<Subagent>,
    /// Which is which, by the call that started it.
    of: HashMap<String, usize>,
    /// The names the user gave them, by their calls.
    names: BTreeMap<String, String>,
    /// The run's turns so far: a message that comes while the agent is not
    /// at work starts one.
    turns: usize,
    busy: bool,
    /// How many events were saved.
    saved: usize,
}

/// One subagent, known by the call that started it. Once it is over it only
/// rests, and can work again, as when the user writes to it. How it stands
/// comes from what it saved itself: its call's result can come before or
/// after that.
#[derive(Clone)]
pub struct Subagent {
    pub call: String,
    /// Where in the run's events that call is: the event's number, from 0, and
    /// the call's place in it.
    pub at: (usize, usize),
    /// What it is called: as the user named it, or as its job says.
    pub name: Arc<str>,
    described: Arc<str>,
    /// The model and level it started with, kept when it wakes.
    choice: Option<engine::Choice>,
    /// The turn of the run it worked in last.
    turn: usize,
    /// Whether the user undid what asked for it.
    undone: bool,
    /// Whether it saved anything of its own yet, other than what was written
    /// to it.
    began: bool,
    /// How its latest work ended, if what it saved last says.
    finished: Option<Outcome>,
    /// When its latest work began and ended, in milliseconds since 1970.
    started: Option<i64>,
    ended: Option<i64>,
    /// The first line of what it said last, with no call after it.
    said: Option<Arc<str>>,
    /// What its call came to, the first line of it, and whether that came
    /// after the last it saved of its own.
    result: Option<(ToolStatus, Arc<str>)>,
    result_last: bool,
    steps: Vec<Step>,
    /// The commands it left running, by their sessions.
    commands: HashMap<u32, Arc<str>>,
    /// What its model calls read and wrote, added up, as the plan counts it:
    /// each call reads all of the conversation again.
    pub tokens: u64,
}

/// What is done, what it is done to, and whether that is code.
pub type Doing = (&'static str, Arc<str>, bool);

#[derive(Clone)]
struct Step {
    id: String,
    doing: Doing,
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
    Failed(Arc<str>),
    /// Over without a report: stopped, cut short or never begun, as it says.
    Ended(Arc<str>),
}

/// What a row says of where one stands.
pub struct Told {
    pub words: Arc<str>,
    /// What its step is done to, which is code.
    pub code: Option<Arc<str>>,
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
        let number = self.saved;
        self.saved += 1;
        match event {
            Event::User { .. } => {
                if !std::mem::replace(&mut self.busy, true) {
                    self.turns += 1;
                }
            }
            Event::Finished { .. } => self.busy = false,
            Event::Assistant { calls, .. } => {
                self.busy = true;
                let calls = calls.iter().enumerate();
                for (place, call) in calls.filter(|(_, call)| call.name == TOOL) {
                    let mut one = Subagent::new(call, self.turns, (number, place));
                    one.named(self.names.get(&call.id));
                    self.of.insert(call.id.clone(), self.all.len());
                    self.all.push(one);
                }
            }
            Event::ToolResult {
                call_id,
                status,
                output,
                subagent,
                ..
            } => {
                if let Some(one) = self.get_mut(call_id) {
                    one.choice.clone_from(subagent);
                    one.result = Some((*status, first_line(output)));
                    one.result_last = true;
                }
            }
            Event::Subagent {
                call_id,
                event,
                from,
            } => {
                let turns = self.turns;
                if let Some(one) = self.get_mut(call_id) {
                    one.saved(event, at, *from);
                    // Work in a later turn, as when it was woken, is that
                    // turn's.
                    if *from == Sender::Itself {
                        one.turn = turns;
                    }
                }
            }
            _ => {}
        }
    }

    /// Call them by the names the user gave them, by their calls. Whether
    /// those are others than before.
    pub fn name(&mut self, names: &BTreeMap<String, String>) -> bool {
        let changed = self.names != *names;
        if changed {
            for one in &mut self.all {
                one.named(names.get(&one.call));
            }
            self.names = names.clone();
        }
        changed
    }

    fn get_mut(&mut self, call: &str) -> Option<&mut Subagent> {
        self.all.get_mut(*self.of.get(call)?)
    }

    /// Whether the run's own agent is in a turn, rather than resting while
    /// only a subagent works.
    pub fn busy(&self) -> bool {
        self.busy
    }

    /// The subagent that the call `call` started, unless that was undone.
    pub fn get(&self, call: &str) -> Option<&Subagent> {
        let one = self.all.get(*self.of.get(call)?)?;
        (!one.undone).then_some(one)
    }

    /// The user undid or redid something, after which `hidden` says which of
    /// the run's events are undone.
    pub fn undone(&mut self, hidden: &[bool]) {
        for one in &mut self.all {
            one.undone = hidden.get(one.at.0).copied().unwrap_or_default();
        }
    }

    /// Which of the run's turns is its latest.
    pub fn turn(&self) -> usize {
        self.turns
    }

    /// Those that worked in the run's latest turn and those at work, in the
    /// order they were asked for.
    pub fn shown(&self, at_work: bool) -> Vec<&Subagent> {
        let all = self.all.iter().filter(|one| !one.undone);
        all.filter(|one| self.is_now(one, at_work)).collect()
    }

    /// Those of earlier turns, which are over.
    pub fn finished(&self, at_work: bool) -> Vec<&Subagent> {
        let all = self.all.iter().filter(|one| !one.undone);
        all.filter(|one| !self.is_now(one, at_work)).collect()
    }

    fn is_now(&self, one: &Subagent, at_work: bool) -> bool {
        one.turn == self.turns || matches!(one.state(at_work), State::Working | State::Waiting)
    }
}

impl Subagent {
    fn new(call: &Call, turn: usize, at: (usize, usize)) -> Self {
        let name = visible(call.arguments["description"].as_str().unwrap_or_default());
        let name: Arc<str> = match name.trim() {
            "" => "A subagent".into(),
            name => sentence(name).into(),
        };
        Self {
            call: call.id.clone(),
            at,
            name: name.clone(),
            described: name,
            choice: None,
            turn,
            undone: false,
            began: false,
            finished: None,
            started: None,
            ended: None,
            said: None,
            result: None,
            result_last: false,
            steps: Vec::new(),
            commands: HashMap::new(),
            tokens: 0,
        }
    }

    fn named(&mut self, name: Option<&String>) {
        self.name = match name.map(|name| visible(name)) {
            Some(name) if !name.trim().is_empty() => name.trim().into(),
            _ => self.described.clone(),
        };
    }

    /// The model and level it started with, if that was saved.
    pub fn chosen(&self) -> Option<&engine::Choice> {
        self.choice.as_ref()
    }

    /// Only subagents from before choices were saved follow the run's model.
    pub fn provider(&self, run_model: &str) -> Provider {
        Provider::for_model(self.chosen().map_or(run_model, |choice| &choice.model))
    }

    /// Its saved choice, if it differs from what the run uses now.
    pub fn choice(&self, model: &str, effort: Option<&str>) -> Option<&engine::Choice> {
        self.choice
            .as_ref()
            .filter(|choice| choice.model != model || choice.effort.as_deref() != effort)
    }

    /// Take in what was saved in its conversation, at `at`, by `from`.
    fn saved(&mut self, event: &Event, at: Option<i64>, from: Sender) {
        // What the user wrote to the run meanwhile is no work of its own.
        if let Event::User { text, .. } = event
            && engine::wrote(text).is_some()
        {
            return;
        }
        // Work again after it rested, as when the user wakes it: its time is
        // that of this work.
        if !self.began || self.finished.is_some() {
            self.started = at;
            self.ended = None;
        }
        self.began |= from == Sender::Itself;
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
                for call in calls {
                    let mut line = Line::of(call);
                    let command = line.session.and_then(|id| self.commands.get(&id));
                    if let Some(command) = command {
                        line.subject = command.clone();
                    }
                    self.steps.push(Step {
                        id: call.id.clone(),
                        doing: briefly(&line),
                        started: at,
                        ended: None,
                        over: false,
                        failed: false,
                    });
                }
            }
            Event::ToolResult {
                call_id,
                status,
                output,
                ..
            } => {
                let step = self.steps.iter_mut().rev().find(|step| step.id == *call_id);
                if let Some(step) = step {
                    step.ended = at;
                    step.over = true;
                    step.failed = *status == ToolStatus::Error;
                    if *status == ToolStatus::Running
                        && let Some(session) = session_of(output)
                    {
                        self.commands.entry(session).or_insert(step.doing.1.clone());
                    }
                }
            }
            Event::Browsed { step } => self.steps.push(Step {
                id: String::new(),
                doing: briefly(&Line::browsed(step)),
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
            (Some(Outcome::Stopped), _) => State::Ended("Stopped".into()),
            (Some(Outcome::Failed { error }), _) => State::Failed(first_line(error)),
            (Some(Outcome::Limit), _) => {
                State::Ended("Cut short: it kept repeating the same step".into())
            }
            // Stopped alone or with the run, or refused, before it started.
            (None, Some((ToolStatus::Interrupted, _))) if !self.began => {
                State::Ended("Stopped before it started".into())
            }
            // Refused, as when it named what it is not given.
            (None, Some((ToolStatus::Error, why))) if !self.began => {
                State::Ended(format!("Did not start: {why}").into())
            }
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
    pub fn doing(&self, at_work: bool) -> Option<Doing> {
        if self.state(at_work) != State::Working {
            return None;
        }
        let open = self.steps.iter().rev().find(|step| !step.over);
        let thinking = ("Thinking", "".into(), false);
        Some(open.map_or(thinking, |step| step.doing.clone()))
    }

    /// What its row says of where it stands.
    pub fn told(&self, at_work: bool) -> Told {
        let said = |words: &str| Told {
            words: words.into(),
            code: None,
            failed: false,
        };
        match self.state(at_work) {
            State::Waiting => said("Waiting for a place"),
            State::Working => match self.doing(at_work) {
                Some((verb, what, true)) if !what.is_empty() => Told {
                    words: verb.into(),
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
    pub fn report(&self) -> Option<&Arc<str>> {
        let said = self.said.as_ref().filter(|said| !said.is_empty());
        said.filter(|_| self.finished == Some(Outcome::Done))
    }

    /// Whether it began: saved anything of its own.
    pub fn began(&self) -> bool {
        self.began
    }

    /// When its latest work began, if that is known.
    pub fn started(&self) -> Option<i64> {
        self.started
    }

    /// When its latest work ended, if that is known.
    pub fn ended(&self) -> Option<i64> {
        self.ended
    }

    /// How many calls of tools it made.
    pub fn steps(&self) -> usize {
        self.steps.len()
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

impl Subagent {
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

fn briefly(line: &Line) -> Doing {
    let (verb, what) = line.briefly();
    (verb, what, line.kind.is_code())
}

/// How many of `states` stand how: at work, or over once none is, and how
/// many failed.
pub fn counted(states: &[State]) -> (String, Option<String>) {
    let count = |wanted: fn(&State) -> bool, how: &str| {
        let count = states.iter().filter(|state| wanted(state)).count();
        (count > 0).then(|| format!("{count} {how}"))
    };
    let at_work = [
        count(|state| *state == State::Working, "working"),
        count(|state| *state == State::Waiting, "waiting"),
    ];
    let over = [
        count(|state| *state == State::Done, "done"),
        count(|state| matches!(state, State::Ended(_)), "stopped"),
    ];
    let of = match at_work.iter().any(Option::is_some) {
        true => at_work,
        false => over,
    };
    let said: Vec<String> = of.into_iter().flatten().collect();
    let failed = count(|state| matches!(state, State::Failed(_)), "failed");
    (said.join(" · "), failed)
}

/// What the chip over the message box says while subagents work: how many,
/// and how many wait for a place.
pub fn at_work(working: usize, waiting: usize) -> Option<String> {
    let some = |count: usize, one: &str| match count {
        1 => format!("1 {one}"),
        _ => format!("{count} {one}s"),
    };
    match (working, waiting) {
        (0, 0) => None,
        (working, 0) => Some(format!("{} working", some(working, "subagent"))),
        (0, waiting) => Some(format!("{} waiting", some(waiting, "subagent"))),
        (working, waiting) => Some(format!("{working} working, {waiting} waiting")),
    }
}

/// The first line of what an agent wrote that says something, without the
/// marks of Markdown: not a heading, unless all are, nor a table, nor what
/// the engine adds after a report, such as the commands it left running.
pub fn first_line(text: &str) -> Arc<str> {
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
    let line = quoted(&visible(&line));
    line.into()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Look, State, Subagents, first_line};
    use crate::event::{Call, Event, Outcome, Sender, ToolStatus, Usage};
    use crate::subagents::{Choice, wrote};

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
            paused: false,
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
            subagent: None,
            page: None,
        }
    }

    fn started(id: &str, choice: Choice) -> Event {
        Event::ToolResult {
            call_id: id.into(),
            status: ToolStatus::Running,
            output: "Started.".into(),
            images: Vec::new(),
            subagent: Some(choice),
            page: None,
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
        let doing = |call| subagents.get(call).unwrap().doing(true).unwrap();
        let (verb, what, code) = doing("a");
        assert_eq!(
            (verb, &*what, code),
            ("Running", "cargo test -p runner-core", true)
        );
        assert_eq!(doing("b").0, "Thinking", "between steps");
        assert_eq!(state(&subagents, "c", true), State::Done);
        let report = subagents.get("c").unwrap().report().unwrap();
        assert_eq!(&**report, "Two places matter.");
        assert_eq!(
            state(&subagents, "d", true),
            State::Failed("The model is overloaded.".into())
        );
        assert_eq!(state(&subagents, "e", true), State::Waiting, "no place yet");
        let shown = subagents.shown(true).into_iter();
        let (names, at): (Vec<&str>, Vec<_>) = shown.map(|one| (&*one.name, one.at)).unzip();
        assert_eq!(names, ["Do a", "Do b", "Do c", "Do d", "Do e", "Do f"]);
        assert_eq!((at[0], at[5]), ((1, 0), (1, 5)), "where its call is");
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
        assert_eq!(subagents.get("a").unwrap().doing(false), None);
        let unbegun = State::Ended("Stopped before it started".into());
        assert_eq!(state(&subagents, "b", false), unbegun);
        assert_eq!(
            subagents.get("a").unwrap().took(9_000, false),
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
            State::Ended("Stopped".into())
        );
        let unbegun = State::Ended("Stopped before it started".into());
        assert_eq!(state(&subagents, "b", false), unbegun);
    }

    #[test]
    fn what_the_user_writes_to_one_wakes_it_under_its_name() {
        let mine = |text: &str| Event::Subagent {
            call_id: "a".into(),
            event: Box::new(Event::user(text)),
            from: Sender::User,
        };
        let mut subagents = fed(&[
            (Event::user("Look"), Some(0)),
            (asked(&["a", "b"]), Some(0)),
            (mine("Look at the tests too"), Some(500)),
        ]);
        assert_eq!(
            state(&subagents, "a", true),
            State::Waiting,
            "theirs is no start"
        );
        subagents.saved(&theirs("a", Event::user("Do it.")), Some(1_000));
        subagents.saved(&theirs("a", finished(Outcome::Done)), Some(2_000));
        assert_eq!(state(&subagents, "a", true), State::Done);
        subagents.saved(&mine("Now fix it"), Some(10_000));
        assert_eq!(state(&subagents, "a", true), State::Working, "woken");
        let names = [("a".to_owned(), "Tokens".to_owned())].into();
        subagents.name(&names);
        let named = subagents.shown(true).into_iter();
        let named: Vec<&str> = named.map(|one| &*one.name).collect();
        assert_eq!(named, ["Tokens", "Do b"]);
        subagents.name(&Default::default());
        assert_eq!(&*subagents.get("a").unwrap().name, "Do a", "its own again");
    }

    #[test]
    fn those_of_an_undone_turn_are_gone_until_it_is_redone() {
        let mut subagents = fed(&[
            (Event::user("Look"), Some(0)),
            (asked(&["a"]), Some(0)),
            (finished(Outcome::Done), Some(1_000)),
        ]);
        subagents.undone(&[true, true, true, true]);
        assert!(subagents.shown(false).is_empty() && subagents.get("a").is_none());
        subagents.undone(&[false, false, false, true, true]);
        assert_eq!(subagents.shown(false).len(), 1);
        assert!(subagents.get("a").is_some());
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
        let part = subagents.get("a").unwrap();
        assert_eq!(part.took(25_000, true), Some(15_000));
        let strip = part.strip(25_000, true);
        let looks: Vec<&Look> = strip.iter().map(|mark| &mark.how).collect();
        assert_eq!(looks, [&Look::Failed, &Look::Now]);
        assert_eq!((strip[0].from, strip[0].width), (2. / 15., 4. / 15.));
        subagents.saved(&theirs("a", finished(Outcome::Done)), Some(30_000));
        subagents.saved(&result("a", ToolStatus::Ok, "Done."), Some(31_000));
        let part = subagents.get("a").unwrap();
        assert_eq!(part.took(90_000, true), Some(20_000), "not counting on");
        assert_eq!(part.strip(90_000, true)[1].how, Look::Over);
        assert_eq!(
            subagents.get("a").unwrap().took(90_000, false),
            Some(20_000)
        );
        let unknown = fed(&[
            (asked(&["a"]), None),
            (theirs("a", Event::user("Do it.")), None),
        ]);
        assert_eq!(unknown.get("a").unwrap().took(90_000, true), None);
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
    fn the_choice_is_shown_only_when_the_model_or_level_differs() {
        let choice = Choice {
            model: "kite".into(),
            effort: Some("low".into()),
        };
        let mut subagents = fed(&[
            (asked(&["a", "b"]), None),
            (theirs("b", Event::user("Do it.")), None),
        ]);
        assert_eq!(subagents.get("b").unwrap().choice("owl", None), None);
        subagents.saved(&started("b", choice.clone()), None);
        let one = subagents.get("b").unwrap();
        assert_eq!(one.choice("kite", Some("low")), None);
        assert_eq!(one.choice("kite", Some("high")), Some(&choice));
        assert_eq!(one.choice("owl", Some("low")), Some(&choice));
        assert_eq!(subagents.get("a").unwrap().choice("owl", None), None);
    }

    #[test]
    fn waking_a_subagent_uses_its_own_sign_in() {
        let choice = Choice {
            model: "copilot/claude-test".into(),
            effort: Some("low".into()),
        };
        let mut agents = fed(&[
            (asked(&["a"]), None),
            (started("a", choice), None),
            (theirs("a", Event::user("Look.")), None),
        ]);
        let one = agents.get("a").unwrap();
        assert_eq!(one.provider("gpt-test"), super::Provider::Copilot);
        agents.saved(&theirs("a", finished(Outcome::Done)), None);
        let one = agents.get("a").unwrap();
        assert_eq!(one.provider("claude-other"), super::Provider::Copilot);
    }

    #[test]
    fn an_old_start_says_nothing_about_the_model() {
        let old = serde_json::from_value(json!({
            "type": "tool_result", "call_id": "a", "status": "running", "output": "Started."
        }))
        .unwrap();
        let subagents = fed(&[(asked(&["a"]), None), (old, None)]);
        assert_eq!(subagents.get("a").unwrap().choice("owl", Some("low")), None);
        assert_eq!(
            subagents.get("a").unwrap().provider("owl"),
            super::Provider::ChatGpt
        );
    }

    #[test]
    fn one_that_rested_works_again_when_woken() {
        let choice = Choice {
            model: "kite".into(),
            effort: None,
        };
        let mut subagents = fed(&[
            (Event::user("Look"), Some(0)),
            (asked(&["a"]), Some(0)),
            // Its call's result may come first.
            (started("a", choice.clone()), Some(500)),
            (theirs("a", Event::user("Do it.")), Some(1_000)),
            (theirs("a", said("Found it.", Vec::new())), Some(3_000)),
            (theirs("a", finished(Outcome::Done)), Some(4_000)),
            (finished(Outcome::Done), Some(5_000)),
            (Event::user("Thanks"), Some(6_000)),
        ]);
        assert_eq!(state(&subagents, "a", true), State::Done);
        assert!(subagents.shown(true).is_empty(), "it rests");
        assert_eq!(subagents.get("a").unwrap().choice("kite", None), None);
        subagents.saved(&theirs("a", Event::user("Look again")), Some(60_000));
        assert_eq!(state(&subagents, "a", true), State::Working);
        assert_eq!(subagents.shown(true).len(), 1, "at work again");
        let one = subagents.get("a").unwrap();
        assert_eq!(one.choice("kite", Some("low")), Some(&choice));
        assert_eq!(one.took(70_000, true), Some(10_000), "since it was woken");
        assert_eq!(one.report(), None);
    }

    #[test]
    fn what_the_user_wrote_meanwhile_is_no_task() {
        let note = "The user just wrote this to the agent you work for. Keep to any limit it \
                    sets and stop what it tells you to stop. The rest is for that agent, so go on \
                    with your part:\n\nAlso the tests";
        assert_eq!(wrote(note), Some("Also the tests"));
        assert_eq!(wrote("Do it."), None);
    }

    #[test]
    fn its_calls_result_says_nothing_of_how_it_stands() {
        let mut subagents = fed(&[
            (Event::user("Look"), None),
            (asked(&["a", "b", "c"]), None),
            // It comes at once now, as the agent goes on.
            (result("a", ToolStatus::Running, "Started."), None),
            (
                result("b", ToolStatus::Error, "Give the subagent a task."),
                None,
            ),
        ]);
        assert_eq!(state(&subagents, "a", true), State::Waiting);
        let refused = State::Ended("Did not start: Give the subagent a task.".into());
        assert_eq!(state(&subagents, "b", true), refused);
        subagents.saved(&theirs("a", Event::user("Do it.")), None);
        assert_eq!(state(&subagents, "a", true), State::Working);
        // Stopped while it waited for a place.
        subagents.saved(&theirs("c", finished(Outcome::Stopped)), None);
        assert_eq!(state(&subagents, "c", true), State::Ended("Stopped".into()));
    }

    #[test]
    fn a_command_it_comes_back_to_is_called_by_what_it_runs() {
        let left = "[still running, session_id 7]";
        let mut subagents = fed(&[
            (Event::user("Go"), None),
            (asked(&["a"]), None),
            (theirs("a", ran("c1", "npm test")), None),
            (theirs("a", result("c1", ToolStatus::Running, left)), None),
        ]);
        let call = Call {
            id: "c2".into(),
            name: "write_stdin".into(),
            arguments: json!({"session_id": 7}),
        };
        subagents.saved(&theirs("a", said("", vec![call])), None);
        let one = subagents.get("a").unwrap();
        assert_eq!(one.told(true).plain(), "Waiting for npm test");
    }

    #[test]
    fn those_over_are_finished_from_the_next_message_on() {
        let mut subagents = fed(&[
            (Event::user("Go"), None),
            (asked(&["a", "b"]), None),
            (theirs("a", finished(Outcome::Done)), None),
            (finished(Outcome::Done), None),
        ]);
        assert!(subagents.finished(true).is_empty());
        subagents.saved(&Event::user("More"), None);
        let names = |these: Vec<&super::Subagent>| {
            let names = these.into_iter().map(|one| one.name.to_string());
            names.collect::<Vec<_>>()
        };
        assert_eq!(names(subagents.finished(true)), ["Do a"]);
        assert_eq!(names(subagents.shown(true)), ["Do b"], "it goes on");
        // It ends in this turn, so it stays until the next.
        subagents.saved(&theirs("b", said("Done.", vec![])), None);
        subagents.saved(&theirs("b", finished(Outcome::Done)), None);
        assert_eq!(names(subagents.shown(true)), ["Do b"]);
    }

    #[test]
    fn a_group_is_summed_up_by_those_at_work_and_then_by_how_they_ended() {
        let failed = || State::Failed("It is overloaded.".into());
        let stopped = || State::Ended("Stopped".into());
        let said = |states: &[State]| {
            let (said, failed) = super::counted(states);
            (said, failed.unwrap_or_default())
        };
        let of = |said: &str, failed: &str| (said.to_owned(), failed.to_owned());
        let mixed = [State::Working, State::Waiting, State::Done, failed()];
        assert_eq!(said(&mixed), of("1 working · 1 waiting", "1 failed"));
        assert_eq!(said(&[State::Waiting]), of("1 waiting", ""));
        let over = [State::Done, stopped(), failed()];
        assert_eq!(said(&over), of("1 done · 1 stopped", "1 failed"));
        assert_eq!(said(&[failed()]), of("", "1 failed"));
    }

    #[test]
    fn the_chip_counts_those_at_work() {
        let said = [(0, 0), (1, 0), (2, 0), (4, 2), (0, 1)]
            .map(|(working, waiting)| super::at_work(working, waiting).unwrap_or_default());
        assert_eq!(
            said,
            [
                "",
                "1 subagent working",
                "2 subagents working",
                "4 working, 2 waiting",
                "1 subagent waiting"
            ]
        );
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
