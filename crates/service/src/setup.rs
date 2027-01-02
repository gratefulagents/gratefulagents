//! The gratefulagents setup, as one run's agent sees and changes it: the files in
//! the app's home. The agent's own tools cannot reach them; it changes them
//! only through here, once the user has allowed each change.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use api::automation::Spec;
use runner_core::connectors;
use runner_core::event::Place;
use runner_core::mcp::{self, Config, Server, Start};
use runner_core::model::ModelChoice;
use runner_core::project::{Action, Notes, Project, Workspace};
use runner_core::rules::Rule;
use runner_core::setup::{self as agent, Change, Defaults, Schedule, Setup};
use runner_core::skills::{self, Skill};
use runner_core::tools::visible;

use crate::{McpServer, Service, project_file};

/// How a page the user has to see opens, such as where to sign in.
pub type Opener = Arc<dyn Fn(String) + Send + Sync>;

/// Unlike opening a Service, inspection must neither take the lock nor
/// interrupt an existing run. Only read the files used by a new local task.
pub async fn inspect_prompt(
    home: &Path,
    workspace: &Path,
    model: Option<String>,
    child: bool,
) -> Result<runner_core::prompts::Inspection> {
    let mut defaults = read_defaults(&home.join("settings.json"))?;
    if model.is_some() {
        defaults.model = model;
    }
    let rules = crate::rules::load(&home.join("commands.json"))?
        .remove(workspace)
        .unwrap_or_default();
    let user = skills::find(&home.join("skills"));
    let standing = read_instructions(&home.join("AGENTS.md"))?;
    runner_core::prompts::inspect(workspace, &defaults, &rules, standing, &user, child).await
}

fn read_defaults(file: &Path) -> Result<Defaults> {
    match std::fs::read_to_string(file) {
        Ok(text) => serde_json::from_str(&text)
            .with_context(|| format!("could not read {}", file.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Defaults::default()),
        Err(error) => Err(error).with_context(|| format!("could not read {}", file.display())),
    }
}

fn read_instructions(file: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(file) {
        Ok(text) if text.trim().is_empty() => Ok(None),
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("could not read {}", file.display())),
    }
}

#[derive(Clone)]
pub(crate) struct RunSetup {
    pub(crate) service: Service,
    pub(crate) run: crate::Run,
    pub(crate) context: Option<Project>,
    /// Those of `context`, with what this turn changed.
    pub(crate) notes: Arc<Mutex<Notes>>,
    pub(crate) running: Arc<crate::Running>,
}

const NO_FOLDER: &str = "this run has no folder, so there is no project to allow a command in";

impl RunSetup {
    pub(crate) fn new(
        service: Service,
        run: crate::Run,
        context: Option<Project>,
        running: Arc<crate::Running>,
    ) -> Self {
        let notes = context.as_ref().map(|project| project.notes.clone());
        Self {
            service,
            run,
            context,
            notes: Arc::new(Mutex::new(notes.unwrap_or_default())),
            running,
        }
    }

    /// The workspace, if a project is in it.
    fn project(&self) -> Option<&Path> {
        self.run.folder().map(|_| Path::new(&self.run.workspace))
    }

    async fn automation(&self, schedule: &Schedule) -> Result<Spec> {
        let project = self.context.as_ref().and_then(|p| p.id.as_deref());
        self.run.automation(schedule, project).await
    }
}

impl Service {
    /// The user's standing instructions, which every run reads before the
    /// project's.
    pub fn instructions_file(&self) -> PathBuf {
        self.0.home.join("AGENTS.md")
    }

    fn settings_file(&self) -> PathBuf {
        self.0.home.join("settings.json")
    }

    /// What new runs start with.
    pub fn defaults(&self) -> Result<Defaults> {
        read_defaults(&self.settings_file())
    }

    /// Change what new runs start with.
    pub fn set_defaults(&self, defaults: &Defaults) -> Result<()> {
        let text = serde_json::to_string_pretty(defaults)?;
        mcp::write_private(&self.settings_file(), &text)
    }

    /// Where the user's skills are, each in a folder of its own.
    pub fn skills_dir(&self) -> PathBuf {
        self.0.home.join("skills")
    }

    /// Save a skill, replacing any of the same name: its files are written in
    /// a folder of their own first, which then takes the old one's place.
    fn write_skill(
        &self,
        name: &str,
        description: &str,
        text: &str,
        files: &std::collections::BTreeMap<String, String>,
    ) -> Result<()> {
        static WRITING: Mutex<()> = Mutex::new(());
        let _writing = crate::lock(&WRITING);
        let dir = self.skills_dir();
        anyhow::ensure!(
            !dir.join(name).join(skills::DISABLED).try_exists()?,
            "The skill {name} is off. Turn it on in Plugins before changing it."
        );
        let new = dir.join(format!(".new-{name}"));
        let _ = std::fs::remove_dir_all(&new);
        mcp::write_private(
            &new.join("SKILL.md"),
            &skills::skill_md(name, description, text),
        )?;
        for (path, text) in files {
            mcp::write_private(&new.join(path), text)?;
        }
        let folder = dir.join(name);
        if folder.exists() {
            std::fs::remove_dir_all(&folder)?;
        }
        std::fs::rename(&new, &folder)?;
        Ok(())
    }

    pub fn instructions(&self) -> Result<Option<String>> {
        read_instructions(&self.instructions_file())
    }

    /// Only the reviewer sees these, not the agent or its setup tool.
    pub fn reviewer_instructions(&self) -> Result<Option<String>> {
        let text = read_instructions(&self.0.home.join("reviewer.md"))?;
        if let Some(text) = &text {
            runner_core::review::check_settings(text)?;
        }
        Ok(text)
    }

    pub fn set_reviewer_instructions(&self, text: &str) -> Result<()> {
        runner_core::review::check_settings(text)?;
        mcp::write_private(&self.0.home.join("reviewer.md"), text)
    }

    /// Change the standing instructions, one change at a time.
    fn change_instructions(&self, change: impl FnOnce(&str) -> Result<String>) -> Result<()> {
        static WRITING: Mutex<()> = Mutex::new(());
        let _writing = crate::lock(&WRITING);
        let now = self.instructions()?.unwrap_or_default();
        mcp::write_private(&self.instructions_file(), &change(&now)?)
    }

    /// The user's skills, for every project.
    pub fn skills(&self) -> Vec<Skill> {
        skills::find(&self.skills_dir())
    }

    /// Delete one of the user's skills, with every file in its folder.
    pub fn remove_skill(&self, name: &str) -> Result<()> {
        skills::check_name(name)?;
        let folder = self.skills_dir().join(name);
        std::fs::remove_dir_all(&folder)
            .with_context(|| format!("could not delete {}", folder.display()))
    }

    /// Make here a change that a run in the cloud made to the server's copy
    /// of the setup, which the user allowed there. One that is made already,
    /// or whose server, skill or paragraph is gone, has nothing left to do;
    /// an error means it could not be made now.
    pub fn make_cloud_change(&self, change: &Change) -> Result<()> {
        let servers = || Config::load(&self.mcp_file()).map(|config| config.servers);
        let said = || self.instructions().map(Option::unwrap_or_default);
        match change {
            Change::AddServer { name, server } => self.set_mcp_server(name, server.clone()),
            Change::RemoveServer { name } | Change::SwitchServer { name, .. }
                if !servers()?.contains_key(name) =>
            {
                Ok(())
            }
            Change::RemoveServer { name } => self.remove_mcp_server(name),
            Change::SwitchServer { name, on } => self.switch_mcp_server(name, *on),
            Change::Remember { text } if agent::forgotten(&said()?, text).is_some() => Ok(()),
            Change::Remember { text } => {
                self.change_instructions(|now| Ok(agent::remembered(now, text)))
            }
            Change::Forget { text } => self.change_instructions(|now| {
                Ok(agent::forgotten(now, text).unwrap_or_else(|| now.to_owned()))
            }),
            Change::WriteSkill {
                name,
                description,
                text,
                files,
            } => self.write_skill(name, description, text, files),
            Change::RemoveSkill { name } if !self.skills_dir().join(name).exists() => Ok(()),
            Change::RemoveSkill { name } => self.remove_skill(name),
            // Cloud schedules stay in the cloud. The rest are Mac-only.
            Change::CreateAutomation(_)
            | Change::Connect { .. }
            | Change::SignIn { .. }
            | Change::SetDefaults { .. }
            | Change::AllowCommand { .. }
            | Change::ForgetCommand { .. } => Ok(()),
        }
    }

    /// Open pages the user has to see with `open`, rather than in their
    /// browser.
    pub fn open_pages_with(&self, open: impl Fn(String) + Send + Sync + 'static) {
        *crate::lock(&self.0.opener) = Arc::new(open);
    }
}

/// Open `page` in the user's browser.
pub(crate) fn browse(page: String) {
    if page.starts_with("https://") || page.starts_with("http://") {
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let _ = std::process::Command::new(opener).arg(page).spawn();
    }
}

#[async_trait::async_trait]
impl Setup for RunSetup {
    fn auto_resume(&self) -> bool {
        self.service
            .defaults()
            .is_ok_and(|settings| settings.auto_resume)
    }

    fn coordinator(&self) -> bool {
        self.run.coordinator
    }

    fn project_notes(&self) -> Option<Notes> {
        let notes = || crate::lock(&self.notes).clone();
        self.context.is_some().then(notes)
    }

    fn project_workspaces(&self) -> &[Workspace] {
        let project = self.context.as_ref();
        project.map(|p| p.workspaces.as_slice()).unwrap_or_default()
    }

    async fn project_action(&self, call_id: &str, action: &Action) -> Result<String> {
        self.dispatch(call_id, action).await
    }

    async fn review_project(
        &self,
        call_id: &str,
        action: &Action,
    ) -> Result<Vec<runner_core::event::Event>> {
        self.review_action(call_id, action).await
    }

    async fn show(&self) -> Result<String> {
        if self.run.coordinator {
            return Ok(format!(
                "This Mac tells it nothing of the user's servers and skills.\n\n\
                 This Mac’s time zone: {}.\n",
                api::automation::local_timezone()
            ));
        }
        let service = &self.service;
        let project = self.project();
        let servers = service.servers_in(project, self.run.folder())?;
        let allowed = service.allowed_servers(&self.run).await?;
        let and_project = |file: Option<PathBuf>| match file {
            Some(file) => format!(", this project's in {}", file.display()),
            None => String::new(),
        };
        let mut text = format!(
            "MCP servers. The user's own are in {}{}.\n",
            service.mcp_file().display(),
            and_project(project.map(project_file))
        );
        if servers.is_empty() {
            text.push_str("- none\n");
        }
        for McpServer {
            name,
            server,
            project,
            trusted,
            shadowed,
            signed_in,
        } in servers
        {
            let used = allowed.has(&name);
            let notes = [
                (!project, "the user's"),
                (project, "this project's"),
                (project && !trusted, "not trusted, so it does not start"),
                (
                    shadowed && used,
                    "the user's of the same name starts instead",
                ),
                (!project && !used, agent::LEFT_OUT),
                (server.disabled, "switched off"),
                (signed_in, "signed in"),
            ];
            let notes: Vec<&str> = notes
                .iter()
                .filter(|(on, _)| *on)
                .map(|(_, note)| *note)
                .collect();
            let name = visible(&name);
            text.push_str(&format!(
                "- {name} ({}): {}\n",
                notes.join(", "),
                server.describe()
            ));
        }
        text.push_str("\nThe directory, for connect:\n");
        let own = Config::load(&service.mcp_file())?.servers;
        for connector in connectors::ALL {
            let connected = own.values().any(|server| connector.is(server));
            text.push_str(&format!(
                "- {}: {}. {}{}\n",
                connector.name,
                connector.title,
                connector.about,
                if connected { " (connected)" } else { "" }
            ));
        }
        let mut lines: Vec<String> = Vec::new();
        let skills_dir = project.map(skills::project_dir);
        let of_project = skills_dir.as_deref().map(skills::find);
        for (skills, whose) in [
            (self.skills().await?, "yours"),
            (of_project.unwrap_or_default(), "this project's"),
        ] {
            for Skill { name, path, .. } in skills {
                lines.push(format!("- {name} ({whose}): {}", path.display()));
            }
        }
        text.push_str(&format!(
            "\nSkills. The user's are in {}{}.\n{}\n",
            service.skills_dir().display(),
            and_project(skills_dir),
            match lines.is_empty() {
                true => "- none".to_owned(),
                false => lines.join("\n"),
            }
        ));
        text.push_str(&format!(
            "\nNew runs use the model {}, as {} has it.\n",
            service.available_model(service.defaults()?.model()),
            service.settings_file().display()
        ));
        text.push_str(&format!(
            "\nThis Mac’s time zone: {}.\n",
            api::automation::local_timezone()
        ));
        let file = service.instructions_file();
        let standing = self.instructions().await?;
        text.push_str(&format!(
            "\nStanding instructions for every project, in {}: {}\n",
            file.display(),
            match standing {
                Some(_) => "as in your instructions above",
                None => "none yet",
            }
        ));
        let rules = self.rules().await?;
        if !rules.is_empty() {
            text.push_str("\nAlways run outside the sandbox in this project:\n");
            for rule in rules {
                text.push_str(&format!("- {}\n", rule.shown()));
            }
        }
        let names = service.value_names()?;
        if !names.is_empty() {
            text.push_str(&format!(
                "\nValues the user typed in, by name: {}\n",
                names
                    .iter()
                    .map(|name| visible(name))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        Ok(text)
    }

    async fn server(&self, name: &str) -> Result<Option<Server>> {
        let config = Config::load(&self.service.mcp_file())?;
        Ok(config.servers.get(name).cloned())
    }

    async fn missing(&self, names: &[String]) -> Result<Vec<String>> {
        let values = self.service.values()?;
        let given = |name: &String| values.contains_key(name) || std::env::var_os(name).is_some();
        Ok(names.iter().filter(|name| !given(name)).cloned().collect())
    }

    async fn preview(&self, schedule: &Schedule) -> Result<(String, String)> {
        Ok(self.automation(schedule).await?.preview(Place::Mac)?)
    }

    async fn change(&self, change: &Change, call_id: &str) -> Result<()> {
        anyhow::ensure!(
            !self.coordinator() || matches!(change, Change::CreateAutomation(_)),
            agent::ONLY_SCHEDULES
        );
        let service = &self.service;
        let made = match change {
            Change::Connect { name } => {
                let connector = connectors::named(name)
                    .with_context(|| format!("{name} is not in the directory"))?;
                let open = crate::lock(&service.0.opener).clone();
                service.connect(connector, |page| open(page)).await
            }
            Change::AddServer { name, server } => service.set_mcp_server(name, server.clone()),
            Change::RemoveServer { name } => service.remove_mcp_server(name),
            Change::SwitchServer { name, on } => service.switch_mcp_server(name, *on),
            Change::SignIn { name } => {
                let server = self
                    .server(name)
                    .await?
                    .with_context(|| format!("there is no server named {name}"))?;
                let open = crate::lock(&service.0.opener).clone();
                service.sign_in_mcp_server(&server, |page| open(page)).await
            }
            Change::Remember { text } => {
                service.change_instructions(|now| Ok(agent::remembered(now, text)))
            }
            Change::WriteSkill {
                name,
                description,
                text,
                files,
            } => service.write_skill(name, description, text, files),
            // The level stays, for each run to have if its model does.
            Change::SetDefaults { model } => service.set_defaults(&Defaults {
                model: Some(model.clone()),
                ..service.defaults()?
            }),
            Change::CreateAutomation(schedule) => {
                let spec = self.automation(schedule).await?;
                let events = service.all_events(&self.run.id).await?;
                let calls = api::allowed(&events, change, Some(&spec.scope(Place::Mac)));
                anyhow::ensure!(
                    calls.iter().any(|id| id == call_id),
                    "The automation settings changed since you were asked. Nothing was saved."
                );
                service
                    .write_automation(api::automation::Change::create(spec))
                    .await
            }
            Change::AllowCommand { .. } => {
                let rules = change.rules().context("the command cannot be covered")?;
                service.add_rules(self.run.folder().context(NO_FOLDER)?, rules)
            }
            Change::ForgetCommand { command } => {
                let folder = self.run.folder().context(NO_FOLDER)?;
                let rules = service.rules(folder)?;
                let rule = rules.iter().find(|rule| rule.shown() == *command);
                service.remove_rule(folder, rule.context("it is not there any more")?)
            }
            Change::RemoveSkill { name } => service.remove_skill(name),
            Change::Forget { text } => service.change_instructions(|now| {
                agent::forgotten(now, text)
                    .context("the standing instructions have no such paragraph")
            }),
        };
        made?;
        match change.wants() {
            Some(name) => service.allow_server(&self.run, name).await,
            None => Ok(()),
        }
    }

    async fn instructions(&self) -> Result<Option<String>> {
        self.service.instructions()
    }

    async fn skills(&self) -> Result<Vec<Skill>> {
        Ok(self.service.skills())
    }

    async fn defaults(&self) -> Result<Defaults> {
        let mut defaults = self.service.defaults()?;
        defaults.model = Some(self.service.available_model(defaults.model()).to_owned());
        Ok(defaults)
    }

    async fn models(&self) -> Result<Vec<ModelChoice>> {
        self.service.models().await
    }

    async fn rules(&self) -> Result<Vec<Rule>> {
        let folder = self.run.folder();
        folder.map_or(Ok(Vec::new()), |folder| self.service.rules(folder))
    }

    fn about_workspace(&self) -> Option<String> {
        match &self.run.worktree {
            Some(worktree) => Some(worktree.about()),
            None => self.run.plain.then(|| match self.context {
                Some(_) => crate::plain::IN_PROJECT.into(),
                None => crate::plain::ABOUT.into(),
            }),
        }
    }

    fn refuses(&self, change: &Change) -> Option<String> {
        let of_project = matches!(
            change,
            Change::AllowCommand { .. } | Change::ForgetCommand { .. }
        );
        (of_project && self.run.folder().is_none()).then(|| NO_FOLDER.into())
    }

    async fn start(&self, name: &str) -> Result<Option<Result<Start, String>>> {
        if self.coordinator() {
            return Ok(None);
        }
        let allowed = self.service.allowed_servers(&self.run).await?;
        let usable = self
            .service
            .usable(self.project(), self.run.folder(), &allowed);
        Ok(usable
            .into_iter()
            .find(|(started, _)| started == name)
            .map(|(_, start)| start))
    }
}
