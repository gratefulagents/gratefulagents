//! What the agent can do: run a command, read a file, edit files.
//!
//! Nothing here is sandboxed. In a pod the pod is the boundary; on a laptop
//! the agent can do whatever the user can.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use rig_core::completion::ToolDefinition;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::event::{Call, ToolStatus};
use crate::patch;

const DEFAULT_TIMEOUT: u64 = 120;
const MAX_TIMEOUT: u64 = 1800;
/// How much of a command's output the model sees: the start, and more of the
/// end, where errors usually are.
const HEAD: usize = 4 * 1024;
const TAIL: usize = 12 * 1024;
const MAX_LINES: usize = 2000;
const MAX_READ: usize = 64 * 1024;

pub fn definitions() -> Vec<ToolDefinition> {
    let tool = |name: &str, description: &str, parameters| {
        let name = name.try_into().expect("our tool names are valid");
        ToolDefinition::new(name, description, parameters)
    };
    vec![
        tool(
            "shell",
            "Run a command with the user's shell in the workspace and return its output and exit \
             code. Each command starts fresh: directory changes and variables do not carry over, \
             and anything left in the background is stopped when the command returns. Long \
             output is shortened, with the full output saved to a file.",
            json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"},
                    "timeout_seconds": {
                        "type": "integer",
                        "description": format!("Default {DEFAULT_TIMEOUT}, at most {MAX_TIMEOUT}."),
                    },
                },
                "required": ["command"],
            }),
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
    ]
}

/// Run `call`. Whatever goes wrong is told to the model, never the caller.
pub async fn run(
    call: &Call,
    workspace: &Path,
    outputs: &Path,
    cancel: &CancellationToken,
) -> (ToolStatus, String) {
    if cancel.is_cancelled() {
        return (
            ToolStatus::Interrupted,
            "The user stopped the run before this started.".into(),
        );
    }
    let result = match call.name.as_str() {
        "shell" => shell(call, workspace, outputs, cancel).await,
        "read_file" => read_file(call, workspace).await,
        "apply_patch" => apply_patch(call, workspace).await,
        other => Err(anyhow::anyhow!("there is no tool named {other:?}")),
    };
    result.unwrap_or_else(|error| (ToolStatus::Error, format!("{error:#}")))
}

fn arguments<T: DeserializeOwned>(call: &Call) -> Result<T> {
    serde_json::from_value(call.arguments.clone())
        .with_context(|| format!("invalid arguments for {}", call.name))
}

#[derive(Deserialize)]
struct Shell {
    command: String,
    timeout_seconds: Option<u64>,
}

async fn shell(
    call: &Call,
    workspace: &Path,
    outputs: &Path,
    cancel: &CancellationToken,
) -> Result<(ToolStatus, String)> {
    let Shell {
        command,
        timeout_seconds,
    } = arguments(call)?;
    let timeout = timeout_seconds
        .unwrap_or(DEFAULT_TIMEOUT)
        .clamp(1, MAX_TIMEOUT);

    // The command writes straight to a file. That keeps all of its output, and
    // a process it leaves behind cannot hold us up by keeping a pipe open.
    tokio::fs::create_dir_all(outputs).await?;
    let name: String = call
        .id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "-_".contains(*c))
        .collect();
    let path = outputs.join(format!("{name}.log"));
    let file = std::fs::File::create(&path)?;

    let mut child = Command::new(user_shell())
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
    let group = Group(child.id().and_then(|id| i32::try_from(id).ok()));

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

struct Group(Option<i32>);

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
fn user_shell() -> PathBuf {
    std::env::var_os("SHELL")
        .map(PathBuf::from)
        .filter(|path| {
            let name = path.file_name().and_then(|name| name.to_str());
            matches!(name, Some("bash" | "zsh"))
        })
        .unwrap_or_else(|| "/bin/sh".into())
}

fn shorten(output: &[u8], full: &Path) -> String {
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

async fn read_file(call: &Call, workspace: &Path) -> Result<(ToolStatus, String)> {
    let ReadFile {
        path,
        offset,
        limit,
    } = arguments(call)?;
    let path = workspace.join(path);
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

#[derive(Deserialize)]
struct ApplyPatch {
    patch: String,
}

async fn apply_patch(call: &Call, workspace: &Path) -> Result<(ToolStatus, String)> {
    let ApplyPatch { patch } = arguments(call)?;
    let workspace = workspace.to_owned();
    let changed = tokio::task::spawn_blocking(move || patch::apply(&patch, &workspace)).await??;
    Ok((ToolStatus::Ok, changed.join("\n")))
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
        run(&call, dir, &dir.join("outputs"), cancel).await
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
