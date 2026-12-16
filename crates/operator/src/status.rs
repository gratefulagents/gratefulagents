//! What a runner's pod's status means, as plain functions of the pod and the
//! time, so that every case can be tested without a cluster.

use std::time::Duration;

use k8s_openapi::api::core::v1::{ContainerState, ContainerStatus, Pod, PodCondition};
use k8s_openapi::jiff::Timestamp;

use crate::ENDED;

/// How long a runner may take to get going, and how often it may fail.
#[derive(Clone, Debug)]
pub struct Limits {
    /// How many times its container may be started again after failing.
    pub restarts: i32,
    /// How long it may take to start, from when its pod was made.
    pub start: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    /// Starting or working. Look again after `again`, if nothing changes
    /// before.
    Going { again: Option<Duration> },
    /// It is gone for good, or as good as: `why`, for the user. If `stop`,
    /// its pod is still there and has to be deleted.
    Gone { why: String, stop: bool },
}

/// What `pod`'s status means at `now`.
pub fn state(pod: &Pod, limits: &Limits, now: Timestamp) -> State {
    let deleting = pod.metadata.deletion_timestamp.is_some();
    let gone = |why: String| State::Gone {
        why,
        stop: !deleting && !finished(pod),
    };
    // Once a reason is settled it stays, whatever happens to the pod next.
    if let Some(why) = pod.metadata.annotations.as_ref().and_then(|a| a.get(ENDED)) {
        return gone(why.clone());
    }
    let status = pod.status.clone().unwrap_or_default();
    match status.phase.as_deref() {
        Some("Succeeded") => return gone("Its runner exited before the run was over.".into()),
        // A deleted pod fails too, once its container stops, with no reason.
        Some("Failed") if !deleting || status.reason.is_some() => return gone(failed(pod)),
        _ => {}
    }
    if deleting {
        return gone(disrupted(pod).unwrap_or_else(|| "Its pod was deleted.".into()));
    }
    let Some(container) = status.container_statuses.as_ref().and_then(|c| c.first()) else {
        return waiting(pod, limits, now, None);
    };
    let failures = failures(container);
    // Running out of memory is a failure like any other: starting again
    // keeps the work folder, and the agent carries on from what it saved.
    if failures > limits.restarts {
        return gone(crashed(pod, container, failures));
    }
    if started(container) {
        return State::Going { again: None };
    }
    waiting(pod, limits, now, Some(container))
}

/// Whether the pod waits for a machine with room for it, which another pod
/// going away would make. Other reasons to wait, such as its disk, do not
/// count.
pub fn crowded(pod: &Pod) -> bool {
    condition(pod, "PodScheduled").is_some_and(|scheduled| {
        let message = scheduled.message.as_deref().unwrap_or_default();
        scheduled.status == "False"
            && ["Insufficient ", "Too many pods"]
                .iter()
                .any(|full| message.contains(full))
    })
}

/// Whether the pod's containers have all stopped for good.
pub fn finished(pod: &Pod) -> bool {
    let phase = pod.status.as_ref().and_then(|s| s.phase.as_deref());
    matches!(phase, Some("Succeeded" | "Failed"))
}

/// When a finished pod stopped, as near as its status says.
pub fn finished_at(pod: &Pod) -> Option<Timestamp> {
    let status = pod.status.as_ref()?;
    let container = status.container_statuses.iter().flatten().filter_map(|c| {
        let ended = c.state.as_ref()?.terminated.as_ref()?;
        Some(ended.finished_at.as_ref()?.0)
    });
    let conditions = status
        .conditions
        .iter()
        .flatten()
        .filter_map(|c| Some(c.last_transition_time.as_ref()?.0));
    container
        .chain(conditions)
        .max()
        .or_else(|| Some(pod.metadata.creation_timestamp.as_ref()?.0))
}

/// Why a pod that has not started yet is not going, or when to look again.
fn waiting(
    pod: &Pod,
    limits: &Limits,
    now: Timestamp,
    container: Option<&ContainerStatus>,
) -> State {
    let waiting = container
        .and_then(|c| c.state.as_ref()?.waiting.as_ref())
        .map(|w| {
            (
                w.reason.as_deref().unwrap_or(""),
                short(w.message.as_deref()),
            )
        });
    let image = container.map_or("", |c| c.image.as_str());
    if let Some((reason @ ("InvalidImageName" | "ErrImageNeverPull"), _)) = waiting {
        return State::Gone {
            why: format!("The runner's image {image} cannot be used ({reason})."),
            stop: true,
        };
    }
    let made = pod
        .metadata
        .creation_timestamp
        .as_ref()
        .map_or(now, |t| t.0);
    let age = now.duration_since(made).unsigned_abs();
    if age < limits.start {
        return State::Going {
            again: Some(limits.start - age),
        };
    }
    let minutes = minutes(limits.start);
    let unscheduled = condition(pod, "PodScheduled").filter(|c| c.status == "False");
    let why = match (unscheduled, waiting) {
        (Some(c), _) => {
            // The first sentence says why. The rest is about what the
            // scheduler tried, such as preemption.
            let message = c.message.as_deref().unwrap_or_default();
            let first = message
                .split_once(". ")
                .map_or(message.trim_end_matches('.'), |(first, _)| first);
            let first = short(Some(first));
            format!("No machine had room for it within {minutes}: {first}.")
        }
        (None, Some(("ErrImagePull" | "ImagePullBackOff", _))) => {
            format!("The runner's image {image} could not be pulled within {minutes}.")
        }
        (None, Some((reason, message))) if !reason.is_empty() => {
            format!("It did not start within {minutes} ({reason}: {message}).")
        }
        _ => format!("It did not start within {minutes}."),
    };
    State::Gone { why, stop: true }
}

/// How many times the container has failed. Kubernetes counts a restart
/// once it makes the next container, so the latest failure is not counted
/// yet while the container waits to be started again.
fn failures(container: &ContainerStatus) -> i32 {
    let failed = |state: Option<&ContainerState>| {
        let ended = state.and_then(|s| s.terminated.as_ref());
        ended.is_some_and(|e| e.exit_code != 0)
    };
    let state = container.state.as_ref();
    let uncounted = match state {
        Some(s) if s.terminated.is_some() => failed(state),
        Some(s) if s.waiting.is_some() => failed(container.last_state.as_ref()),
        _ => false,
    };
    container.restart_count + i32::from(uncounted)
}

fn crashed(pod: &Pod, container: &ContainerStatus, failures: i32) -> String {
    let last = [&container.state, &container.last_state]
        .into_iter()
        .flatten()
        .find_map(|state| state.terminated.as_ref());
    match last.map(|ended| (ended, ended.reason.as_deref())) {
        Some((ended, Some("StartError" | "ContainerCannotRun"))) => {
            let message = short(ended.message.as_deref());
            format!("Its container could not start: {message}")
        }
        // Kubernetes keeps only the last failure, so whether the others
        // ran out of memory too is not known.
        Some((_, Some("OOMKilled"))) => {
            let limit = limit(pod, "memory").map(|limit| format!(" (it may use {limit})"));
            format!(
                "It failed {failures} times; the last time it ran out of memory{}.",
                limit.unwrap_or_default()
            )
        }
        Some((ended, _)) => format!(
            "It failed {failures} times; the last time it exited with code {}.",
            ended.exit_code
        ),
        None => format!("It failed {failures} times."),
    }
}

fn started(container: &ContainerStatus) -> bool {
    let ran = |state: &Option<ContainerState>| {
        let state = state.as_ref();
        state.is_some_and(|s| s.running.is_some() || s.terminated.is_some())
    };
    container.restart_count > 0 || ran(&container.state) || ran(&container.last_state)
}

/// Why Kubernetes ended a pod that failed as a whole.
fn failed(pod: &Pod) -> String {
    let status = pod.status.as_ref();
    let reason = status.and_then(|s| s.reason.as_deref()).unwrap_or_default();
    let message = short(status.and_then(|s| s.message.as_deref()));
    match reason {
        "Evicted" => format!("Kubernetes evicted it: {message}"),
        "DeadlineExceeded" => {
            let deadline = pod.spec.as_ref().and_then(|s| s.active_deadline_seconds);
            match deadline {
                Some(seconds) => format!(
                    "It ran for longer than a runner may ({}).",
                    minutes(Duration::from_secs(seconds.unsigned_abs()))
                ),
                None => "It ran for longer than a runner may.".into(),
            }
        }
        _ => disrupted(pod).unwrap_or_else(|| match (reason, message.as_str()) {
            ("", "") => "Its pod failed.".into(),
            ("", message) | (message, "") => format!("Kubernetes stopped it: {message}"),
            (reason, message) => format!("Kubernetes stopped it ({reason}): {message}"),
        }),
    }
}

/// What Kubernetes says about why it is ending the pod, if it says.
fn disrupted(pod: &Pod) -> Option<String> {
    let target = condition(pod, "DisruptionTarget").filter(|c| c.status == "True")?;
    let why = match target.reason.as_deref().unwrap_or_default() {
        "PreemptionByScheduler" => "More important work took the machine it ran on.".into(),
        "DeletionByTaintManager" => "The machine it ran on stopped responding.".into(),
        "DeletionByPodGC" => "The machine it ran on is gone.".into(),
        "EvictionByEvictionAPI" => {
            "It was moved off the machine it ran on, which is being emptied.".into()
        }
        _ => match short(target.message.as_deref()) {
            message if message.is_empty() => "Kubernetes evicted it.".into(),
            message => format!("Kubernetes evicted it: {message}"),
        },
    };
    Some(why)
}

fn condition<'a>(pod: &'a Pod, kind: &str) -> Option<&'a PodCondition> {
    let conditions = pod.status.as_ref()?.conditions.as_ref()?;
    conditions.iter().find(|c| c.type_ == kind)
}

/// A resource's limit in the runner's container, as written.
fn limit(pod: &Pod, resource: &str) -> Option<String> {
    let container = pod.spec.as_ref()?.containers.first()?;
    let limits = container.resources.as_ref()?.limits.as_ref()?;
    Some(limits.get(resource)?.0.clone())
}

/// A message from Kubernetes, short enough to show.
fn short(message: Option<&str>) -> String {
    const MAX: usize = 300;
    let message = message.unwrap_or_default().trim();
    if message.chars().count() <= MAX {
        return message.into();
    }
    let short: String = message.chars().take(MAX - 1).collect();
    format!("{}…", short.trim_end())
}

fn minutes(time: Duration) -> String {
    match time.as_secs() {
        seconds if seconds < 120 => format!("{seconds} seconds"),
        seconds if seconds < 2 * 3600 => format!("{} minutes", seconds / 60),
        seconds => format!("{} hours", seconds / 3600),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const LIMITS: Limits = Limits {
        restarts: 2,
        start: Duration::from_secs(300),
    };

    fn at(seconds: i64) -> Timestamp {
        Timestamp::from_second(1_800_000_000 + seconds).unwrap()
    }

    fn time(seconds: i64) -> Value {
        json!(at(seconds).to_string())
    }

    /// A runner's pod made at second 0, with this status.
    fn pod(status: Value) -> Pod {
        serde_json::from_value(json!({
            "metadata": {"name": "run-x-1", "creationTimestamp": time(0)},
            "spec": {
                "activeDeadlineSeconds": 43200,
                "containers": [{
                    "name": "runner",
                    "resources": {"limits": {"memory": "4Gi"}},
                }],
            },
            "status": status,
        }))
        .unwrap()
    }

    fn container(state: Value, last: Value, restarts: i32) -> Value {
        json!({
            "name": "runner",
            "image": "grateful-runner:1",
            "imageID": "",
            "ready": false,
            "restartCount": restarts,
            "state": state,
            "lastState": last,
        })
    }

    fn running(state: Value, last: Value, restarts: i32) -> Pod {
        pod(json!({
            "phase": "Running",
            "containerStatuses": [container(state, last, restarts)],
        }))
    }

    fn ended(reason: &str, code: i32) -> Value {
        json!({"terminated": {"reason": reason, "exitCode": code, "finishedAt": time(50)}})
    }

    fn waiting(reason: &str, message: &str) -> Value {
        json!({"waiting": {"reason": reason, "message": message}})
    }

    fn gone(state: State) -> (String, bool) {
        match state {
            State::Gone { why, stop } => (why, stop),
            going => panic!("still going: {going:?}"),
        }
    }

    fn why(pod: &Pod, now: i64) -> String {
        gone(state(pod, &LIMITS, at(now))).0
    }

    #[test]
    fn a_working_runner_is_left_alone() {
        let up = running(json!({"running": {"startedAt": time(5)}}), json!({}), 0);
        assert_eq!(state(&up, &LIMITS, at(9999)), State::Going { again: None });
        let restarted = running(json!({"running": {}}), ended("Error", 1), 2);
        assert_eq!(
            state(&restarted, &LIMITS, at(9999)),
            State::Going { again: None }
        );
    }

    #[test]
    fn a_runner_that_keeps_failing_is_given_up_on() {
        // Two restarts are allowed: the third failure is one too many.
        let backing_off = running(
            waiting("CrashLoopBackOff", "back-off"),
            ended("Error", 3),
            2,
        );
        let (why, stop) = gone(state(&backing_off, &LIMITS, at(60)));
        assert_eq!(
            why,
            "It failed 3 times; the last time it exited with code 3."
        );
        assert!(stop);
        let just_failed = running(ended("Error", 1), ended("Error", 1), 2);
        assert!(why_of(&just_failed).contains("3 times"));
        let once_more = running(waiting("CrashLoopBackOff", ""), ended("Error", 1), 1);
        assert!(matches!(
            state(&once_more, &LIMITS, at(60)),
            State::Going { .. }
        ));
        let cannot_run = running(
            json!({"terminated": {"reason": "StartError", "exitCode": 128, "message": "exec: \"runner\": not found"}}),
            json!({}),
            2,
        );
        assert_eq!(
            why_of(&cannot_run),
            "Its container could not start: exec: \"runner\": not found"
        );
    }

    fn why_of(pod: &Pod) -> String {
        why(pod, 60)
    }

    #[test]
    fn running_out_of_memory_is_a_failure_like_any_other() {
        // Started again, it keeps its work folder.
        let restarting = running(waiting("CrashLoopBackOff", ""), ended("OOMKilled", 137), 1);
        let going = state(&restarting, &LIMITS, at(60));
        assert!(matches!(going, State::Going { .. }), "{going:?}");
        let up = running(json!({"running": {}}), ended("OOMKilled", 137), 2);
        assert!(matches!(state(&up, &LIMITS, at(60)), State::Going { .. }));
        let killed = running(ended("OOMKilled", 137), ended("OOMKilled", 137), 2);
        assert_eq!(
            why_of(&killed),
            "It failed 3 times; the last time it ran out of memory (it may use 4Gi)."
        );
    }

    #[test]
    fn a_runner_that_cannot_start_is_given_up_on_in_time() {
        let unscheduled = pod(json!({
            "phase": "Pending",
            "conditions": [{
                "type": "PodScheduled",
                "status": "False",
                "reason": "Unschedulable",
                "message": "0/1 nodes are available: 1 Insufficient memory. no new claims to deallocate, preemption: 0/1 nodes are available: 1 No preemption victims found for incoming pod.",
            }],
        }));
        assert!(crowded(&unscheduled));
        let mut no_disk = unscheduled.clone();
        let conditions = no_disk.status.as_mut().unwrap().conditions.as_mut();
        conditions.unwrap()[0].message = Some(
            "0/1 nodes are available: pod has unbound immediate PersistentVolumeClaims.".into(),
        );
        assert!(!crowded(&no_disk));
        assert_eq!(
            state(&unscheduled, &LIMITS, at(100)),
            State::Going {
                again: Some(Duration::from_secs(200))
            }
        );
        assert_eq!(
            why(&unscheduled, 300),
            "No machine had room for it within 5 minutes: 0/1 nodes are available: 1 Insufficient memory."
        );

        let pulling = |reason| {
            pod(json!({
                "phase": "Pending",
                "conditions": [{"type": "PodScheduled", "status": "True"}],
                "containerStatuses": [container(waiting(reason, "pull access denied"), json!({}), 0)],
            }))
        };
        assert!(matches!(
            state(&pulling("ImagePullBackOff"), &LIMITS, at(299)),
            State::Going { .. }
        ));
        assert_eq!(
            why(&pulling("ErrImagePull"), 301),
            "The runner's image grateful-runner:1 could not be pulled within 5 minutes."
        );
        assert_eq!(
            why(&pulling("InvalidImageName"), 1),
            "The runner's image grateful-runner:1 cannot be used (InvalidImageName)."
        );
        assert_eq!(
            why(&pulling("CreateContainerConfigError"), 400),
            "It did not start within 5 minutes (CreateContainerConfigError: pull access denied)."
        );
        let nothing_yet = pod(json!({"phase": "Pending"}));
        assert!(!crowded(&nothing_yet) && !crowded(&pulling("ErrImagePull")));
        assert_eq!(why(&nothing_yet, 400), "It did not start within 5 minutes.");
    }

    #[test]
    fn kubernetes_ending_it_is_explained() {
        let evicted = pod(json!({
            "phase": "Failed",
            "reason": "Evicted",
            "message": "Pod ephemeral local storage usage exceeds the total limit of containers 10Gi.",
        }));
        assert_eq!(
            gone(state(&evicted, &LIMITS, at(60))),
            (
                "Kubernetes evicted it: Pod ephemeral local storage usage exceeds the total limit of containers 10Gi.".into(),
                false
            )
        );
        let deadline = pod(json!({"phase": "Failed", "reason": "DeadlineExceeded"}));
        assert_eq!(
            why(&deadline, 0),
            "It ran for longer than a runner may (12 hours)."
        );
        let other = pod(
            json!({"phase": "Failed", "reason": "OutOfcpu", "message": "Node didn't have enough resource: cpu"}),
        );
        assert_eq!(
            why(&other, 0),
            "Kubernetes stopped it (OutOfcpu): Node didn't have enough resource: cpu"
        );
        let done = pod(json!({"phase": "Succeeded"}));
        assert!(!gone(state(&done, &LIMITS, at(0))).1);
    }

    #[test]
    fn a_deleted_pod_says_why_if_kubernetes_knows() {
        let deleted = |conditions: Value| {
            let mut pod = running(json!({"running": {}}), json!({}), 0);
            pod.metadata.deletion_timestamp =
                Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(at(9)));
            pod.status.as_mut().unwrap().conditions = serde_json::from_value(conditions).unwrap();
            pod
        };
        let mut by_hand = deleted(json!([]));
        assert_eq!(
            gone(state(&by_hand, &LIMITS, at(10))),
            ("Its pod was deleted.".into(), false)
        );
        by_hand.status.as_mut().unwrap().phase = Some("Failed".into());
        assert_eq!(why(&by_hand, 40), "Its pod was deleted.");
        let node_lost = deleted(
            json!([{"type": "DisruptionTarget", "status": "True", "reason": "DeletionByTaintManager"}]),
        );
        assert_eq!(
            why(&node_lost, 10),
            "The machine it ran on stopped responding."
        );
        let drained = deleted(
            json!([{"type": "DisruptionTarget", "status": "True", "reason": "EvictionByEvictionAPI"}]),
        );
        assert!(why(&drained, 10).contains("being emptied"));
    }

    #[test]
    fn a_reason_once_given_stays() {
        let mut stopped = running(json!({"running": {}}), json!({}), 0);
        let annotations = [(ENDED.to_string(), "It was stopped.".to_string())];
        stopped.metadata.annotations = Some(annotations.into());
        assert_eq!(
            gone(state(&stopped, &LIMITS, at(10))),
            ("It was stopped.".into(), true)
        );
        stopped.status.as_mut().unwrap().phase = Some("Failed".into());
        assert_eq!(
            gone(state(&stopped, &LIMITS, at(10))),
            ("It was stopped.".into(), false)
        );
    }

    #[test]
    fn a_finished_pod_knows_when_it_finished() {
        let done = pod(json!({
            "phase": "Succeeded",
            "conditions": [{"type": "Ready", "status": "False", "lastTransitionTime": time(40)}],
            "containerStatuses": [container(ended("Completed", 0), json!({}), 0)],
        }));
        assert_eq!(finished_at(&done), Some(at(50)));
        assert!(finished(&done));
        assert_eq!(finished_at(&pod(json!({}))), Some(at(0)));
    }

    #[test]
    fn long_messages_are_cut() {
        let long = "x".repeat(1000);
        assert_eq!(short(Some(&long)).chars().count(), 300);
        assert_eq!(minutes(Duration::from_secs(90)), "90 seconds");
        assert_eq!(minutes(Duration::from_secs(600)), "10 minutes");
    }
}
