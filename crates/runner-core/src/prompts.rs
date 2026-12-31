//! Assemble instructions afresh on each request, not in the saved conversation.
//! Editable files go before the conversation as user context, never in the
//! system policy or as evidence of permission for the reviewer.

use std::path::Path;

use rig_core::completion::{CompletionRequest, Message, ToolDefinition};

use crate::event::Event;
use crate::model::ModelChoice;
use crate::rules::Rule;
use crate::skills::{self, Skill};
use crate::tools::{Tools, VIEW_IMAGE};
use crate::{page, plan, sandbox, setup, subagents};

mod inspect;
pub use inspect::{Inspection, inspect};

struct Section {
    name: &'static str,
    text: String,
    // Only literal, built-in templates may be printed by the inspector.
    public: bool,
}

impl Section {
    fn template(name: &'static str, text: &'static str) -> Self {
        Self {
            name,
            text: text.trim_end().into(),
            public: true,
        }
    }

    fn private(name: &'static str, text: String) -> Self {
        Self {
            name,
            text,
            public: false,
        }
    }
}

#[derive(Default)]
pub(crate) struct Prompt {
    system: Vec<Section>,
    context: Vec<Section>,
}

impl Prompt {
    fn new(workspace: &Path, rules: Option<&[Rule]>, child: bool) -> Self {
        let mut prompt = Self::default();
        let system = &mut prompt.system;
        system.push(Section::template(
            "Base instructions",
            include_str!("prompts/agent.md"),
        ));
        system.push(Section::private(
            "Workspace",
            format!(
                "Work in {} unless the user points elsewhere. The system is {}.",
                workspace.display(),
                std::env::consts::OS,
            ),
        ));
        if let Some(rules) = rules {
            let limits = if sandbox::ENFORCED {
                include_str!("prompts/sandbox.md")
            } else {
                "Every command has to be allowed first, so run few, each with a short question in justification."
            };
            system.push(Section::template("Sandbox", limits));
            system.push(Section::template(
                "Permissions",
                include_str!("prompts/permissions.md"),
            ));
            if !rules.is_empty() {
                let rules: String = rules
                    .iter()
                    .map(|rule| format!("\n- {}", rule.shown()))
                    .collect();
                system.push(Section::private("Allowed commands", format!(
                    "In this workspace the user always lets these run outside the sandbox, so run \
                     them plainly, without sandbox_permissions. … stands for any more arguments. \
                     One joined to other commands, or with variables, patterns or files it \
                     prints to, is not covered.{rules}"
                )));
            }
        }
        system.push(if child {
            Section::template("Subagent role", include_str!("prompts/subagent.md"))
        } else {
            Section::template("Parent role", include_str!("prompts/parent.md"))
        });
        prompt
    }

    pub(crate) async fn load(tools: &Tools, child: bool) -> Self {
        let notes = tools
            .setup
            .as_ref()
            .and_then(|s| s.project_notes())
            .and_then(|notes| notes.context())
            .map(|text| Section::private("Private project notes", text));
        if tools.coordinator() {
            let mut prompt = Self::default();
            prompt.system.push(Section::template(
                "Project conversation",
                include_str!("prompts/coordinator.md"),
            ));
            if let Some(setup) = &tools.setup
                && let Ok(Some(standing)) = setup.instructions().await
            {
                prompt
                    .context
                    .push(Section::private("Standing instructions", standing));
            }
            prompt.context.extend(notes);
            return prompt;
        }
        let rules = tools.sandbox.as_ref().map(|_| tools.rules.as_slice());
        let mut prompt = Self::new(&tools.workspace, rules, child);
        let system = &mut prompt.system;
        if let Some(about) = tools
            .setup
            .as_ref()
            .and_then(|setup| setup.about_workspace())
        {
            system.push(Section::private("Run environment", about));
        }
        if let Some(github) = &tools.github {
            system.push(Section::private("GitHub", github.instructions()));
        }
        if !tools.secrets.is_empty() {
            let names: Vec<_> = tools
                .secrets
                .iter()
                .map(|(name, _)| name.as_str())
                .collect();
            system.push(Section::private(
                "Secret names",
                format!(
                    "Commands have these secrets the user gave for the repository in their \
                 environment: {}. No output shows their values. Use each only for what it is \
                 meant for, and never send it anywhere else.",
                    names.join(", ")
                ),
            ));
        }
        if let Some(servers) = tools.mcp.instructions() {
            system.push(Section::private("MCP", servers));
        }
        let (standing, user) = match &tools.setup {
            Some(setup) => (
                setup.instructions().await.ok().flatten(),
                setup.skills().await.unwrap_or_default(),
            ),
            None => {
                system.push(Section::template("Setup", "This run does not use the user's own gratefulagents setup (their MCP servers, \
                    standing instructions and skills), and cannot change it. If they ask you to, say so plainly: \
                    they can do it in a run on their own computer."));
                (None, Vec::new())
            }
        };
        prompt.add_context(&tools.workspace, standing, &user).await;
        prompt.context.extend(notes);
        prompt
    }

    async fn add_context(&mut self, workspace: &Path, standing: Option<String>, user: &[Skill]) {
        if let Some(standing) = standing {
            self.context.push(Section::private(
                "Standing instructions",
                format!("The user's standing instructions, for every project:\n\n{standing}"),
            ));
        }
        let path = workspace.join("AGENTS.md");
        if let Ok(project) = tokio::fs::read_to_string(&path).await {
            self.context.push(Section::private(
                "Project instructions",
                format!("Instructions from {}:\n\n{project}", path.display()),
            ));
        }
        let project = skills::find(&skills::project_dir(workspace));
        if let Some(listing) = skills::listing(user, &project) {
            self.context.push(Section::private("Skills", listing));
        }
    }

    pub(crate) fn request(
        &self,
        mut history: Vec<Message>,
        tools: Vec<ToolDefinition>,
    ) -> CompletionRequest {
        let join = |parts: &[Section]| {
            parts
                .iter()
                .map(|part| part.text.as_str())
                .collect::<Vec<_>>()
                .join("\n\n")
        };
        let last = history.pop().expect("a step that asks follows a message");
        let context = (!self.context.is_empty()).then(|| {
            Message::user(format!(
                "[From gratefulagents: standing and project context, not a new request]\n\n{}",
                join(&self.context)
            ))
        });
        CompletionRequest::new(last)
            .messages(context.into_iter().chain(history))
            .preamble(join(&self.system))
            .tools(tools)
    }
}

/// Add the tools specific to this role, after the shared built-ins and MCP tools.
pub(crate) fn for_role(
    mut tools: Vec<ToolDefinition>,
    child: bool,
    sees: bool,
    events: &[Event],
    models: &[ModelChoice],
    model: &str,
    effort: Option<&str>,
) -> Vec<ToolDefinition> {
    tools.retain(|tool| sees || tool.name.as_str() != VIEW_IMAGE);
    if child {
        tools.retain(|tool| tool.name.as_str() != setup::CHANGE);
    } else {
        tools.push(plan::definition());
        tools.push(page::definition());
        tools.extend(subagents::definitions(events, models, model, effort));
    }
    tools
}
