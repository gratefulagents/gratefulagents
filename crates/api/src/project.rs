//! The app edits the notes, not the role. A runner can only ask for an
//! action approved in its own conversation.

use runner_core::event::Event;
use runner_core::project::{Action, MAX_WORKERS, Notes, Project, approved};
use serde::{Deserialize, Serialize};

use crate::{Code, Error, NewRun, Result, Run, Status, not_allowed, repository};

pub const TITLE: &str = "Project conversation";

pub fn key(repo: &str) -> Result<String> {
    let key = repository(repo);
    if key.is_empty() {
        return Err(Error::new(
            Code::BadRequest,
            "A project needs a repository.",
        ));
    }
    Ok(key)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Update {
    pub version: i64,
    pub notes: Notes,
}

impl Update {
    pub fn apply(self, project: &mut Project) -> Result<()> {
        if self.version != project.version {
            return Err(Error::new(
                Code::Conflict,
                "The project changed. Open it again before saving.",
            ));
        }
        self.notes.check().map_err(invalid)?;
        project.version = next_version(project)?;
        project.notes = self.notes;
        Ok(())
    }
}

pub fn remember(project: &mut Project, text: &str, run: &str) -> Result<()> {
    let version = next_version(project)?;
    project.notes.remember(text, run).map_err(invalid)?;
    project.version = version;
    Ok(())
}

fn next_version(project: &Project) -> Result<i64> {
    project
        .version
        .checked_add(1)
        .ok_or_else(|| Error::new(Code::Conflict, "Too many edits to this project."))
}

pub fn invalid(error: anyhow::Error) -> Error {
    Error::new(Code::BadRequest, error.to_string())
}

pub fn exists() -> Error {
    Error::new(Code::Conflict, "This project already has a conversation.")
}

pub fn id_taken() -> Error {
    Error::new(Code::Conflict, "That run id has already been used.")
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    pub call_id: String,
    pub action: Action,
}

impl Call {
    pub fn check(&self, events: &[Event], coordinator: bool) -> Result<()> {
        if !coordinator && !matches!(self.action, Action::Remember { .. }) {
            return Err(Error::new(
                Code::Forbidden,
                "Only the project conversation can direct other runs.",
            ));
        }
        if !approved(events, &self.call_id, &self.action) {
            return Err(not_allowed());
        }
        Ok(())
    }
}

pub fn worker(run: &Run, prompt: &str) -> Result<NewRun> {
    let mut new = NewRun::new(&run.repo, &run.branch, prompt, &run.model);
    new.effort = run.effort.clone();
    new.checked()
}

pub fn room(active: usize) -> Result<()> {
    if active >= MAX_WORKERS {
        return Err(Error::new(
            Code::Conflict,
            format!("This project already has {MAX_WORKERS} workers active."),
        ));
    }
    Ok(())
}

/// Do not tell a runner whether a run outside its project exists.
pub fn unavailable() -> Error {
    Error::new(
        Code::Forbidden,
        "That run is not available to this project.",
    )
}

pub fn target(own: &Run, other: &Run) -> Result<()> {
    if other.id == own.id
        || repository(&other.repo) != key(&own.repo)?
        || other.status == Status::Moved
    {
        return Err(unavailable());
    }
    if other.asks.is_some() || other.status == Status::Asking {
        return Err(Error::new(
            Code::Conflict,
            "That run needs the user's answer first.",
        ));
    }
    Ok(())
}
