//! What the agent may do without permission.
//!
//! A command may read files, change the project and temporary files, and use
//! the network within this machine. The system enforces that on everything
//! the command starts; `seatbelt.sbpl` has the rules. A command the reviewer
//! lets go further still cannot reach our own data (`seatbelt-reviewed.sbpl`),
//! unless it cannot run in any sandbox: then the reviewer alone guards that.
//! Our own file tools run in this process, so they check here instead.
//!
//! This is for the user's own computer. In a pod, the pod is the limit.

use std::ffi::OsString;
use std::ops::RangeInclusive;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use tokio::process::Command;

/// Whether this system can hold a command to the limits. Where it cannot,
/// every command needs permission.
pub const ENFORCED: bool = cfg!(target_os = "macos");

/// Where this Mac's web apps for phones listen, each user's at one of these.
/// No command gets to any: it could answer its own run's question there, or
/// pose as the web app.
pub const REMOTE_PORTS: RangeInclusive<u16> = 47319..=47328;

const POLICY: &str = include_str!("seatbelt.sbpl");
const REVIEWED: &str = include_str!("seatbelt-reviewed.sbpl");

/// The folders that matter, as the system knows them: no links, no `..`.
#[derive(Clone)]
pub struct Sandbox {
    workspace: PathBuf,
    /// The history, settings and hooks of the repository the workspace is in.
    repository: PathBuf,
    /// The `.git` of every other repository in the workspace. None if that
    /// would take too long to find out.
    inside: Option<Vec<PathBuf>>,
    private: PathBuf,
    outputs: PathBuf,
    /// The user's skills, in our data, which may be read.
    skills: PathBuf,
    cache: PathBuf,
    /// One more folder that may be written to, if it is not the cache again.
    also: PathBuf,
    temp: [PathBuf; 2],
}

impl Sandbox {
    /// Limits for work in `workspace`. Nothing in `private`, where our own
    /// data is, can be touched, but `outputs` inside it can be read.
    pub fn new(workspace: &Path, private: &Path, outputs: &Path) -> Result<Self> {
        let cache = private.join("cache");
        let real = |path: &Path| {
            path.canonicalize()
                .with_context(|| format!("could not open {}", path.display()))
        };
        for dir in [outputs, &cache] {
            std::fs::create_dir_all(dir)?;
        }
        let private = real(private)?;
        let workspace = real(workspace)?;
        let cache = real(&cache)?;
        Ok(Self {
            repository: repository(&workspace).unwrap_or_else(|| workspace.join(".git")),
            inside: match ENFORCED {
                true => repositories_in(&workspace, &private),
                false => None,
            },
            workspace,
            skills: private.join("skills"),
            private,
            outputs: real(outputs)?,
            also: cache.clone(),
            cache,
            temp: [real(&std::env::temp_dir())?, real(Path::new("/tmp"))?],
        })
    }

    /// Let commands write to `folder` too, even in the repository.
    pub fn opening(mut self, folder: PathBuf) -> Self {
        self.also = folder;
        self
    }

    /// `shell` with the limits on it and on everything it starts.
    pub fn limit(&self, shell: &Path) -> Command {
        let mut policy = POLICY.to_owned();
        let mut settings = Vec::new();
        for (number, git) in self.inside.iter().flatten().enumerate() {
            policy.push_str(&format!("(leave-alone (param \"INSIDE{number}\"))\n"));
            settings.push((format!("INSIDE{number}"), git));
        }
        if self.inside.is_none() {
            settings.push(("EVERY".into(), &self.workspace));
        }
        self.with(policy, settings, shell)
    }

    /// `shell` free of the limits, except that our own data stays shut.
    pub fn reviewed(&self, shell: &Path) -> Command {
        self.with(REVIEWED.to_owned(), Vec::new(), shell)
    }

    fn with(&self, mut policy: String, more: Vec<(String, &PathBuf)>, shell: &Path) -> Command {
        for port in REMOTE_PORTS {
            policy.push_str(&format!("(shut \"{port}\")\n"));
        }
        let mut command = Command::new("/usr/bin/sandbox-exec");
        command.args(["-p", &policy]);
        let settings = [
            ("WORKSPACE", &self.workspace),
            ("REPOSITORY", &self.repository),
            ("PRIVATE", &self.private),
            ("OUTPUTS", &self.outputs),
            ("SKILLS", &self.skills),
            ("CACHE", &self.cache),
            ("ALSO", &self.also),
            ("TEMP", &self.temp[0]),
        ];
        let settings = settings.map(|(name, path)| (name.to_owned(), path));
        for (name, path) in settings.into_iter().chain(more) {
            let mut setting = OsString::from(format!("{name}="));
            setting.push(path);
            command.arg("-D").arg(setting);
        }
        command
            .arg(shell)
            // Go cannot build without a cache it can write to, and the user's
            // own is out of reach.
            .env("GOCACHE", self.cache.join("go"))
            // Lets `git status` work while `.git` cannot be changed.
            .env("GIT_OPTIONAL_LOCKS", "0");
        command
    }

    /// The folder of our own data.
    pub fn private(&self) -> &Path {
        &self.private
    }

    pub fn may_read(&self, path: &Path) -> bool {
        real(path).is_some_and(|path| {
            !path.starts_with(&self.private)
                || path.starts_with(&self.outputs)
                || path.starts_with(&self.cache)
                || path.starts_with(&self.skills)
        })
    }

    /// Whether `path` is in gratefulagents' own data.
    pub fn is_ours(&self, path: &Path) -> bool {
        real(path).is_some_and(|path| path.starts_with(&self.private))
    }

    pub fn may_write(&self, path: &Path) -> bool {
        let Some(path) = real(path) else {
            return false;
        };
        if path.starts_with(&self.private) || path.starts_with(&self.repository) {
            return false;
        }
        if let Ok(inside) = path.strip_prefix(&self.workspace) {
            // Commands may make repositories of their own, as tests do. A
            // patch to one is so rare that it can ask.
            return !inside
                .components()
                .any(|part| part.as_os_str().eq_ignore_ascii_case(".git"));
        }
        self.temp.iter().any(|temp| path.starts_with(temp))
    }
}

/// Where Git keeps what `folder`, which may be part of a repository or a
/// worktree of one, shares with the rest of it.
fn repository(folder: &Path) -> Option<PathBuf> {
    let mut all = folder.ancestors().map(|folder| folder.join(".git"));
    let git = all.find(|git| git.symlink_metadata().is_ok())?;
    if git.is_dir() {
        return git.canonicalize().ok();
    }
    let link = std::fs::read_to_string(&git).ok()?;
    let own = git.with_file_name(link.strip_prefix("gitdir:")?.trim());
    let shared = match std::fs::read_to_string(own.join("commondir")) {
        Ok(shared) => own.join(shared.trim()),
        // A submodule's is all its own.
        Err(_) => own,
    };
    shared.canonicalize().ok()
}

/// The `.git` of each repository in `workspace` but its own: submodules, and
/// any up to [`DEPTH`] folders down. None if there is too much to look through.
///
/// Git runs what is in one the next time the user is at work there, so what is
/// there before a command starts is not for the command to change. It cannot
/// hide one from this either, as it cannot rename the folders one is in.
fn repositories_in(workspace: &Path, private: &Path) -> Option<Vec<PathBuf>> {
    const DEPTH: usize = 3;
    const FOLDERS: usize = 20_000;
    const MOST: usize = 200;
    /// Full of folders, and not where people keep their repositories.
    const SKIPPED: [&str; 2] = ["node_modules", "target"];

    let mut found = std::collections::BTreeSet::new();
    let mut folders = vec![(workspace.to_owned(), 0)];
    let mut seen = 0;
    while let Some((folder, depth)) = folders.pop() {
        seen += 1;
        if seen > FOLDERS {
            return None;
        }
        // One that cannot be read is no use to a command either.
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            let name = entry.file_name();
            if name.eq_ignore_ascii_case(".git") {
                if depth > 0 {
                    found.insert(entry.path());
                }
            } else if depth < DEPTH
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
                && !SKIPPED.iter().any(|skipped| name == *skipped)
                && entry.path() != private
            {
                folders.push((entry.path(), depth + 1));
            }
        }
    }
    let mut repositories = vec![workspace.to_owned()];
    while let Some(repository) = repositories.pop() {
        for submodule in submodules(&repository) {
            let git = submodule.join(".git");
            if git.symlink_metadata().is_ok() {
                found.insert(git);
                repositories.push(submodule);
            }
        }
    }
    (found.len() <= MOST).then(|| found.into_iter().collect())
}

/// The folders of the submodules in `folder`, which is in a repository. From
/// its index, as a command can change `.gitmodules`.
fn submodules(folder: &Path) -> Vec<PathBuf> {
    let mut git = std::process::Command::new("git");
    git.args(["-c", "core.fsmonitor=false", "ls-files", "--stage", "-z"])
        .current_dir(folder)
        .stdin(std::process::Stdio::null());
    for other in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        git.env_remove(other);
    }
    let listed = git.output().map(|output| output.stdout).unwrap_or_default();
    let submodule = |line: &[u8]| {
        let path = line.strip_prefix(b"160000 ")?;
        let path = &path[path.iter().position(|byte| *byte == b'\t')? + 1..];
        Some(folder.join(std::str::from_utf8(path).ok()?))
    };
    listed
        .split(|byte| *byte == 0)
        .filter_map(submodule)
        .collect()
}

/// Where `path`, which need not exist yet, really is. None if that cannot be
/// told, as with a link to nowhere.
pub fn real(path: &Path) -> Option<PathBuf> {
    let mut real = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                real.pop();
            }
            Component::CurDir => {}
            part => {
                real.push(part);
                if real.symlink_metadata().is_ok() {
                    real = real.canonicalize().ok()?;
                }
            }
        }
    }
    real.is_absolute().then_some(real)
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn no_repository_is_touched_in_a_project_too_big_to_look_through() {
        let root = tempfile::tempdir().unwrap();
        let (workspace, home) = (root.path().join("project"), root.path().join("home"));
        for dir in [&workspace, &home] {
            std::fs::create_dir(dir).unwrap();
        }
        let mut sandbox = Sandbox::new(&workspace, &home, &home.join("outputs")).unwrap();
        assert_eq!(sandbox.inside, Some(Vec::new()));
        let mut run = async |known: bool, command: &str| {
            sandbox.inside = known.then(Vec::new);
            let mut shell = sandbox.limit(Path::new("/bin/sh"));
            let done = shell.args(["-c", command]).current_dir(&workspace);
            done.status().await.unwrap().success()
        };
        assert!(run(false, "mkdir sub && echo x > sub/a.txt").await);
        assert!(!run(false, "mkdir sub/.git").await);
        assert!(run(true, "mkdir sub/.git").await);
        assert!(!run(false, "echo x > sub/.git/config").await);
    }
}
