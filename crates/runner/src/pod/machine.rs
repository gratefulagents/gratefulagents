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
/// How much of the end of what a script printed is kept, in bytes.
const KEPT: u64 = 16 << 20;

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
    let printed = runner_core::commands::hide(&end_of(&log), hidden);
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

/// The last [`KEPT`] bytes of the file at `log`, as text even where they are
/// not. A line cut at the start is left out: it may be the rest of a secret,
/// which would no longer be known as one.
fn end_of(log: &Path) -> String {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let Ok(mut file) = std::fs::File::open(log) else {
        return String::new();
    };
    let size = file.metadata().map_or(0, |meta| meta.len());
    let _ = file.seek(SeekFrom::Start(size.saturating_sub(KEPT)));
    let mut bytes = Vec::new();
    let _ = file.take(KEPT).read_to_end(&mut bytes);
    let whole = match size > KEPT {
        true => bytes.iter().position(|byte| *byte == b'\n'),
        false => None,
    };
    let from = whole.map_or(0, |end| end + 1);
    String::from_utf8_lossy(&bytes[from..]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn environment(script: &str) -> Environment {
        Environment {
            repo: "https://example.com/team/repo".into(),
            script: script.into(),
            variables: Default::default(),
            secrets: [("TOKEN".to_owned(), "token-6c1d0e83".to_owned())].into(),
        }
    }

    #[tokio::test]
    async fn a_script_that_prints_what_is_not_text_still_says_why_it_failed() {
        let dir = tempfile::tempdir().unwrap();
        let script = "printf 'bad \\377 byte\\n'; echo \"cannot install with $TOKEN\"; exit 3";
        let hidden = [("TOKEN".to_owned(), "token-6c1d0e83".to_owned())];
        let why = set_up(&environment(script), dir.path(), dir.path(), &[], &hidden)
            .await
            .unwrap_err();
        assert!(why.contains("cannot install with [TOKEN]"), "{why}");
        assert!(why.contains("exit status: 3"), "{why}");
        let log = std::fs::read_to_string(dir.path().join("outputs/setup.log")).unwrap();
        assert!(
            log.contains("bad \u{fffd} byte") && !log.contains("token-6c1d"),
            "{log}"
        );
    }

    #[tokio::test]
    async fn only_the_end_of_a_long_output_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        // The cut falls inside the secret on the first line.
        let script = format!(
            "printf %s $TOKEN; head -c {} /dev/zero | tr '\\0' x; echo; echo the end",
            KEPT - 4 - "\nthe end\n".len() as u64
        );
        let hidden = [("TOKEN".to_owned(), "token-6c1d0e83".to_owned())];
        set_up(&environment(&script), dir.path(), dir.path(), &[], &hidden)
            .await
            .unwrap();
        let log = std::fs::read_to_string(dir.path().join("outputs/setup.log")).unwrap();
        assert!(
            log.ends_with("the end\n") && !log.contains("0e83"),
            "{}",
            log.len()
        );
    }
}
