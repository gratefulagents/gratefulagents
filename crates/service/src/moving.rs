//! Moving a run between this Mac and the cloud. A run leaves with all it
//! saved and its files: its commits the cloud may not have, and what was not
//! committed, without what Git ignores or what may hold secrets. It ends here
//! only once the cloud has it. One that arrives gets a copy of the user's
//! folder of its own, made from the files that came, and the run in the
//! cloud ends only once it is here.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use runner_core::event::{Event, Place};
use runner_core::pack::{self, Pack};
use runner_core::picture::Picture;
use runner_core::tools::visible;
use tokio::process::Command;

use crate::git::{Repo, Scratch, git, output, text};
use crate::worktree::{UNUSED, Worktree, bring_ignored};
use crate::{Run, Service, Status};

const AT_WORK: &str = "The run is at work. Wait until it is done, or stop it first.";
/// As the server says it too: the question would be lost on the way.
const ANSWER_FIRST: &str = "Answer its question first, then move it.";
/// How long Git has to fetch what a run that arrives was made from.
const FETCH_TIME: Duration = Duration::from_secs(120);

/// A run of this Mac, packed to go on in the cloud.
#[derive(Clone, Debug)]
pub struct Leaving {
    /// The move, as the cloud tells it from another.
    pub from: String,
    /// Its repository's address, as the cloud clones it.
    pub repo: String,
    pub branch: String,
    pub title: String,
    pub model: String,
    pub effort: Option<String>,
    pub subagent_names: BTreeMap<String, String>,
    /// All it saved, the undone included, ending with its move.
    pub events: Vec<Event>,
    pub images: Vec<Picture>,
    pub pack: Pack,
    /// The commands it left running, which stop.
    pub running: Vec<String>,
}

/// A run of the cloud, to go on here.
#[derive(Clone, Debug)]
pub struct Arriving {
    pub title: String,
    pub model: String,
    pub effort: Option<String>,
    pub subagent_names: BTreeMap<String, String>,
    /// All it saved, ending with its move here.
    pub events: Vec<Event>,
    pub images: Vec<Picture>,
    pub pack: Pack,
}

/// The https address of the repository Git reaches at `url`, as the cloud
/// clones it, if it has one.
pub fn https_of(url: &str) -> Option<String> {
    let url = url.trim();
    let rest = if let Some(rest) = url.strip_prefix("https://") {
        rest.to_owned()
    } else if let Some(rest) = url.strip_prefix("ssh://") {
        let rest = rest.split_once('@').map_or(rest, |(_, rest)| rest);
        let (host, path) = rest.split_once('/')?;
        let host = host.split(':').next()?;
        format!("{host}/{path}")
    } else if let Some((user_host, path)) = url.split_once(':')
        && !url.contains("://")
    {
        let host = user_host
            .split_once('@')
            .map_or(user_host, |(_, host)| host);
        format!("{host}/{path}")
    } else {
        return None;
    };
    let rest = rest.split_once('@').map_or(rest.as_str(), |(_, rest)| rest);
    let (host, path) = rest.split_once('/')?;
    let path = path.trim_end_matches('/').trim_end_matches(".git");
    (!host.is_empty() && !path.is_empty() && !path.contains(['?', '#', ' ']))
        .then(|| format!("https://{}/{path}", host.to_ascii_lowercase()))
}

impl Service {
    /// Pack `run` to go on in the cloud. Nothing here changes.
    pub async fn leaving(&self, run: &str) -> Result<Leaving> {
        self.stays_local(run).await?;
        let found = self.0.db.run(run).await?.context("there is no such run")?;
        ensure!(found.status != Status::Running, AT_WORK);
        ensure!(found.status != Status::Asking, ANSWER_FIRST);
        ensure!(
            !found.plain,
            "This run has no folder of yours, and a run in the cloud needs a repository to clone. \
             It stays on this Mac."
        );
        let events = self.all_events(run).await?;
        ensure!(
            !api_moved(&events),
            "This run moved to the cloud already. Go on with it there."
        );
        let dir =
            match &found.worktree {
                Some(worktree) => PathBuf::from(&worktree.root),
                None => Repo::of(Path::new(&found.workspace))
                    .await
                    .with_context(|| {
                        format!(
                            "{} is not in a Git repository, so its files cannot move to the cloud.",
                            found.workspace
                        )
                    })?
                    .root,
            };
        let (remote, branch) = remote_branch(&dir, found.worktree.as_ref()).await?;
        let url = text(git(&dir).args(["remote", "get-url", &remote])).await?;
        let repo = https_of(&url).with_context(|| {
            format!(
                "The cloud clones over https, and {} is not an address it can: give the \
                 repository a remote on GitHub.",
                visible(&url)
            )
        })?;
        let tip = format!("refs/remotes/{remote}/{branch}");
        let base = text(git(&dir).args(["merge-base", "HEAD", &tip]))
            .await
            .with_context(|| {
                format!(
                    "None of this run's commits are on {remote}, so the cloud could not start \
                     from them. Push its branch first."
                )
            })?;
        let start = found
            .worktree
            .as_ref()
            .map_or_else(|| base.clone(), |worktree| worktree.start.clone());
        let start = match pack::has(&|| git(&dir), &start).await {
            true => start,
            false => base.clone(),
        };
        let packed = pack::pack(&|| git(&dir), &dir, &base, &branch, &start).await;
        let packed = packed.map_err(anyhow::Error::msg)?;
        let mut images = Vec::new();
        for id in runner_core::event::image_ids(&events) {
            if let Some(picture) = self.0.db.image(run, &id).await? {
                images.push(picture);
            }
        }
        let from = format!("{run}:{}", events.len());
        let mut all = events;
        all.push(Event::Moved {
            to: Place::Cloud,
            left: packed.left.clone(),
        });
        Ok(Leaving {
            from,
            repo,
            branch,
            title: found.title,
            model: found.model,
            effort: found.effort,
            subagent_names: found.subagent_names,
            events: all,
            images,
            pack: packed,
            running: found.commands,
        })
    }

    /// End `run` here, as the cloud has it now as `leaving` packed it. The
    /// commands it left running stop.
    pub async fn left(&self, run: &str, leaving: &Leaving) -> Result<()> {
        self.stays_local(run).await?;
        let events = self.all_events(run).await?;
        let Some(moved) = leaving.events.last() else {
            bail!("the move has no events");
        };
        if events.last() == Some(moved) && events.len() == leaving.events.len() {
            return Ok(());
        }
        ensure!(
            events.len() + 1 == leaving.events.len(),
            "The run went on here while it moved. Delete the one in the cloud, or move this one \
             again."
        );
        let marked = self
            .0
            .db
            .mark(run, std::slice::from_ref(moved), Status::Moved)
            .await?;
        ensure!(marked, AT_WORK);
        self.0.changed(run);
        self.cancel_run(run).await
    }

    /// The folder on this Mac with a clone of `repo` that a run here worked
    /// on last, if there is one.
    pub async fn clone_of(&self, repo: &str) -> Option<PathBuf> {
        let wanted = https_of(repo)?;
        let runs = self.0.db.runs().await.ok()?;
        let mut seen = BTreeSet::new();
        for folder in runs.iter().filter_map(Run::folder) {
            if !seen.insert(folder) || !folder.is_dir() {
                continue;
            }
            let Ok(remotes) = text(git(folder).args(["remote", "-v"])).await else {
                continue;
            };
            let same = remotes.lines().any(|line| {
                let url = line.split_whitespace().nth(1).unwrap_or_default();
                // GitHub knows owners and repositories in any case.
                https_of(url).is_some_and(|url| url.eq_ignore_ascii_case(&wanted))
            });
            if same {
                return Some(folder.to_owned());
            }
        }
        None
    }

    /// Make a run here in a copy of `folder`, a clone of the repository of
    /// the run that arrives, from the files that came with it. Nothing is
    /// left behind if that fails.
    pub async fn arrive(&self, folder: &Path, arriving: Arriving) -> Result<Run> {
        ensure!(
            matches!(
                arriving.events.last(),
                Some(Event::Moved { to: Place::Mac, .. })
            ),
            "a run that arrives ends with its move"
        );
        let pack = arriving.pack.checked().map_err(anyhow::Error::msg)?;
        let repo = Repo::of(folder).await?;
        let in_repo = || git(&repo.root);
        if !pack::has(&in_repo, &pack.base).await {
            fetch(&repo.root).await;
        }
        ensure!(
            pack::has(&in_repo, &pack.base).await,
            "{} does not have the commit the run's files come after. Fetch {} there, then move \
             the run again.",
            folder.display(),
            visible(&pack.branch)
        );
        pack::take_in(&in_repo, pack)
            .await
            .map_err(anyhow::Error::msg)?;
        let (root, _making) = self.new_root(folder).await?;
        let made = self.make_from(&repo, folder, &root, pack).await;
        let made = match made {
            Ok((workspace, worktree)) => {
                let created = self
                    .0
                    .db
                    .create_arrived(&workspace, &arriving, Some(&worktree));
                created.await
            }
            Err(error) => Err(error),
        };
        match made {
            Ok(run) => {
                let _ = std::fs::remove_file(root.with_file_name(UNUSED));
                self.0.changed(&run.id);
                Ok(run)
            }
            Err(error) => {
                self.discard(&root).await?;
                Err(error)
            }
        }
    }

    /// A copy at `root` of the repository of `folder` with the files of
    /// `pack`, what was not committed still not. Returns the folder in it to
    /// work in as well.
    async fn make_from(
        &self,
        repo: &Repo,
        folder: &Path,
        root: &Path,
        pack: &Pack,
    ) -> Result<(String, Worktree)> {
        let failed = || "Git could not make a copy from the files that came".to_owned();
        let mut add = git(&repo.root);
        add.args(["worktree", "add", "--quiet", "--detach", "--no-checkout"]);
        output(add.arg(root).arg(&pack.head))
            .await
            .with_context(failed)?;
        let copy = Repo::of(root).await?;
        let files = format!("{}^{{tree}}", pack.files);
        // The copy's own index is in the folder's repository, shut to Git
        // that writes files: it is made apart, as for a copy of the folder.
        let scratch = Scratch::new()?;
        let _ = std::fs::remove_file(scratch.index());
        let mut write = scratch.lends(copy.files(&self.0.home)?)?;
        write.args(["read-tree", "--reset", "-u", &files]);
        output(&mut write).await.with_context(failed)?;
        let mut reset = scratch.lends(copy.files(&self.0.home)?)?;
        output(reset.args(["read-tree", "-i", "-m", "HEAD"]))
            .await
            .with_context(failed)?;
        std::fs::copy(scratch.index(), copy.own.join("index"))?;
        bring_ignored(&repo.root, root).await?;
        let head = text(git(root).args(["rev-parse", &format!("{}^{{tree}}", pack.head)])).await?;
        let tree = text(git(root).args(["rev-parse", &files])).await?;
        let start = match pack::has(&|| git(root), &pack.start).await {
            true => pack.start.clone(),
            false => pack.head.clone(),
        };
        let workspace = root.join(&repo.inside);
        let words = |path: &Path| {
            let words = path.to_str().context("the folder's name is not valid text");
            words.map(|path| path.trim_end_matches('/').to_owned())
        };
        let worktree = Worktree {
            folder: words(folder)?,
            root: words(root)?,
            from: pack.branch.clone(),
            start,
            changes: head != tree,
            empty: Vec::new(),
            branch: None,
        };
        Ok((words(&workspace)?, worktree))
    }
}

/// Whether `events` moved to the cloud already.
fn api_moved(events: &[Event]) -> bool {
    matches!(
        events.last(),
        Some(Event::Moved {
            to: Place::Cloud,
            ..
        })
    )
}

/// The remote and the branch on it that the files in `dir` are best moved
/// from: the branch the copy started from, else the remote's own.
async fn remote_branch(dir: &Path, worktree: Option<&Worktree>) -> Result<(String, String)> {
    let remotes = text(git(dir).arg("remote")).await.unwrap_or_default();
    let mut remotes: Vec<&str> = remotes.lines().filter(|line| !line.is_empty()).collect();
    ensure!(
        !remotes.is_empty(),
        "This repository has no remote, so the cloud cannot clone it. Push it to GitHub first."
    );
    remotes.sort_by_key(|remote| *remote != "origin");
    let current = text(git(dir).args(["symbolic-ref", "--quiet", "--short", "HEAD"]))
        .await
        .ok();
    let wanted = worktree.map(|worktree| worktree.from.clone()).or(current);
    let exists = async |name: &str| {
        let mut verify = git(dir);
        verify.args(["rev-parse", "--verify", "--quiet", name]);
        text(&mut verify).await.is_ok()
    };
    for remote in &remotes {
        if let Some(wanted) = &wanted {
            let branch = wanted.strip_prefix(&format!("{remote}/")).unwrap_or(wanted);
            if exists(&format!("refs/remotes/{remote}/{branch}")).await {
                return Ok(((*remote).to_owned(), branch.to_owned()));
            }
        }
    }
    for remote in &remotes {
        let head = format!("refs/remotes/{remote}/HEAD");
        let mut named = git(dir);
        named.args(["symbolic-ref", "--quiet", "--short", &head]);
        if let Ok(name) = text(&mut named).await
            && let Some(branch) = name.strip_prefix(&format!("{remote}/"))
        {
            return Ok(((*remote).to_owned(), branch.to_owned()));
        }
    }
    bail!(
        "No branch of this run is on {}, so the cloud could not start from it. Push it first.",
        remotes[0]
    )
}

/// Fetch from the remotes of the repository at `root`, as the user's own Git
/// does, giving up after a while.
async fn fetch(root: &Path) {
    let mut fetch: Command = git(root);
    fetch
        .args(["fetch", "--quiet", "--all", "--no-tags"])
        .env("GIT_TERMINAL_PROMPT", "0");
    let _ = tokio::time::timeout(FETCH_TIME, output(&mut fetch)).await;
}

#[cfg(test)]
mod tests {
    use super::https_of;

    #[test]
    fn a_repository_is_known_by_its_https_address() {
        for (url, https) in [
            (
                "https://github.com/Team/Repo.git",
                "https://github.com/Team/Repo",
            ),
            (
                "git@github.com:team/repo.git",
                "https://github.com/team/repo",
            ),
            (
                "ssh://git@GitHub.com/team/repo",
                "https://github.com/team/repo",
            ),
            (
                "https://token@github.com/team/repo/",
                "https://github.com/team/repo",
            ),
        ] {
            assert_eq!(https_of(url).as_deref(), Some(https), "{url}");
        }
        for url in ["/Users/me/repo", "file:///tmp/repo", "https://github.com"] {
            assert_eq!(https_of(url), None, "{url}");
        }
    }
}
