//! The machine a repository's runs start on: the image's own tools, and what
//! the user's setup script for the repository adds. The script runs in the
//! clone before the agent starts, once on the run's disk: a later pod of the
//! same run finds what it left. A new run starts afresh, as each has a disk
//! of its own.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use api::Environment;
use tokio::process::Command;

/// How long a setup script may take.
const TIME: Duration = Duration::from_secs(20 * 60);
/// How much of the end of a failed script's output the user is shown.
const SHOWN: usize = 20;

/// Run the setup script of `environment` in `workspace`, unless it ran on
/// this disk already as it is now. Its commands get `env` and the
/// environment's variables and secrets; what it prints is kept in `work`'s
/// outputs, with `hidden` written out by name. An error says why it failed.
pub async fn set_up(
    environment: &Environment,
    workspace: &Path,
    work: &Path,
    env: &[(String, String)],
    hidden: &[(String, String)],
) -> Result<(), String> {
    let script = environment.script.trim();
    let done = work.join("setup-done");
    if script.is_empty() || std::fs::read_to_string(&done).is_ok_and(|ran| ran == script) {
        return Ok(());
    }
    let outputs = work.join("outputs");
    let _ = std::fs::create_dir_all(&outputs);
    let log = outputs.join("setup.log");
    let file = std::fs::File::create(&log).map_err(|error| error.to_string())?;
    let errors = file.try_clone().map_err(|error| error.to_string())?;
    let mut bash = Command::new("bash");
    bash.args(["-lc", script])
        .current_dir(workspace)
        .envs(env.iter().cloned())
        .envs(environment.variables.iter())
        .envs(environment.secrets.iter())
        .stdin(Stdio::null())
        .stdout(file)
        .stderr(errors)
        .process_group(0)
        .kill_on_drop(true);
    let mut child = bash
        .spawn()
        .map_err(|error| format!("The repository's setup script could not start: {error}"))?;
    // Stops what it started too, however this ends.
    let _group = runner_core::tools::Group::of(&child);
    let ended = tokio::time::timeout(TIME, child.wait()).await;
    let printed = std::fs::read_to_string(&log).unwrap_or_default();
    let printed = runner_core::commands::hide(&printed, hidden);
    let _ = std::fs::write(&log, &printed);
    let how = match ended {
        Ok(Ok(status)) if status.success() => {
            return std::fs::write(&done, script).map_err(|error| error.to_string());
        }
        Ok(Ok(status)) => format!("it ended with {status}"),
        Ok(Err(error)) => format!("it could not be waited for: {error}"),
        Err(_) => format!("it took longer than {} minutes", TIME.as_secs() / 60),
    };
    let lines: Vec<&str> = printed.lines().collect();
    let last = lines[lines.len().saturating_sub(SHOWN)..].join("\n");
    Err(format!(
        "The repository's setup script failed, so the agent did not start: {how}. Change it \
         under Cloud in the app, then send a message to try again. The end of what it printed:\n{last}"
    ))
}
