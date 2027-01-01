//! What goes on beside a run's conversation, as a phone lists it: its
//! subagents, the commands that were left running and the pull requests that
//! were opened. [`runner_core::told`] finds them. This says what is new.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use runner_core::event::{Event, Hidden};
use runner_core::told::commands::{Commands, Ran};
use runner_core::told::pulls::Pulls;
use runner_core::told::subagents::{self, State, Subagents};
use serde::Serialize;

use crate::Run;

/// How many letters of what a subagent does or reports are sent at most.
const LONGEST: usize = 200;

/// Where a call is in the run's events: the event's number, from 0, and the
/// call's place in it.
type At = (usize, usize);

/// How a subagent or a command stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum How {
    /// It is yet to get a place.
    Waiting,
    Working,
    Done,
    Failed,
    /// Over in another way, as when it was stopped.
    Ended,
}

impl From<&State> for How {
    fn from(state: &State) -> Self {
        match state {
            State::Waiting => Self::Waiting,
            State::Working => Self::Working,
            State::Done => Self::Done,
            State::Failed(_) => Self::Failed,
            State::Ended(_) => Self::Ended,
        }
    }
}

/// When a subagent or a command was last at it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum When {
    /// It is, or was so in the run's latest turn.
    Now,
    Before,
    /// There is none any more, as the user undid it.
    Gone,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Subagent {
    /// That of the call that started it: [`crate::rows::Call::id`].
    pub id: String,
    pub name: String,
    pub how: How,
    /// What it does now, or what became of it.
    pub told: String,
    /// What it does that to, which is code.
    pub code: Option<String>,
    /// Since when it is at work, in milliseconds since 1970, or how many
    /// milliseconds it was.
    pub since: Option<i64>,
    pub took: Option<i64>,
    pub steps: usize,
    pub tokens: u64,
    /// What it thinks with, unless that is as the run does.
    pub model: Option<String>,
    pub effort: Option<String>,
    pub when: When,
}

/// A command that was not over when its agent went on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Command {
    /// That of the call that started it.
    pub id: String,
    /// What it does in a few words, if its agent said.
    pub name: Option<String>,
    /// The command in one line, and all of it.
    pub line: String,
    pub command: String,
    pub how: How,
    pub told: String,
    /// As those of a [`Subagent`].
    pub since: Option<i64>,
    pub took: Option<i64>,
    /// The [`Subagent::id`] of the one that started it, if one did.
    pub by: Option<String>,
    pub when: When,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Pull {
    /// Empty if its agent did not say.
    pub title: String,
    pub repo: String,
    pub number: u64,
    pub url: String,
}

#[derive(Default)]
pub struct Beside {
    subagents: Subagents,
    commands: Commands,
    pulls: Pulls,
    hidden: Hidden,
    /// The commands that still run, each in a line.
    left: Vec<String>,
    /// What was sent of each.
    subagents_sent: BTreeMap<At, Subagent>,
    commands_sent: BTreeMap<At, Command>,
    pulls_sent: Vec<Pull>,
}

impl Beside {
    /// Take in what the run saved at `at`, from its first event on.
    pub fn saved(&mut self, event: &Event, at: Option<i64>) {
        self.subagents.saved(event, at);
        self.commands.saved(event, at, self.subagents.turn());
        self.pulls.saved(event, self.hidden.hidden.len());
        if self.hidden.saved(event) {
            self.subagents.undone(&self.hidden.hidden);
            self.commands.undone(&self.hidden.hidden);
            self.pulls.undone(&self.hidden.hidden);
        }
    }

    /// Take in how the run is listed. Whether that gave a subagent another
    /// name.
    pub fn listed(&mut self, run: &Run) -> bool {
        self.left.clone_from(&run.commands);
        self.subagents.name(&run.subagents)
    }

    /// The subagents that are new or changed since this was last asked: of
    /// all, or `of` this one alone. `at_work` says whether the run is.
    pub fn subagents(&mut self, of: Option<&str>, at_work: bool) -> Option<Vec<Subagent>> {
        let told = |all: Vec<&subagents::Subagent>, when| {
            let these = all
                .into_iter()
                .filter(|one| of.is_none_or(|of| one.call == of));
            let told = these.map(|one| (one.at, Subagent::new(one, when, at_work)));
            told.collect::<Vec<_>>()
        };
        let mut all = told(self.subagents.shown(at_work), When::Now);
        all.extend(told(self.subagents.finished(at_work), When::Before));
        news(all, &mut self.subagents_sent, |one| one.when = When::Gone)
    }

    /// As [`Beside::subagents`], the commands: all, or those of one subagent.
    pub fn commands(&mut self, of: Option<&str>) -> Option<Vec<Command>> {
        let (turn, now) = (self.subagents.turn(), now());
        let told = |all: Vec<(&Ran, State)>, when| {
            let these = all
                .into_iter()
                .filter(|(ran, _)| of.is_none_or(|of| ran.by.as_deref() == Some(of)));
            let told = these.map(|(ran, state)| (ran.at, self.told(ran, &state, when)));
            told.collect::<Vec<_>>()
        };
        let mut all = told(self.commands.shown(&self.left, turn, now), When::Now);
        let before = self.commands.finished(&self.left, turn, now);
        all.extend(told(before, When::Before));
        news(all, &mut self.commands_sent, |one| one.when = When::Gone)
    }

    /// The pull requests, the latest first, if they are others than when this
    /// was last asked.
    pub fn pulls(&mut self) -> Option<Vec<Pull>> {
        let all = self.pulls.shown().map(|one| Pull {
            title: one.title.clone(),
            repo: one.repo.clone(),
            number: one.number,
            url: one.url(),
        });
        let all: Vec<Pull> = all.collect();
        (self.pulls_sent != all).then(|| {
            self.pulls_sent.clone_from(&all);
            all
        })
    }

    /// The command of the call `call`, and what its agent saw it print.
    pub fn command(&self, call: &str) -> Option<(Command, &str)> {
        let (ran, state) = self.commands.get(call, &self.left, now())?;
        Some((self.told(ran, &state, When::Now), ran.seen()))
    }

    fn told(&self, ran: &Ran, state: &State, when: When) -> Command {
        let works = *state == State::Working;
        let by = ran.by.as_ref().and_then(|by| self.subagents.get(by));
        Command {
            id: id(ran.at),
            name: ran.name.as_deref().map(str::to_owned),
            line: ran.line.to_string(),
            command: ran.command.to_string(),
            how: state.into(),
            told: match state {
                State::Working | State::Waiting => "Running".into(),
                State::Done => "Done, exit code 0".into(),
                State::Failed(how) | State::Ended(how) => how.to_string(),
            },
            since: ran.started().filter(|_| works),
            took: ran.took(state, 0).filter(|_| !works),
            by: by.map(|by| id(by.at)),
            when,
        }
    }

    /// Whether the subagent of the call `call` works, in a run that does.
    pub fn works(&self, call: &str) -> bool {
        let one = self.subagents.get(call);
        one.is_some_and(|one| one.state(true) == State::Working)
    }

    /// What the subagent of the call `call` is called.
    pub fn name(&self, call: &str) -> Option<Arc<str>> {
        self.subagents.get(call).map(|one| one.name.clone())
    }

    /// Whether the run's own agent is in a turn.
    pub fn busy(&self) -> bool {
        self.subagents.busy()
    }

    /// How many subagents of a run at work are so too, and since when.
    pub fn at_work(&self) -> (Option<String>, Option<i64>) {
        let all = self.subagents.shown(true).into_iter();
        let states: Vec<_> = all.map(|one| (one.state(true), one.started())).collect();
        let count = |wanted| states.iter().filter(|(state, _)| *state == wanted).count();
        let said = subagents::at_work(count(State::Working), count(State::Waiting));
        let working = states.iter().filter(|(state, _)| *state == State::Working);
        (said, working.filter_map(|(_, started)| *started).min())
    }
}

impl Subagent {
    fn new(one: &subagents::Subagent, when: When, at_work: bool) -> Self {
        let state = one.state(at_work);
        let told = one.told(at_work);
        let works = state == State::Working;
        let choice = one.chosen();
        Self {
            id: id(one.at),
            name: one.name.to_string(),
            how: How::from(&state),
            told: shortened(&told.words),
            code: told.code.map(|code| shortened(&code)),
            since: one.started().filter(|_| works),
            took: one.took(0, at_work).filter(|_| !works),
            steps: one.steps(),
            tokens: one.tokens,
            model: choice.map(|choice| choice.model.clone()),
            effort: choice.and_then(|choice| choice.effort.clone()),
            when,
        }
    }
}

/// Those of `all` that are not as they were `sent`, and then are. What is not
/// there any more is told so once.
fn news<T: Clone + PartialEq>(
    all: Vec<(At, T)>,
    sent: &mut BTreeMap<At, T>,
    gone: impl Fn(&mut T),
) -> Option<Vec<T>> {
    let all: BTreeMap<At, T> = all.into_iter().collect();
    let mut before = std::mem::take(sent);
    let new = all.iter().filter(|(at, one)| before.get(at) != Some(one));
    let mut news: Vec<T> = new.map(|(_, one)| one.clone()).collect();
    before.retain(|at, _| !all.contains_key(at));
    before.values_mut().for_each(gone);
    news.extend(before.into_values());
    *sent = all;
    (!news.is_empty()).then_some(news)
}

/// The call at `at`, as the conversation calls it.
fn id((event, place): At) -> String {
    format!("{}.{place}", event + 1)
}

fn shortened(text: &str) -> String {
    match text.char_indices().nth(LONGEST) {
        Some((end, _)) => format!("{}…", text[..end].trim_end()),
        None => text.to_owned(),
    }
}

/// In milliseconds since 1970.
fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.unwrap_or_default().as_millis() as i64
}
