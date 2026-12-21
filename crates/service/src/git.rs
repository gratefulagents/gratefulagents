//! Git, as the app runs it on the user's repositories.
//!
//! A repository's settings can name programs: hooks, and filters that files
//! pass through on their way in and out, as Git LFS has. Hooks are for what
//! the user does, so ours never run them. Filters are needed to get a file
//! right, but one can be a script in the project, which the agent can change.
//! So Git that reads or writes the files of a project runs within the agent's
//! own limits, and adds to the history only through [`Scratch`]. That goes for
//! all that write an index too, as they look again at files that changed just
//! before. Any other is at work on its own data alone and starts nothing.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail, ensure};
use runner_core::sandbox::{self, Sandbox};
use runner_core::tools::{Group, visible};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use uuid::Uuid;

use crate::create_private;

/// What says of a thing in Git's lists that it is a repository of its own.
const REPOSITORY: &str = "160000";

/// The repository a folder is in.
#[derive(Debug)]
pub struct Repo {
    /// The top of its files.
    pub root: PathBuf,
    /// Where its history and settings are, which all its worktrees share.
    pub shared: PathBuf,
    /// Where this worktree keeps what is its own, such as its index.
    pub own: PathBuf,
    /// The folder, from the top.
    pub inside: PathBuf,
}

impl Repo {
    pub async fn of(folder: &Path) -> Result<Self> {
        let asked = "rev-parse --path-format=absolute --show-toplevel --git-common-dir \
                     --absolute-git-dir --show-prefix";
        let said = text(git(folder).args(asked.split_whitespace())).await?;
        let lines: Vec<&str> = said.split('\n').collect();
        let [root, shared, own, inside] = lines[..] else {
            bail!("could not tell where the repository is");
        };
        Ok(Self {
            root: root.into(),
            shared: Path::new(shared).canonicalize()?,
            own: own.into(),
            inside: inside.into(),
        })
    }

    /// Git that may read and write the files of this worktree, and start what
    /// the repository's settings name to do so.
    pub fn files(&self, home: &Path) -> Result<Command> {
        if !sandbox::ENFORCED {
            return Ok(git(&self.root));
        }
        let limits = Sandbox::new(&self.root, home, &home.join("cache"))?
            // Where Git LFS keeps the files it manages.
            .opening(self.shared.join("lfs"));
        Ok(prepared(limits.limit(Path::new("git")), &self.root))
    }

    /// Everything in this worktree that Git does not ignore, as a tree, which
    /// a commit could have. Neither its index nor its history is touched:
    /// what is new is in `scratch`.
    ///
    /// Repositories inside it stay as the last commit has them: a commit only
    /// notes which of their commits is meant, and that may be nowhere else.
    /// Of the folder `within`, from the top, alone if it is not empty: the
    /// rest is as the index has it.
    pub async fn snapshot(
        &self,
        home: &Path,
        scratch: &Scratch,
        all: bool,
        within: &Path,
    ) -> Result<Snapshot> {
        let index = self.own.join("index");
        if index.exists() {
            std::fs::copy(index, scratch.index())?;
        }
        let mut add = scratch.collects(self.files(home)?, self)?;
        add.args(["add", if all { "--all" } else { "--update" }]);
        if !within.as_os_str().is_empty() {
            let mut exactly = OsStr::new(":(literal)").to_owned();
            exactly.push(within);
            add.arg("--").arg(exactly);
        }
        output(&mut add).await?;
        let mut changed = scratch.collects(git(&self.root), self)?;
        changed
            .args("diff-index --cached --raw -z --no-renames --ignore-submodules=none".split(' '));
        let changed = output(changed.args(["HEAD", "--"])).await?;
        let (mut left, mut back) = (Vec::new(), Vec::new());
        let mut fields = changed.split(|byte| *byte == 0);
        while let (Some(how), Some(path)) = (fields.next(), fields.next()) {
            // :old mode, new mode, old name, new name, what became of it
            let how = String::from_utf8_lossy(how);
            let how: Vec<&str> = how.trim_start_matches(':').split(' ').collect();
            if let [mode, REPOSITORY, name, ..] = how[..] {
                back.extend_from_slice(format!("{mode} {name}\t").as_bytes());
                back.extend_from_slice(path);
                back.push(0);
                left.push(String::from_utf8_lossy(path).into_owned());
            }
        }
        if !back.is_empty() {
            let mut undo = scratch.collects(self.files(home)?, self)?;
            undo.args(["update-index", "-z", "--index-info"]);
            finish(&mut undo, &back, |_| {}).await?;
        }
        let mut write = scratch.collects(self.files(home)?, self)?;
        let tree = text(write.arg("write-tree")).await?;
        Ok(Snapshot { tree, left })
    }

    /// Whether Git keeps nothing of the folder, as it ignores it.
    pub async fn ignores_folder(&self) -> bool {
        if self.inside.as_os_str().is_empty() {
            return false;
        }
        let mut asked = git(&self.root);
        asked
            .args(["check-ignore", "--quiet", "--"])
            .arg(&self.inside);
        output(&mut asked).await.is_ok()
    }

    /// The commit `name` is, if it is one.
    pub async fn commit(&self, name: &str) -> Option<String> {
        let name = format!("{name}^{{commit}}");
        let mut asked = git(&self.root);
        asked.args([
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &name,
        ]);
        text(&mut asked).await.ok()
    }

    /// The branch that is checked out here, if one is.
    pub async fn current(&self) -> Option<String> {
        let mut asked = git(&self.root);
        asked.args(["symbolic-ref", "--quiet", "--short", "HEAD"]);
        text(&mut asked).await.ok()
    }

    /// The repositories inside this one, as `index` or its own index has them.
    pub async fn repositories(&self, index: Option<&Path>) -> Result<Vec<String>> {
        let mut listed = git(&self.root);
        listed.args(["ls-files", "--stage", "-z"]);
        if let Some(index) = index {
            listed.env("GIT_INDEX_FILE", index);
        }
        let listed = output(&mut listed).await?;
        let own = listed.split(|byte| *byte == 0).filter_map(|line| {
            let line = String::from_utf8_lossy(line);
            let (how, path) = line.split_once('\t')?;
            how.starts_with(REPOSITORY).then(|| path.to_owned())
        });
        Ok(own.collect())
    }
}

/// What [`Repo::snapshot`] found.
pub struct Snapshot {
    pub tree: String,
    /// The repositories inside that have changed or are new, and are not in it
    /// as they are now.
    pub left: Vec<String>,
}

/// A folder for what Git makes before it is known to be wanted, removed when
/// this is dropped. It is where commands may write, as they may not to the
/// history.
pub struct Scratch(PathBuf);

impl Scratch {
    pub fn new() -> Result<Self> {
        let dir = std::env::temp_dir().canonicalize()?;
        let dir = dir.join(format!("gratefulagents-{}", Uuid::now_v7()));
        create_private(&dir.join("objects"))?;
        Ok(Self(dir))
    }

    pub fn index(&self) -> PathBuf {
        self.0.join("index")
    }

    /// Whether Git has added anything to the history here.
    pub fn has_objects(&self) -> bool {
        let objects = std::fs::read_dir(self.0.join("objects"));
        objects.is_ok_and(|mut objects| objects.next().is_some())
    }

    /// Have `git` use the index here, and what is in this history as well.
    pub fn lends(&self, mut git: Command) -> Result<Command> {
        git.env("GIT_INDEX_FILE", self.index()).env(
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            quoted(&self.0.join("objects"))?,
        );
        Ok(git)
    }

    /// Have `git`, at work on `repo`, use the index here, and add to this
    /// history instead of the repository's.
    pub fn collects(&self, mut git: Command, repo: &Repo) -> Result<Command> {
        git.env("GIT_INDEX_FILE", self.index())
            .env("GIT_OBJECT_DIRECTORY", self.0.join("objects"))
            .env(
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                quoted(&repo.shared.join("objects"))?,
            );
        Ok(git)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `path` as one entry of a list that has colons between them.
fn quoted(path: &Path) -> Result<String> {
    let path = path.to_str().context("the path is not valid text")?;
    let path = path.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!("\"{path}\""))
}

/// Git in `folder`, for what starts nothing.
pub fn git(folder: &Path) -> Command {
    prepared(Command::new("git"), folder)
}

fn prepared(mut git: Command, folder: &Path) -> Command {
    for setting in [
        "core.hooksPath=/dev/null",
        "core.fsmonitor=false",
        "submodule.recurse=false",
        "advice.addEmbeddedRepo=false",
        "gc.auto=0",
    ] {
        git.args(["-c", setting]);
    }
    // Ours is the repository of the folder, whatever started the app.
    for other in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        git.env_remove(other);
    }
    git.current_dir(folder)
        .env("LC_ALL", "C")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        // Nothing here needs the network, and nobody is there to sign in.
        .env("GIT_ALLOW_PROTOCOL", "none")
        .env("GIT_LFS_SKIP_DOWNLOAD_ERRORS", "1")
        .env("GIT_PROGRESS_DELAY", "0");
    git
}

/// What `git` prints, once it has succeeded.
pub async fn output(git: &mut Command) -> Result<Vec<u8>> {
    finish(git, &[], |_| {}).await
}

/// What `git` prints, as text without the end of its last line.
pub async fn text(git: &mut Command) -> Result<String> {
    let output = output(git).await?;
    let text = String::from_utf8(output).context("git printed something other than text")?;
    Ok(text.strip_suffix('\n').unwrap_or(&text).to_owned())
}

/// What `git` lists, with an end after each rather than a line.
pub async fn list(git: &mut Command) -> Result<Vec<PathBuf>> {
    let output = output(git).await?;
    let names = output.split(|byte| *byte == 0);
    Ok(names.filter(|name| !name.is_empty()).map(path).collect())
}

/// Run `git` with `input`, telling how many hundredths of the files it has
/// written. Returns what it prints. Dropping this stops it.
pub async fn finish(git: &mut Command, input: &[u8], told: impl Fn(u8)) -> Result<Vec<u8>> {
    git.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    let mut child = git.spawn().context("could not run git")?;
    let _group = Group::of(&child);
    let (stdin, stderr) = (child.stdin.take(), child.stderr.take());
    let feed = async {
        if let Some(mut stdin) = stdin {
            // It says itself why it did not read all of it.
            let _ = stdin.write_all(input).await;
        }
    };
    let hear = async {
        let (mut said, mut buffer) = (Vec::new(), [0; 4096]);
        let Some(mut stderr) = stderr else {
            return said;
        };
        while let Ok(length @ 1..) = stderr.read(&mut buffer).await {
            said.extend_from_slice(&buffer[..length]);
            // Progress, which replaces its line each time.
            while let Some(end) = said.iter().position(|byte| *byte == b'\r') {
                let line = String::from_utf8_lossy(&said[..end]).into_owned();
                said.drain(..=end);
                let part = line.split_once("Updating files:");
                let part = part.and_then(|(_, part)| part.split('%').next()?.trim().parse().ok());
                part.into_iter().for_each(&told);
            }
        }
        said
    };
    let (_, said, output) = tokio::join!(feed, hear, child.wait_with_output());
    let output = output.context("could not run git")?;
    if !output.status.success() {
        bail!(reason(&String::from_utf8_lossy(&said)));
    }
    Ok(output.stdout)
}

/// What Git said went wrong, in a line.
fn reason(said: &str) -> String {
    if said.contains("transport '") && said.contains("' not allowed") {
        return "some of its files are only on its remote, as it is a partial clone. Check the \
                branch out in your own folder once, which gets them"
            .into();
    }
    let lines = || said.lines().rev();
    let bad = |line: &&str| line.starts_with("fatal:") || line.starts_with("error:");
    let line = lines()
        .find(bad)
        .or(lines().find(|line| !line.trim().is_empty()));
    let line = line.unwrap_or("it gave no reason");
    let line = line.trim_start_matches("fatal: ");
    visible(line.trim_start_matches("error: "))
        .chars()
        .take(300)
        .collect()
}

/// A path as Git prints it.
fn path(bytes: &[u8]) -> PathBuf {
    OsStr::from_bytes(bytes).into()
}

/// Refuse what Git would not take as the name of a branch.
pub async fn check_name(name: &str) -> Result<()> {
    let mut check = git(Path::new("/"));
    check.args(["check-ref-format", "--branch", name]);
    let taken = text(&mut check).await.is_ok_and(|taken| taken == name);
    ensure!(
        taken,
        "{} is not a name Git takes for a branch.",
        visible(name)
    );
    Ok(())
}
