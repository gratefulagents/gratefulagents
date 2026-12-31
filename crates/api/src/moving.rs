//! Moving a run between the user's Mac and the cloud, with its conversation
//! and files. The side it leaves ends it only once the other has all of it,
//! and a move asked again is the same move, so one that breaks halfway can
//! be asked again. Sign-ins and tokens never move: each side has its own.

use std::collections::BTreeMap;

use runner_core::event::{Event, Place};
use runner_core::pack::Pack;
use runner_core::picture::Picture;
use serde::{Deserialize, Serialize};

use crate::{Code, Error, Result, Run};

/// What the user is told when a run that waits for an answer is to move: the
/// question would be lost on the way.
pub const ANSWER_FIRST: &str = "Answer its question first, then move it.";

/// Whether the run with `events` waits for the user to answer a question.
pub fn waits_for_answer(events: &[Event]) -> bool {
    let mut kept = runner_core::event::kept(events);
    kept.retain(|event| !matches!(event, Event::Moved { .. }));
    runner_core::event::asks(&kept).is_some()
}

/// How long the server waits for a run's machine to start, to pack its files.
pub const WAKE_TIME: std::time::Duration = std::time::Duration::from_secs(180);

/// A run of the Mac, to go on in the cloud.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MoveIn {
    /// The run on the Mac and how many events it had, so that the same move
    /// asked again finds the run it made.
    pub from: String,
    pub repo: String,
    pub branch: String,
    pub title: String,
    pub model: String,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub subagent_names: BTreeMap<String, String>,
    /// All it saved, the undone included, ending with its move here.
    pub events: Vec<Event>,
    #[serde(default)]
    pub images: Vec<Picture>,
    pub pack: Pack,
}

impl MoveIn {
    /// It, or what is wrong with it.
    pub fn checked(self) -> Result<Self> {
        let bad = |message: &str| Err(Error::new(Code::BadRequest, message));
        if self.from.is_empty() || self.from.len() > 200 {
            return bad("A move names the run it is of.");
        }
        if !matches!(
            self.events.last(),
            Some(Event::Moved {
                to: Place::Cloud,
                ..
            })
        ) {
            return bad("A run that moves here ends with its move.");
        }
        if waits_for_answer(&self.events) {
            return bad(ANSWER_FIRST);
        }
        if let Err(why) = self.pack.checked() {
            return Err(Error::new(Code::BadRequest, why));
        }
        if self.repo.trim().is_empty() {
            return bad("Only a run with a repository can move to the cloud.");
        }
        let check = crate::NewRun::new(&self.repo, &self.branch, "moved", &self.model);
        check.checked()?;
        Ok(self)
    }
}

/// What moves of a run in the cloud to the Mac: all it saved, and its files.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MoveOut {
    pub run: Run,
    pub events: Vec<Event>,
    pub pack: Pack,
}

impl Run {
    /// A repository cloned during a run has no starting commit to pack against.
    pub fn check_move_out(&self) -> Result<()> {
        if self.coordinator {
            return Err(Error::new(
                Code::Conflict,
                "The project conversation stays in the cloud.",
            ));
        }
        if self.repo.is_empty() {
            return Err(Error::new(
                Code::BadRequest,
                "Only a run with a repository can move to your Mac.",
            ));
        }
        Ok(())
    }
}

/// The Mac has the run: end it in the cloud, if it has `seq` events still,
/// with its move saved last.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MovedOut {
    pub seq: usize,
    #[serde(default)]
    pub left: Vec<String>,
}

/// The files a run that moved here came with, for its runner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Packed {
    pub pack: Option<Pack>,
}

/// Whether a run with `events` moved away from `place`, so goes on no more.
pub fn moved_away(events: &[Event], place: Place) -> bool {
    matches!(events.last(), Some(Event::Moved { to, .. }) if *to != place)
}

/// What the user is told when a run that moved away is given more to do.
pub fn gone_from(place: Place) -> Error {
    let message = match place {
        Place::Cloud => "This run moved to your Mac. Go on with it there.",
        Place::Mac => "This run moved to the cloud. Go on with it there.",
    };
    Error::new(Code::Conflict, message)
}
