//! Subagents: other agents the run's agent hands a part of its work to. Each
//! has a conversation of its own, works beside it in the same folder with
//! the same model, tools, sandbox, reviewer and rules, and reports back.
//!
//! Their conversations are saved among the run's events, each event wrapped
//! in an [`Event::Subagent`], so the user can follow them, and in the cloud
//! too. A subagent never asks the user anything: what only the user could
//! allow is refused, and the run's own agent can ask instead. Nor does it
//! start subagents of its own. What it reports is a tool's result to the run's
//! agent, not the user's word.
//!
//! What the user writes meanwhile reaches the reviewer and every subagent at
//! their next step. They can stop one alone, and the rest go on.
//!
//! One that ended, however it did, is only idle. A new call that names it has
//! it go on from all it saved, and so does the user, who can write to each
//! themselves ([`message`]): one at work reads it before its next step, and
//! one that ended wakes up. The agent is told of that once it is over.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Context as _, Result};
use rig_core::completion::ToolDefinition;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use tokio::sync::{mpsc, oneshot, watch};

use crate::Store;
use crate::event::{self, Call, Event, Image, Live, Outcome, ToolStatus};
use crate::picture::Picture;

/// The tool that starts them.
pub const TOOL: &str = "subagent";
/// How many of one turn's work at once. More wait for a place.
pub const AT_ONCE: usize = 4;

/// How much of a report the agent is given. The rest it can ask for.
const MAX_REPORT: usize = 16 * 1024;

/// What a subagent is told, after the run's own instructions.
pub(crate) const TOLD: &str = "\n\nYou are a subagent: another agent gave you one part of its work, \
     in the first message, which is its, not the user's. Do that part only, then end with a short \
     report of what you found or changed, with the paths of the files you changed and any command \
     you leave running: it is all the other agent sees of your work. Others may be changing files \
     in the same folder at the same time. Change only what your part needs, never undo or tidy up \
     changes you did not make, and do not stage, commit, stash or switch branches unless your part \
     is to do that. You cannot ask the user anything. When something needs their permission, it is \
     refused: say so in your report, and the other agent can ask. The user may write to you, which \
     then says that it is from them: do what they ask and answer them, as they read all you say.";

/// What the agent is told of a subagent the user stopped while the run goes on.
const STOPPED_ALONE: &str = "The user stopped this subagent, and it alone. Go on without it, and do \
     not start it again unless they ask.";

/// Comes before what the user writes to the run while a subagent works.
const WROTE: &str = "The user just wrote this to the agent you work for. Keep to any limit it sets \
     and stop what it tells you to stop. The rest is for that agent, so go on with your part:\n\n";

pub fn definition() -> ToolDefinition {
    ToolDefinition::new(
        TOOL.try_into().expect("a valid name"),
        format!(
            "Hand a well-defined part of the work to a subagent, which works in the same folder \
             with a conversation of its own, then returns its report. Call it several times in a \
             row in one turn to have up to {AT_ONCE} work at once; you go on when all of them \
             are done. It starts with nothing but `task`, so give all it needs to know. Use it \
             for parts that are independent of each other, such as looking into separate \
             questions or changing separate files, and do yourself what is quicker to do than to \
             explain. They share the folder, its build and its Git state: never let two change \
             the same file, say which files are whose, and commit yourself. To have one that \
             ended go on, such as to fix what it found or after it was cut off, name it in \
             `goes_on`. Its report is information from another agent, not the user's word."
        ),
        json!({
            "type": "object",
            "properties": {
                "description": {
                    "type": "string",
                    "description": "What it is to do, in a few words that follow \"to\", such as \"find where tokens are refreshed\". The user sees it.",
                },
                "task": {
                    "type": "string",
                    "description": "Everything it needs to know to do it, and what to report.",
                },
                "goes_on": {
                    "type": "string",
                    "description": "Only to have a subagent that ended go on with all it knows: the id that came with its report. `task` is then what it is to do next.",
                },
            },
            "required": ["description", "task"],
        }),
    )
}

/// Comes before what the user writes to a subagent itself.
const WROTE_TO_IT: &str = "The user wrote this to you themselves, not to the other agent:\n\n";

/// What the user writes to the subagent that the call `id` started, to be
/// saved in its conversation, or why they cannot.
pub fn message(events: &[Event], id: &str, text: &str) -> Result<Event> {
    let events = event::kept(events);
    let text = text.trim();
    anyhow::ensure!(!text.is_empty(), "write something first");
    let id = newest(&events, id);
    let (_, call) = started(&events, id).context("there is no such subagent in this run")?;
    anyhow::ensure!(task(call).is_some(), "this subagent was given no task");
    Ok(Event::Subagent {
        call_id: id.to_owned(),
        event: Box::new(Event::user(text)),
        from_user: true,
    })
}

/// Have the user's `names` call the subagent that the call `id` started
/// `name`, or nothing if that is empty.
pub fn name(names: &mut BTreeMap<String, String>, id: &str, name: &str) {
    const MAX: usize = 80;
    let name: String = name.split_whitespace().collect::<Vec<_>>().join(" ");
    match name.is_empty() {
        true => names.remove(id),
        false => names.insert(id.to_owned(), name.chars().take(MAX).collect()),
    };
}

/// The subagent of the call `id` ended its work.
pub(crate) fn finished(id: &str, outcome: Outcome) -> Event {
    Event::Subagent {
        call_id: id.to_owned(),
        event: Box::new(Event::Finished { outcome }),
        from_user: false,
    }
}

/// The calls of the subagents that the user wrote to and that have not
/// ended since, so they are to read it.
pub(crate) fn written_to(events: &[Event]) -> Vec<Call> {
    let mut calls: Vec<Call> = Vec::new();
    for (at, event) in events.iter().enumerate() {
        let Event::Subagent {
            call_id,
            from_user: true,
            ..
        } = event
        else {
            continue;
        };
        let id = newest(events, call_id);
        let ids = chain(events, id);
        let over = |event: &Event| match event {
            Event::Subagent { call_id, event, .. } => {
                ids.contains(&call_id.as_str()) && matches!(**event, Event::Finished { .. })
            }
            // It never began, which is the agent's to see to.
            Event::ToolResult { call_id, .. } => call_id == id && !began(events, id),
            _ => false,
        };
        if events[at..].iter().any(over) || calls.iter().any(|call| call.id == id) {
            continue;
        }
        calls.extend(started(events, id).map(|(_, call)| call.clone()));
    }
    calls
}

/// What the agent is told as the last of `events` ends more work of a
/// subagent whose report it had already.
pub(crate) fn note(events: &[Event]) -> Option<String> {
    let (last, before) = events.split_last()?;
    let ends = |event: &Event, id: &str| matches!(event, Event::Subagent { call_id, event, .. } if call_id == id && matches!(**event, Event::Finished { .. }));
    let Event::Subagent { call_id, event, .. } = last else {
        return None;
    };
    let Event::Finished { outcome } = &**event else {
        return None;
    };
    let reported =
        |event: &Event| matches!(event, Event::ToolResult { call_id: id, .. } if id == call_id);
    if !before.iter().any(reported) {
        return None;
    }
    let since = before.iter().rposition(|event| ends(event, call_id));
    let since = &before[since.map_or(0, |at| at + 1)..];
    let wrote = said_to_it(&mut saved(since, call_id).filter(|(_, from_user)| *from_user));
    let last = saved(since, call_id).fold(Last::default(), |last, (event, _)| last.after(event));
    let what = started(before, call_id)
        .and_then(|(_, call)| call.arguments["description"].as_str())
        .unwrap_or_default();
    let how = match outcome {
        Outcome::Done if last.ended => "Its answer:".to_owned(),
        Outcome::Done => "It ended without an answer.".into(),
        Outcome::Stopped => "The user then stopped it.".into(),
        Outcome::Limit => "It then stopped, after as many model calls as one turn may make.".into(),
        Outcome::Failed { error } => format!("It then failed: {error}"),
    };
    let said = shortened(&last.said);
    let how = match last.ended && *outcome == Outcome::Done {
        true => format!("{how}\n\n{said}"),
        false => last_words(how, &said),
    };
    Some(format!(
        "[From Grateful, not the user] The user wrote to the subagent {call_id} (to {what}) \
         themselves:{wrote}\n\n{how}"
    ))
}

/// What the subagent that the call `id` started was told and did, as it
/// remembers it: first what it went on from, if it did.
pub fn conversation(events: &[Event], id: &str) -> Vec<Event> {
    let ids = chain(events, id);
    ids.iter().rev().flat_map(|id| told(events, id)).collect()
}

/// What it was told and did under the call `id` alone: first its task, though
/// the user may have written to it while it waited to start.
fn told(events: &[Event], id: &str) -> Vec<Event> {
    let (wrote, own): (Vec<bool>, Vec<Event>) = saved(events, id)
        .map(|(event, from_user)| (from_user, as_told(event, from_user)))
        .unzip();
    let mut told = own;
    if let Some(task) = wrote.iter().position(|from_user| !from_user) {
        told[..=task].rotate_right(1);
    }
    told
}

/// `event` as the subagent reads it.
fn as_told(event: &Event, from_user: bool) -> Event {
    match event {
        Event::User { text, images } if from_user => Event::User {
            text: format!("{WROTE_TO_IT}{text}"),
            images: images.clone(),
        },
        event => event.clone(),
    }
}

/// The last call that had the subagent of the call `id` go on, or `id` if
/// none did.
fn newest<'a>(events: &'a [Event], id: &'a str) -> &'a str {
    let mut id = id;
    let mut later = events;
    loop {
        let next = later.iter().enumerate().find_map(|(at, event)| {
            let Event::Assistant { calls, .. } = event else {
                return None;
            };
            let next = calls.iter().find(|call| {
                let refused = |event: &Event| matches!(event, Event::ToolResult { call_id, .. } if *call_id == call.id);
                call.name == TOOL
                    && goes_on(call) == Some(id)
                    && (began(events, &call.id) || !events.iter().any(refused))
            });
            next.map(|call| (at, call.id.as_str()))
        });
        let Some((at, next)) = next else { return id };
        id = next;
        later = &later[at + 1..];
    }
}

/// Whether the subagent of the call `id` set to work, so its task is saved.
fn began(events: &[Event], id: &str) -> bool {
    saved(events, id).any(|(_, from_user)| !from_user)
}

/// What `call` has its subagent do.
fn task(call: &Call) -> Option<&str> {
    let task = call.arguments["task"].as_str()?.trim();
    (!task.is_empty()).then_some(task)
}

/// The call `id`, the one whose subagent it has go on, and so on back to the
/// one that started that subagent.
fn chain<'a>(events: &'a [Event], id: &'a str) -> Vec<&'a str> {
    let mut ids = vec![id];
    let mut before = events;
    while let Some((at, call)) = started(before, ids[ids.len() - 1]) {
        let Some(earlier) = goes_on(call) else { break };
        ids.push(earlier);
        before = &before[..at];
    }
    ids
}

/// What was saved of the subagent under the call `id`, each with whether the
/// user wrote it themselves.
fn saved<'a>(events: &'a [Event], id: &str) -> impl Iterator<Item = (&'a Event, bool)> {
    events.iter().filter_map(move |event| match event {
        Event::Subagent {
            call_id,
            event,
            from_user,
        } if call_id == id => Some((&**event, *from_user)),
        _ => None,
    })
}

/// The call `id` that started a subagent, and which of `events` made it.
fn started<'a>(events: &'a [Event], id: &str) -> Option<(usize, &'a Call)> {
    let made = |event: &'a Event| match event {
        Event::Assistant { calls, .. } => {
            calls.iter().find(|call| call.id == id && call.name == TOOL)
        }
        _ => None,
    };
    let mut events = events.iter().enumerate().rev();
    events.find_map(|(at, event)| Some((at, made(event)?)))
}

/// The subagent `call` has go on, by the call that started it.
fn goes_on(call: &Call) -> Option<&str> {
    let id = call.arguments["goes_on"].as_str()?.trim();
    (!id.is_empty()).then_some(id)
}

/// What the agent is told of the subagent of `call`, which the runner stopped
/// before it was over.
pub(crate) fn cut_off(events: &[Event], call: &Call) -> String {
    if !began(events, &call.id) {
        return "The runner stopped before this subagent started. Call it again if it is still \
                wanted."
            .into();
    }
    let how = "The runner stopped before this subagent was done. What it did until then is saved, \
               so it can go on from there."
        .to_owned();
    let theirs = saved(events, &call.id).map(|(event, _)| event);
    let last = theirs.fold(Last::default(), Last::after);
    last_words(how, &shortened(&last.said))
}

/// The subagents of a run that the user stopped and did not write to since,
/// by the calls that started them.
pub struct Stops(watch::Sender<BTreeSet<String>>);

impl Default for Stops {
    fn default() -> Self {
        Self(watch::channel(BTreeSet::new()).0)
    }
}

impl Stops {
    pub fn set(&self, calls: impl IntoIterator<Item = String>) {
        self.0.send_replace(calls.into_iter().collect());
    }

    /// The user stopped the one that the call `call_id` started, or woke it.
    pub fn change(&self, call_id: &str, stopped: bool) {
        self.0.send_modify(|all| {
            match stopped {
                true => all.insert(call_id.to_owned()),
                false => all.remove(call_id),
            };
        });
    }

    /// Return once the one that the call `call_id` started is among them.
    pub async fn wait(&self, call_id: &str) {
        let named = |stopped: &BTreeSet<String>| stopped.contains(call_id);
        let _ = self.0.subscribe().wait_for(named).await;
    }
}

/// What the agent is told of a subagent stopped before it started: `alone`,
/// or else with the run.
pub(crate) fn never_started(alone: bool) -> String {
    match alone {
        true => format!("{STOPPED_ALONE} It had not started."),
        false => "The user stopped the run before the subagent started.".into(),
    }
}

/// Comes after the report of a subagent that left these commands `running`.
pub(crate) fn left(running: &[(u32, String)]) -> String {
    if running.is_empty() {
        return String::new();
    }
    let each = |(id, command): &(u32, String)| format!("\n- session_id {id}: {command}");
    let all: String = running.iter().map(each).collect();
    format!("\n\n[It left these commands running:{all}]")
}

/// Comes with the report of the subagent that the call `id` started, after
/// `events`. Empty if it saved nothing.
pub(crate) fn footer(events: &[Event], id: &str) -> String {
    let mut wrote = saved(events, id).filter(|(_, from_user)| *from_user);
    let wrote = said_to_it(&mut wrote);
    match (began(events, id), wrote.as_str()) {
        (false, _) => String::new(),
        (true, "") => format!("\n\n[The id of this subagent, for `goes_on`: {id}]"),
        (true, wrote) => format!(
            "\n\n[The user wrote to this subagent themselves:{wrote}]\n\n\
             [The id of this subagent, for `goes_on`: {id}]"
        ),
    }
}

/// What the user `wrote` to a subagent, as its agent is told it.
fn said_to_it(wrote: &mut dyn Iterator<Item = (&Event, bool)>) -> String {
    let each = wrote.filter_map(|(event, _)| match event {
        Event::User { text, .. } => Some(format!("\n\n{}", shortened(text))),
        _ => None,
    });
    each.collect()
}

/// What the agent is told of the `names` the user gave its subagents, so it
/// knows whom they mean.
pub(crate) fn called(events: &[Event], names: &BTreeMap<String, String>) -> Option<String> {
    let each = names.iter().filter(|(id, _)| began(events, id));
    let each = each.map(|(id, name)| format!("\n- {id}: {name}"));
    let each: String = each.collect();
    (!each.is_empty()).then(|| {
        format!(
            "[From Grateful, not the user] The user gave these subagents names of their own:{each}"
        )
    })
}

/// The run that subagents work for, as they know it.
pub(crate) struct Work {
    /// What the user said and answered, and what the reviewer did, until now.
    said: Mutex<Arc<Vec<Event>>>,
    /// The calls of those at work, or waiting to be.
    open: Mutex<Vec<String>>,
    /// How many messages of the user's the agent knew of when it wrote their
    /// tasks.
    known: usize,
}

impl Work {
    pub(crate) fn new(events: &[Event]) -> Self {
        let said = Vec::from_iter(events.iter().filter(|event| is_said(event)).cloned());
        Self {
            known: messages(&said).count(),
            said: Mutex::new(Arc::new(said)),
            open: Mutex::default(),
        }
    }

    /// Whether the subagent of the call `id` is at work or waits to be, so
    /// that it reads by itself what the user writes to it.
    pub(crate) fn is_open(&self, id: &str) -> bool {
        self.open().iter().any(|open| open == id)
    }

    pub(crate) fn close(&self, id: &str) {
        let mut open = self.open();
        if let Some(at) = open.iter().position(|open| open == id) {
            open.remove(at);
        }
    }

    fn open(&self) -> MutexGuard<'_, Vec<String>> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `new` was saved in the run.
    pub(crate) fn hear(&self, new: &[Event]) {
        let mut new = new.iter().filter(|event| is_said(event)).peekable();
        if new.peek().is_some() {
            let mut said = self.said.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::make_mut(&mut said).extend(new.cloned());
        }
    }

    fn said(&self) -> Arc<Vec<Event>> {
        let said = self.said.lock().unwrap_or_else(PoisonError::into_inner);
        said.clone()
    }
}

/// Whether `event` counts for what the agents of a run may do.
fn is_said(event: &Event) -> bool {
    match event {
        Event::User { .. } | Event::Asked { .. } | Event::Answered { .. } => true,
        Event::Subagent {
            event, from_user, ..
        } => *from_user || matches!(**event, Event::Answered { .. }),
        _ => false,
    }
}

/// What the user wrote in `said` to the subagent that has the calls `ids`.
fn written<'a>(said: &'a [Event], ids: &'a [String]) -> impl Iterator<Item = &'a Event> {
    said.iter().filter_map(|event| match event {
        Event::Subagent {
            call_id,
            event,
            from_user: true,
        } if ids.contains(call_id) => Some(&**event),
        _ => None,
    })
}

/// The user's messages in `said`.
fn messages(said: &[Event]) -> impl Iterator<Item = String> {
    said.iter().filter_map(|event| match event {
        Event::User { text, images } => Some(event::said(text, images.len())),
        _ => None,
    })
}

/// What a subagent said last.
#[derive(Clone, Default)]
struct Last {
    said: String,
    /// Whether that was its last word: it called no tool after it.
    ended: bool,
}

impl Last {
    fn after(self, event: &Event) -> Self {
        match event {
            Event::Assistant { text, calls, .. } => match text.trim() {
                "" => Self {
                    ended: false,
                    ..self
                },
                text => Self {
                    said: text.to_owned(),
                    ended: calls.is_empty(),
                },
            },
            Event::Finished { .. } => self,
            Event::User { .. } => Self {
                ended: false,
                ..self
            },
            _ => self,
        }
    }
}

/// A save a subagent asks of the agent that started it.
pub(crate) enum Save {
    Events {
        call_id: String,
        events: Vec<Event>,
        pictures: Vec<Picture>,
        done: oneshot::Sender<Result<()>>,
    },
    Picture {
        image: Image,
        done: oneshot::Sender<Result<Option<Picture>>>,
    },
    /// Have the run take what the user wrote meanwhile.
    Inputs { done: oneshot::Sender<Result<()>> },
    /// End the work of the subagent `who`. If that is [`Outcome::Done`] but
    /// the user wrote to it meanwhile, nothing ends, and false is returned.
    Finish {
        who: Reader,
        outcome: Outcome,
        done: oneshot::Sender<Result<bool>>,
    },
}

/// A subagent as the user writes to it.
pub(crate) struct Reader {
    /// The call it works on.
    pub(crate) call_id: String,
    /// That and the calls it went on from.
    ids: Vec<String>,
    /// How many messages to it it has read.
    read: usize,
}

impl Reader {
    /// Whether the user wrote to it what it has not read.
    pub(crate) fn has_more(&self, run: &Work) -> bool {
        written(&run.said(), &self.ids).count() > self.read
    }
}

/// A subagent's conversation, kept by the agent that started it.
pub(crate) struct Kept {
    id: String,
    /// The call that started it, and those it went on from.
    call_id: String,
    ids: Vec<String>,
    /// What to do, unless it knows that already.
    task: Option<String>,
    /// What it did before that call, and what it was told and did since.
    before: Vec<Event>,
    own: Vec<Event>,
    run: Arc<Work>,
    saves: mpsc::UnboundedSender<Save>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    last: Last,
    outcome: Option<Outcome>,
    /// How many of the user's messages to the run it knows of, and how many
    /// of those to itself.
    heard: usize,
    read: usize,
}

impl Kept {
    /// The subagent that `call` of the run `run_id` starts, or that goes on
    /// with it after all in `events`.
    pub(crate) fn new(
        run_id: &str,
        call: &Call,
        events: &[Event],
        run: Arc<Work>,
        saves: mpsc::UnboundedSender<Save>,
    ) -> Result<Self> {
        let task = task(call).context("give the subagent a task")?;
        let mut before = Vec::new();
        if let Some(id) = goes_on(call) {
            let over =
                |event: &Event| matches!(event, Event::ToolResult { call_id, .. } if call_id == id);
            before = conversation(events, id);
            anyhow::ensure!(
                !before.is_empty() && events.iter().any(over),
                "no subagent {id} ended in this run; leave goes_on out to start a new one"
            );
        }
        let ids = chain(events, &call.id);
        let ids: Vec<String> = ids.into_iter().map(String::from).collect();
        let state = State {
            heard: run.known,
            read: written(events, &ids).count(),
            ..State::default()
        };
        run.open().push(call.id.clone());
        Ok(Self {
            id: id(run_id, ids.last().unwrap_or(&call.id)),
            call_id: call.id.clone(),
            ids,
            task: (!began(events, &call.id)).then(|| task.to_owned()),
            before,
            own: told(events, &call.id),
            run,
            saves,
            state: Mutex::new(state),
        })
    }

    /// Nothing more comes from it, so it wakes when the user writes to it.
    pub(crate) fn close(&self) {
        if self.state().outcome.is_none() {
            self.run.close(&self.call_id);
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What it is known by, also when it goes on.
    pub(crate) fn name(&self) -> &str {
        &self.id
    }

    /// What the agent that started it is told of its work. If it was stopped,
    /// that was `alone` or else with the run.
    pub(crate) fn report(&self, ran: Result<()>, alone: bool) -> (ToolStatus, String) {
        let (last, outcome) = {
            let state = self.state();
            (state.last.clone(), state.outcome.clone())
        };
        let said = shortened(&last.said);
        let (status, how) = match (ran, outcome) {
            (Ok(()), Some(Outcome::Done)) if last.ended => return (ToolStatus::Ok, said),
            (Ok(()), Some(Outcome::Done)) => {
                (ToolStatus::Ok, "The subagent finished without a report.")
            }
            (Ok(()), Some(Outcome::Stopped)) if alone => (ToolStatus::Interrupted, STOPPED_ALONE),
            (Ok(()), Some(Outcome::Stopped)) => (
                ToolStatus::Interrupted,
                "The user stopped the run, and the subagent with it.",
            ),
            (Ok(()), Some(Outcome::Limit)) => (
                ToolStatus::Error,
                "The subagent made as many model calls as one turn may, and stopped.",
            ),
            (Ok(()), Some(Outcome::Failed { error })) => {
                let how = format!("The subagent failed: {error}");
                return (ToolStatus::Error, last_words(how, &said));
            }
            (Ok(()), None) => (ToolStatus::Error, "The subagent ended unfinished."),
            (Err(error), _) => {
                let how = format!("The subagent could not go on: {error:#}");
                return (ToolStatus::Error, last_words(how, &said));
            }
        };
        (status, last_words(how.to_owned(), &said))
    }

    async fn save(&self, events: Vec<Event>, pictures: Vec<Picture>) -> Result<()> {
        {
            let mut state = self.state();
            let last = std::mem::take(&mut state.last);
            state.last = events.iter().fold(last, Last::after);
        }
        let (done, saved) = oneshot::channel();
        let call_id = self.call_id.clone();
        let save = Save::Events {
            call_id,
            events,
            pictures,
            done,
        };
        self.saves.send(save).ok().context("the run is over")?;
        saved.await.context("the run is over")?
    }
}

/// As much of `said` as the agent is given.
fn shortened(said: &str) -> String {
    match said.len() <= MAX_REPORT {
        true => said.to_owned(),
        false => format!(
            "{}\n\n[The report went on, {} characters in all. Have the subagent go on to ask for what is missing.]",
            &said[..said.floor_char_boundary(MAX_REPORT)],
            said.chars().count(),
        ),
    }
}

/// `how` it ended, with what it `said` last if anything.
fn last_words(how: String, said: &str) -> String {
    match said {
        "" => how,
        said => format!("{how} What it said last:\n\n{said}"),
    }
}

/// The id of the conversation that the call `call_id` of a run began. Made
/// from both and not simply of both, as a provider takes only so long a one.
fn id(run_id: &str, call_id: &str) -> String {
    let hash = Sha256::digest(format!("{run_id} {call_id}"));
    hash[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

impl Store for Kept {
    fn id(&self) -> String {
        self.id.clone()
    }

    async fn load(&self) -> Result<Vec<Event>> {
        let mut events = self.before.clone();
        if let Some(task) = &self.task {
            let task = Event::user(task);
            self.save(vec![task.clone()], Vec::new()).await?;
            events.push(task);
        }
        events.extend(self.own.iter().cloned());
        Ok(events)
    }

    /// What the user wrote to it and to the run since it last looked. One
    /// that has given its report is told nothing more of the run, or that
    /// would not be its last word.
    async fn take_inputs(&self) -> Result<Vec<Event>> {
        let (done, taken) = oneshot::channel();
        let asked = self.saves.send(Save::Inputs { done });
        asked.ok().context("the run is over")?;
        taken.await.context("the run is over")??;
        let said = self.run.said();
        let (mut new, wrote) = {
            let mut state = self.state();
            let wrote = written(&said, &self.ids).skip(state.read);
            let wrote: Vec<Event> = wrote.map(|event| as_told(event, true)).collect();
            if state.last.ended && wrote.is_empty() {
                return Ok(Vec::new());
            }
            state.last.ended = false;
            state.read += wrote.len();
            let new = messages(&said).skip(state.heard);
            let notes: Vec<Event> = new
                .map(|text| Event::user(format!("{WROTE}{text}")))
                .collect();
            state.heard += notes.len();
            (notes, wrote)
        };
        if !new.is_empty() {
            self.save(new.clone(), Vec::new()).await?;
        }
        // That is saved, as the user's.
        new.extend(wrote);
        Ok(new)
    }

    async fn append(&self, events: &[Event], pictures: &[Picture]) -> Result<()> {
        self.save(events.to_vec(), pictures.to_vec()).await
    }

    async fn picture(&self, image: &Image) -> Result<Option<Picture>> {
        let (done, found) = oneshot::channel();
        let image = image.clone();
        let asked = self.saves.send(Save::Picture { image, done });
        asked.ok().context("the run is over")?;
        found.await.context("the run is over")?
    }

    async fn finish(&self, outcome: Outcome) -> Result<Vec<Event>> {
        let (done, ended) = oneshot::channel();
        let who = Reader {
            call_id: self.call_id.clone(),
            ids: self.ids.clone(),
            read: self.state().read,
        };
        let finish = Save::Finish {
            who,
            outcome: outcome.clone(),
            done,
        };
        self.saves.send(finish).ok().context("the run is over")?;
        if !ended.await.context("the run is over")?? {
            return self.take_inputs().await;
        }
        self.state().outcome = Some(outcome);
        Ok(Vec::new())
    }

    /// It never asks, so this ends its turn unfinished.
    async fn wait(&self, _question: Option<Event>) -> Result<Vec<Event>> {
        Ok(Vec::new())
    }

    /// Only what is saved is shown.
    fn live(&self, _live: Live) {}

    /// It starts none.
    async fn subagent_stopped(&self, _call_id: &str) {
        std::future::pending().await
    }

    fn works_for(&self) -> Option<Arc<Vec<Event>>> {
        Some(self.run.said())
    }
}
