//! Runners as pods: the server's [`Launcher`] in a cluster.
//!
//! The server's database is the truth about runs, so there is no resource of
//! our own: each runner is one plain pod, named by [`api::pod::name`], and
//! the operator follows them to tell the server, through [`Ended`], when one
//! is gone for good and why, or has no machine to run on.
//!
//! - Each run has a disk, a volume claim made with its first runner. Every
//!   later runner finds the files on it as they were left. It goes when the
//!   server says so ([`Launcher::forget`]).
//! - Each pod carries [`FINALIZER`] until the server has been told it ended.
//!   So Kubernetes keeps even a pod deleted while no server was watching,
//!   and the next one to watch still tells.
//! - A container that exits with 0 is done. Any other exit starts it again,
//!   up to [`Settings::restarts`] times, on the same work folder.
//! - Every copy of the server may watch: telling the server is safe to
//!   repeat, and they all reach the same verdict from the same pod.
//! - A finished pod is kept for [`Settings::keep`], for its logs.

mod pod;
pub mod status;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use api::{Ended, Launcher, NoRoom, Run, Runner};
use futures_util::StreamExt;
use k8s_openapi::api::core::v1::{PersistentVolumeClaim, Pod};
use k8s_openapi::jiff::Timestamp;
use kube::api::{DeleteParams, ListParams, Patch, PatchParams, PostParams};
use kube::runtime::controller::{self, Action, Controller};
use kube::runtime::watcher;
use kube::{Api, Client, ResourceExt};
use serde_json::json;
use tokio::time::Instant;

pub use pod::{disk, disk_name, pod};
use status::{Limits, State};

/// Every runner's pod has this label, with [`NAME`].
pub const LABEL: &str = "app.kubernetes.io/name";
pub const NAME: &str = "grateful-runner";
/// The label with the pod's run.
pub const RUN_LABEL: &str = "gratefulagents.dev/run";
/// Held on a pod until the server has been told it ended.
pub const FINALIZER: &str = "gratefulagents.dev/tell-server";
/// The annotation with why a pod ended, once that is settled.
pub const ENDED: &str = "gratefulagents.dev/ended";

/// How often to look at a pod that seems fine, in case a change was missed.
const RESYNC: Duration = Duration::from_secs(300);
/// How often to tell the server that a pod still has no machine.
const CROWDED: Duration = Duration::from_secs(10);
/// How long a start waits for the run's last disk to be gone, if that is
/// still being deleted.
const DISK_GONE: Duration = Duration::from_secs(20);

/// What the launcher needs, from the server's environment.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The namespace runners run in, `GRATEFUL_NAMESPACE`.
    pub namespace: String,
    /// The runner's image, `GRATEFUL_RUNNER_IMAGE`.
    pub image: String,
    /// The runners' service account, `GRATEFUL_RUNNER_ACCOUNT`.
    pub account: String,
    /// The server's address as pods reach it, `GRATEFUL_SERVER_URL`.
    pub server_url: String,
    /// A runtime class to run pods with, such as gVisor's,
    /// `GRATEFUL_RUNTIME_CLASS`.
    pub runtime_class: Option<String>,
    /// The CPU a runner may use, `GRATEFUL_RUNNER_CPU`, and how much of it is
    /// set aside for it, `GRATEFUL_RUNNER_CPU_REQUEST`: agents mostly wait.
    pub cpu: String,
    pub cpu_request: String,
    /// The memory a runner has, `GRATEFUL_RUNNER_MEMORY`.
    pub memory: String,
    /// The size of each run's disk, which holds its work,
    /// `GRATEFUL_RUNNER_DISK`.
    pub disk: String,
    /// The storage class of those disks, `GRATEFUL_RUNNER_STORAGE_CLASS`.
    /// The cluster's default if none.
    pub storage_class: Option<String>,
    /// The room a runner has on its machine for temporary files and logs,
    /// which go with its pod, `GRATEFUL_RUNNER_TMP`.
    pub tmp: String,
    /// How many times a runner's container may be started again after it
    /// failed.
    pub restarts: i32,
    /// How long a runner may take to start.
    pub start_limit: Duration,
    /// The longest a runner's pod may run.
    pub deadline: Duration,
    /// How long a finished pod is kept.
    pub keep: Duration,
}

impl Settings {
    pub fn from_env() -> Result<Self> {
        Self::from_vars(|name| std::env::var(name).ok())
    }

    fn from_vars(var: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let var = |name: &str| var(name).filter(|v| !v.trim().is_empty());
        let needed = |name: &str| var(name).with_context(|| format!("{name} is not set"));
        let or = |name: &str, default: &str| var(name).unwrap_or_else(|| default.into());
        let server_url = needed("GRATEFUL_SERVER_URL")?;
        if !server_url.starts_with("http://") && !server_url.starts_with("https://") {
            bail!("GRATEFUL_SERVER_URL must start with http:// or https://");
        }
        Ok(Self {
            namespace: needed("GRATEFUL_NAMESPACE")?,
            image: needed("GRATEFUL_RUNNER_IMAGE")?,
            account: or("GRATEFUL_RUNNER_ACCOUNT", "grateful-runner"),
            server_url,
            runtime_class: var("GRATEFUL_RUNTIME_CLASS"),
            cpu: or("GRATEFUL_RUNNER_CPU", "2"),
            cpu_request: or("GRATEFUL_RUNNER_CPU_REQUEST", "500m"),
            memory: or("GRATEFUL_RUNNER_MEMORY", "4Gi"),
            disk: or("GRATEFUL_RUNNER_DISK", "20Gi"),
            storage_class: var("GRATEFUL_RUNNER_STORAGE_CLASS"),
            tmp: or("GRATEFUL_RUNNER_TMP", "5Gi"),
            restarts: 3,
            // Room for a slow first pull of the runner's large image.
            start_limit: Duration::from_secs(10 * 60),
            deadline: api::pod::LIFE,
            keep: Duration::from_secs(3600),
        })
    }

    fn limits(&self) -> Limits {
        Limits {
            restarts: self.restarts,
            start: self.start_limit,
        }
    }
}

/// Starts runners as pods, and watches them.
#[derive(Clone)]
pub struct Operator {
    pods: Api<Pod>,
    disks: Api<PersistentVolumeClaim>,
    settings: Arc<Settings>,
}

impl Operator {
    /// The launcher, and what has to run beside it for as long as it is
    /// used: following every runner's pod, to tell `ended` of each that is
    /// gone for good. That starts by looking at every pod there is, so
    /// nothing that ended while no server was watching is missed.
    pub fn new<E: Ended>(
        client: Client,
        settings: Settings,
        ended: E,
    ) -> (Self, impl Future<Output = ()> + Send + 'static) {
        let operator = Self {
            pods: Api::namespaced(client.clone(), &settings.namespace),
            disks: Api::namespaced(client, &settings.namespace),
            settings: Arc::new(settings),
        };
        let watching = operator.clone().watch(Arc::new(ended));
        (operator, watching)
    }

    /// Ask Kubernetes, without making them, whether a runner's pod and disk
    /// would be let in: the namespace, account, runtime class, and the rules
    /// the namespace enforces. A quota used up just now passes: it says
    /// nothing about whether runners can run at all.
    pub async fn check(&self) -> Result<()> {
        let runner = Runner {
            run: "00000000-0000-0000-0000-000000000000".into(),
            attempt: 0,
        };
        let (pod, params) = (
            pod(&runner, &self.settings),
            PostParams {
                dry_run: true,
                ..PostParams::default()
            },
        );
        let disk = disk(&runner.run, &self.settings);
        let checked = [
            (
                "pod",
                retried(|| self.pods.create(&params, &pod)).await.err(),
            ),
            (
                "disk",
                retried(|| self.disks.create(&params, &disk)).await.err(),
            ),
        ];
        for (what, error) in checked {
            if let Some(error) = error.filter(|error| !no_room(error)) {
                let namespace = &self.settings.namespace;
                return Err(error).with_context(|| {
                    format!("Kubernetes would not let a runner's {what} into {namespace}")
                });
            }
        }
        Ok(())
    }

    /// Make the disk of the run with the id `run`, unless it has one.
    async fn make_disk(&self, run: &str) -> Result<()> {
        let (name, disk) = (disk_name(run), disk(run, &self.settings));
        let params = PostParams::default();
        let deadline = Instant::now() + DISK_GONE;
        loop {
            match retried(|| self.disks.create(&params, &disk)).await {
                Ok(_) => return Ok(()),
                // It has one.
                Err(error) if code(&error) == Some(409) => {}
                Err(error) if no_room(&error) => bail!(
                    "There is no room for another run's disk now: the runners' quota is used up."
                ),
                Err(kube::Error::Api(status)) => {
                    bail!("Kubernetes would not make its disk: {}", status.message)
                }
                Err(error) => bail!("Kubernetes could not be reached to make its disk: {error}"),
            }
            // One that is being deleted takes no more pods.
            let made = retried(|| self.disks.get_opt(&name)).await?;
            if made.is_some_and(|disk| disk.metadata.deletion_timestamp.is_none()) {
                return Ok(());
            }
            if Instant::now() > deadline {
                bail!("Its last disk is still being deleted. Try again in a moment.");
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    async fn watch<E: Ended>(self, ended: Arc<E>) {
        let pods = watcher::Config::default().labels(&format!("{LABEL}={NAME}"));
        let api = self.pods.clone();
        let context = Arc::new(Context {
            operator: self,
            ended,
        });
        Controller::new(api, pods)
            .run(reconcile, retry, context)
            .for_each(|done| async move {
                // `retry` tells of failures to act on a pod, and a pod gone
                // before its turn came is no failure.
                use controller::Error::{QueueError, RunnerError};
                if let Err(error @ (QueueError(_) | RunnerError(_))) = done {
                    tracing::warn!("watching runners: {error}");
                }
            })
            .await;
    }

    async fn delete(&self, name: &str) -> kube::Result<()> {
        let deleted = self.pods.delete(name, &DeleteParams::default()).await;
        gone_is_fine(deleted.map(|_| ()))
    }

    /// Settle why the pod ended, for whoever looks next.
    async fn settle(&self, name: &str, why: &str) -> kube::Result<()> {
        let patch = Patch::Merge(json!({"metadata": {"annotations": {ENDED: why}}}));
        let patched = self.pods.patch(name, &PatchParams::default(), &patch).await;
        gone_is_fine(patched.map(|_| ()))
    }

    /// Let Kubernetes remove the pod once it is deleted: the server knows.
    async fn release(&self, pod: &Pod) -> kube::Result<()> {
        let name = pod.metadata.name.as_deref().unwrap_or_default();
        let finalizers = pod.metadata.finalizers.clone().unwrap_or_default();
        let kept: Vec<_> = finalizers.iter().filter(|f| *f != FINALIZER).collect();
        // Only if no one changed them in the meantime.
        let patch = json!([
            {"op": "test", "path": "/metadata/finalizers", "value": finalizers},
            {"op": "replace", "path": "/metadata/finalizers", "value": kept},
        ]);
        let patch = Patch::Json::<()>(serde_json::from_value(patch).expect("a JSON patch"));
        match self.pods.patch(name, &PatchParams::default(), &patch).await {
            // Changed since: the next look decides again.
            Err(error) if matches!(code(&error), Some(409 | 422)) => Ok(()),
            patched => gone_is_fine(patched.map(|_| ())),
        }
    }
}

impl Launcher for Operator {
    async fn start(&self, runner: &Runner, _: &Run) -> Result<()> {
        self.make_disk(&runner.run).await?;
        let (pod, params) = (pod(runner, &self.settings), PostParams::default());
        match retried(|| self.pods.create(&params, &pod)).await {
            Ok(_) => Ok(()),
            // The same runner, started before.
            Err(error) if code(&error) == Some(409) => Ok(()),
            Err(error) if no_room(&error) => bail!(NoRoom),
            Err(kube::Error::Api(status)) => {
                bail!("Kubernetes would not start it: {}", status.message)
            }
            Err(error) => bail!("Kubernetes could not be reached to start it: {error}"),
        }
    }

    async fn stop(&self, runner: &Runner) -> Result<()> {
        let name = api::pod::name(runner);
        let stop = || async {
            self.settle(&name, "It was stopped.").await?;
            self.delete(&name).await
        };
        Ok(retried(stop).await?)
    }

    /// A pod that still has the disk, even a finished one, keeps it, so the
    /// run's pods are deleted first.
    async fn forget(&self, run: &str) -> Result<()> {
        let name = disk_name(run);
        let pods = ListParams::default().labels(&format!("{LABEL}={NAME},{RUN_LABEL}={run}"));
        let forget = || async {
            for pod in self.pods.list_metadata(&pods).await?.items {
                self.delete(&pod.name_any()).await?;
            }
            let deleted = self.disks.delete(&name, &DeleteParams::default()).await;
            gone_is_fine(deleted.map(|_| ()))
        };
        Ok(retried(forget).await?)
    }
}

struct Context<E> {
    operator: Operator,
    ended: Arc<E>,
}

#[derive(Debug)]
struct Error(String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl From<kube::Error> for Error {
    fn from(error: kube::Error) -> Self {
        Self(format!("Kubernetes: {error}"))
    }
}

/// Act on what a runner's pod's status means now.
async fn reconcile<E: Ended>(pod: Arc<Pod>, context: Arc<Context<E>>) -> Result<Action, Error> {
    let name = pod.metadata.name.as_deref().unwrap_or_default();
    let Some(runner) = api::pod::runner(name) else {
        return Ok(Action::await_change());
    };
    let operator = &context.operator;
    let settings = &operator.settings;
    let now = Timestamp::now();
    let (why, stop) = match status::state(&pod, &settings.limits(), now) {
        State::Going { again } => {
            let mut again = again.map_or(RESYNC, |a| a.min(RESYNC));
            if status::crowded(&pod) {
                if let Err(error) = context.ended.crowded(&runner).await {
                    tracing::warn!("telling the server there is no room for {name}: {error}");
                }
                again = again.min(CROWDED);
            }
            return Ok(Action::requeue(again));
        }
        State::Gone { why, stop } => (why, stop),
    };
    let told = !pod.finalizers().iter().any(|f| f == FINALIZER);
    if !told && !pod.annotations().contains_key(ENDED) {
        operator.settle(name, &why).await?;
    }
    if stop {
        operator.delete(name).await?;
    }
    if !told {
        if let Err(error) = context.ended.ended(&runner, &why).await {
            // By the contract, any other answer would be the same each time.
            if error.code.is_transient() || error.code == api::Code::Internal {
                return Err(Error(format!("telling the server it ended: {error}")));
            }
            tracing::warn!("the server would not hear that {name} ended: {error}");
        }
        operator.release(&pod).await?;
    }
    if stop || pod.metadata.deletion_timestamp.is_some() || !status::finished(&pod) {
        return Ok(Action::await_change());
    }
    let finished = status::finished_at(&pod).unwrap_or(now);
    let age = now.duration_since(finished).unsigned_abs();
    if age < settings.keep {
        return Ok(Action::requeue(settings.keep - age));
    }
    operator.delete(name).await?;
    Ok(Action::await_change())
}

fn retry<E>(pod: Arc<Pod>, error: &Error, _: Arc<Context<E>>) -> Action {
    let name = pod.metadata.name.as_deref().unwrap_or_default();
    tracing::warn!("runner pod {name}: {error}");
    Action::requeue(Duration::from_secs(10))
}

/// `call`, tried again while Kubernetes is busy or unreachable, for no
/// more than 40 seconds in all: the server gives a launcher's call 60, and
/// a failed start interrupts the run.
async fn retried<T, F>(call: impl Fn() -> F) -> kube::Result<T>
where
    F: Future<Output = kube::Result<T>>,
{
    const EACH: Duration = Duration::from_secs(10);
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut wait = Duration::from_millis(500);
    loop {
        let done = tokio::time::timeout(EACH, call())
            .await
            .unwrap_or_else(|_| {
                let late = std::io::Error::new(std::io::ErrorKind::TimedOut, "no answer in time");
                Err(kube::Error::Service(late.into()))
            });
        match done {
            Err(error) if transient(&error) && Instant::now() + wait < deadline => {
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(5));
            }
            done => return done,
        }
    }
}

fn transient(error: &kube::Error) -> bool {
    match error {
        kube::Error::Api(status) => status.code == 429 || status.code >= 500,
        kube::Error::HyperError(_) | kube::Error::Service(_) => true,
        _ => false,
    }
}

/// Whether Kubernetes refused a pod because the runners' quota is used up.
fn no_room(error: &kube::Error) -> bool {
    matches!(error, kube::Error::Api(status) if status.message.contains("exceeded quota"))
}

fn gone_is_fine(done: kube::Result<()>) -> kube::Result<()> {
    match done {
        Err(error) if code(&error) == Some(404) => Ok(()),
        done => done,
    }
}

fn code(error: &kube::Error) -> Option<u16> {
    match error {
        kube::Error::Api(status) => Some(status.code),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;

    use super::*;

    pub fn settings() -> Settings {
        Settings {
            namespace: "grateful-runners".into(),
            image: "grateful-runner:1".into(),
            account: "grateful-runner".into(),
            server_url: "http://grateful-server.grateful:8080".into(),
            runtime_class: None,
            cpu: "1".into(),
            cpu_request: "100m".into(),
            memory: "1Gi".into(),
            disk: "1Gi".into(),
            storage_class: None,
            tmp: "2Gi".into(),
            restarts: 3,
            start_limit: Duration::from_secs(60),
            deadline: Duration::from_secs(3600),
            keep: Duration::from_secs(60),
        }
    }

    #[test]
    fn settings_come_from_the_environment() {
        let read = |vars: &[(&str, &str)]| {
            let vars: HashMap<String, String> = vars
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            Settings::from_vars(|name| vars.get(name).cloned())
        };
        let needed = [
            ("GRATEFUL_NAMESPACE", "runners"),
            ("GRATEFUL_RUNNER_IMAGE", "grateful-runner:1"),
            ("GRATEFUL_SERVER_URL", "http://server:8080"),
        ];
        let settings = read(&needed).unwrap();
        assert_eq!(settings.account, "grateful-runner");
        assert_eq!((&*settings.memory, settings.runtime_class), ("4Gi", None));
        let more = [&needed[..], &[("GRATEFUL_RUNTIME_CLASS", "gvisor")]].concat();
        assert_eq!(
            read(&more).unwrap().runtime_class.as_deref(),
            Some("gvisor")
        );
        let error = read(&needed[1..]).unwrap_err();
        assert_eq!(error.to_string(), "GRATEFUL_NAMESPACE is not set");
        let bad = [&needed[..2], &[("GRATEFUL_SERVER_URL", "server:8080")]].concat();
        assert!(read(&bad).is_err());
    }
}
