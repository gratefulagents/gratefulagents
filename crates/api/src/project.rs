//! The app edits the notes, the name and the repositories, not the role. A
//! runner can only ask for an action approved in its own conversation.

use runner_core::event::{Event, Image};
use runner_core::picture::Picture;
use runner_core::project::{
    Action, MAX_WORKERS, MAX_WORKSPACES, Notes, OTHER_SERVERS, Organize, Project, Start, Workspace,
    approved, images, reports, wakes,
};
use serde::{Deserialize, Serialize};

use crate::{Code, Error, NewRun, Result, Run, Status, check_place, repository, title};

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

/// Make the change to the notes that `action` is, which the user allowed `run`.
pub fn change(project: &mut Project, action: &Action, run: &str, at: i64) -> Result<()> {
    let version = next_version(project)?;
    project.notes.apply(action, run, at).map_err(invalid)?;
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
        Organize::Rename { .. }
        | Organize::Archive { .. }
        | Organize::Servers { .. }
        | Organize::Delete { .. } => change,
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

pub fn just_changed() -> Error {
    Error::new(Code::Conflict, "The project just changed. Try again.")
}

pub fn other_servers() -> Error {
    Error::new(Code::Conflict, OTHER_SERVERS)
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

/// As for [`in_use`], before the project itself goes.
pub fn has_runs() -> Error {
    Error::new(
        Code::Conflict,
        "This project has runs. Delete them first, or archive the project to keep them.",
    )
}

/// As for [`in_use`], of a Slack that goes by the project.
pub fn has_slack() -> Error {
    Error::new(
        Code::Conflict,
        "This project has its own Slack. Disconnect that first, or use it for all other runs.",
    )
}

/// Whether `run` is one of `project`, its conversation included: by the
/// project it was started for or, as for most, by its repository.
pub fn belongs(project: &Project, run: &Run) -> bool {
    match &run.project {
        Some(id) => project.id.as_ref() == Some(id),
        None => project.workspaces.iter().any(|w| on(w, run)),
    }
}

fn on(workspace: &Workspace, run: &Run) -> bool {
    !run.repo.is_empty() && repository(&workspace.location) == repository(&run.repo)
}

/// Where `run` can start workers, if it is the project's conversation. An
/// address from before can hold a password, which no pod gets to see here.
pub fn choices(project: &Project, run: &Run) -> Vec<Workspace> {
    let shown = |w: &&Workspace| run.coordinator && w.check().is_ok();
    project.workspaces.iter().filter(shown).cloned().collect()
}

/// What the agent of `own` calls `other`, or None if it may not look back in
/// it. The conversation sees all of its `project`, others only the runs on
/// their repository or, without one, those of the project that have none.
pub fn look_back(own: &Run, project: &Project, other: &Run) -> Option<String> {
    let sees = match (own.repo.is_empty(), other.repo.is_empty()) {
        // It can quote runs on other repositories, also on ones that are no
        // longer in the project.
        _ if other.coordinator => false,
        _ if own.coordinator => belongs(project, other),
        (false, false) => repository(&own.repo) == repository(&other.repo),
        (true, true) => own.project.is_some() && own.project == other.project,
        _ => false,
    };
    if !sees || other.id == own.id {
        return None;
    }
    let mut members = project.workspaces.iter().filter(|w| w.check().is_ok());
    let member = members.find(|w| on(w, other)).map(Workspace::label);
    let place = match other.repo.is_empty() {
        true => Some("an empty folder".into()),
        false => member.filter(|_| project.workspaces.len() > 1),
    };
    Some(match place.filter(|_| own.coordinator) {
        Some(place) => format!("{} in {place}", other.title),
        None => other.title.clone(),
    })
}

/// What its conversation is called, until the user calls it something else.
pub fn conversation(project: &Project) -> String {
    title(&project.title())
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
    /// Whether the user approved it, with the `project` as it is now.
    pub fn check(&self, events: &[Event], coordinator: bool, project: &Project) -> Result<()> {
        if !coordinator && !matches!(self.action, Action::Remember { .. }) {
            return Err(Error::new(
                Code::Forbidden,
                "Only the project conversation can direct other runs.",
            ));
        }
        let (notes, workspaces) = (&project.notes, &project.workspaces);
        if !approved(events, &self.call_id, &self.action, notes, workspaces) {
            return Err(Error::new(Code::Forbidden, self.action.unapproved()));
        }
        Ok(())
    }
}

/// A worker for the conversation `own`, as the user approved it, without its
/// images. Where it works is looked up in the project as it is now, never
/// taken from the runner.
pub fn worker(own: &Run, project: &Project, start: &Start) -> Result<NewRun> {
    let place = match (&start.workspace, &project.workspaces[..]) {
        // Its address can be one from before, which no agent may see.
        (None, [only]) if on(only, own) => Some(only),
        (workspace, _) => project.destination(workspace.as_deref()).map_err(invalid)?,
    };
    let (repo, branch) = place.map_or(("", ""), |w| (&w.location, &w.branch));
    let choice = start.choice(&own.model, own.effort.as_deref());
    let mut new = NewRun::new(repo, branch, &start.prompt, &choice.model);
    new.effort = choice.effort;
    new.project = project.id.clone().filter(|_| place.is_none());
    new.checked()
}

/// Those of the user's images in the conversation of `events` that go along
/// with `action`.
pub fn passed_on(action: &Action, events: &[Event]) -> Vec<Image> {
    match action.takes_images() {
        true => images(events),
        false => Vec::new(),
    }
}

/// `images` as they are to be sent, or why they can't be.
pub fn pictures(images: Vec<Option<Picture>>) -> Result<Vec<Picture>> {
    let lost = || {
        let message = "An image can’t be read any more. Leave out images.";
        Error::new(Code::BadRequest, message)
    };
    let images: Option<Vec<_>> = images.into_iter().collect();
    images.ok_or_else(lost)
}

/// Whether the conversation that gave `run` work is to hear how that ended.
pub fn told(run: &Run, events: &[Event]) -> bool {
    let over = !matches!(run.status, Status::Running | Status::Asking | Status::Moved);
    run.delegated && over && reports(events)
}

/// The report on `run` for the conversation of `lead`, and whether that is to
/// go on with it.
pub fn report(run: &Run, events: &[Event], lead: &[Event]) -> (Event, bool) {
    let status = format!("{:?}", run.status).to_lowercase();
    let report = runner_core::project::report(&run.id, &run.title, &status, events);
    (report, wakes(lead, &run.id, &status))
}

/// Whether `input` is a report on `run`, which a later one takes the place of.
pub fn reports_on(input: &Event, run: &str) -> bool {
    matches!(input, Event::Reported { run: Some(ended), .. } if ended.run == run)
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
