//! What keeps the pod's token from the agent. Everything the agent runs runs
//! as the same user as the runner, and a repository or a web page can talk it
//! into anything, so it must not be able to find the token: with it, it could
//! fetch the user's ChatGPT access token from the server.
//!
//! The worker gives its commands no variable of ours, lets nothing of the
//! same user read its memory, and on Linux with Landlock (5.19 or later) hides
//! the token's folder from itself and all it starts. Only the first process,
//! which runs nothing else, reads the token. Where Landlock is missing the
//! folder stays readable, and [`confine`] says so.

use std::path::Path;

/// The variables of ours, which the agent's commands must not see.
const OURS: &str = "GRATEFUL_";

/// Hide what the agent must not reach. Call it while this process has one
/// thread, so that every thread and process it starts holds to the same.
/// Returns what is still within the agent's reach, if anything.
pub fn confine(token_file: &Path, work: &Path) -> Option<String> {
    let home = work.join("home");
    let _ = std::fs::create_dir_all(&home);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with(OURS) {
            // SAFETY: there is one thread.
            unsafe { std::env::remove_var(name) };
        }
    }
    // SAFETY: there is one thread.
    unsafe { std::env::set_var("HOME", &home) };
    hide(token_file, work)
}

#[cfg(not(target_os = "linux"))]
fn hide(_: &Path, _: &Path) -> Option<String> {
    Some("only Linux can hide the pod's token from the agent's commands".into())
}

#[cfg(target_os = "linux")]
fn hide(token_file: &Path, work: &Path) -> Option<String> {
    use nix::sys::prctl;
    use nix::sys::signal::Signal;

    // Nothing of the same user may read this process's memory, variables
    // or open files, and it goes when the first process does.
    let parent = nix::unistd::getppid();
    if prctl::set_dumpable(false).is_err() || prctl::set_pdeathsig(Signal::SIGKILL).is_err() {
        return Some("could not shut this process off from the agent's commands".into());
    }
    if nix::unistd::getppid() != parent {
        std::process::exit(1);
    }
    let Some(folder) = token_file
        .parent()
        .and_then(|folder| folder.canonicalize().ok())
    else {
        return Some(format!(
            "could not find the folder of {}",
            token_file.display()
        ));
    };
    let open = [work.to_path_buf(), std::env::temp_dir(), "/tmp".into()];
    let shares = |path: &Path| {
        let path = path.canonicalize().unwrap_or_else(|_| path.into());
        path.starts_with(&folder) || folder.starts_with(&path)
    };
    if folder == Path::new("/") || open.iter().any(|path| shares(path)) {
        return Some(format!(
            "the agent's commands can read the pod's token: {} is not in a folder of its own",
            token_file.display()
        ));
    }
    let mut hidden = vec![folder];
    // The pod's own Kubernetes token, if the launcher left it there.
    let kubernetes = Path::new("/var/run/secrets/kubernetes.io");
    if let Ok(found) = kubernetes.canonicalize() {
        hidden.push(found);
    }
    match landlock::hide(&hidden) {
        Ok(()) => None,
        Err(why) => Some(format!(
            "the agent's commands can read the pod's token: {why}"
        )),
    }
}

#[cfg(target_os = "linux")]
mod landlock {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    use landlock::{
        ABI, Access, AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr,
        RulesetCreatedAttr, RulesetStatus, Scope,
    };

    /// Take every folder in `hidden`, and all beneath it, out of reach of
    /// this process and all it starts. Landlock only grants, so this grants
    /// everything beside the way to each of them, and only listing along it.
    pub fn hide(hidden: &[PathBuf]) -> Result<(), String> {
        let failed = |error: &dyn std::fmt::Display| format!("Landlock failed: {error}");
        let all = AccessFs::from_all(ABI::V5);
        let ruleset = Ruleset::default()
            // Without this, Landlock stops files moving between folders,
            // which most tools do.
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessFs::Refer)
            .map_err(|_| "Linux has no Landlock 2 or later here".to_owned())?
            .set_compatibility(CompatLevel::BestEffort)
            .handle_access(all)
            .and_then(|ruleset| ruleset.scope(Scope::Signal))
            .and_then(|ruleset| ruleset.create())
            .map_err(|error| failed(&error))?;
        let mut ruleset = ruleset
            .add_rule(PathBeneath::new(
                PathFd::new("/").map_err(|error| failed(&error))?,
                AccessFs::ReadDir,
            ))
            .map_err(|error| failed(&error))?;
        let on_the_way: HashSet<&Path> = hidden
            .iter()
            .flat_map(|folder| folder.ancestors().skip(1))
            .collect();
        for folder in &on_the_way {
            let entries = std::fs::read_dir(folder).map_err(|error| failed(&error))?;
            for entry in entries.flatten() {
                let path = entry.path();
                // A link's target is reached by its own path, ruled on there.
                let link = entry.file_type().is_ok_and(|kind| kind.is_symlink());
                if link || on_the_way.contains(path.as_path()) || hidden.contains(&path) {
                    continue;
                }
                if let Ok(fd) = PathFd::new(&path) {
                    ruleset = ruleset
                        .add_rule(PathBeneath::new(fd, all))
                        .map_err(|error| failed(&error))?;
                }
            }
        }
        let status = ruleset.restrict_self().map_err(|error| failed(&error))?;
        if status.ruleset == RulesetStatus::NotEnforced {
            return Err("Landlock is not enforced here".into());
        }
        Ok(())
    }
}
