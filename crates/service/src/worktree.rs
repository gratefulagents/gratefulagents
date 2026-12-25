//! A run's own copy of the user's folder, so that several runs on one
//! repository, and the user, do not write over each other's work.
//!
//! It is a Git worktree: files of its own, and the history of the user's
//! repository, where a commit made in it is at once. It is on no branch. Git
//! lets only one folder have a branch checked out, so one that a copy had
//! could not be opened in the user's own folder.
//!
//! The copies are outside our data, which is shut to commands, and outside
//! the repository, where its tools would take them for a part of it, and
//! where a run in the folder itself could change them.
//!
//! A copy goes when its run is deleted and never by itself.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use runner_core::picture::Message;
use runner_core::sandbox::real;
use runner_core::tools::visible;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::git::{self, Repo, Scratch, git, list, output, text};
use crate::{Run, Service, create_private, plain};

/// How long Git has to say something about a repository.
const ASK_TIME: Duration = Duration::from_secs(5);
/// How long it has to find out what is not saved in a copy.
const LOOK_TIME: Duration = Duration::from_secs(60);
/// The project's own list of what to bring, as Codex and Claude Code read it.
const INCLUDE: &str = ".worktreeinclude";
/// In the folder of a copy that no run has, or not yet.
pub(crate) const UNUSED: &str = "unused";

/// The separate copy of the user's folder that a run works in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Worktree {
    /// The folder it is a copy of, as the user chose it.
    pub folder: String,
    /// The top of the copy, which is more than that if the folder is only a
    /// part of its repository.
    pub root: String,
    /// The branch, or else the commit, that it started from.
    pub from: String,
    /// The commit that is.
    pub start: String,
    /// Whether it started with what was not committed in the folder.
    pub changes: bool,
    /// The repositories inside, such as submodules, which are empty in it.
    pub empty: Vec<String>,
    /// The branch its work was last put on.
    pub branch: Option<String>,
}

/// What a copy starts from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Start {
    /// The folder as it is now, with what is not committed.
    Folder,
    /// The last commit on a branch.
    Branch(String),
}

pub(crate) enum Source {
    Desktop(Start),
    /// A local branch or HEAD, without even the project's ignored files.
    Committed(String),
}

/// Check the selection again when copying: the folder may have changed since
/// it was chosen, or Git may now find a repository above it.
pub(crate) async fn head_at_root(folder: &Path, repo: &Repo) -> Result<String> {
    ensure!(
        folder.is_absolute()
            && folder.canonicalize()?.as_os_str() == folder.as_os_str()
            && repo.root.as_os_str() == folder.as_os_str()
            && repo.inside.as_os_str().is_empty(),
        "Choose the top folder of a Git repository."
    );
    repo.commit("HEAD")
        .await
        .context("The repository has no commit.")
}

/// What there is to start a copy of a folder from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Starts {
    /// The branch the folder is on, if it is on one.
    pub current: Option<String>,
    /// How many files in it are not committed as they are. None if that
    /// takes too long to tell.
    pub changed: Option<usize>,
    /// The branches, the last one committed to first. One that is only on a
    /// remote has its name in front.
    pub branches: Vec<String>,
    /// Whether the project lists the ignored files a copy needs.
    pub lists_files: bool,
    /// Whether it has submodules, which are empty in a copy.
    pub submodules: bool,
}

/// What is in the folder made for a run and nowhere else.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Unsaved {
    /// In a copy, the files that are not committed as they are, nor the same
    /// in the user's folder.
    pub files: Vec<String>,
    /// How many commits are on no branch.
    pub commits: usize,
    /// What Git ignores, such as builds: whole folders, and files that are
    /// not the same in the user's folder.
    pub ignored: Vec<String>,
}

impl Unsaved {
    /// Whether there is no work to lose, beyond what Git ignores.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.commits == 0
    }
}

/// Where [`Service::put_on_branch`] put the work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kept {
    pub branch: String,
    /// The repositories inside the copy with changes that are not on it.
    pub left: Vec<String>,
}

impl Worktree {
    /// What the agent has to know of being in it.
    pub(crate) fn about(&self) -> String {
        let Self { folder, from, .. } = self;
        let changes = match self.changes {
            true => ", with what the user had not committed there",
            false => "",
        };
        let mut about = format!(
            "The workspace is a separate copy of the user's folder {folder}: a Git worktree made \
             for this run from {from}{changes}. Work only in the copy. The user, or another run, \
             may be at work in {folder}, where nothing you do here shows. Most files Git ignores, \
             such as installed packages and builds, were not copied, so install or build what you \
             need. No branch is checked out here. When you are to commit, commit as it is and then \
             name the result with `git branch <name>`. Do not switch to a branch: only one folder \
             can have it checked out, and the user will want it in theirs."
        );
        if !self.empty.is_empty() {
            about.push_str(&format!(
                " These repositories inside it are empty in the copy: {}.",
                self.empty.join(", ")
            ));
        }
        visible(&about)
    }

    fn root(&self) -> &Path {
        Path::new(&self.root)
    }
}

/// Where the copies for the runs in `home` are. Not beside the usual home: in
/// "Application Support" many builds fail, because of the space.
pub(crate) fn copies_in(home: &Path) -> PathBuf {
    let usual = dirs::config_dir().map(|dir| dir.join(crate::HOME));
    if usual.as_deref() == Some(home)
        && let Some(user) = dirs::home_dir()
    {
        return user.join(".grateful").join("worktrees");
    }
    let mut name = home
        .file_name()
        .unwrap_or(OsStr::new(crate::HOME))
        .to_owned();
    name.push("-worktrees");
    home.with_file_name(name)
}

impl Service {
    /// What a copy of `folder` could start from. None if it can have none,
    /// because it is not in a Git repository or nothing is committed yet.
    pub async fn starts(&self, folder: &Path) -> Option<Starts> {
        let repo = Repo::of(folder).await.ok()?;
        repo.commit("HEAD").await?;
        let mut branches = git(&repo.root);
        branches.args([
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname) %(symref)",
            "refs/heads",
            "refs/remotes",
        ]);
        let mut changed = repo.files(&self.0.home).ok()?;
        changed.args("status --porcelain -z --no-renames --ignore-submodules=dirty".split(' '));
        let (current, branches, changed) = tokio::join!(
            soon(repo.current()),
            soon(text(&mut branches)),
            soon(list(&mut changed)),
        );
        let current = current.flatten();
        let branches = branches.and_then(Result::ok).unwrap_or_default();
        Some(Starts {
            branches: read_branches(&branches, current.as_deref()),
            current,
            changed: changed.and_then(Result::ok).map(|files| files.len()),
            lists_files: repo.root.join(INCLUDE).exists(),
            submodules: repo.root.join(".gitmodules").exists(),
        })
    }

    /// Start a run in a copy of `folder` of its own, telling how many
    /// hundredths of the files are there. Nothing is left behind if that
    /// fails, or if this is dropped before the run starts.
    pub async fn create_run_in_copy(
        &self,
        folder: &Path,
        start: &Start,
        model: &str,
        prompt: impl Into<Message>,
        told: impl Fn(u8) + Send + Sync + 'static,
    ) -> Result<Run> {
        let prompt = crate::checked(Some(folder), prompt.into())?;
        let effort = self.effort_for(model);
        let model = model.to_owned();
        self.run_in_copy(
            folder,
            Source::Desktop(start.clone()),
            told,
            move |service, workspace, worktree| async move {
                service
                    .0
                    .db
                    .create_run(
                        &workspace,
                        &model,
                        effort.as_deref(),
                        &prompt,
                        Some(&worktree),
                    )
                    .await
            },
        )
        .await
    }

    /// Make the copy before opening the transaction, and keep it only once
    /// `create` has committed the run and anything that goes with it.
    pub(crate) async fn run_in_copy<F>(
        &self,
        folder: &Path,
        source: Source,
        told: impl Fn(u8) + Send + Sync + 'static,
        create: impl FnOnce(Service, String, Worktree) -> F + Send + 'static,
    ) -> Result<Run>
    where
        F: Future<Output = Result<Run>> + Send + 'static,
    {
        let given_up = self.0.closing.child_token();
        let _given_up = given_up.clone().drop_guard();
        let (service, folder) = (self.clone(), folder.to_owned());
        // Goes on by itself if this is dropped, to clear up.
        let work = async move {
            let (root, _making) = service.new_root(&folder).await?;
            let made = tokio::select! {
                made = service.make(&folder, &source, &root, told) => made,
                () = given_up.cancelled() => Err(anyhow::anyhow!("the copy was not wanted any more")),
            };
            let run = match made {
                Ok(_) if given_up.is_cancelled() => {
                    Err(anyhow::anyhow!("the copy was not wanted any more"))
                }
                Ok((workspace, worktree)) => create(service.clone(), workspace, worktree).await,
                Err(error) => Err(error),
            };
            match run {
                Ok(run) => {
                    let _ = std::fs::remove_file(root.with_file_name(UNUSED));
                    service.launch(&run, CancellationToken::new());
                    Ok(run)
                }
                Err(error) => {
                    service.discard(&root).await?;
                    Err(error)
                }
            }
        };
        self.0.tasks.spawn(work).await?
    }

    /// A place for a copy of the repository `folder` is in. It keeps that
    /// one's name, which tools show and some go by.
    pub(crate) async fn new_root(&self, folder: &Path) -> Result<(PathBuf, File)> {
        let repo = Repo::of(folder).await;
        let repo = repo.with_context(|| format!("{} cannot be copied", folder.display()))?;
        self.new_place(repo.root.file_name().unwrap_or(OsStr::new("repository")))
    }

    /// Where a folder for one run alone can be, called `name`. Clearing up
    /// leaves it alone while the file returned is open.
    pub(crate) fn new_place(&self, name: &OsStr) -> Result<(PathBuf, File)> {
        create_private(&self.0.copies)?;
        let random = Uuid::now_v7().simple().to_string();
        let own = self.0.copies.canonicalize()?.join(&random[26..]);
        std::fs::create_dir(&own).with_context(|| format!("could not create {}", own.display()))?;
        let making = File::create(own.join(UNUSED))?;
        making.lock()?;
        Ok((own.join(name), making))
    }

    /// Make the copy at `root`. Returns the folder in it to work in as well.
    async fn make(
        &self,
        folder: &Path,
        source: &Source,
        root: &Path,
        told: impl Fn(u8),
    ) -> Result<(String, Worktree)> {
        let home = &self.0.home;
        let repo = Repo::of(folder).await?;
        let (from, name) = match source {
            Source::Desktop(Start::Folder) => (repo.current().await, "HEAD".to_owned()),
            Source::Desktop(Start::Branch(branch)) => {
                let here = format!("refs/heads/{branch}");
                let name = match repo.commit(&here).await {
                    Some(_) => here,
                    None => format!("refs/remotes/{branch}"),
                };
                (Some(branch.clone()), name)
            }
            Source::Committed(branch) => {
                let head = head_at_root(folder, &repo).await?;
                let commit = if branch == "HEAD" {
                    head
                } else {
                    git::check_name(branch).await?;
                    find(&repo, branch)
                        .await?
                        .context("There is no such local branch.")?
                        .commit
                };
                (Some(branch.clone()), commit)
            }
        };
        let shown = visible(from.as_deref().unwrap_or(&name));
        let commit = repo.commit(&name).await;
        let commit =
            commit.with_context(|| format!("There is no commit on {shown} to start from."))?;
        let from = from.unwrap_or_else(|| commit[..8].to_owned());

        let scratch = Scratch::new()?;
        let snapshot = match source {
            Source::Desktop(Start::Folder) => {
                // What the user told Git not to show them is not theirs to miss.
                let hidden = git(&repo.root)
                    .args(["config", "status.showUntrackedFiles"])
                    .output()
                    .await?;
                let all = hidden.stdout.trim_ascii() != b"no";
                let snapshot = repo.snapshot(home, &scratch, all, Path::new("")).await;
                Some(snapshot.context("Git could not read the changes in the folder")?)
            }
            Source::Desktop(Start::Branch(_)) | Source::Committed(_) => None,
        };

        let failed = || format!("Git could not make a copy from {shown}");
        let mut add = git(&repo.root);
        add.args(["worktree", "add", "--quiet", "--detach", "--no-checkout"]);
        output(add.arg(root).arg(&commit))
            .await
            .with_context(failed)?;
        let copy = Repo::of(root).await?;
        let tree = match &snapshot {
            Some(snapshot) => &snapshot.tree,
            None => &commit,
        };
        // Of the folder until now, whose files are others.
        let _ = std::fs::remove_file(scratch.index());
        let mut write = scratch.lends(copy.files(home)?)?;
        write.args(["read-tree", "--reset", "-u", "-v", tree]);
        git::finish(&mut write, &[], told)
            .await
            .with_context(failed)?;
        let mut empty = copy.repositories(Some(&scratch.index())).await?;
        let mut changes = false;
        if let Some(snapshot) = snapshot {
            empty.extend(snapshot.left);
            empty.sort();
            empty.dedup();
            let mut committed = scratch.lends(git(root))?;
            let committed = text(committed.args(["rev-parse", "HEAD^{tree}"])).await?;
            changes = snapshot.tree != committed;
            // Not committed there, so not here either.
            let mut reset = scratch.lends(copy.files(home)?)?;
            output(reset.args(["read-tree", "-i", "-m", "HEAD"])).await?;
        }
        std::fs::copy(scratch.index(), copy.own.join("index"))?;

        let workspace = root.join(&repo.inside);
        ensure!(
            workspace.is_dir() && real(&workspace).is_some_and(|real| real.starts_with(root)),
            "{shown} has no folder {}.",
            repo.inside.display()
        );
        if matches!(source, Source::Desktop(_)) {
            bring_ignored(&repo.root, root).await?;
        }
        let words = |path: &Path| {
            let words = path.to_str().context("the folder's name is not valid text");
            words.map(|path| path.trim_end_matches('/').to_owned())
        };
        let worktree = Worktree {
            folder: words(folder)?,
            root: words(root)?,
            from,
            start: commit,
            changes,
            empty,
            branch: None,
        };
        Ok((words(&workspace)?, worktree))
    }

    /// What would be lost with the folder made for `run`. Nothing, if it works
    /// in the user's own or that is gone.
    pub async fn unsaved(&self, run: &str) -> Result<Unsaved> {
        match self.0.db.run(run).await? {
            Some(Run {
                worktree: Some(copy),
                ..
            }) => self.unsaved_in(&copy).await,
            Some(run) if run.plain => plain::files_in(Path::new(&run.workspace)),
            _ => Ok(Unsaved::default()),
        }
    }

    async fn unsaved_in(&self, worktree: &Worktree) -> Result<Unsaved> {
        let root = worktree.root();
        if !root.exists() {
            return Ok(Unsaved::default());
        }
        let look = async {
            let repo = Repo::of(root).await?;
            let mut unsaved = look(&repo, &self.0.home, "--branches --tags --remotes").await?;
            for inside in repo.repositories(None).await? {
                let folder = root.join(&inside);
                if !folder.join(".git").exists() {
                    continue;
                }
                // Its branches go with the copy, so only a remote keeps them.
                let own = look(&Repo::of(&folder).await?, &self.0.home, "--remotes").await?;
                if !own.is_empty() && !unsaved.files.contains(&inside) {
                    unsaved.files.push(inside);
                }
            }
            anyhow::Ok(unsaved)
        };
        let unsaved = tokio::time::timeout(LOOK_TIME, look).await;
        let mut unsaved = unsaved.context("looking through the copy took too long")??;
        let theirs = Repo::of(Path::new(&worktree.folder)).await;
        if let Ok(theirs) = theirs {
            // Such as what came from there and was left as it is.
            let there =
                |name: &String| same(&root.join(name), &theirs.root.join(name)).unwrap_or(false);
            unsaved.files.retain(|name| !there(name));
            unsaved.ignored.retain(|name| !there(name));
        }
        Ok(unsaved)
    }

    /// A name for the branch to put the work of `run` on: the one it is on
    /// already if that can go on, or else a new one.
    pub async fn branch_name(&self, run: &str) -> Result<String> {
        let (run, worktree) = self.in_copy(run).await?;
        let repo = Repo::of(worktree.root()).await?;
        let mut own = repo.current().await.into_iter().chain(worktree.branch);
        if let Some(branch) = own.next()
            && let Some(Branch { commit, open }) = find(&repo, &branch).await?
            && open.is_none_or(|open| open == repo.root)
            && comes_after(&repo, &commit, "HEAD").await
        {
            return Ok(branch);
        }
        let name = named_after(&run.title);
        for number in 2.. {
            let name = match number {
                2 => name.clone(),
                _ => format!("{name}-{}", number - 1),
            };
            if find(&repo, &name).await?.is_none() {
                return Ok(name);
            }
        }
        unreachable!("some number is free")
    }

    /// Put all the work in the copy `run` works in on the branch `name`,
    /// committing what is not committed. The branch is made, or goes on if
    /// all of it is in this work. The user's own folder stays as it is, and
    /// the copy stays too, on no branch, so the user can check this one out.
    pub async fn put_on_branch(&self, run: &str, name: &str) -> Result<Kept> {
        self.put_on_branch_with(run, name, None).await
    }

    /// As [`Service::put_on_branch`], with `message` for the commit, if one
    /// is made, in place of the run's title.
    pub(crate) async fn put_on_branch_with(
        &self,
        run: &str,
        name: &str,
        message: Option<&str>,
    ) -> Result<Kept> {
        let name = name.trim();
        git::check_name(name).await?;
        ensure!(
            self.idle(run).await?,
            "The run is still at work. Wait until it is done, or stop it first."
        );
        let (run, mut worktree) = self.in_copy(run).await?;
        let repo = Repo::of(worktree.root()).await?;
        let head = repo
            .commit("HEAD")
            .await
            .context("the copy has no commit")?;

        let scratch = Scratch::new()?;
        let snapshot = repo
            .snapshot(&self.0.home, &scratch, true, Path::new(""))
            .await;
        let snapshot = snapshot.context("Git could not read the changes in the copy")?;
        let committed = text(git(&repo.root).args(["rev-parse", "HEAD^{tree}"])).await?;
        let commit = match snapshot.tree == committed {
            true => head.clone(),
            false => {
                let mut commit = signed(scratch.collects(git(&repo.root), &repo)?).await;
                let message = message.unwrap_or(&run.title);
                commit.args(["commit-tree", "-p", &head, "-m", message, &snapshot.tree]);
                text(&mut commit).await?
            }
        };
        ensure!(
            commit != worktree.start,
            "Nothing has changed in the copy yet."
        );
        if commit != head {
            // Into the repository's own history, in one step.
            let mut pack = scratch.lends(git(&repo.root))?;
            pack.args(["pack-objects", "--revs", "--quiet"])
                .arg(repo.shared.join("objects/pack/pack"));
            let new = format!("{commit}\n^{head}\n");
            git::finish(&mut pack, new.as_bytes(), |_| {}).await?;
        }

        if let Some(branch) = find(&repo, name).await? {
            ensure!(
                comes_after(&repo, &branch.commit, &commit).await,
                "There is a branch {name} already, with other work on it. Choose another name."
            );
            if let Some(open) = branch.open.filter(|open| *open != repo.root) {
                bail!(
                    "The branch {name} is checked out in {}, so it stays as it is. Choose another \
                     name.",
                    open.display()
                );
            }
        }
        let index = repo.own.join("index");
        let held = index.with_extension("lock");
        if commit != head {
            // As any Git does that changes it.
            std::fs::File::create_new(&held).context("Git is at work in the copy")?;
        }
        let put = async {
            let to = async |commit: &str| {
                let mut to = git(&repo.root);
                to.args([
                    "update-ref",
                    "--no-deref",
                    "-m",
                    "gratefulagents: put on a branch",
                ]);
                output(to.args(["HEAD", commit, &head])).await
            };
            // Off its branch, if the agent put it on one, so that others can
            // have that. Git itself refuses to move one that is in use.
            to(&head).await?;
            let mut branch = git(&repo.root);
            branch.args(["branch", "--no-track", "--force", name, &commit]);
            output(&mut branch).await?;
            if commit != head {
                std::fs::copy(scratch.index(), &held)?;
                to(&commit).await?;
                std::fs::rename(&held, &index)?;
            }
            anyhow::Ok(())
        };
        let put = put.await;
        if put.is_err() && commit != head {
            let _ = std::fs::remove_file(&held);
        }
        put?;
        worktree.branch = Some(name.to_owned());
        self.0.db.set_worktree(&run.id, &worktree).await?;
        self.0.changed(&run.id);
        Ok(Kept {
            branch: name.to_owned(),
            left: snapshot.left,
        })
    }

    async fn in_copy(&self, run: &str) -> Result<(Run, Worktree)> {
        let run = self.0.db.run(run).await?.context("there is no such run")?;
        let worktree = run.worktree.clone();
        let worktree = worktree.context("the run does not work in a copy")?;
        ensure!(
            worktree.root().exists(),
            "The copy is gone: there is no {}.",
            worktree.root
        );
        Ok((run, worktree))
    }

    /// Note the branch that has what the agent committed in its copy, unless
    /// there is one already.
    pub(crate) async fn note_branch(&self, run: &str) -> Result<()> {
        let Ok((run, mut worktree)) = self.in_copy(run).await else {
            return Ok(());
        };
        let repo = Repo::of(worktree.root()).await?;
        if let Some(known) = &worktree.branch
            && find(&repo, known).await?.is_some()
        {
            return Ok(());
        }
        let head = repo.commit("HEAD").await;
        let branch = match head.filter(|head| *head != worktree.start) {
            Some(head) => {
                let mut having = git(&repo.root);
                having.args(["for-each-ref", "--sort=-committerdate", "--contains", &head]);
                having.args(["--format=%(refname:lstrip=2)", "refs/heads"]);
                let having = text(&mut having).await?;
                having.lines().next().map(str::to_owned)
            }
            None => None,
        };
        if branch != worktree.branch {
            worktree.branch = branch;
            self.0.db.set_worktree(&run.id, &worktree).await?;
            self.0.changed(&run.id);
        }
        Ok(())
    }

    /// Take the copy or other folder made for a run at `root` away: from its
    /// repository and its place now, and its files while the app goes on.
    pub(crate) async fn discard(&self, root: &Path) -> Result<()> {
        let Some(own) = root.parent().filter(|own| own.exists()) else {
            return Ok(());
        };
        // If the app ends first, the next start does the rest.
        std::fs::write(own.join(UNUSED), "")?;
        let repo = Repo::of(root).await;
        if root.exists() {
            std::fs::rename(root, own.join("deleted"))?;
        }
        if let Ok(repo) = repo.and_then(|repo| {
            ensure!(repo.root == root, "what is there is not a copy");
            Ok(repo)
        }) {
            let mut forget = git(Path::new("/"));
            forget.arg("--git-dir").arg(&repo.shared);
            // Twice, as Git locks one while it makes it.
            forget
                .args(["worktree", "remove", "--force", "--force"])
                .arg(root);
            // It finds out by itself in time.
            let _ = output(&mut forget).await;
        }
        let own = own.to_owned();
        self.0
            .tasks
            .spawn_blocking(move || std::fs::remove_dir_all(own));
        Ok(())
    }

    /// Take away the folders made for runs that no run has, because the app
    /// ended while it was making or removing them.
    pub(crate) async fn clear_up(&self) -> Result<()> {
        let Ok(copies) = std::fs::read_dir(&self.0.copies) else {
            return Ok(());
        };
        let used: HashSet<PathBuf> = self
            .0
            .db
            .runs()
            .await?
            .into_iter()
            .filter_map(|run| Some(run.made()?.parent()?.to_owned()))
            .collect();
        let copies = copies.filter_map(|copy| copy.ok()?.path().canonicalize().ok());
        let unused: Vec<PathBuf> = copies
            .filter(|copy| copy.join(UNUSED).exists() && !used.contains(copy))
            // By an app, while this process starts.
            .filter(|copy| !being_made(copy))
            .collect();
        let service = self.clone();
        self.0.tasks.spawn(async move {
            for copy in unused {
                let files = std::fs::read_dir(&copy).into_iter().flatten().flatten();
                let root = files.map(|file| file.path()).find(|file| file.is_dir());
                let root = root.unwrap_or_else(|| copy.join("none"));
                let _ = service.discard(&root).await;
            }
        });
        Ok(())
    }
}

/// Whether an app is making the copy in `copy` now.
fn being_made(copy: &Path) -> bool {
    let marker = File::open(copy.join(UNUSED));
    matches!(
        marker.map(|marker| marker.try_lock()),
        Ok(Err(TryLockError::WouldBlock))
    )
}

/// What `work` comes to, unless that takes too long.
pub(crate) async fn soon<T>(work: impl Future<Output = T>) -> Option<T> {
    tokio::time::timeout(ASK_TIME, work).await.ok()
}

/// Whether a run can work in a copy of `folder`.
pub(crate) async fn can_copy(folder: &Path) -> bool {
    let committed = async { Repo::of(folder).await.ok()?.commit("HEAD").await };
    soon(committed).await.flatten().is_some()
}

/// The names of the branches `listed`, in that order, `current` first. One on
/// a remote is left out if there is a branch here of the same name.
fn read_branches(listed: &str, current: Option<&str>) -> Vec<String> {
    let names = || {
        let own = listed.lines().filter_map(|line| line.split_once(' '));
        own.filter(|(_, stands_for)| stands_for.is_empty())
            .map(|(name, _)| name)
    };
    let here: HashSet<&str> = names()
        .filter_map(|name| name.strip_prefix("refs/heads/"))
        .collect();
    let shown = names().filter_map(|name| match name.strip_prefix("refs/remotes/") {
        Some(name) => {
            let branch = name.split_once('/')?.1;
            (!here.contains(branch)).then_some(name)
        }
        None => name.strip_prefix("refs/heads/"),
    });
    let others = shown.filter(|name| Some(*name) != current);
    let first = current.filter(|current| here.contains(current));
    first.into_iter().chain(others).map(str::to_owned).collect()
}

/// Copy the files Git ignores that a project cannot do without from `root` to
/// `copy`: those it lists itself, or else any `.env`, and what gratefulagents reads.
/// None replaces a file that is there.
pub(crate) async fn bring_ignored(root: &Path, copy: &Path) -> Result<()> {
    let names = |more: &[&str]| {
        let mut names = git(root);
        names.args(["ls-files", "-z", "--others"]).args(more);
        names
    };
    let listed = root.join(INCLUDE);
    let mut files: Vec<PathBuf> = Vec::new();
    if listed.exists() {
        // Any file that is not ignored came with the other changes, or was
        // left out with them.
        let by = format!("--exclude-from={INCLUDE}");
        let not_ignored = list(&mut names(&["--exclude-standard"])).await?;
        let not_ignored: HashSet<PathBuf> = not_ignored.into_iter().collect();
        let all = list(&mut names(&["--ignored", &by])).await;
        let all = all.with_context(|| format!("Git could not read {INCLUDE}"))?;
        files.extend(all.into_iter().filter(|file| !not_ignored.contains(file)));
    }
    let ignored = ["--ignored", "--exclude-standard"];
    let mut folders = Vec::new();
    for path in list(names(&ignored).arg("--directory")).await? {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let part = |name: &str| path.components().any(|part| part.as_os_str() == name);
        let ours = name == "AGENTS.md" || part(".grateful") || part(".agents");
        let settings = name == ".env" || name.starts_with(".env.");
        if path.as_os_str().to_string_lossy().ends_with('/') {
            folders.extend(ours.then_some(path));
        } else if ours || (settings && !listed.exists()) {
            files.push(path);
        }
    }
    if !folders.is_empty() {
        let folders = folders.iter().map(|folder| {
            let mut exactly = OsStr::new(":(literal)").to_owned();
            exactly.push(folder);
            exactly
        });
        files.extend(list(names(&ignored).arg("--").args(folders)).await?);
    }
    for file in files {
        bring(root, copy, &file)
            .await
            .with_context(|| format!("could not copy {}", file.display()))?;
    }
    Ok(())
}

async fn bring(root: &Path, copy: &Path, file: &Path) -> Result<()> {
    let (old, new) = (root.join(file), copy.join(file));
    let folder = new.parent().context("it is in no folder")?;
    // A branch can have a link where the folder has a folder.
    let inside = real(folder).is_some_and(|folder| folder.starts_with(copy));
    if !inside || new.symlink_metadata().is_ok() {
        return Ok(());
    }
    tokio::fs::create_dir_all(folder).await?;
    if !old.symlink_metadata()?.is_symlink() {
        // Shares the disk space until one of them changes, where it can.
        tokio::fs::copy(&old, &new).await?;
        return Ok(());
    }
    let mut to = tokio::fs::read_link(&old).await?;
    // Out of the folder, the way is another one from here.
    if let Ok(real) = old.canonicalize()
        && to.is_relative()
        && !real.starts_with(root)
    {
        to = real;
    }
    tokio::fs::symlink(to, &new).await?;
    Ok(())
}

/// What is in the working tree of `repo` and nowhere else, or on none of `refs`.
async fn look(repo: &Repo, home: &Path, refs: &str) -> Result<Unsaved> {
    let mut status = repo.files(home)?;
    // Said here, as the user's settings can leave some of it out.
    status.args(
        "status --porcelain -z --no-renames --untracked-files=normal --ignored \
         --ignore-submodules=none"
            .split_whitespace(),
    );
    let mut unsaved = Unsaved::default();
    for line in output(&mut status).await?.split(|byte| *byte == 0) {
        let line = String::from_utf8_lossy(line);
        match line.split_at_checked(3) {
            Some(("!! ", path)) => unsaved.ignored.push(path.to_owned()),
            Some((_, path)) => unsaved.files.push(path.to_owned()),
            None => {}
        }
    }
    let mut commits = git(&repo.root);
    commits
        .args(["rev-list", "--count", "HEAD", "--not"])
        .args(refs.split(' '));
    unsaved.commits = text(&mut commits).await?.parse()?;
    Ok(unsaved)
}

/// Whether two files are the same, as far as a quick look can tell.
fn same(one: &Path, other: &Path) -> std::io::Result<bool> {
    let (a, b) = (one.symlink_metadata()?, other.symlink_metadata()?);
    let alike = a.is_file() && b.is_file() && a.permissions() == b.permissions();
    let quick = a.len() == b.len() && a.len() < 1 << 20;
    Ok(alike && quick && std::fs::read(one)? == std::fs::read(other)?)
}

struct Branch {
    commit: String,
    /// The folder it is checked out in.
    open: Option<PathBuf>,
}

async fn find(repo: &Repo, name: &str) -> Result<Option<Branch>> {
    let full = format!("refs/heads/{name}");
    let mut asked = git(&repo.root);
    asked.args([
        "for-each-ref",
        "--format=%(refname)%00%(objectname)%00%(worktreepath)",
        &full,
    ]);
    let said = text(&mut asked).await?;
    Ok(said.lines().find_map(|line| {
        let mut parts = line.split('\0');
        // It also lists the branches that have the name for a folder.
        parts.next().filter(|name| *name == full)?;
        Some(Branch {
            commit: parts.next()?.to_owned(),
            open: parts
                .next()
                .filter(|open| !open.is_empty())
                .map(PathBuf::from),
        })
    }))
}

/// Whether all that is in `before` is in `after`.
async fn comes_after(repo: &Repo, before: &str, after: &str) -> bool {
    let mut asked = git(&repo.root);
    asked.args(["merge-base", "--is-ancestor", before, after]);
    output(&mut asked).await.is_ok()
}

/// Have `git` commit as the user, or as us if Git does not know who they are.
async fn signed(mut git: tokio::process::Command) -> tokio::process::Command {
    let folder = git.as_std().get_current_dir().unwrap_or(Path::new("/"));
    let known = text(crate::git::git(folder).args(["var", "GIT_COMMITTER_IDENT"])).await;
    if known.is_err() {
        for who in ["AUTHOR", "COMMITTER"] {
            git.env(format!("GIT_{who}_NAME"), "gratefulagents");
            git.env(format!("GIT_{who}_EMAIL"), "gratefulagents@localhost");
        }
    }
    git
}

/// A name for a branch, from what its run is called.
fn named_after(title: &str) -> String {
    const MOST: usize = 40;
    let mut name = String::new();
    let words = title.split(|c: char| !c.is_alphanumeric());
    for word in words.filter(|word| !word.is_empty()) {
        let word = word.to_lowercase();
        if !name.is_empty() && name.chars().count() + word.chars().count() >= MOST {
            break;
        }
        if !name.is_empty() {
            name.push('-');
        }
        name.extend(word.chars().take(MOST));
    }
    match name.is_empty() {
        true => "work".into(),
        false => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_branch_is_named_after_its_run() {
        for (title, name) in [
            ("Fix the login button", "fix-the-login-button"),
            ("  Don't crash: on ../../etc!  ", "don-t-crash-on-etc"),
            ("Größe prüfen", "größe-prüfen"),
            (
                "Look around this project and tell me how it is put together",
                "look-around-this-project-and-tell-me-how",
            ),
            ("???", "work"),
        ] {
            assert_eq!(named_after(title), name);
        }
        assert_eq!(named_after(&"x".repeat(90)).len(), 40);
    }

    #[test]
    fn the_branches_here_come_before_the_same_ones_on_a_remote() {
        let listed = "refs/remotes/origin/next \nrefs/heads/fix/a \n\
                      refs/remotes/origin/HEAD refs/remotes/origin/main\n\
                      refs/remotes/origin/main \nrefs/heads/main \nrefs/remotes/origin/fix/a ";
        assert_eq!(
            read_branches(listed, Some("main")),
            ["main", "origin/next", "fix/a"]
        );
        assert_eq!(read_branches(listed, None)[0], "origin/next");
    }

    #[test]
    fn copies_are_beside_a_home_of_the_users_own_choice() {
        assert_eq!(
            copies_in(Path::new("/x/home")),
            Path::new("/x/home-worktrees")
        );
        let usual = dirs::config_dir().unwrap().join(crate::HOME);
        let copies = copies_in(&usual);
        assert!(copies.ends_with(".grateful/worktrees"), "{copies:?}");
    }
}
