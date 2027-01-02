//! The gratefulagents setup, as the agent sees and changes it when the user asks:
//! their MCP servers, standing instructions, skills, automations and the model
//! new runs use, through the tools `setup` and `change_setup`.
//!
//! Every change is the user's to answer: the reviewer never answers one, and
//! "always" never covers one. What the user is asked is in our own words, with
//! exactly what would be saved, and that is what is saved. A secret is never
//! in it: the settings name it as `${NAME}`, and the user types its value into
//! the question, which keeps it apart from the run.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use rig_core::completion::ToolDefinition;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::connectors::{self, Connector};
use crate::event::{Call, ToolStatus};
use crate::mcp::{self, Server, Servers, Start, Status};
use crate::model::ModelChoice;
use crate::rules::{self, Rule};
use crate::skills::{self, Skill};
use crate::tools::{Decider, Question, visible};

/// The tool that shows the setup and the guide, and changes nothing.
pub const SHOW: &str = "setup";
/// The tool that asks the user to make one change.
pub const CHANGE: &str = "change_setup";

/// How long a change may take, such as a sign-in the user has to finish,
/// before it is given up.
const SIGN_IN: Duration = Duration::from_secs(300);
/// The longest standing instruction, and all of them: every request carries
/// them.
const MAX_INSTRUCTION: usize = 2 * 1024;
const MAX_INSTRUCTIONS: usize = 16 * 1024;

/// Where the agent finds and changes the gratefulagents setup. On a laptop it is the
/// files in the app's home; in a pod it will be the server.
#[async_trait::async_trait]
pub trait Setup: Send + Sync {
    /// What is set up now, as the agent is told it.
    async fn show(&self) -> Result<String>;
    /// The user's own server `name`, if there is one.
    async fn server(&self, name: &str) -> Result<Option<Server>>;
    /// Those of `names` that nothing gives a value yet.
    async fn missing(&self, names: &[String]) -> Result<Vec<String>>;
    /// Make `change`, which the user allowed. A sign-in returns once the
    /// user has signed in.
    async fn change(&self, change: &Change, call_id: &str) -> Result<()>;
    /// The exact schedule and the question to show before saving it here.
    async fn preview(&self, schedule: &Schedule) -> Result<(String, String)>;
    /// How the server `name` starts in this run now: None if there is no
    /// such server, or why it may not start.
    async fn start(&self, name: &str) -> Result<Option<Result<Start, String>>>;
    /// The user's standing instructions, for every run in every project.
    async fn instructions(&self) -> Result<Option<String>>;
    /// The user's skills, for every project.
    async fn skills(&self) -> Result<Vec<Skill>>;
    /// What new runs start with.
    async fn defaults(&self) -> Result<Defaults>;

    /// Whether to wait for a plan reset instead of ending the turn.
    fn auto_resume(&self) -> bool {
        false
    }

    /// The models there are to choose from.
    async fn models(&self) -> Result<Vec<ModelChoice>>;

    /// The commands the user always lets run outside the sandbox in this
    /// project.
    async fn rules(&self) -> Result<Vec<Rule>>;

    /// This run's project, never the user's global or synced settings. As they
    /// are now: this turn may have changed them.
    fn project_notes(&self) -> Option<crate::project::Notes> {
        None
    }

    /// The project conversation's choices for starting a worker.
    fn project_workspaces(&self) -> &[crate::project::Workspace] {
        &[]
    }

    fn coordinator(&self) -> bool {
        false
    }

    /// A trusted store may review and perform a coordinator call in one
    /// operation. Returns its saved answer and result, or why to ask the user.
    async fn review_project(
        &self,
        _call_id: &str,
        _action: &crate::project::Action,
    ) -> Result<crate::project::Reviewed> {
        Ok(crate::project::Reviewed::unavailable())
    }

    async fn project_action(
        &self,
        _call_id: &str,
        _action: &crate::project::Action,
    ) -> Result<String> {
        bail!("This run has no project.")
    }

    /// What the agent and the reviewer have to know of the folder this run
    /// works in, if it is not simply the user's own.
    fn about_workspace(&self) -> Option<String> {
        None
    }

    /// Why `change` cannot be made from here, if it cannot: in the cloud,
    /// what needs the user's browser or this Mac.
    fn refuses(&self, _change: &Change) -> Option<String> {
        None
    }
}

/// What new runs start with, where the user chose.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Defaults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// How hard the model thinks, as the provider names the level. None leaves it
    /// to the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Continue a turn when the provider's usage limit resets.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_resume: bool,
}

impl Defaults {
    /// The model new runs use.
    pub fn model(&self) -> &str {
        self.model
            .as_deref()
            .unwrap_or(crate::chatgpt::DEFAULT_MODEL)
    }
}

/// An agent can schedule work in this run's project, not choose another path.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schedule {
    pub name: String,
    pub prompt: String,
    pub cron: String,
    pub timezone: String,
    #[serde(default)]
    pub target: Where,
    pub branch: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Where {
    #[default]
    Current,
    Empty,
    Folder,
    Worktree,
    /// No run of its own: a message to the project's conversation.
    Project,
}

/// One change, as the model asks for it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum Change {
    /// Sign the user in to a service in the directory, and add it to their
    /// servers.
    Connect {
        name: String,
    },
    /// Add one of the user's servers, or replace one of the same name.
    AddServer {
        name: String,
        server: Server,
    },
    RemoveServer {
        name: String,
    },
    SwitchServer {
        name: String,
        on: bool,
    },
    SignIn {
        name: String,
    },
    /// Add a paragraph to the user's standing instructions.
    Remember {
        text: String,
    },
    /// Remove one.
    Forget {
        text: String,
    },
    /// Save one of the user's skills, or replace the one of that name.
    WriteSkill {
        name: String,
        description: String,
        /// Its instructions, after the front matter of its SKILL.md.
        text: String,
        /// Its other files, by their paths in its folder.
        #[serde(default)]
        files: BTreeMap<String, String>,
    },
    RemoveSkill {
        name: String,
    },
    /// Change the model new runs use. A run under way keeps its own.
    SetDefaults {
        model: String,
    },
    CreateAutomation(Schedule),
    /// Always let a command run outside the sandbox in this workspace.
    AllowCommand {
        command: String,
        /// With none at all, for one that makes a sandbox of its own.
        #[serde(default)]
        no_sandbox: bool,
    },
    /// Ask about one again, given as it is listed.
    ForgetCommand {
        command: String,
    },
}

impl Change {
    /// The rules of an allowed command.
    pub fn rules(&self) -> Option<Vec<Rule>> {
        match self {
            Self::AllowCommand {
                command,
                no_sandbox,
            } => rules::offer(command, *no_sandbox),
            _ => None,
        }
    }

    /// The server the user wants in the run that asked, if this is about one.
    /// The run's project uses it from then on, if that leaves out any.
    pub fn wants(&self) -> Option<&str> {
        match self {
            Self::Connect { name }
            | Self::AddServer { name, .. }
            | Self::SwitchServer { name, on: true } => Some(name),
            _ => None,
        }
    }
}

pub fn definitions() -> Vec<ToolDefinition> {
    let tool = |name: &str, description: &str, parameters| {
        let name = name.try_into().expect("our tool names are valid");
        ToolDefinition::new(name, description, parameters)
    };
    let strings = json!({"type": "object", "additionalProperties": {"type": "string"}});
    let directory: Vec<&str> = connectors::ALL.iter().map(|one| one.name).collect();
    let directory = directory.join(", ");
    vec![
        tool(
            SHOW,
            "Show setup and guide. Call before answering questions about gratefulagents, changing setup or scheduling runs.",
            json!({"type": "object", "properties": {}}),
        ),
        tool(
            CHANGE,
            &format!(
                "Ask approval for one change. Use create_automation for recurring runs. \
                 If a needed service lacks tools, offer it with connect: {directory}."
            ),
            json!({
                "type": "object",
                "properties": {
                    "change": {
                        "type": "string",
                        "enum": [
                            "connect", "add_server", "remove_server", "switch_server", "sign_in",
                            "remember", "forget", "write_skill", "remove_skill", "set_defaults",
                            "allow_command", "forget_command", "create_automation",
                        ],
                    },
                    "name": {"type": "string"},
                    "prompt": {"type": "string", "description": "create_automation: task for each fresh run. Also give name, cron and timezone."},
                    "cron": {"type": "string"},
                    "timezone": {"type": "string"},
                    "target": {"type": "string", "enum": ["current", "empty", "folder", "worktree", "project"]},
                    "branch": {"type": "string"},
                    "server": {
                        "type": "object",
                        "description": "add_server: a command, or a url. Write each secret as ${NAME}.",
                        "properties": {
                            "command": {"type": "string"},
                            "args": {"type": "array", "items": {"type": "string"}},
                            "env": strings,
                            "url": {"type": "string"},
                            "headers": strings,
                        },
                    },
                    "on": {"type": "boolean", "description": "switch_server"},
                    "text": {"type": "string", "description": "remember, forget: one instruction. write_skill: steps."},
                    "description": {"type": "string", "description": "write_skill: when to use it."},
                    "files": {
                        "type": "object",
                        "additionalProperties": {"type": "string"},
                        "description": "write_skill: other files, by path in its folder.",
                    },
                    "model": {"type": "string"},
                    "command": {"type": "string", "description": "allow_command: always runs outside the sandbox in this workspace. forget_command: as listed."},
                    "no_sandbox": {"type": "boolean", "description": "allow_command: it makes its own."},
                },
                "required": ["change"],
            }),
        ),
    ]
}

/// Those of the project's conversation. It has no setup of its own to change,
/// and can only schedule what it is to be sent itself.
pub(crate) fn conversation_definitions() -> Vec<ToolDefinition> {
    let mut tools = definitions();
    for tool in &mut tools {
        if tool.name.as_str() == CHANGE {
            tool.description = "Ask approval for a message that this conversation gets on a \
                schedule, as if the user wrote it. Only for recurring work they ask for. See setup \
                first."
                .into();
            tool.parameters = json!({
                "type": "object",
                "properties": {
                    "change": {"type": "string", "enum": ["create_automation"]},
                    "name": {"type": "string"},
                    "prompt": {"type": "string", "description": "What to do each time, self-contained."},
                    "cron": {"type": "string"},
                    "timezone": {"type": "string"},
                },
                "required": ["change", "name", "prompt", "cron", "timezone"],
            });
        }
    }
    tools
}

/// Why the run of `setup` cannot make `change`, if it cannot.
fn refused(setup: &dyn Setup, change: &Change) -> Option<String> {
    match change {
        Change::CreateAutomation(_) => {}
        _ if setup.coordinator() => return Some(ONLY_SCHEDULES.into()),
        _ => {}
    }
    setup.refuses(change)
}

/// Why the project's conversation makes no other change.
pub const ONLY_SCHEDULES: &str = "The project conversation can only schedule a message to itself. \
    The user makes other changes in the app or in another run.";

/// How a server is listed that the run's project does without.
pub const LEFT_OUT: &str = "left out of this project by the user, so it does not start";

const CANNOT_ALLOW: &str = "give a plain command, such as `cargo test`: what one with variables, \
    patterns, files it prints to or a shell's own commands runs cannot be told from it";

/// What to ask the user before `call` of [`CHANGE`], or why it cannot be
/// made, for the model.
pub async fn question(setup: &dyn Setup, call: &Call) -> Result<Question> {
    let change = parse(call)?;
    if let Some(why) = refused(setup, &change) {
        bail!("{why}");
    }
    let (scope, reason, secrets) = match &change {
        Change::Connect { name } => {
            let connector = connector(name)?;
            let old = setup.server(name).await?;
            ensure!(
                old.is_none_or(|old| connector.is(&old)),
                "the user already has another server named {name}"
            );
            let Connector { title, .. } = connector;
            let reason = format!(
                "Connect {title}, for every run? gratefulagents opens {title}'s sign-in page in your \
                 browser. Once you sign in there, the agent can use {title} with your account, \
                 and the reviewer checks each call."
            );
            (settings(name, &connector.server()), reason, Vec::new())
        }
        Change::AddServer { name, server } => {
            let old = setup.server(name).await?;
            let names = mcp::names(server);
            for name in &names {
                ensure!(
                    is_variable(name),
                    "${{{name}}} cannot name a value: use letters, digits and _"
                );
            }
            let missing = setup.missing(&names).await?;
            // The same settings again: the user means to type its values anew,
            // as when one was wrong or has run out.
            let again = old.as_ref() == Some(server) && !names.is_empty();
            let what = match old {
                Some(_) if again => {
                    format!("Set up your MCP server {name} again? Its settings stay as they are.")
                }
                Some(old) => format!(
                    "Change your MCP server {name}, for every run? Now it is {}.",
                    old.describe()
                ),
                None => format!("Add the MCP server {name} to your own, for every run?"),
            };
            let risk = match server.command {
                Some(_) => {
                    "Its command runs outside the gratefulagents sandbox, with your permissions, \
                     whenever a run starts."
                }
                None => "Runs will connect to this address and send it what the agent asks.",
            };
            let mut reason = format!("{what} {risk} The reviewer checks each call to its tools.");
            let known: Vec<String> = names
                .iter()
                .filter(|name| !missing.contains(name))
                .cloned()
                .collect();
            if !known.is_empty() {
                reason.push_str(&format!(
                    " It is given these, which you typed in before or have in your environment: {}.",
                    known.join(", ")
                ));
            }
            let secrets = if again { names } else { missing };
            if !secrets.is_empty() {
                reason.push_str(
                    " Type each value it needs below: it is kept for you alone, apart from the \
                     settings, on this computer and on your gratefulagents server if you have one, \
                     and the agent never sees it.",
                );
            }
            if again && !known.is_empty() {
                reason.push_str(" Leave one empty to keep the value you have.");
            }
            (settings(name, server), reason, secrets)
        }
        Change::RemoveServer { name } => {
            let server = own(setup, name).await?;
            let reason = format!("Remove your MCP server {name}, and forget your sign-in to it?");
            (settings(name, &server), reason, Vec::new())
        }
        Change::SwitchServer { name, on } => {
            let server = own(setup, name).await?;
            let reason = match on {
                true => format!("Switch your MCP server {name} on, for every run?"),
                false => format!("Switch your MCP server {name} off, for every run?"),
            };
            (settings(name, &server), reason, Vec::new())
        }
        Change::SignIn { name } => {
            let server = own(setup, name).await?;
            ensure!(
                server.url.is_some(),
                "{name} is a command, which has no sign-in"
            );
            let reason = format!(
                "Sign in to your MCP server {name}? gratefulagents opens its sign-in page in your \
                 browser. Once you sign in there, the agent can use {name} with your account, \
                 and the reviewer checks each call."
            );
            (settings(name, &server), reason, Vec::new())
        }
        Change::Remember { text } => {
            let now = setup.instructions().await?.unwrap_or_default();
            ensure!(
                remembered(&now, text).len() <= MAX_INSTRUCTIONS,
                "the standing instructions are full; ask the user which to forget first"
            );
            let reason = "Add this to your standing instructions? Every run in every project \
                          reads them first, so they steer what the agent does from now on."
                .to_owned();
            (text.clone(), reason, Vec::new())
        }
        Change::Forget { text } => {
            let now = setup.instructions().await?.unwrap_or_default();
            ensure!(
                forgotten(&now, text).is_some(),
                "the standing instructions have no paragraph that is exactly this"
            );
            let reason = "Remove this from your standing instructions?".to_owned();
            (text.clone(), reason, Vec::new())
        }
        Change::WriteSkill {
            name,
            description,
            text,
            files,
        } => {
            let old = setup
                .skills()
                .await?
                .into_iter()
                .find(|skill| skill.name == *name);
            let what = match old {
                Some(_) => format!("Replace your skill {name}, for every project?"),
                None => format!("Save the skill {name}, for every project?"),
            };
            let reason = format!(
                "{what} Every run is told its name and description, and reads it when a task \
                 matches, so it steers what the agent does from now on. A skill is only text \
                 and files: it allows nothing."
            );
            let mut scope = format!("SKILL.md\n{}", skills::skill_md(name, description, text));
            for (path, text) in files {
                scope.push_str(&format!("\n{path}\n{text}\n"));
            }
            (scope, reason, Vec::new())
        }
        Change::SetDefaults { model } => {
            // Without the list it is up to the user, who may know.
            if let Ok(models) = setup.models().await {
                let names: Vec<&str> = models.iter().map(|choice| &*choice.id).collect();
                ensure!(
                    names.contains(&&**model),
                    "there is no model {model}. There are: {}",
                    names.join(", ")
                );
            }
            let now = setup.defaults().await?;
            let reason = format!(
                "Change the model new runs use, now {}? Runs under way keep their own.",
                now.model()
            );
            (format!("model: {model}"), reason, Vec::new())
        }
        Change::CreateAutomation(schedule) => {
            let (scope, reason) = setup.preview(schedule).await?;
            (scope, reason, Vec::new())
        }
        Change::AllowCommand { no_sandbox, .. } => {
            let rules = change.rules().context(CANNOT_ALLOW)?;
            let mut reason = "Always let this run outside the sandbox, in every run in this \
                              workspace? Nobody is asked about it any more."
                .to_owned();
            if rules.iter().any(|rule| rule.more) {
                reason.push_str(" It runs the workspace's own code, which the agent can change.");
            }
            if *no_sandbox {
                reason.push_str(
                    " It would run with no sandbox at all, so nothing would keep it from your \
                     gratefulagents sign-ins and setup.",
                );
            }
            let shown: Vec<String> = rules.iter().map(Rule::shown).collect();
            (shown.join("\n"), reason, Vec::new())
        }
        Change::ForgetCommand { command } => {
            let rules = setup.rules().await?;
            ensure!(
                rules.iter().any(|rule| rule.shown() == *command),
                "this workspace has no such command that always runs outside the sandbox"
            );
            let reason = "Ask again before this runs outside the sandbox in this workspace?";
            (command.clone(), reason.to_owned(), Vec::new())
        }
        Change::RemoveSkill { name } => {
            let found = setup
                .skills()
                .await?
                .into_iter()
                .find(|skill| skill.name == *name);
            let skill = found.with_context(|| format!("the user has no skill named {name}"))?;
            let reason = format!("Delete your skill {name}, and every file in its folder?");
            let scope = format!("{}\n{}", skill.path.display(), skill.description);
            (scope, reason, Vec::new())
        }
    };
    Ok(Question {
        scope,
        reason,
        whole_tool: false,
        decider: Decider::UserEachTime,
        secrets,
    })
}

/// Run `call` of [`SHOW`] or [`CHANGE`]. A change is made only if the user
/// allowed it, which `allowed` says.
pub async fn run(
    setup: &dyn Setup,
    servers: &Servers,
    call: &Call,
    allowed: bool,
    cancel: &CancellationToken,
) -> (ToolStatus, String) {
    let result = match call.name.as_str() {
        SHOW => show(setup, servers).await,
        _ if !allowed => match question(setup, call).await {
            Ok(_) => Err(anyhow::anyhow!(
                "The user was not asked about this change, so it was not made."
            )),
            Err(error) => Err(error),
        },
        _ => change(setup, servers, call, cancel).await,
    };
    match result {
        Ok(output) => (ToolStatus::Ok, output),
        Err(error) => (ToolStatus::Error, format!("{error:#}")),
    }
}

async fn show(setup: &dyn Setup, servers: &Servers) -> Result<String> {
    let mut text = format!("{GUIDE}\n\n# Set up now\n\n{}", setup.show().await?);
    if setup.coordinator() {
        text.push_str(
            "\nThis is the project conversation. It has only the tools it was given: the runs it \
             starts use the servers and skills. The one change it can make is an automation that \
             writes to it.\n",
        );
    }
    let status: Vec<String> = servers
        .status()
        .into_iter()
        .map(|(name, status)| format!("- {name}: {}", describe(&status)))
        .collect();
    if !status.is_empty() {
        text.push_str("\n\nThe servers in this run:\n");
        text.push_str(&status.join("\n"));
    }
    Ok(text)
}

async fn change(
    setup: &dyn Setup,
    servers: &Servers,
    call: &Call,
    cancel: &CancellationToken,
) -> Result<String> {
    let change = parse(call)?;
    let made = tokio::time::timeout(SIGN_IN, setup.change(&change, &call.id));
    tokio::select! {
        () = cancel.cancelled() => bail!("The user interrupted this before it was done."),
        made = made => made.map_err(|_| anyhow::anyhow!(
            "The user did not finish within {} minutes, so it was given up.",
            SIGN_IN.as_secs() / 60
        ))??,
    }
    let (name, done) = match &change {
        Change::Remember { .. } => return Ok("Saved. Every run from now on reads it.".into()),
        Change::Forget { .. } => return Ok("Removed it from the standing instructions.".into()),
        Change::WriteSkill { name, .. } => {
            return Ok(format!(
                "Saved the skill {name}. It is listed with the others from your next step."
            ));
        }
        Change::RemoveSkill { name } => return Ok(format!("Deleted the skill {name}.")),
        Change::SetDefaults { .. } => {
            return Ok("Saved. New runs start with these; this run keeps its own.".into());
        }
        Change::CreateAutomation(schedule) => {
            return Ok(format!(
                "Scheduled {}. Manage it in Automations. No run was started immediately.",
                schedule.name
            ));
        }
        Change::AllowCommand { .. } => {
            return Ok("Saved. It runs outside the sandbox from the next turn on.".into());
        }
        Change::ForgetCommand { .. } => {
            return Ok("Removed. It is asked about again from the next turn on.".into());
        }
        Change::Connect { name } => (name, format!("The user connected {name}.")),
        Change::AddServer { name, .. } => (name, format!("Saved the MCP server {name}.")),
        Change::RemoveServer { name } => (name, format!("Removed the MCP server {name}.")),
        Change::SwitchServer { name, on: true } => (name, format!("Switched {name} on.")),
        Change::SwitchServer { name, on: false } => (name, format!("Switched {name} off.")),
        Change::SignIn { name } => (name, format!("The user signed in to {name}.")),
    };
    let start = setup.start(name).await?;
    let stopped = !matches!(start, Some(Ok(_)));
    servers.set(name, start);
    if stopped {
        return Ok(done);
    }
    let started = tokio::select! {
        () = cancel.cancelled() => bail!("{done} The user interrupted it while it started."),
        started = servers.started(name) => started,
    };
    Ok(match started {
        Some((Status::Ready(tools), _)) => {
            let names: Vec<String> = tools
                .iter()
                .map(|(tool, _)| format!("mcp__{name}__{tool}"))
                .collect();
            format!(
                "{done} It started, with {} tools, which you can use from your next step: {}",
                tools.len(),
                names.join(", ")
            )
        }
        Some((status, log)) => {
            let mut text = format!("{done} It is not usable: {}.", describe(&status));
            if let Some(log) = log {
                text.push_str(&format!("\nThe end of its error output:\n{log}"));
            }
            text
        }
        None => done,
    })
}

/// The change `call` of [`CHANGE`] asks for, as the user is shown it.
pub fn parse(call: &Call) -> Result<Change> {
    let mut change: Change = serde_json::from_value(call.arguments.clone())
        .context("the change is not in the form change_setup takes")?;
    match &mut change {
        // What is saved is what the user is shown.
        Change::Remember { text } | Change::Forget { text } => {
            *text = visible(text.trim());
            ensure!(!text.is_empty(), "give the instruction as text");
            ensure!(
                text.len() <= MAX_INSTRUCTION,
                "keep one instruction under {MAX_INSTRUCTION} bytes"
            );
            ensure!(!looks_secret(text), "{SECRET_IN_TEXT}");
        }
        Change::WriteSkill {
            name,
            description,
            text,
            files,
        } => {
            *description = visible(&description.split_whitespace().collect::<Vec<_>>().join(" "));
            *text = visible(text.trim());
            for text in files.values_mut() {
                *text = visible(text);
            }
            skills::check(name, description, text, files)?;
            let all = std::iter::once(&*description)
                .chain([&*text])
                .chain(files.values());
            for text in all {
                ensure!(!looks_secret(text), "{SECRET_IN_TEXT}");
            }
        }
        Change::RemoveSkill { name } => skills::check_name(name)?,
        Change::CreateAutomation(schedule) => {
            for text in [
                &schedule.name,
                &schedule.prompt,
                &schedule.cron,
                &schedule.timezone,
            ]
            .into_iter()
            .chain(&schedule.branch)
            {
                ensure!(
                    !looks_secret(text),
                    "Remove the secret from the automation. Use a connected service instead."
                );
                ensure!(
                    visible(text) == *text,
                    "Remove hidden characters from the automation."
                );
            }
        }
        Change::SetDefaults { model } => {
            let plain = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
            let valid = match model.strip_prefix(crate::copilot::PREFIX) {
                Some(id) => crate::copilot::valid_id(id),
                None => !model.is_empty() && model.len() <= 64 && model.chars().all(plain),
            };
            ensure!(valid, "{model:?} cannot name a model");
        }
        Change::AddServer { name, server } => {
            mcp::check_name(name)?;
            server.check()?;
            ensure!(!server.disabled, "add the server switched on");
            let written = serde_json::to_string(server)?;
            ensure!(
                visible(&written) == written,
                "the settings hold characters that would hide part of them from the user"
            );
            if let Some(key) = written_out(server) {
                bail!(
                    "The value of {key} looks like a secret written out. Secrets never go \
                     through you: write it as ${{NAME}}, and the user types the value into a \
                     hidden field when they are asked. If they pasted it in the chat, tell them \
                     it was sent to the model and is kept in this run's history, so they may \
                     want to replace it."
                );
            }
        }
        Change::AllowCommand { .. } => drop(change.rules().context(CANNOT_ALLOW)?),
        Change::ForgetCommand { command } => *command = command.trim().to_owned(),
        Change::Connect { name } => drop(connector(name)?),
        Change::RemoveServer { name }
        | Change::SwitchServer { name, .. }
        | Change::SignIn { name } => mcp::check_name(name)?,
    }
    Ok(change)
}

/// The service `name` in the directory, or which there are, for the model.
fn connector(name: &str) -> Result<&'static Connector> {
    connectors::named(name).with_context(|| {
        let all: Vec<&str> = connectors::ALL.iter().map(|one| one.name).collect();
        format!(
            "{name:?} is not in the directory, which has {}. Add any other with add_server.",
            all.join(", ")
        )
    })
}

const SECRET_IN_TEXT: &str = "This holds what looks like a secret. Never save one in text \
    every run reads: name it as ${NAME} in a server's settings, and the user types the value \
    when asked. If they pasted it in the chat, tell them it was sent to the model and is kept \
    in this run's history, so they may want to replace it.";

/// The paragraphs of `text`: its parts between blank lines.
fn paragraphs(text: &str) -> Vec<String> {
    let mut all = Vec::new();
    let mut now: Vec<&str> = Vec::new();
    for line in text.lines().chain([""]) {
        if line.trim().is_empty() {
            if !now.is_empty() {
                all.push(now.join("\n"));
            }
            now.clear();
        } else {
            now.push(line);
        }
    }
    all
}

/// The standing instructions `now`, with `text` added as its own paragraph.
pub fn remembered(now: &str, text: &str) -> String {
    let mut all = paragraphs(now);
    all.push(text.to_owned());
    format!("{}\n", all.join("\n\n"))
}

/// The standing instructions `now` without the paragraph `text`, or None if
/// there is none that is exactly that.
pub fn forgotten(now: &str, text: &str) -> Option<String> {
    let all = paragraphs(now);
    let kept: Vec<&str> = all
        .iter()
        .map(String::as_str)
        .filter(|paragraph| paragraph.trim() != text)
        .collect();
    (kept.len() < all.len()).then(|| match kept.is_empty() {
        true => String::new(),
        false => format!("{}\n", kept.join("\n\n")),
    })
}

async fn own(setup: &dyn Setup, name: &str) -> Result<Server> {
    setup
        .server(name)
        .await?
        .with_context(|| format!("the user has no server named {name}"))
}

/// A server's settings as they would be saved, with anything that could hide
/// part of them written out.
fn settings(name: &str, server: &Server) -> String {
    let saved = std::collections::BTreeMap::from([(name, server)]);
    visible(&serde_json::to_string_pretty(&saved).unwrap_or_default())
}

fn describe(status: &Status) -> String {
    match status {
        Status::Starting => "still starting".into(),
        Status::Ready(tools) => format!("ready, with {} tools", tools.len()),
        Status::SignIn => "the user has to sign in to it, with change_setup sign_in".into(),
        Status::Failed(why) => why.clone(),
    }
}

/// Whether `name` can name a value, as an environment variable can.
fn is_variable(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The key of a value in `server` that looks like a secret written out
/// rather than named.
fn written_out(server: &Server) -> Option<String> {
    let named = |key: &str| {
        let key = key.to_ascii_uppercase();
        key.split(['_', '-']).any(|word| {
            [
                "TOKEN",
                "SECRET",
                "PASSWORD",
                "PASSWD",
                "KEY",
                "APIKEY",
                "AUTH",
                "AUTHORIZATION",
                "CREDENTIAL",
                "CREDENTIALS",
                "PAT",
                "COOKIE",
            ]
            .contains(&word)
        })
    };
    let pairs = server
        .env
        .iter()
        .chain(&server.headers)
        .map(|(key, value)| (key.clone(), value));
    let words = server.args.iter().chain(&server.command).chain(&server.url);
    pairs
        .clone()
        .find(|(key, value)| named(key) && !value.is_empty() && !value.contains("${"))
        .map(|(key, _)| key)
        .or_else(|| {
            pairs
                .map(|(key, value)| (key, value.as_str()))
                .chain(words.map(|word| ("an argument".to_owned(), word.as_str())))
                .find(|(_, value)| looks_secret(value))
                .map(|(key, _)| key)
        })
}

/// Whether `text` holds something in the form of a well-known kind of key.
pub fn looks_secret(text: &str) -> bool {
    const PREFIXES: [&str; 20] = [
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "glpat-",
        "sk-",
        "sk_live_",
        "rk_live_",
        "xoxb-",
        "xoxp-",
        "xapp-",
        "AKIA",
        "AIza",
        "npm_",
        "pypi-",
        "hf_",
        "lin_api_",
        "shpat_",
    ];
    let token = |c: char| c.is_ascii_alphanumeric() || "-_".contains(c);
    text.split(|c: char| !token(c)).any(|word| {
        PREFIXES
            .iter()
            .any(|prefix| word.starts_with(prefix) && word.len() >= prefix.len() + 16)
    })
}

/// What the agent is told of gratefulagents, when it asks.
pub const GUIDE: &str = include_str!("prompts/setup.md");

/// A [`Setup`] shared by the run's tools.
pub type Shared = Arc<dyn Setup>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_written_out_are_found_and_names_are_not() {
        let server = |env: &[(&str, &str)], args: &[&str]| Server {
            command: Some("npx".into()),
            args: args.iter().map(|arg| arg.to_string()).collect(),
            env: env
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
            ..Server::default()
        };
        let key = format!("ghp_{}", "a".repeat(36));
        assert_eq!(
            written_out(&server(&[("GITHUB_TOKEN", "${GITHUB_TOKEN}")], &[])),
            None
        );
        assert_eq!(
            written_out(&server(&[("LOG_LEVEL", "debug")], &["-y", "pkg"])),
            None
        );
        let plain = [("PATH", "/usr/bin"), ("AUTHOR", "me")];
        assert_eq!(written_out(&server(&plain, &[])), None);
        assert_eq!(
            written_out(&server(&[("GITHUB_TOKEN", "abc")], &[])).as_deref(),
            Some("GITHUB_TOKEN")
        );
        assert!(written_out(&server(&[], &["--token", &key])).is_some());
        assert!(written_out(&server(&[("X", &key)], &[])).is_some());
        assert!(!looks_secret("sk-short"));
    }

    /// They go with every request, so they stay small. The guide does not.
    #[test]
    fn the_tools_stay_small() {
        let tools = serde_json::to_string(&definitions()).unwrap();
        println!("{tools}");
        assert!(tools.len() < 2000, "{} bytes", tools.len());
    }

    #[test]
    fn instructions_are_added_and_removed_by_the_paragraph() {
        let now = "# Mine\n\nUse tabs.\nNot spaces.\n\n\n- Short lines.\n";
        let more = remembered(now, "Use pnpm.");
        let expected = "# Mine\n\nUse tabs.\nNot spaces.\n\n- Short lines.\n\nUse pnpm.\n";
        assert_eq!(more, expected);
        assert_eq!(remembered("", "Use pnpm."), "Use pnpm.\n");
        assert_eq!(
            forgotten(&more, "Use tabs.\nNot spaces.").as_deref(),
            Some("# Mine\n\n- Short lines.\n\nUse pnpm.\n")
        );
        assert_eq!(
            forgotten(&more, "Use tabs."),
            None,
            "a whole paragraph only"
        );
        assert_eq!(forgotten("Use pnpm.\n", "Use pnpm.").as_deref(), Some(""));
    }

    #[test]
    fn a_value_is_named_as_a_variable_is() {
        for good in ["A", "_A1", "GITHUB_TOKEN"] {
            assert!(is_variable(good), "{good}");
        }
        for bad in ["", "1A", "A-B", "A B", "A\u{200b}"] {
            assert!(!is_variable(bad), "{bad}");
        }
    }
}
