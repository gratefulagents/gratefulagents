//! Runs on this Mac and in the cloud, offered the same way, so the screens
//! need not tell them apart beyond showing which is which.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use api::{Allowance, ChangeRun, Client, Code, MoveIn, MovedOut, NewRun};
use runner_core::changes::{Changed, Changes};
use runner_core::event::{Answer, Event, said};
use runner_core::mcp;
use runner_core::model::{Catalog, ModelChoice};
use runner_core::picture::{Message, Picture};
use runner_core::{ByProvider, Provider, Tokens};
use serde::{Deserialize, Serialize};
use service::{Remote, Service, Shipping, Start, Status, Undoing, Update, Worktree};
use tokio::sync::mpsc;

use crate::cloud::Cloud;
use crate::folders::NO_FOLDER;

/// Where a run works.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Place {
    /// On this Mac, in a folder.
    Here,
    /// On the server, in the run's own workspace.
    Cloud,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RunId {
    pub place: Place,
    pub id: String,
}

/// A run as the list shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Listed {
    pub id: RunId,
    pub title: String,
    /// The folder, or the repository and branch, as shown.
    pub source: String,
    /// The run started in its own empty folder, without an attached project.
    pub plain: bool,
    /// A project conversation has no files to review or move.
    pub coordinator: bool,
    /// The project it was started for. Most are in that of their folder or
    /// repository instead.
    pub project: Option<String>,
    /// Whether its last task came from the project's conversation, which hears
    /// how it ends.
    pub delegated: bool,
    /// The folder of a run here. None if the user chose none.
    pub folder: Option<PathBuf>,
    /// The cloud checkout, before shortening the URL for display.
    pub repository: Option<(String, String)>,
    /// Where its agent works, which is in a copy of that folder if it has one,
    /// and in an empty one of its own without a folder.
    pub workspace: Option<PathBuf>,
    /// The separate copy of that folder it works in, if it has one.
    pub worktree: Option<Worktree>,
    pub model: String,
    /// How hard its model thinks, or None for as it does by default.
    pub effort: Option<String>,
    pub status: Status,
    /// Whether its agent waits for the user's answer, also while its
    /// subagents go on.
    pub asks: bool,
    /// Why it stopped unexpectedly, if it is interrupted and that is known.
    pub problem: Option<String>,
    /// The commands its agent left running, each in a line.
    pub commands: Vec<String>,
    /// The names the user gave its subagents, by the calls that started them.
    pub subagent_names: BTreeMap<String, String>,
    /// Whether their phone shows it as new, as they have not looked at it
    /// since it ended.
    pub unread: bool,
    /// Milliseconds since 1970.
    pub updated_at: i64,
}

impl Listed {
    /// Where its agent works, as its questions say it.
    pub fn place(&self) -> String {
        match self.worktree {
            Some(_) => format!("a copy of {}", self.source),
            None if self.plain => "a folder of its own".into(),
            None => self.source.clone(),
        }
    }
}

#[derive(Clone)]
pub struct Runs {
    service: Service,
    cloud: Cloud,
    cloud_models: Arc<Catalog>,
}

impl Runs {
    pub fn new(service: Service, cloud: Cloud) -> Self {
        let cloud_models = Arc::new(service.separate_catalog());
        Self {
            service,
            cloud,
            cloud_models,
        }
    }

    pub async fn models(
        &self,
        place: Place,
        available: &ByProvider<bool>,
        refresh: bool,
    ) -> Result<Vec<ModelChoice>> {
        match place {
            Place::Here => self.service.list_models(refresh).await,
            Place::Cloud => {
                let client = self.client()?;
                self.cloud_models
                    .list(available, refresh, |p, rejected| {
                        Tokens::access_token(&client, p, rejected)
                    })
                    .await
            }
        }
    }

    pub fn service(&self) -> &Service {
        &self.service
    }

    pub fn cloud(&self) -> &Cloud {
        &self.cloud
    }

    /// Every run, newest activity first: now, and again whenever one
    /// changes. Those in the cloud stay as last seen while it is away.
    pub fn watch(&self) -> mpsc::Receiver<Vec<Listed>> {
        let (sender, receiver) = mpsc::channel(8);
        let mut here = self.service.watch_runs();
        let mut cloud = self.cloud.runs();
        tokio::spawn(async move {
            let mut local = Vec::new();
            loop {
                tokio::select! {
                    () = sender.closed() => return,
                    runs = here.recv() => match runs {
                        Some(runs) => local = runs,
                        None => return,
                    },
                    changed = cloud.changed() => if changed.is_err() {
                        return;
                    },
                }
                let mut all: Vec<Listed> = local.iter().map(listed_here).collect();
                all.extend(cloud.borrow_and_update().iter().map(listed_in_cloud));
                all.sort_by_key(|run| std::cmp::Reverse(run.updated_at));
                if sender.send(all).await.is_err() {
                    return;
                }
            }
        });
        receiver
    }

    /// Start a run on this Mac, in `folder` if there is one, with the model
    /// new runs use.
    pub async fn create_here(
        &self,
        folder: Option<&Path>,
        message: impl Into<Message>,
    ) -> Result<RunId> {
        let defaults = self.service.defaults()?;
        let model = self.service.available_model(defaults.model());
        let run = match folder {
            Some(folder) => self.service.create_run(folder, model, message).await,
            None => self.service.create_plain_run(model, message).await,
        };
        Ok(here(run?.id))
    }

    /// As [`Runs::create_here`] without a folder, in `project`.
    pub async fn create_in_project(
        &self,
        project: &str,
        message: impl Into<Message>,
    ) -> Result<RunId> {
        let defaults = self.service.defaults()?;
        let model = self.service.available_model(defaults.model());
        let run = self.service.create_project_run(project, model, message);
        Ok(here(run.await?.id))
    }

    /// Start the conversation of `project` or, until that is saved, of the one
    /// that `folder` is in.
    pub(crate) async fn coordinate_here(
        &self,
        project: Option<&str>,
        folder: Option<&Path>,
        model: &str,
        text: &str,
    ) -> Result<String> {
        anyhow::ensure!(
            self.service.signed_in(Provider::for_model(model)),
            "Sign in to this provider in Settings or choose another model."
        );
        let service = &self.service;
        let run = match (project, folder) {
            (Some(id), _) => service.create_project_coordinator(id, model, text).await,
            (None, Some(folder)) => service.create_coordinator(folder, model, text).await,
            (None, None) => anyhow::bail!("Choose a project first."),
        };
        Ok(run?.id)
    }

    /// Start a run in a separate copy of `folder`, telling how many hundredths
    /// of it are there. Dropping this gives it up.
    pub async fn create_in_copy(
        &self,
        folder: &Path,
        start: &Start,
        message: impl Into<Message>,
        told: impl Fn(u8) + Send + Sync + 'static,
    ) -> Result<RunId> {
        let defaults = self.service.defaults()?;
        let model = self.service.available_model(defaults.model());
        let run = self
            .service
            .create_run_in_copy(folder, start, model, message, told);
        Ok(here(run.await?.id))
    }

    /// A run to start in the cloud, where the agent works by itself, with
    /// the model new runs use. Sending the same one again makes no second run.
    pub fn new_in_cloud(
        &self,
        repo: &str,
        branch: &str,
        message: impl Into<Message>,
    ) -> Result<NewRun> {
        self.cloud_request(repo, branch, message.into(), None)
    }

    /// Only a new run without an explicit choice may use a different plan.
    pub(crate) fn cloud_request(
        &self,
        repo: &str,
        branch: &str,
        message: Message,
        selected: Option<&str>,
    ) -> Result<NewRun> {
        let defaults = self.service.defaults()?;
        let Message { text, images } = message;
        let state = self.cloud.state();
        let state = state.borrow();
        let model = match selected {
            Some(model) => state.accounts[Provider::for_model(model)]
                .on_server()
                .then_some(model),
            None => state.model_for_cloud(defaults.model()),
        }
        .context("The server needs a sign-in before a run can start in the cloud.")?;
        let effort = if state.separate_models() {
            self.cloud_models.effort(model, defaults.effort.as_deref())
        } else {
            self.service.effort_for(model)
        };
        Ok(NewRun {
            images,
            effort,
            ..NewRun::new(repo, branch, &text, model)
        })
    }

    pub async fn create_in_cloud(&self, new: &NewRun) -> Result<RunId> {
        let run = self.client()?.create_run(new).await?;
        Ok(in_cloud(run.id))
    }

    /// Leave `message` for the run's agent. In the cloud, if no reply came it
    /// may or may not have arrived: see [`lost`] and [`Runs::arrived`].
    pub async fn send_message(&self, run: &RunId, message: impl Into<Message>) -> Result<()> {
        match run.place {
            Place::Here => self.service.send_message(&run.id, message).await,
            Place::Cloud => Ok(self.client()?.send_message(&run.id, message).await?),
        }
    }

    /// Take back a message the run's agent has not read, which waited as
    /// `text` at `at`. None if the agent has it by now. If no reply came from
    /// the cloud, it may be gone: see [`lost`].
    pub async fn unsend(&self, run: &RunId, at: usize, text: &str) -> Result<Option<Message>> {
        match run.place {
            Place::Here => self.service.unsend(&run.id, at, text).await,
            Place::Cloud => Ok(self.client()?.unsend(&run.id, at, text).await?),
        }
    }

    /// An image of the run's conversation, if it is there.
    pub async fn image(&self, run: &RunId, id: &str) -> Result<Option<Picture>> {
        match run.place {
            Place::Here => self.service.image(&run.id, id).await,
            Place::Cloud => Ok(self.client()?.image(&run.id, id).await?),
        }
    }

    /// Whether a message that reads `wanted`, sent when the run had saved
    /// `after` events and `already` that read the same were waiting, has
    /// arrived since. See [`said`] for how one with images reads.
    pub async fn arrived(
        &self,
        run: &RunId,
        wanted: &str,
        after: i64,
        already: usize,
    ) -> Result<bool> {
        let client = self.client()?.with_patience(Duration::from_secs(2));
        let (events, waiting) = client.look(&run.id, after).await?;
        let saved = events.iter().filter_map(|event| match event {
            Event::User { text, images, .. } => Some(said(text, images.len())),
            _ => None,
        });
        let all = saved.chain(waiting);
        let same = all.filter(|said| said.trim() == wanted);
        Ok(same.count() > already)
    }

    pub async fn answer(&self, run: &RunId, call_id: &str, answer: Answer) -> Result<()> {
        match run.place {
            Place::Here => self.service.answer(&run.id, call_id, answer).await,
            Place::Cloud => Ok(self.client()?.answer(&run.id, call_id, answer).await?),
        }
    }

    /// As [`Runs::answer`], with what the user typed into the question's
    /// hidden fields, which never reach the run. In the cloud they are kept
    /// here, as all the user's values are, and the server is given them
    /// before the run goes on.
    pub async fn answer_with(
        &self,
        run: &RunId,
        call_id: &str,
        answer: Answer,
        values: Vec<(String, String)>,
    ) -> Result<()> {
        match run.place {
            Place::Here => {
                let answered = self.service.answer_with(&run.id, call_id, answer, values);
                answered.await
            }
            Place::Cloud => {
                let values: Vec<(String, Option<String>)> = values
                    .into_iter()
                    .filter(|(_, value)| !value.trim().is_empty())
                    .map(|(name, value)| (name, Some(value.trim().to_owned())))
                    .collect();
                if answer != Answer::No && !values.is_empty() {
                    self.service.save_values(&values)?;
                    self.cloud.sync_setup().await?;
                }
                self.answer(run, call_id, answer).await
            }
        }
    }

    /// Stop the subagent that the call `call_id` of the run started, with
    /// the commands it left running, and let the rest go on.
    pub async fn stop_subagent(&self, run: &RunId, call_id: &str) -> Result<()> {
        match run.place {
            Place::Here => self.service.stop_subagent(&run.id, call_id).await,
            Place::Cloud => Ok(self.client()?.stop_subagent(&run.id, call_id).await?),
        }
    }

    /// Stop the command that goes on as `session` alone, and let the rest go
    /// on.
    pub async fn stop_command(&self, run: &RunId, session: u32) -> Result<()> {
        match run.place {
            Place::Here => self.service.stop_command(&run.id, session).await,
            Place::Cloud => Ok(self.client()?.stop_command(&run.id, session).await?),
        }
    }

    /// The end of what the command of the call `call_id` of the run printed
    /// so far. None if that is not kept.
    pub async fn printed(&self, run: &RunId, call_id: &str) -> Result<Option<String>> {
        match run.place {
            Place::Here => self.service.printed(&run.id, call_id).await,
            Place::Cloud => Ok(self.client()?.printed(&run.id, call_id).await?),
        }
    }

    /// Leave `text` for the subagent that the call `call_id` of the run
    /// started, which wakes it if it rests.
    pub async fn message_subagent(&self, run: &RunId, call_id: &str, text: &str) -> Result<()> {
        match run.place {
            Place::Here => self.service.message_subagent(&run.id, call_id, text).await,
            Place::Cloud => Ok(self
                .client()?
                .message_subagent(&run.id, call_id, text)
                .await?),
        }
    }

    /// Call the subagent that the call `call_id` of the run started `name`,
    /// or what its agent called it if that is empty.
    pub async fn rename_subagent(&self, run: &RunId, call_id: &str, name: &str) -> Result<()> {
        match run.place {
            Place::Here => self.service.rename_subagent(&run.id, call_id, name).await,
            Place::Cloud => {
                let client = self.client()?;
                client.rename_subagent(&run.id, call_id, name).await?;
                Ok(())
            }
        }
    }

    /// Have the run's agent read what the user wrote now, cutting short what it
    /// does.
    pub async fn read_now(&self, run: &RunId) -> Result<()> {
        match run.place {
            Place::Here => self.service.read_now(&run.id).await,
            Place::Cloud => Ok(self.client()?.read_now(&run.id).await?),
        }
    }

    pub async fn cancel(&self, run: &RunId) -> Result<()> {
        match run.place {
            Place::Here => self.service.cancel_run(&run.id).await,
            Place::Cloud => Ok(self.client()?.cancel_run(&run.id).await?),
        }
    }

    /// Give the run another name.
    pub async fn rename(&self, run: &RunId, name: &str) -> Result<()> {
        match run.place {
            Place::Here => self.service.rename_run(&run.id, name).await,
            Place::Cloud => {
                let title = Some(name.to_owned());
                let change = ChangeRun {
                    title,
                    ..ChangeRun::default()
                };
                self.client()?.change_run(&run.id, &change).await?;
                Ok(())
            }
        }
    }

    /// Have the run use `model`, and think as hard as `effort` says if that
    /// is given, from its agent's next turn on.
    pub async fn set_model(&self, run: &RunId, model: &str, effort: Option<&str>) -> Result<()> {
        match run.place {
            Place::Here => self.service.set_run_choice(&run.id, model, effort).await,
            Place::Cloud => {
                let change = ChangeRun {
                    model: Some(model.to_owned()),
                    effort: effort.map(Into::into),
                    ..ChangeRun::default()
                };
                self.client()?.change_run(&run.id, &change).await?;
                Ok(())
            }
        }
    }

    /// What is left of the plan that runs in `place` use, as their
    /// own sign-in there has it.
    pub async fn limits(&self, place: Place, provider: runner_core::Provider) -> Result<Allowance> {
        match place {
            Place::Here => self.service.limits(provider).await,
            Place::Cloud => Ok(self.client()?.limits(provider).await?),
        }
    }

    /// Have the run's model think as hard as `effort` says, from its agent's
    /// next turn on.
    pub async fn set_effort(&self, run: &RunId, effort: &str) -> Result<()> {
        match run.place {
            Place::Here => self.service.set_run_effort(&run.id, effort).await,
            Place::Cloud => {
                let change = ChangeRun {
                    effort: Some(effort.to_owned()),
                    ..ChangeRun::default()
                };
                self.client()?.change_run(&run.id, &change).await?;
                Ok(())
            }
        }
    }

    /// Delete the run with its conversation, its copy of the folder here and
    /// its disk in the cloud, stopping it first if it is at work. Work that is
    /// only in the copy has to be lost knowingly, with `lose_work`.
    pub async fn delete(&self, run: &RunId, lose_work: bool) -> Result<()> {
        match run.place {
            Place::Here => self.service.delete_run(&run.id, lose_work).await,
            Place::Cloud => Ok(self.client()?.delete_run(&run.id).await?),
        }
    }

    /// Follow a run from its start. One in the cloud catches up by itself
    /// after the connection drops.
    pub fn watch_run(&self, run: &RunId) -> mpsc::Receiver<Update> {
        match (run.place, self.cloud.client()) {
            (Place::Here, _) => self.service.watch_run(&run.id, 0),
            (Place::Cloud, Some(client)) => follow(client, run.id.clone()),
            (Place::Cloud, None) => mpsc::channel(1).1,
        }
    }

    /// All the run changed in its files, from where it started to now.
    pub async fn changes(&self, run: &RunId) -> Result<Changes> {
        match run.place {
            Place::Here => self.service.changes(&run.id).await,
            Place::Cloud => Ok(self.client()?.changes(&run.id).await?),
        }
    }

    /// Take `seen`, a file the run changed, back to how it was when the run
    /// started, or with `part` only that part of it.
    pub async fn take_back(&self, run: &RunId, seen: &Changed, part: Option<usize>) -> Result<()> {
        match run.place {
            Place::Here => self.service.take_back(&run.id, seen, part).await,
            Place::Cloud => Ok(self.client()?.take_back(&run.id, seen, part).await?),
        }
    }

    /// Where the run's work stands, for committing and pushing it.
    pub async fn shipping(&self, run: &RunId) -> Result<Shipping> {
        match run.place {
            Place::Here => self.service.shipping(&run.id).await,
            Place::Cloud => anyhow::bail!(NO_SHIPPING),
        }
    }

    /// Commit the run's work as the user, with `message`, on `branch` if it
    /// works in a copy. Returns the commit.
    pub async fn commit(
        &self,
        run: &RunId,
        message: &str,
        branch: Option<&str>,
        files: &[String],
    ) -> Result<String> {
        match run.place {
            Place::Here => self.service.commit(&run.id, message, branch, files).await,
            Place::Cloud => anyhow::bail!(NO_SHIPPING),
        }
    }

    /// Push the branch the run's work is on. Returns where it went.
    pub async fn push(&self, run: &RunId, shown: &Shipping) -> Result<Remote> {
        match run.place {
            Place::Here => self.service.push(&run.id, shown).await,
            Place::Cloud => anyhow::bail!(NO_SHIPPING),
        }
    }

    /// What undoing the run's last turn would do.
    pub async fn undoing(&self, run: &RunId) -> Result<Undoing> {
        match run.place {
            Place::Here => self.service.undoing(&run.id).await,
            Place::Cloud => anyhow::bail!(NO_UNDO),
        }
    }

    /// Undo the run's conversation from the user's message numbered `from`,
    /// and what it did to the files since. Returns the message.
    pub async fn undo(&self, run: &RunId, from: i64) -> Result<Message> {
        match run.place {
            Place::Here => self.service.undo(&run.id, from).await,
            Place::Cloud => anyhow::bail!(NO_UNDO),
        }
    }

    /// Bring back what was last undone. Returns the files that stayed as they
    /// are, as they changed since.
    pub async fn redo(&self, run: &RunId) -> Result<Vec<String>> {
        match run.place {
            Place::Here => self.service.redo(&run.id).await,
            Place::Cloud => anyhow::bail!(NO_UNDO),
        }
    }

    /// How the run's MCP servers are, for runs here: the cloud has none yet.
    pub fn mcp_status(&self, run: &RunId) -> Vec<(String, mcp::Status)> {
        match run.place {
            Place::Here => self.service.run_mcp_status(&run.id),
            Place::Cloud => Vec::new(),
        }
    }

    /// Move a run here to the cloud, with its conversation and its files.
    /// It ends here once the cloud has it. Returns the run there.
    pub async fn move_to_cloud(&self, run: &RunId) -> Result<RunId> {
        anyhow::ensure!(
            run.place == Place::Here,
            "This run is in the cloud already."
        );
        let client = self.client()?;
        let leaving = self.service.leaving(&run.id).await?;
        let moved = MoveIn {
            from: leaving.from.clone(),
            repo: leaving.repo.clone(),
            branch: leaving.branch.clone(),
            title: leaving.title.clone(),
            model: leaving.model.clone(),
            effort: leaving.effort.clone(),
            subagent_names: leaving.subagent_names.clone(),
            events: leaving.events.clone(),
            images: leaving.images.clone(),
            pack: leaving.pack.clone(),
        };
        let there = client.move_in(&moved).await?;
        if let Err(error) = self.service.left(&run.id, &leaving).await {
            // It goes on here. The server forgets the one there only if it
            // never started.
            let _ = client.unmove(&there.id).await;
            return Err(error);
        }
        Ok(RunId {
            place: Place::Cloud,
            id: there.id,
        })
    }

    /// Move a run in the cloud here, into a copy of a folder on this Mac with
    /// a clone of its repository. It ends there once it is here. Returns the
    /// run here.
    pub async fn move_to_mac(&self, run: &RunId) -> Result<RunId> {
        anyhow::ensure!(
            run.place == Place::Cloud,
            "This run is on this Mac already."
        );
        let client = self.client()?;
        let found = client.run(&run.id).await?;
        let folder = self.service.clone_of(&found.repo).await.with_context(|| {
            format!(
                "No folder on this Mac that a run worked in has a clone of {}. Clone it, start a \
                 run in it, then move this one again.",
                found.repo
            )
        })?;
        let out = client.move_out(&run.id).await?;
        let mut images = Vec::new();
        for id in runner_core::event::image_ids(&out.events) {
            if let Some(picture) = client.image(&run.id, &id).await? {
                images.push(picture);
            }
        }
        let seq = out.events.len();
        let left = out.pack.left.clone();
        let mut events = out.events;
        events.push(Event::Moved {
            to: runner_core::event::Place::Mac,
            left: left.clone(),
        });
        let arriving = service::Arriving {
            title: out.run.title.clone(),
            model: out.run.model.clone(),
            effort: out.run.effort.clone(),
            subagent_names: out.run.subagent_names.clone(),
            events,
            images,
            pack: out.pack,
        };
        let here = self.service.arrive(&folder, arriving).await?;
        if let Err(error) = client.moved_out(&run.id, &MovedOut { seq, left }).await {
            // It goes on in the cloud.
            let _ = self.service.delete_run(&here.id, true).await;
            return Err(error.into());
        }
        Ok(RunId {
            place: Place::Here,
            id: here.id,
        })
    }

    fn client(&self) -> Result<Client> {
        self.cloud.client().context("No server is set up.")
    }
}

const NO_SHIPPING: &str = "Runs in the cloud commit and push through their agent: ask it to.";

const NO_UNDO: &str = "Runs in the cloud cannot be undone yet. Take back what you do not want \
                       under Changes, or ask the agent to.";

/// What a run that goes by its project's name is.
const CONVERSATION: &str = "Project conversation";

/// Whether sending failed without saying if it arrived.
pub fn lost(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<api::Error>()
        .is_some_and(|error| error.code == Code::Unreachable)
}

fn here(id: String) -> RunId {
    RunId {
        place: Place::Here,
        id,
    }
}

fn in_cloud(id: String) -> RunId {
    RunId {
        place: Place::Cloud,
        id,
    }
}

fn listed_here(run: &service::Run) -> Listed {
    let folder = run.folder();
    Listed {
        id: here(run.id.clone()),
        title: run.title.clone(),
        source: match folder {
            _ if run.coordinator => CONVERSATION.into(),
            Some(folder) => crate::app::short(folder),
            None => NO_FOLDER.into(),
        },
        plain: run.plain,
        coordinator: run.coordinator,
        project: run.project.clone(),
        delegated: run.delegated,
        folder: folder.map(Path::to_owned),
        repository: None,
        workspace: Some(run.workspace.clone().into()),
        worktree: run.worktree.clone(),
        model: run.model.clone(),
        effort: run.effort.clone(),
        status: run.status,
        asks: asks(run.status, run.asks.as_deref()),
        problem: None,
        commands: run.commands.clone(),
        subagent_names: run.subagent_names.clone(),
        unread: run.unread,
        updated_at: run.updated_at,
    }
}

/// Whether a run at `status` waits for the user's answer about `call`, if it
/// asks about one. One that stopped unexpectedly says that first.
fn asks(status: Status, call: Option<&str>) -> bool {
    status == Status::Asking || status == Status::Running && call.is_some()
}

fn listed_in_cloud(run: &api::Run) -> Listed {
    let repo = run.repo.trim_start_matches("https://");
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    let status = match run.status {
        api::Status::Running => Status::Running,
        api::Status::Asking => Status::Asking,
        api::Status::Done => Status::Done,
        api::Status::Stopped => Status::Stopped,
        api::Status::Limit => Status::Limit,
        api::Status::Failed => Status::Failed,
        api::Status::Interrupted => Status::Interrupted,
        api::Status::Moved => Status::Moved,
    };
    Listed {
        id: in_cloud(run.id.clone()),
        title: run.title.clone(),
        source: if run.coordinator {
            CONVERSATION.into()
        } else if run.repo.is_empty() {
            "No repository".into()
        } else {
            format!("{repo} · {}", run.branch)
        },
        plain: run.repo.is_empty(),
        coordinator: run.coordinator,
        project: run.project.clone(),
        delegated: run.delegated,
        folder: None,
        repository: (!run.repo.is_empty()).then(|| (run.repo.clone(), run.branch.clone())),
        workspace: None,
        worktree: None,
        model: run.model.clone(),
        effort: run.effort.clone(),
        status,
        asks: asks(status, run.asks.as_deref()),
        problem: run.problem.clone(),
        commands: run.commands.clone(),
        subagent_names: run.subagent_names.clone(),
        unread: false,
        updated_at: run.updated_at,
    }
}

/// A cloud run's updates, as a run here gives them, starting over until the
/// server first answers.
fn follow(client: Client, run: String) -> mpsc::Receiver<Update> {
    let (sender, receiver) = mpsc::channel(256);
    tokio::spawn(async move {
        let mut updates = loop {
            let watched = tokio::select! {
                () = sender.closed() => return,
                watched = client.watch_run(&run, 0) => watched,
            };
            match watched {
                Ok(updates) => break updates,
                Err(error) if error.code.is_transient() => {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                Err(_) => return,
            }
        };
        loop {
            let update = tokio::select! {
                () = sender.closed() => return,
                update = updates.recv() => update,
            };
            let update = match update {
                Some(api::Update::Saved { seq, event, at }) => Update::Saved { seq, event, at },
                Some(api::Update::Live(live)) => Update::Live(live),
                Some(api::Update::Waiting(texts)) => Update::Waiting(texts),
                None => return,
            };
            if sender.send(update).await.is_err() {
                return;
            }
        }
    });
    receiver
}

#[cfg(test)]
mod tests {
    use api::testing::TestServer;
    use api::{Change, Save};
    use rig_core::http_client::DynHttpClient;
    use rig_core::test_utils::SequencedHttpClient;
    use runner_core::Provider::{ChatGpt, Claude};
    use runner_core::Store as _;
    use runner_core::event::Answerer;
    use runner_core::picture::MAX_IMAGES;

    use super::*;
    use crate::cloud::{Reach, State};
    use crate::testing::{models, says, sign_in, until};

    async fn add_claude(runs: &Runs, server: &TestServer) {
        server
            .client()
            .push_login(
                Claude,
                &api::PushLogin {
                    access_token: "claude-only".into(),
                    refresh_token: "synthetic".into(),
                    id_token: None,
                    expires_at: 4102444800,
                    account_id: None,
                },
            )
            .await
            .unwrap();
        runs.cloud().check_now();
        until(&mut runs.cloud().state(), |state| {
            state.accounts.claude.on_server()
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_plan_of_runs_in_the_cloud_is_the_servers_to_tell() {
        let (_home, runs, server) = fixture().await;
        add_claude(&runs, &server).await;
        let window = runner_core::model::Window {
            minutes: Some(300),
            used_percent: 23.0,
            resets_at: Some(1_798_700_000),
        };
        let limits = api::Limits {
            windows: vec![window],
            reached: false,
            at: 1_798_699_000,
        };
        let mut second = limits.clone();
        second.windows[0].used_percent = 57.0;
        let second = Allowance::from(second);
        let limits = Allowance {
            named: vec![("Fast model".into(), limits.windows[0].clone())],
            credits: Some("12 credits left.".into()),
            ..limits.into()
        };
        server.set_limits(ChatGpt, limits.clone());
        server.set_limits(Claude, second.clone());
        assert_eq!(runs.limits(Place::Cloud, Claude).await.unwrap(), second);
        assert_eq!(runs.limits(Place::Cloud, ChatGpt).await.unwrap(), limits);
    }

    async fn fixture() -> (tempfile::TempDir, Runs, TestServer) {
        let home = tempfile::tempdir().unwrap();
        sign_in(home.path(), "refresh-here");
        let http = DynHttpClient::new(SequencedHttpClient::new([models(), says("Done here.")]));
        let service = Service::open(home.path(), http).await.unwrap();
        let cloud = Cloud::open(home.path(), service.clone()).await;
        let server = TestServer::start().await;
        cloud
            .connect(server.url(), server.install_token())
            .await
            .unwrap();
        until(&mut cloud.state(), |state: &State| {
            state.reach == Reach::Answering
        })
        .await;
        (home, Runs::new(service, cloud), server)
    }

    async fn next(
        list: &mut mpsc::Receiver<Vec<Listed>>,
        done: impl Fn(&[Listed]) -> bool,
    ) -> Vec<Listed> {
        let wait = async {
            loop {
                let runs = list.recv().await.unwrap();
                if done(&runs) {
                    return runs;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn local_coordinator_switches_requests_without_losing_history_or_changing_defaults() {
        let home = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        sign_in(home.path(), "refresh-here");
        let catalog = rig_core::test_utils::MockHttpResponse::success(
            r#"{"models":[{"slug":"gpt-test","display_name":"Test","visibility":"list"},
                         {"slug":"gpt-lab","display_name":"Lab","visibility":"list"}]}"#,
        );
        let http = SequencedHttpClient::new([catalog, says("First reply."), says("Second reply.")]);
        let service = Service::open(home.path(), DynHttpClient::new(http.clone()))
            .await
            .unwrap();
        let cloud = Cloud::open(home.path(), service.clone()).await;
        let runs = Runs::new(service.clone(), cloud);
        let defaults = service.defaults().unwrap();
        assert!(
            runs.coordinate_here(None, Some(folder.path()), "claude-test", "Plan")
                .await
                .is_err()
        );
        let id = runs
            .coordinate_here(None, Some(folder.path()), "gpt-lab", "Plan the release")
            .await
            .unwrap();
        let run = here(id);
        let mut list = runs.watch();
        let done = |list: &[Listed]| list.iter().any(|r| r.id == run && r.status == Status::Done);
        let first = next(&mut list, done).await;
        assert!(first[0].coordinator);
        assert_eq!(first[0].model, "gpt-lab");
        runs.set_model(&run, "gpt-test", None).await.unwrap();
        runs.send_message(&run, "What comes next?").await.unwrap();
        let mut updates = runs.watch_run(&run);
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut turns = 0;
            while turns < 2 {
                if let Update::Saved {
                    event: Event::Finished { outcome },
                    ..
                } = updates.recv().await.unwrap()
                {
                    assert_eq!(outcome, runner_core::event::Outcome::Done);
                    turns += 1;
                }
            }
        })
        .await
        .unwrap();
        let sent = http.requests();
        let body = |i: usize| serde_json::from_slice::<serde_json::Value>(&sent[i].body).unwrap();
        assert_eq!(body(1)["model"], "gpt-lab");
        assert_eq!(body(2)["model"], "gpt-test");
        assert!(body(2)["input"].to_string().contains("First reply."));
        let reopened = next(&mut runs.watch(), done).await;
        assert_eq!(reopened.len(), 1);
        assert_eq!(reopened[0].model, "gpt-test");
        assert_eq!(
            service.project(&run.id).await.unwrap().coordinator.as_ref(),
            Some(&run.id)
        );
        assert_eq!(service.defaults().unwrap().model(), defaults.model());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cloud_coordinator_keeps_its_provider_until_explicitly_switched() {
        let (_home, runs, server) = fixture().await;
        add_claude(&runs, &server).await;
        let repo = "https://github.com/acme/web.git";
        let default = runs.new_in_cloud(repo, "main", "Look").unwrap().model;
        let new = runs
            .cloud_request(repo, "main", "Plan".into(), Some("claude-test"))
            .unwrap();
        let lead = server.client().create_coordinator(&new).await.unwrap();
        let run = in_cloud(lead.id);
        let (first, _) = server.launches().next().await;
        let pod = server.runner_client(&first);
        let loaded = pod.load().await.unwrap();
        assert!(loaded.run.coordinator);
        assert_eq!(loaded.run.model, "claude-test");
        pod.take_inputs().await.unwrap();
        pod.finish(runner_core::event::Outcome::Done).await.unwrap();

        runs.cloud().sign_out(Claude).await.unwrap();
        assert!(
            runs.cloud_request(repo, "main", "Plan".into(), Some("claude-test"))
                .is_err()
        );
        assert_eq!(
            server.client().run(&run.id).await.unwrap().model,
            "claude-test"
        );
        runs.set_model(&run, "gpt-test", None).await.unwrap();
        runs.send_message(&run, "Continue").await.unwrap();
        let (second, _) = server.launches().next().await;
        let pod = server.runner_client(&second);
        let loaded = pod.load().await.unwrap();
        assert_eq!(loaded.run.id, run.id);
        assert_eq!(loaded.run.model, "gpt-test");
        assert!(
            loaded
                .events
                .iter()
                .any(|e| matches!(e, Event::User { text, .. } if text == "Plan"))
        );
        assert!(
            matches!(pod.take_inputs().await.unwrap().as_slice(), [Event::User { text, .. }] if text == "Continue")
        );
        assert_eq!(
            runs.new_in_cloud(repo, "main", "Look").unwrap().model,
            default
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn one_subagent_in_the_cloud_is_stopped_alone() {
        let (_home, runs, server) = fixture().await;
        let new = runs.new_in_cloud("https://github.com/acme/web.git", "main", "Look");
        let run = runs.create_in_cloud(&new.unwrap()).await.unwrap();
        let (runner, _) = server.launches().next().await;
        let store = server.runner_client(&runner);
        store
            .save(&Save {
                after: 0,
                change: Change::TAKE_INPUTS,
            })
            .await
            .unwrap();
        // The runner hears of it while it asks whether to stop.
        let told = tokio::spawn({
            let store = store.clone();
            async move { store.stopped().await }
        });
        runs.stop_subagent(&run, "call-2").await.unwrap();
        let heard = store.subagent_stopped("call-2");
        tokio::time::timeout(Duration::from_secs(5), heard)
            .await
            .unwrap();
        let other = store.subagent_stopped("call-1");
        let other = tokio::time::timeout(Duration::from_millis(300), other).await;
        assert!(other.is_err() && !told.is_finished(), "the rest go on");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn one_subagent_in_the_cloud_is_written_to_and_named() {
        let (_home, runs, server) = fixture().await;
        let mut list = runs.watch();
        let new = runs.new_in_cloud("https://github.com/acme/web.git", "main", "Look");
        let run = runs.create_in_cloud(&new.unwrap()).await.unwrap();
        let (runner, _) = server.launches().next().await;
        let store = server.runner_client(&runner);
        let save = async |after, change| store.save(&Save { after, change }).await;
        save(0, Change::TAKE_INPUTS).await.unwrap();
        let asked = Event::Assistant {
            text: String::new(),
            calls: vec![runner_core::event::Call {
                id: "call-1".into(),
                name: runner_core::subagents::TOOL.into(),
                arguments: serde_json::json!({"description": "look", "task": "Look."}),
            }],
            usage: Default::default(),
            compacted: false,
            paused: false,
            native: serde_json::Value::Null,
        };
        let started = Event::ToolResult {
            call_id: "call-1".into(),
            status: runner_core::event::ToolStatus::Running,
            output: "Started.".into(),
            images: Vec::new(),
            subagent: None,
            page: None,
        };
        let events = vec![asked, started];
        let append = Change::Append {
            events,
            images: Vec::new(),
        };
        save(1, append).await.unwrap();
        assert!(runs.message_subagent(&run, "call-9", "Hi").await.is_err());
        runs.message_subagent(&run, "call-1", "Look again")
            .await
            .unwrap();
        let taken = save(3, Change::TAKE_INPUTS).await.unwrap().inputs;
        assert!(
            matches!(&taken[..], [Event::Subagent { call_id, from: runner_core::event::Sender::User, .. }] if call_id == "call-1"),
            "{taken:?}"
        );
        runs.rename_subagent(&run, "call-1", "Tokens")
            .await
            .unwrap();
        next(&mut list, |runs| {
            let names = runs.iter().find(|listed| listed.id == run);
            names.is_some_and(|listed| {
                listed
                    .subagent_names
                    .get("call-1")
                    .is_some_and(|name| name == "Tokens")
            })
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn runs_here_and_in_the_cloud_are_one_list_newest_first() {
        let (_home, runs, server) = fixture().await;
        let folder = tempfile::tempdir().unwrap();
        let mut list = runs.watch();
        let here = runs
            .create_here(Some(folder.path()), "Fix it here")
            .await
            .unwrap();
        next(&mut list, |runs| {
            runs.iter()
                .any(|run| run.id == here && run.status == Status::Done)
        })
        .await;
        // Both stores record the last activity to the millisecond.
        tokio::time::sleep(Duration::from_millis(1)).await;
        let new = runs.new_in_cloud("https://github.com/acme/web.git", "main", "Fix it there");
        let new = new.unwrap();
        let there = runs.create_in_cloud(&new).await.unwrap();
        assert_eq!(
            runs.create_in_cloud(&new).await.unwrap(),
            there,
            "made once"
        );
        let all = next(&mut list, |runs| runs.len() == 2).await;
        assert_eq!(all[0].id, there);
        assert_eq!(all[0].source, "github.com/acme/web · main");
        assert_eq!(all[1].id, here);
        assert!(runs.mcp_status(&there).is_empty());

        // The run there asks; the answer and Stop reach it.
        let (runner, _) = server.launches().next().await;
        let store = server.runner_client(&runner);
        let save = async |after, change| store.save(&Save { after, change }).await;
        save(0, Change::TAKE_INPUTS).await.unwrap();
        let asked = Event::Asked {
            call_id: "c1".into(),
            tool: "shell".into(),
            scope: "git push".into(),
            reason: "May I push?".into(),
            reviewer: None,
            secrets: Vec::new(),
        };
        save(
            1,
            Change::Wait {
                question: Some(asked),
            },
        )
        .await
        .unwrap();
        next(&mut list, |runs| {
            runs.iter().any(|run| run.status == Status::Asking)
        })
        .await;
        runs.answer(&there, "c1", Answer::Always).await.unwrap();
        let (second, _) = server.launches().next().await;
        let two = server.runner_client(&second);
        let taken = two.save(&Save {
            after: 2,
            change: Change::TAKE_INPUTS,
        });
        let answered = Event::Answered {
            call_id: "c1".into(),
            answer: Answer::Always,
            by: Answerer::User,
            reason: None,
        };
        assert_eq!(taken.await.unwrap().inputs, [answered]);
        runs.cancel(&there).await.unwrap();
        let stop = two.stopped();
        tokio::time::timeout(Duration::from_secs(2), stop)
            .await
            .unwrap()
            .unwrap();

        // What it shows, from its start, as a run here does.
        let mut updates = runs.watch_run(&there);
        let first = updates.recv().await.unwrap();
        assert!(
            matches!(
                first,
                Update::Saved {
                    seq: 1,
                    event: Event::User { .. },
                    at: Some(_),
                }
            ),
            "{first:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_here_can_have_no_folder() {
        let (_home, runs, _server) = fixture().await;
        let folder = tempfile::tempdir().unwrap();
        runs.create_here(None, "Look it up").await.unwrap();
        let there = runs.create_here(Some(folder.path()), "Fix it").await;
        there.unwrap();
        let new = runs.new_in_cloud("https://github.com/acme/web.git", "main", "Fix it there");
        runs.create_in_cloud(&new.unwrap()).await.unwrap();
        let all = next(&mut runs.watch(), |runs| runs.len() == 3).await;
        let plain: Vec<_> = all.iter().filter(|run| run.plain).collect();
        let [plain] = plain[..] else {
            panic!("{all:?}")
        };
        assert_eq!((&*plain.title, &*plain.source), ("Look it up", "No folder"));
        assert_eq!(plain.place(), "a folder of its own");
        assert!(plain.workspace.as_ref().is_some_and(|own| own.is_dir()));

        let new = NewRun::new("", "", "Clone a project", "gpt-test");
        let id = runs.create_in_cloud(&new).await.unwrap();
        let all = next(&mut runs.watch(), |runs| runs.len() == 4).await;
        let cloud = all.iter().find(|run| run.id == id).unwrap();
        assert!(cloud.plain && cloud.workspace.is_none());
        assert_eq!(cloud.source, "No repository");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn runs_here_and_in_the_cloud_are_managed_alike() {
        let (_home, runs, server) = fixture().await;
        // The models were not listed, so the level last chosen is kept.
        let chosen = runner_core::setup::Defaults {
            model: Some("gpt-chosen".into()),
            effort: Some("high".into()),
            ..Default::default()
        };
        runs.service().set_defaults(&chosen).unwrap();
        let folder = tempfile::tempdir().unwrap();
        let here = runs.create_here(Some(folder.path()), "Fix it").await;
        let here = here.unwrap();
        let new = runs.new_in_cloud("https://github.com/acme/web.git", "main", "Fix it");
        let there = runs.create_in_cloud(&new.unwrap()).await.unwrap();
        let mut list = runs.watch();
        let all = next(&mut list, |runs| runs.len() == 2).await;
        fn uses(run: &Listed) -> (&str, Option<&str>) {
            (&run.model, run.effort.as_deref())
        }
        assert!(
            all.iter()
                .all(|run| uses(run) == ("gpt-chosen", Some("high"))),
            "{all:?}"
        );

        for run in [&here, &there] {
            runs.rename(run, " Another name ").await.unwrap();
            runs.set_model(run, "gpt-other", Some("low")).await.unwrap();
            next(&mut list, |runs| {
                let changed = runs.iter().find(|listed| listed.id == *run).unwrap();
                (&*changed.title, uses(changed)) == ("Another name", ("gpt-other", Some("low")))
            })
            .await;
            runs.set_effort(run, "xhigh").await.unwrap();
            next(&mut list, |runs| {
                let changed = runs.iter().find(|listed| listed.id == *run).unwrap();
                uses(changed) == ("gpt-other", Some("xhigh"))
            })
            .await;
            assert!(runs.rename(run, " ").await.is_err());
            assert!(runs.set_effort(run, " ").await.is_err());
            assert!(runs.set_model(run, "claude-test", Some(" ")).await.is_err());
        }
        let listed = next(&mut runs.watch(), |runs| runs.len() == 2).await;
        assert!(listed.iter().all(|run| run.model == "gpt-other"));
        runs.delete(&here, false).await.unwrap();
        let left = next(&mut list, |runs| runs.len() == 1).await;
        assert_eq!(left[0].id, there);
        runs.delete(&there, false).await.unwrap();
        next(&mut list, |runs| runs.is_empty()).await;
        assert!(runs.send_message(&there, "more").await.is_err());
        assert!(server.client().runs().await.unwrap().is_empty());
    }

    /// A PNG of one red pixel.
    const RED: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

    #[tokio::test(flavor = "multi_thread")]
    async fn new_runs_follow_the_remaining_plan_but_saved_runs_keep_their_model() {
        let (_home, runs, server) = fixture().await;
        add_claude(&runs, &server).await;
        let preferred = "gpt-chosen";
        let defaults = runner_core::setup::Defaults {
            model: Some(preferred.into()),
            effort: Some("low".into()),
            ..Default::default()
        };
        runs.service().set_defaults(&defaults).unwrap();
        let repo = "https://github.com/acme/web.git";
        let first = runs.new_in_cloud(repo, "main", "Look").unwrap();
        assert_eq!(first.model, preferred);
        let saved = runs.create_in_cloud(&first).await.unwrap();
        runs.cloud().sign_out(ChatGpt).await.unwrap();
        assert_eq!(
            runs.service().available_model(preferred),
            Claude.default_model()
        );
        let red: Picture = serde_json::from_value(serde_json::json!(RED)).unwrap();
        let message = Message {
            text: String::new(),
            images: vec![red.clone()],
        };
        let next = runs.new_in_cloud(repo, "main", message).unwrap();
        assert_eq!(next.model, Claude.default_model());
        assert_eq!(next.effort.as_deref(), Some("low"));
        let there = runs.create_in_cloud(&next).await.unwrap();
        let image = runs.image(&there, &red.image.id).await.unwrap();
        assert_eq!(image, Some(red));
        assert_eq!(
            server.client().run(&saved.id).await.unwrap().model,
            preferred
        );
        assert_eq!(runs.service().defaults().unwrap().model(), preferred);
        runs.cloud().sign_out(Claude).await.unwrap();
        assert!(runs.new_in_cloud(repo, "main", "Look").is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn images_go_with_messages_here_and_in_the_cloud() {
        let (_home, runs, server) = fixture().await;
        let red: Picture = serde_json::from_value(serde_json::json!(RED)).unwrap();
        let message = |text: &str, images| Message {
            text: text.into(),
            images: vec![red.clone(); images],
        };
        let folder = tempfile::tempdir().unwrap();
        let here = runs.create_here(Some(folder.path()), message("", 1)).await;
        let new = runs.new_in_cloud("https://github.com/acme/web.git", "main", message("", 1));
        let new = new.unwrap();
        let there = runs.create_in_cloud(&new).await.unwrap();
        for run in [&here.unwrap(), &there] {
            let kept = runs.image(run, &red.image.id).await.unwrap();
            assert_eq!(kept.as_ref(), Some(&red));
            assert_eq!(runs.image(run, "other").await.unwrap(), None);
        }
        let many = message("look", MAX_IMAGES + 1);
        assert!(runs.send_message(&there, many).await.is_err());

        // One that differs only in its images is another message.
        server.faults().lose_next_reply("/messages");
        let error = runs.send_message(&there, message("look", 1)).await;
        assert!(lost(&error.unwrap_err()));
        assert!(runs.arrived(&there, "look [1 image]", 0, 0).await.unwrap());
        assert!(!runs.arrived(&there, "look", 0, 0).await.unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_message_whose_reply_was_lost_is_looked_for_not_sent_twice() {
        let (_home, runs, server) = fixture().await;
        let new = runs.new_in_cloud("https://github.com/acme/web.git", "main", "go");
        let new = new.unwrap();
        let run = runs.create_in_cloud(&new).await.unwrap();
        let (runner, _) = server.launches().next().await;
        let store = server.runner_client(&runner);
        store
            .save(&Save {
                after: 0,
                change: Change::TAKE_INPUTS,
            })
            .await
            .unwrap();

        server.faults().lose_next_reply("/messages");
        let error = runs.send_message(&run, "yes").await.unwrap_err();
        assert!(lost(&error), "{error:#}");
        assert!(runs.arrived(&run, "yes", 1, 0).await.unwrap());
        assert!(!runs.arrived(&run, "no", 1, 0).await.unwrap());

        // The same words again: only a second one counts.
        server.faults().lose_next_reply("/messages");
        let error = runs.send_message(&run, "yes").await.unwrap_err();
        assert!(lost(&error));
        assert!(runs.arrived(&run, "yes", 1, 1).await.unwrap());
        assert!(!runs.arrived(&run, "yes", 1, 2).await.unwrap());

        // Once the agent took them, they are counted among its events.
        store
            .save(&Save {
                after: 1,
                change: Change::TAKE_INPUTS,
            })
            .await
            .unwrap();
        assert!(runs.arrived(&run, "yes", 1, 1).await.unwrap());

        // A server that is away cannot say.
        server.faults().away(Duration::from_secs(30));
        assert!(runs.arrived(&run, "yes", 1, 1).await.is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_message_is_taken_back_here_and_in_the_cloud() {
        let (_home, runs, server) = fixture().await;
        let folder = tempfile::tempdir().unwrap();
        let here = runs.create_here(Some(folder.path()), "go").await.unwrap();
        // The agent has it, or is about to.
        assert_eq!(runs.unsend(&here, 0, "go").await.unwrap(), None);

        let new = runs.new_in_cloud("https://github.com/acme/web.git", "main", "go");
        let there = runs.create_in_cloud(&new.unwrap()).await.unwrap();
        runs.send_message(&there, "yes").await.unwrap();
        let back = runs.unsend(&there, 1, "yes").await.unwrap();
        assert_eq!(back, Some("yes".into()));

        // If the reply is lost, it is gone all the same.
        runs.send_message(&there, "yes").await.unwrap();
        server.faults().lose_next_reply("/unsend");
        let error = runs.unsend(&there, 1, "yes").await.unwrap_err();
        assert!(lost(&error), "{error:#}");
        assert_eq!(runs.unsend(&there, 1, "yes").await.unwrap(), None);
    }
}
