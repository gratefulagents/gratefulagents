//! The operator on a real cluster: one `deploy/kind.sh` makes just for this,
//! since the test deletes every runner there is, with the stand-ins in
//! `tests/standin` for the server and runner images. Without one, the test
//! says so and passes. To run it, from the repository's root:
//!
//! ```sh
//! cd crates/operator/tests/standin
//! docker build -f runner.Dockerfile -t grateful-next-operator-standin-runner:1 .
//! docker build -f server.Dockerfile -t grateful-next-operator-standin-server:1 .
//! cd -
//! export GRATEFUL_CLUSTER=grateful-next-test
//! export GRATEFUL_KUBECONFIG=/some/scratch/kubeconfig
//! SERVER_IMAGE=grateful-next-operator-standin-server:1 \
//!   RUNNER_IMAGE=grateful-next-operator-standin-runner:1 deploy/kind.sh
//! GRATEFUL_TEST_KUBECONFIG=$GRATEFUL_KUBECONFIG cargo test -p operator --test cluster
//! deploy/kind.sh delete
//! ```
//!
//! The operator acts as the server's service account, so it has no more
//! permission than the chart gives the server. Which stand-in runner a pod
//! plays depends on its attempt: see `tests/standin/runner`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use api::{Ended, Launcher, NoRoom, Run, Runner, Status};
use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::core::v1::{Namespace, PersistentVolumeClaim, Pod, Secret};
use kube::api::{DeleteParams, ListParams, LogParams, PostParams};
use kube::config::{KubeConfigOptions, Kubeconfig};
use kube::{Api, Client, Config};
use operator::{FINALIZER, Operator, RUN_LABEL, Settings, disk_name};
use serde_json::json;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep};

const CONTEXT: &str = "kind-grateful-next-test";
const SERVER_NAMESPACE: &str = "grateful";
const SERVER: &str = "grateful-server";
/// A namespace of the test's own, outside every network policy.
const OUTSIDE: &str = "grateful-next-operator-test";

const DONE: i64 = 1;
const SLEEPS: i64 = 2;
const FAILS: i64 = 3;
const EATS_MEMORY: i64 = 4;
const PROBES: i64 = 5;
const FAILS_TWICE: i64 = 6;
const ALWAYS_EATS_MEMORY: i64 = 7;
/// Says what it finds on the run's disk, and leaves something there.
const LEAVES: i64 = 8;
const FINDS: i64 = 9;

#[tokio::test(flavor = "multi_thread")]
async fn on_a_cluster() {
    let Some(path) = std::env::var_os("GRATEFUL_TEST_KUBECONFIG") else {
        eprintln!(
            "skipped: no cluster. Set GRATEFUL_TEST_KUBECONFIG to the kubeconfig of the Kind \
             cluster deploy/kind.sh made, as the top of tests/cluster.rs says."
        );
        return;
    };
    let admin = client(&path, false).await;
    let settings = settings(&admin).await;
    let as_server = client(&path, true).await;
    let told = Told::default();
    let (operator, _) = Operator::new(as_server.clone(), settings.clone(), told.clone());
    operator
        .check()
        .await
        .expect("Kubernetes takes a runner's pod");
    let cluster = Cluster {
        admin,
        as_server,
        settings,
        operator,
        told,
    };

    let watching = cluster.watch();
    cluster.clear().await;
    tokio::join!(
        cluster.a_run_starts_once_and_ends(),
        cluster.a_runner_is_stopped(),
        cluster.a_runner_that_keeps_failing_is_ended(),
        cluster.a_runner_out_of_memory_is_ended(),
        cluster.a_runner_out_of_memory_starts_again(),
        cluster.a_runner_carries_on_from_its_work_folder(),
        cluster.a_disk_outlasts_its_runners_until_it_is_forgotten(),
        cluster.a_runner_without_its_image_is_ended(),
        cluster.a_runner_with_no_room_is_ended(),
        cluster.a_runner_deleted_by_hand_is_ended(),
        cluster.a_runner_is_shut_in(),
    );
    watching.abort();
    cluster
        .runners_that_end_while_no_one_watches_are_told()
        .await;
}

/// What the server was told, by runner.
#[derive(Clone, Default)]
struct Told(Arc<Mutex<HashMap<Runner, Vec<String>>>>, Crowded);

type Crowded = Arc<Mutex<HashSet<Runner>>>;

impl Ended for Told {
    async fn ended(&self, runner: &Runner, why: &str) -> api::Result<()> {
        let mut told = self.0.lock().unwrap();
        told.entry(runner.clone()).or_default().push(why.into());
        Ok(())
    }

    async fn crowded(&self, runner: &Runner) -> api::Result<()> {
        self.1.lock().unwrap().insert(runner.clone());
        Ok(())
    }
}

struct Cluster {
    admin: Client,
    /// The server's identity.
    as_server: Client,
    settings: Settings,
    operator: Operator,
    told: Told,
}

impl Cluster {
    /// Watch runners' pods, as the server would.
    fn watch(&self) -> JoinHandle<()> {
        let settings = self.settings.clone();
        let (_, watching) = Operator::new(self.as_server.clone(), settings, self.told.clone());
        tokio::spawn(watching)
    }

    fn pods(&self) -> Api<Pod> {
        Api::namespaced(self.admin.clone(), &self.settings.namespace)
    }

    /// An operator that starts runners with other settings.
    fn starting(&self, change: impl FnOnce(&mut Settings)) -> Operator {
        let mut settings = self.settings.clone();
        change(&mut settings);
        Operator::new(self.as_server.clone(), settings, self.told.clone()).0
    }

    async fn start(&self, attempt: i64) -> Runner {
        let runner = fresh(attempt);
        self.operator.start(&runner, &run(&runner)).await.unwrap();
        runner
    }

    fn disks(&self) -> Api<PersistentVolumeClaim> {
        Api::namespaced(self.admin.clone(), &self.settings.namespace)
    }

    async fn logs(&self, runner: &Runner) -> String {
        let name = api::pod::name(runner);
        let logs = self.pods().logs(&name, &LogParams::default()).await;
        logs.unwrap().trim().into()
    }

    /// What the operator told the server of `runner`, once it has.
    async fn why(&self, runner: &Runner) -> String {
        let told = until("the server to be told", || async {
            self.told
                .0
                .lock()
                .unwrap()
                .get(runner)
                .map(|t| t[0].clone())
        });
        told.await
    }

    async fn pod(&self, runner: &Runner) -> Option<Pod> {
        self.pods().get_opt(&api::pod::name(runner)).await.unwrap()
    }

    async fn until_running(&self, runner: &Runner) {
        until("the runner to run", || async {
            let pod = self.pod(runner).await?;
            let phase = pod.status?.phase?;
            (phase == "Running").then_some(())
        })
        .await;
    }

    async fn until_gone(&self, runner: &Runner) {
        until("the pod to be gone", || async {
            self.pod(runner).await.is_none().then_some(())
        })
        .await;
    }

    /// Delete what an earlier test left, and wait while the operator lets
    /// it go.
    async fn clear(&self) {
        let all = ListParams::default();
        let deleted = self
            .pods()
            .delete_collection(&DeleteParams::default(), &all)
            .await;
        deleted.unwrap();
        let disks = self
            .disks()
            .delete_collection(&DeleteParams::default(), &all)
            .await;
        disks.unwrap();
        until("the last test's pods to go", || async {
            self.pods()
                .list(&all)
                .await
                .unwrap()
                .items
                .is_empty()
                .then_some(())
        })
        .await;
    }

    async fn a_run_starts_once_and_ends(&self) {
        let runner = fresh(DONE);
        let run = run(&runner);
        let (one, two) = tokio::join!(
            self.operator.start(&runner, &run),
            self.operator.start(&runner, &run)
        );
        one.unwrap();
        two.unwrap();
        self.operator.start(&runner, &run).await.unwrap();
        let label = format!("{RUN_LABEL}={}", runner.run);
        let pods = self
            .pods()
            .list(&ListParams::default().labels(&label))
            .await;
        assert_eq!(pods.unwrap().items.len(), 1);
        assert_eq!(
            self.why(&runner).await,
            "Its runner exited before the run was over."
        );
        // Let go of once the server knows, kept a while for its logs, then
        // cleaned up.
        until("the pod to be let go of", || async {
            let finalizers = self.pod(&runner).await?.metadata.finalizers;
            (!finalizers.unwrap_or_default().contains(&FINALIZER.into())).then_some(())
        })
        .await;
        self.until_gone(&runner).await;
    }

    async fn a_runner_is_stopped(&self) {
        let runner = self.start(SLEEPS).await;
        self.until_running(&runner).await;
        self.operator.stop(&runner).await.unwrap();
        assert_eq!(self.why(&runner).await, "It was stopped.");
        self.until_gone(&runner).await;
        self.operator
            .stop(&runner)
            .await
            .expect("stopping again is fine");
        let never = fresh(SLEEPS);
        self.operator
            .stop(&never)
            .await
            .expect("so is stopping none");
    }

    async fn a_runner_that_keeps_failing_is_ended(&self) {
        let runner = self.start(FAILS).await;
        assert_eq!(
            self.why(&runner).await,
            "It failed 3 times; the last time it exited with code 3."
        );
        self.until_gone(&runner).await;
    }

    async fn a_runner_out_of_memory_is_ended(&self) {
        let runner = self.start(ALWAYS_EATS_MEMORY).await;
        let why = self.why(&runner).await;
        let memory = &self.settings.memory;
        assert_eq!(
            why,
            format!("It failed 3 times; the last time it ran out of memory (it may use {memory}).")
        );
        self.until_gone(&runner).await;
    }

    /// Running out of memory once costs nothing in the work folder.
    async fn a_runner_out_of_memory_starts_again(&self) {
        let runner = self.start(EATS_MEMORY).await;
        // Kubernetes forgets the last failure once the pod is done, so look
        // while it runs again.
        until("it to run again after running out of memory", || async {
            let pod = self.pod(&runner).await?;
            let container = pod.status?.container_statuses?.into_iter().next()?;
            let last = container.last_state?.terminated?;
            let running = container.state?.running.is_some();
            (running && last.reason.as_deref() == Some("OOMKilled")).then_some(())
        })
        .await;
        let why = self.why(&runner).await;
        assert_eq!(why, "Its runner exited before the run was over.");
        let name = api::pod::name(&runner);
        let logs = self
            .pods()
            .logs(&name, &LogParams::default())
            .await
            .unwrap();
        assert_eq!(logs.trim(), "the work folder was kept");
    }

    async fn a_runner_carries_on_from_its_work_folder(&self) {
        let runner = self.start(FAILS_TWICE).await;
        let why = self.why(&runner).await;
        assert_eq!(why, "Its runner exited before the run was over.");
        let pod = self.pod(&runner).await.unwrap();
        let status = pod.status.unwrap();
        assert_eq!(status.phase.as_deref(), Some("Succeeded"));
        assert_eq!(status.container_statuses.unwrap()[0].restart_count, 2);
    }

    /// The next runner of a run finds what the last one left, until the disk
    /// is deleted. Then it gets a new one, even if it starts at once.
    async fn a_disk_outlasts_its_runners_until_it_is_forgotten(&self) {
        let left = self.start(LEAVES).await;
        let finds = Runner {
            attempt: FINDS,
            ..left.clone()
        };
        let again = async || {
            self.operator.stop(&finds).await.unwrap();
            self.until_gone(&finds).await;
            self.told.0.lock().unwrap().remove(&finds);
            self.operator.start(&finds, &run(&finds)).await.unwrap();
            self.why(&finds).await;
            self.logs(&finds).await
        };
        self.why(&left).await;
        assert_eq!(self.logs(&left).await, "the disk holds nothing");
        self.until_gone(&left).await;
        assert_eq!(again().await, "the disk holds what was left");

        // The finished pods that hold the disk go before it.
        self.operator.forget(&left.run).await.unwrap();
        assert_eq!(again().await, "the disk holds nothing");
        self.operator.forget(&left.run).await.unwrap();
        until("the disk to be gone", || async {
            let disk = self.disks().get_opt(&disk_name(&left.run)).await;
            disk.unwrap().is_none().then_some(())
        })
        .await;
        let twice = self.operator.forget(&left.run).await;
        twice.expect("forgetting again is fine");
    }

    async fn a_runner_without_its_image_is_ended(&self) {
        let missing = "grateful-next-operator-standin-missing:1";
        let operator = self.starting(|s| s.image = missing.into());
        let runner = fresh(DONE);
        operator.start(&runner, &run(&runner)).await.unwrap();
        let why = self.why(&runner).await;
        assert_eq!(
            why,
            format!("The runner's image {missing} could not be pulled within 20 seconds.")
        );
        self.until_gone(&runner).await;
    }

    async fn a_runner_with_no_room_is_ended(&self) {
        let operator = self.starting(|s| s.memory = "70Gi".into());
        let runner = fresh(DONE);
        operator.start(&runner, &run(&runner)).await.unwrap();

        // While that waits, the runners' quota has no room for another as
        // big. It cannot start, but the server's check at start still
        // passes: a full quota says nothing of how runners are set up.
        let operator = self.starting(|s| s.memory = "20Gi".into());
        operator
            .check()
            .await
            .expect("a full quota passes the check");
        let too_big = fresh(DONE);
        let error = operator.start(&too_big, &run(&too_big)).await.unwrap_err();
        assert!(error.is::<NoRoom>(), "{error:#}");

        let why = self.why(&runner).await;
        let crowded = self.told.1.lock().unwrap().contains(&runner);
        assert!(crowded, "the server could have made room");
        assert!(
            why.starts_with(
                "No machine had room for it within 20 seconds: 0/1 nodes are available"
            ) && why.ends_with("Insufficient memory."),
            "{why}"
        );
        self.until_gone(&runner).await;

        // Nor can one in a runtime class the cluster does not have.
        let operator = self.starting(|s| s.runtime_class = Some("missing".into()));
        let error = operator.check().await.unwrap_err();
        assert!(
            format!("{error:#}").contains("RuntimeClass \"missing\" not found"),
            "{error:#}"
        );
        let elsewhere = fresh(DONE);
        let error = operator
            .start(&elsewhere, &run(&elsewhere))
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("Kubernetes would not start it")
        );
    }

    async fn a_runner_deleted_by_hand_is_ended(&self) {
        let runner = self.start(SLEEPS).await;
        self.until_running(&runner).await;
        let name = api::pod::name(&runner);
        self.pods()
            .delete(&name, &DeleteParams::default())
            .await
            .unwrap();
        assert_eq!(self.why(&runner).await, "Its pod was deleted.");
        self.until_gone(&runner).await;
    }

    /// What a runner can reach and do, from inside, against the same checks
    /// from a pod outside every network policy, so that each "no" means
    /// something.
    async fn a_runner_is_shut_in(&self) {
        // There are no secrets in the runners' namespace to take.
        let secrets: Api<Secret> = Api::namespaced(self.admin.clone(), &self.settings.namespace);
        let secrets = secrets.list(&ListParams::default()).await.unwrap();
        assert!(secrets.items.is_empty());
        let outside = self.outside().await;
        let runner = self.start(PROBES).await;
        assert_eq!(
            self.why(&runner).await,
            "Its runner exited before the run was over."
        );
        let name = api::pod::name(&runner);
        let logs = self
            .pods()
            .logs(&name, &LogParams::default())
            .await
            .unwrap();
        let inside = probe(&logs);
        eprintln!("inside a runner:\n{logs}\noutside:\n{outside:#?}");

        assert_eq!(inside["uid"], "10001");
        assert_eq!(inside["rootfs"], "no");
        assert_eq!((&*inside["work"], &*inside["tmp"]), ("yes", "yes"));
        assert_eq!(inside["default-token"], "no");
        assert_eq!(inside["token-file"], "yes");
        let names: BTreeSet<_> = inside["env"].split_whitespace().collect();
        let given = [
            "GRATEFUL_RUN",
            "GRATEFUL_SERVER",
            "GRATEFUL_TOKEN_FILE",
            "GRATEFUL_WORK",
        ];
        let grateful: BTreeSet<_> = names
            .iter()
            .copied()
            .filter(|n| n.starts_with("GRATEFUL"))
            .collect();
        assert_eq!(grateful, BTreeSet::from(given));
        for name in names {
            let known = name.starts_with("GRATEFUL_")
                || name.starts_with("KUBERNETES_")
                || ["HOME", "HOSTNAME", "PATH", "PWD", "SHLVL"].contains(&name);
            assert!(known, "a runner has {name}");
        }
        assert_eq!((&*inside["server"], &*inside["internet"]), ("yes", "yes"));
        for blocked in ["apiserver", "postgres", "other-pod", "metadata"] {
            assert_eq!(inside[blocked], "no", "a runner reaches {blocked}");
        }
        assert_eq!((&*outside["uid"], &*outside["rootfs"]), ("0", "yes"));
        for open in ["apiserver", "other-pod", "metadata", "internet"] {
            assert_eq!(outside[open], "yes", "the check for {open} never says yes");
        }
        // Only the server's own pods reach the database.
        assert_eq!(outside["postgres"], "no");
        let account = format!(
            "system:serviceaccount:{}:{}",
            self.settings.namespace, self.settings.account
        );
        assert_eq!(
            inside["whoami"],
            format!("review=201 authenticated=True user={account} pod={name} api=401")
        );
    }

    /// The probe's findings from outside: a pod in a namespace of its own,
    /// beside a stand-in metadata server on 169.254.169.254.
    async fn outside(&self) -> HashMap<String, String> {
        let namespaces: Api<Namespace> = Api::all(self.admin.clone());
        // What an earlier test left.
        let _ = namespaces.delete(OUTSIDE, &DeleteParams::default()).await;
        until("the last test's namespace to go", || async {
            namespaces
                .get_opt(OUTSIDE)
                .await
                .unwrap()
                .is_none()
                .then_some(())
        })
        .await;
        let namespace = serde_json::from_value(json!({"metadata": {"name": OUTSIDE}})).unwrap();
        namespaces
            .create(&PostParams::default(), &namespace)
            .await
            .unwrap();
        let pods: Api<Pod> = Api::namespaced(self.admin.clone(), OUTSIDE);
        let metadata = json!({
            "metadata": {"name": "metadata"},
            "spec": {
                "hostNetwork": true,
                "containers": [{
                    "name": "metadata",
                    "image": self.settings.image,
                    "command": ["sh", "-c", "ip addr add 169.254.169.254/32 dev lo; \
                        while true; do nc -l -p 80 -e true; done"],
                    "securityContext": {"runAsUser": 0, "capabilities": {"add": ["NET_ADMIN"]}},
                }],
            },
        });
        let image = &self.settings.image;
        let prober = json!({
            "metadata": {"name": "outside-5"},
            "spec": {
                "restartPolicy": "Never",
                "containers": [{
                    "name": "probe",
                    "image": image,
                    "command": ["sh", "-c", "sleep 2; runner pod"],
                    "env": [
                        {"name": "GRATEFUL_SERVER", "value": self.settings.server_url},
                        {"name": "GRATEFUL_RUN", "value": "outside"},
                        {"name": "GRATEFUL_TOKEN_FILE", "value": "/var/run/secrets/kubernetes.io/serviceaccount/token"},
                        {"name": "GRATEFUL_WORK", "value": "/tmp"},
                    ],
                }],
            },
        });
        let create = |pod| async {
            let pod = serde_json::from_value(pod).unwrap();
            pods.create(&PostParams::default(), &pod).await.unwrap();
        };
        create(metadata).await;
        until("the metadata server", || async {
            let pod = pods.get("metadata").await.ok()?;
            (pod.status?.phase? == "Running").then_some(())
        })
        .await;
        create(prober).await;
        until("the outside probe to finish", || async {
            let pod = pods.get("outside-5").await.ok()?;
            (pod.status?.phase? == "Succeeded").then_some(())
        })
        .await;
        let logs = pods.logs("outside-5", &LogParams::default()).await.unwrap();
        namespaces
            .delete(OUTSIDE, &DeleteParams::default())
            .await
            .unwrap();
        probe(&logs)
    }

    async fn runners_that_end_while_no_one_watches_are_told(&self) {
        let deleted = self.start(SLEEPS).await;
        let finished = self.start(DONE).await;
        self.until_running(&deleted).await;
        let name = api::pod::name(&deleted);
        self.pods()
            .delete(&name, &DeleteParams::default())
            .await
            .unwrap();
        let phase = |runner, phase| async move {
            until("the runner to stop", || async {
                let pod = self.pod(runner).await?;
                (pod.status?.phase? == phase).then_some(())
            })
            .await
        };
        phase(&finished, "Succeeded").await;
        // Kubernetes holds the deleted pod, its container stopped, until the
        // server knows.
        phase(&deleted, "Failed").await;
        let held = self.pod(&deleted).await.expect("the deleted pod is held");
        assert!(held.metadata.deletion_timestamp.is_some());
        assert!(self.told.0.lock().unwrap().get(&deleted).is_none());

        let watching = self.watch();
        assert_eq!(self.why(&deleted).await, "Its pod was deleted.");
        assert_eq!(
            self.why(&finished).await,
            "Its runner exited before the run was over."
        );
        self.until_gone(&deleted).await;
        self.until_gone(&finished).await;
        watching.abort();
    }
}

async fn client(path: &std::ffi::OsStr, as_server: bool) -> Client {
    let kubeconfig = Kubeconfig::read_from(path).expect("a kubeconfig");
    let options = KubeConfigOptions {
        context: Some(CONTEXT.into()),
        ..KubeConfigOptions::default()
    };
    let mut config = Config::from_custom_kubeconfig(kubeconfig, &options)
        .await
        .expect("the Kind cluster's context");
    if as_server {
        config.auth_info.impersonate =
            Some(format!("system:serviceaccount:{SERVER_NAMESPACE}:{SERVER}"));
        config.auth_info.impersonate_groups = Some(vec![
            "system:serviceaccounts".into(),
            format!("system:serviceaccounts:{SERVER_NAMESPACE}"),
            "system:authenticated".into(),
        ]);
    }
    Client::try_from(config).unwrap()
}

/// The settings the chart gave the server, with runners made small, quick
/// to give up and quick to clean up.
async fn settings(admin: &Client) -> Settings {
    let deployments: Api<Deployment> = Api::namespaced(admin.clone(), SERVER_NAMESPACE);
    let server = deployments.get(SERVER).await.expect("the chart's server");
    let container = server
        .spec
        .unwrap()
        .template
        .spec
        .unwrap()
        .containers
        .remove(0);
    let env: HashMap<_, _> = container
        .env
        .unwrap_or_default()
        .into_iter()
        .filter_map(|e| Some((e.name, e.value?)))
        .collect();
    let var = |name: &str| env.get(name).cloned().unwrap();
    Settings {
        namespace: var("GRATEFUL_NAMESPACE"),
        image: var("GRATEFUL_RUNNER_IMAGE"),
        account: var("GRATEFUL_RUNNER_ACCOUNT"),
        server_url: var("GRATEFUL_SERVER_URL"),
        runtime_class: None,
        cpu: "200m".into(),
        cpu_request: "50m".into(),
        memory: "64Mi".into(),
        disk: "100Mi".into(),
        storage_class: None,
        tmp: "100Mi".into(),
        restarts: 2,
        start_limit: Duration::from_secs(20),
        deadline: Duration::from_secs(600),
        keep: Duration::from_secs(5),
    }
}

/// A runner of a new run.
fn fresh(attempt: i64) -> Runner {
    Runner {
        run: uuid::Uuid::now_v7().to_string(),
        attempt,
    }
}

fn run(runner: &Runner) -> Run {
    Run {
        id: runner.run.clone(),
        title: "test".into(),
        repo: "https://example.com/repo".into(),
        branch: "main".into(),
        model: "gpt-5".into(),
        effort: None,
        status: Status::Running,
        asks: None,
        problem: None,
        commands: Vec::new(),
        subagent_names: Default::default(),
        updated_at: 0,
    }
}

/// The probe's "name value" lines.
fn probe(logs: &str) -> HashMap<String, String> {
    logs.lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(name, value)| (name.into(), value.trim().into()))
        .collect()
}

/// `check`'s answer, once it has one.
async fn until<T, F: Future<Output = Option<T>>>(what: &str, mut check: impl FnMut() -> F) -> T {
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        if let Some(done) = check().await {
            return done;
        }
        assert!(Instant::now() < deadline, "waited too long for {what}");
        sleep(Duration::from_millis(500)).await;
    }
}
