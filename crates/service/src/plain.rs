//! Runs for which the user chose no folder. Each works in an empty one made
//! for it beside the copies of others, and cleared up with them. What it
//! changes there is not kept track of, and nothing is always allowed for it.
//! It is in a project only if it was started for one.

use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use runner_core::picture::Message;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::db::NewRun;
use crate::worktree::{UNUSED, Unsaved};
use crate::{Run, Service, Status, checked};

/// What the agent has to know of the folder.
pub(crate) const ABOUT: &str = "The user chose no folder for this run, so it is about no project \
    yet. The workspace is an empty folder made for it, which is deleted with the run. Use it for \
    any files you need. The user does not look there by themselves: say where a file is that they \
    should have. If the task is about a project of theirs and they did not say where that is, ask.";
/// And in one of the user's projects.
pub(crate) const IN_PROJECT: &str = "This run is part of a project of the user's, but was given \
    none of its folders. The workspace is an empty folder made for it, which is deleted with the \
    run. Use it for any files you need. The user does not look there by themselves: say where a \
    file is that they should have.";

impl Service {
    /// Start a run without a folder of the user's.
    pub async fn create_plain_run(&self, model: &str, prompt: impl Into<Message>) -> Result<Run> {
        self.start_plain(None, model, prompt.into()).await
    }

    /// As [`Service::create_plain_run`], in `project`.
    pub async fn create_project_run(
        &self,
        project: &str,
        model: &str,
        prompt: impl Into<Message>,
    ) -> Result<Run> {
        self.project_by_id(project).await?;
        if let Some(background) = &self.0.background {
            background.check_projects().await?;
        }
        self.start_plain(Some(project), model, prompt.into()).await
    }

    async fn start_plain(
        &self,
        project: Option<&str>,
        model: &str,
        prompt: Message,
    ) -> Result<Run> {
        let model = model.trim();
        ensure!(!model.is_empty(), "choose a model");
        let prompt = checked(None, prompt)?;
        let effort = self.effort_for(model);
        self.run_without_folder(async |workspace| {
            let new = NewRun {
                id: Uuid::now_v7().to_string(),
                workspace: &workspace,
                worktree: None,
                plain: true,
                model,
                effort: effort.as_deref(),
                prompt: &prompt,
                background: String::new(),
                project,
            };
            self.0.db.create(new).await
        })
        .await
    }

    /// Give a run its own folder. An imported run starts only on a follow-up.
    /// Nothing is left behind if that fails.
    pub(crate) async fn run_without_folder(
        &self,
        create: impl AsyncFnOnce(String) -> Result<Run>,
    ) -> Result<Run> {
        let run = self.prepare_without_folder(create).await?;
        if run.status == Status::Running {
            self.launch(&run, CancellationToken::new());
        }
        Ok(run)
    }

    pub(crate) async fn prepare_without_folder(
        &self,
        create: impl AsyncFnOnce(String) -> Result<Run>,
    ) -> Result<Run> {
        let (folder, _making) = self.new_place(OsStr::new("files"))?;
        let made = async {
            std::fs::create_dir(&folder)?;
            let workspace = folder.to_str();
            let workspace = workspace.context("the folder's name is not valid text")?;
            create(workspace.to_owned()).await
        };
        match made.await {
            Ok(run) => {
                let _ = std::fs::remove_file(folder.with_file_name(UNUSED));
                Ok(run)
            }
            Err(error) => {
                self.discard(&folder).await?;
                Err(error)
            }
        }
    }
}

/// What is in `folder`, which goes with its run: a folder in it as one.
pub(crate) fn files_in(folder: &Path) -> Result<Unsaved> {
    let mut unsaved = Unsaved::default();
    let listed = match std::fs::read_dir(folder) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(unsaved),
        listed => listed.with_context(|| format!("could not read {}", folder.display()))?,
    };
    for file in listed {
        let file = file?;
        let mut name = file.file_name().to_string_lossy().into_owned();
        // The Finder leaves this where it was.
        if name == ".DS_Store" {
            continue;
        }
        if file.file_type()?.is_dir() {
            name.push('/');
        }
        unsaved.files.push(name);
    }
    unsaved.files.sort();
    Ok(unsaved)
}
