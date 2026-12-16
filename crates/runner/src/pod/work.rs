//! The user's own work on the run's files: what the run changed, and taking
//! some of it back. The pod does it for as long as it lives, between turns as
//! well, as only it can reach the files. See `api::work`.
//!
//! The run started from the commit the clone was made at. Nobody but the
//! agent works in the clone, so all of what changed since is the run's.

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use api::work::{Did, Work, Worked};
use api::{Code, RunnerClient};
use runner_core::changes::{self, Changed, Changes};
use runner_core::tools::visible;
use tokio::process::Command;

/// Where the commit the clone was made at is noted, in the work folder.
const STARTED: &str = "started";

/// Note in `work` the commit `clone` is at, which the run starts from.
pub async fn note_start(clone: &Path, work: &Path) {
    let Ok(head) = output(git(clone).args(["rev-parse", "HEAD"])).await else {
        return;
    };
    note_started(work, &head);
}

/// Note that the run started at the commit `head`, as on the Mac it moved
/// from.
pub fn note_started(work: &Path, head: &[u8]) {
    let new = work.join(format!("{STARTED}.new"));
    let written =
        std::fs::write(&new, head).and_then(|()| std::fs::rename(&new, work.join(STARTED)));
    if let Err(error) = written {
        eprintln!("runner pod: could not note where the run starts: {error}");
    }
}

/// Do the work the user asks of the files of `clone`, until this runner is to
/// go. Nothing that changes them is done while `busy`, when the agent works.
pub async fn serve(client: RunnerClient, clone: &Path, work: &Path, busy: Arc<AtomicBool>) {
    loop {
        let asked = match client.next_work().await {
            Ok(Some(asked)) => asked,
            Ok(None) => continue,
            Err(error) if error.code == Code::Replaced => return,
            Err(error) => {
                eprintln!("runner pod: could not ask for work: {error}");
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        let busy = busy.load(Ordering::Relaxed);
        let worked = match done(&asked.work, clone, work, busy).await {
            Ok(worked) => worked,
            Err(error) => Worked::Failed {
                why: format!("{error:#}"),
            },
        };
        let did = Did {
            id: asked.id,
            worked,
        };
        if let Err(error) = client.did(&did).await {
            eprintln!("runner pod: could not say what came of work: {error}");
        }
    }
}

async fn done(work: &Work, clone: &Path, folder: &Path, busy: bool) -> Result<Worked> {
    if *work == Work::Pack {
        ensure!(
            !busy,
            "The run is at work in the cloud. Wait until it is done, or stop it first."
        );
        return Ok(Worked::Packed {
            pack: pack(clone, folder).await?,
        });
    }
    let start = std::fs::read_to_string(folder.join(STARTED));
    let start = start.context(
        "This run’s machine has no note of where the run started, so Grateful cannot tell what \
         it changed.",
    )?;
    let start = format!("{}^{{tree}}", start.trim());
    match work {
        Work::Changes => Ok(Worked::Changes {
            changes: what_changed(clone, folder, &start, None).await?,
        }),
        Work::TakeBack { file: seen, part } => {
            ensure!(
                !busy,
                "The run is still at work. Wait until it is done, or stop it first."
            );
            let path = changes::checked(&seen.path)?;
            let now = what_changed(clone, folder, &start, Some(path)).await?;
            let file = now.files.iter().find(|file| file.path == seen.path);
            ensure!(
                changes::unchanged(file, seen),
                "{} has changed since you looked. Look at the changes again.",
                visible(path)
            );
            match part {
                None if seen.was => restore(clone, folder, &start, seen).await?,
                None => changes::remove(clone, &seen.path)?,
                Some(part) => changes::take_back_part(clone, seen, *part)?,
            }
            Ok(Worked::Done)
        }
        Work::Pack => unreachable!("packed above"),
    }
}

/// The files of `clone`, packed to move to the Mac: after the commit its
/// branch on GitHub was at, as the Mac can fetch it.
async fn pack(clone: &Path, folder: &Path) -> Result<runner_core::pack::Pack> {
    ensure!(
        clone.join(".git").is_dir(),
        "The run's files in the cloud are gone, as it was idle for long. Only what it pushed is \
         left: start a new run on its branch instead."
    );
    let refs = output(git(clone).args([
        "for-each-ref",
        "--format=%(refname:strip=3)",
        "refs/remotes/origin",
    ]))
    .await?;
    let refs = String::from_utf8_lossy(&refs).into_owned();
    let branch = refs
        .lines()
        .find(|name| !name.is_empty() && *name != "HEAD")
        .context("The run's clone has no branch from GitHub to move from.")?;
    let tip = format!("refs/remotes/origin/{branch}");
    let base = output(git(clone).args(["merge-base", "HEAD", &tip])).await;
    let base = base.map_or(tip, |base| String::from_utf8_lossy(&base).trim().to_owned());
    let start = std::fs::read_to_string(folder.join(STARTED)).unwrap_or_default();
    let start = Some(start.trim().to_owned()).filter(|start| !start.is_empty());
    let start = start.unwrap_or_else(|| base.clone());
    let git = || git(clone);
    runner_core::pack::pack(&git, clone, &base, branch, &start)
        .await
        .map_err(anyhow::Error::msg)
}

/// What changed in `clone` from the tree `start` to now, in all of it or
/// with `only`, in that file.
async fn what_changed(
    clone: &Path,
    folder: &Path,
    start: &str,
    only: Option<&str>,
) -> Result<Changes> {
    // The files now, as a tree, with an index of its own.
    let index = folder.join("index-now");
    let own = clone.join(".git/index");
    if own.exists() {
        std::fs::copy(own, &index)?;
    }
    output(
        git(clone)
            .env("GIT_INDEX_FILE", &index)
            .args(["add", "--all"]),
    )
    .await?;
    let now = output(git(clone).env("GIT_INDEX_FILE", &index).arg("write-tree")).await?;
    let now = String::from_utf8_lossy(&now).trim().to_owned();
    let only: Vec<String> = only
        .map(|path| format!(":(literal){path}"))
        .into_iter()
        .collect();
    let compare = |how: &[&str]| {
        let mut git = git(clone);
        git.args([
            "diff-tree",
            "-r",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
        ])
        .args(how)
        .args([start, &now, "--"])
        .args(&only);
        git
    };
    let listed = output(&mut compare(&["--raw", "--numstat", "-z"])).await?;
    let patch = output(&mut compare(&["-p"])).await?;
    changes::read(&listed, &String::from_utf8_lossy(&patch)).context("Git's diff could not be read")
}

/// Put `file` of `clone` back as it is in `tree`. The index stays as it is.
async fn restore(clone: &Path, folder: &Path, tree: &str, file: &Changed) -> Result<()> {
    let index = folder.join("index-back");
    let _ = std::fs::remove_file(&index);
    output(
        git(clone)
            .env("GIT_INDEX_FILE", &index)
            .args(["read-tree", tree]),
    )
    .await?;
    let mut back = git(clone);
    back.env("GIT_INDEX_FILE", &index)
        .args(["checkout-index", "--force", "--"])
        .arg(&file.path);
    output(&mut back)
        .await
        .context("Git could not put the file back")?;
    Ok(())
}

/// Git in the clone, with the settings of the clone alone.
fn git(clone: &Path) -> Command {
    let mut git = Command::new("git");
    for setting in [
        "core.hooksPath=/dev/null",
        "core.fsmonitor=false",
        "gc.auto=0",
    ] {
        git.args(["-c", setting]);
    }
    git.current_dir(clone)
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0")
        // Old contents are not fetched for this: the clone has those it needs.
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    git
}

/// What `git` prints, once it has succeeded.
async fn output(git: &mut Command) -> Result<Vec<u8>> {
    let output = git.output().await.context("could not run git")?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        let line = said.lines().rev().find(|line| !line.trim().is_empty());
        bail!(
            "Git failed: {}",
            visible(line.unwrap_or("it gave no reason"))
        );
    }
    Ok(output.stdout)
}
