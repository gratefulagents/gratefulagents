//! Drive a real window against the local service in this process. Only the
//! provider is scripted. Never borrow the running app, its sign-in or a repo.

#![cfg(all(target_os = "macos", debug_assertions))]

#[path = "../src/testing.rs"]
pub mod testing;

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use api::testing::TestServer;
use rig_core::http_client::DynHttpClient;
use rig_core::test_utils::{MockHttpResponse, SequencedHttpClient};
use runner_core::event::{Event, Outcome, ToolStatus};
use runner_core::setup::Defaults;
use serde_json::{Value, json};
use service::phones::Door;
use service::{Service, Update};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::process::{Child, ChildStdout};
use tokio::time::timeout;

const TASK: &str = "Fix addition and run the test";
const TEST: &str = "rustc --test add.rs -o test-add && ./test-add";
const WAIT: Duration = Duration::from_secs(30);
/// In place of Tailscale. Says how it is with what is in the file beside it.
const TAILSCALE: &str = "#!/bin/sh\n[ \"$1\" != status ] || cat \"$0.json\"\n";
const MAC: &str = "alexs-macbook-pro.tail1a2b3c.ts.net";

fn git(folder: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(folder)
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().into())
}

fn project(folder: &Path) -> Result<()> {
    std::fs::create_dir(folder)?;
    git(folder, &["init", "--template=", "-b", "main"])?;
    git(folder, &["config", "user.name", "gratefulagents Test"])?;
    git(folder, &["config", "user.email", "test@example.invalid"])?;
    std::fs::write(folder.join(".gitignore"), "/test-add\n")?;
    std::fs::write(
        folder.join("add.rs"),
        "fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n\n#[test]\nfn addition() {\n    assert_eq!(add(2, 3), 5);\n}\n",
    )?;
    git(folder, &["add", "."])?;
    git(folder, &["commit", "-m", "Add a failing test"])?;
    Ok(())
}

fn call(id: &str, name: &str, args: Value) -> MockHttpResponse {
    testing::reply(json!({"type": "function_call", "id": format!("fc_{id}"),
                          "call_id": id, "name": name, "arguments": args.to_string(),
                          "status": "completed"}))
}

/// Where phones come in, away from the user's own app and Tailscale.
fn door(root: &Path) -> Result<Door> {
    let tailscale = root.join("tailscale");
    std::fs::write(&tailscale, TAILSCALE)?;
    std::fs::set_permissions(&tailscale, PermissionsExt::from_mode(0o755))?;
    let door = Door {
        // One that nothing listens on now.
        port: TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port(),
        tailscale: vec![tailscale],
    };
    certified(&door, &[MAC])?;
    Ok(door)
}

/// Have Tailscale know a secure address for the `names` alone.
fn certified(door: &Door, names: &[&str]) -> Result<()> {
    let status = json!({"BackendState": "Running", "CertDomains": names,
                        "Self": {"DNSName": format!("{MAC}.")}});
    let file = door.tailscale[0].with_extension("json");
    std::fs::write(file, status.to_string())?;
    Ok(())
}

async fn fixture(home: &Path, folder: &Path, door: Door) -> Result<Service> {
    project(folder)?;
    std::fs::create_dir(home)?;
    std::fs::write(home.join("dogfood"), b"")?;
    testing::sign_in(home, "fake");
    std::fs::write(home.join("notifications"), "off")?;
    let patch =
        "*** Begin Patch\n*** Update File: add.rs\n@@\n-    a - b\n+    a + b\n*** End Patch";
    let model = DynHttpClient::new(SequencedHttpClient::new([
        testing::models(),
        testing::says("Ready."),
        call("read", "read_file", json!({"path": "add.rs"})),
        call(
            "reproduce",
            "shell",
            json!({"command": TEST, "description": "Reproduce the failure"}),
        ),
        call("fix", "apply_patch", json!({"patch": patch})),
        call(
            "test",
            "shell",
            json!({"command": TEST, "description": "Build and test addition"}),
        ),
        testing::says("Fixed `add` in `add.rs`. The addition test passed."),
        testing::says("This is an offline test run."),
    ]));
    let data = home.to_owned();
    let service = Service::attach(home, model.clone(), move || {
        let (data, model, door) = (data.clone(), model.clone(), door.clone());
        tokio::spawn(async move {
            service::serve(&data, model, service::LINGER, |_, _| None, door)
                .await
                .unwrap();
        });
        Ok(())
    })
    .await?;
    service.set_defaults(&Defaults {
        model: Some("gpt-test".into()),
        ..Defaults::default()
    })?;
    // The app remembers the last folder. This avoids a native file dialog.
    let run = service
        .create_run(folder, "gpt-test", "Inspect the project")
        .await?;
    ensure!(
        finished(&service, &run.id).await?.is_empty(),
        "Unexpected tool in seed run"
    );
    Ok(service)
}

async fn finished(service: &Service, id: &str) -> Result<Vec<(String, String)>> {
    let mut updates = service.watch_run(id, 0);
    let mut tools = Vec::new();
    while let Some(update) = updates.recv().await {
        let Update::Saved { event, .. } = update else {
            continue;
        };
        match event {
            Event::ToolResult {
                call_id,
                status,
                output,
                ..
            } => {
                let expected = if call_id == "reproduce" {
                    ToolStatus::Error
                } else {
                    ToolStatus::Ok
                };
                ensure!(status == expected, "{call_id} ({status:?}): {output}");
                tools.push((call_id, output));
            }
            Event::Asked { reason, .. } => bail!("Unexpected question: {reason}"),
            Event::Finished { outcome } => {
                ensure!(outcome == Outcome::Done, "Run ended: {outcome:?}");
                return Ok(tools);
            }
            _ => {}
        }
    }
    bail!("The service stopped before the run finished")
}

struct Window {
    child: Child,
    replies: Lines<BufReader<ChildStdout>>,
    pictures: PathBuf,
}

impl Window {
    async fn send(&mut self, command: &str) -> Result<Value> {
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(format!("{command}\n").as_bytes())
            .await?;
        let line = self.replies.next_line().await?.context("Desktop closed")?;
        let reply: Value = serde_json::from_str(&line)?;
        ensure!(reply["ok"] == true, "{command}: {line}");
        Ok(reply)
    }

    async fn wait(&mut self, selector: &str) -> Result<()> {
        timeout(Duration::from_secs(12), async {
            loop {
                let found = self.send(&format!("find {selector}")).await?;
                let element = &found["elements"][0];
                if element["visible"] == true && element["disabled"] != true {
                    return anyhow::Ok(());
                }
                self.send("wait 50").await?;
            }
        })
        .await
        .with_context(|| format!("Waiting for {selector}"))?
    }

    async fn capture(&mut self, name: &str) -> Result<()> {
        let file = self.pictures.join(format!("{name}.png"));
        let reply = self.send(&format!("screenshot {}", json!(file))).await?;
        ensure!(
            reply["width"].as_u64().unwrap_or(0) > 0 && file.metadata()?.len() > 0,
            "Empty screenshot"
        );
        Ok(())
    }

    async fn click(&mut self, selector: &str) -> Result<()> {
        self.wait(selector).await?;
        self.send(&format!("click {selector}")).await?;
        Ok(())
    }

    async fn settings(&mut self, server: &TestServer) -> Result<()> {
        // Settings is available before sign-in and the last folder are loaded.
        self.wait("id:settings").await?;
        self.send("key secondary-,").await?;
        self.send("wait 400").await?;
        self.send("target Settings").await?;
        self.wait("label:Accounts").await?;
        self.wait("id:refresh-usage").await?;
        self.capture("accounts").await?;
        self.send("resize 675 455").await?;
        self.send("wait 200").await?;
        self.capture("compact").await?;
        self.send("resize 840 610").await?;
        self.click("label:Cloud").await?;
        self.wait("id:disconnect").await?;
        self.capture("cloud").await?;
        self.click("label:Integrations").await?;
        self.wait("id:slack-mac").await?;
        self.wait("id:setup-slack").await?;
        self.capture("integrations").await?;
        // Open the default This Mac form without testing a real Slack connection.
        self.click("id:setup-slack").await?;
        self.wait(r#""label:Your Slack member ID""#).await?;
        self.capture("local-setup").await?;
        self.click(r#""label:Your Slack member ID""#).await?;
        self.send("type U2").await?;
        self.click("id:cancel-slack").await?;
        ensure!(server.client().slack().await?.config.is_none());

        // Only the in-memory server gets a probe. It accepts U1, not the local draft.
        self.click("id:slack-cloud").await?;
        self.click("id:setup-slack").await?;
        self.wait("id:next-slack").await?;
        self.capture("setup").await?;
        self.send("resize 675 455").await?;
        self.send("wait 150").await?;
        self.capture("compact-setup").await?;
        self.send("resize 840 610").await?;
        for (name, value) in [
            ("Your Slack member ID", "U1"),
            ("App-level token", "xapp-fake"),
            ("Bot token", "xoxb-fake"),
        ] {
            self.click(&format!(r#""label:{name}""#)).await?;
            self.send(&format!("type {value:?}")).await?;
        }
        self.click("id:next-slack").await?;
        self.click(r#""label:Find a repository""#).await?;
        self.send("type acme/api").await?;
        self.click(r#""label:Add repository""#).await?;
        self.click(r#""label:Add #general""#).await?;
        self.wait(r#""label:Remove #general""#).await?;
        self.send("wait 200").await?;
        self.capture("access").await?;
        ensure!(server.client().slack().await?.config.is_none());
        self.click("id:next-slack").await?;
        self.wait(r#""label:Default branch""#).await?;
        self.capture("defaults").await?;
        self.click("id:slack-model").await?;
        self.send("wait 200").await?;
        self.capture("models").await?;
        self.send("key escape").await?;
        self.click("id:back-slack").await?;
        self.wait(r#""label:Remove #general""#).await?;
        self.click("id:next-slack").await?;
        self.click("id:next-slack").await?;
        self.wait("id:test-slack").await?;
        self.capture("connected").await?;
        let saved = server.client().slack().await?;
        ensure!(saved.connected);
        let config = saved.config.context("No Slack settings saved")?;
        ensure!(config.repos == ["acme/api"] && config.channels == ["C1"] && !config.direct);
        self.click("id:setup-slack").await?;
        self.capture("edit").await?;
        self.click("id:next-slack").await?;
        self.wait(r#""label:Remove #general""#).await?;
        self.click("id:cancel-slack").await?;
        self.click("id:ask-disconnect-slack").await?;
        self.click("id:disconnect-slack").await?;
        self.wait("id:setup-slack").await?;
        ensure!(server.client().slack().await?.config.is_none());
        self.send("key secondary-w").await?;
        Ok(())
    }

    /// Let a phone in, which the window sees come, and remove it.
    async fn remote(&mut self, service: &Service, door: &Door) -> Result<()> {
        self.wait("id:settings").await?;
        self.send("key secondary-,").await?;
        self.send("wait 400").await?;
        self.send("target Settings").await?;
        self.click("label:Remote").await?;
        self.wait("id:remote-on").await?;
        self.send("wait 200").await?;
        self.capture("off").await?;

        certified(door, &[])?;
        self.click("id:remote-on").await?;
        self.wait("id:open-tailscale").await?;
        self.send("wait 200").await?;
        self.capture("missing").await?;
        certified(door, &[MAC])?;
        self.click("id:check-remote").await?;
        self.wait("id:connect-device").await?;
        self.capture("ready").await?;

        self.click("id:connect-device").await?;
        self.wait("id:cancel-code").await?;
        self.capture("code").await?;
        self.send("appearance light").await?;
        self.capture("light-code").await?;
        self.send("appearance dark").await?;
        self.click("id:cancel-code").await?;
        self.send("resize 675 455").await?;
        self.click("id:connect-device").await?;
        self.wait("id:cancel-code").await?;
        self.capture("compact-code").await?;
        self.send("resize 840 610").await?;
        // The one on the screen would have to be read from a picture.
        let link = service.pair_phone().await?.link;
        ensure!(link.starts_with(&format!("https://{MAC}:")), "{link}");
        let code = link.split_once("#pair=").context("No code in the link")?.1;
        let body = json!({"code": code, "name": "iPhone"}).to_string();
        let mut phone = TcpStream::connect(("127.0.0.1", door.port))?;
        write!(
            phone,
            "POST /remote/pair HTTP/1.1\r\nHost: {MAC}\r\nSec-Fetch-Site: same-origin\r\n\
             Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )?;
        let mut answer = String::new();
        phone.read_to_string(&mut answer)?;
        ensure!(answer.starts_with("HTTP/1.1 200"), "{answer}");

        self.click(r#""label:Remove iPhone""#).await?;
        self.wait("label:Remove").await?;
        self.capture("connected").await?;
        self.click("label:Remove").await?;
        timeout(Duration::from_secs(8), async {
            while !service.phones().await?.phones.is_empty() {
                self.send("wait 50").await?;
            }
            anyhow::Ok(())
        })
        .await
        .context("Waiting for the phone to be removed")??;
        self.click("id:remote-on").await?;
        timeout(Duration::from_secs(8), async {
            while service.phones().await?.on {
                self.send("wait 50").await?;
            }
            anyhow::Ok(())
        })
        .await
        .context("Waiting for it to be off")??;
        self.send("key secondary-w").await?;
        Ok(())
    }

    async fn skills(&mut self, service: &Service, folder: &Path) -> Result<()> {
        self.wait(r#""label:Folder: calculator""#).await?;
        for (dir, name) in [
            (service.skills_dir(), "tidy"),
            (runner_core::skills::project_dir(folder), "review-tests"),
        ] {
            let skill = dir.join(name);
            std::fs::create_dir_all(&skill)?;
            std::fs::write(
                skill.join("SKILL.md"),
                runner_core::skills::skill_md(name, "Check the calculator tests.", "Read add.rs."),
            )?;
        }
        self.send("type Please").await?;
        self.click("label:Plugins").await?;
        self.click("label:Skills").await?;
        self.wait("id:skill-link").await?;
        self.send("wait 200").await?;
        self.capture("skills").await?;
        self.click(r#""label:Enable tidy""#).await?;
        ensure!(
            service.skills().is_empty(),
            "The switched-off skill is still active"
        );
        self.click(r#""label:Use review-tests in chat""#).await?;
        self.wait("role:multilinetextinput").await?;
        let draft = self.send("find role:multilinetextinput").await?;
        ensure!(
            draft["elements"][0]["value"] == "Please $review-tests ",
            "{draft}"
        );
        self.send("type $rev").await?;
        // The deferred list is drawn outside the driver's accessibility tree.
        self.send("wait 300").await?;
        self.capture("mentions").await?;
        self.send("key tab").await?;
        self.send("wait 150").await?;
        let draft = self.send("find role:multilinetextinput").await?;
        ensure!(
            draft["elements"][0]["value"] == "Please $review-tests $review-tests ",
            "{draft}"
        );
        self.capture("draft").await?;
        Ok(())
    }

    async fn exercise(&mut self, service: &Service, folder: &Path) -> Result<()> {
        self.wait(r#""label:Folder: calculator""#).await?;
        self.capture("new").await?;
        self.send(&format!("type {TASK:?}")).await?;
        let mut runs = service.watch_runs();
        self.send("click label:Send").await?;
        let run = loop {
            let list = runs.recv().await.context("Lost the run list")?;
            if let Some(run) = list.into_iter().find(|r| r.title == TASK) {
                break run;
            }
        };
        ensure!(run.folder() == folder, "Wrong workspace");
        let tools = finished(service, &run.id).await?;
        ensure!(
            matches!(&tools[..], [(read, source), (red, failure), (fix, _), (test, output)]
            if read == "read" && source.contains("a - b")
                && red == "reproduce" && failure.contains("0 passed; 1 failed")
                && fix == "fix" && test == "test" && output.contains("1 passed; 0 failed")),
            "Unexpected tools: {tools:?}"
        );
        self.wait("id:changes").await?;
        self.capture("run").await?;
        self.send("click id:changes").await?;
        self.wait("id:commit").await?;
        self.capture("review").await?;
        self.send("click id:commit").await?;
        self.wait("id:agree").await?;
        // The dialog is already in the tree while it fades in.
        self.send("wait 300").await?;
        self.capture("commit").await?;
        self.send("click id:agree").await?;
        timeout(Duration::from_secs(8), async {
            while git(folder, &["log", "-1", "--format=%s"])? != TASK
                || !git(folder, &["status", "--porcelain"])?.is_empty()
            {
                self.send("wait 50").await?;
            }
            anyhow::Ok(())
        })
        .await
        .context("Waiting for a clean commit with the run title")??;
        ensure!(
            git(folder, &["show", "HEAD:add.rs"])?.contains("a + b"),
            "Missing fix"
        );
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a graphical Mac; make qa"]
async fn desktop() -> Result<()> {
    drive(Exercise::Run).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a graphical Mac; offline skill discovery and chat"]
async fn skills() -> Result<()> {
    drive(Exercise::Skills).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a graphical Mac; uses the in-memory cloud server"]
async fn settings() -> Result<()> {
    drive(Exercise::Settings).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a graphical Mac; a script stands in for Tailscale"]
async fn remote() -> Result<()> {
    drive(Exercise::Remote).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "interactive GPUI driver; make explore"]
async fn explore() -> Result<()> {
    // Never hold up an unattended run of all ignored tests.
    if std::env::args().any(|arg| arg == "explore") {
        drive(Exercise::Explore).await?;
    }
    Ok(())
}

enum Exercise {
    Run,
    Skills,
    Settings,
    Remote,
    Explore,
}

async fn drive(exercise: Exercise) -> Result<()> {
    let root = tempfile::tempdir_in("/tmp")?;
    let root_path = root.path().canonicalize()?;
    let (home, folder) = (root_path.join("home"), root_path.join("calculator"));
    let door = door(&root_path)?;
    let service = timeout(WAIT, fixture(&home, &folder, door.clone()))
        .await
        .context("Starting the fixture")??;
    let cloud = if matches!(exercise, Exercise::Settings) {
        let server = TestServer::start().await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs() as i64;
        server.set_limits(
            runner_core::Provider::ChatGpt,
            api::Limits {
                at: now,
                windows: [(300, 34.), (10080, 17.)]
                    .into_iter()
                    .map(|(minutes, used_percent)| runner_core::model::Window {
                        minutes: Some(minutes),
                        used_percent,
                        resets_at: Some(now + minutes * 30),
                    })
                    .collect(),
                ..Default::default()
            },
        );
        std::fs::write(
            home.join("cloud.json"),
            json!({"server":server.url()}).to_string(),
        )?;
        std::fs::write(
            home.join("keychain-for-tests.json"),
            json!({(server.url()):server.install_token()}).to_string(),
        )?;
        Some(server)
    } else {
        None
    };
    // A newer window retires an older background process. Cargo can link
    // these two binaries in either order, so mark them as the same build.
    let desktop = root_path.join("gratefulagents");
    std::fs::copy(env!("CARGO_BIN_EXE_gratefulagents"), &desktop)?;
    std::fs::File::options()
        .write(true)
        .open(&desktop)?
        .set_modified(std::env::current_exe()?.metadata()?.modified()?)?;
    let mut app = tokio::process::Command::new(desktop);
    app.arg("--dogfood")
        .current_dir(&folder)
        .env("GPUI_KIT_DRIVER", "stdin")
        .env("GRATEFUL_HOME", &home)
        .env("HOME", &home)
        .env_remove("GPUI_KIT_DRIVER_FOREGROUND")
        .env_remove("GPUI_KIT_DRIVER_SIZE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .kill_on_drop(true);
    if matches!(exercise, Exercise::Explore) {
        println!(
            "Project: {}. Devices come in at http://localhost:{}. Enter driver commands, then quit.",
            folder.display(),
            door.port
        );
        ensure!(app.status().await?.success(), "Desktop failed");
        return Ok(());
    }
    let mut child = app.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
    let replies = BufReader::new(child.stdout.take().unwrap()).lines();
    let target = Path::new(env!("CARGO_BIN_EXE_gratefulagents"))
        .parent()
        .unwrap();
    let pictures = tempfile::Builder::new()
        .prefix("dogfood-")
        .tempdir_in(target)?
        .keep();
    println!("Screenshots: {}", pictures.display());
    let mut window = Window {
        child,
        replies,
        pictures,
    };
    let result = timeout(WAIT, async {
        match &cloud {
            Some(server) => window.settings(server).await,
            None if matches!(exercise, Exercise::Skills) => window.skills(&service, &folder).await,
            None if matches!(exercise, Exercise::Remote) => window.remote(&service, &door).await,
            None => window.exercise(&service, &folder).await,
        }
    })
    .await
    .context("Driving the desktop")
    .and_then(|r| r);
    if result.is_err() {
        let _ = timeout(Duration::from_secs(3), window.capture("failure")).await;
    }
    drop(window.child.stdin.take());
    let status = timeout(Duration::from_secs(5), window.child.wait()).await;
    result?;
    ensure!(
        status.context("Closing the window")??.success(),
        "Desktop failed"
    );
    Ok(())
}
