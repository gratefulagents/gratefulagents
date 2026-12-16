//! What the agent can do: run a command, read a file, look at an image, edit
//! files, use the tools of MCP servers, and see and change Grateful's own
//! setup.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use rig_core::completion::ToolDefinition;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::event::{Call, Event, ToolStatus};
use crate::github::GitHub;
use crate::mcp::{self, Servers};
use crate::patch;
use crate::picture::{self, Picture};
use crate::sandbox::{self, Sandbox};
use crate::setup;

const DEFAULT_TIMEOUT: u64 = 120;
const MAX_TIMEOUT: u64 = 1800;
/// How much of a command's output the model sees: the start, and more of the
/// end, where errors usually are.
const HEAD: usize = 4 * 1024;
const TAIL: usize = 12 * 1024;
const MAX_LINES: usize = 2000;
const MAX_READ: usize = 64 * 1024;

/// The agent's tools, and where they work.
pub struct Tools {
    pub workspace: PathBuf,
    /// Where the full output of commands is kept.
    pub outputs: PathBuf,
    /// What they may do without permission. None in a pod, which is limit enough.
    pub sandbox: Option<Sandbox>,
    /// The run's MCP servers.
    pub mcp: Arc<Servers>,
    /// Grateful's own setup, where the agent may change it.
    pub setup: Option<setup::Shared>,
    /// What signs commands in to GitHub, where nothing of the user's does.
    pub github: Option<GitHub>,
}

/// How far a call may reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    /// As far as the sandbox allows.
    Sandbox,
    /// As far as the user's own permissions, because it was allowed.
    Full,
    /// As `Full`, because the reviewer allowed it, except that Grateful's own
    /// data stays shut: only the user may let anything change that.
    Reviewed,
}

/// Who may answer a [`Question`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decider {
    /// The reviewer, or the user when it cannot decide.
    Reviewer,
    /// Only the user.
    User,
    /// Only the user, and each time: what it allows would steer every later
    /// run too, so "always" covers no other call.
    UserEachTime,
}

/// Permission a call needs first, from the reviewer or the user.
pub struct Question {
    /// Exactly what they would allow.
    pub scope: String,
    pub reason: String,
    /// Whether allowing it always covers every call of the tool, whatever
    /// its scope, rather than the same scope again.
    pub whole_tool: bool,
    pub decider: Decider,
    /// The names of values the user is asked to type in with their answer,
    /// which never reach the run.
    pub secrets: Vec<String>,
}

impl Question {
    /// What the user must have always allowed before for that to cover this
    /// call: the same scope, or for a tool whose every call asks, anything.
    pub fn always(&self) -> Option<&str> {
        (!self.whole_tool).then_some(self.scope.as_str())
    }
}

impl Tools {
    /// What has to be allowed before running `call`, if anything, including
    /// a change to Grateful's setup, which only the user may allow.
    pub async fn asks(&self, call: &Call) -> Option<Question> {
        match (&self.setup, call.name.as_str()) {
            // Even in a pod, where nothing else asks.
            (Some(setup), setup::CHANGE) => {
                let question = setup::question(setup.as_ref(), call).await.ok()?;
                Some(Question {
                    scope: visible(&question.scope),
                    reason: visible(&question.reason),
                    ..question
                })
            }
            _ => self.question(call),
        }
    }

    /// What has to be allowed before running `call`, if anything, except a
    /// change to Grateful's setup.
    pub fn question(&self, call: &Call) -> Option<Question> {
        let question = self.limits(call)?;
        Some(Question {
            scope: visible(&question.scope),
            reason: visible(&question.reason),
            ..question
        })
    }

    fn limits(&self, call: &Call) -> Option<Question> {
        let sandbox = self.sandbox.as_ref()?;
        // A call with bad arguments only gets as far as saying so.
        match call.name.as_str() {
            "shell" => {
                let shell: Shell = arguments(call).ok()?;
                if sandbox::ENFORCED && !shell.wants_out() {
                    return None;
                }
                let free = shell.sandbox_permissions.as_deref() == Some(ASK_USER);
                let mut reason = shell
                    .justification
                    .filter(|reason| !reason.trim().is_empty())
                    .unwrap_or_else(|| "Run this command with your full permissions?".into());
                if free {
                    reason.push_str(
                        " It would run with no sandbox at all, so nothing would keep it from \
                         your Grateful sign-ins and setup.",
                    );
                }
                Some(Question {
                    scope: shell.command,
                    reason,
                    whole_tool: false,
                    decider: match free {
                        true => Decider::User,
                        false => Decider::Reviewer,
                    },
                    secrets: Vec::new(),
                })
            }
            "apply_patch" => {
                let ApplyPatch { patch } = arguments(call).ok()?;
                let outside = self.outside(sandbox, &patch).ok()?;
                (!outside.is_empty()).then(|| Question {
                    scope: outside.join("\n"),
                    reason: "Change files that need your permission?".into(),
                    whole_tool: false,
                    decider: Decider::Reviewer,
                    secrets: Vec::new(),
                })
            }
            // Whatever it says about itself, a server's tool may change anything.
            name if mcp::is_tool(name) => Some(self.mcp.question(call)),
            _ => None,
        }
    }

    /// The files `patch` changes that need the user's permission, by where
    /// they really are: a link must not pass for a file in the project.
    /// Grateful's own files need more than that, so they are not among them.
    fn outside(&self, sandbox: &Sandbox, patch: &str) -> Result<Vec<String>> {
        Ok(patch::files(patch)?
            .into_iter()
            .map(|file| self.workspace.join(file))
            .filter(|path| !sandbox.may_write(path) && !sandbox.is_ours(path))
            .map(|path| sandbox::real(&path).unwrap_or(path).display().to_string())
            .collect())
    }

    /// Run `call` as far as `reach`, and return what the model is told and
    /// shown. Whatever goes wrong is told to the model, never the caller.
    pub async fn run(
        &self,
        call: &Call,
        reach: Reach,
        cancel: &CancellationToken,
    ) -> (ToolStatus, String, Vec<Picture>) {
        if cancel.is_cancelled() {
            return (
                ToolStatus::Interrupted,
                "The user stopped the run before this started.".into(),
                Vec::new(),
            );
        }
        if let (Some(setup), setup::SHOW | setup::CHANGE) = (&self.setup, call.name.as_str()) {
            // Never the reviewer: it does not answer for changes.
            let allowed = reach == Reach::Full;
            let (status, output) =
                setup::run(setup.as_ref(), &self.mcp, call, allowed, cancel).await;
            return (status, output, Vec::new());
        }
        let sandbox = self
            .sandbox
            .as_ref()
            .filter(|_| !matches!(reach, Reach::Full | Reach::Reviewed));
        let mut pictures = Vec::new();
        let result = match call.name.as_str() {
            "shell" => self.shell(call, sandbox, reach, cancel).await,
            "read_file" => self.read_file(call).await,
            VIEW_IMAGE => self.view_image(call, &mut pictures).await,
            "apply_patch" => self.apply_patch(call, sandbox).await,
            other => match self.mcp.call(call, &self.outputs, cancel).await {
                Some((status, output, shown)) => {
                    pictures = shown;
                    Ok((status, output))
                }
                None => Err(anyhow::anyhow!("there is no tool named {other:?}")),
            },
        };
        let (status, output) =
            result.unwrap_or_else(|error| (ToolStatus::Error, format!("{error:#}")));
        (status, self.hide(output), pictures)
    }

    /// `output` without the GitHub token, which a command can print.
    fn hide(&self, output: String) -> String {
        match &self.github {
            Some(github) => github.hide(&output),
            None => output,
        }
    }

    /// The tools to offer the model after `events`.
    pub fn definitions(&self, events: &[Event]) -> Vec<ToolDefinition> {
        let tool = |name: &str, description: &str, parameters| {
            let name = name.try_into().expect("our tool names are valid");
            ToolDefinition::new(name, description, parameters)
        };
        let mut shell = json!({
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "timeout_seconds": {
                    "type": "integer",
                    "description": format!("Default {DEFAULT_TIMEOUT}, at most {MAX_TIMEOUT}."),
                },
            },
            "required": ["command"],
        });
        if self.sandbox.is_some() {
            // The names OpenAI's models know from Codex.
            shell["properties"]["sandbox_permissions"] = json!({
                "type": "string",
                "enum": ["use_default", ESCALATED, ASK_USER],
                "description": format!("Use {ESCALATED} to run this command outside the sandbox, which has to be allowed first. Use {ASK_USER} only when a command's output tells you to."),
            });
            shell["properties"]["justification"] = json!({
                "type": "string",
                "description": "With either: a short question asking to allow this, saying what it is for and how it serves what the user asked.",
            });
        }
        let mut tools = vec![
            tool(
                "shell",
                "Run a command with the user's shell in the workspace and return its output and exit \
             code. Each command starts fresh: directory changes and variables do not carry over, \
             and anything left in the background is stopped when the command returns. Long \
             output is shortened, with the full output saved to a file.",
                shell,
            ),
            tool(
                "read_file",
                "Read a text file, with line numbers.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Absolute, or relative to the workspace."},
                        "offset": {"type": "integer", "description": "First line to read, from 1."},
                        "limit": {
                            "type": "integer",
                            "description": format!("Number of lines, at most {MAX_LINES}."),
                        },
                    },
                    "required": ["path"],
                }),
            ),
            tool(
                VIEW_IMAGE,
                "Look at an image file, such as a screenshot you took to check your work, or a \
                 picture in the project. PNG, JPEG, WebP, GIF, BMP or TIFF.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Absolute, or relative to the workspace."},
                    },
                    "required": ["path"],
                }),
            ),
            tool(
                "apply_patch",
                patch::DESCRIPTION,
                json!({
                    "type": "object",
                    "properties": {"patch": {"type": "string"}},
                    "required": ["patch"],
                }),
            ),
        ];
        tools.extend(self.mcp.definitions(events));
        if self.setup.is_some() {
            tools.extend(setup::definitions());
        }
        tools
    }
}

/// `text` with every character that could hide or reorder part of it written
/// out, so that what the user reads is what they allow, and what the model
/// reads is what the user could.
pub fn visible(text: &str) -> String {
    let mut shown = String::new();
    for c in text.chars() {
        let hides = matches!(c,
            '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}'
            | '\u{e0000}'..='\u{e007f}');
        if hides || (c.is_control() && !"\n\t".contains(c)) {
            shown.extend(c.escape_unicode());
        } else {
            shown.push(c);
        }
    }
    shown
}

fn arguments<T: DeserializeOwned>(call: &Call) -> Result<T> {
    serde_json::from_value(call.arguments.clone())
        .with_context(|| format!("invalid arguments for {}", call.name))
}

/// What Codex calls it, so OpenAI's models know it.
pub(crate) const VIEW_IMAGE: &str = "view_image";

const ESCALATED: &str = "require_escalated";
/// For a command that cannot run where the reviewer may let it: see
/// [`SANDBOXES_ITSELF`].
const ASK_USER: &str = "require_user";

/// What the system says when a command in a sandbox makes one of its own, as
/// `swift build`, Homebrew and Xcode do. It allows only one.
const NESTED: [&str; 2] = [
    "sandbox_apply: Operation not permitted",
    "sandbox initialization failed: Operation not permitted",
];
const SANDBOXES_ITSELF: &str = "[This command makes a sandbox of its own, which it cannot do \
    inside Grateful's. If it has an option to leave its own out, as swift build has \
    --disable-sandbox, use that. Otherwise run it again with sandbox_permissions set to \
    require_user: the user decides, and it runs without Grateful's sandbox.]";

#[derive(Deserialize)]
struct Shell {
    command: String,
    timeout_seconds: Option<u64>,
    sandbox_permissions: Option<String>,
    justification: Option<String>,
}

impl Shell {
    fn wants_out(&self) -> bool {
        matches!(
            self.sandbox_permissions.as_deref(),
            Some(ESCALATED | ASK_USER)
        )
    }
}

impl Tools {
    async fn shell(
        &self,
        call: &Call,
        sandbox: Option<&Sandbox>,
        reach: Reach,
        cancel: &CancellationToken,
    ) -> Result<(ToolStatus, String)> {
        let Shell {
            command,
            timeout_seconds,
            ..
        } = arguments(call)?;
        let (workspace, outputs) = (&self.workspace, &self.outputs);
        let timeout = timeout_seconds
            .unwrap_or(DEFAULT_TIMEOUT)
            .clamp(1, MAX_TIMEOUT);

        // The command writes straight to a file. That keeps all of its output, and
        // a process it leaves behind cannot hold us up by keeping a pipe open.
        tokio::fs::create_dir_all(outputs).await?;
        let path = output_file(outputs, call, "log");
        let file = std::fs::File::create(&path)?;

        let mut limited = true;
        let mut shell = match sandbox {
            Some(sandbox) => {
                ensure!(sandbox::ENFORCED, "the user has not allowed this command");
                sandbox.limit(&user_shell())
            }
            None => match &self.sandbox {
                Some(own) if reach == Reach::Reviewed && sandbox::ENFORCED => {
                    own.reviewed(&user_shell())
                }
                _ => {
                    limited = false;
                    Command::new(user_shell())
                }
            },
        };
        let mut child = shell
            .args(["-lc", &command])
            .current_dir(workspace)
            .envs([("PAGER", "cat"), ("GIT_PAGER", "cat"), ("TERM", "dumb")])
            .envs(self.github.iter().flat_map(GitHub::variables))
            .stdin(Stdio::null())
            .stdout(file.try_clone()?)
            .stderr(file)
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("could not start a shell in {}", workspace.display()))?;
        // Its own process group, so stopping it also stops what it started, even
        // if this future is dropped.
        let group = Group::of(&child);

        let (status, ending) = tokio::select! {
            biased;
            () = cancel.cancelled() => (ToolStatus::Interrupted, "stopped by the user".to_owned()),
            () = tokio::time::sleep(Duration::from_secs(timeout)) => {
                (ToolStatus::Error, format!("stopped after {timeout} seconds"))
            }
            exit = child.wait() => {
                let exit = exit?;
                let status = if exit.success() { ToolStatus::Ok } else { ToolStatus::Error };
                (status, exit.to_string())
            }
        };
        drop(group);

        let mut full = tokio::fs::read(&path).await?;
        if self.github.is_some() {
            // Before it is shortened, which could leave half of the token.
            full = self
                .hide(String::from_utf8_lossy(&full).into_owned())
                .into_bytes();
        }
        let mut output = format!("{}\n[{ending}]", shorten(&full, &path));
        if limited && status == ToolStatus::Error {
            let full = String::from_utf8_lossy(&full);
            if NESTED.iter().any(|sign| full.contains(sign)) {
                output.push_str(&format!("\n{SANDBOXES_ITSELF}"));
            }
        }
        Ok((status, output))
    }
}

/// Where the full output of `call` is kept. The id is the model's, so it must
/// not choose the path.
pub(crate) fn output_file(outputs: &Path, call: &Call, extension: &str) -> PathBuf {
    let name: String = call
        .id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "-_".contains(*c))
        .collect();
    outputs.join(format!("{name}.{extension}"))
}

/// A process group, stopped as a whole when this is dropped.
pub struct Group(Option<i32>);

impl Group {
    /// The group `child` leads.
    pub fn of(child: &tokio::process::Child) -> Self {
        Self(child.id().and_then(|id| i32::try_from(id).ok()))
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(id) = self.0 {
            // Fails when everything in the group has already exited.
            let _ = killpg(Pid::from_raw(id), Signal::SIGKILL);
        }
    }
}

/// The user's own shell, so commands find the same programs they do. An app
/// opened from the Finder gets almost no `PATH` of its own.
pub(crate) fn user_shell() -> PathBuf {
    std::env::var_os("SHELL")
        .map(PathBuf::from)
        .filter(|path| {
            let name = path.file_name().and_then(|name| name.to_str());
            matches!(name, Some("bash" | "zsh"))
        })
        .unwrap_or_else(|| "/bin/sh".into())
}

pub(crate) fn shorten(output: &[u8], full: &Path) -> String {
    if output.len() <= HEAD + TAIL {
        return String::from_utf8_lossy(output).trim_end().to_owned();
    }
    let (head, rest) = output.split_at(HEAD);
    let (middle, tail) = rest.split_at(rest.len() - TAIL);
    format!(
        "{}\n[… {} bytes left out; all of it is in {} …]\n{}",
        String::from_utf8_lossy(head),
        middle.len(),
        full.display(),
        String::from_utf8_lossy(tail).trim_end(),
    )
}

#[derive(Deserialize)]
struct ReadFile {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct ViewImage {
    path: String,
}

impl Tools {
    /// Where the file the model calls `path` is, if it may read it.
    fn readable(&self, path: &str) -> Result<PathBuf> {
        let path = self.workspace.join(path);
        if let Some(sandbox) = &self.sandbox {
            ensure!(
                sandbox.may_read(&path),
                "{} is Grateful's own data, which the agent may not read",
                path.display()
            );
        }
        Ok(path)
    }

    async fn view_image(
        &self,
        call: &Call,
        pictures: &mut Vec<Picture>,
    ) -> Result<(ToolStatus, String)> {
        let ViewImage { path } = arguments(call)?;
        let path = self.readable(&path)?;
        let (picture, (width, height)) = async { Picture::make(picture::read(&path).await?).await }
            .await
            .with_context(|| format!("could not look at {}", path.display()))?;
        let mut output = format!("{} is {width} x {height} pixels", path.display());
        let image = &picture.image;
        if (image.width, image.height) != (width, height) {
            output.push_str(&format!(
                ", shown to you at {} x {}. To see a part of it closely, cut that out into a \
                 file of its own and look at that",
                image.width, image.height
            ));
        }
        output.push('.');
        pictures.push(picture);
        Ok((ToolStatus::Ok, output))
    }

    async fn read_file(&self, call: &Call) -> Result<(ToolStatus, String)> {
        let ReadFile {
            path,
            offset,
            limit,
        } = arguments(call)?;
        let path = self.readable(&path)?;
        let bytes = tokio::fs::read(&path)
            .await
            .with_context(|| format!("could not read {}", path.display()))?;
        let Ok(text) = String::from_utf8(bytes) else {
            bail!(
                "{} is not a text file; if it is an image, use {VIEW_IMAGE}",
                path.display()
            );
        };
        let total = text.lines().count();
        let start = offset.unwrap_or(1).max(1);
        let limit = limit.unwrap_or(MAX_LINES).clamp(1, MAX_LINES);
        if total == 0 {
            return Ok((ToolStatus::Ok, "[the file is empty]".into()));
        }
        if start > total {
            bail!("{} has only {total} lines", path.display());
        }

        let mut output = String::new();
        let mut last = start - 1;
        for (index, line) in text.lines().enumerate().skip(start - 1).take(limit) {
            let line = format!("{:>6}\t{line}\n", index + 1);
            if output.len() + line.len() > MAX_READ && !output.is_empty() {
                break;
            }
            output.push_str(&line);
            last = index + 1;
        }
        if output.len() > MAX_READ {
            output.truncate(output.floor_char_boundary(MAX_READ));
            output.push_str("\n[line shortened]\n");
        }
        if last < total {
            output.push_str(&format!("[lines {start}-{last} of {total}]"));
        }
        Ok((ToolStatus::Ok, output))
    }
}

#[derive(Deserialize)]
struct ApplyPatch {
    patch: String,
}

impl Tools {
    async fn apply_patch(
        &self,
        call: &Call,
        sandbox: Option<&Sandbox>,
    ) -> Result<(ToolStatus, String)> {
        let ApplyPatch { patch } = arguments(call)?;
        // Not even with the user's permission: Grateful's setup changes only
        // through change_setup, which shows them what it saves.
        if let Some(own) = &self.sandbox {
            for file in patch::files(&patch)? {
                let path = self.workspace.join(file);
                ensure!(
                    !own.is_ours(&path),
                    "{} is Grateful's own data, which the agent may not change; use change_setup",
                    path.display()
                );
            }
        }
        if let Some(sandbox) = sandbox {
            let outside = self.outside(sandbox, &patch)?;
            ensure!(
                outside.is_empty(),
                "the user has not allowed changes to {}",
                outside.join(", ")
            );
        }
        let workspace = self.workspace.clone();
        let changed =
            tokio::task::spawn_blocking(move || patch::apply(&patch, &workspace)).await??;
        Ok((ToolStatus::Ok, changed.join("\n")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    async fn call(
        dir: &Path,
        name: &str,
        arguments: serde_json::Value,
        cancel: &CancellationToken,
    ) -> (ToolStatus, String) {
        let call = Call {
            id: "call/1".into(),
            name: name.into(),
            arguments,
        };
        let tools = Tools {
            workspace: dir.into(),
            outputs: dir.join("outputs"),
            sandbox: None,
            mcp: Default::default(),
            setup: None,
            github: Some(GitHub {
                token: "github_pat_secret".into(),
                login: "octocat".into(),
                id: 1,
                site: crate::github::SITE.into(),
            }),
        };
        let (status, output, _) = tools.run(&call, Reach::Sandbox, cancel).await;
        (status, output)
    }

    #[tokio::test]
    async fn an_image_is_looked_at_for_what_its_bytes_are() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, bytes: &[u8]| std::fs::write(dir.path().join(name), bytes).unwrap();
        file("wide.txt", &picture::sample(4000, 100));
        file("notes.png", b"not an image");
        std::fs::create_dir(dir.path().join("folder.png")).unwrap();
        // Reading this would wait for someone to write to it.
        let pipe = dir.path().join("pipe.png");
        let made = std::process::Command::new("mkfifo").arg(pipe).status();
        assert!(made.unwrap().success());
        let tools = Tools {
            workspace: dir.path().into(),
            outputs: dir.path().join("outputs"),
            sandbox: None,
            mcp: Default::default(),
            setup: None,
            github: None,
        };
        let look = async |path: &str| {
            let call = Call {
                id: "c".into(),
                name: VIEW_IMAGE.into(),
                arguments: json!({"path": path}),
            };
            let cancel = CancellationToken::new();
            tools.run(&call, Reach::Sandbox, &cancel).await
        };
        let (status, output, pictures) = look("wide.txt").await;
        assert_eq!(status, ToolStatus::Ok, "{output}");
        assert!(
            output.contains("4000 x 100 pixels, shown to you at 2048 x 51"),
            "{output}"
        );
        assert_eq!(pictures[0].image.width, 2048);
        for (path, why) in [
            ("notes.png", "not a PNG"),
            ("folder.png", "not a file"),
            ("pipe.png", "not a file"),
            ("none.png", "could not look at"),
        ] {
            let (status, output, pictures) = look(path).await;
            assert_eq!(status, ToolStatus::Error);
            assert!(output.contains(why) && pictures.is_empty(), "{output}");
        }
    }

    #[tokio::test]
    async fn commands_have_the_github_token_and_no_output_shows_it() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        // Long enough to be shortened, with the token where the cut is.
        let command = format!(
            "test -n \"$GH_TOKEN\" && echo has it; head -c {} /dev/zero | tr '\\0' x; \
             echo $GH_TOKEN; seq 1 9000; echo $GH_TOKEN",
            HEAD - 15
        );
        let (status, output) =
            call(dir.path(), "shell", json!({"command": command}), &cancel).await;
        assert_eq!(status, ToolStatus::Ok, "{output}");
        assert!(output.starts_with("has it") && output.contains("bytes left out"));
        assert!(
            output.contains("[GitHub token]\n[exit status: 0]"),
            "{output}"
        );
        assert!(!output.contains("github_pat"), "{output}");

        std::fs::write(dir.path().join("kept"), "t=github_pat_secret\n").unwrap();
        let (_, output) = call(dir.path(), "read_file", json!({"path": "kept"}), &cancel).await;
        assert!(output.contains("t=[GitHub token]"), "{output}");
    }

    #[tokio::test]
    async fn shell_reports_output_and_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let arguments = json!({"command": "echo out; echo err >&2; exit 3"});
        let (status, output) = call(dir.path(), "shell", arguments, &cancel).await;
        assert_eq!(status, ToolStatus::Error);
        assert!(output.contains("out\nerr\n[exit status: 3]"), "{output}");
    }

    #[tokio::test]
    async fn shell_stops_everything_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let late = dir.path().join("late");
        let command = format!("(sleep 2; touch {}) & sleep 30", late.display());
        let cancel = CancellationToken::new();
        let started = Instant::now();

        let arguments = json!({"command": command, "timeout_seconds": 1});
        let (status, output) = call(dir.path(), "shell", arguments, &cancel).await;
        assert_eq!(status, ToolStatus::Error);
        assert!(output.contains("stopped after 1 seconds"), "{output}");

        let arguments = json!({"command": command});
        let (stopped, ()) = tokio::join!(call(dir.path(), "shell", arguments, &cancel), async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            cancel.cancel();
        });
        assert_eq!(stopped.0, ToolStatus::Interrupted);
        assert!(started.elapsed() < Duration::from_secs(10));

        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(!late.exists(), "a background process outlived its command");
    }

    #[tokio::test]
    async fn shell_returns_while_a_background_process_holds_its_output() {
        let dir = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let arguments = json!({"command": "sleep 60 & echo started"});
        let (status, _) = call(dir.path(), "shell", arguments, &CancellationToken::new()).await;
        assert_eq!(status, ToolStatus::Ok);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn long_output_is_shortened_and_kept_in_full() {
        let dir = tempfile::tempdir().unwrap();
        let arguments = json!({"command": "echo first; seq 1 20000; echo last"});
        let (_, output) = call(dir.path(), "shell", arguments, &CancellationToken::new()).await;
        assert!(output.len() < HEAD + TAIL + 500);
        assert!(output.contains("first") && output.contains("last"));
        // The id is the model's, so it must not choose the path.
        let full = std::fs::read_to_string(dir.path().join("outputs/call1.log")).unwrap();
        assert!(full.contains("\n10000\n"));
    }

    #[tokio::test]
    async fn read_file_numbers_lines_and_says_what_is_left() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(dir.path().join("b.bin"), [0xff, 0xfe, 0x00]).unwrap();
        let cancel = CancellationToken::new();

        let arguments = json!({"path": "a.txt", "offset": 2, "limit": 1});
        let (_, output) = call(dir.path(), "read_file", arguments, &cancel).await;
        assert_eq!(output, "     2\ttwo\n[lines 2-2 of 3]");

        for bad in [
            json!({"path": "b.bin"}),
            json!({"path": "missing"}),
            json!({"path": "a.txt", "offset": 9}),
            json!({}),
        ] {
            let (status, _) = call(dir.path(), "read_file", bad, &cancel).await;
            assert_eq!(status, ToolStatus::Error);
        }
    }
}
