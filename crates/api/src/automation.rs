//! A saved prompt that starts a fresh run on the Mac or in the cloud, or goes
//! to a project's conversation. Only edits change the version: an open editor
//! survives a scheduled run.

mod agent;
mod repeat;

pub use repeat::{DAYS, Repeat};

use croner::Cron;
use jiff::Timestamp;
use runner_core::project::Listing;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{Code, Error, NewRun, Result, repository};

pub fn local_timezone() -> String {
    jiff::tz::TimeZone::system()
        .iana_name()
        .unwrap_or("UTC")
        .into()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Automation {
    pub id: String,
    pub version: i64,
    pub spec: Spec,
    /// Milliseconds since 1970, or None while paused.
    pub next_at: Option<i64>,
    /// Trouble starting the run. Once started, the run speaks for itself.
    pub last_error: Option<String>,
    /// The five most recent runs that still exist, newest first.
    pub recent: Vec<Occurrence>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Occurrence {
    pub run: String,
    pub at: i64,
    pub manual: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub name: String,
    pub prompt: String,
    pub model: String,
    pub effort: Option<String>,
    pub target: Target,
    pub cron: String,
    /// Kept even when the user travels or the server runs in UTC.
    pub timezone: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Target {
    Empty,
    /// The same, but the runs are in the project.
    InProject {
        project: String,
    },
    Folder {
        folder: String,
    },
    Worktree {
        folder: String,
        branch: String,
    },
    Repository {
        repo: String,
        branch: String,
    },
    /// No run of its own: the project's conversation is sent the prompt.
    Project {
        project: String,
    },
}

impl Target {
    /// The project it names. It has no other place, so it goes with that.
    pub fn project(&self) -> Option<&str> {
        match self {
            Self::InProject { project } | Self::Project { project } => Some(project),
            _ => None,
        }
    }

    /// Whether it is for `project`: it names it, or works in one of its folders
    /// or repositories.
    pub fn is_in(&self, project: &Listing) -> bool {
        let mut members = project.workspaces.iter().map(|w| &w.location);
        match self {
            Self::Empty => false,
            Self::Folder { folder } | Self::Worktree { folder, .. } => {
                members.any(|at| at == folder)
            }
            Self::Repository { repo, .. } => {
                let repo = repository(repo);
                members.any(|at| repository(at) == repo)
            }
            Self::InProject { project: id } | Self::Project { project: id } => *id == project.id,
        }
    }

    /// The archived one of `projects` that it is for, so that it rests.
    pub fn archived<'a>(&self, projects: &'a [Listing]) -> Option<&'a Listing> {
        let mut archived = projects.iter().filter(|project| project.archived);
        archived.find(|project| self.is_in(project))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub id: String,
    /// Zero only for a new automation.
    pub version: i64,
    pub action: Action,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Save {
        spec: Spec,
    },
    Pause,
    Resume,
    Delete,
    /// The caller picks the run id just as for an ordinary new run. A
    /// conversation that is there already keeps its own.
    Run {
        run: String,
    },
}

fn bad(why: &str) -> Error {
    Error::new(Code::BadRequest, why)
}

fn valid(id: &str) -> bool {
    Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id)
}

pub fn busy() -> Error {
    Error::new(
        Code::Conflict,
        "A run of this automation is still at work or waiting for you.",
    )
}

/// Strictly after `now`, both in milliseconds. This is also the editor's
/// preview, so it uses exactly the scheduler's rules for daylight saving.
pub fn next_after(cron: &str, timezone: &str, now: i64) -> Result<i64> {
    if cron.len() > 256 || cron.split_whitespace().count() != 5 {
        return Err(bad(
            "Use five cron fields: minute, hour, day of month, month and day of week.",
        ));
    }
    let cron = cron
        .parse::<Cron>()
        .map_err(|_| bad("Check the cron schedule. For weekdays at 9:00, use 0 9 * * 1-5."))?;
    let time = Timestamp::from_millisecond(now)
        .and_then(|at| at.in_tz(timezone.trim()))
        .map_err(|_| bad("Enter a time zone such as America/New_York or UTC."))?;
    cron.find_next_occurrence(&time, false)
        .map(|next| next.timestamp().as_millisecond())
        .map_err(|_| bad("This schedule has no next date. Check the day and month."))
}

impl Spec {
    pub fn next_after(&self, now: i64) -> Result<i64> {
        next_after(&self.cron, &self.timezone, now)
    }

    /// What a run starts with. Sent to a conversation, it says where it is
    /// from, as the user did not write it there themselves.
    pub fn words(&self) -> String {
        match self.target {
            Target::Project { .. } => {
                let Self { name, prompt, .. } = self;
                format!("Scheduled by the automation “{name}”:\n\n{prompt}")
            }
            _ => self.prompt.clone(),
        }
    }

    fn check(&mut self) -> Result<()> {
        self.name = self.name.trim().to_owned();
        if self.name.is_empty()
            || self.name.chars().any(char::is_control)
            || self.name.chars().count() > 80
        {
            return Err(bad("Give the automation a name of up to 80 characters."));
        }
        if runner_core::setup::looks_secret(&self.prompt)
            || runner_core::setup::looks_secret(&self.name)
        {
            return Err(bad(
                "Remove the secret before saving. Use a connected service instead.",
            ));
        }
        let new = NewRun {
            effort: self.effort.take(),
            ..NewRun::new("", "", &self.prompt, &self.model)
        }
        .checked()?;
        self.prompt = new.prompt;
        self.model = new.model;
        self.effort = new.effort;
        self.timezone = self.timezone.trim().to_owned();
        self.cron = self.cron.split_whitespace().collect::<Vec<_>>().join(" ");
        match self.target.project() {
            Some(project) if !valid(project) => Err(bad("Choose a project.")),
            _ => Ok(()),
        }
    }

    /// The run it starts, or the conversation if the project has none.
    pub fn cloud_run(&self) -> Result<NewRun> {
        let (repo, branch) = match &self.target {
            Target::Empty | Target::InProject { .. } | Target::Project { .. } => ("", ""),
            Target::Repository { repo, branch } => {
                let url = reqwest::Url::parse(repo.trim())
                    .map_err(|_| bad("Enter a repository’s https address."))?;
                if !url.username().is_empty()
                    || url.password().is_some()
                    || url.query().is_some()
                    || url.fragment().is_some()
                {
                    return Err(bad(
                        "Use the repository’s https address without credentials or a query.",
                    ));
                }
                (repo.as_str(), branch.as_str())
            }
            _ => return Err(bad("Cloud runs cannot work in a folder on your Mac.")),
        };
        NewRun {
            effort: self.effort.clone(),
            project: self.target.project().map(Into::into),
            ..NewRun::new(repo, branch, &self.words(), &self.model)
        }
        .checked()
    }
}

impl Automation {
    pub fn run_now(&self) -> Change {
        self.change(Action::Run {
            run: Uuid::now_v7().to_string(),
        })
    }

    pub fn change(&self, action: Action) -> Change {
        Change {
            id: self.id.clone(),
            version: self.version,
            action,
        }
    }
}

impl Change {
    pub fn create(spec: Spec) -> Self {
        Self {
            id: Uuid::now_v7().to_string(),
            version: 0,
            action: Action::Save { spec },
        }
    }

    pub fn checked_cloud(self) -> Result<Self> {
        let mut change = self.checked()?;
        if let Action::Save { spec } = &mut change.action {
            let new = spec.cloud_run()?;
            if let Target::Repository { repo, branch } = &mut spec.target {
                *repo = new.repo;
                *branch = new.branch;
            }
        }
        Ok(change)
    }

    pub fn checked(mut self) -> Result<Self> {
        if !valid(&self.id) || self.version < 0 {
            return Err(bad("Check the automation’s id and version."));
        }
        match &mut self.action {
            Action::Run { run } if !valid(run) => return Err(bad("The run’s id must be a UUID.")),
            Action::Save { spec } => spec.check()?,
            _ => {}
        }
        Ok(self)
    }

    pub fn current<'a>(&self, current: Option<&'a Automation>) -> Result<&'a Automation> {
        let saved =
            current.ok_or_else(|| Error::new(Code::NotFound, "This automation was deleted."))?;
        if self.version != saved.version || self.id != saved.id {
            return Err(Error::new(
                Code::Conflict,
                "This automation changed. Open it again before editing.",
            ));
        }
        Ok(saved)
    }

    /// Make a new schedule or edit one. Never catch up a paused schedule or
    /// silently resume it when the user edits its prompt.
    pub fn apply(&self, current: Option<&Automation>, now: i64) -> Result<Option<Automation>> {
        if let Action::Save { spec } = &self.action
            && self.version == 0
            && current.is_none()
        {
            return Ok(Some(Automation {
                id: self.id.clone(),
                version: 1,
                spec: spec.clone(),
                next_at: Some(spec.next_after(now)?),
                last_error: None,
                recent: Vec::new(),
            }));
        }
        let mut saved = self.current(current)?.clone();
        match &self.action {
            Action::Save { spec } => {
                let next = spec.next_after(now)?;
                saved.spec = spec.clone();
                saved.next_at = saved.next_at.map(|_| next);
                saved.last_error = None;
            }
            Action::Pause => saved.next_at = None,
            Action::Resume => saved.next_at = Some(saved.spec.next_after(now)?),
            Action::Delete => return Ok(None),
            Action::Run { .. } => return Err(bad("Starting a run does not change its schedule.")),
        }
        saved.version += 1;
        Ok(Some(saved))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(iso: &str) -> i64 {
        iso.parse::<Timestamp>().unwrap().as_millisecond()
    }

    #[test]
    fn weekday_mornings_follow_the_saved_zone_across_dst() {
        let next = |after| next_after("0 9 * * MON-FRI", "America/New_York", ms(after)).unwrap();
        assert_eq!(next("2026-03-06T13:59:59.999Z"), ms("2026-03-06T14:00:00Z"));
        assert_eq!(next("2026-03-06T14:00:00Z"), ms("2026-03-09T13:00:00Z"));
        assert_eq!(next("2026-10-30T13:00:00Z"), ms("2026-11-02T14:00:00Z"));
    }

    #[test]
    fn what_goes_to_a_conversation_says_where_it_is_from() {
        let mut spec = Spec {
            name: "Morning check".into(),
            prompt: "What needs me today?".into(),
            model: "gpt-test".into(),
            effort: None,
            target: Target::Empty,
            cron: "0 9 * * *".into(),
            timezone: "UTC".into(),
        };
        assert_eq!(spec.words(), "What needs me today?");
        let project = Uuid::now_v7().to_string();
        spec.target = Target::Project { project };
        let said = "Scheduled by the automation “Morning check”:\n\nWhat needs me today?";
        assert_eq!(spec.words(), said);
        let change = Change::create(spec.clone()).checked_cloud();
        assert!(change.is_ok());
        assert_eq!(spec.cloud_run().unwrap().prompt, said);
        spec.target = Target::Project {
            project: "acme".into(),
        };
        let change = Change::create(spec).checked();
        assert_eq!(change.unwrap_err().code, Code::BadRequest);
    }

    #[test]
    fn minutes_not_seconds_and_a_real_date_and_zone() {
        for cron in ["* * * * * *", "60 * * * *", "*/0 * * * *", "0 9 31 2 *", ""] {
            assert!(next_after(cron, "UTC", 0).is_err(), "{cron}");
        }
        assert!(next_after("* * * * *", "Somewhere/Else", 0).is_err());
        assert_eq!(next_after("*/15 * * * *", "UTC", 1).unwrap(), 900_000);
    }
}
