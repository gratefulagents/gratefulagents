//! What the agent may do without permission.
//!
//! A command may read files, change the project and temporary files, and use
//! the network within this machine. The system enforces that on everything
//! the command starts; `seatbelt.sbpl` has the rules. A command the reviewer
//! lets go further still cannot reach our own data (`seatbelt-reviewed.sbpl`).
//! Our own file tools run in this process, so they check here instead.
//!
//! This is for the user's own computer. In a pod, the pod is the limit.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use tokio::process::Command;

/// Whether this system can hold a command to the limits. Where it cannot,
/// every command needs permission.
pub const ENFORCED: bool = cfg!(target_os = "macos");

const POLICY: &str = include_str!("seatbelt.sbpl");
const REVIEWED: &str = include_str!("seatbelt-reviewed.sbpl");

/// The folders that matter, as the system knows them: no links, no `..`.
pub struct Sandbox {
    workspace: PathBuf,
    /// The history, settings and hooks of the repository the workspace is in.
    repository: PathBuf,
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
        self.with(POLICY, shell)
    }

    /// `shell` free of the limits, except that our own data stays shut.
    pub fn reviewed(&self, shell: &Path) -> Command {
        self.with(REVIEWED, shell)
    }

    fn with(&self, policy: &str, shell: &Path) -> Command {
        let mut command = Command::new("/usr/bin/sandbox-exec");
        command.args(["-p", policy]);
        for (name, path) in [
            ("WORKSPACE", &self.workspace),
            ("REPOSITORY", &self.repository),
            ("PRIVATE", &self.private),
            ("OUTPUTS", &self.outputs),
            ("SKILLS", &self.skills),
            ("CACHE", &self.cache),
            ("ALSO", &self.also),
            ("TEMP", &self.temp[0]),
        ] {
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

    pub fn may_read(&self, path: &Path) -> bool {
        real(path).is_some_and(|path| {
            !path.starts_with(&self.private)
                || path.starts_with(&self.outputs)
                || path.starts_with(&self.cache)
                || path.starts_with(&self.skills)
        })
    }

    /// Whether `path` is in Grateful's own data.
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
