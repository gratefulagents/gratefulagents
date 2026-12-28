//! The program itself, with no window, as the process the runs work in: an
//! older build of it hands over to a newer one with no app open, or goes on
//! if it cannot.

#![cfg(unix)]

use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail, ensure};
use api::automation::{Change, Spec, Target};
use rig_core::http_client::DynHttpClient;
use rig_core::test_utils::SequencedHttpClient;
use service::Service;
use tokio::time::{sleep, timeout};

/// macOS looks through a new program before it starts it.
const WAIT: Duration = Duration::from_secs(60);

/// No model is ever asked.
fn unused() -> DynHttpClient {
    DynHttpClient::new(SequencedHttpClient::default())
}

/// Put the program at `program`, as a build made at `made`.
fn place(program: &Path, made: SystemTime) -> Result<()> {
    let copy = program.with_extension("new");
    std::fs::copy(env!("CARGO_BIN_EXE_gratefulagents"), &copy)?;
    std::fs::File::options()
        .write(true)
        .open(&copy)?
        .set_modified(made)?;
    std::fs::rename(copy, program)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_older_build_hands_over_with_no_app_open() -> Result<()> {
    // The path of a socket has to be short.
    let root = tempfile::tempdir_in("/tmp")?;
    let home = root.path().join("home");
    // An active schedule keeps the process.
    let service = Service::open(&home, unused()).await?;
    let spec = Spec {
        name: "New year".into(),
        prompt: "What changed?".into(),
        model: "gpt-test".into(),
        effort: None,
        target: Target::Folder {
            folder: root.path().to_str().context("a plain path")?.into(),
        },
        cron: "0 0 1 1 *".into(),
        timezone: "UTC".into(),
    };
    service.change_automation(Change::create(spec)).await?;
    service.shutdown().await;
    drop(service);

    let program = home.join("bin").join("gratefulagents-background");
    std::fs::create_dir(home.join("bin"))?;
    place(&program, UNIX_EPOCH + Duration::from_secs(86400))?;
    let mut process = tokio::process::Command::new(&program)
        .arg("--background")
        .arg(&home)
        .current_dir("/")
        .env("HOME", root.path())
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let pid = process.id();
    let socket = home.join("background.sock");
    let listens = || std::fs::metadata(&socket)?.modified();
    // Until it listens anew, and since when it does.
    let anew = async |before: Option<SystemTime>| {
        let wait = async {
            loop {
                let now = listens().ok();
                if now.is_some() && now != before {
                    return now;
                }
                sleep(Duration::from_millis(50)).await;
            }
        };
        timeout(WAIT, wait).await
    };
    let first = anew(None).await.context("it did not start")?;

    // The app that comes by is this test, which is newer, and quits. What it
    // put in place cannot be started, so the older build goes on.
    let nobody_starts_one = || bail!("no app starts the next one");
    std::fs::remove_file(&program)?;
    std::fs::write(&program, "damaged")?;
    drop(Service::attach(&home, unused(), nobody_starts_one).await?);
    let second = anew(first).await.context("it did not go on")?;
    ensure!(process.try_wait()?.is_none(), "it goes on");

    // The next one is as it should be.
    place(&program, SystemTime::now())?;
    drop(Service::attach(&home, unused(), nobody_starts_one).await?);
    anew(second).await.context("it did not hand over")?;

    // The older build would make way for this app, which stays open.
    let app = Service::attach(&home, unused(), nobody_starts_one).await?;
    let mut runs = app.watch_runs();
    ensure!(runs.recv().await == Some(Vec::new()), "nothing ran");
    sleep(Duration::from_secs(3)).await;
    ensure!(process.try_wait()?.is_none(), "the newer build stays");
    ensure!(process.id() == pid, "in the same process");
    ensure!(app.automations().await?.len() == 1, "with what it had");
    Ok(())
}
