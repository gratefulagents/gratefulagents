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

    pub fn in_cloud(schedule: &Schedule, run: &Run) -> Result<Self> {
        let target = match schedule.target {
            Where::Current if !run.repo.is_empty() => Target::Repository {
                repo: run.repo.clone(),
                branch: run.branch.clone(),
            },
            Where::Current | Where::Empty => Target::Empty,
            _ => return Err(bad("Cloud runs cannot work in a folder on your Mac.")),
        };
        let spec = Self::proposed(schedule, target, &run.model, run.effort.clone())?;
        spec.cloud_run()?;
        Ok(spec)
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
            Target::Folder { folder } => format!("Work directly in {folder}"),
            Target::Worktree { folder, branch } => {
                format!("Separate copy of {folder}\nBranch: {branch}")
            }
            Target::Repository { repo, branch } => format!("Repository: {repo}\nBranch: {branch}"),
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
        let reason = format!(
            "Create this automation? {} ({}). Next run: {}. Each run starts a new conversation and uses your plan.",
            Repeat::describe(&self.cron),
            self.timezone,
            time.strftime("%a, %b %-d at %H:%M %Z")
        );
        Ok((self.scope(place), reason))
    }
}
