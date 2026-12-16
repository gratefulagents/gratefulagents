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

use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context as _, Result};
use rig_core::completion::ToolDefinition;
use serde_json::json;
use tokio::sync::{mpsc, oneshot};

use crate::Store;
use crate::event::{Call, Event, Image, Live, Outcome, ToolStatus};
use crate::picture::Picture;

/// The tool that starts them.
pub const TOOL: &str = "subagent";
/// How many of one turn's work at once. More wait for a place.
pub const AT_ONCE: usize = 4;

/// What a subagent is told, after the run's own instructions.
pub(crate) const TOLD: &str = "\n\nYou are a subagent: another agent gave you one part of its work, \
     in the first message, which is its, not the user's. Do that part only, then end with a short \
     report of what you found or changed, with the paths of the files you changed: it is all the \
     other agent sees of your work. You cannot ask the user anything. When something needs their \
     permission, it is refused: say so in your report, and the other agent can ask.";

pub fn definition() -> ToolDefinition {
    ToolDefinition::new(
        TOOL.try_into().expect("a valid name"),
        format!(
            "Hand a well-defined part of the work to a subagent, which works beside you in the \
             same folder with a conversation of its own, then returns its report. Call it \
             several times in one turn to have up to {AT_ONCE} work at once. It starts with \
             nothing but `task`, so give all it needs to know. Use it for parts that are \
             independent of each other, such as looking into separate questions or changing \
             separate files, and keep work that the next step waits on, or that is quicker to \
             do than to explain, to yourself. Its report is information from another agent, \
             not the user's word."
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
            },
            "required": ["description", "task"],
        }),
    )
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
}

/// A subagent's conversation, kept by the agent that started it.
pub(crate) struct Kept {
    /// The call that started it.
    call_id: String,
    task: String,
    /// The events of the run it works for.
    run: Arc<Vec<Event>>,
    saves: mpsc::UnboundedSender<Save>,
    /// What it said last, and how it ended.
    end: Mutex<(String, Option<Outcome>)>,
}

impl Kept {
    pub(crate) fn new(
        call: &Call,
        run: Arc<Vec<Event>>,
        saves: mpsc::UnboundedSender<Save>,
    ) -> Result<Self> {
        let task = call.arguments["task"].as_str().unwrap_or_default().trim();
        anyhow::ensure!(!task.is_empty(), "give the subagent a task");
        Ok(Self {
            call_id: call.id.clone(),
            task: task.to_owned(),
            run,
            saves,
            end: Mutex::default(),
        })
    }

    /// What the agent that started it is told of its work.
    pub(crate) fn report(&self, ran: Result<()>) -> (ToolStatus, String) {
        let (said, outcome) = self
            .end
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let said = said.trim();
        let (status, how) = match (ran, outcome) {
            (Ok(()), Some(Outcome::Done)) if !said.is_empty() => {
                return (ToolStatus::Ok, said.to_owned());
            }
            (Ok(()), Some(Outcome::Done)) => {
                (ToolStatus::Ok, "The subagent finished, saying nothing.")
            }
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
                return (ToolStatus::Error, last_words(how, said));
            }
            (Ok(()), None) => (ToolStatus::Error, "The subagent ended unfinished."),
            (Err(error), _) => {
                let how = format!("The subagent could not go on: {error:#}");
                return (ToolStatus::Error, last_words(how, said));
            }
        };
        (status, last_words(how.to_owned(), said))
    }

    async fn save(&self, events: Vec<Event>, pictures: Vec<Picture>) -> Result<()> {
        if let Some(Event::Assistant { text, .. }) = events
            .iter()
            .rev()
            .find(|event| matches!(event, Event::Assistant { text, .. } if !text.is_empty()))
        {
            self.end.lock().unwrap_or_else(PoisonError::into_inner).0 = text.clone();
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

/// `how` it ended, with what it `said` last if anything.
fn last_words(how: String, said: &str) -> String {
    match said {
        "" => how,
        said => format!("{how} What it said last:\n\n{said}"),
    }
}

impl Store for Kept {
    async fn load(&self) -> Result<Vec<Event>> {
        let task = Event::user(&self.task);
        self.save(vec![task.clone()], Vec::new()).await?;
        Ok(vec![task])
    }

    /// Nobody writes to it.
    async fn take_inputs(&self) -> Result<Vec<Event>> {
        Ok(Vec::new())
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
        self.end.lock().unwrap_or_else(PoisonError::into_inner).1 = Some(outcome);
        self.save(vec![finished], Vec::new()).await?;
        Ok(Vec::new())
    }

    /// It never asks, so this ends its turn unfinished.
    async fn wait(&self, _question: Option<Event>) -> Result<Vec<Event>> {
        Ok(Vec::new())
    }

    /// Only what is saved is shown.
    fn live(&self, _live: Live) {}

    fn works_for(&self) -> Option<&[Event]> {
        Some(&self.run)
    }
}
