//! The cloud server. It reads, and will not start without those that have
//! no default:
//!
//! - `DATABASE_URL`: the Postgres database, `postgres://...`.
//! - `GRATEFUL_INSTALL_TOKEN`: what the desktop app sends, at least 32
//!   characters.
//! - `GRATEFUL_TOKEN_KEY`: 32 bytes in base64, which seal subscription and
//!   GitHub tokens.
//! - `GRATEFUL_LISTEN`: where to serve, `0.0.0.0:8080` by default.
//! - `GRATEFUL_NAMESPACE`: the runners' namespace.
//! - `GRATEFUL_RUNNER_ACCOUNT`: their service account, `grateful-runner` by
//!   default.
//! - `GRATEFUL_RUNNER_IMAGE` and `GRATEFUL_SERVER_URL`, the server's address
//!   as runners' pods reach it, and the optional ones `operator::Settings`
//!   reads: the runners' sizes and runtime class.
//! - `GRATEFUL_RUNNER_IDLE_MINUTES`: how long a runner waits for the user's
//!   next message before its pod ends, 30 by default, or 0 for not at all.
//! - `GRATEFUL_RUNNER_DISK_DAYS`: how long a run's disk is kept once the run
//!   is unused, 7 by default.
//! - Optional Slack Socket Mode connection: see `docs/slack.md`.
//!
//! It finds the cluster as `kubectl` does, from inside a pod or through
//! `KUBECONFIG`, and stops cleanly on SIGTERM.

use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use operator::Operator;
use server::{Config, PgServer, Pods, TokenKey, TokenReviews};
use tokio::signal::unix::{SignalKind, signal};
use tracing::{error, info, warn};

#[tokio::main]
async fn main() -> ExitCode {
    server::init_logs();
    match serve().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            error!("{failure:#}");
            ExitCode::FAILURE
        }
    }
}

async fn serve() -> Result<()> {
    let install_token = required("GRATEFUL_INSTALL_TOKEN")?;
    ensure!(
        install_token.chars().count() >= 32,
        "GRATEFUL_INSTALL_TOKEN has to be at least 32 characters long"
    );
    let config = Config {
        database_url: required("DATABASE_URL")?,
        install_token,
        token_key: TokenKey::from_base64(&required("GRATEFUL_TOKEN_KEY")?)
            .context("GRATEFUL_TOKEN_KEY")?,
        openai: server::OPENAI.into(),
        github: server::GITHUB.into(),
        claude_token_url: runner_core::claude::TOKEN_URL.into(),
        idle: Duration::from_secs(60 * number("GRATEFUL_RUNNER_IDLE_MINUTES", 30)?),
        keep_disks: Duration::from_secs(86400 * number("GRATEFUL_RUNNER_DISK_DAYS", 7)?),
        private_web: false,
    };
    let slack = server::slack::Settings::from_env(&config.token_key)?;
    let namespace = required("GRATEFUL_NAMESPACE")?;
    let account = optional("GRATEFUL_RUNNER_ACCOUNT", "grateful-runner")?;
    let listen = optional("GRATEFUL_LISTEN", "0.0.0.0:8080")?;
    let runners = operator::Settings::from_env()?;

    let cluster = kube::Client::try_default()
        .await
        .context("could not find the Kubernetes cluster, which vouches for pods")?;
    let pods = Pods::new(TokenReviews::new(cluster.clone()), &namespace, &account);
    let server = PgServer::open(config, pods).await?;
    // What starts and stops runners, and tells the server when one is gone.
    let (launcher, watching) = Operator::new(cluster, runners, server.clone());
    if let Err(problem) = launcher.check().await {
        warn!("runners may not start: {problem:#}");
    }
    server.launch(launcher);
    if let Some(slack) = slack {
        slack.start(server.clone());
    }
    let watching = tokio::spawn(watching);
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .with_context(|| format!("could not listen on {listen}"))?;
    info!("serving on {}", listener.local_addr()?);
    server.serve(listener, stop_signal()?).await?;
    watching.abort();
    info!("stopped");
    Ok(())
}

/// A variable's value, which is never shown.
fn required(name: &str) -> Result<String> {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(value),
        Ok(_) => bail!("{name} is empty"),
        Err(std::env::VarError::NotPresent) => bail!("{name} is not set"),
        Err(std::env::VarError::NotUnicode(_)) => bail!("{name} is not valid text"),
    }
}

fn optional(name: &str, default: &str) -> Result<String> {
    match std::env::var(name) {
        Err(std::env::VarError::NotPresent) => Ok(default.into()),
        _ => required(name),
    }
}

/// A whole number, of no more than nine digits.
fn number(name: &str, default: u32) -> Result<u64> {
    let value = optional(name, &default.to_string())?;
    match value.trim().parse() {
        Ok(number) if number < 1_000_000_000 => Ok(number),
        _ => bail!("{name} has to be a whole number, not {value:?}"),
    }
}

/// SIGTERM, as Kubernetes sends, or SIGINT.
fn stop_signal() -> Result<impl Future<Output = ()> + Send + 'static> {
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
        info!("stopping");
    })
}
