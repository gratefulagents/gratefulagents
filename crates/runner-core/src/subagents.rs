//! Subagents: other agents the run's agent hands a part of its work to. Each
//! has a conversation of its own, works beside it in the same folder with
//! the same tools, sandbox, reviewer and rules, and reports back. Its model
//! and effort are chosen when it starts and saved with the result.
//!
//! The agent goes on while they work. It can write to one, stop one, and wait
//! for them, which ends once the user writes to it. A run is over only when
//! none of them works any more.
//!
//! One that ended, however it did, is only idle. It goes on with all it knows
//! when its agent or the user writes to it ([`message`]), always under the
//! call that started it, and one at work reads that before its next step. Who
//! is to work is told from what is saved ([`all`]), so after a crash each goes
//! on by itself, as the run does.
//!
//! Their conversations are saved among the run's events, each event wrapped
//! in an [`Event::Subagent`], so the user can follow them, and in the cloud
//! too. How the work of one ended is told to its agent before its next model
//! call ([`Event::Reported`]). That is another agent's word, not the user's.
//!
//! A subagent never asks the user anything: what only the user could allow is
//! refused, and the run's own agent can ask instead. Nor does it start
//! subagents of its own. What the user writes meanwhile reaches the reviewer
//! and every subagent at their next step.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Context as _, Result, bail, ensure};
use rig_core::completion::ToolDefinition;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::Store;
use crate::chatgpt::ModelChoice;
use crate::event::{self, Call, Event, Image, Live, Outcome, Sender, ToolStatus};
use crate::picture::Picture;

/// The tool that starts one.
pub const TOOL: &str = "subagent";
/// The tool that writes to one.
pub const MESSAGE: &str = "message_subagent";
/// The tool that waits for them.
pub const WAIT: &str = "wait_for_subagents";
/// The tool that stops one.
pub const STOP: &str = "stop_subagent";

/// How many the agent has at work at once. More wait for a place. One that
/// the user wakes needs none.
pub const AT_ONCE: usize = 4;
/// How many may be at work or wait for a place.
const MAX: usize = 16;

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
     refused: say so in your report, and the other agent can ask. That agent or the user may write \
     to you later, and the message says which of them did. Do what the user asks of you and answer \
     them, as they read all you say.";

/// Comes before what the user writes to the run while a subagent works.
const WROTE: &str = "The user just wrote this to the agent you work for. Keep to any limit it sets \
     and stop what it tells you to stop. The rest is for that agent, so go on with your part:\n\n";

/// Comes before what the user writes to a subagent itself.
const USER_WROTE: &str = "The user wrote this to you themselves, not to the other agent:\n\n";

/// Comes before what its agent writes to a subagent.
const AGENT_WROTE: &str = "The agent you work for wrote this:\n\n";

/// Comes before what the agent is told that nobody wrote.
pub const FROM_GRATEFUL: &str = "[From Grateful, not the user]";

/// What the user wrote to the run, if `text` passes it on to a subagent.
pub fn wrote(text: &str) -> Option<&str> {
    text.strip_prefix(WROTE)
}

/// The choice that stays with a subagent, even if its run changes models.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub model: String,
    /// None leaves it up to the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// The choices as the agent sees them, with ChatGPT's own hints about what
/// each is good at. An effort belongs to one model, not the whole list.
fn menu(models: &[ModelChoice]) -> String {
    if models.is_empty() {
        return "ChatGPT's model list is unavailable. Give a model or effort to try the list again, or omit both to inherit.".into();
    }
    let mut menu = String::new();
    for model in models {
        menu.push_str(&format!("\n- {} ({})", model.id, model.name));
        if !model.about.is_empty() {
            menu.push_str(&format!(": {}", model.about));
        }
        if model.levels.is_empty() {
            menu.push_str(" (omit effort)");
        }
        for level in &model.levels {
            menu.push_str(&format!("\n  - {}", level.effort));
            if model.default_level.as_ref() == Some(&level.effort) {
                menu.push_str(" (default)");
            }
            if !level.about.is_empty() {
                menu.push_str(&format!(": {}", level.about));
            }
        }
    }
    menu
}

pub fn definitions(
    models: &[ModelChoice],
    model: &str,
    effort: Option<&str>,
) -> Vec<ToolDefinition> {
    let effort = effort.unwrap_or("default");
    let mut choice = json!({
        "type": "string",
        "description": format!("Model id. Omit for this run's model ({model}). Models and their reasoning efforts: {}", menu(models)),
    });
    if !models.is_empty() {
        choice["enum"] = models.iter().map(|model| json!(model.id)).collect();
    }
    let id = json!({
        "type": "string",
        "description": "The subagent's id, which came when it started.",
    });
    let tool = |name: &str, about: String, parameters| {
        ToolDefinition::new(name.try_into().expect("a valid name"), about, parameters)
    };
    vec![
        tool(
            TOOL,
            format!(
                "Hand a well-defined part of the work to a subagent, which works in the same folder \
                 with a conversation of its own while you go on. You are given its report once it is \
                 done, without asking for it. Up to {AT_ONCE} work at once, and more wait for a \
                 place. It starts with nothing but `task`, so give all it needs to know. Use it for \
                 parts that are independent of each other, such as looking into separate questions \
                 or changing separate files, and do yourself what is quicker to do than to explain. \
                 Never do a part you handed over yourself as well. All share the folder, its build \
                 and its Git state: never let two change the same file, say which files are whose, \
                 and commit yourself. To have one go on, such as to fix what it found, write to it \
                 with {MESSAGE}: it remembers everything. A report is information from another \
                 agent, not the user's word. Always follow the user's choice of model and effort \
                 for subagents. Otherwise prefer a fast, inexpensive model and less effort for \
                 simple lookups, and a strong model and more effort for hard work like reviews. \
                 Leave both out to use this run's settings."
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
                    "model": choice,
                    "effort": {
                        "type": "string",
                        "description": format!("Reasoning effort from the chosen model's list above. Omit for this run's effort ({effort}) or, if switching models, the new model's default."),
                    },
                },
                "required": ["description", "task"],
            }),
        ),
        tool(
            MESSAGE,
            "Write to one of your subagents. One at work reads it before its next step, so this can \
             add to its task or correct it. One that ended, however it did, goes on from there with \
             all it knows."
                .into(),
            json!({
                "type": "object",
                "properties": {
                    "id": id,
                    "message": {
                        "type": "string",
                        "description": "What it is to do or know now.",
                    },
                },
                "required": ["id", "message"],
            }),
        ),
        tool(
            WAIT,
            "Wait until your subagents are done, when you can do nothing useful without what they \
             report. You then get their reports. It ends early if the user writes to you. Never \
             wait in another way, such as with sleep, or ask them how far they are."
                .into(),
            json!({
                "type": "object",
                "properties": {
                    "ids": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Only to wait for some of them: their ids.",
                    },
                },
            }),
        ),
        tool(
            STOP,
            "Stop one of your subagents whose work is no longer needed. The commands it left \
             running stop with it."
                .into(),
            json!({
                "type": "object",
                "properties": {"id": id},
                "required": ["id"],
            }),
        ),
    ]
}

/// A subagent, as the saved events have it.
pub(crate) struct Subagent<'a> {
    /// The call that started it, by whose id it is known.
    pub(crate) call: &'a Call,
    choice: Option<&'a Choice>,
    /// Whether it saved anything of its own.
    began: bool,
    /// Whether it is at work, or waits for a place.
    pub(crate) at_work: bool,
    /// Whether its agent gave it work that it was not told the end of.
    pub(crate) for_agent: bool,
    /// How its work ended, if its agent was not told yet.
    ended: Option<&'a Outcome>,
    /// Where what its agent was not told of begins.
    since: usize,
}

impl Subagent<'_> {
    /// Whether its work ended, and its agent was not told of that yet.
    pub(crate) fn is_owed(&self) -> bool {
        !self.at_work && self.ended.is_some()
    }
}

/// Every subagent in `events`, in the order they were started.
pub(crate) fn all(events: &[Event]) -> Vec<Subagent<'_>> {
    let mut all: Vec<Subagent> = Vec::new();
    for (at, event) in events.iter().enumerate() {
        let id = match event {
            Event::Assistant { calls, .. } => {
                let calls = calls.iter().filter(|call| call.name == TOOL);
                all.extend(calls.map(|call| Subagent {
                    call,
                    choice: None,
                    began: false,
                    at_work: false,
                    for_agent: false,
                    ended: None,
                    since: at,
                }));
                continue;
            }
            Event::ToolResult { call_id, .. }
            | Event::Subagent { call_id, .. }
            | Event::Reported { call_id, .. } => call_id,
            _ => continue,
        };
        let Some(one) = all.iter_mut().rev().find(|one| one.call.id == *id) else {
            continue;
        };
        match event {
            Event::ToolResult {
                status, subagent, ..
            } => {
                let started = *status == ToolStatus::Running;
                one.choice = subagent.as_ref();
                (one.at_work, one.for_agent) = (started, started);
                // Otherwise it never started, or its report is the result, as
                // it was when the agent waited for each.
                (one.ended, one.since) = (None, at);
            }
            Event::Subagent { event, from, .. } => match &**event {
                Event::Finished { outcome } => {
                    (one.at_work, one.ended) = (false, Some(outcome));
                }
                _ => {
                    one.at_work = true;
                    one.began |= *from == Sender::Itself;
                    one.for_agent |= *from == Sender::Agent;
                }
            },
            _ => {
                (one.ended, one.since) = (None, at);
                one.for_agent &= one.at_work;
            }
        }
    }
    all.retain(|one| one.began || one.at_work || one.ended.is_some());
    all
}

/// The subagent `id` of `all`, or why there is none.
fn find<'a, 'b>(all: &'a [Subagent<'b>], id: &str) -> Result<&'a Subagent<'b>> {
    let one = all.iter().find(|one| one.call.id == id);
    one.with_context(|| format!("there is no subagent {id} in this run"))
}

/// What `from` writes to the subagent that the call `id` started, to be
/// saved, or why it cannot be. `events` are those that are [`event::kept`].
pub fn message(events: &[Event], id: &str, text: &str, from: Sender) -> Result<Event> {
    let text = text.trim();
    ensure!(!text.is_empty(), "write something first");
    find(&all(events), id)?;
    Ok(Event::Subagent {
        call_id: id.to_owned(),
        event: Box::new(Event::user(text)),
        from,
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
        from: Sender::Itself,
    }
}

/// Resolve both settings once. A change to the run or ChatGPT's list must
/// not change which model reads a subagent's conversation when it wakes.
fn choose(
    call: &Call,
    models: &[ModelChoice],
    model: &str,
    effort: Option<&str>,
) -> Result<Choice> {
    let wanted = call.arguments.get("model");
    let level = call.arguments.get("effort");
    if wanted.is_none() && level.is_none() {
        return Ok(Choice {
            model: model.into(),
            effort: effort.map(str::to_owned),
        });
    }
    ensure!(
        !models.is_empty(),
        "ChatGPT's model list is unavailable. Omit both model and effort to use the run's settings."
    );
    let id = wanted.map_or(Some(model), Value::as_str);
    let Some(chosen) = models.iter().find(|item| Some(item.id.as_str()) == id) else {
        let names: Vec<&str> = models.iter().map(|item| item.id.as_str()).collect();
        let which = wanted.map_or_else(|| model.to_owned(), Value::to_string);
        bail!(
            "Unknown model {which}. Available models: {}.",
            names.join(", ")
        );
    };
    let effort = match level {
        Some(level) => {
            ensure!(
                !chosen.levels.is_empty(),
                "{} has no effort settings. Omit effort.",
                chosen.id
            );
            let Some(valid) = level.as_str().filter(|value| chosen.has_effort(value)) else {
                let levels: Vec<&str> = chosen
                    .levels
                    .iter()
                    .map(|item| item.effort.as_str())
                    .collect();
                bail!(
                    "Unknown effort {level} for {}. Available efforts: {}.",
                    chosen.id,
                    levels.join(", ")
                );
            };
            Some(valid.to_owned())
        }
        None if chosen.id == model => effort.map(str::to_owned),
        None => chosen.default_effort(),
    };
    Ok(Choice {
        model: chosen.id.clone(),
        effort,
    })
}

/// The result of `call`, which is to start a subagent after `events`.
pub(crate) fn start(
    events: &[Event],
    call: &Call,
    models: &[ModelChoice],
    model: &str,
    effort: Option<&str>,
) -> Result<(String, Choice)> {
    ensure!(task(call).is_some(), "give the subagent a task");
    let choice = choose(call, models, model, effort)?;
    ensure!(
        all(events).iter().filter(|one| one.at_work).count() < MAX,
        "{MAX} subagents are at work or wait for a place, and there can be no more. Wait for \
         some of them first."
    );
    let id = &call.id;
    let told = format!(
        "The subagent is at work. Its id is {id}. You are given its report once it is done, so go \
         on with your own part. If you have none left, call {WAIT}."
    );
    Ok((told, choice))
}

/// Whether the tool `name` is for the agent to direct its subagents.
pub(crate) fn is_tool(name: &str) -> bool {
    [TOOL, MESSAGE, WAIT, STOP].contains(&name)
}

/// What the agent is told of a subagent that `call` was to start as the runner
/// stopped.
pub(crate) fn cut_off(events: &[Event], call: &Call) -> String {
    match saved(events, &call.id).any(is_task) {
        false => "The runner stopped before this subagent started. Call it again if it is still \
                  wanted."
            .into(),
        true => format!(
            "The runner stopped before this subagent was done. What it did until then is saved, \
             and it goes on from there if you write to it. Its id is {}.",
            call.id
        ),
    }
}

/// What the agent is told on waiting for the subagents `ids`, or for all it
/// gave work, once that is `over` or else the user wrote.
pub(crate) fn waited(events: &[Event], ids: Option<&[String]>, over: bool) -> String {
    let all = all(events);
    let working = all.iter().filter(|one| is_waited_for(one, ids));
    let working: Vec<&str> = working.map(|one| one.call.id.as_str()).collect();
    if !over {
        return format!(
            "The user wrote to you, so you wait no longer. Still at work: {}.",
            working.join(", ")
        );
    }
    let owed = all.iter().any(Subagent::is_owed);
    match owed {
        true => "They are done. What each reports follows.".into(),
        false => "None of them is at work, and you were given all their reports.".into(),
    }
}

/// Whether the agent, waiting for the subagents `ids` or for all it gave
/// work, waits for `one`.
pub(crate) fn is_waited_for(one: &Subagent, ids: Option<&[String]>) -> bool {
    one.at_work
        && match ids {
            Some(ids) => ids.contains(&one.call.id),
            None => one.for_agent,
        }
}

/// The ids that `call` names to wait for, or None for all.
pub(crate) fn waits_for(call: &Call) -> Option<Vec<String>> {
    let ids = call.arguments["ids"].as_array()?;
    let ids = ids.iter().filter_map(|id| id.as_str().map(str::to_owned));
    Some(ids.collect()).filter(|ids: &Vec<String>| !ids.is_empty())
}

/// What the agent is told of the work of `one`, which ended. `running` are
/// the commands it left running.
pub(crate) fn report(events: &[Event], one: &Subagent, running: &[(u32, String)]) -> Event {
    let id = &one.call.id;
    let since = &events[one.since..];
    let theirs = saved(since, id).filter(|(_, from)| *from == Sender::Itself);
    let last = theirs.fold(Last::default(), |last, (event, _)| last.after(event));
    let said = shortened(&last.said);
    let what = one.call.arguments["description"]
        .as_str()
        .unwrap_or_default();
    let who = format!("subagent {id} (to {what})");
    let stopped_by_agent = since.iter().any(|event| {
        matches!(event, Event::Assistant { calls, .. }
            if calls.iter().any(|call| call.name == STOP && call.arguments["id"] == id.as_str()))
    });
    let its_end = |event: &&Event| {
        matches!(event, Event::Subagent { call_id, event, .. }
            if call_id == id && matches!(**event, Event::Finished { .. }))
    };
    let after = since.iter().rev().take_while(|event| !its_end(event));
    let with_run = after.into_iter().any(|event| {
        matches!(
            event,
            Event::Finished {
                outcome: Outcome::Stopped
            }
        )
    });
    let how = match one.ended {
        Some(Outcome::Done) if last.ended => format!("The {who} is done. Its report:\n\n{said}"),
        ended => {
            let how = match ended {
                None | Some(Outcome::Done) => format!("The {who} ended without a report."),
                Some(Outcome::Stopped) if stopped_by_agent => format!("You stopped the {who}."),
                Some(Outcome::Stopped) if with_run => {
                    format!("The user stopped the run, and the {who} with it.")
                }
                Some(Outcome::Stopped) => format!(
                    "The user stopped the {who}, and it alone. Go on without it, and do not have \
                     it go on or start it again unless they ask."
                ),
                Some(Outcome::Limit) => format!(
                    "The {who} did the same thing over and over with the same result, and was \
                     stopped. It can go on if you write to it: say what to do differently."
                ),
                Some(Outcome::Failed { error }) => format!("The {who} failed: {error}"),
            };
            match said.as_str() {
                "" => how,
                said => format!("{how} What it said last:\n\n{said}"),
            }
        }
    };
    let wrote = saved(since, id).filter(|(_, from)| *from == Sender::User);
    let wrote = wrote.filter_map(|(event, _)| match event {
        Event::User { text, .. } => Some(format!("\n\n{}", shortened(text))),
        _ => None,
    });
    let wrote = match wrote.collect::<String>() {
        wrote if wrote.is_empty() => wrote,
        wrote => format!("\n\n[The user wrote to this subagent themselves:]{wrote}"),
    };
    let left = match running {
        [] => String::new(),
        running => {
            let each = running
                .iter()
                .map(|(id, command)| format!("\n- session_id {id}: {command}"));
            let all: String = each.collect();
            format!("\n\n[It left these commands running:{all}]")
        }
    };
    Event::Reported {
        call_id: id.clone(),
        text: format!("{FROM_GRATEFUL} {how}{wrote}{left}"),
    }
}

/// What the agent has to know of its subagents before it goes on, and cannot
/// tell from the conversation it still has: who is at work, whom the user
/// gave which of the `names`, and who was there before it was condensed.
pub(crate) fn note(events: &[Event], names: &BTreeMap<String, String>) -> Option<String> {
    let current = event::current(events);
    let each = all(events).into_iter().filter_map(|one| {
        let id = &one.call.id;
        let name = names.get(id);
        let known = current.iter().any(|event| {
            matches!(event, Event::ToolResult { call_id, status: ToolStatus::Running, .. } if call_id == id)
        });
        if known && name.is_none() && !one.at_work {
            return None;
        }
        let what = one.call.arguments["description"].as_str().unwrap_or_default();
        let name = name.map(|name| format!(", which the user calls \"{name}\""));
        let state = if one.at_work { "at work" } else { "idle" };
        Some(format!("\n- {id} (to {what}){}: {state}", name.unwrap_or_default()))
    });
    let each: String = each.collect();
    (!each.is_empty()).then(|| format!("{FROM_GRATEFUL} Your subagents:{each}"))
}

/// What the subagent that the call `id` started was told and did, as it
/// remembers it: first its task, though it may have been written to while it
/// waited to start.
pub fn conversation(events: &[Event], id: &str) -> Vec<Event> {
    let task = saved(events, id).position(is_task);
    let told = saved(events, id).map(|(event, from)| as_told(event, from));
    let mut told: Vec<Event> = told.collect();
    if let Some(task) = task {
        told[..=task].rotate_right(1);
    }
    told
}

/// Whether what `from` put in a subagent's conversation is its task, if it is
/// the first that is.
fn is_task((event, from): (&Event, Sender)) -> bool {
    from == Sender::Itself && matches!(event, Event::User { .. })
}

/// `event` as the subagent reads it.
fn as_told(event: &Event, from: Sender) -> Event {
    let before = match from {
        Sender::Itself => return event.clone(),
        Sender::Agent => AGENT_WROTE,
        Sender::User => USER_WROTE,
    };
    match event {
        Event::User {
            text,
            images,
            background,
        } => Event::User {
            text: format!("{before}{text}"),
            images: images.clone(),
            background: background.clone(),
        },
        event => event.clone(),
    }
}

/// What `call` has its subagent do.
fn task(call: &Call) -> Option<&str> {
    let task = call.arguments["task"].as_str()?.trim();
    (!task.is_empty()).then_some(task)
}

/// What was saved of the subagent of the call `id`, each with who put it
/// there.
fn saved<'a>(events: &'a [Event], id: &str) -> impl Iterator<Item = (&'a Event, Sender)> {
    events.iter().filter_map(move |event| match event {
        Event::Subagent {
            call_id,
            event,
            from,
        } if call_id == id => Some((&**event, *from)),
        _ => None,
    })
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

/// One list for the tools, their checks and the models' image support.
/// None means we haven't asked yet; an empty list means we tried.
pub(crate) type Models = Arc<tokio::sync::Mutex<Option<Arc<[ModelChoice]>>>>;

/// A conversation as the agent and its subagents share it: each saves to it
/// while the others work.
pub(crate) struct Shared {
    events: Mutex<Vec<Event>>,
    pub(crate) models: Models,
    /// Held to save anything, so that `events` have the order it is saved in.
    pub(crate) saving: tokio::sync::Mutex<()>,
    /// What the user said and answered, and what the reviewer did, of
    /// `events`.
    said: Mutex<Arc<Vec<Event>>>,
    /// What the user wrote that the agent has not read yet, as far as known.
    waiting: Mutex<Vec<Event>>,
    /// Those at work, with what stops each, and whether it was taken to work
    /// already.
    open: Mutex<BTreeMap<String, (CancellationToken, bool)>>,
    /// Changes when a subagent may have to start, and when one ended.
    pub(crate) news: watch::Sender<()>,
    /// Changes when the user wrote to the agent.
    pub(crate) wrote: watch::Sender<()>,
    /// What ends the agent's step when the user wants their message read now.
    step: Mutex<CancellationToken>,
}

/// A subagent ready to start or go on.
pub(crate) struct Work {
    pub(crate) call: Call,
    pub(crate) choice: Option<Choice>,
    pub(crate) needs_place: bool,
    pub(crate) stop: CancellationToken,
}

impl Shared {
    pub(crate) fn new(events: Vec<Event>, models: Models) -> Self {
        let said = events.iter().filter(|event| is_said(event)).cloned();
        Self {
            models,
            said: Mutex::new(Arc::new(said.collect())),
            events: Mutex::new(events),
            saving: tokio::sync::Mutex::default(),
            waiting: Mutex::default(),
            open: Mutex::default(),
            news: watch::channel(()).0,
            wrote: watch::channel(()).0,
            step: Mutex::default(),
        }
    }

    /// A step of the agent's begins, which has read all the user wrote, for
    /// who holds `saving`. Returns what ends it early, as `cancel` does too.
    pub(crate) fn begin(&self, cancel: &CancellationToken) -> CancellationToken {
        self.wait_for_agent(Vec::new());
        let step = cancel.child_token();
        lock(&self.step).clone_from(&step);
        step
    }

    /// End the agent's step if the user wrote something it has not read, for
    /// who holds `saving`.
    pub(crate) fn hurry(&self) {
        if !lock(&self.waiting).is_empty() {
            lock(&self.step).cancel();
        }
    }

    /// What `look` finds in the events now.
    pub(crate) fn read<T>(&self, look: impl FnOnce(&[Event]) -> T) -> T {
        look(&lock(&self.events))
    }

    /// `new` was saved, by who holds `saving`.
    pub(crate) fn push(&self, new: Vec<Event>) {
        let mut said = new.iter().filter(|event| is_said(event)).peekable();
        if said.peek().is_some() {
            Arc::make_mut(&mut lock(&self.said)).extend(said.cloned());
        }
        let is_news = |event: &Event| match event {
            Event::ToolResult { status, .. } => *status == ToolStatus::Running,
            Event::Subagent { event, from, .. } => {
                *from != Sender::Itself || matches!(**event, Event::Finished { .. })
            }
            _ => false,
        };
        let news = new.iter().any(is_news);
        lock(&self.events).extend(new);
        if news {
            self.news.send_replace(());
        }
    }

    /// The user's `messages` wait for the agent to read them.
    pub(crate) fn wait_for_agent(&self, messages: Vec<Event>) {
        let any = !messages.is_empty();
        *lock(&self.waiting) = messages;
        if any {
            self.wrote.send_replace(());
        }
    }

    /// What the user said and answered until now, and what the reviewer did.
    pub(crate) fn said(&self) -> Arc<Vec<Event>> {
        let said = lock(&self.said).clone();
        let waiting = lock(&self.waiting);
        match waiting.is_empty() {
            true => said,
            false => Arc::new(said.iter().chain(&*waiting).cloned().collect()),
        }
    }

    /// The subagents that are to work and do not yet, each with whether it
    /// needs a place, and what stops it. They are taken to work from now on.
    pub(crate) fn open(&self, run: &CancellationToken) -> Vec<Work> {
        let mut open = lock(&self.open);
        self.read(|events| {
            let mut new = Vec::new();
            for one in all(events).into_iter().filter(|one| one.at_work) {
                let entry = open.entry(one.call.id.clone());
                let (stop, taken) = entry.or_insert_with(|| (run.child_token(), false));
                if !std::mem::replace(taken, true) {
                    new.push(Work {
                        call: one.call.clone(),
                        choice: one.choice.cloned(),
                        needs_place: one.for_agent,
                        stop: stop.clone(),
                    });
                }
            }
            new
        })
    }

    /// The one that the call `id` started works no more.
    pub(crate) fn close(&self, id: &str) {
        lock(&self.open).remove(id);
    }

    /// Stop the one that the call `id` started, and return once it did. False
    /// if it is not at work.
    pub(crate) async fn stop(&self, id: &str) -> Result<bool> {
        if !self.read(|events| anyhow::Ok(find(&all(events), id)?.at_work))? {
            return Ok(false);
        }
        // It may be about to be taken to work.
        let entry = lock(&self.open).entry(id.to_owned()).or_default().clone();
        entry.0.cancel();
        self.until(|one| one.call.id != id || !one.at_work).await;
        Ok(true)
    }

    /// Return once `is_over` holds for every subagent.
    pub(crate) async fn until(&self, is_over: impl Fn(&Subagent) -> bool) {
        let mut news = self.news.subscribe();
        while !self.read(|events| all(events).iter().all(&is_over)) {
            // It lasts as long as this.
            let _ = news.changed().await;
        }
    }
}

fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether `event` is for the reviewer and the subagents to know. An answer
/// to a subagent counts as one to the agent it works for.
fn is_said(event: &Event) -> bool {
    match event {
        Event::User { .. } | Event::Asked { .. } | Event::Answered { .. } => true,
        Event::Subagent { event, from, .. } => {
            *from != Sender::Itself || matches!(**event, Event::Answered { .. })
        }
        _ => false,
    }
}

/// What was written in `said` to the subagent of the call `id`, as it reads
/// it.
fn written<'a>(said: &'a [Event], id: &'a str) -> impl Iterator<Item = Event> + 'a {
    let wrote = saved(said, id).filter(|(_, from)| *from != Sender::Itself);
    wrote.map(|(event, from)| as_told(event, from))
}

/// The user's messages to the agent in `said`.
fn messages(said: &[Event]) -> impl Iterator<Item = String> {
    said.iter().filter_map(|event| match event {
        Event::User { text, images, .. } => Some(event::said(text, images.len())),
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
            Event::User { .. } => Self {
                ended: false,
                ..self
            },
            _ => self,
        }
    }
}

/// As much of `said` as the agent is given.
fn shortened(said: &str) -> String {
    match said.len() <= MAX_REPORT {
        true => said.to_owned(),
        false => format!(
            "{}\n\n[It went on, {} characters in all. Ask the subagent for what is missing.]",
            &said[..said.floor_char_boundary(MAX_REPORT)],
            said.chars().count(),
        ),
    }
}

/// The id of the conversation that the call `call_id` of a run began. Made
/// from both and not simply of both, as a provider takes only so long a one.
pub(crate) fn id(run_id: &str, call_id: &str) -> String {
    let hash = Sha256::digest(format!("{run_id} {call_id}"));
    hash[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// What a subagent asks of the agent that started it.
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
    /// That, and have its agent read it now.
    Hurry,
    /// End the work of the subagent `call_id`, which read that many messages.
    /// If that is [`Outcome::Done`] but there is another by now, nothing ends,
    /// and false is returned.
    Finish {
        call_id: String,
        read: usize,
        outcome: Outcome,
        done: oneshot::Sender<Result<bool>>,
    },
}

/// Whether the subagent of the call `id`, which read that many messages, has
/// another to read in `said`.
pub(crate) fn has_more(said: &[Event], id: &str, read: usize) -> bool {
    written(said, id).count() > read
}

/// A subagent's conversation, kept by the agent that started it.
pub(crate) struct Kept {
    id: String,
    /// The call that started it.
    call_id: String,
    /// What to do, unless it knows that already.
    task: Option<String>,
    /// What it was told and did until now.
    before: Vec<Event>,
    run: Arc<Shared>,
    saves: mpsc::UnboundedSender<Save>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    last: Last,
    /// How many of the user's messages to the run it knows of, and how many
    /// of the messages to itself.
    heard: usize,
    read: usize,
    /// How many of those it was told are there, to look at once it can.
    noticed: usize,
}

impl Kept {
    /// The subagent that `call` of the run `run_id` started, setting to work.
    pub(crate) fn new(
        run_id: &str,
        call: &Call,
        run: Arc<Shared>,
        saves: mpsc::UnboundedSender<Save>,
    ) -> Self {
        let (began, before) = run.read(|events| {
            let began = saved(events, &call.id).any(is_task);
            (began, conversation(events, &call.id))
        });
        let said = run.said();
        let state = State {
            last: Last::default(),
            heard: messages(&said).count(),
            read: written(&said, &call.id).count(),
            noticed: 0,
        };
        Self {
            id: id(run_id, &call.id),
            call_id: call.id.clone(),
            task: task(call).filter(|_| !began).map(str::to_owned),
            before,
            run,
            saves,
            state: Mutex::new(state),
        }
    }

    async fn ask<T>(&self, save: impl FnOnce(oneshot::Sender<Result<T>>) -> Save) -> Result<T> {
        let (done, answer) = oneshot::channel();
        self.saves
            .send(save(done))
            .ok()
            .context("the run is over")?;
        answer.await.context("the run is over")?
    }

    async fn save(&self, events: Vec<Event>, pictures: Vec<Picture>) -> Result<()> {
        {
            let mut state = lock(&self.state);
            let last = std::mem::take(&mut state.last);
            state.last = events.iter().fold(last, Last::after);
        }
        let call_id = self.call_id.clone();
        let save = |done| Save::Events {
            call_id,
            events,
            pictures,
            done,
        };
        self.ask(save).await
    }
}

impl Store for Kept {
    /// The same whenever it goes on.
    fn id(&self) -> String {
        self.id.clone()
    }

    async fn load(&self) -> Result<Vec<Event>> {
        let mut events = self.before.clone();
        if let Some(task) = &self.task {
            let task = Event::user(task);
            self.save(vec![task.clone()], Vec::new()).await?;
            events.insert(0, task);
        }
        Ok(events)
    }

    /// What was written to it, and what the user wrote to the run, since it
    /// last looked. One that has given its report is told nothing more of the
    /// run, or that would not be its last word.
    async fn take_inputs(&self) -> Result<Vec<Event>> {
        self.ask(|done| Save::Inputs { done }).await?;
        let said = self.run.said();
        let (mut new, wrote) = {
            let mut state = lock(&self.state);
            let wrote: Vec<Event> = written(&said, &self.call_id).skip(state.read).collect();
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
        // That is saved, as from who wrote it.
        new.extend(wrote);
        Ok(new)
    }

    /// It has none, but there may be more for itself.
    async fn take_for_subagents(&self) -> Result<(Vec<Event>, Vec<Event>)> {
        self.ask(|done| Save::Inputs { done }).await?;
        let read = lock(&self.state).read;
        let waiting = written(&self.run.said(), &self.call_id)
            .skip(read)
            .collect();
        Ok((Vec::new(), waiting))
    }

    /// Its agent may write to it too.
    async fn wrote(&self) {
        let mut news = self.run.news.subscribe();
        loop {
            let now = written(&self.run.said(), &self.call_id).count();
            {
                let mut state = lock(&self.state);
                if now > state.read.max(state.noticed) {
                    state.noticed = now;
                    return;
                }
            }
            // It lasts as long as this.
            let _ = news.changed().await;
        }
    }

    /// Its run hurries, not it.
    async fn hurried(&self) {
        std::future::pending().await
    }

    async fn append(&self, events: &[Event], pictures: &[Picture]) -> Result<()> {
        self.save(events.to_vec(), pictures.to_vec()).await
    }

    async fn picture(&self, image: &Image) -> Result<Option<Picture>> {
        let image = image.clone();
        self.ask(|done| Save::Picture { image, done }).await
    }

    async fn finish(&self, outcome: Outcome) -> Result<Vec<Event>> {
        let (call_id, read) = (self.call_id.clone(), lock(&self.state).read);
        let finish = |done| Save::Finish {
            call_id,
            read,
            outcome,
            done,
        };
        match self.ask(finish).await? {
            true => Ok(Vec::new()),
            false => self.take_inputs().await,
        }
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
