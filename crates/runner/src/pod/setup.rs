//! The user's own setup in a cloud run: their standing instructions, skills
//! and MCP servers, as the server holds them. The agent changes it here as
//! on the Mac, once the user allows each change; the server makes it only
//! then, and the app makes it on the Mac too. Web servers are reached through
//! the server, which signs them in; a command runs on the Mac alone.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use anyhow::{Result, bail};
use api::automation::Spec;
use api::{Loaded, Run, RunnerClient, RunnerServer, RunnerSetup, cloud_refuses};
use runner_core::Provider;
use runner_core::event::Place;
use runner_core::mcp::{Bearer, Server, Start, ToStart};
use runner_core::model::ModelChoice;
use runner_core::project::{Action, Notes, Workspace};
use runner_core::rules::Rule;
use runner_core::setup::{Change, Defaults, LEFT_OUT, Schedule, Setup};
use runner_core::skills::{self, Skill};
use runner_core::tools::visible;

/// Why a server that is a command does not start in the cloud.
const COMMAND: &str = "it is a command on the user's Mac, so it runs only in runs there";

pub struct PodSetup {
    client: RunnerClient,
    status: Mutex<RunnerSetup>,
    run: Run,
    /// The saved project it is in.
    project: Option<String>,
    /// As this turn has them, with what it changed.
    project_notes: Mutex<Option<Notes>>,
    /// Where the project's conversation can start workers.
    project_workspaces: Vec<Workspace>,
    /// Where the skills are written out, for the agent to read.
    skills: PathBuf,
    /// The folder servers start in.
    work: PathBuf,
    about: String,
    bearer: Bearer,
}

impl PodSetup {
    pub fn new(
        client: RunnerClient,
        loaded: &Loaded,
        work: &Path,
        about: String,
        bearer: Bearer,
    ) -> Self {
        let setup = Self {
            client,
            status: Mutex::new(RunnerSetup::default()),
            run: loaded.run.clone(),
            project: loaded.project.clone(),
            project_notes: Mutex::new(loaded.project_notes.clone()),
            project_workspaces: loaded.project_workspaces.clone(),
            skills: work.join("skills"),
            work: work.into(),
            about,
            bearer,
        };
        // Even before the app sends a setup, the agent may start one here.
        setup.keep(loaded.setup.clone().unwrap_or_default());
        setup
    }

    fn now(&self) -> RunnerSetup {
        self.status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Go by `status` from now on, with its skills written out afresh.
    fn keep(&self, status: RunnerSetup) {
        let _ = std::fs::remove_dir_all(&self.skills);
        for skill in &status.skills {
            let folder = self.skills.join(&skill.name);
            for (path, text) in &skill.files {
                let path = folder.join(path);
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(path, text);
            }
        }
        *self.status.lock().unwrap_or_else(PoisonError::into_inner) = status;
    }

    /// The user's servers, as this run starts them.
    pub fn servers(&self) -> Vec<ToStart> {
        let status = self.now();
        let servers = status.servers.iter();
        let usable = servers.filter(|(_, server)| !server.disabled);
        usable
            .map(|(name, server)| (name.clone(), self.start_of(name, server)))
            .collect()
    }

    /// How the server `name` starts here: on the web, through the server,
    /// which adds its headers and sign-in.
    fn start_of(&self, name: &str, server: &RunnerServer) -> Result<Start, String> {
        if server.address.is_none() {
            return Err(COMMAND.into());
        }
        let relayed = Server {
            url: Some(self.client.mcp_url(name)),
            startup_timeout_seconds: server.startup_timeout_seconds,
            timeout_seconds: server.timeout_seconds,
            ..Server::default()
        };
        Ok(Start {
            server: relayed,
            dir: self.work.clone(),
            values: Default::default(),
            bearer: Some(self.bearer.clone()),
        })
    }
}

#[async_trait::async_trait]
impl Setup for PodSetup {
    fn auto_resume(&self) -> bool {
        self.status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .auto_resume
    }

    fn coordinator(&self) -> bool {
        self.run.coordinator
    }

    fn project_notes(&self) -> Option<Notes> {
        let notes = self.project_notes.lock();
        notes.unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn project_workspaces(&self) -> &[Workspace] {
        &self.project_workspaces
    }

    async fn review_project(
        &self,
        call_id: &str,
        action: &Action,
    ) -> Result<Vec<runner_core::event::Event>> {
        Ok(self.client.review_project(call_id, action).await?)
    }

    async fn project_action(&self, call_id: &str, action: &Action) -> Result<String> {
        let reply = self.client.project_action(call_id, action).await?;
        let notes = self.project_notes.lock();
        if let Some(notes) = &mut *notes.unwrap_or_else(PoisonError::into_inner)
            && action.is_memory()
        {
            let now = SystemTime::UNIX_EPOCH.elapsed().unwrap_or_default();
            // The server made this change to its own, which count.
            let _ = notes.apply(action, &self.run.id, now.as_millis() as i64);
        }
        Ok(reply)
    }

    async fn show(&self) -> Result<String> {
        if self.run.coordinator {
            return Ok("The server tells it nothing of the user's servers and skills.\n".into());
        }
        let status = self.now();
        let mut text = String::from(
            "MCP servers, the user's own. In the cloud, web servers are reached through \
             the gratefulagents server, signed in there; commands run only on the user's Mac.\n",
        );
        if status.servers.is_empty() {
            text.push_str("- none\n");
        }
        for (name, server) in &status.servers {
            let notes = [
                (server.left_out, LEFT_OUT),
                (server.disabled && !server.left_out, "switched off"),
                (server.address.is_none(), "runs only on the Mac"),
                (server.signed_in, "signed in for the cloud"),
            ];
            let notes: Vec<&str> = notes
                .iter()
                .filter(|(on, _)| *on)
                .map(|(_, note)| *note)
                .collect();
            text.push_str(&format!(
                "- {} ({}): {}\n",
                visible(name),
                notes.join(", "),
                described(server).describe()
            ));
        }
        let skills: Vec<String> = skills::find(&self.skills)
            .into_iter()
            .map(|skill| format!("- {}: {}", skill.name, skill.path.display()))
            .collect();
        text.push_str(&format!(
            "\nSkills, the user's own:\n{}\n",
            match skills.is_empty() {
                true => "- none".to_owned(),
                false => skills.join("\n"),
            }
        ));
        text.push_str(&format!(
            "\nThis run uses {} ({}). The default for new runs is set in the app.\n",
            Provider::for_model(&self.run.model).name(),
            visible(&self.run.model),
        ));
        text.push_str(&format!(
            "\nStanding instructions for every project: {}\n",
            match status.instructions {
                Some(_) => "as in your instructions above",
                None => "none yet",
            }
        ));
        if !status.values.is_empty() {
            let names: Vec<String> = status.values.iter().map(|name| visible(name)).collect();
            text.push_str(&format!(
                "\nValues the user typed in, by name: {}\n",
                names.join(", ")
            ));
        }
        text.push_str(&format!("\n{}\n", cloud_refuses()));
        Ok(text)
    }

    /// What the pod knows of the server `name`: never what signs it in.
    async fn server(&self, name: &str) -> Result<Option<Server>> {
        Ok(self.now().servers.get(name).map(described))
    }

    async fn missing(&self, names: &[String]) -> Result<Vec<String>> {
        let given = self.now().values;
        Ok(names
            .iter()
            .filter(|name| !given.contains(name))
            .cloned()
            .collect())
    }

    async fn preview(&self, schedule: &Schedule) -> Result<(String, String)> {
        let spec = Spec::in_cloud(schedule, &self.run, self.project.as_deref())?;
        Ok(spec.preview(Place::Cloud)?)
    }

    async fn change(&self, change: &Change, _call_id: &str) -> Result<()> {
        if let Some(why) = self.refuses(change) {
            bail!("{why}");
        }
        let status = self.client.change_setup(change).await?;
        self.keep(status);
        Ok(())
    }

    async fn start(&self, name: &str) -> Result<Option<Result<Start, String>>> {
        let status = self.now();
        let server = status.servers.get(name);
        Ok(server.map(|server| match server {
            RunnerServer { left_out: true, .. } => Err(format!("it is {LEFT_OUT}")),
            RunnerServer { disabled: true, .. } => Err("the user switched it off".to_owned()),
            _ => self.start_of(name, server),
        }))
    }

    async fn instructions(&self) -> Result<Option<String>> {
        Ok(self.now().instructions)
    }

    async fn skills(&self) -> Result<Vec<Skill>> {
        Ok(skills::find(&self.skills))
    }

    async fn defaults(&self) -> Result<Defaults> {
        bail!("{}", cloud_refuses())
    }

    async fn models(&self) -> Result<Vec<ModelChoice>> {
        bail!("{}", cloud_refuses())
    }

    async fn rules(&self) -> Result<Vec<Rule>> {
        Ok(Vec::new())
    }

    fn about_workspace(&self) -> Option<String> {
        Some(self.about.clone())
    }

    fn refuses(&self, change: &Change) -> Option<String> {
        match change {
            Change::Connect { .. }
            | Change::SignIn { .. }
            | Change::SetDefaults { .. }
            | Change::AllowCommand { .. }
            | Change::ForgetCommand { .. } => Some(cloud_refuses().into()),
            _ => None,
        }
    }
}

/// A server as the pod knows it, to show: its shown address, or the name of
/// its program, and nothing else of its settings.
fn described(server: &RunnerServer) -> Server {
    let mut shown = match (&server.address, &server.program) {
        (Some(address), _) => Server::url(address.clone()),
        (None, program) => Server::command(program.clone().unwrap_or_default(), Vec::new()),
    };
    shown.disabled = server.disabled;
    shown.startup_timeout_seconds = server.startup_timeout_seconds;
    shown.timeout_seconds = server.timeout_seconds;
    shown
}
