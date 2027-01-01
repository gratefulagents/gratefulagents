//! Resolve a schedule against the run, not a path or a model supplied by the agent.

use jiff::Timestamp;
use runner_core::event::Place;
use runner_core::setup::{Schedule, Where};
use runner_core::tools::visible;

use super::{Repeat, Spec, Target, bad};
use crate::{Result, Run};

impl Spec {
    pub fn proposed(
        schedule: &Schedule,
        mut target: Target,
        model: &str,
        effort: Option<String>,
    ) -> Result<Self> {
        if let Some(name) = &schedule.branch {
            match &mut target {
                Target::Worktree { branch, .. } | Target::Repository { branch, .. } => {
                    *branch = name.trim().to_owned();
                }
                _ => return Err(bad("Only a separate copy or a repository takes a branch.")),
            }
        }
        let mut spec = Self {
            name: schedule.name.clone(),
            prompt: schedule.prompt.clone(),
            cron: schedule.cron.clone(),
            timezone: schedule.timezone.clone(),
            target,
            model: model.into(),
            effort,
        };
        spec.check()?;
        Ok(spec)
    }

    /// `project` is the saved one `run` is in.
    pub fn in_cloud(schedule: &Schedule, run: &Run, project: Option<&str>) -> Result<Self> {
        let target = match schedule.target {
            _ if run.coordinator => Self::in_conversation(schedule, project)?,
            Where::Project => Self::to_conversation(project)?,
            Where::Current if !run.repo.is_empty() => Target::Repository {
                repo: run.repo.clone(),
                branch: run.branch.clone(),
            },
            Where::Current | Where::Empty => Self::nowhere(project),
            _ => return Err(bad("Cloud runs cannot work in a folder on your Mac.")),
        };
        let spec = Self::proposed(schedule, target, &run.model, run.effort.clone())?;
        spec.cloud_run()?;
        Ok(spec)
    }

    /// An empty folder each time, in `project`, which the run that asks for it
    /// is in.
    pub fn nowhere(project: Option<&str>) -> Target {
        match project {
            Some(project) => Target::InProject {
                project: project.into(),
            },
            None => Target::Empty,
        }
    }

    /// The conversation of `project`, which the run that asks for it is in.
    pub fn to_conversation(project: Option<&str>) -> Result<Target> {
        let project = project.ok_or_else(|| {
            bad("This run is in no saved project, so there is no conversation to write to.")
        })?;
        Ok(Target::Project {
            project: project.into(),
        })
    }

    /// The conversation has no files, so it can only schedule what it is to
    /// do itself. Giving out the work is part of that.
    pub fn in_conversation(schedule: &Schedule, project: Option<&str>) -> Result<Target> {
        match schedule.target {
            Where::Current | Where::Project => Self::to_conversation(project),
            _ => Err(bad(
                "The project conversation can only schedule a message to itself. Say in it which run to start.",
            )),
        }
    }

    /// This part stays the same while the user decides, even if a scheduled
    /// time passes. Check it again before saving the resolved settings.
    pub fn scope(&self, place: Place) -> String {
        let place = match place {
            Place::Mac => "This Mac",
            Place::Cloud => "Cloud",
        };
        let work = match &self.target {
            Target::Empty => "No folder".into(),
            Target::InProject { .. } => "No folder, in this project".into(),
            Target::Folder { folder } => format!("Work directly in {folder}"),
            Target::Worktree { folder, branch } => {
                format!("Separate copy of {folder}\nBranch: {branch}")
            }
            Target::Repository { repo, branch } => format!("Repository: {repo}\nBranch: {branch}"),
            Target::Project { .. } => "This project’s conversation".into(),
        };
        let effort = self.effort.as_deref().unwrap_or("model default");
        visible(&format!(
            "Name: {}\nSchedule: {} ({})\nWhere: {place} · {work}\nModel: {} · Effort: {effort}\n\nPrompt:\n{}",
            self.name, self.cron, self.timezone, self.model, self.prompt
        ))
    }

    pub fn preview(&self, place: Place) -> Result<(String, String)> {
        let next = self.next_after(Timestamp::now().as_millisecond())?;
        let time = Timestamp::from_millisecond(next)
            .and_then(|time| time.in_tz(&self.timezone))
            .map_err(crate::Error::internal)?;
        let (next, each) = match self.target {
            Target::Project { .. } => (
                "First message",
                "Each time, the conversation gets this as your message, which it can start and message runs for. It uses your plan.",
            ),
            _ => (
                "Next run",
                "Each run starts a new conversation and uses your plan.",
            ),
        };
        let reason = format!(
            "Create this automation? {} ({}). {next}: {}. {each}",
            Repeat::describe(&self.cron),
            self.timezone,
            time.strftime("%a, %b %-d at %H:%M %Z")
        );
        Ok((self.scope(place), reason))
    }
}
