//! Committing a run's work and pushing it, each only when the user asks,
//! after being shown what goes where.
//!
//! A commit is the user's: it has their name as Git knows it, and their
//! hooks do not run, as a hook could start what the agent changed outside
//! the agent's limits. In their own folder it holds the run's changes alone:
//! a file that also had changes of theirs from before the run is left for
//! them to commit. All of a copy's work goes on a branch of its own.

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use runner_core::tools::visible;

use crate::Service;
use crate::changes::{keep, kept_by_git, names, whose};
use crate::git::{self, Repo, Scratch, git, output, text};

/// How long a push may take.
const PUSH_TIME: Duration = Duration::from_secs(120);

/// Where a run's work stands, for committing and pushing it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Shipping {
    /// Whether the run works in a copy of its own, whose work goes on a
    /// branch of its own.
    pub copy: bool,
    /// The branch it goes on: the one checked out in the folder, or the one
    /// a copy's work was last put on.
    pub branch: Option<String>,
    /// For a copy, a name for the branch to put its work on.
    pub branch_name: Option<String>,
    /// Who commits are by, as Git knows it, if it does.
    pub author: Option<String>,
    /// The files the run changed that are not committed as they are.
    pub changed: Vec<String>,
    /// Those of them left for the user to commit, as they also have changes
    /// of the user's, or another run's: from before the run, or made while
    /// it was idle.
    pub left: Vec<String>,
    /// Where pushing the branch sends it.
    pub remote: Option<Remote>,
    /// The branch the remote has when nobody says which, as last fetched.
    pub base: Option<String>,
    /// How many of its commits are not there yet, as last pushed or fetched.
    /// None if it never was.
    pub ahead: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remote {
    pub name: String,
    /// Its address, without any password in it.
    pub url: String,
    /// The branch there.
    pub branch: String,
}

impl Service {
    /// Where the work of `run` stands now.
    pub async fn shipping(&self, run: &str) -> Result<Shipping> {
        let (found, repo, snapshots, start) = self.started(run).await?;
        let scratch = Scratch::new()?;
        let now = self.files_now(&repo, &scratch).await?;
        let head = repo.commit("HEAD").await;
        let committed = head.as_ref().map(|head| format!("{head}^{{tree}}"));
        let uncommitted: HashSet<String> = match &committed {
            Some(committed) => names(&repo, &scratch, committed, &now)
                .await
                .into_iter()
                .collect(),
            None => HashSet::new(),
        };
        let (branch, changed, left) = match &found.worktree {
            Some(worktree) => {
                let mut changed: Vec<String> = uncommitted.into_iter().collect();
                changed.sort();
                let branch = worktree.branch.clone();
                let there = match &branch {
                    Some(branch) => repo.commit(&format!("refs/heads/{branch}")).await.is_some(),
                    None => false,
                };
                (branch.filter(|_| there), changed, Vec::new())
            }
            None => {
                // Only what the run changed itself.
                let idle = !self.at_work(run).await?;
                let (own, mut others) = whose(&repo, &scratch, &snapshots, &now, idle).await;
                let alongside = self.alongside(&found, &repo, &scratch, &snapshots, &now);
                others.extend(alongside.await);
                let since = names(&repo, &scratch, &start, &now).await;
                let changed: Vec<String> = since
                    .into_iter()
                    .filter(|file| own.contains(file) && uncommitted.contains(file))
                    .collect();
                let before: HashSet<String> = match &committed {
                    Some(committed) => names(&repo, &scratch, committed, &start)
                        .await
                        .into_iter()
                        .collect(),
                    None => HashSet::new(),
                };
                let theirs = |file: &&String| before.contains(*file) || others.contains(*file);
                let left = changed.iter().filter(theirs).cloned().collect();
                (repo.current().await, changed, left)
            }
        };
        let remote = match &branch {
            Some(branch) => remote(&repo, branch).await,
            None => None,
        };
        let ahead = match (&branch, &remote) {
            (Some(branch), Some(remote)) => {
                let there = format!("refs/remotes/{}/{}", remote.name, remote.branch);
                let mut count = git(&repo.root);
                count.args([
                    "rev-list",
                    "--count",
                    &format!("{there}..refs/heads/{branch}"),
                ]);
                match repo.commit(&there).await {
                    Some(_) => text(&mut count)
                        .await
                        .ok()
                        .and_then(|count| count.parse().ok()),
                    None => None,
                }
            }
            _ => None,
        };
        let base = match &remote {
            Some(remote) => {
                let mut base = git(&repo.root);
                let head = format!("refs/remotes/{}/HEAD", remote.name);
                base.args(["symbolic-ref", "--quiet", "--short", &head]);
                let base = text(&mut base).await.ok();
                let base = base.and_then(|base| Some(base.split_once('/')?.1.to_owned()));
                base.or_else(|| Some("main".into()))
            }
            None => None,
        };
        let copy = found.worktree.is_some();
        let branch_name = match copy {
            true => self.branch_name(&found.id).await.ok(),
            false => None,
        };
        Ok(Shipping {
            copy,
            branch,
            branch_name,
            base,
            author: author(&repo).await,
            changed,
            left,
            remote,
            ahead,
        })
    }

    /// Commit the work of `run` with `message`, as the user. A copy's goes on
    /// the branch `branch`, or one named after the run. Returns the commit.
    pub async fn commit(&self, run: &str, message: &str, branch: Option<&str>) -> Result<String> {
        let message = message.trim();
        ensure!(!message.is_empty(), "Write what the commit is for.");
        self.not_at_work(run).await?;
        let found = self.0.db.run(run).await?.context("there is no such run")?;
        let repo = kept_by_git(Path::new(&found.workspace)).await?;
        ensure!(
            author(&repo).await.is_some(),
            "Git does not know your name and email, which your commit needs. Set them with git \
             config --global user.name and user.email."
        );
        if found.worktree.is_none() {
            return self.commit_here(run, &repo, message).await;
        }
        let name = match branch {
            Some(branch) => branch.trim().to_owned(),
            None => self.branch_name(run).await?,
        };
        self.put_on_branch_with(run, &name, Some(message)).await?;
        let commit = repo.commit(&format!("refs/heads/{name}")).await;
        commit.context("the branch is not there")
    }

    /// Commit the run's changes in the user's own folder, on what is checked
    /// out there, leaving the rest of their index as it is.
    async fn commit_here(&self, run: &str, repo: &Repo, message: &str) -> Result<String> {
        let head = repo.commit("HEAD").await;
        let head = head
            .context("Nothing is committed in this folder yet. Make its first commit yourself.")?;
        let shipping = self.shipping(run).await?;
        let files: Vec<&String> = shipping
            .changed
            .iter()
            .filter(|file| !shipping.left.contains(file))
            .collect();
        ensure!(
            !files.is_empty(),
            "Nothing of the run's is left to commit.{}",
            match shipping.left.is_empty() {
                true => "",
                false =>
                    " The rest has changes of yours from before the run, so it is yours to commit.",
            }
        );
        // The files as they are now, in the repository's history.
        let scratch = Scratch::new()?;
        let now = self.files_now(repo, &scratch).await?;
        keep(repo, &scratch, &now).await?;
        let entries = entries(repo, &now, &files).await?;
        let index = scratch.index();
        let _ = std::fs::remove_file(&index);
        let with = |index: &Path| {
            let mut git = git(&repo.root);
            git.env("GIT_INDEX_FILE", index);
            git
        };
        output(with(&index).args(["read-tree", &head])).await?;
        git::finish(
            with(&index).args(["update-index", "-z", "--index-info"]),
            &entries,
            |_| {},
        )
        .await?;
        let tree = text(with(&index).arg("write-tree")).await?;
        let mut commit = git(&repo.root);
        commit.args(["commit-tree", "-p", &head, "-m", message, &tree]);
        let commit = text(&mut commit).await?;

        // Their index has these as committed, and the rest as it was.
        let theirs = repo.own.join("index");
        let copy = index.with_file_name("theirs");
        if theirs.exists() {
            std::fs::copy(&theirs, &copy)?;
        }
        git::finish(
            with(&copy).args(["update-index", "-z", "--index-info"]),
            &entries,
            |_| {},
        )
        .await?;
        let held = theirs.with_extension("lock");
        // As any Git does that changes it.
        std::fs::File::create_new(&held)
            .context("Git is at work in your folder. Try again in a moment.")?;
        let moved = async {
            let mut to = git(&repo.root);
            to.args(["update-ref", "-m", "grateful: commit"]);
            match repo.current().await {
                Some(branch) => to.arg(format!("refs/heads/{branch}")),
                None => to.args(["--no-deref", "HEAD"]),
            };
            // Only from where it was.
            output(to.args([&commit, &head])).await?;
            std::fs::copy(&copy, &held)?;
            std::fs::rename(&held, &theirs)?;
            anyhow::Ok(())
        };
        let moved = moved.await;
        if moved.is_err() {
            let _ = std::fs::remove_file(&held);
        }
        moved?;
        self.0.changed(run);
        Ok(commit)
    }

    /// Push the branch the work of `run` is on to its remote, with the user's
    /// own Git settings and sign-ins, as if they did. Returns where it went.
    pub async fn push(&self, run: &str) -> Result<Remote> {
        let shipping = self.shipping(run).await?;
        let branch = shipping
            .branch
            .context("Commit the work first: it is on no branch yet.")?;
        let remote = shipping
            .remote
            .context("The repository has no remote to push to.")?;
        let found = self.0.db.run(run).await?.context("there is no such run")?;
        let repo = kept_by_git(Path::new(&found.workspace)).await?;
        ensure!(
            !remote.name.starts_with('-'),
            "That is not a remote's name."
        );
        let mut push = git(&repo.root);
        // To wherever the user's remote is, but never through a command.
        push.env("GIT_ALLOW_PROTOCOL", "file:git:http:https:ssh")
            .env_remove("GIT_ASKPASS")
            .args(["push", "--quiet", &remote.name])
            .arg(format!("refs/heads/{branch}:refs/heads/{}", remote.branch));
        let pushed = tokio::time::timeout(PUSH_TIME, output(&mut push)).await;
        let pushed = pushed.context("Pushing took too long, so it was given up.")?;
        if let Err(error) = pushed {
            anyhow::bail!("Git could not push: {}", hidden(&format!("{error:#}")));
        }
        self.0.changed(run);
        Ok(remote)
    }
}

/// Who Git takes the user to be, without the time.
async fn author(repo: &Repo) -> Option<String> {
    let said = text(git(&repo.root).args(["var", "GIT_AUTHOR_IDENT"]))
        .await
        .ok()?;
    let mut parts = said.rsplitn(3, ' ');
    let (_zone, _time) = (parts.next()?, parts.next()?);
    parts.next().map(str::to_owned)
}

/// Where pushing `branch` sends it.
async fn remote(repo: &Repo, branch: &str) -> Option<Remote> {
    let setting = |name: String| {
        let mut asked = git(&repo.root);
        asked.args(["config", "--get", &name]);
        async move { text(&mut asked).await.ok() }
    };
    let name = setting(format!("branch.{branch}.remote")).await;
    let name = name
        .filter(|name| name != ".")
        .unwrap_or_else(|| "origin".into());
    let there = setting(format!("branch.{branch}.merge")).await;
    let there = there.and_then(|there| there.strip_prefix("refs/heads/").map(str::to_owned));
    let mut url = git(&repo.root);
    url.args(["remote", "get-url", &name]);
    let url = text(&mut url).await.ok()?;
    Some(Remote {
        name,
        url: hidden(&url),
        branch: there.unwrap_or_else(|| branch.to_owned()),
    })
}

/// `text` without the names and passwords in the addresses in it.
fn hidden(text: &str) -> String {
    let mut shown = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (before, after) = rest.split_at(at + 3);
        shown.push_str(before);
        let end = after.find(['/', ' ', '\'', '"']).unwrap_or(after.len());
        rest = match after[..end].rfind('@') {
            Some(sign) => &after[sign + 1..],
            None => after,
        };
    }
    shown.push_str(rest);
    visible(&shown)
}

/// The entries `files` have in `tree`, for `update-index --index-info`, and
/// those it does not have taken out.
async fn entries(repo: &Repo, tree: &str, files: &[&String]) -> Result<Vec<u8>> {
    let mut listed = git(&repo.root);
    listed.args(["ls-tree", "-r", "-z", tree]);
    let listed = output(&mut listed).await?;
    let wanted: HashSet<&str> = files.iter().map(|file| file.as_str()).collect();
    let mut entries = Vec::new();
    let mut found = HashSet::new();
    for entry in listed.split(|byte| *byte == 0) {
        let Some(tab) = entry.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        let path = String::from_utf8_lossy(&entry[tab + 1..]).into_owned();
        if wanted.contains(path.as_str()) {
            entries.extend_from_slice(entry);
            entries.push(0);
            found.insert(path);
        }
    }
    for gone in wanted.iter().filter(|file| !found.contains(**file)) {
        entries.extend_from_slice(format!("0 {}\t{gone}", "0".repeat(40)).as_bytes());
        entries.push(0);
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::hidden;

    #[test]
    fn an_address_is_shown_without_its_password() {
        assert_eq!(
            hidden("fatal: unable to access 'https://me:ghp_secret@github.com/a/b/': refused"),
            "fatal: unable to access 'https://github.com/a/b/': refused"
        );
        assert_eq!(hidden("git@github.com:a/b.git"), "git@github.com:a/b.git");
        assert_eq!(hidden("ssh://git@host:22/a"), "ssh://host:22/a");
        assert_eq!(hidden("/srv/git/web.git"), "/srv/git/web.git");
    }
}
