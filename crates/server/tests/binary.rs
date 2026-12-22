//! The `server` binary itself: what it needs to start, and, with a stand-in
//! for the Kubernetes API, how it serves, knows pods and stops.

use std::time::Duration;

const VARIABLES: [&str; 10] = [
    "DATABASE_URL",
    "GRATEFUL_INSTALL_TOKEN",
    "GRATEFUL_TOKEN_KEY",
    "GRATEFUL_LISTEN",
    "GRATEFUL_NAMESPACE",
    "GRATEFUL_RUNNER_ACCOUNT",
    "GRATEFUL_RUNNER_IMAGE",
    "GRATEFUL_RUNNER_IDLE_MINUTES",
    "GRATEFUL_RUNNER_DISK_DAYS",
    "GRATEFUL_SERVER_URL",
];

fn server() -> tokio::process::Command {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_server"));
    for variable in VARIABLES {
        command.env_remove(variable);
    }
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GRATEFUL_SLACK_") {
            command.env_remove(name);
        }
    }
    // Never the user's own cluster.
    command.env(
        "KUBECONFIG",
        std::env::temp_dir().join("grateful-no-cluster"),
    );
    command.kill_on_drop(true);
    command
}

#[tokio::test]
async fn it_will_not_start_without_what_it_needs() {
    let token = "a-long-enough-install-token-0123456789";
    let key = "KioqKioqKioqKioqKioqKioqKioqKioqKioqKioqKio=";
    let cases: [(&[(&str, &str)], &str); 11] = [
        (&[], "GRATEFUL_INSTALL_TOKEN is not set"),
        (
            &[("GRATEFUL_INSTALL_TOKEN", "short")],
            "at least 32 characters",
        ),
        (
            &[("GRATEFUL_INSTALL_TOKEN", token)],
            "DATABASE_URL is not set",
        ),
        (
            &[
                ("GRATEFUL_INSTALL_TOKEN", token),
                ("DATABASE_URL", "postgres://x/y"),
            ],
            "GRATEFUL_TOKEN_KEY is not set",
        ),
        (
            &[
                ("GRATEFUL_INSTALL_TOKEN", token),
                ("DATABASE_URL", "postgres://x/y"),
                ("GRATEFUL_TOKEN_KEY", "c2hvcnQ="),
            ],
            "GRATEFUL_TOKEN_KEY: the token key has to be 32 bytes",
        ),
        (
            &[
                ("GRATEFUL_INSTALL_TOKEN", token),
                ("DATABASE_URL", "postgres://x/y"),
                ("GRATEFUL_TOKEN_KEY", key),
            ],
            "GRATEFUL_NAMESPACE is not set",
        ),
        (
            &[
                ("GRATEFUL_INSTALL_TOKEN", token),
                ("DATABASE_URL", "postgres://x/y"),
                ("GRATEFUL_TOKEN_KEY", key),
                ("GRATEFUL_NAMESPACE", "runners"),
            ],
            "GRATEFUL_SERVER_URL is not set",
        ),
        (
            &[
                ("GRATEFUL_INSTALL_TOKEN", token),
                ("DATABASE_URL", "postgres://x/y"),
                ("GRATEFUL_TOKEN_KEY", key),
                ("GRATEFUL_RUNNER_IDLE_MINUTES", "1.5"),
            ],
            "GRATEFUL_RUNNER_IDLE_MINUTES has to be a whole number",
        ),
        (
            &[
                ("GRATEFUL_INSTALL_TOKEN", token),
                ("DATABASE_URL", "postgres://x/y"),
                ("GRATEFUL_TOKEN_KEY", key),
                ("GRATEFUL_SLACK_BOT_TOKEN", "xoxb-fake-secret"),
            ],
            "GRATEFUL_SLACK_REPOS",
        ),
        (
            &[
                ("GRATEFUL_INSTALL_TOKEN", token),
                ("DATABASE_URL", "postgres://x/y"),
                ("GRATEFUL_TOKEN_KEY", key),
                ("GRATEFUL_SLACK_REPOS", "org/site,org/api"),
                ("GRATEFUL_SLACK_TEAM", "T1"),
                ("GRATEFUL_SLACK_OWNER", "U1"),
                ("GRATEFUL_SLACK_APP_TOKEN", "xapp-fake-secret"),
                ("GRATEFUL_SLACK_BOT_TOKEN", "xoxb-fake-secret"),
                ("GRATEFUL_SLACK_USER_TOKEN", "xoxb-wrong-token-kind"),
            ],
            "Check the Slack app, bot and optional user token types",
        ),
        (
            &[
                ("GRATEFUL_INSTALL_TOKEN", token),
                ("DATABASE_URL", "postgres://x/y"),
                ("GRATEFUL_TOKEN_KEY", key),
                ("GRATEFUL_SLACK_REPOS", "org/site,org/api"),
                ("GRATEFUL_SLACK_TEAM", "T1"),
                ("GRATEFUL_SLACK_OWNER", "U1"),
                ("GRATEFUL_SLACK_CHANNELS", "C1"),
                ("GRATEFUL_SLACK_CHANNEL_REPOS", "C1=org/other"),
                ("GRATEFUL_SLACK_APP_TOKEN", "xapp-fake-secret"),
                ("GRATEFUL_SLACK_BOT_TOKEN", "xoxb-fake-secret"),
            ],
            "must only name listed channels and repositories",
        ),
    ];
    for (set, said) in cases {
        let mut command = server();
        command.envs(set.iter().copied());
        let ran = tokio::time::timeout(Duration::from_secs(10), command.output()).await;
        let ran = ran.expect("it gives up at once").unwrap();
        let said_all = String::from_utf8_lossy(&ran.stderr);
        assert!(!ran.status.success(), "{said_all}");
        assert!(said_all.contains(said), "{said_all}");
        for (_, value) in set {
            assert!(value.len() < 9 || !said_all.contains(value), "{said_all}");
        }
    }
}

#[cfg(not(test_database))]
#[path = "common/without_postgres.rs"]
mod skipped;

#[cfg(test_database)]
mod common;

#[cfg(test_database)]
mod postgres {
    use std::process::Stdio;
    use std::sync::{Arc, Mutex};

    use api::{Client, Code, NewRun, Runner, RunnerClient, Status, pod};
    use axum::Router;
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::http::header;
    use axum::routing::post;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::TcpListener;

    use super::*;
    use crate::common::*;

    /// A secret as a pod's token would be, which the fake cluster takes.
    const POD_SECRET: &str = "eyJhbGciOiJSUzI1NiJ9.pod-secret-7f3a.sig";
    const CLUSTER_SECRET: &str = "cluster-secret-9c41";

    /// What the fake Kubernetes API was asked.
    #[derive(Clone, Default)]
    struct Cluster {
        asked: Arc<Mutex<Vec<Value>>>,
        pod: Arc<Mutex<String>>,
    }

    /// Answer a TokenReview as Kubernetes would: only `POD_SECRET` passes,
    /// and only for the audience asked about.
    async fn review(
        State(cluster): State<Cluster>,
        body: Bytes,
    ) -> ([(header::HeaderName, &'static str); 1], String) {
        let asked: Value = serde_json::from_slice(&body).unwrap();
        lock(&cluster.asked).push(asked["spec"]["audiences"].clone());
        let passes = asked["spec"]["token"] == POD_SECRET;
        let status = match passes {
            true => json!({
                "authenticated": true,
                "audiences": asked["spec"]["audiences"],
                "user": {
                    "username": format!("system:serviceaccount:{NAMESPACE}:{ACCOUNT}"),
                    "extra": {"authentication.kubernetes.io/pod-name": [lock(&cluster.pod).clone()]},
                },
            }),
            false => json!({"authenticated": false, "error": "invalid bearer token"}),
        };
        let reviewed = json!({
            "apiVersion": "authentication.k8s.io/v1",
            "kind": "TokenReview",
            "metadata": {},
            "spec": {"token": ""},
            "status": status,
        });
        (
            [(header::CONTENT_TYPE, "application/json")],
            reviewed.to_string(),
        )
    }

    /// Make a run's disk, by giving back what was asked for.
    async fn disk(body: Bytes) -> (StatusCode, [(header::HeaderName, &'static str); 1], Bytes) {
        let json_type = [(header::CONTENT_TYPE, "application/json")];
        (StatusCode::CREATED, json_type, body)
    }

    /// Refuse a runner's pod, as a cluster with no room would.
    async fn no_pods() -> (StatusCode, [(header::HeaderName, &'static str); 1], String) {
        let refused = json!({
            "apiVersion": "v1",
            "kind": "Status",
            "metadata": {},
            "status": "Failure",
            "message": "no pods here",
            "reason": "Forbidden",
            "code": 403,
        });
        (
            StatusCode::FORBIDDEN,
            [(header::CONTENT_TYPE, "application/json")],
            refused.to_string(),
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_serves_knows_pods_through_kubernetes_and_stops_on_sigterm() {
        let database = Database::new().await;
        let cluster = Cluster::default();
        let api = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_url = format!("http://{}", api.local_addr().unwrap());
        let app = Router::new()
            .route("/apis/authentication.k8s.io/v1/tokenreviews", post(review))
            .route(
                &format!("/api/v1/namespaces/{NAMESPACE}/pods"),
                post(no_pods),
            )
            .route(
                &format!("/api/v1/namespaces/{NAMESPACE}/persistentvolumeclaims"),
                post(disk),
            )
            .with_state(cluster.clone());
        tokio::spawn(async move { axum::serve(api, app).await });
        let kubeconfig =
            std::env::temp_dir().join(format!("grateful-kubeconfig-{}", uuid::Uuid::now_v7()));
        std::fs::write(
            &kubeconfig,
            format!(
                "apiVersion: v1\nkind: Config\ncurrent-context: fake\n\
                 clusters: [{{name: fake, cluster: {{server: '{api_url}'}}}}]\n\
                 contexts: [{{name: fake, context: {{cluster: fake, user: fake}}}}]\n\
                 users: [{{name: fake, user: {{token: {CLUSTER_SECRET}}}}}]\n"
            ),
        )
        .unwrap();

        let mut child = server()
            .env("DATABASE_URL", &database.url)
            .env("GRATEFUL_INSTALL_TOKEN", INSTALL)
            .env("GRATEFUL_TOKEN_KEY", KEY)
            .env("GRATEFUL_LISTEN", "127.0.0.1:0")
            .env("GRATEFUL_NAMESPACE", NAMESPACE)
            .env("GRATEFUL_RUNNER_IMAGE", "grateful-runner:test")
            .env("GRATEFUL_SERVER_URL", "http://server:8080")
            .env("KUBECONFIG", &kubeconfig)
            .env("RUST_LOG", "trace")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        let mut said = String::new();
        let addr = loop {
            let line = tokio::time::timeout(Duration::from_secs(30), lines.next_line()).await;
            let line = line.expect("it starts").unwrap().expect("it keeps running");
            said.push_str(&line);
            said.push('\n');
            if let Some((_, addr)) = line.split_once("serving on ") {
                break addr.to_owned();
            }
        };
        let saying = tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                said.push_str(&line);
                said.push('\n');
            }
            said
        });
        let url = format!("http://{addr}");

        let http = reqwest::Client::new();
        for (path, answer) in [("/healthz", "ok"), ("/readyz", "ready")] {
            let reply = http.get(format!("{url}{path}")).send().await.unwrap();
            assert!(reply.status().is_success());
            assert_eq!(reply.text().await.unwrap(), answer);
        }

        // The cluster takes no runner's pod, so a run says why it could
        // not start.
        let app = Client::new(&url, INSTALL).unwrap();
        let new = NewRun::new("https://example.com/r.git", "main", "go", "gpt-test");
        let run = app.create_run(&new).await.unwrap();
        eventually("the run is interrupted", || async {
            app.run(&run.id).await.unwrap().status == Status::Interrupted
        })
        .await;
        let problem = app.run(&run.id).await.unwrap().problem;
        assert_eq!(
            problem.as_deref(),
            Some("Kubernetes would not start it: no pods here")
        );

        // Kubernetes says which runner a pod is, for this audience only.
        let runner = Runner {
            run: run.id.clone(),
            attempt: 1,
        };
        *lock(&cluster.pod) = pod::name(&runner);
        let pod = RunnerClient::new(&url, &run.id, POD_SECRET).unwrap();
        assert_eq!(pod.load().await.unwrap_err().code, Code::Replaced);
        let stranger = RunnerClient::new(&url, &run.id, "eyJ.someone-else.sig").unwrap();
        assert_eq!(stranger.load().await.unwrap_err().code, Code::Unauthorized);
        let other = app
            .create_run(&NewRun {
                id: uuid::Uuid::now_v7().to_string(),
                ..new
            })
            .await
            .unwrap();
        let elsewhere = RunnerClient::new(&url, &other.id, POD_SECRET).unwrap();
        assert_eq!(elsewhere.load().await.unwrap_err().code, Code::Forbidden);
        let audiences = lock(&cluster.asked).clone();
        assert!(
            audiences
                .iter()
                .all(|asked| *asked == json!([pod::AUDIENCE])),
            "{audiences:?}"
        );

        // SIGTERM ends it soon, though a watch is open.
        let mut watch = app.watch_run(&run.id, 0).await.unwrap();
        watch.recv().await.unwrap();
        let pid = nix::unistd::Pid::from_raw(child.id().unwrap() as i32);
        nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).unwrap();
        let stopped = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
        assert!(
            stopped
                .expect("it stops within 10 seconds")
                .unwrap()
                .success()
        );
        let said = saying.await.unwrap();
        assert!(said.contains("TRACE"));
        for secret in [INSTALL, POD_SECRET, "someone-else", CLUSTER_SECRET] {
            assert!(!said.contains(secret), "the log holds {secret}");
        }
        let _ = std::fs::remove_file(kubeconfig);
    }
}
