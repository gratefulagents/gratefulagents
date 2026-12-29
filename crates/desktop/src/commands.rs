//! The commands a run's agents left running, as its saved events tell: which
//! still run, how the others ended, and what each printed. Fed one event at a
//! time, as the transcript is, so nothing is read twice.

use std::collections::HashMap;
use std::time::Duration;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::commands::{STOPPED_BY_USER, ended_in, line, session_of};
use runner_core::event::{Event, Sender, ToolStatus};
use runner_core::tools::visible;
use runner_core::words::quoted;

use crate::runs::{Place, RunId, Runs};
use crate::subagents::State;
use crate::theme;
use crate::transcript::Transcript;

/// How long one that was just left running counts as such before the list of
/// the run's commands has it, in milliseconds.
const NEW: i64 = 3_000;
/// How much of what the agents were told one printed is kept, in bytes.
const SEEN: usize = 64 * 1024;

#[derive(Default)]
pub struct Commands {
    /// Each, in the order they were left running.
    all: Vec<Ran>,
    /// What the calls without a result are for, by their ids.
    open: HashMap<String, Doing>,
    /// How many events were saved.
    saved: usize,
}

enum Doing {
    Start {
        command: String,
        name: Option<SharedString>,
        at: Option<i64>,
    },
    /// Come back to the one that goes on as this session.
    Return(u32),
}

/// One command that was not done when its agent went on, known by the call
/// that started it.
#[derive(Clone)]
pub struct Ran {
    pub call: String,
    /// All of it, and one line of it.
    pub command: SharedString,
    pub line: SharedString,
    /// What it does in a few words, if its agent said.
    pub name: Option<SharedString>,
    pub session: u32,
    /// The call of the subagent that started it, if one did.
    by: Option<String>,
    started: Option<i64>,
    left: Option<i64>,
    /// How it ended and when, once the conversation says so.
    ended: Option<(ToolStatus, String)>,
    ended_at: Option<i64>,
    /// The turn of the run it was started or ended in last, and which of the
    /// run's events that start is, from 0.
    turn: usize,
    at: usize,
    undone: bool,
    /// Whether its agent did anything beside it, rather than only wait until
    /// it was done.
    beside: bool,
    /// What its agent was told it printed.
    seen: String,
}

impl Commands {
    /// Take in `event`, saved at `at` in the run's turn `turn`.
    pub fn saved(&mut self, event: &Event, at: Option<i64>, turn: usize) {
        let number = self.saved;
        self.saved += 1;
        match event {
            Event::Subagent {
                call_id,
                event,
                from: Sender::Itself,
            } => self.take(event, at, turn, number, Some(call_id)),
            Event::Subagent { .. } => {}
            event => self.take(event, at, turn, number, None),
        }
    }

    fn take(
        &mut self,
        event: &Event,
        at: Option<i64>,
        turn: usize,
        number: usize,
        by: Option<&String>,
    ) {
        match event {
            Event::Assistant { calls, .. } => {
                for call in calls {
                    let doing = match call.name.as_str() {
                        "shell" | "monitor" => {
                            let command = call.arguments["command"].as_str();
                            let command = command.unwrap_or_default().to_owned();
                            let name = call.arguments["description"].as_str().and_then(named);
                            Doing::Start { command, name, at }
                        }
                        "write_stdin" => {
                            let session = call.arguments["session_id"].as_u64();
                            let Some(session) = session.and_then(|id| id.try_into().ok()) else {
                                continue;
                            };
                            Doing::Return(session)
                        }
                        _ => continue,
                    };
                    self.open.insert(call.id.clone(), doing);
                }
            }
            Event::ToolResult {
                call_id,
                status,
                output,
                ..
            } => match self.open.remove(call_id) {
                Some(Doing::Return(session)) => {
                    let Some(ran) = self.going(|ran| ran.session == session) else {
                        return;
                    };
                    match ended_in(output) {
                        Some((id, how)) if id == session && *status != ToolStatus::Running => {
                            ran.see(printed(output, "[session_id "));
                            ran.end(*status, how, at, turn);
                        }
                        // The user may have refused what it was to type.
                        _ if *status == ToolStatus::Running => {
                            ran.see(printed(output, "[still running, "));
                        }
                        _ => {}
                    }
                }
                doing => {
                    self.work_beside(by);
                    if let Some(Doing::Start {
                        command,
                        name,
                        at: began,
                    }) = doing
                        && *status == ToolStatus::Running
                        && let Some(session) = session_of(output)
                    {
                        let mut ran = Ran {
                            call: call_id.clone(),
                            line: line(&command).into(),
                            command: visible(command.trim()).into(),
                            name,
                            session,
                            by: by.cloned(),
                            started: began,
                            left: at,
                            ended: None,
                            ended_at: None,
                            turn,
                            at: number,
                            undone: false,
                            beside: false,
                            seen: String::new(),
                        };
                        ran.see(printed(output, "[still running, "));
                        self.all.push(ran);
                    }
                }
            },
            Event::Finished { .. } => self.work_beside(by),
            Event::CommandOutput {
                session, output, ..
            } => {
                if let Some(ran) = self.going(|ran| ran.session == *session) {
                    ran.see(output);
                }
            }
            Event::CommandEnded {
                command,
                status,
                how,
                text,
            } => {
                let session = ended_in(text).map(|(session, _)| session);
                let ran = match session {
                    Some(session) => self.going(|ran| ran.session == session),
                    // One whose session nobody knew.
                    None => self.going(|ran| *ran.line == **command),
                };
                if let Some(ran) = ran {
                    // After the line that says which it is.
                    let told = text.split_once('\n').map_or("", |(_, rest)| rest);
                    ran.see(printed(told, "[session_id "));
                    ran.end(*status, how, at, turn);
                }
            }
            _ => {}
        }
    }

    /// The latest that `is` the one, of those not known to be over.
    fn going(&mut self, is: impl Fn(&Ran) -> bool) -> Option<&mut Ran> {
        let mut going = self.all.iter_mut().rev();
        going.find(|ran| ran.ended.is_none() && is(ran))
    }

    /// The agent `by` did something while what it left running went on.
    fn work_beside(&mut self, by: Option<&String>) {
        for ran in &mut self.all {
            ran.beside |= ran.ended.is_none() && ran.by.as_ref() == by;
        }
    }

    /// The user undid or redid something, after which `hidden` says which of
    /// the run's events are undone.
    pub fn undone(&mut self, hidden: &[bool]) {
        for ran in &mut self.all {
            ran.undone = hidden.get(ran.at).copied().unwrap_or_default();
        }
    }

    /// Each with how it stands at `now`, and whether it is undone, `left`
    /// being those that run, each in a line.
    fn standing(&self, left: &[String], now: i64) -> Vec<(&Ran, State)> {
        let mut left: Vec<&str> = left.iter().map(String::as_str).collect();
        let mut all: Vec<(&Ran, State)> = Vec::new();
        // Of those alike, the latest is the likeliest to go on.
        for ran in self.all.iter().rev() {
            let state = match &ran.ended {
                Some((status, how)) => over(*status, how),
                None => {
                    let found = left.iter().position(|one| *ran.line == **one);
                    let new = ran.left.is_some_and(|left| now - left < NEW);
                    match found.map(|at| left.remove(at)) {
                        Some(_) => State::Working,
                        None if new => State::Working,
                        None => State::Ended("Ended".into()),
                    }
                }
            };
            all.push((ran, state));
        }
        all.reverse();
        all
    }

    /// How the one of `call` stands, if there is one.
    pub fn get(&self, call: &str, left: &[String], now: i64) -> Option<(&Ran, State)> {
        let mut all = self.standing(left, now).into_iter();
        all.find(|(ran, _)| ran.call == call)
    }

    /// Those that run, and those that ended in the run's latest `turn`
    /// beside its agent's other work.
    pub fn shown(&self, left: &[String], turn: usize, now: i64) -> Vec<(&Ran, State)> {
        let all = self.standing(left, now).into_iter();
        all.filter(|(ran, state)| *state == State::Working || ran.turn == turn && ran.is_listed())
            .collect()
    }

    /// Those that ended in an earlier turn than `turn`, as [`Self::shown`]
    /// has the others.
    pub fn finished(&self, left: &[String], turn: usize, now: i64) -> Vec<(&Ran, State)> {
        let all = self.standing(left, now).into_iter();
        all.filter(|(ran, state)| *state != State::Working && ran.turn != turn && ran.is_listed())
            .collect()
    }
}

/// What a command does in a few words, as its agent said it: one line, cut
/// short if it is long.
fn named(said: &str) -> Option<SharedString> {
    const MOST: usize = 80;
    let said = quoted(&visible(said));
    let mut name: String = said.chars().take(MOST).collect();
    if said.chars().count() > MOST {
        name.push('…');
    }
    (!name.is_empty()).then(|| name.into())
}

impl Ran {
    /// What the user knows it by: what it does if its agent said, or else
    /// the command.
    pub fn called(&self) -> &SharedString {
        self.name.as_ref().unwrap_or(&self.line)
    }

    /// Whether it is worth a row once it is over: what a subagent ran is in
    /// its own conversation, and what its agent only waited for in this one.
    fn is_listed(&self) -> bool {
        self.beside && self.by.is_none() && !self.undone
    }

    fn see(&mut self, printed: &str) {
        let printed = printed.trim();
        if printed.is_empty() {
            return;
        }
        if !self.seen.is_empty() {
            self.seen.push('\n');
        }
        self.seen.push_str(printed);
        if let Some(over) = self.seen.len().checked_sub(SEEN) {
            let from = (over..).find(|at| self.seen.is_char_boundary(*at));
            self.seen.drain(..from.unwrap_or_default());
        }
    }

    fn end(&mut self, status: ToolStatus, how: &str, at: Option<i64>, turn: usize) {
        self.ended = Some((status, how.to_owned()));
        self.ended_at = at;
        self.turn = turn;
    }

    /// When it ended or, if that is not known, began, to order them by.
    pub fn last(&self) -> i64 {
        self.ended_at.or(self.started).unwrap_or_default()
    }

    /// How long it took, in milliseconds: until `now` while it goes on.
    pub fn took(&self, state: &State, now: i64) -> Option<i64> {
        let end = match state {
            State::Working => Some(now),
            _ => self.ended_at,
        };
        Some((end? - self.started?).max(0))
    }
}

/// How one stands that ended so.
fn over(status: ToolStatus, how: &str) -> State {
    match (status, how) {
        (_, STOPPED_BY_USER) => State::Ended("Stopped by you".into()),
        (ToolStatus::Interrupted, _) | (_, "stopped") => State::Ended("Stopped".into()),
        (ToolStatus::Ok, _) => State::Done,
        _ => {
            let how = match how.strip_prefix("exit status: ") {
                Some(code) => format!("Exit code {code}"),
                None => quoted(&visible(how)),
            };
            State::Failed(how.into())
        }
    }
}

/// What a command printed, of what its agent was told: all before the last
/// `mark`, with which gratefulagents' own words begin.
fn printed<'a>(told: &'a str, mark: &str) -> &'a str {
    told.rfind(mark).map_or(told, |at| &told[..at])
}

/// What a command printed, as a terminal would leave it: without the codes
/// for colors and the like, and with only the last of what was written over.
pub fn plain(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut rest = text.chars().peekable();
    while let Some(letter) = rest.next() {
        if letter != '\u{1b}' {
            plain.push(letter);
            continue;
        }
        match rest.next() {
            // Up to the letter that says what it is for.
            Some('[') => while rest.next().is_some_and(|c| !('@'..='~').contains(&c)) {},
            // A title or a link, up to a bell or an escape and a backslash.
            Some(']') => {
                while let Some(c) = rest.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\u{1b}' {
                        rest.next_if_eq(&'\\');
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    let lines = plain.lines().map(|line| {
        let line = line.trim_end_matches('\r');
        line.rsplit('\r').next().unwrap_or_default()
    });
    visible(lines.collect::<Vec<_>>().join("\n").trim_end())
}

/// What one command printed, as the panel shows it: read again as long as it
/// runs, and followed at its end.
pub struct Output {
    pub call: String,
    shown: Entity<Transcript>,
    text: Option<SharedString>,
    /// Why this is not all it printed, if that is so.
    note: Option<SharedString>,
    scroll: ScrollHandle,
    _reading: Task<()>,
}

impl Output {
    pub fn new(
        runs: &Runs,
        shown: Entity<Transcript>,
        call: String,
        cx: &mut Context<Self>,
    ) -> Self {
        let run = shown.read(cx).run.clone();
        // One in the cloud is asked over the network, through its server.
        let every = Duration::from_millis(match run.place {
            Place::Here => 700,
            Place::Cloud => 3_000,
        });
        let runs = runs.clone();
        let reading = cx.spawn({
            let call = call.clone();
            async move |this, cx| {
                loop {
                    // From before it is read, so that its last words are.
                    let Ok(goes_on) = this.update(cx, |this, cx| this.goes_on(cx)) else {
                        return;
                    };
                    let read = read(runs.clone(), run.clone(), call.clone()).await;
                    let failed = read.is_err();
                    let told = this.update(cx, |this, cx| this.read(read, cx));
                    if told.is_err() || failed || !goes_on {
                        return;
                    }
                    cx.background_executor().timer(every).await;
                }
            }
        });
        let scroll = ScrollHandle::new();
        scroll.scroll_to_bottom();
        Self {
            call,
            shown,
            text: None,
            note: None,
            scroll,
            _reading: reading,
        }
    }

    fn goes_on(&self, cx: &App) -> bool {
        let found = self.shown.read(cx).command(&self.call);
        found.is_some_and(|(_, state)| state == State::Working)
    }

    fn read(&mut self, read: anyhow::Result<Option<String>>, cx: &mut Context<Self>) {
        let seen = || {
            let shown = self.shown.read(cx);
            let found = shown.command(&self.call);
            found.map(|(ran, _)| ran.seen.clone()).unwrap_or_default()
        };
        let (text, note) = match read {
            Ok(Some(text)) => (text, None),
            Ok(None) => (seen(), Some("Only what the agent saw of it is left.")),
            Err(_) => (
                seen(),
                Some(
                    "The run’s machine in the cloud does not answer, so this is what the agent saw of it.",
                ),
            ),
        };
        let text = SharedString::from(plain(&text));
        let note = note.map(SharedString::from);
        if self.text.as_ref() != Some(&text) || self.note != note {
            // Stay at the end, unless the user scrolled up to read.
            let below = self.scroll.max_offset().y + self.scroll.offset().y;
            if below < px(24.) {
                self.scroll.scroll_to_bottom();
            }
            self.text = Some(text);
            self.note = note;
            cx.notify();
        }
    }
}

async fn read(runs: Runs, run: RunId, call: String) -> anyhow::Result<Option<String>> {
    let read = tokio::spawn(async move { runs.printed(&run, &call).await });
    read.await.map_err(anyhow::Error::from).flatten()
}

impl Render for Output {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(text) = self.text.clone() else {
            return div().size_full().into_any_element();
        };
        let padded = || div().px(px(14.)).py(px(10.));
        let note = self.note.clone().map(|note| {
            let note = theme::note(cx).child(note);
            padded().pb_0().child(note)
        });
        if text.is_empty() {
            let nothing = match self.goes_on(cx) {
                true => "Nothing printed yet",
                false => "It printed nothing",
            };
            let nothing = padded().child(theme::note(cx).child(nothing));
            return div()
                .size_full()
                .children(note)
                .child(nothing)
                .into_any_element();
        }
        let printed = theme::mono(cx)
            .w_full()
            .px(px(14.))
            .py(px(10.))
            .text_color(cx.theme().sidebar_foreground)
            .child(text.clone());
        let copy = div()
            .absolute()
            .top(px(6.))
            .right(px(10.))
            .invisible()
            .group_hover("output", |this| this.visible())
            .child(
                Clipboard::new("copy-output")
                    .accessibility_label("Copy what it printed")
                    .value(text),
            );
        div()
            .group("output")
            .relative()
            .size_full()
            .child(
                div()
                    .id("output")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .when_some(note, |this, note| this.child(note))
                    .child(printed),
            )
            .child(copy)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use runner_core::commands::STOPPED_BY_USER;
    use runner_core::event::{Call, Event, Outcome, ToolStatus};
    use serde_json::json;

    use super::{Commands, Ran, State, over, plain};

    fn calls(id: &str, name: &str, arguments: serde_json::Value) -> Event {
        Event::Assistant {
            text: String::new(),
            calls: vec![Call {
                id: id.into(),
                name: name.into(),
                arguments,
            }],
            usage: Default::default(),
            compacted: false,
            paused: false,
            native: serde_json::Value::Null,
        }
    }

    fn shell(id: &str, command: &str) -> Event {
        calls(id, "shell", json!({"command": command}))
    }

    fn returns(id: &str, session: u32) -> Event {
        calls(id, "write_stdin", json!({"session_id": session}))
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

    fn left(id: &str, session: u32) -> Event {
        let output = format!("up\n[still running, session_id {session}]");
        result(id, ToolStatus::Running, &output)
    }

    fn finished() -> Event {
        Event::Finished {
            outcome: Outcome::Done,
        }
    }

    fn ended(session: u32, status: ToolStatus, how: &str) -> Event {
        Event::CommandEnded {
            command: "npm test".into(),
            status,
            how: how.into(),
            text: format!(
                "[From gratefulagents] It ended: npm test\n2 failed\n[session_id {session} is over: {how}]\nGo on."
            ),
        }
    }

    /// Each event a second after the one before.
    fn fed(events: &[(Event, usize)]) -> Commands {
        let mut commands = Commands::default();
        for (number, (event, turn)) in events.iter().enumerate() {
            commands.saved(event, Some(number as i64 * 1000), *turn);
        }
        commands
    }

    const LATER: i64 = 100_000;

    fn names(of: Vec<(&Ran, State)>) -> Vec<(String, State)> {
        let names = of.into_iter();
        names
            .map(|(ran, state)| (ran.line.to_string(), state))
            .collect()
    }

    #[test]
    fn monitor_updates_are_saved_without_ending_the_session() {
        let events = [
            (calls("a", "monitor", json!({"command":"watch"})), 1),
            (left("a", 7), 1),
            (finished(), 1),
            (
                Event::CommandOutput {
                    session: 7,
                    command: "watch".into(),
                    output: "changed".into(),
                },
                2,
            ),
        ];
        let commands = fed(&events);
        let (ran, state) = commands.get("a", &["watch".into()], LATER).unwrap();
        assert_eq!(state, State::Working);
        assert_eq!(ran.seen, "up\nchanged");
    }

    #[test]
    fn one_left_running_stays_until_the_next_turn_and_then_is_finished() {
        let mut events = vec![
            (shell("a", "npm run dev"), 1),
            (left("a", 7), 1),
            (shell("b", "npm test"), 1),
            (left("b", 8), 1),
            (finished(), 1),
        ];
        let running = ["npm run dev".to_owned(), "npm test".to_owned()];
        let commands = fed(&events);
        let shown = names(commands.shown(&running, 1, LATER));
        assert_eq!(
            shown,
            [
                ("npm run dev".into(), State::Working),
                ("npm test".into(), State::Working)
            ]
        );
        assert!(commands.finished(&running, 1, LATER).is_empty());

        events.push((ended(8, ToolStatus::Error, "exit status: 1"), 1));
        let commands = fed(&events);
        let failed = State::Failed("Exit code 1".into());
        let shown = names(commands.shown(&running[..1], 1, LATER));
        assert_eq!(shown[1], ("npm test".into(), failed.clone()));
        let (ran, state) = commands.get("b", &running[..1], LATER).unwrap();
        assert_eq!(ran.seen, "up\n2 failed");
        assert_eq!(ran.took(&state, LATER), Some(3000));

        // The next turn leaves what still runs where it is.
        let shown = names(commands.shown(&running[..1], 2, LATER));
        assert_eq!(shown, [("npm run dev".into(), State::Working)]);
        let finished = names(commands.finished(&running[..1], 2, LATER));
        assert_eq!(finished, [("npm test".into(), failed)]);
    }

    #[test]
    fn one_the_agent_only_waited_for_is_no_row_once_it_is_over() {
        let over = "ok\n[session_id 7 is over: exit status: 0]";
        let mut events = vec![
            (shell("a", "cargo test"), 1),
            (left("a", 7), 1),
            (returns("b", 7), 1),
        ];
        let running = ["cargo test".to_owned()];
        assert_eq!(fed(&events).shown(&running, 1, LATER).len(), 1);
        events.push((result("b", ToolStatus::Ok, over), 1));
        let commands = fed(&events);
        assert!(commands.shown(&[], 1, LATER).is_empty());
        assert!(commands.finished(&[], 2, LATER).is_empty());
        assert_eq!(commands.get("a", &[], LATER).unwrap().1, State::Done);

        // With other work beside it, it is.
        events.insert(2, (shell("x", "ls"), 1));
        events.insert(3, (result("x", ToolStatus::Ok, "a"), 1));
        assert_eq!(fed(&events).finished(&[], 2, LATER).len(), 1);
    }

    #[test]
    fn one_that_nobody_saw_end_is_over_once_it_does_not_run() {
        let events = [
            (shell("a", "npm run dev"), 1),
            (left("a", 7), 1),
            (returns("b", 7), 1),
            // The user refused what it was to type, so it goes on.
            (result("b", ToolStatus::Error, "The user said no."), 1),
            (finished(), 1),
        ];
        let commands = fed(&events);
        let running = ["npm run dev".to_owned()];
        assert_eq!(
            commands.get("a", &running, LATER).unwrap().1,
            State::Working
        );
        let (ran, state) = commands.get("a", &[], LATER).unwrap();
        assert_eq!(state, State::Ended("Ended".into()));
        assert_eq!(ran.took(&state, LATER), None);
        // Just left running, the list may not have it yet.
        assert_eq!(commands.get("a", &[], 1500).unwrap().1, State::Working);
    }

    #[test]
    fn how_one_ended_is_said_in_plain_words() {
        for (status, how, state) in [
            (ToolStatus::Ok, "exit status: 0", State::Done),
            (ToolStatus::Ok, "stopped", State::Ended("Stopped".into())),
            (
                ToolStatus::Interrupted,
                STOPPED_BY_USER,
                State::Ended("Stopped by you".into()),
            ),
            (
                ToolStatus::Error,
                "exit status: 101",
                State::Failed("Exit code 101".into()),
            ),
        ] {
            assert_eq!(over(status, how), state);
        }
    }

    #[test]
    fn what_was_undone_is_no_row_but_while_it_runs() {
        let events = [
            (shell("a", "npm run dev"), 1),
            (left("a", 7), 1),
            (finished(), 1),
        ];
        let mut commands = fed(&events);
        commands.undone(&[true, true, true]);
        let running = ["npm run dev".to_owned()];
        assert_eq!(commands.shown(&running, 1, LATER).len(), 1);
        assert!(commands.shown(&[], 1, LATER).is_empty());
        assert!(commands.finished(&[], 2, LATER).is_empty());
    }

    #[test]
    fn one_is_called_what_its_agent_said_it_does() {
        let named = |description: &str| {
            let arguments = json!({"command": "npm run dev", "description": description});
            let events = [(calls("a", "shell", arguments), 1), (left("a", 7), 1)];
            let commands = fed(&events);
            let (ran, _) = commands.get("a", &[], 0).unwrap();
            (ran.called().to_string(), ran.line.to_string())
        };
        let dev = ("Start the dev server".to_owned(), "npm run dev".to_owned());
        assert_eq!(named("Start the dev\nserver "), dev);
        assert_eq!(named("  ").0, "npm run dev", "or by the command");
        let long = named(&"x".repeat(200)).0;
        assert_eq!(long.chars().count(), 81);
    }

    #[test]
    fn output_is_shown_as_a_terminal_leaves_it() {
        let text =
            "\u{1b}[1m\u{1b}[32mok\u{1b}[0m done\r\n10%\r50%\r100%\r\n\u{1b}]0;title\u{7}end\n\n";
        assert_eq!(plain(text), "ok done\n100%\nend");
    }
}
