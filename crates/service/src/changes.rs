//! What a run changed in its folder, and taking some of it back.
//!
//! As its agent sets to work, and as the run goes idle, the files of the
//! folder are kept as a Git tree in the repository's own history: nothing
//! refers to it, so Git keeps it for two weeks at least once it tidies up, and
//! neither the index nor a branch is touched. What changed while the run was
//! idle was someone else's doing, the user's or another run's.

use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use runner_core::changes::{self, Changed, Changes};
use runner_core::event::Event;
use runner_core::tools::visible;

use crate::db::Snapshot;
use crate::git::{self, Repo, Scratch, git, output};
use crate::{Run, Service, Status, lock};

pub(crate) const NOT_YET: &str = "The run has changed nothing yet.";

impl Service {
    /// The files of `folder` as they are now, kept as a tree in its
    /// repository's history, with the commit checked out. None if it is in
    /// no repository, or Git failed.
    pub(crate) async fn keep_files(&self, folder: &Path) -> Option<(String, Option<String>)> {
        let repo = kept_by_git(folder).await.ok()?;
        let scratch = Scratch::new().ok()?;
        let tree = self.files_now(&repo, &scratch).await.ok()?;
        keep(&repo, &scratch, &tree).await.ok()?;
        Some((tree, repo.commit("HEAD").await))
    }

    /// The files of the run's folder in `repo` now, as a tree whose new
    /// objects are in `scratch`.
    pub(crate) async fn files_now(&self, repo: &Repo, scratch: &Scratch) -> Result<String> {
        let snapshot = repo
            .snapshot(&self.0.home, scratch, true, &repo.inside)
            .await;
        Ok(snapshot.context("Git could not read the files")?.tree)
    }

    /// All that `run` changed in its folder, from where it started to now.
    pub async fn changes(&self, run: &str) -> Result<Changes> {
        let Some((run, repo, snapshots, start)) = self.started(run).await? else {
            return Ok(Changes::default());
        };
        let scratch = Scratch::new()?;
        let now = self.files_now(&repo, &scratch).await?;
        let mut changes = diff(&repo, &scratch, &start, &now, None).await?;
        let idle = !matches!(run.status, Status::Running) && !self.at_work(&run.id).await?;
        let (_, mut others) = whose(&repo, &scratch, &snapshots, &now, idle).await;
        others.extend(
            self.alongside(&run, &repo, &scratch, &snapshots, &now)
                .await,
        );
        for file in &mut changes.files {
            file.others = others.contains(&file.path);
        }
        Ok(changes)
    }

    /// Take `seen`, a file of what `run` changed, back to how it was when the
    /// run started, or with `part` only that part of it. Nothing changes if
    /// the file is not as `seen` says any more.
    pub async fn take_back(&self, run: &str, seen: &Changed, part: Option<usize>) -> Result<()> {
        self.not_at_work(run).await?;
        let path = changes::checked(&seen.path)?;
        let (_, repo, _, start) = self.started(run).await?.context(NOT_YET)?;
        self.alone(run, &repo.root).await?;
        let scratch = Scratch::new()?;
        let now = self.files_now(&repo, &scratch).await?;
        let changes = diff(&repo, &scratch, &start, &now, Some(path)).await?;
        let file = changes.files.iter().find(|file| file.path == seen.path);
        ensure!(
            changes::unchanged(file, seen),
            "{} has changed since you looked. Look at the changes again.",
            visible(path)
        );
        match part {
            None if seen.was => self.restore(&repo, &start, &[path]).await,
            None => changes::remove(&repo.root, &seen.path),
            Some(part) => changes::take_back_part(&repo.root, seen, part),
        }
    }

    /// Put `paths` of `repo` back as they are in `tree`, through Git within
    /// the agent's limits, as filters may run. The index stays as it is.
    pub(crate) async fn restore(&self, repo: &Repo, tree: &str, paths: &[&str]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let scratch = Scratch::new()?;
        let mut read = scratch.lends(git(&repo.root))?;
        output(read.args(["read-tree", tree])).await?;
        let mut write = scratch.lends(repo.files(&self.0.home)?)?;
        write.args(["checkout-index", "--force", "--"]).args(paths);
        output(&mut write)
            .await
            .context("Git could not put the files back")?;
        Ok(())
    }

    /// The run, its repository, the moments kept of it, and the tree it
    /// started from. None if its agent did not set to work yet, which is when
    /// the first is kept.
    pub(crate) async fn started(
        &self,
        run: &str,
    ) -> Result<Option<(Run, Repo, Vec<Snapshot>, String)>> {
        let run = self.0.db.run(run).await?.context("there is no such run")?;
        ensure!(
            !run.coordinator,
            "The project conversation has no files to review."
        );
        if let Some(worktree) = &run.worktree {
            let root = &worktree.root;
            ensure!(
                Path::new(root).exists(),
                "The copy is gone: there is no {root}."
            );
        }
        let repo = repo_of(&run).await?;
        let snapshots = self.0.db.snapshots(&run.id).await?;
        let start = match (snapshots.first(), &run.worktree) {
            (Some(first), _) => first.tree.clone(),
            (None, Some(worktree)) if !worktree.changes => format!("{}^{{tree}}", worktree.start),
            _ => {
                // Nothing but what the user wrote, if that was read at all.
                let last = self.0.db.last_event(&run.id).await?;
                let new = matches!(last, None | Some(Event::User { .. }));
                ensure!(
                    new && run.status == Status::Running,
                    "This run started before gratefulagents kept track of what runs change."
                );
                return Ok(None);
            }
        };
        let mut there = git(&repo.root);
        there.args(["cat-file", "-e", &start]);
        ensure!(
            output(&mut there).await.is_ok(),
            "Git no longer has the files as they were when the run started."
        );
        Ok(Some((run, repo, snapshots, start)))
    }

    /// The files other runs in the same folder changed in turns of theirs
    /// that went on while one of `run`'s own did, when the files are as
    /// `now` has them. Who changed those is not known, so they are not the
    /// run's alone.
    pub(crate) async fn alongside(
        &self,
        run: &Run,
        repo: &Repo,
        scratch: &Scratch,
        snapshots: &[Snapshot],
        now: &str,
    ) -> HashSet<String> {
        let time = clock();
        let mine = turns(snapshots, time);
        let mut theirs = HashSet::new();
        let Ok(runs) = self.0.db.runs().await else {
            return theirs;
        };
        let others = runs.iter().filter(|other| {
            other.id != run.id && Path::new(&other.workspace).starts_with(&repo.root)
        });
        for other in others {
            let Ok(kept) = self.0.db.snapshots(&other.id).await else {
                continue;
            };
            let at_work = other.status == Status::Running;
            for Turn {
                from,
                to,
                before,
                after,
            } in turns(&kept, time)
            {
                let together = mine.iter().any(|turn| from <= turn.to && turn.from <= to);
                let after = match after {
                    Some(after) => after.tree.as_str(),
                    None if at_work => now,
                    None => continue,
                };
                if together {
                    theirs.extend(names(repo, scratch, &before.tree, after).await);
                }
            }
        }
        theirs
    }

    /// Fails if another run is at work in the folder `top` is the top of,
    /// saying which.
    pub(crate) async fn alone(&self, run: &str, top: &Path) -> Result<()> {
        let runs = self.0.db.runs().await?;
        let other = runs.iter().find(|other| {
            other.id != run
                && !other.coordinator
                && other.status == Status::Running
                && Path::new(&other.workspace).starts_with(top)
        });
        if let Some(other) = other {
            bail!(
                "Another run, “{}”, is at work in this folder. Wait until it is done, or stop it \
                 first.",
                other.title
            );
        }
        Ok(())
    }

    /// Whether an agent is at work on `run` now, wherever agents work.
    pub async fn at_work(&self, run: &str) -> Result<bool> {
        if let Some(background) = &self.0.background {
            return background.at_work(run).await;
        }
        Ok(lock(&self.0.running).contains_key(run))
    }

    /// The commands `run` left running, each in a line.
    pub(crate) async fn left_running(&self, run: &str) -> Result<Vec<String>> {
        if let Some(background) = &self.0.background {
            return background.left_running(run).await;
        }
        let commands = lock(&self.0.commands).get(run).cloned();
        Ok(commands.map_or_else(Vec::new, |commands| commands.watch().borrow().clone()))
    }

    /// Fails if an agent is at work on `run`, after a moment for one that is
    /// about to end.
    pub(crate) async fn not_at_work(&self, run: &str) -> Result<()> {
        ensure!(
            self.idle(run).await?,
            "The run is still at work. Wait until it is done, or stop it first."
        );
        Ok(())
    }
}

/// The repository that keeps the files of the folder `run` works in. One made
/// for a plain run has none, though it can be inside another, such as one of
/// the user's settings with all of their home in it.
pub(crate) async fn repo_of(run: &Run) -> Result<Repo> {
    ensure!(
        !run.plain,
        "This run has no folder of yours, so gratefulagents does not keep track of what it changes."
    );
    kept_by_git(Path::new(&run.workspace)).await
}

/// The repository that keeps the files of `folder`.
async fn kept_by_git(folder: &Path) -> Result<Repo> {
    let repo = Repo::of(folder).await.ok();
    let ignored = match &repo {
        Some(repo) => repo.ignores_folder().await,
        None => false,
    };
    match repo.filter(|_| !ignored) {
        Some(repo) => Ok(repo),
        None => bail!(
            "Git does not keep the files of {}, so gratefulagents cannot tell what the run changed.",
            folder.display()
        ),
    }
}

/// A run at work: when it began and ended, in milliseconds since 1970, and
/// what the files were then. One still at work has no end yet.
struct Turn<'a> {
    from: i64,
    to: i64,
    before: &'a Snapshot,
    after: Option<&'a Snapshot>,
}

/// The turns of a run, from the moments of its files, one not over ending
/// `now`. Those whose times are not known are left out.
fn turns(snapshots: &[Snapshot], now: i64) -> Vec<Turn<'_>> {
    let mut turns = Vec::new();
    for pair in snapshots.windows(2) {
        if let [before, after] = pair
            && !(before.ended && !after.ended)
            && let (Some(from), Some(to)) = (before.taken, after.taken)
        {
            let after = Some(after);
            turns.push(Turn {
                from,
                to,
                before,
                after,
            });
        }
    }
    if let Some(before) = snapshots.last().filter(|last| !last.ended)
        && let Some(from) = before.taken
    {
        turns.push(Turn {
            from,
            to: now,
            before,
            after: None,
        });
    }
    turns
}

/// Milliseconds since 1970.
fn clock() -> i64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.map_or(0, |since| since.as_millis() as i64)
}

/// Keep `tree`, whose new objects are in `scratch`, in the history of `repo`.
pub(crate) async fn keep(repo: &Repo, scratch: &Scratch, tree: &str) -> Result<()> {
    if !scratch.has_objects() {
        return Ok(());
    }
    // Only what is new, in one step.
    let packs = repo.shared.join("objects/pack");
    let mut pack = scratch.collects(git(&repo.root), repo)?;
    pack.args(["pack-objects", "--revs", "--local", "--quiet"])
        .arg(packs.join("pack"));
    let made = git::finish(&mut pack, format!("{tree}\n").as_bytes(), |_| {}).await?;
    // One with nothing in it has its header and checksum alone.
    let name = format!("pack-{}", String::from_utf8_lossy(&made).trim());
    let pack = packs.join(format!("{name}.pack"));
    if pack.metadata().is_ok_and(|pack| pack.len() <= 32) {
        let _ = std::fs::remove_file(packs.join(format!("{name}.idx")));
        let _ = std::fs::remove_file(pack);
    }
    Ok(())
}

/// The files the run changed in its turns from the first of `snapshots` on,
/// and those someone else changed meanwhile: while it was idle, from the end
/// of a turn to the next, and since the last if it is `idle` now, when the
/// files are as `now` has them.
pub(crate) async fn whose(
    repo: &Repo,
    scratch: &Scratch,
    snapshots: &[Snapshot],
    now: &str,
    idle: bool,
) -> (HashSet<String>, HashSet<String>) {
    let (mut own, mut others) = (HashSet::new(), HashSet::new());
    for pair in snapshots.windows(2) {
        if let [before, after] = pair {
            let changed = names(repo, scratch, &before.tree, &after.tree).await;
            match before.ended && !after.ended {
                true => others.extend(changed),
                false => own.extend(changed),
            }
        }
    }
    if let Some(last) = snapshots.last() {
        let changed = names(repo, scratch, &last.tree, now).await;
        match last.ended && idle {
            true => others.extend(changed),
            false => own.extend(changed),
        }
    }
    (own, others)
}

/// Git, to compare two trees of `repo`, one of which may be in `scratch`.
fn comparing(repo: &Repo, scratch: &Scratch) -> Result<tokio::process::Command> {
    let mut git = scratch.lends(git(&repo.root))?;
    git.args([
        "diff-tree",
        "-r",
        "--no-renames",
        "--no-ext-diff",
        "--no-textconv",
    ]);
    Ok(git)
}

/// What of `repo` is compared: the run's folder, or with `only`, that file.
fn within(repo: &Repo, only: Option<&str>) -> Vec<String> {
    match only {
        Some(path) => vec![format!(":(literal){path}")],
        None if repo.inside.as_os_str().is_empty() => Vec::new(),
        None => vec![format!(":(literal){}", repo.inside.display())],
    }
}

/// What changed from `from` to `to`.
pub(crate) async fn diff(
    repo: &Repo,
    scratch: &Scratch,
    from: &str,
    to: &str,
    only: Option<&str>,
) -> Result<Changes> {
    let mut listed = comparing(repo, scratch)?;
    listed.args(["--raw", "--numstat", "-z", from, to, "--"]);
    let listed = output(listed.args(within(repo, only))).await?;
    let mut patch = comparing(repo, scratch)?;
    patch.args(["-p", from, to, "--"]);
    let patch = output(patch.args(within(repo, only))).await?;
    let patch = String::from_utf8_lossy(&patch);
    changes::read(&listed, &patch).context("Git's diff could not be read")
}

/// The files of the run's folder that differ from `from` to `to`, or none if
/// Git cannot tell.
pub(crate) async fn names(repo: &Repo, scratch: &Scratch, from: &str, to: &str) -> Vec<String> {
    let Ok(mut names) = comparing(repo, scratch) else {
        return Vec::new();
    };
    names.args(["--name-only", "-z", from, to, "--"]);
    let Ok(names) = output(names.args(within(repo, None))).await else {
        return Vec::new();
    };
    let names = names
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty());
    names
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect()
}
