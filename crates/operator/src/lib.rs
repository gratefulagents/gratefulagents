//! Runners as pods: the server's [`Launcher`] in a cluster.
//!
//! The server's database is the truth about runs, so there is no resource of
//! our own: each runner is one plain pod, named by [`api::pod::name`], and
//! [`Operator::watch`] follows them to tell the server, through [`Ended`],
//! when one is gone for good and why.
//!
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
use api::{Ended, Launcher, Run, Runner};
use futures_util::StreamExt;
use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::jiff::Timestamp;
use kube::api::{DeleteParams, Patch, PatchParams, PostParams};
use kube::runtime::controller::{self, Action, Controller};
use kube::runtime::watcher;
use kube::{Api, Client, ResourceExt};
use serde_json::json;

pub use pod::pod;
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
    /// The disk a runner has for its work, temporary files and logs,
    /// `GRATEFUL_RUNNER_DISK`.
    pub disk: String,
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
            restarts: 3,
            // Room for a slow first pull of the runner's large image.
            start_limit: Duration::from_secs(10 * 60),
            deadline: Duration::from_secs(12 * 3600),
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
    settings: Arc<Settings>,
}

impl Operator {
    pub fn new(client: Client, settings: Settings) -> Self {
        Self {
            pods: Api::namespaced(client, &settings.namespace),
            settings: Arc::new(settings),
        }
    }

    /// An operator for the cluster the server runs in, once Kubernetes has
    /// agreed that it may make runners' pods as they are.
    pub async fn connect(settings: Settings) -> Result<Self> {
        let client = Client::try_default()
            .await
            .context("could not reach Kubernetes")?;
        let operator = Self::new(client, settings);
        operator.check().await?;
        Ok(operator)
    }

    /// Ask Kubernetes, without making it, whether a runner's pod would be
    /// let in: its namespace, account, quota, runtime class, and the rules
    /// the namespace enforces.
    pub async fn check(&self) -> Result<()> {
        let runner = Runner {
            run: "00000000-0000-0000-0000-000000000000".into(),
            attempt: 0,
        };
        let params = PostParams {
            dry_run: true,
            ..PostParams::default()
        };
        let made = self
            .pods
            .create(&params, &pod(&runner, &self.settings))
            .await;
        made.map(|_| ()).with_context(|| {
            let namespace = &self.settings.namespace;
            format!("Kubernetes would not let a runner's pod into {namespace}")
        })
    }

    /// Follow every runner's pod, and tell `ended` of each that is gone for
    /// good. It runs until the task is dropped. The first thing it does is
    /// look at every pod there is, so nothing that ended while no server was
    /// watching is missed.
    pub async fn watch<E: Ended>(&self, ended: Arc<E>) {
        let pods = watcher::Config::default().labels(&format!("{LABEL}={NAME}"));
        let context = Arc::new(Context {
            operator: self.clone(),
            ended,
        });
        Controller::new(self.pods.clone(), pods)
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
        let (pod, params) = (pod(runner, &self.settings), PostParams::default());
        match retried(|| self.pods.create(&params, &pod)).await {
            Ok(_) => Ok(()),
            // The same runner, started before.
            Err(error) if code(&error) == Some(409) => Ok(()),
            Err(kube::Error::Api(status)) if status.message.contains("exceeded quota") => {
                bail!("There is no room for another runner now: the runners' quota is used up.")
            }
            Err(kube::Error::Api(status)) => {
                bail!("Kubernetes would not start it: {}", status.message)
            }
            Err(error) => bail!("Kubernetes could not be reached to start it: {error}"),
        }
    }

    async fn stop(&self, runner: &Runner) -> Result<()> {
        let name = api::pod::name(runner);
        retried(|| self.settle(&name, "It was stopped.")).await?;
        retried(|| self.delete(&name)).await?;
        Ok(())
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
            return Ok(Action::requeue(again.map_or(RESYNC, |a| a.min(RESYNC))));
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

/// `call`, tried again a few times while Kubernetes is busy or unreachable.
async fn retried<T, F>(call: impl Fn() -> F) -> kube::Result<T>
where
    F: Future<Output = kube::Result<T>>,
{
    let mut wait = Duration::from_millis(500);
    for _ in 0..3 {
        match call().await {
            Err(error) if transient(&error) => tokio::time::sleep(wait).await,
            done => return done,
        }
        wait *= 2;
    }
    call().await
}

fn transient(error: &kube::Error) -> bool {
    match error {
        kube::Error::Api(status) => status.code == 429 || status.code >= 500,
        kube::Error::HyperError(_) | kube::Error::Service(_) => true,
        _ => false,
    }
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
