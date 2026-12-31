//! The app edits the notes, the name and the repositories, not the role. A
//! runner can only ask for an action approved in its own conversation.

use runner_core::event::Event;
use runner_core::project::{
    Action, MAX_WORKERS, MAX_WORKSPACES, Notes, Organize, Project, Workspace, approved,
};
use serde::{Deserialize, Serialize};

use crate::{Code, Error, NewRun, Result, Run, Status, check_place, not_allowed, repository};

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

/// `change` with its repository as a server keeps it, or what is wrong with
/// it. Every server checks with this.
pub fn organized(change: Organize) -> Result<Organize> {
    change.check().map_err(invalid)?;
    Ok(match change {
        Organize::Create { name, workspace } => Organize::Create {
            name,
            workspace: workspace.map(cloud).transpose()?,
        },
        Organize::Attach { id, workspace } => Organize::Attach {
            id,
            workspace: cloud(workspace)?,
        },
        Organize::Detach { id, workspace } => Organize::Detach {
            id,
            workspace: cloud(workspace)?,
        },
        Organize::Rename { id, name } => Organize::Rename { id, name },
    })
}

/// A server has repositories alone, never a folder on the user's Mac.
fn cloud(workspace: Workspace) -> Result<Workspace> {
    let Workspace { location, branch } = workspace;
    check_place(&location, &branch)?;
    // Another spelling of an address, such as with `..` or its port, would
    // let one repository into two projects.
    let key = repository(&location);
    let plain = reqwest::Url::parse(&key).is_ok_and(|url| {
        url.as_str() == key
            && url
                .path_segments()
                .is_some_and(|mut parts| parts.all(|part| !part.is_empty()))
    });
    if !plain {
        return Err(Error::new(
            Code::BadRequest,
            "Write the repository's address in full, such as https://github.com/owner/name.",
        ));
    }
    Ok(Workspace {
        location: location.trim_end_matches('/').to_owned(),
        branch,
    })
}

/// Whether the project can have one more repository.
pub fn extends(project: &Project) -> Result<()> {
    if project.workspaces.len() >= MAX_WORKSPACES {
        return Err(Error::new(
            Code::Conflict,
            format!("A project can have up to {MAX_WORKSPACES} workspaces."),
        ));
    }
    // Several are told apart by their addresses, and one from before may
    // have an address the agent must not see.
    if project.workspaces.iter().any(|w| w.check().is_err()) {
        return Err(Error::new(
            Code::Conflict,
            "The address of a repository in this project can't be shown to the agent, so this project can't have more repositories.",
        ));
    }
    Ok(())
}

pub fn gone() -> Error {
    Error::new(Code::NotFound, "This project is not on this server.")
}

pub fn taken() -> Error {
    Error::new(Code::Conflict, "This repository is already in a project.")
}

pub fn not_member() -> Error {
    Error::new(
        Code::Conflict,
        "This repository is not in this project. Open the project again.",
    )
}

/// Its runs have read this project's notes, and the project their reports.
/// None of it may come along to another project.
pub fn in_use() -> Error {
    Error::new(
        Code::Conflict,
        "This repository has runs in this project. Delete them before you remove it.",
    )
}

/// Where `run` can start workers, if it is the project's conversation. An
/// address from before can hold a password, which no pod gets to see here.
pub fn choices(project: &Project, run: &Run) -> Vec<Workspace> {
    let shown = |w: &&Workspace| run.coordinator && w.check().is_ok();
    project.workspaces.iter().filter(shown).cloned().collect()
}

/// What the agent of `own` calls `other`, or None if it may not look back in
/// it. The project's conversation sees its repositories, others only theirs.
pub fn look_back(own: &Run, members: &[Workspace], other: &Run) -> Option<String> {
    let repo = repository(&other.repo);
    if repo.is_empty() || other.id == own.id {
        return None;
    }
    let same = repo == repository(&own.repo);
    let member = members.iter().find(|w| repository(&w.location) == repo);
    let sees = if own.coordinator {
        same || member.is_some()
    } else {
        // The conversation can quote runs on other repositories, also on
        // ones that are no longer in the project.
        same && !other.coordinator
    };
    if !sees {
        return None;
    }
    let place = member.filter(|w| own.coordinator && members.len() > 1 && w.check().is_ok());
    Some(match place {
        Some(workspace) => format!("{} in {}", other.title, workspace.label()),
        None => other.title.clone(),
    })
}

pub fn exists() -> Error {
    Error::new(Code::Conflict, "This project already has a conversation.")
}

pub fn id_taken() -> Error {
    Error::new(Code::Conflict, "That run id has already been used.")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    pub call_id: String,
    pub action: Action,
}

/// The runner supplies neither a verdict nor evidence of user intent.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub after: i64,
    pub call: Call,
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

/// A worker for the conversation `run`, where the user approved it. That is
/// looked up in the project as it is now, never taken from the runner.
pub fn worker(
    run: &Run,
    project: &Project,
    workspace: Option<&str>,
    prompt: &str,
) -> Result<NewRun> {
    let (repo, branch) = match (workspace, &project.workspaces[..]) {
        // The only one is the conversation's own, and so is the branch.
        (None, [] | [_]) => (&run.repo, &run.branch),
        _ => {
            let target = project.destination(workspace).map_err(invalid)?;
            (&target.location, &target.branch)
        }
    };
    let mut new = NewRun::new(repo, branch, prompt, &run.model);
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

/// Whether the conversation `own` can direct `other`, which is a `member` if
/// its repository is in the same project.
pub fn target(own: &Run, other: &Run, member: bool) -> Result<()> {
    if !member || other.id == own.id || other.status == Status::Moved {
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
