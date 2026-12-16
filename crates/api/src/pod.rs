//! What a launcher and the server agree with the runner in a pod: how the pod
//! is named, what it is given, and what its exit means. The runner's image
//! runs `runner pod`.
//!
//! Between turns, and while the user is asked something, the runner waits for
//! what is next. It exits with [`EXIT_DONE`] when the server tells it to go:
//! it waited long enough, its room is needed, or another runner replaced it.
//! Any other code means its container should be started again
//! (`restartPolicy: OnFailure`): it could not reach the server for long
//! enough, or it was told to end (SIGTERM) without the user stopping the run,
//! which it then leaves for the next runner to carry on. A new start picks up
//! from what is saved, and never runs again a command that was cut off.

use std::time::Duration;

use crate::Runner;

/// The variable with the server's address, as the pod reaches it.
pub const SERVER: &str = "GRATEFUL_SERVER";
/// The variable with the id of the run to work on.
pub const RUN: &str = "GRATEFUL_RUN";
/// The variable with the path of the pod's token, a service account token for
/// [`AUDIENCE`] that Kubernetes replaces from time to time. It has to be in a
/// folder of its own, apart from the work folder and `/tmp`: the runner hides
/// that folder from everything the agent runs.
pub const TOKEN_FILE: &str = "GRATEFUL_TOKEN_FILE";
/// The variable with the folder to keep the repository and outputs in. It is
/// the run's own disk, so a later pod of the same run finds it as it was left,
/// until the run has been unused for long enough that the disk is deleted.
pub const WORK: &str = "GRATEFUL_WORK";
/// Who the pod's token is for. The server takes no other.
pub const AUDIENCE: &str = "grateful";
/// The runner's exit code when its pod has nothing more to do.
pub const EXIT_DONE: i32 = 0;
/// The longest a pod may run, over all its turns.
pub const LIFE: Duration = Duration::from_secs(12 * 3600);

/// The name of `runner`'s pod. The server knows a pod by it.
pub fn name(runner: &Runner) -> String {
    format!("run-{}-{}", runner.run, runner.attempt)
}

/// The runner whose pod has this name.
pub fn runner(name: &str) -> Option<Runner> {
    let (run, attempt) = name.strip_prefix("run-")?.rsplit_once('-')?;
    let runner = Runner {
        run: uuid::Uuid::parse_str(run).ok()?.to_string(),
        attempt: attempt.parse().ok()?,
    };
    // Only the one way to write it.
    (self::name(&runner) == name).then_some(runner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pod_is_known_by_its_name() {
        let known = Runner {
            run: "01a27e7b-8bb0-77a5-ba49-ff5ec21e8e08".into(),
            attempt: 12,
        };
        assert_eq!(name(&known), "run-01a27e7b-8bb0-77a5-ba49-ff5ec21e8e08-12");
        assert_eq!(runner(&name(&known)), Some(known));
        for other in [
            "",
            "server-0",
            "run-x-1",
            "run-01a27e7b-8bb0-77a5-ba49-ff5ec21e8e08",
            "run-01a27e7b-8bb0-77a5-ba49-ff5ec21e8e08-012",
            "run-01A27E7B-8bb0-77a5-ba49-ff5ec21e8e08-1",
        ] {
            assert_eq!(runner(other), None, "{other}");
        }
    }
}
