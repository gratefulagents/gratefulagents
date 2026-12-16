//! The pod a runner runs in.

use api::Runner;
use api::pod::{AUDIENCE, RUN, SERVER, TOKEN_FILE, WORK};
use k8s_openapi::api::core::v1::Pod;
use serde_json::json;

use crate::{FINALIZER, LABEL, NAME, RUN_LABEL, Settings};

/// The runner's user and group. Its image may have any other, or none.
const USER: i64 = 1000;
/// Where the pod's token is, and how long one lasts: the shortest Kubernetes
/// allows. The kubelet replaces it well before then.
const TOKEN_DIR: &str = "/var/run/grateful";
const TOKEN_LIFE: i64 = 600;
const WORK_DIR: &str = "/work";

/// `runner`'s pod, which runs the image's own command, `runner pod`.
///
/// It is made to hold a repository it cannot trust: the agent runs commands
/// that the repository may have suggested. So it runs as a user, cannot gain
/// privileges or write outside its folders, has no Kubernetes token, and is
/// given only the variables in [`api::pod`].
pub fn pod(runner: &Runner, settings: &Settings) -> Pod {
    let resources = json!({
        "cpu": settings.cpu,
        "memory": settings.memory,
        "ephemeral-storage": settings.disk,
    });
    let mut requests = resources.clone();
    requests["cpu"] = json!(settings.cpu_request);
    let env = [
        (SERVER, settings.server_url.clone()),
        (RUN, runner.run.clone()),
        (TOKEN_FILE, format!("{TOKEN_DIR}/token")),
        (WORK, WORK_DIR.into()),
    ]
    .map(|(name, value)| json!({"name": name, "value": value}));
    let pod = json!({
        "metadata": {
            "name": api::pod::name(runner),
            "namespace": settings.namespace,
            "labels": {LABEL: NAME, RUN_LABEL: runner.run},
            "finalizers": [FINALIZER],
        },
        "spec": {
            "serviceAccountName": settings.account,
            "automountServiceAccountToken": false,
            "enableServiceLinks": false,
            "restartPolicy": "OnFailure",
            "activeDeadlineSeconds": settings.deadline.as_secs(),
            "runtimeClassName": settings.runtime_class,
            "securityContext": {
                "runAsNonRoot": true,
                "runAsUser": USER,
                "runAsGroup": USER,
                "fsGroup": USER,
                "seccompProfile": {"type": "RuntimeDefault"},
            },
            "containers": [{
                "name": "runner",
                "image": settings.image,
                "env": env,
                "resources": {"requests": requests, "limits": resources},
                "securityContext": {
                    "allowPrivilegeEscalation": false,
                    "readOnlyRootFilesystem": true,
                    "capabilities": {"drop": ["ALL"]},
                },
                "volumeMounts": [
                    {"name": "work", "mountPath": WORK_DIR},
                    {"name": "tmp", "mountPath": "/tmp"},
                    {"name": "token", "mountPath": TOKEN_DIR, "readOnly": true},
                ],
            }],
            // They last as long as the pod, so across restarts of its
            // container, and count against its disk limit.
            "volumes": [
                {"name": "work", "emptyDir": {}},
                {"name": "tmp", "emptyDir": {}},
                {"name": "token", "projected": {"sources": [{
                    "serviceAccountToken": {
                        "audience": AUDIENCE,
                        "expirationSeconds": TOKEN_LIFE,
                        "path": "token",
                    },
                }]}},
            ],
        },
    });
    serde_json::from_value(pod).expect("a pod is plain data")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::tests::settings;

    #[test]
    fn a_pod_holds_nothing_it_should_not() {
        let runner = Runner {
            run: "01a27e7b-8bb0-77a5-ba49-ff5ec21e8e08".into(),
            attempt: 3,
        };
        let pod = pod(&runner, &settings());
        assert_eq!(
            pod.metadata.name.as_deref(),
            Some("run-01a27e7b-8bb0-77a5-ba49-ff5ec21e8e08-3")
        );
        let spec = pod.spec.unwrap();
        assert_eq!(spec.automount_service_account_token, Some(false));
        assert_eq!(spec.enable_service_links, Some(false));
        assert_eq!(spec.restart_policy.as_deref(), Some("OnFailure"));
        assert_eq!(spec.host_network.or(spec.host_pid).or(spec.host_ipc), None);
        let container = &spec.containers[0];
        assert_eq!(container.command, None);
        let names: BTreeSet<_> = container.env.iter().flatten().map(|e| &*e.name).collect();
        assert_eq!(names, BTreeSet::from([SERVER, RUN, TOKEN_FILE, WORK]));
        assert!(container.env_from.is_none());
        let context = container.security_context.as_ref().unwrap();
        assert_eq!(context.read_only_root_filesystem, Some(true));
        assert_eq!(context.allow_privilege_escalation, Some(false));
        let caps = context.capabilities.as_ref().unwrap();
        assert_eq!(caps.drop.as_deref(), Some(&["ALL".to_string()][..]));
        let pod_context = spec.security_context.unwrap();
        assert_eq!(pod_context.run_as_non_root, Some(true));
        let profile = pod_context.seccomp_profile.unwrap();
        assert_eq!(profile.type_, "RuntimeDefault");
        let resources = container.resources.as_ref().unwrap();
        let limits = resources.limits.as_ref().unwrap();
        assert_eq!(limits.len(), 3);
        assert_eq!(resources.requests.as_ref().unwrap()["cpu"].0, "100m");
        let volumes = spec.volumes.unwrap();
        let token = volumes[2]
            .projected
            .as_ref()
            .unwrap()
            .sources
            .as_ref()
            .unwrap();
        let token = token[0].service_account_token.as_ref().unwrap();
        assert_eq!(token.audience.as_deref(), Some(AUDIENCE));
        assert!(
            volumes
                .iter()
                .all(|v| v.host_path.is_none() && v.secret.is_none())
        );
        assert_eq!(spec.runtime_class_name, None);
    }
}
