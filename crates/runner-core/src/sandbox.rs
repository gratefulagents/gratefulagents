//! What the agent may do without asking the user.
//!
//! A command may read files, change the project and temporary files, and use
//! the network within this machine. The system enforces that on everything
//! the command starts; `seatbelt.sbpl` has the rules. In plan mode
//! `seatbelt-plan.sbpl` takes back the project and the network. Our own file
//! tools run in this process, so they check here instead.
//!
//! This is for the user's own computer. In a pod, the pod is the limit.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use tokio::process::Command;

/// Whether this system can hold a command to the limits. Where it cannot,
/// every command needs the user's permission.
pub const ENFORCED: bool = cfg!(target_os = "macos");

const POLICY: &str = include_str!("seatbelt.sbpl");
const READ_ONLY: &str = concat!(
    include_str!("seatbelt.sbpl"),
    "\n",
    include_str!("seatbelt-plan.sbpl")
);

/// The folders that matter, as the system knows them: no links, no `..`.
pub struct Sandbox {
    workspace: PathBuf,
    private: PathBuf,
    outputs: PathBuf,
    cache: PathBuf,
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
        Ok(Self {
            workspace: real(workspace)?,
            private: real(private)?,
            outputs: real(outputs)?,
            cache: real(&cache)?,
            temp: [real(&std::env::temp_dir())?, real(Path::new("/tmp"))?],
        })
    }

    /// `shell` with the limits on it and on everything it starts. Where
    /// `read_only`, nothing in the project changes either.
    pub fn limit(&self, shell: &Path, read_only: bool) -> Command {
        let mut command = Command::new("/usr/bin/sandbox-exec");
        command.args(["-p", if read_only { READ_ONLY } else { POLICY }]);
        for (name, path) in [
            ("WORKSPACE", &self.workspace),
            ("PRIVATE", &self.private),
            ("OUTPUTS", &self.outputs),
            ("CACHE", &self.cache),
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
        })
    }

    pub fn may_write(&self, path: &Path) -> bool {
        let Some(path) = real(path) else {
            return false;
        };
        if path.starts_with(&self.private) {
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
