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
//! their next step. They can stop one alone, and the rest go on. One that
//! ended, however it did, can go on: a new call names it, and starts from all
//! it saved.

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
     refused: say so in your report, and the other agent can ask.";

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

/// What the subagent that the call `id` started was told and did, as it
/// remembers it: first what it went on from, if it did.
pub fn conversation(events: &[Event], id: &str) -> Vec<Event> {
    let ids = chain(events, id);
    let theirs = ids.iter().rev().flat_map(|id| saved(events, id));
    theirs.cloned().collect()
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

/// What the subagent that the call `id` started saved under that call.
fn saved<'a>(events: &'a [Event], id: &str) -> impl Iterator<Item = &'a Event> {
    events.iter().filter_map(move |event| match event {
        Event::Subagent { call_id, event } if call_id == id => Some(&**event),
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
    let mut theirs = saved(events, &call.id).peekable();
    if theirs.peek().is_none() {
        return "The runner stopped before this subagent started. Call it again if it is still \
                wanted."
            .into();
    }
    let how = "The runner stopped before this subagent was done. What it did until then is saved, \
               so it can go on from there."
        .to_owned();
    last_words(
        how,
        &shortened(&theirs.fold(Last::default(), Last::after).said),
    )
}

/// The subagents of a run that the user stopped, by the calls that started
/// them.
pub struct Stops(watch::Sender<Vec<String>>);

impl Default for Stops {
    fn default() -> Self {
        Self(watch::channel(Vec::new()).0)
    }
}

impl Stops {
    pub fn add(&self, calls: impl IntoIterator<Item = String>) {
        self.0.send_modify(|stopped| stopped.extend(calls));
    }

    /// How many there are.
    pub fn count(&self) -> usize {
        self.0.borrow().len()
    }

    /// Return once the one that the call `call_id` started is among them.
    pub async fn wait(&self, call_id: &str) {
        let named = |stopped: &Vec<String>| stopped.iter().any(|id| id == call_id);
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

/// Comes with the report of the subagent that the call `id` started.
pub(crate) fn footer(id: &str) -> String {
    format!("\n\n[The id of this subagent, for `goes_on`: {id}]")
}

/// The run that subagents work for, as they know it.
pub(crate) struct Work {
    /// Its events when they were started.
    events: Vec<Event>,
    /// What the user said and answered, and what the reviewer did, until now.
    said: Mutex<Arc<Vec<Event>>>,
    /// How many messages of the user's the agent knew of when it wrote their
    /// tasks.
    known: usize,
}

impl Work {
    pub(crate) fn new(events: &[Event]) -> Self {
        let said = Vec::from_iter(events.iter().filter(|event| is_said(event)).cloned());
        Self {
            events: events.to_vec(),
            known: messages(&said).count(),
            said: Mutex::new(Arc::new(said)),
        }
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
        Event::Subagent { event, .. } => matches!(**event, Event::Answered { .. }),
        _ => false,
    }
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
}

/// A subagent's conversation, kept by the agent that started it.
pub(crate) struct Kept {
    id: String,
    /// The call that started it.
    call_id: String,
    task: String,
    /// What it did before, if it goes on.
    before: Vec<Event>,
    run: Arc<Work>,
    saves: mpsc::UnboundedSender<Save>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    last: Last,
    outcome: Option<Outcome>,
    /// How many of the user's messages it knows of.
    heard: usize,
}

impl Kept {
    /// The subagent that `call` of the run `run_id` starts.
    pub(crate) fn new(
        run_id: &str,
        call: &Call,
        run: Arc<Work>,
        saves: mpsc::UnboundedSender<Save>,
    ) -> Result<Self> {
        let task = call.arguments["task"].as_str().unwrap_or_default().trim();
        anyhow::ensure!(!task.is_empty(), "give the subagent a task");
        let (first, before) = match goes_on(call) {
            None => (call.id.as_str(), Vec::new()),
            Some(id) => {
                let over = |event: &Event| matches!(event, Event::ToolResult { call_id, .. } if call_id == id);
                let before = conversation(&run.events, id);
                anyhow::ensure!(
                    !before.is_empty() && run.events.iter().any(over),
                    "no subagent {id} ended in this run; leave goes_on out to start a new one"
                );
                (chain(&run.events, id).pop().unwrap_or(id), before)
            }
        };
        Ok(Self {
            id: id(run_id, first),
            call_id: call.id.clone(),
            task: task.to_owned(),
            before,
            state: Mutex::new(State {
                heard: run.known,
                ..State::default()
            }),
            run,
            saves,
        })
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
        let task = Event::user(&self.task);
        self.save(vec![task.clone()], Vec::new()).await?;
        let mut events = self.before.clone();
        events.push(task);
        Ok(events)
    }

    /// What the user wrote to the run since it last looked. One that has
    /// given its report is told nothing more, or that would not be its last
    /// word.
    async fn take_inputs(&self) -> Result<Vec<Event>> {
        let (done, taken) = oneshot::channel();
        let asked = self.saves.send(Save::Inputs { done });
        asked.ok().context("the run is over")?;
        taken.await.context("the run is over")??;
        let said = self.run.said();
        let notes = {
            let mut state = self.state();
            if state.last.ended {
                return Ok(Vec::new());
            }
            let new = messages(&said).skip(state.heard);
            let notes: Vec<Event> = new
                .map(|text| Event::user(format!("{WROTE}{text}")))
                .collect();
            state.heard += notes.len();
            notes
        };
        if !notes.is_empty() {
            self.save(notes.clone(), Vec::new()).await?;
        }
        Ok(notes)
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
        let finished = Event::Finished {
            outcome: outcome.clone(),
        };
        self.state().outcome = Some(outcome);
        self.save(vec![finished], Vec::new()).await?;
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
