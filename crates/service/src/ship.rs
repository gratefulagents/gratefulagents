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
use runner_core::github::SITE;
use runner_core::tools::visible;

use crate::Service;
use crate::changes::{NOT_YET, keep, names, repo_of, whose};
use crate::git::{self, Repo, Scratch, git, output, text};
use crate::moving::https_of;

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
    /// The commit the branch is at, which pushing sends.
    pub head: Option<String>,
    /// Who commits are by, as Git knows it, if it does.
    pub author: Option<String>,
    /// Whether the user has Git sign their commits, which these are not.
    pub signs: bool,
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

/// Where a push goes, chosen as Git chooses it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remote {
    pub name: String,
    /// The addresses a push goes to, without any password in them.
    pub urls: Vec<String>,
    /// The branch there, which has the same name as the one here.
    pub branch: String,
    /// Whether it is the remote the branch follows. If not, as for a fork,
    /// a pull request would be opened in that one.
    pub follows: bool,
}

/// What the user is told when what they were shown is no longer so.
pub(crate) const CHANGED: &str = "This has changed since you looked. Look at it again.";

impl Shipping {
    /// Where the work is, in a line.
    pub fn told(&self) -> String {
        let Some(branch) = &self.branch else {
            return "On no branch yet".into();
        };
        let Some(remote) = &self.remote else {
            return format!("On {branch}");
        };
        let name = &remote.name;
        match self.ahead {
            Some(0) => format!("On {branch}, all pushed to {name}"),
            Some(1) => format!("On {branch}, 1 commit not pushed to {name}"),
            Some(many) => format!("On {branch}, {many} commits not pushed to {name}"),
            None => format!("On {branch}, not pushed to {name} yet"),
        }
    }

    /// Whether there is something to commit, which comes before the rest.
    pub fn can_commit(&self) -> bool {
        self.changed.len() > self.left.len()
    }

    pub fn can_push(&self) -> bool {
        let there = self.branch.is_some() && self.remote.is_some();
        there && self.ahead != Some(0) && !self.can_commit()
    }

    /// Whether a pull request can be made of the branch, on [`Self::github`].
    pub fn can_pull(&self) -> bool {
        // Not from a fork, where it would be opened in the fork.
        let follows = self.remote.as_ref().is_some_and(|remote| remote.follows);
        follows
            && self.ahead == Some(0)
            && self.branch != self.base
            && !self.can_commit()
            && self.github().is_some()
    }

    /// The repository on GitHub the work is pushed to, such as `acme/web`.
    pub fn github(&self) -> Option<String> {
        let url = https_of(self.remote.as_ref()?.urls.first()?)?;
        let name = url.strip_prefix(SITE)?.strip_prefix('/')?;
        Some(name.to_owned())
    }

    /// What the user is told before committing.
    pub fn what_commits(&self) -> String {
        let who = match &self.author {
            Some(author) => format!("as {author}"),
            None => "as you, once Git knows your name and email".into(),
        };
        let mut words = match self.copy {
            true => format!(
                "Commits all of the copy’s work to the branch below, {who}. Your own folder \
                 stays as it is."
            ),
            false => {
                let files = match committed(self).len() {
                    1 => "1 file".to_owned(),
                    many => format!("{many} files"),
                };
                let branch = self.branch.as_deref().unwrap_or("what is checked out");
                format!("Commits {files} the run changed to {branch} in your folder, {who}.")
            }
        };
        if !self.left.is_empty() {
            words.push_str(&format!(
                " {} also had changes that are not the run's alone, yours or another run's, so \
                 they are left for you to commit.",
                self.left.join(", ")
            ));
        }
        words.push_str(
            " Your Git hooks do not run, as they could start what the agent changed outside its \
             limits.",
        );
        if self.signs {
            words.push_str(" You have Git sign your commits, but this one is not signed.");
        }
        words
    }

    /// What the user is told before pushing, if there is something to push.
    pub fn what_pushes(&self) -> Option<String> {
        let (branch, remote) = (self.branch.as_ref()?, self.remote.as_ref()?);
        let commits = match self.ahead {
            Some(1) => "1 commit on ".to_owned(),
            Some(many) => format!("{many} commits on "),
            None => String::new(),
        };
        let at = match &remote.urls[..] {
            [one] => format!("at {one}"),
            all => format!("at each of {}", all.join(", ")),
        };
        let head = self.head.as_deref().unwrap_or_default();
        let head = &head[..head.len().min(8)];
        Some(format!(
            "Sends {commits}{branch}, as at commit {head}, to the branch {} on {}, {at}. It uses \
             your own Git sign-in, but your Git hooks do not run, so a pre-push hook does not \
             either.",
            remote.branch, remote.name
        ))
    }
}

impl Service {
    /// Where the work of `run` stands now.
    pub async fn shipping(&self, run: &str) -> Result<Shipping> {
        let (found, repo, snapshots, start) = self.started(run).await?.context(NOT_YET)?;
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
        let head = match &branch {
            Some(branch) => repo.commit(&format!("refs/heads/{branch}")).await,
            None => None,
        };
        let mut signs = git(&repo.root);
        signs.args(["config", "--bool", "--get", "commit.gpgsign"]);
        let signs = text(&mut signs).await.is_ok_and(|signs| signs == "true");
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
            head,
            signs,
            base,
            author: author(&repo).await,
            changed,
            left,
            remote,
            ahead,
        })
    }

    /// Commit the work of `run` with `message`, as the user: `files`, as the
    /// user was shown them. A copy's goes on the branch `branch`, or one named
    /// after the run. Returns the commit.
    pub async fn commit(
        &self,
        run: &str,
        message: &str,
        branch: Option<&str>,
        files: &[String],
    ) -> Result<String> {
        let message = message.trim();
        ensure!(!message.is_empty(), "Write what the commit is for.");
        self.not_at_work(run).await?;
        let found = self.0.db.run(run).await?.context("there is no such run")?;
        let repo = repo_of(&found).await?;
        self.alone(run, &repo.root).await?;
        ensure!(
            author(&repo).await.is_some(),
            "Git does not know your name and email, which your commit needs. Set them with git \
             config --global user.name and user.email."
        );
        let shipping = self.shipping(run).await?;
        let mut now: Vec<&String> = committed(&shipping);
        let mut shown: Vec<&String> = files.iter().collect();
        now.sort();
        shown.sort();
        ensure!(now == shown, CHANGED);
        if found.worktree.is_none() {
            return self.commit_here(run, &repo, message, &shipping).await;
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
    async fn commit_here(
        &self,
        run: &str,
        repo: &Repo,
        message: &str,
        shipping: &Shipping,
    ) -> Result<String> {
        let head = repo.commit("HEAD").await;
        let head = head
            .context("Nothing is committed in this folder yet. Make its first commit yourself.")?;
        let files = committed(shipping);
        ensure!(
            !files.is_empty(),
            "Nothing of the run's is left to commit.{}",
            match shipping.left.is_empty() {
                true => "",
                false =>
                    " The rest also has changes of yours, or another run's, so it is yours to commit.",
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
        let info = ["update-index", "-z", "--index-info"];
        git::finish(with(&index).args(info), &entries, |_| {}).await?;
        let tree = text(with(&index).arg("write-tree")).await?;
        let mut commit = git(&repo.root);
        commit.args(["commit-tree", "-p", &head, "-m", message, &tree]);
        let commit = text(&mut commit).await?;

        // Their index has these as committed, and the rest as it was: taken
        // once nothing else can change it, as any Git does.
        let theirs = repo.own.join("index");
        let held = theirs.with_extension("lock");
        std::fs::File::create_new(&held)
            .context("Git is at work in your folder. Try again in a moment.")?;
        let moved = async {
            let copy = index.with_file_name("theirs");
            if theirs.exists() {
                std::fs::copy(&theirs, &copy)?;
            }
            git::finish(with(&copy).args(info), &entries, |_| {}).await?;
            let mut to = git(&repo.root);
            to.args(["update-ref", "-m", "gratefulagents: commit"]);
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

    /// Push the commit the user was `shown` to the branch of the same name on
    /// the remote they were shown, with their own Git settings and sign-ins,
    /// but none of their hooks. Nothing is pushed if any of that is not so any
    /// more. Returns where it went.
    pub async fn push(&self, run: &str, shown: &Shipping) -> Result<Remote> {
        self.not_at_work(run).await?;
        let found = self.0.db.run(run).await?.context("there is no such run")?;
        let repo = repo_of(&found).await?;
        self.alone(run, &repo.root).await?;
        let now = self.shipping(run).await?;
        let (Some(branch), Some(remote), Some(head)) = (&now.branch, &now.remote, &now.head) else {
            anyhow::bail!("Commit the work first: it is on no branch with a remote yet.");
        };
        let same =
            (&shown.branch, &shown.remote, &shown.head) == (&now.branch, &now.remote, &now.head);
        ensure!(same, CHANGED);
        ensure!(
            !with_large_files(&repo, head, &remote.name).await?,
            "This would push files Git LFS keeps, whose contents this push would not send. Push \
             it yourself: git push {} {branch}",
            remote.name
        );
        let mut push = git(&repo.root);
        // To wherever the user's remote is, but never through a command.
        push.env("GIT_ALLOW_PROTOCOL", "file:git:http:https:ssh")
            .env_remove("GIT_ASKPASS")
            .args(["push", "--quiet", &remote.name])
            .arg(format!("{head}:refs/heads/{branch}"));
        let pushed = tokio::time::timeout(PUSH_TIME, output(&mut push)).await;
        let pushed = pushed.context("Pushing took too long, so it was given up.")?;
        if let Err(error) = pushed {
            anyhow::bail!("Git could not push: {}", hidden(&format!("{error:#}")));
        }
        self.0.changed(run);
        Ok(remote.clone())
    }
}

/// The files a commit of `shipping` holds: all a copy changed, or those of
/// the user's folder that are the run's alone.
pub fn committed(shipping: &Shipping) -> Vec<&String> {
    let left = |file: &&String| shipping.left.contains(*file);
    shipping.changed.iter().filter(|file| !left(file)).collect()
}

/// Whether what pushing `head` to `remote` sends has files Git LFS keeps:
/// pointers to contents that only its own hook would send.
async fn with_large_files(repo: &Repo, head: &str, remote: &str) -> Result<bool> {
    // Only a repository that says so has any.
    let mut said = git(&repo.root);
    said.args([
        "grep",
        "-q",
        "filter=lfs",
        head,
        "--",
        ":(glob)**/.gitattributes",
    ]);
    if output(&mut said).await.is_err() {
        return Ok(false);
    }
    let mut sent = git(&repo.root);
    sent.args([
        "rev-list",
        "--objects",
        "--filter=object:type=blob",
        head,
        "--not",
    ])
    .arg(format!("--remotes={remote}"));
    let sent = output(&mut sent).await?;
    let ids: Vec<u8> = sent
        .split(|byte| *byte == b'\n')
        .filter_map(|line| line.split(|byte| *byte == b' ').next())
        .filter(|id| !id.is_empty())
        .flat_map(|id| [id, b"\n"].concat())
        .collect();
    // A pointer is a few lines; contents are not read.
    let mut sizes = git(&repo.root);
    sizes.args([
        "cat-file",
        "--batch-check=%(objectname) %(objecttype) %(objectsize)",
    ]);
    let sizes = git::finish(&mut sizes, &ids, |_| {}).await?;
    let sizes = String::from_utf8_lossy(&sizes);
    let small = sizes.lines().filter_map(|line| {
        let mut parts = line.split(' ');
        let (id, kind, size) = (parts.next()?, parts.next()?, parts.next()?);
        let small = kind == "blob" && size.parse::<usize>().is_ok_and(|size| size < 1024);
        small.then(|| format!("{id}\n"))
    });
    let blobs: String = small.collect();
    let mut read = git(&repo.root);
    read.args(["cat-file", "--batch"]);
    let read = git::finish(&mut read, blobs.as_bytes(), |_| {}).await?;
    // Each is a line saying what it is, its bytes, and an end of line.
    let mut rest = &read[..];
    while let Some(end) = rest.iter().position(|byte| *byte == b'\n') {
        let said = String::from_utf8_lossy(&rest[..end]).into_owned();
        let size: usize = said
            .rsplit(' ')
            .next()
            .and_then(|size| size.parse().ok())
            .unwrap_or(0);
        let body = rest.get(end + 1..end + 1 + size).unwrap_or_default();
        if body.starts_with(b"version https://git-lfs.github.com/spec/") {
            return Ok(true);
        }
        rest = rest.get(end + 2 + size..).unwrap_or_default();
    }
    Ok(false)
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

/// Where pushing `branch` sends it: to the branch of the same name on the
/// remote Git pushes it to.
async fn remote(repo: &Repo, branch: &str) -> Option<Remote> {
    let setting = |name: String| {
        let mut asked = git(&repo.root);
        asked.args(["config", "--get", &name]);
        async move { text(&mut asked).await.ok().filter(|value| value != ".") }
    };
    let follows = setting(format!("branch.{branch}.remote")).await;
    let follows = follows.unwrap_or_else(|| "origin".into());
    let pushes = match setting(format!("branch.{branch}.pushRemote")).await {
        Some(name) => Some(name),
        None => setting("remote.pushDefault".into()).await,
    };
    let name = pushes.unwrap_or_else(|| follows.clone());
    let mut urls = git(&repo.root);
    urls.args(["remote", "get-url", "--push", "--all", &name]);
    let urls = text(&mut urls).await.ok()?;
    let urls: Vec<String> = urls.lines().map(hidden).collect();
    (!urls.is_empty() && !name.starts_with('-')).then(|| Remote {
        follows: name == follows,
        name,
        urls,
        branch: branch.to_owned(),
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
    use super::{Remote, Shipping, hidden};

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

    #[test]
    fn what_goes_where_is_said_before_committing() {
        let mut shipping = Shipping {
            branch: Some("feature".into()),
            author: Some("Ada <ada@example.com>".into()),
            changed: vec!["README.md".into(), "a.rs".into(), "b.rs".into()],
            left: vec!["README.md".into()],
            ..Shipping::default()
        };
        let words = shipping.what_commits();
        assert!(
            words.starts_with("Commits 2 files the run changed to feature"),
            "{words}"
        );
        assert!(words.contains("as Ada <ada@example.com>"), "{words}");
        assert!(
            words.contains("README.md also had changes that are not the run's alone"),
            "{words}"
        );
        assert!(words.contains("hooks do not run"), "{words}");
        shipping.copy = true;
        shipping.left.clear();
        assert!(
            shipping
                .what_commits()
                .contains("all of the copy’s work to the branch below")
        );
        shipping.signs = true;
        assert!(shipping.what_commits().contains("this one is not signed"));
    }

    #[test]
    fn what_goes_where_is_said_before_pushing() {
        let mut shipping = Shipping {
            branch: Some("feature".into()),
            head: Some("0123456789abcdef".into()),
            base: Some("main".into()),
            ahead: Some(1),
            ..Shipping::default()
        };
        assert_eq!(
            (shipping.told(), shipping.can_push()),
            ("On feature".into(), false)
        );
        assert_eq!(shipping.what_pushes(), None);
        shipping.remote = Some(Remote {
            name: "origin".into(),
            urls: vec!["git@github.com:acme/web.git".into()],
            branch: "feature".into(),
            follows: true,
        });
        assert!(shipping.can_push() && !shipping.can_pull());
        assert_eq!(shipping.told(), "On feature, 1 commit not pushed to origin");
        assert_eq!(shipping.github().as_deref(), Some("acme/web"));
        let words = shipping.what_pushes().unwrap();
        assert!(words.starts_with("Sends 1 commit on feature, as at commit 01234567, to the branch feature on origin, at git@github.com:acme/web.git"), "{words}");
        assert!(words.contains("pre-push hook does not"), "{words}");

        // What is not committed yet comes first.
        shipping.changed = vec!["a.rs".into()];
        assert!(shipping.can_commit() && !shipping.can_push());
        shipping.changed.clear();
        shipping.ahead = Some(0);
        assert!(shipping.can_pull() && !shipping.can_push());
        assert_eq!(shipping.told(), "On feature, all pushed to origin");
        shipping.base = Some("feature".into());
        assert!(
            !shipping.can_pull(),
            "it would be from the branch to itself"
        );

        let urls = &mut shipping.remote.as_mut().unwrap().urls;
        urls.push("https://gitlab.com/acme/web".into());
        let words = shipping.what_pushes().unwrap();
        assert!(
            words.contains("at each of git@github.com:acme/web.git, https://gitlab.com/acme/web")
        );
        shipping.remote.as_mut().unwrap().urls.remove(0);
        assert_eq!(shipping.github(), None);
    }
}
