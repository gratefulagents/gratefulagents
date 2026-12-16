//! What the agent can do: run a command, read a file, edit files, and use
//! the tools of MCP servers.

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
use crate::mcp::{self, Servers};
use crate::patch;
use crate::sandbox::{self, Sandbox};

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
    /// What they may do without asking. None in a pod, which is limit enough.
    pub sandbox: Option<Sandbox>,
    /// The run's MCP servers.
    pub mcp: Arc<Servers>,
}

/// How far a call may reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    /// As far as the sandbox allows.
    Sandbox,
    /// Plan mode: only tools that change nothing run, and commands cannot
    /// change the project either.
    ReadOnly,
    /// As far as the user's own permissions, because they allowed it.
    Full,
}

/// The tools that run in plan mode. Any other could change something, and
/// that includes every tool of an MCP server, whatever the server says of it.
const READ_ONLY_TOOLS: [&str; 3] = ["shell", "read_file", mcp::FIND_TOOLS];

/// Permission a call needs from the user first.
pub struct Question {
    /// Exactly what they would allow.
    pub scope: String,
    pub reason: String,
    /// Whether allowing it always covers every call of the tool, whatever
    /// its scope, rather than the same scope again.
    pub whole_tool: bool,
}

impl Question {
    /// What the user must have always allowed before for that to cover this
    /// call: the same scope, or for a tool whose every call asks, anything.
    pub fn always(&self) -> Option<&str> {
        (!self.whole_tool).then_some(self.scope.as_str())
    }
}

impl Tools {
    /// What to ask the user before running `call`, if anything.
    pub fn question(&self, call: &Call) -> Option<Question> {
        let Question {
            scope,
            reason,
            whole_tool,
        } = self.limits(call)?;
        Some(Question {
            scope: visible(&scope),
            reason: visible(&reason),
            whole_tool,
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
                Some(Question {
                    scope: shell.command,
                    reason: shell
                        .justification
                        .filter(|reason| !reason.trim().is_empty())
                        .unwrap_or_else(|| "Run this command with your full permissions?".into()),
                    whole_tool: false,
                })
            }
            "apply_patch" => {
                let ApplyPatch { patch } = arguments(call).ok()?;
                let outside = self.outside(sandbox, &patch).ok()?;
                (!outside.is_empty()).then(|| Question {
                    scope: outside.join("\n"),
                    reason: "Change files that need your permission?".into(),
                    whole_tool: false,
                })
            }
            // Whatever it says about itself, a server's tool may change anything.
            name if mcp::is_tool(name) => Some(self.mcp.question(call)),
            _ => None,
        }
    }

    /// The files `patch` changes that need the user's permission, by where
    /// they really are: a link must not pass for a file in the project.
    fn outside(&self, sandbox: &Sandbox, patch: &str) -> Result<Vec<String>> {
        Ok(patch::files(patch)?
            .into_iter()
            .map(|file| self.workspace.join(file))
            .filter(|path| !sandbox.may_write(path))
            .map(|path| sandbox::real(&path).unwrap_or(path).display().to_string())
            .collect())
    }

    /// Run `call` as far as `reach`. Whatever goes wrong is told to the
    /// model, never the caller.
    pub async fn run(
        &self,
        call: &Call,
        reach: Reach,
        cancel: &CancellationToken,
    ) -> (ToolStatus, String) {
        if cancel.is_cancelled() {
            return (
                ToolStatus::Interrupted,
                "The user stopped the run before this started.".into(),
            );
        }
        let read_only = reach == Reach::ReadOnly;
        if read_only && !READ_ONLY_TOOLS.contains(&call.name.as_str()) {
            return (ToolStatus::Error, PLAN_MODE.into());
        }
        let sandbox = self.sandbox.as_ref().filter(|_| reach != Reach::Full);
        let result = match call.name.as_str() {
            "shell" => self.shell(call, sandbox, read_only, cancel).await,
            "read_file" => self.read_file(call).await,
            "apply_patch" => self.apply_patch(call, sandbox).await,
            other => match self.mcp.call(call, &self.outputs, cancel).await {
                Some(result) => Ok(result),
                None => Err(anyhow::anyhow!("there is no tool named {other:?}")),
            },
        };
        result.unwrap_or_else(|error| (ToolStatus::Error, format!("{error:#}")))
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
                "enum": ["use_default", ESCALATED],
                "description": format!("Use {ESCALATED} to run this command outside the sandbox, which the user must approve."),
            });
            shell["properties"]["justification"] = json!({
                "type": "string",
                "description": format!("With {ESCALATED}: a short question asking the user to allow this, saying what it is for."),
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

const ESCALATED: &str = "require_escalated";

/// What the model is told when plan mode stops a call.
pub const PLAN_MODE: &str = "The user chose plan mode, which changes nothing, so this did not run. Put it in your plan instead.";

#[derive(Deserialize)]
struct Shell {
    command: String,
    timeout_seconds: Option<u64>,
    sandbox_permissions: Option<String>,
    justification: Option<String>,
}

impl Shell {
    fn wants_out(&self) -> bool {
        self.sandbox_permissions.as_deref() == Some(ESCALATED)
    }
}

impl Tools {
    async fn shell(
        &self,
        call: &Call,
        sandbox: Option<&Sandbox>,
        read_only: bool,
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

        let mut shell = match sandbox {
            Some(sandbox) => {
                ensure!(sandbox::ENFORCED, "the user has not allowed this command");
                sandbox.limit(&user_shell(), read_only)
            }
            None => {
                ensure!(
                    !read_only,
                    "{PLAN_MODE} Commands cannot be held to plan mode here."
                );
                Command::new(user_shell())
            }
        };
        let mut child = shell
            .args(["-lc", &command])
            .current_dir(workspace)
            .envs([("PAGER", "cat"), ("GIT_PAGER", "cat"), ("TERM", "dumb")])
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

        let output = shorten(&tokio::fs::read(&path).await?, &path);
        Ok((status, format!("{output}\n[{ending}]")))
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
pub(crate) struct Group(Option<i32>);

impl Group {
    /// The group `child` leads.
    pub(crate) fn of(child: &tokio::process::Child) -> Self {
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

impl Tools {
    async fn read_file(&self, call: &Call) -> Result<(ToolStatus, String)> {
        let ReadFile {
            path,
            offset,
            limit,
        } = arguments(call)?;
        let path = self.workspace.join(path);
        if let Some(sandbox) = &self.sandbox {
            ensure!(
                sandbox.may_read(&path),
                "{} is Grateful's own data, which the agent may not read",
                path.display()
            );
        }
        let bytes = tokio::fs::read(&path)
            .await
            .with_context(|| format!("could not read {}", path.display()))?;
        let Ok(text) = String::from_utf8(bytes) else {
            bail!("{} is not a text file", path.display());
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
        };
        tools.run(&call, Reach::Sandbox, cancel).await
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
    async fn plan_mode_without_a_sandbox_runs_nothing_that_could_change_files() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools {
            workspace: dir.path().into(),
            outputs: dir.path().join("outputs"),
            sandbox: None,
            mcp: Default::default(),
        };
        let patch = "*** Begin Patch\n*** Add File: a.txt\n+a\n*** End Patch";
        for (name, arguments) in [
            ("shell", json!({"command": "touch a.txt"})),
            ("apply_patch", json!({"patch": patch})),
        ] {
            let call = Call {
                id: "c1".into(),
                name: name.into(),
                arguments,
            };
            let cancel = CancellationToken::new();
            let (status, output) = tools.run(&call, Reach::ReadOnly, &cancel).await;
            assert_eq!(status, ToolStatus::Error);
            assert!(output.contains("plan mode"), "{output}");
        }
        assert!(!dir.path().join("a.txt").exists());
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
