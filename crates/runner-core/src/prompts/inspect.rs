//! Build the first local request without a sign-in, HTTP client, server
//! processes, a conversation or a database. Redact before encoding it.

use std::path::Path;

use anyhow::{Result, bail};
use rig_core::completion::{CompletionRequest, Message};
use rig_core::operation::Completion;
use rig_core::providers::anthropic::{AnthropicConfig, ToolInputStreaming};
use rig_core::providers::openai::{OpenAIConfig, wire::OpenAiWire};
use rig_core::wire::{Body, Encoded, Mode, Operation, Wire};
use serde::Serialize;
use serde_json::Value;

use super::{Prompt, for_role};
use crate::rules::Rule;
use crate::setup::Defaults;
use crate::skills::Skill;
use crate::tools::Tools;
use crate::{Provider, chatgpt, claude, copilot, setup, subagents};

#[derive(Serialize)]
pub struct Inspection {
    pub model: String,
    pub provider: &'static str,
    pub role: &'static str,
    pub scope: &'static str,
    pub sections: Vec<Size>,
    pub estimated_tokens: usize,
    pub tools: Vec<String>,
    pub request: Value,
}

#[derive(Serialize)]
pub struct Size {
    pub name: &'static str,
    pub bytes: usize,
    pub redacted: bool,
}

pub async fn inspect(
    workspace: &Path,
    defaults: &Defaults,
    rules: &[Rule],
    standing: Option<String>,
    skills: &[Skill],
    child: bool,
) -> Result<Inspection> {
    let mut prompt = Prompt::new(workspace, Some(rules), child);
    prompt.add_context(workspace, standing, skills).await;
    let model = defaults.model();
    let provider = Provider::for_model(model);
    let mut sections = Vec::new();
    for part in prompt.system.iter_mut().chain(&mut prompt.context) {
        sections.push(Size {
            name: part.name,
            bytes: part.text.len(),
            redacted: !part.public,
        });
        if !part.public {
            part.text = format!("[{} redacted]", part.name);
        }
    }
    let mut tools = Tools::builtins(true);
    tools.extend(setup::definitions());
    let effort = defaults.effort.as_deref();
    let tools = for_role(tools, child, true, &[], &[], model, effort);
    let request = prompt.request(vec![Message::user("[task]")], tools);
    let (label, request, extra) = match provider {
        Provider::ChatGpt => {
            let dialect = &rig_core::providers::chatgpt::DIALECT;
            let wire = OpenAiWire::new(OpenAIConfig::with_key(dialect, "offline"), model);
            let request = chatgpt::configure(request, effort, &[]);
            let body = encode(wire, chatgpt::stream_request(request))?;
            (
                "ChatGPT Responses",
                body,
                dialect
                    .quirks
                    .default_instructions
                    .unwrap_or_default()
                    .len(),
            )
        }
        Provider::Claude => {
            let wire = AnthropicConfig::new("offline")
                .completion(model)
                .with_prompt_caching()
                .with_tool_input_streaming(ToolInputStreaming::Off);
            let request = claude::messages::configure(&claude::unlisted(model), effort, request);
            let body = encode(wire, claude::messages::stream_request(request))?;
            ("Claude Messages", body, claude::messages::IDENTITY.len())
        }
        Provider::Copilot => {
            let wire = copilot::offline(model);
            let label = match wire {
                OpenAiWire::Responses(_) => "GitHub Copilot Responses",
                OpenAiWire::Chat(_) => "GitHub Copilot Chat Completions",
            };
            (
                label,
                encode(wire, copilot::configure(request, model, effort, &[]))?,
                0,
            )
        }
    };
    let definitions = &request["tools"];
    let mut names = Vec::new();
    let mut delegation = 0;
    for tool in definitions.as_array().into_iter().flatten() {
        if let Some(name) = tool["name"]
            .as_str()
            .or_else(|| tool["function"]["name"].as_str())
            .or_else(|| tool["type"].as_str())
        {
            names.push(name.to_owned());
            if subagents::is_tool(name) {
                delegation += tool.to_string().len();
            }
        }
    }
    sections.push(Size {
        name: "Tool definitions",
        bytes: definitions.to_string().len() - delegation,
        redacted: false,
    });
    if delegation > 0 {
        sections.push(Size {
            name: "Delegation tools",
            bytes: delegation,
            redacted: false,
        });
    }
    sections.push(Size {
        name: "Provider prefix",
        bytes: extra,
        redacted: false,
    });
    let bytes: usize = sections.iter().map(|part| part.bytes).sum();
    Ok(Inspection {
        model: model.into(),
        provider: label,
        role: if child { "subagent" } else { "parent" },
        scope: "First local request, offline. No live MCP tools, model catalogue, history or task. Estimates use four bytes per token before redaction.",
        sections,
        estimated_tokens: bytes.div_ceil(4),
        tools: names,
        request,
    })
}

// Rig's normal serializers, but no transport and never any HTTP headers.
fn encode(
    wire: impl Wire<Op = Completion, Payload = Encoded>,
    request: CompletionRequest,
) -> Result<Value> {
    let request = Completion::prepare(request, &wire.describe())?;
    let encoded = wire.encode(request, Mode::Streaming)?;
    match encoded.request.body() {
        Body::Bytes(bytes) => Ok(serde_json::from_slice(bytes)?),
        _ => bail!("expected a JSON model request"),
    }
}
