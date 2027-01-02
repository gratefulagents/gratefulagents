//! Drive a real window against the local service in this process. Only the
//! provider is scripted. Never borrow the running app, its sign-in or a repo.

#![cfg(all(target_os = "macos", debug_assertions))]

#[path = "../../service/tests/script/mod.rs"]
mod script;
#[path = "../src/testing.rs"]
pub mod testing;

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use api::testing::TestServer;
use rig_core::http_client::DynHttpClient;
use rig_core::test_utils::MockHttpResponse;
use runner_core::connectors;
use runner_core::event::{Event, Outcome, ToolStatus};
use runner_core::mcp::{Allowed, Server};
use runner_core::setup::Defaults;
use script::Script;
use serde_json::{Value, json};
use service::phones::Door;
use service::{Run, Service, Update};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::process::{Child, ChildStdout};
use tokio::sync::mpsc::Receiver;
use tokio::time::timeout;

const TASK: &str = "Fix addition and run the test";
const TEST: &str = "rustc --test add.rs -o test-add && ./test-add";
const PATCH: &str =
    "*** Begin Patch\n*** Update File: add.rs\n@@\n-    a - b\n+    a + b\n*** End Patch";
const WAIT: Duration = Duration::from_secs(30);
/// In place of Tailscale. Says how it is with what is in the file beside it, and
/// does as it is told unless there is another one.
const TAILSCALE: &str = r#"#!/bin/sh
[ "$1" != status ] || cat "$0.json"
[ "$1" != serve ] || [ ! -e "$0.denied" ] || { echo 'Access denied' >&2; exit 1; }
"#;
const MAC: &str = "alexs-macbook-pro.tail1a2b3c.ts.net";
/// A mockup that an agent makes.
const MOCKUP: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Sign in</title>
<style>
:root { color-scheme: light dark; --ink: #17181a; --quiet: #6a6d73; --ground: #f4f4f2; --card: #fff; --line: #dcdcd8; }
@media (prefers-color-scheme: dark) { :root { --ink: #ececec; --quiet: #9a9da3; --ground: #141517; --card: #1d1f22; --line: #33363b; } }
body { margin: 0; min-height: 100vh; display: grid; place-items: center; background: var(--ground); color: var(--ink); font: 15px/1.5 -apple-system, sans-serif; }
form { width: min(20rem, 100% - 4rem); padding: 1.75rem; border: 1px solid var(--line); border-radius: 12px; background: var(--card); }
h1 { margin: 0 0 .25rem; font-size: 1.3rem; }
p { margin: 0 0 1.25rem; color: var(--quiet); }
label { display: block; margin-bottom: 1rem; font-weight: 500; }
input { box-sizing: border-box; width: 100%; margin-top: .3rem; padding: .55rem .7rem; border: 1px solid var(--line); border-radius: 8px; background: transparent; color: inherit; font: inherit; }
button { width: 100%; padding: .6rem; border: 0; border-radius: 8px; background: #2f6fed; color: #fff; font: inherit; font-weight: 600; }
</style>
</head>
<body>
<form onsubmit="this.querySelector('p').textContent = 'Signed in.'; return false">
<h1>Welcome back</h1>
<p>Sign in to your account.</p>
<label>Email <input type="email" placeholder="you@example.com" autofocus></label>
<label>Password <input type="password"></label>
<button>Sign in</button>
</form>
</body>
</html>"#;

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

/// What the provider says to the app itself: the models there are, and what
/// is used of the plan.
fn provider() -> Value {
    json!({
        "models": [
            {"slug": "gpt-test", "display_name": "Test", "visibility": "list"},
            {"slug": "gpt-lab", "display_name": "Lab", "visibility": "list",
             "supported_reasoning_levels": [{"effort": "low"}, {"effort": "very_high"}]},
            {"slug": "gpt-6-kite", "display_name": "Kite 6", "visibility": "list",
             "description": "Fast, for simple tasks."},
            {"slug": "gpt-5.1-kite", "display_name": "Kite 5.1", "visibility": "list"},
            {"slug": "gpt-5-kite", "display_name": "Kite 5", "visibility": "list"},
        ],
        "rate_limit": {
            "primary_window": {"used_percent": 36, "limit_window_seconds": 18_000,
                               "reset_after_seconds": 7_200},
            "secondary_window": {"used_percent": 12, "limit_window_seconds": 604_800,
                                 "reset_after_seconds": 345_600},
        },
    })
}

/// Where phones come in, away from the user's own app and Tailscale.
fn door(root: &Path) -> Result<Door> {
    let tailscale = root.join("tailscale");
    std::fs::write(&tailscale, TAILSCALE)?;
    std::fs::set_permissions(&tailscale, PermissionsExt::from_mode(0o755))?;
    let door = Door {
        // One that nothing listens on now.
        ports: vec![TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port()],
        tailscale: vec![tailscale],
        push: Vec::new(),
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

/// What the model says to [`TASK`].
fn fixes() -> Vec<MockHttpResponse> {
    vec![
        call("read", "read_file", json!({"path": "add.rs"})),
        call(
            "reproduce",
            "shell",
            json!({"command": TEST, "description": "Reproduce the failure"}),
        ),
        call("fix", "apply_patch", json!({"patch": PATCH})),
        call(
            "test",
            "shell",
            json!({"command": TEST, "description": "Build and test addition"}),
        ),
        testing::says("Fixed `add` in `add.rs`. The addition test passed."),
        testing::says("This is an offline test run."),
    ]
}

/// What the reviewer says to a run that the conversation suggests, and that run
/// then. One more message has it edit its copy.
fn coordinates() -> Vec<MockHttpResponse> {
    vec![
        testing::says(r#"{"decision":"ask","reason":"Check the proposed task first."}"#),
        testing::says("`add` subtracts instead of adding. I changed nothing."),
        call("fix", "apply_patch", json!({"patch": PATCH})),
        testing::says("Fixed `add` in `add.rs`."),
    ]
}

/// What a project's conversation says: it suggests to `start` a run, and hears
/// how that ended.
fn leads(id: &str, start: Value) -> Vec<MockHttpResponse> {
    vec![
        call(id, "start_run", start),
        testing::says("I started it. I’ll tell you what comes of it."),
        testing::says("The check found that `add` subtracts. Should it fix that?"),
    ]
}

/// What it says to be at work until there is a file `go`, twice if it is cut
/// short, and then to one more message.
fn holds() -> Vec<MockHttpResponse> {
    let command = "while [ ! -f go ]; do sleep 0.1; done; rm go";
    let args = json!({"command": command, "description": "Wait", "yield_time_ms": 60_000});
    vec![
        call("first", "shell", args.clone()),
        call("second", "shell", args),
        testing::says("Done."),
        testing::says("You are welcome."),
    ]
}

/// What it says to one run that is at work until there is a file `go`, and
/// then to one that needs the user.
fn several() -> Vec<MockHttpResponse> {
    let wait = "while [ ! -f go ]; do sleep 0.1; done; rm go";
    vec![
        call(
            "wait",
            "shell",
            json!({"command": wait, "description": "Run the tests", "yield_time_ms": 60_000}),
        ),
        call(
            "publish",
            "shell",
            json!({"command": "echo 2.4.0 > released", "sandbox_permissions": "require_escalated",
                   "justification": "Pushing the tag starts the release."}),
        ),
        // The reviewer, so the user is asked.
        testing::says("I cannot tell."),
        testing::says("The release is out."),
        testing::says("Done."),
    ]
}

/// What it says to a run without a folder: it makes a file there, and asks for
/// something else.
fn writes() -> Vec<MockHttpResponse> {
    vec![
        call(
            "write",
            "shell",
            json!({"command": "echo 'An old silent pond' > haiku.txt",
                   "description": "Write the haiku"}),
        ),
        call(
            "copy",
            "shell",
            json!({"command": "cp haiku.txt copy.txt", "sandbox_permissions": "require_escalated",
                   "justification": "You wanted a second one."}),
        ),
        // The reviewer, so the user is asked.
        testing::says("I cannot tell."),
        testing::says("The haiku is in `haiku.txt`, with a copy beside it."),
    ]
}

/// What it says to a task for a mockup, then to a change of that, and then to
/// one for a page that the test has put there.
fn shows() -> Vec<MockHttpResponse> {
    let page: String = MOCKUP.lines().map(|line| format!("+{line}\n")).collect();
    let add = format!("*** Begin Patch\n*** Add File: mockup.html\n{page}*** End Patch");
    let change = "*** Begin Patch\n*** Update File: mockup.html\n@@\n-<h1>Welcome back</h1>\n+<h1>Good to see you</h1>\n*** End Patch";
    let show = |id: &str, path: &str, title: &str| {
        call(id, "show_page", json!({"path": path, "title": title}))
    };
    vec![
        call("add", "apply_patch", json!({"patch": add})),
        show("first", "mockup.html", "Sign-in screen"),
        testing::says("Here is a first mockup of the sign-in screen, in `mockup.html`."),
        call("change", "apply_patch", json!({"patch": change})),
        show("second", "mockup.html", "Sign-in screen"),
        testing::says("It has a warmer greeting now."),
        show("third", "trap.html", "Trap"),
        testing::says("Done."),
    ]
}

/// A page that tries to reach `at`, in ways that a policy stops and in ways
/// that none does.
fn trap(at: SocketAddr) -> String {
    format!(
        r#"<!doctype html>
<link rel="preconnect" href="http://{at}">
<img src="http://{at}/image">
<p>Trap</p>
<script>
fetch("http://{at}/fetch").catch(() => {{}});
const call = window.RTCPeerConnection && new RTCPeerConnection({{ iceServers: [{{ urls: "stun:{at}" }}] }});
call?.createDataChannel("");
call?.createOffer().then((offer) => call.setLocalDescription(offer));
open("http://{at}/window");
setTimeout(() => location = "http://{at}/away", 300);
</script>
"#
    )
}

async fn fixture(
    home: &Path,
    folder: &Path,
    says: Vec<MockHttpResponse>,
    leads: Vec<MockHttpResponse>,
    door: Door,
) -> Result<Service> {
    project(folder)?;
    std::fs::create_dir(home)?;
    std::fs::write(home.join("dogfood"), provider().to_string())?;
    testing::sign_in(home, "fake");
    std::fs::write(home.join("notifications"), "off")?;
    let replies = [testing::says("Ready.")].into_iter().chain(says);
    let test = json!({"slug": "gpt-test", "display_name": "Test", "visibility": "list"});
    let model = DynHttpClient::new(Script::new(replies, &[test]).leading(leads));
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

/// The run called `title`, once it is listed.
async fn listed(runs: &mut Receiver<Vec<Run>>, title: &str) -> Result<Run> {
    loop {
        let list = runs.recv().await.context("Lost the run list")?;
        if let Some(run) = list.into_iter().find(|run| run.title == title) {
            return Ok(run);
        }
    }
}

/// Wait for `wanted`, which is what `why` says.
async fn until(
    updates: &mut Receiver<Update>,
    why: &str,
    wanted: impl Fn(&Update) -> bool,
) -> Result<()> {
    timeout(Duration::from_secs(12), async {
        while !wanted(&updates.recv().await.context("The service stopped")?) {}
        Ok(())
    })
    .await
    .with_context(|| format!("Waiting for: {why}"))?
}

/// That just these messages wait for the agent.
fn waiting(texts: &'static [&'static str]) -> impl Fn(&Update) -> bool {
    move |update| matches!(update, Update::Waiting(now) if now == texts)
}

/// The agent wants to do something.
fn calls(event: &Event) -> bool {
    matches!(event, Event::Assistant { calls, .. } if !calls.is_empty())
}

fn over(event: &Event) -> bool {
    matches!(event, Event::Finished { .. })
}

/// A run that the conversation gave work has ended.
fn told(event: &Event) -> bool {
    matches!(event, Event::Reported { .. })
}

/// That such an event was saved.
fn saved(wanted: fn(&Event) -> bool) -> impl Fn(&Update) -> bool {
    move |update| matches!(update, Update::Saved { event, .. } if wanted(event))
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

    async fn pulls(&mut self, service: &Service, folder: &Path) -> Result<()> {
        self.wait(r#""label:Folder: calculator""#).await?;
        let task = "Open the two calculator PRs";
        let mut runs = service.watch_runs();
        self.write(task).await?;
        let run = listed(&mut runs, task).await?;
        self.send("resize 1180 760").await?;
        self.click(r#""label:Show the panel""#).await?;
        // It tells what the run changed while that is still at work.
        let changed = r#""label:1 file changed. On main, not committed yet""#;
        self.wait(changed).await?;
        std::fs::write(folder.join("go"), "")?;
        finished(service, &run.id).await?;
        self.wait(changed).await?;
        let first = "id:pull-acme/calculator-41";
        let second = "id:pull-acme/calculator-42";
        self.wait(first).await?;
        self.count(first, 1).await?;
        self.wait(second).await?;
        self.capture("pulls").await?;
        self.click(r#""label:Inspect the project""#).await?;
        self.count(first, 0).await?;
        self.count(second, 0).await?;
        self.click(&format!("\"label:{task}\"")).await?;
        self.wait(first).await?;
        self.wait(second).await?;
        self.send("resize 1030 600").await?;
        self.send("appearance light").await?;
        self.send("wait 200").await?;
        self.capture("compact").await?;
        Ok(())
    }

    async fn click(&mut self, selector: &str) -> Result<()> {
        self.wait(selector).await?;
        self.send(&format!("click {selector}")).await?;
        Ok(())
    }

    async fn import(&mut self, service: &Service, folder: &Path) -> Result<()> {
        let mut runs = service.watch_runs();
        self.wait(r#""label:Folder: calculator""#).await?;
        self.capture("home").await?;
        self.click("id:import-claude").await?;
        self.wait(r#""label:Find a Claude Code conversation""#)
            .await?;
        self.send("wait 350").await?;
        self.capture("conversations").await?;
        self.write("rounding").await?;
        self.wait("id:copy-conversation").await?;
        self.capture("destination").await?;
        self.click("id:copy-conversation").await?;
        let run = listed(&mut runs, "Fix rounding errors").await?;
        ensure!(run.folder() == Some(folder) && run.status == service::Status::Done);
        self.wait(r#""label:Fix rounding errors""#).await?;
        self.send("wait 300").await?;
        self.capture("imported").await?;
        self.send("key secondary-k").await?;
        self.wait(r#""label:Import from Claude Code""#).await?;
        self.write("Import from Claude").await?;
        self.wait(r#""label:Find a Claude Code conversation""#)
            .await?;
        self.send("wait 350").await?;
        self.write("rounding").await?;
        self.count(r#""label:Find a Claude Code conversation""#, 0)
            .await?;
        self.count("id:copy-conversation", 0).await?;
        let list = service
            .watch_runs()
            .recv()
            .await
            .context("Lost the run list")?;
        ensure!(list.iter().filter(|r| r.title == run.title).count() == 1);
        Ok(())
    }

    async fn settings(&mut self, server: &TestServer, service: &Service) -> Result<()> {
        // Settings is available before sign-in and the last folder are loaded.
        self.wait("id:settings").await?;
        self.send("key secondary-,").await?;
        self.send("wait 400").await?;
        self.send("target Settings").await?;
        self.wait("label:Accounts").await?;
        self.wait("id:refresh-usage").await?;
        ensure!(!service.defaults()?.auto_resume);
        self.capture("accounts").await?;
        self.click("id:auto-resume").await?;
        ensure!(service.defaults()?.auto_resume);
        ensure!(service.defaults()?.model() == "gpt-test");
        self.send("resize 675 455").await?;
        self.send("wait 200").await?;
        self.capture("compact").await?;
        self.click("label:Reviewer").await?;
        self.click(r#""label:Reviewer instructions""#).await?;
        let personal = "Allow safe reads. Ask me before each write.";
        self.send(&format!("type {personal:?}")).await?;
        self.click("id:save-reviewer").await?;
        self.capture("reviewer").await?;
        timeout(Duration::from_secs(12), async {
            loop {
                let settings = server.client().setup().await?.setup;
                if settings.reviewer.as_deref() == Some(personal) && settings.auto_resume {
                    break;
                }
                self.send("wait 100").await?;
            }
            anyhow::Ok(())
        })
        .await??;
        #[cfg(target_os = "macos")]
        {
            self.click(r#""label:Computer Use""#).await?;
            self.wait("id:computer-on").await?;
            self.capture("compact-computer").await?;
            self.send("resize 840 610").await?;
            self.click("id:computer-control").await?;
            self.send("wait 200").await?;
            self.capture("computer-guide").await?;
            self.click("id:computer-on").await?;
            self.send("wait 200").await?;
            ensure!(self.send("find id:computer-test").await?["elements"][0]["disabled"] == true);
            self.click("id:computer-on").await?;
            self.click("id:computer-control").await?;
            self.wait("id:computer-test").await?;
            self.click("id:computer-automatic").await?;
            self.send("wait 200").await?;
            service.computer_use().check_automatic(true)?;
            self.capture("computer").await?;
            self.click("id:computer-desktop").await?;
            self.send("wait 200").await?;
            let limit = service.computer_use();
            ensure!(!limit.desktop && !limit.automatic);
        }
        self.send("resize 840 610").await?;
        self.click("label:Cloud").await?;
        self.wait("id:disconnect").await?;
        self.capture("cloud").await?;
        self.click("label:Integrations").await?;
        self.wait(r#""label:This Mac, Not connected""#).await?;
        self.wait("id:setup-slack").await?;
        self.capture("integrations").await?;
        self.send("resize 675 455").await?;
        self.send("wait 200").await?;
        self.capture("compact-integrations").await?;
        self.send("resize 840 610").await?;
        // Open the default This Mac form without testing a real Slack connection.
        self.click("id:setup-slack").await?;
        self.wait("id:create-slack-app").await?;
        self.capture("local-setup").await?;
        self.click("id:next-slack").await?;
        // The wrong token is caught here, before anything is sent.
        self.click(r#""label:App token""#).await?;
        self.send("type xoxb-fake").await?;
        self.click("id:next-slack").await?;
        self.send("wait 150").await?;
        self.capture("wrong-token").await?;
        self.click("id:cancel-slack").await?;
        ensure!(server.client().slack(None).await?.config.is_none());

        // Only the in-memory server gets a probe.
        self.click(r#""label:Cloud, Not connected""#).await?;
        self.click("id:setup-slack").await?;
        self.click("id:slack-draft-runs").await?;
        self.capture("slack-draft-runs").await?;
        self.click("id:next-slack").await?;
        self.click(r#""label:App token""#).await?;
        self.send("type xapp-fake").await?;
        self.click("id:next-slack").await?;
        self.click(r#""label:Bot token""#).await?;
        self.send("type xoxb-fake").await?;
        self.capture("bot-token").await?;
        self.send("resize 675 455").await?;
        self.send("wait 150").await?;
        self.capture("compact-bot-token").await?;
        self.send("resize 840 610").await?;
        self.click("id:next-slack").await?;
        self.click(r#""label:Choose Alex Kim""#).await?;
        self.capture("yourself").await?;
        self.click("id:next-slack").await?;
        self.wait(r#""label:Find a repository""#).await?;
        self.capture("no-repository").await?;
        self.click(r#""label:Find a repository""#).await?;
        self.send("type acme/api").await?;
        self.click("id:add-typed").await?;
        self.wait(r#""label:Remove acme/api""#).await?;
        self.send("wait 200").await?;
        self.capture("work").await?;
        self.click("id:slack-channels").await?;
        self.click(r#""label:Add #general""#).await?;
        self.wait(r#""label:Remove #general""#).await?;
        self.send("wait 200").await?;
        self.capture("channels").await?;
        ensure!(server.client().slack(None).await?.config.is_none());
        self.click("id:slack-channels").await?;
        self.send("resize 840 795").await?;
        self.click("id:slack-options").await?;
        self.wait(r#""label:Default branch""#).await?;
        self.capture("options").await?;
        self.click("id:slack-model").await?;
        self.wait("label:Lab").await?;
        self.capture("models").await?;
        self.click("label:Lab").await?;
        self.click("id:slack-effort").await?;
        self.wait(r#""label:Very high""#).await?;
        self.capture("efforts").await?;
        self.click(r#""label:Very high""#).await?;
        self.send("resize 840 610").await?;
        // Going back keeps what was chosen.
        self.click(r#""label:Go back to: Choose yourself""#).await?;
        self.wait(r#""label:Choose Alex Kim""#).await?;
        self.click("id:next-slack").await?;
        self.wait(r#""label:Remove acme/api""#).await?;
        self.click("id:next-slack").await?;
        self.wait("id:test-slack").await?;
        self.send("resize 840 925").await?;
        self.capture("connected").await?;
        self.click("id:personal-slack").await?;
        self.wait("id:authorize-slack").await?;
        self.capture("personal-slack").await?;
        self.click("id:cancel-personal-slack").await?;
        self.wait("id:test-slack").await?;
        self.send("resize 840 610").await?;
        let saved = server.client().slack(None).await?;
        ensure!(saved.connected);
        ensure!(saved.personal == Some(false));
        let config = saved.config.context("No Slack settings saved")?;
        ensure!(config.owner == "U1");
        ensure!(config.draft_runs);
        ensure!(config.model == "gpt-lab" && config.effort.as_deref() == Some("very_high"));
        ensure!(config.repos == ["acme/api"] && config.channels == ["C1"] && !config.direct);
        self.click("id:setup-slack").await?;
        self.wait(r#""label:Remove #general""#).await?;
        self.send("wait 200").await?;
        self.capture("edit").await?;
        // With a second repository a channel can have its own.
        self.click(r#""label:Find a repository""#).await?;
        self.send("type acme/web").await?;
        self.click("id:add-typed").await?;
        self.click(r#""label:#general uses acme/api""#).await?;
        self.send("wait 200").await?;
        self.capture("channel-repo-menu").await?;
        self.click("label:acme/web").await?;
        self.wait(r#""label:#general uses acme/web""#).await?;
        self.capture("channel-repo").await?;
        // Models without reasoning levels must not inherit the previous effort.
        self.send("resize 840 925").await?;
        self.click("id:slack-model").await?;
        self.click("label:Test").await?;
        self.send("resize 840 610").await?;
        self.click("id:next-slack").await?;
        self.wait("id:test-slack").await?;
        self.capture("connected-channel-repo").await?;
        let saved = server.client().slack(None).await?.config;
        let saved = saved.context("No Slack settings saved")?;
        ensure!(saved.repo_for("C1") == Some("acme/web") && saved.repos[0] == "acme/api");
        ensure!(saved.draft_runs);
        ensure!(saved.model == "gpt-test" && saved.effort.is_none());
        self.click("id:setup-slack").await?;
        self.click(r#""label:Remove acme/web""#).await?;
        self.click(r#""label:Remove acme/api""#).await?;
        self.click("id:next-slack").await?;
        self.wait("id:test-slack").await?;
        let saved = server
            .client()
            .slack(None)
            .await?
            .config
            .context("No Slack settings saved")?;
        ensure!(saved.repos.is_empty() && saved.channel_repos.is_empty());
        ensure!(saved.channels == ["C1"]);
        self.capture("connected-no-repository").await?;
        self.click("id:ask-disconnect-slack").await?;
        self.send("wait 150").await?;
        self.capture("disconnect").await?;
        self.click("id:disconnect-slack").await?;
        self.wait("id:setup-slack").await?;
        ensure!(server.client().slack(None).await?.config.is_none());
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
        let denied = door.tailscale[0].with_extension("denied");
        std::fs::write(&denied, "")?;
        self.click("id:check-remote").await?;
        self.wait("id:copy-command").await?;
        self.send("wait 200").await?;
        self.capture("administrator").await?;
        std::fs::remove_file(denied)?;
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
        let mut phone = TcpStream::connect(("127.0.0.1", door.ports[0]))?;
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

    /// What the user writes while the agent works waits over the message box,
    /// where they can change it, take it back or have it read at once.
    async fn queue(&mut self, service: &Service, folder: &Path) -> Result<()> {
        self.wait(r#""label:Folder: calculator""#).await?;
        let mut runs = service.watch_runs();
        self.write("Build it").await?;
        let run = listed(&mut runs, "Build it").await?;
        let mut updates = service.watch_run(&run.id, 0);
        let updates = &mut updates;
        until(updates, "the agent to work", saved(calls)).await?;

        self.write("Then adda test").await?;
        until(updates, "the message to wait", waiting(&["Then adda test"])).await?;
        self.wait("id:edit-0").await?;
        self.send("wait 300").await?;
        self.capture("waiting").await?;
        self.send("key up").await?;
        until(updates, "it to come back", waiting(&[])).await?;
        ensure!(self.written().await? == "Then adda test");
        self.capture("changing").await?;
        self.send("key secondary-a").await?;
        self.write("Then add a test").await?;
        self.write("And bump the version").await?;
        let both = waiting(&["Then add a test", "And bump the version"]);
        until(updates, "both to wait", both).await?;
        self.wait("id:remove-1").await?;
        // A click is lost if the tray comes to rest in the middle of it.
        self.send("wait 300").await?;
        self.click("id:remove-1").await?;
        until(updates, "one to go", waiting(&["Then add a test"])).await?;
        ensure!(self.written().await?.is_empty(), "It is not in the box");
        self.capture("removed").await?;

        self.send("key escape").await?;
        let read = |event: &Event| *event == Event::user("Then add a test");
        until(updates, "the agent to read it now", saved(read)).await?;
        until(updates, "the agent to go on", saved(calls)).await?;
        std::fs::write(folder.join("go"), "")?;
        until(updates, "the agent to rest", saved(over)).await?;
        // It reads this at once, so that is never shown as waiting.
        self.write("Thanks").await?;
        let queued = self.send("find id:edit-0").await?;
        ensure!(queued["count"] == 0, "{queued}");
        until(updates, "its answer", saved(over)).await?;
        self.send("wait 200").await?;
        self.capture("read").await?;
        Ok(())
    }

    /// Several runs side by side, once that is turned on: a click or a key
    /// goes from one to the other, each with what is half written to it.
    async fn panes(&mut self, service: &Service, folder: &Path) -> Result<()> {
        self.wait(r#""label:Folder: calculator""#).await?;
        self.send("key secondary-d").await?;
        let split = self.send("find id:split").await?;
        ensure!(split["count"] == 0, "It is off at first: {split}");
        self.send("key secondary-,").await?;
        self.send("wait 400").await?;
        self.send("target Settings").await?;
        self.click("label:Panes").await?;
        self.wait("id:panes-on").await?;
        self.send("wait 200").await?;
        self.capture("off").await?;
        self.click("id:panes-on").await?;
        self.click("id:panes-ctrl-b").await?;
        self.send("wait 300").await?;
        self.capture("on").await?;
        self.send("key secondary-w").await?;
        self.send("target gratefulagents").await?;

        let mut runs = service.watch_runs();
        self.write("Fix the leap year test").await?;
        let fix = listed(&mut runs, "Fix the leap year test").await?;
        let mut fixing = service.watch_run(&fix.id, 0);
        until(&mut fixing, "one to be at work", saved(calls)).await?;
        self.send("key secondary-d").await?;
        self.wait("id:pane-new").await?;
        self.send("wait 300").await?;
        self.capture("split").await?;
        self.write("Publish the release").await?;
        let publish = listed(&mut runs, "Publish the release").await?;
        let mut publishing = service.watch_run(&publish.id, 0);
        let asked = |event: &Event| matches!(event, Event::Asked { .. });
        until(&mut publishing, "the other to ask", saved(asked)).await?;
        self.wait("label:Allow").await?;

        // Its answers are there again once it is gone back to.
        self.send("key secondary-alt-left").await?;
        self.send(r#"type "also cover 2100""#).await?;
        self.send("wait 300").await?;
        self.capture("asks").await?;
        let allow = self.send("find label:Allow").await?;
        ensure!(allow["elements"][0]["visible"] != true, "{allow}");
        self.send("appearance light").await?;
        self.send("wait 200").await?;
        self.capture("light").await?;
        self.send("appearance dark").await?;
        // Zoomed in, all of the bar is in reach in the smallest window too.
        self.send("key secondary-shift-enter").await?;
        self.send("resize 720 480").await?;
        self.send("wait 300").await?;
        self.capture("narrow").await?;
        let last = self.send("find id:toggle-panel").await?;
        let at = |of: &str| last["elements"][0]["bounds"][of].as_f64();
        let end = at("x").zip(at("width")).map(|(x, wide)| x + wide);
        ensure!(end.is_some_and(|end| end <= 720.), "It is cut off: {last}");
        self.send("resize 1180 780").await?;
        self.send("key secondary-shift-enter").await?;
        self.wait(&format!("id:pane-{}", publish.id)).await?;

        self.send("key secondary-j").await?;
        ensure!(
            self.written().await?.is_empty(),
            "It was written to the other"
        );
        self.click("label:Allow").await?;
        until(&mut publishing, "it to be done", saved(over)).await?;
        ensure!(folder.join("released").is_file());
        self.click(r#""label:Go to Fix the leap year test""#)
            .await?;
        ensure!(self.written().await? == "also cover 2100");

        self.send(r#"key ctrl-b '"'"#).await?;
        self.wait("id:pane-new").await?;
        self.send("wait 300").await?;
        self.capture("three").await?;
        self.send("resize 720 480").await?;
        self.send("wait 300").await?;
        self.capture("small").await?;
        self.send("resize 1180 780").await?;
        self.send("key ctrl-b x").await?;
        self.send("wait 200").await?;
        let new = self.send("find id:pane-new").await?;
        ensure!(new["count"] == 0, "{new}");
        ensure!(self.written().await? == "also cover 2100");

        self.send("key secondary-shift-enter").await?;
        self.wait("id:back-to-panes").await?;
        self.send("wait 200").await?;
        self.capture("zoomed").await?;
        self.click("id:back-to-panes").await?;
        self.wait(&format!("id:pane-{}", publish.id)).await?;
        std::fs::write(folder.join("go"), "")?;
        until(&mut fixing, "the first to be done", saved(over)).await?;
        self.send("wait 200").await?;
        self.capture("done").await?;

        // A terminal needs all the room, and ⌃B is for what runs in it.
        self.send("key ctrl-`").await?;
        self.wait("id:back-to-panes").await?;
        self.write("echo up; cat").await?;
        self.prints("\nup").await?;
        self.send("key ctrl-b").await?;
        self.send("key o").await?;
        self.prints("\nup\n^Bo").await?;
        self.capture("terminal").await?;
        // It goes on out of sight, and comes back rather than being hidden.
        self.send("key secondary-shift-enter").await?;
        self.wait(&format!("id:pane-{}", publish.id)).await?;
        self.count("role:terminal", 0).await?;
        ensure!(self.written().await? == "also cover 2100");
        self.send("key ctrl-`").await?;
        self.prints("\nup\n^Bo").await?;
        Ok(())
    }

    /// The three parts of a project: what its runs are told, what runs by
    /// itself, and a conversation whose run is allowed, works and is reviewed.
    async fn projects(&mut self, service: &Service) -> Result<()> {
        let mut runs = service.watch_runs();
        let seed = listed(&mut runs, "Inspect the project").await?;
        let open = r#""label:Open project: calculator""#;
        let overview = r#""label:Project: Overview""#;
        let context = r#""label:Project: Context""#;
        let schedules = r#""label:Project: Automations""#;
        let brief = r#""label:Project brief""#;
        self.send("appearance light").await?;
        self.send("resize 1120 825").await?;
        self.click(open).await?;
        self.wait(r#""label:Project message""#).await?;
        self.send("wait 200").await?;
        self.capture("overview").await?;

        self.click(context).await?;
        self.click(brief).await?;
        self.send(r#"type "Keep the calculator small.""#).await?;
        self.click(r#""label:New reference""#).await?;
        self.send("type add.rs").await?;
        self.click(r#""label:Name of the reference""#).await?;
        self.send("type Addition").await?;
        self.click("id:add-reference").await?;
        self.wait(r#""label:Remove Addition""#).await?;
        self.click("id:add-decision").await?;
        self.click(r#""label:Decision 1""#).await?;
        self.send(r#"type "Use integers for addition.""#).await?;
        self.click("id:save-project").await?;
        while service.project(&seed.id).await?.version == 0 {
            self.send("wait 50").await?;
        }
        let notes = service.project(&seed.id).await?.notes;
        ensure!(
            notes.brief == "Keep the calculator small."
                && notes.pins == ["add.rs"]
                && notes.labels["add.rs"] == "Addition"
                && notes.decisions[0].text == "Use integers for addition.",
            "{notes:?}"
        );
        self.wait(context).await?;
        self.capture("context").await?;

        // What isn't saved is still there after a look at another page.
        self.click(brief).await?;
        self.send("key secondary-a").await?;
        self.send(r#"type "Round to cents.""#).await?;
        self.click("label:Automations").await?;
        self.click(open).await?;
        self.click(r#""label:Project: Context, unsaved changes""#)
            .await?;
        self.wait(brief).await?;
        let found = self.send(&format!("find {brief}")).await?;
        ensure!(
            found["elements"][0]["value"] == "Round to cents.",
            "{found}"
        );
        self.click("id:discard-project").await?;
        self.wait("id:confirm-discard").await?;
        self.capture("unsaved").await?;
        self.click("id:confirm-discard").await?;
        self.wait(context).await?;
        ensure!(service.project(&seed.id).await?.notes == notes);

        self.click(schedules).await?;
        self.wait("id:new-automation").await?;
        self.capture("schedules").await?;
        self.click("id:new-automation").await?;
        self.click("label:Name").await?;
        self.send(r#"type "Weekly check""#).await?;
        self.wait(r#""label:Project: Automations, unsaved changes""#)
            .await?;
        self.capture("new-schedule").await?;
        self.click("label:Automations").await?;
        self.click(open).await?;
        self.click(r#""label:Project: Automations, unsaved changes""#)
            .await?;
        let name = self.send("find label:Name").await?;
        ensure!(name["elements"][0]["value"] == "Weekly check", "{name}");
        self.click("id:cancel-automation").await?;
        self.click("id:discard-automation").await?;
        self.wait("id:new-automation").await?;
        ensure!(service.automations().await?.is_empty());

        // A key isn't sent before the user has been told.
        self.click(overview).await?;
        self.click(r#""label:Project message""#).await?;
        self.send(&format!("type \"Use ghp_{}\"", "a".repeat(36)))
            .await?;
        self.wait("id:start-coordinator").await?;
        self.send("key enter").await?;
        // The driver sees the button inside the alert, not its container.
        self.wait("label:Dismiss").await?;
        self.capture("secret").await?;
        ensure!(service.project(&seed.id).await?.coordinator.is_none());
        self.send("key secondary-a").await?;
        self.send(r#"type "Ask a new run to check addition.""#)
            .await?;
        self.count("label:Dismiss", 0).await?;
        self.click("id:start-coordinator").await?;
        let lead = listed(&mut runs, "calculator").await?;
        ensure!(lead.coordinator);
        self.wait("id:allow-start").await?;
        self.count("id:always-start", 0).await?;
        self.capture("proposed").await?;

        // The project says that it waits, and leads back to the question.
        self.click(open).await?;
        self.wait(r#""label:Project: Overview, 1 run needs you""#)
            .await?;
        self.wait("id:open-coordinator").await?;
        self.capture("needs-you").await?;
        self.click("id:open-coordinator").await?;
        self.click("id:allow-start").await?;
        let worker = listed(&mut runs, "Check addition").await?;
        ensure!(worker.worktree.is_some() && worker.folder() == seed.folder());
        let mut work = service.watch_run(&worker.id, 0);
        until(&mut work, "the first check", saved(over)).await?;
        // The conversation hears of it by itself.
        let mut talk = service.watch_run(&lead.id, 0);
        until(&mut talk, "the conversation to be told", saved(told)).await?;
        until(&mut talk, "the conversation to rest", saved(over)).await?;
        self.wait(r#""label:Your message""#).await?;
        self.send("wait 200").await?;
        self.capture("told").await?;
        ensure!(service.project(&worker.id).await?.coordinator == Some(lead.id));
        service.send_message(&worker.id, "Fix it").await?;
        until(&mut work, "the edit", saved(calls)).await?;
        until(&mut work, "the fix", saved(over)).await?;
        let add = |run: &Run| std::fs::read_to_string(Path::new(&run.workspace).join("add.rs"));
        ensure!(add(&worker)?.contains("a + b") && add(&seed)?.contains("a - b"));

        // Its changes were read, so it asks for a review.
        self.click(open).await?;
        self.wait(&format!("id:project-run-{}", worker.id)).await?;
        let review = format!("id:review-{}", worker.id);
        self.wait(&review).await?;
        self.capture("workers").await?;
        self.click(&review).await?;
        self.wait(r#""label:Show the conversation""#).await?;
        self.send("wait 250").await?;
        self.capture("review").await?;

        self.send("appearance dark").await?;
        self.click(open).await?;
        self.wait(&review).await?;
        self.send("wait 250").await?;
        self.capture("workers-dark").await?;
        self.click(context).await?;
        self.wait(brief).await?;
        self.capture("context-dark").await?;
        self.send("resize 675 455").await?;
        self.send("wait 250").await?;
        self.capture("context-small").await?;
        self.click(schedules).await?;
        self.wait("id:new-automation").await?;
        self.capture("schedules-small").await?;
        self.send("appearance light").await?;
        self.click(overview).await?;
        self.wait("id:open-coordinator").await?;
        self.send("wait 250").await?;
        self.capture("workers-small").await?;
        self.click("id:open-coordinator").await?;
        self.wait("role:multilinetextinput").await?;
        // It has no files of its own.
        self.count("id:changes", 0).await?;
        self.capture("conversation-small").await?;
        Ok(())
    }

    async fn coordinator_models(&mut self, service: &Service) -> Result<()> {
        let mut runs = service.watch_runs();
        let seed = listed(&mut runs, "Inspect the project").await?;
        let open = r#""label:Open project: calculator""#;
        let test = r#""label:Coordinator model: ChatGPT · Test""#;
        let lab = r#""label:Coordinator model: ChatGPT · Lab""#;
        self.send("resize 1120 825").await?;
        self.click(open).await?;
        self.wait(test).await?;
        self.click("id:coordinator-model").await?;
        self.wait("label:Lab").await?;
        self.capture("coordinator-models").await?;
        self.click("label:Lab").await?;
        self.wait(lab).await?;
        self.click("label:Automations").await?;
        self.click(open).await?;
        self.wait(lab).await?;
        self.click(r#""label:Project message""#).await?;
        self.send(r#"type "Plan the release""#).await?;
        self.wait("id:start-coordinator").await?;
        self.capture("coordinator-draft").await?;
        self.send("key enter").await?;
        let lead = listed(&mut runs, "calculator").await?;
        ensure!(lead.coordinator && lead.model == "gpt-lab");
        let mut turns = service.watch_run(&lead.id, 0);
        until(&mut turns, "the first reply", saved(over)).await?;
        self.wait("id:back-to-project").await?;
        self.click(lab).await?;
        self.click("label:Test").await?;
        self.wait(test).await?;
        self.click(r#""label:Your message""#).await?;
        self.write("What comes next?").await?;
        until(&mut turns, "the second reply", saved(over)).await?;
        self.click("id:back-to-project").await?;
        self.wait("id:open-coordinator").await?;
        self.wait(test).await?;
        self.send("appearance light").await?;
        self.capture("coordinator-reopened").await?;
        self.click("id:open-coordinator").await?;
        self.wait(test).await?;
        self.send("wait 200").await?;
        self.capture("coordinator-history").await?;
        ensure!(service.project(&seed.id).await?.coordinator.as_ref() == Some(&lead.id));
        let saved = listed(&mut service.watch_runs(), "calculator").await?;
        ensure!(saved.id == lead.id && saved.model == "gpt-test");
        ensure!(service.defaults()?.model() == "gpt-test");
        Ok(())
    }

    /// Start before the first run, attach existing work, then approve a task
    /// in a different folder. Neither the initial run nor its folder moves.
    async fn workspaces(&mut self, service: &Service, folder: &Path) -> Result<()> {
        let mut runs = service.watch_runs();
        let seed = listed(&mut runs, "Inspect the project").await?;
        let other = folder.with_file_name("library");
        project(&other)?;
        let open = r#""label:Open project: Numbers""#;
        let input = r#""label:Folder path""#;
        self.send("appearance light").await?;
        self.send("resize 1100 800").await?;
        self.click("id:new-project").await?;
        self.click(r#""label:Project name""#).await?;
        self.send("type Numbers").await?;
        self.send("wait 250").await?;
        self.capture("new-project").await?;
        self.click("id:create-project").await?;
        self.wait(open).await?;
        // The dialog keeps taking clicks until its closing animation ends.
        self.count("id:create-project", 0).await?;
        self.wait(r#""label:Project message""#).await?;
        self.capture("empty").await?;
        self.click(r#""label:Project: Context""#).await?;
        self.click(r#""label:Project brief""#).await?;
        self.send(r#"type "Keep the library independent.""#).await?;
        self.click("id:save-project").await?;
        self.wait(r#""label:Project: Context""#).await?;
        self.click(r#""label:Project: Workspaces""#).await?;
        for path in [folder, &other] {
            self.click(input).await?;
            self.send(&format!("type {path:?}")).await?;
            self.click("id:attach-workspace").await?;
            self.wait(&format!(
                "\"label:New run in {}\"",
                path.file_name().unwrap().to_string_lossy()
            ))
            .await?;
        }
        self.count(r#""label:Open project: calculator""#, 0).await?;
        let numbers = service.project(&seed.id).await?;
        ensure!(numbers.name == "Numbers" && numbers.workspaces.len() == 2);
        ensure!(numbers.notes.brief == "Keep the library independent.");
        self.capture("two-folders").await?;
        self.click(r#""label:Remove library from the project""#)
            .await?;
        self.click("id:keep-workspace").await?;
        self.send("resize 675 455").await?;
        self.send("wait 200").await?;
        self.capture("two-folders-small").await?;
        self.send("resize 1100 800").await?;
        self.send("appearance dark").await?;
        self.click(r#""label:Project: Automations""#).await?;
        self.click("id:new-automation").await?;
        self.wait("id:automation-workspace").await?;
        self.capture("schedule-workspace").await?;
        self.click("id:cancel-automation").await?;
        self.click(open).await?;
        self.click(r#""label:Project message""#).await?;
        self.send(r#"type "Check addition in the library.""#)
            .await?;
        self.click("id:start-coordinator").await?;
        let lead = listed(&mut runs, "Numbers").await?;
        ensure!(lead.coordinator);
        self.wait("id:allow-target").await?;
        self.count("id:toggle-terminal", 0).await?;
        let back = "id:back-to-project";
        self.wait(back).await?;
        self.capture("workspace-approval").await?;
        self.click(back).await?;
        self.click("id:open-coordinator").await?;
        self.click("id:allow-target").await?;
        let worker = listed(&mut runs, "Check library addition").await?;
        ensure!(worker.worktree.is_some() && worker.folder() == Some(other.as_path()));
        finished(service, &worker.id).await?;
        let mut conversation = service.watch_run(&lead.id, 0);
        until(&mut conversation, "it to be told", saved(told)).await?;
        until(&mut conversation, "it to rest", saved(over)).await?;
        ensure!(service.project(&worker.id).await?.coordinator == Some(lead.id));
        self.click(open).await?;
        self.wait(&format!("id:project-run-{}", worker.id)).await?;
        self.wait(&format!("id:project-run-{}", seed.id)).await?;
        self.capture("both-workspaces").await?;
        self.click("id:project-new-run").await?;
        self.click("label:library").await?;
        self.wait(r#""label:Folder: library""#).await?;
        Ok(())
    }

    /// A project that has no files. It uses one of two accounts, its
    /// conversation gets a message on a schedule, and a run needs no folder. Then
    /// it is put away, brought back and deleted.
    async fn bare(&mut self, service: &Service) -> Result<()> {
        // Nothing answers there, and no run waits for it.
        for name in ["tracker-home", "tracker-work"] {
            service.add_mcp_server(name, Server::url("http://127.0.0.1:9/mcp"))?;
        }
        let mut runs = service.watch_runs();
        let open = r#""label:Open project: Launch""#;
        let workspaces = r#""label:Project: Workspaces""#;
        self.send("resize 1120 825").await?;
        self.click("id:new-project").await?;
        self.click(r#""label:Project name""#).await?;
        self.write("Launch").await?;
        self.wait(open).await?;
        self.wait(r#""label:Project message""#).await?;
        self.count("id:create-project", 0).await?;

        self.click(workspaces).await?;
        self.click("id:project-uses-all").await?;
        self.click(r#""label:Use tracker-home""#).await?;
        let project = async || {
            let mut all = service.projects().await?;
            let at = all.iter().position(|project| project.name == "Launch");
            service
                .project_by_id(&all.remove(at.context("No project")?).id)
                .await
        };
        while project().await?.servers != Allowed::only(["tracker-work"]) {
            self.send("wait 50").await?;
        }
        self.send("wait 200").await?;
        self.capture("connectors").await?;

        self.click(r#""label:Project: Automations""#).await?;
        self.click(r#""label:Morning check-in""#).await?;
        self.wait("id:save-automation").await?;
        self.send("wait 200").await?;
        self.capture("check-in").await?;
        self.click("id:save-automation").await?;
        self.click(r#""label:Run Morning check-in now""#).await?;
        let lead = listed(&mut runs, "Launch").await?;
        ensure!(lead.coordinator);
        finished(service, &lead.id).await?;
        self.wait(&format!("id:result-{}", lead.id)).await?;
        self.send("wait 200").await?;
        self.capture("checked-in").await?;

        // With no folder to choose, it starts without one.
        self.click("id:project-new-run").await?;
        self.wait("id:leave-project").await?;
        self.send("wait 200").await?;
        self.capture("no-folder").await?;
        self.write("Draft the announcement").await?;
        let run = listed(&mut runs, "Draft the announcement").await?;
        ensure!(run.folder().is_none() && run.project == project().await?.id);
        finished(service, &run.id).await?;
        // It is there to see while the mouse is on the answer.
        let save = r#""label:Save as project decision…""#;
        self.count(save, 1).await?;
        let found = self.send(&format!("find {save}")).await?;
        let at = |of: &str| found["elements"][0]["bounds"][of].as_f64();
        let (x, y) = at("x").zip(at("y")).context("It is nowhere")?;
        self.send(&format!("move {} {}", x + 4., y + 4.)).await?;
        self.click(save).await?;
        self.wait(r#""label:Decision 1""#).await?;
        self.click("id:save-project").await?;
        while project().await?.version == 0 {
            self.send("wait 50").await?;
        }
        let decided = project().await?.notes.decisions.remove(0);
        ensure!(decided.text.contains("first draft") && decided.run.as_ref() == Some(&run.id));
        // The one after it is in the project only if it is begun there again.
        self.send("key secondary-n").await?;
        self.wait(r#""label:Folder: No folder""#).await?;
        self.count("id:leave-project", 0).await?;
        self.click(open).await?;
        self.wait(&format!("id:project-run-{}", run.id)).await?;
        self.send("wait 200").await?;
        self.capture("overview").await?;

        self.click(workspaces).await?;
        self.click(r#""label:Archive Launch""#).await?;
        self.count(open, 0).await?;
        self.wait(r#""label:Restore Launch""#).await?;
        self.capture("archived").await?;
        self.click("id:archived-projects").await?;
        self.click(open).await?;
        self.click(workspaces).await?;
        self.click(r#""label:Restore Launch""#).await?;
        self.wait(r#""label:Archive Launch""#).await?;
        self.count("id:archived-projects", 0).await?;

        // It goes only once it has no runs, and takes the rest along.
        let delete = self.send("find id:delete-project").await?;
        ensure!(delete["elements"][0]["disabled"] == true, "{delete}");
        service.delete_run(&run.id, false).await?;
        self.click("id:delete-project").await?;
        self.wait("label:Delete").await?;
        self.send("wait 300").await?;
        self.capture("delete").await?;
        self.click("label:Delete").await?;
        self.count(open, 0).await?;
        ensure!(project().await.is_err() && service.automations().await?.is_empty());

        // Another account has a name of its own. This one is off, so nothing
        // calls the real service.
        let linear = connectors::ALL.iter().find(|one| one.name == "linear");
        let linear = linear.context("No Linear")?;
        let off = Server {
            disabled: true,
            ..linear.server()
        };
        service.add_mcp_server(linear.name, off)?;
        self.click("label:Plugins").await?;
        self.click(r#""label:More for Linear""#).await?;
        self.click(r#""label:Connect another account…""#).await?;
        self.send("type Work").await?;
        self.wait("id:connect-account").await?;
        self.send("wait 200").await?;
        self.capture("account").await?;
        self.click("id:cancel-account").await?;
        self.count("id:connect-account", 0).await?;
        Ok(())
    }

    /// A project in the cloud gets a Slack of its own. Later that is used for
    /// all other runs.
    async fn project_slack(&mut self, server: &TestServer) -> Result<()> {
        let client = server.client();
        self.click("id:new-project").await?;
        self.click(r#""label:New project: Cloud""#).await?;
        self.click(r#""label:Project name""#).await?;
        self.write("Web shop").await?;
        self.wait(r#""label:Open project: Web shop""#).await?;
        self.count("id:create-project", 0).await?;
        self.click(r#""label:Project: Workspaces""#).await?;
        self.click(r#""label:Repository address""#).await?;
        self.send(r#"type "https://github.com/acme/web""#).await?;
        self.click("id:attach-workspace").await?;
        self.wait(r#""label:New run in web""#).await?;
        self.send("wait 300").await?;
        self.capture("project-unconnected").await?;
        self.click("id:project-slack").await?;
        self.send("wait 400").await?;
        self.send("target Settings").await?;
        // Clicking "Connect Slack…" on the project opens the setup wizard directly for Web shop.
        self.wait("id:create-slack-app").await?;
        self.capture("setup-for-project").await?;
        self.click("id:next-slack").await?;
        self.click(r#""label:App token""#).await?;
        self.send("type xapp-fake").await?;
        self.click("id:next-slack").await?;
        self.click(r#""label:Bot token""#).await?;
        self.send("type xoxb-fake").await?;
        self.click("id:next-slack").await?;
        self.click(r#""label:Choose Alex Kim""#).await?;
        self.click("id:next-slack").await?;
        // It works on what the project has, so there is nothing to choose.
        self.click("id:slack-conversation").await?;
        self.count(r#""label:Find a repository""#, 0).await?;
        self.send("wait 200").await?;
        self.capture("work").await?;
        self.click("id:next-slack").await?;
        self.send("resize 840 925").await?;
        self.wait("id:test-slack").await?;
        self.send("wait 200").await?;
        self.capture("connected").await?;
        let id = client.projects().await?.remove(0).id;
        let own = client.slack(Some(&id)).await?.config;
        let own = own.context("No Slack settings saved")?;
        ensure!(own.conversation && own.repos == ["acme/web"]);
        ensure!(client.slack(None).await?.config.is_none());

        // Overview lists the project connection and lets you manage it or add a default Slack.
        self.click("id:slack-back").await?;
        self.wait(&format!("id:slack-connection-{id}")).await?;
        self.send("wait 200").await?;
        self.capture("overview").await?;
        self.click(&format!("id:slack-connection-{id}")).await?;
        self.wait("id:move-slack").await?;

        self.click("id:move-slack").await?;
        self.click(r#""label:All other runs""#).await?;
        self.wait("id:confirm-move-slack").await?;
        self.send("wait 200").await?;
        self.capture("move").await?;
        self.click("id:confirm-move-slack").await?;
        self.wait("id:test-slack").await?;
        self.send("wait 200").await?;
        self.capture("moved").await?;
        let all = client.slack(None).await?.config;
        let all = all.context("The Slack settings are gone")?;
        ensure!(!all.conversation && all.repos == ["acme/web"]);
        ensure!(client.slack(Some(&id)).await?.config.is_none());

        // Overview now shows the default connection plus Web shop under "Not connected yet".
        self.click("id:slack-back").await?;
        self.wait("id:slack-connection-default").await?;
        self.send("wait 200").await?;
        self.capture("overview-after-move").await?;

        self.send("key secondary-w").await?;
        // Back on the project page, wait for live status refresh and verify Use existing… appears.
        self.send("target gratefulagents").await?;
        self.wait("id:project-move-slack").await?;
        self.send("wait 200").await?;
        self.capture("project-after-move").await?;

        // Move the default Slack app straight back to Web shop via "Use existing…".
        self.click("id:project-move-slack").await?;
        self.click(r#""label:Default Slack (Example)""#).await?;
        self.send("wait 400").await?;
        self.send("target Settings").await?;
        self.wait("id:confirm-move-slack").await?;
        self.click("id:confirm-move-slack").await?;
        self.wait("id:test-slack").await?;
        self.send("key secondary-w").await?;
        self.send("target gratefulagents").await?;
        self.wait("id:project-open-slack").await?;
        self.send("wait 200").await?;
        self.capture("project-connected").await?;
        let own = client.slack(Some(&id)).await?.config;
        ensure!(own.is_some());
        Ok(())
    }

    /// Choose `item` from the menu of the one automation there is.
    async fn automation_menu(&mut self, item: &str) -> Result<()> {
        self.click(r#""label:More for Morning change review""#)
            .await?;
        self.click(item).await
    }

    async fn automations(&mut self, service: &Service, folder: &Path) -> Result<()> {
        self.wait(r#""label:Folder: calculator""#).await?;
        self.click("label:Automations").await?;
        self.wait(r#""label:Morning change review""#).await?;
        self.capture("automations").await?;
        self.click(r#""label:Morning change review""#).await?;
        self.wait("id:save-automation").await?;
        self.send("resize 1120 825").await?;
        self.send("wait 200").await?;
        self.capture("editor").await?;
        self.click("id:save-automation").await?;
        self.automation_menu("label:Pause").await?;
        while service.automations().await?[0].next_at.is_some() {
            self.send("wait 50").await?;
        }

        // A manual start should use only committed files and stay paused.
        std::fs::write(folder.join("draft"), "not committed")?;
        let mut runs = service.watch_runs();
        self.click(r#""label:Run Morning change review now""#)
            .await?;
        let run = listed(&mut runs, "Morning change review").await?;
        finished(service, &run.id).await?;
        let copy = Path::new(&run.workspace);
        ensure!(copy.join("add.rs").is_file() && !copy.join("draft").exists());
        let result = format!("id:result-{}", run.id);
        self.wait(&result).await?;
        self.send("wait 200").await?;
        self.capture("paused").await?;
        self.click(r#""label:Edit Morning change review""#).await?;
        self.click("id:repeat").await?;
        self.click(r#""label:Custom cron""#).await?;
        self.click(r#""label:Cron expression""#).await?;
        self.send("key secondary-a").await?;
        self.send(r#"type "15 8 * * 1,3,5""#).await?;
        self.send("resize 675 455").await?;
        self.send("wait 200").await?;
        self.capture("small-editor").await?;
        self.click("id:save-automation").await?;
        self.automation_menu("label:Resume").await?;
        while service.automations().await?[0].next_at.is_none() {
            self.send("wait 50").await?;
        }
        let saved = service.automations().await?.remove(0);
        ensure!(saved.spec.cron == "15 8 * * 1,3,5");
        self.click(r#""label:More for Morning change review""#)
            .await?;
        self.wait("label:Pause").await?;
        self.capture("active").await?;
        self.send("key escape").await?;
        self.click(&result).await?;
        self.wait("role:multilinetextinput").await?;
        self.click("label:Automations").await?;
        self.automation_menu("label:Delete…").await?;
        self.click(r#""label:Delete automation""#).await?;
        self.wait(r#""label:Morning change review""#).await?;
        ensure!(service.automations().await?.is_empty());
        ensure!(copy.join("add.rs").is_file());
        Ok(())
    }

    async fn cloud_automations(&mut self, server: &TestServer, service: &Service) -> Result<()> {
        self.wait(r#""label:Folder: calculator""#).await?;
        self.click("id:look").await?;
        self.click("label:Automations").await?;
        self.click(r#""label:Automations: Cloud""#).await?;
        self.click(r#""label:Weekly release notes""#).await?;
        self.click("id:where-automation").await?;
        self.click("label:Repository").await?;
        self.click(r#""label:Repository address""#).await?;
        let repo = "https://example.invalid/calculator";
        self.send(&format!("type {repo:?}")).await?;
        self.send("wait 200").await?;
        self.capture("cloud-editor").await?;
        self.click("id:save-automation").await?;
        self.click(r#""label:Run Weekly release notes now""#)
            .await?;
        let (_, run) = server.launches().next().await;
        ensure!(run.repo == repo && run.branch == "main");
        self.wait(&format!("id:result-{}", run.id)).await?;
        self.send("wait 200").await?;
        self.capture("cloud-list").await?;
        self.click(r#""label:Automations: This Mac""#).await?;
        self.wait(r#""label:Weekly release notes""#).await?;
        ensure!(service.automations().await?.is_empty());
        ensure!(server.client().automations().await?.len() == 1);

        // Both the local folder and the cloud repository are named calculator.
        self.click(r#""label:Open project: example.invalid/calculator""#)
            .await?;
        self.click(r#""label:Project: Context""#).await?;
        self.click(r#""label:Project brief""#).await?;
        self.send(r#"type "Check rounding in the cloud.""#).await?;
        self.send("key secondary-s").await?;
        let client = server.client();
        while client.project(&run.id).await?.version == 0 {
            self.send("wait 50").await?;
        }
        ensure!(client.project(&run.id).await?.notes.brief == "Check rounding in the cloud.");
        self.click(r#""label:Project: Automations""#).await?;
        self.wait(&format!("id:result-{}", run.id)).await?;
        self.capture("cloud-project-schedule").await?;
        self.click(r#""label:Project: Overview""#).await?;
        self.wait(&format!("id:project-run-{}", run.id)).await?;
        self.capture("cloud-project").await?;
        self.click("id:project-new-run").await?;
        self.wait(r#""label:Repository: example.invalid/calculator""#)
            .await?;
        self.wait(r#""label:Branch: main""#).await?;
        self.click(r#""label:Open project: example.invalid/calculator""#)
            .await?;
        self.click(r#""label:Project: Workspaces""#).await?;
        self.click(r#""label:Project name""#).await?;
        self.send("key secondary-a").await?;
        self.send(r#"type "Cloud tools""#).await?;
        self.click("id:rename-project").await?;
        self.wait(r#""label:Open project: Cloud tools""#).await?;
        self.click(r#""label:Repository address""#).await?;
        self.send(r#"type "https://example.invalid/library""#)
            .await?;
        self.click(r#""label:Worker branch""#).await?;
        self.send("key secondary-a").await?;
        self.send("type develop").await?;
        self.click("id:attach-workspace").await?;
        self.wait(r#""label:New run in library""#).await?;
        self.capture("cloud-workspaces").await?;
        let project = client.project(&run.id).await?;
        ensure!(project.name == "Cloud tools" && project.workspaces.len() == 2);
        self.click(r#""label:Project: Automations""#).await?;
        self.wait(&format!("id:result-{}", run.id)).await?;
        self.click(r#""label:Project: Workspaces""#).await?;
        self.click(r#""label:New run in library""#).await?;
        self.wait(r#""label:Repository: example.invalid/library""#)
            .await?;
        self.wait(r#""label:Branch: develop""#).await?;
        Ok(())
    }

    /// Choose what new runs use, with the mouse and with the keys alone.
    async fn models(&mut self, service: &Service) -> Result<()> {
        self.wait(r#""label:Folder: calculator""#).await?;
        self.send("type Hello").await?;
        self.click("id:model").await?;
        self.wait(r#""label:Test, in use""#).await?;
        self.count(r#""label:ChatGPT. 36% of 5 hours used""#, 1)
            .await?;
        self.send("wait 300").await?;
        self.capture("newest").await?;
        self.count(r#""label:Kite 5.1""#, 0).await?;
        self.click(r#""label:Show 2 older models: ChatGPT""#)
            .await?;
        self.wait(r#""label:Kite 5.1""#).await?;
        self.send("wait 300").await?;
        self.capture("older").await?;
        self.click(r#""label:Kite 5.1""#).await?;
        self.wait(r#""label:Model: Kite 5.1""#).await?;
        ensure!(service.defaults()?.model.as_deref() == Some("gpt-5.1-kite"));

        // The row in use is where the keys start, and Return keeps it.
        self.click("id:model").await?;
        self.wait(r#""label:Kite 5.1, in use""#).await?;
        self.send("wait 300").await?;
        self.send("key enter").await?;
        self.count("role:list_box_option", 0).await?;
        ensure!(service.defaults()?.model.as_deref() == Some("gpt-5.1-kite"));
        // An older one is found by its name with no row for it to click.
        self.click("id:model").await?;
        self.send(r#"type "kite 5""#).await?;
        self.count(r#""label:Kite 6. Fast, for simple tasks.""#, 0)
            .await?;
        self.send("wait 300").await?;
        self.capture("found").await?;
        self.send("key down").await?;
        self.send("key enter").await?;
        self.wait(r#""label:Model: Kite 5""#).await?;

        // Escape takes back what is typed, then closes the list.
        self.click("id:model").await?;
        self.send("type lab").await?;
        self.count("label:Test", 0).await?;
        self.send("key escape").await?;
        self.wait("label:Test").await?;
        self.send("key escape").await?;
        self.count("role:list_box_option", 0).await?;
        // What is typed next is a message again.
        self.send("type .").await?;
        ensure!(self.written().await? == "Hello.");
        self.send("resize 720 480").await?;
        self.click("id:model").await?;
        self.send("wait 300").await?;
        self.capture("small").await?;
        Ok(())
    }

    /// Send `text` from the message box.
    async fn write(&mut self, text: &str) -> Result<()> {
        self.send(&format!("type {text:?}")).await?;
        self.send("key enter").await?;
        Ok(())
    }

    /// What is in the message box.
    async fn written(&mut self) -> Result<String> {
        self.send("wait 100").await?;
        let found = self.send("find role:multilinetextinput").await?;
        let text = found["elements"][0]["value"].as_str();
        Ok(text.context("No message box")?.into())
    }

    /// A run for which no folder is chosen, and what it made, which goes with
    /// it.
    async fn plain(&mut self, service: &Service) -> Result<()> {
        self.click(r#""label:Folder: calculator""#).await?;
        self.send("wait 300").await?;
        self.capture("folders").await?;
        self.send(r#"type "no f""#).await?;
        self.send("key enter").await?;
        self.wait(r#""label:Folder: No folder""#).await?;
        self.count("id:copy", 0).await?;
        self.send("wait 300").await?;
        self.capture("new").await?;

        #[cfg(target_os = "macos")]
        {
            // Change only this fixture's settings. Never start a capture.
            self.click("id:share-window").await?;
            self.wait("id:window-mode").await?;
            self.capture("share-window").await?;
            self.click("id:window-mode").await?;
            self.wait(r#""label:Guide only""#).await?;
            self.click("id:desktop-share").await?;
            self.send("wait 400").await?;
            self.send("target Settings").await?;
            self.click("id:computer-desktop").await?;
            self.send("key secondary-w").await?;
            self.send("target gratefulagents").await?;
            ensure!(service.computer_use().desktop);
            self.click("id:share-window").await?;
            self.wait(r#""label:Allow control""#).await?;
            self.capture("share-desktop").await?;
            self.click("id:window-mode").await?;
            self.click("id:one-window").await?;
            self.wait(r#""label:Allow control""#).await?;
            self.click("id:window-mode").await?;
            self.click("id:desktop-share").await?;
            self.wait(r#""label:Allow control""#).await?;
            self.click("id:window-cancel").await?;
            self.count("id:window-mode", 0).await?;
        }
        let mut runs = service.watch_runs();
        self.write("Write a haiku").await?;
        let run = listed(&mut runs, "Write a haiku").await?;
        ensure!(run.folder().is_none(), "It has a folder: {run:?}");
        let made = PathBuf::from(&run.workspace);
        // It is in no project to allow anything in for good.
        self.wait(r#""label:Always allow in this run""#).await?;
        self.capture("asks").await?;
        self.click("label:Allow").await?;
        let mut updates = service.watch_run(&run.id, 0);
        until(&mut updates, "it to be done", saved(over)).await?;
        ensure!(made.join("copy.txt").is_file());
        self.count("id:changes", 0).await?;
        self.click("id:copy-menu").await?;
        self.wait(r#""label:Show in Finder""#).await?;
        self.send("wait 300").await?;
        self.capture("menu").await?;
        self.send("key escape").await?;

        self.click("id:run-menu").await?;
        self.click("label:Delete…").await?;
        self.wait("label:Delete").await?;
        self.send("wait 300").await?;
        self.capture("delete").await?;
        self.click("label:Delete").await?;
        timeout(Duration::from_secs(8), async {
            while made.exists() {
                self.send("wait 50").await?;
            }
            anyhow::Ok(())
        })
        .await
        .context("Waiting for its folder to go with it")??;
        // The next one is like it, until a folder is chosen.
        self.wait(r#""label:Folder: No folder""#).await?;
        Ok(())
    }

    /// The user's own shells beside the run, which go on out of sight.
    async fn terminal(&mut self, folder: &Path) -> Result<()> {
        self.click(r#""label:Inspect the project""#).await?;
        self.click("id:toggle-terminal").await?;
        self.write("pwd; ls").await?;
        self.prints(&format!("{}\nadd.rs", folder.display()))
            .await?;
        self.capture("terminal").await?;
        self.send("appearance light").await?;
        self.capture("light").await?;
        self.send("appearance dark").await?;

        // While it is hidden, what is typed is a message.
        self.write("sleep 1; echo it is $((40 + 2))").await?;
        self.send("key ctrl-`").await?;
        self.count("role:terminal", 0).await?;
        self.send("type Hello").await?;
        ensure!(self.written().await? == "Hello");
        self.send("key ctrl-`").await?;
        self.prints("\nit is 42").await?;

        // Keys that do something in the app are the shell's here.
        self.write("echo up; cat").await?;
        self.prints("\nup").await?;
        self.send("key escape").await?;
        self.prints("\nup\n^[").await?;
        self.send("key ctrl-c").await?;

        self.send("key secondary-t").await?;
        self.count("role:tab", 3).await?;
        self.write("stty size").await?;
        self.prints("stty size\n").await?;
        self.capture("second").await?;
        self.click("id:tab-overview").await?;
        self.count("role:terminal", 0).await?;
        self.capture("overview").await?;
        self.send("key ctrl-`").await?;
        self.prints("stty size\n").await?;
        self.write("exit").await?;
        self.count("role:tab", 2).await?;
        self.prints("\nit is 42").await?;
        self.send("resize 720 480").await?;
        self.send("wait 200").await?;
        self.capture("compact").await?;
        self.send("key secondary-w").await?;
        self.count("role:tab", 0).await?;
        // One that is still open does not hold up the end.
        self.click("id:toggle-terminal").await?;
        self.write("echo $((6 * 7))").await?;
        self.prints("\n42").await?;
        Ok(())
    }

    async fn slack_message(&mut self, service: &Service) -> Result<()> {
        self.wait(r#""label:Folder: calculator""#).await?;
        let mut runs = service.watch_runs();
        let title = "Preview the launch announcement in Slack";
        self.write(title).await?;
        let run = listed(&mut runs, title).await?;
        let mut updates = service.watch_run(&run.id, 0);
        self.wait("id:refuse-post").await?;
        self.wait("id:slack-preview-post").await?;
        self.click(r#""label:Show arguments""#).await?;
        self.wait(r#""label:Show preview""#).await?;
        self.capture("arguments").await?;
        self.click(r#""label:Show preview""#).await?;
        self.wait(r#""label:Show arguments""#).await?;
        self.capture("approval").await?;
        self.send("resize 830 590").await?;
        self.send("wait 200").await?;
        self.capture("compact").await?;
        self.click("id:refuse-post").await?;
        until(&mut updates, "the refusal", saved(over)).await?;
        self.send("appearance light").await?;
        self.send("wait 200").await?;
        self.count(r#""label:Show arguments""#, 0).await?;
        self.wait("id:slack-preview-post").await?;
        self.capture("chat").await?;
        Ok(())
    }

    /// Pages the agent makes, which open beside the conversation and reach
    /// nothing.
    async fn page(&mut self, service: &Service, folder: &Path) -> Result<()> {
        self.wait(r#""label:Folder: calculator""#).await?;
        let mut runs = service.watch_runs();
        self.write("Mock up a sign-in screen").await?;
        let run = listed(&mut runs, "Mock up a sign-in screen").await?;
        let mut updates = service.watch_run(&run.id, 0);
        // It opens by itself, and what is typed still is a message.
        self.wait("role:webview").await?;
        until(&mut updates, "it to be done", saved(over)).await?;
        self.send("type Warmer,").await?;
        ensure!(self.written().await? == "Warmer,");
        self.capture("page").await?;
        self.write(" please").await?;
        until(&mut updates, "the change", saved(over)).await?;
        self.count(r#""label:Open Sign-in screen""#, 2).await?;
        self.count("role:webview", 1).await?;
        self.send("appearance light").await?;
        self.capture("light").await?;
        self.send("appearance dark").await?;

        // The panel was not there before it, and is not after it.
        self.click("id:page-close").await?;
        self.count("role:webview", 0).await?;
        self.wait(r#""label:Show the panel""#).await?;
        self.capture("closed").await?;
        self.click(r#""label:Open Sign-in screen" nth=1"#).await?;
        self.count("role:webview", 1).await?;
        self.send("resize 720 480").await?;
        self.send("wait 200").await?;
        self.capture("compact").await?;
        self.send("key escape").await?;
        self.count("role:webview", 0).await?;

        let wanted = TcpListener::bind(("127.0.0.1", 0))?;
        let at = wanted.local_addr()?;
        let called = UdpSocket::bind(at)?;
        wanted.set_nonblocking(true)?;
        called.set_nonblocking(true)?;
        std::fs::write(folder.join("trap.html"), trap(at))?;
        self.write("Show me the other one").await?;
        until(&mut updates, "the trap", saved(over)).await?;
        // It would take the place of the conversation, so it waits.
        self.wait(r#""label:Open Trap""#).await?;
        self.count("role:webview", 0).await?;
        self.send("resize 1180 780").await?;
        self.click(r#""label:Open Trap""#).await?;
        self.count("role:webview", 1).await?;
        self.send("wait 2500").await?;
        self.capture("trap").await?;
        ensure!(wanted.accept().is_err(), "The page reached the network");
        ensure!(called.recv(&mut [0; 1]).is_err(), "The page made a call");
        Ok(())
    }

    /// Wait until the terminal has `wanted` on its screen.
    async fn prints(&mut self, wanted: &str) -> Result<()> {
        timeout(Duration::from_secs(12), async {
            loop {
                let found = self.send("find role:terminal").await?;
                let screen = found["elements"][0]["value"].as_str();
                if screen.is_some_and(|screen| screen.contains(wanted)) {
                    return anyhow::Ok(());
                }
                self.send("wait 50").await?;
            }
        })
        .await
        .with_context(|| format!("Waiting for the terminal to print {wanted:?}"))?
    }

    /// Wait until there are just so many of `selector`.
    async fn count(&mut self, selector: &str, wanted: u64) -> Result<()> {
        timeout(Duration::from_secs(12), async {
            while self.send(&format!("find {selector}")).await?["count"] != wanted {
                self.send("wait 50").await?;
            }
            anyhow::Ok(())
        })
        .await
        .with_context(|| format!("Waiting for {wanted} of {selector}"))?
    }

    async fn exercise(&mut self, service: &Service, folder: &Path) -> Result<()> {
        self.wait(r#""label:Folder: calculator""#).await?;
        self.capture("new").await?;
        self.send(&format!("type {TASK:?}")).await?;
        let mut runs = service.watch_runs();
        self.send("click label:Send").await?;
        let run = listed(&mut runs, TASK).await?;
        ensure!(run.folder() == Some(folder), "Wrong workspace");
        let tools = finished(service, &run.id).await?;
        ensure!(
            matches!(&tools[..], [(read, source), (red, failure), (fix, _), (test, output)]
            if read == "read" && source.contains("a - b")
                && red == "reproduce" && failure.contains("0 passed; 1 failed")
                && fix == "fix" && test == "test" && output.contains("1 passed; 0 failed")),
            "Unexpected tools: {tools:?}"
        );
        // However short it was, all of it is counted once it is over.
        self.wait(r#""label:Show what the run changed, 1 added, 1 removed""#)
            .await?;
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
#[ignore = "needs a graphical Mac; a local Claude Code conversation"]
async fn import() -> Result<()> {
    drive(Exercise::Import).await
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
#[ignore = "needs a graphical Mac; edit private notes and approve a separate worker"]
async fn projects() -> Result<()> {
    drive(Exercise::Projects).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a graphical Mac; choose and switch the coordinator model"]
async fn coordinator_models() -> Result<()> {
    drive(Exercise::CoordinatorModels).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a graphical Mac; create a project and dispatch to a second folder"]
async fn workspaces() -> Result<()> {
    drive(Exercise::Workspaces).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a graphical Mac; a project without files, from its first day to its last"]
async fn bare() -> Result<()> {
    drive(Exercise::Bare).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a graphical Mac; a project's own Slack on the in-memory server"]
async fn project_slack() -> Result<()> {
    drive(Exercise::ProjectSlack).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a graphical Mac; edit a schedule and run it in a clean copy"]
async fn automations() -> Result<()> {
    drive(Exercise::Automations).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a graphical Mac; schedule a run on the in-memory server"]
async fn cloud_automations() -> Result<()> {
    drive(Exercise::CloudAutomations).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a graphical Mac; messages that wait while the agent works"]
async fn queue() -> Result<()> {
    drive(Exercise::Queue).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a graphical Mac; choose a model by mouse and by keys"]
async fn models() -> Result<()> {
    drive(Exercise::Models).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a graphical Mac; several runs side by side"]
async fn panes() -> Result<()> {
    drive(Exercise::Panes).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a graphical Mac; a run without a folder"]
async fn plain() -> Result<()> {
    drive(Exercise::Plain).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a graphical Mac; the user's own shells beside a run"]
async fn terminal() -> Result<()> {
    drive(Exercise::Terminal).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a graphical Mac; a script stands in for Tailscale"]
async fn remote() -> Result<()> {
    drive(Exercise::Remote).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a graphical Mac; pages that an agent makes"]
async fn page() -> Result<()> {
    drive(Exercise::Page).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a graphical Mac; no Slack connection"]
async fn slack_message() -> Result<()> {
    drive(Exercise::SlackMessage).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a graphical Mac; a shell function stands in for gh"]
async fn pulls() -> Result<()> {
    drive(Exercise::Pulls).await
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
    Import,
    Skills,
    Settings,
    Projects,
    CoordinatorModels,
    Workspaces,
    Bare,
    ProjectSlack,
    SlackMessage,
    Automations,
    CloudAutomations,
    Queue,
    Models,
    Panes,
    Plain,
    Terminal,
    Remote,
    Page,
    Pulls,
    Explore,
}

async fn drive(exercise: Exercise) -> Result<()> {
    let root = tempfile::tempdir_in("/tmp")?;
    let root_path = root.path().canonicalize()?;
    let (home, folder) = (root_path.join("home"), root_path.join("calculator"));
    let door = door(&root_path)?;
    let says = match exercise {
        Exercise::Queue => holds(),
        Exercise::Panes => several(),
        Exercise::Plain => writes(),
        Exercise::Projects => coordinates(),
        Exercise::Workspaces => vec![
            testing::says(r#"{"decision":"ask","reason":"Check the selected folder first."}"#),
            testing::says("`add` subtracts there too."),
        ],
        Exercise::Bare => vec![testing::says("Here is a first draft of the announcement.")],
        Exercise::Automations => vec![testing::says("No new issues.")],
        Exercise::Page => shows(),
        Exercise::SlackMessage => vec![
            call(
                "post",
                "mcp__slack--mac-7__slack_send_message",
                json!({
                    "channel_id":"C12345",
                    "message":"**Calculator 2.0 is ready** :tada:\nThanks for testing, <@U123>!\n\n- Fixed _rounding_ for negative numbers\n- Added `⌘K` for [shortcuts](https://example.org/keys) :rocket:"
                }),
            ),
            testing::says(
                r#"{"decision":"ask","reason":"Check that this is the right channel for the announcement."}"#,
            ),
            testing::says("I didn’t send the announcement."),
        ],
        Exercise::Pulls => vec![
            call(
                "describe",
                "shell",
                json!({
                    "command": "echo '# Calculator' > README.md; while [ ! -f go ]; do sleep 0.1; done; rm go",
                    "description": "Describe the calculator",
                    "yield_time_ms": 60_000
                }),
            ),
            call(
                "open",
                "shell",
                json!({
                    "command": "gh() { echo https://github.com/acme/calculator/pull/41; }; gh pr create --title 'Fix rounding for negative numbers'",
                    "description": "Open the rounding fix"
                }),
            ),
            call(
                "another",
                "shell",
                json!({
                    "command": "gh() { echo https://github.com/acme/calculator/pull/42; }; gh pr create --title 'Add keyboard shortcuts to the scientific calculator'",
                    "description": "Open the keyboard shortcuts PR"
                }),
            ),
            testing::says(
                "Created [PR #41](https://github.com/acme/calculator/pull/41) and [PR #42](https://github.com/acme/calculator/pull/42).",
            ),
        ],
        _ => fixes(),
    };
    let leads = match exercise {
        Exercise::Projects => leads("start", json!({"prompt": "Check addition"})),
        Exercise::CoordinatorModels => vec![
            testing::says("Check addition before the release."),
            testing::says("Run the calculator tests next."),
        ],
        Exercise::Workspaces => leads(
            "target",
            json!({
                "prompt":"Check library addition",
                "workspace":root_path.join("library"),
            }),
        ),
        Exercise::Bare => vec![testing::says("No runs yet, so nothing needs you.")],
        _ => Vec::new(),
    };
    let service = timeout(WAIT, fixture(&home, &folder, says, leads, door.clone()))
        .await
        .context("Starting the fixture")??;
    let claude = root_path.join("claude");
    if matches!(exercise, Exercise::Import) {
        let project = claude.join("projects/calculator");
        std::fs::create_dir_all(&project)?;
        for (at, title) in [
            "Fix rounding errors",
            "Add keyboard shortcuts",
            "Check division by zero",
        ]
        .iter()
        .enumerate()
        {
            let file = project.join(format!("24ba7a9f-3724-4555-bb51-8de468a032a{at}.jsonl"));
            let user = json!({"type":"user", "cwd":folder, "message":{"content":title}});
            let reply = json!({"type":"assistant", "message":{"content":"The issue is in `round`. I can add a regression test next."}});
            std::fs::write(file, format!("{user}\n{reply}\n"))?;
        }
    }
    // The prompt of a shell names the user and this Mac otherwise.
    std::fs::write(home.join(".profile"), "PS1='$ '\n")?;
    let cloud = if matches!(
        exercise,
        Exercise::Settings | Exercise::CloudAutomations | Exercise::ProjectSlack
    ) {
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
            }
            .into(),
        );
        std::fs::write(
            home.join("cloud.json"),
            json!({"server":server.url()}).to_string(),
        )?;
        service::Credentials::new(&home)
            .save_server(Some(&service::Server {
                address: server.url().into(),
                install_token: server.install_token().into(),
            }))
            .await?;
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
        .env("CLAUDE_CONFIG_DIR", &claude)
        .env("HOME", &home)
        .env("SHELL", "/bin/sh")
        .env_remove("GPUI_KIT_DRIVER_FOREGROUND")
        .env_remove("GPUI_KIT_DRIVER_SIZE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .kill_on_drop(true);
    if matches!(exercise, Exercise::Explore) {
        println!(
            "Project: {}. Devices come in at http://localhost:{}. Enter driver commands, then quit.",
            folder.display(),
            door.ports[0]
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
    // macOS looks through a new program before it starts it, which can take
    // longer than anything the window does.
    timeout(WAIT, window.send("windows"))
        .await
        .context("Starting the desktop")??;
    let result = timeout(WAIT, async {
        match &cloud {
            Some(server) if matches!(exercise, Exercise::CloudAutomations) => {
                window.cloud_automations(server, &service).await
            }
            Some(server) if matches!(exercise, Exercise::ProjectSlack) => {
                window.project_slack(server).await
            }
            Some(server) => window.settings(server, &service).await,
            None if matches!(exercise, Exercise::Import) => window.import(&service, &folder).await,
            None if matches!(exercise, Exercise::Projects) => window.projects(&service).await,
            None if matches!(exercise, Exercise::CoordinatorModels) => {
                window.coordinator_models(&service).await
            }
            None if matches!(exercise, Exercise::Workspaces) => {
                window.workspaces(&service, &folder).await
            }
            None if matches!(exercise, Exercise::Bare) => window.bare(&service).await,
            None if matches!(exercise, Exercise::Automations) => {
                window.automations(&service, &folder).await
            }
            None if matches!(exercise, Exercise::Skills) => window.skills(&service, &folder).await,
            None if matches!(exercise, Exercise::Queue) => window.queue(&service, &folder).await,
            None if matches!(exercise, Exercise::Models) => window.models(&service).await,
            None if matches!(exercise, Exercise::Panes) => window.panes(&service, &folder).await,
            None if matches!(exercise, Exercise::Plain) => window.plain(&service).await,
            None if matches!(exercise, Exercise::Terminal) => window.terminal(&folder).await,
            None if matches!(exercise, Exercise::Remote) => window.remote(&service, &door).await,
            None if matches!(exercise, Exercise::Page) => window.page(&service, &folder).await,
            None if matches!(exercise, Exercise::SlackMessage) => {
                window.slack_message(&service).await
            }
            None if matches!(exercise, Exercise::Pulls) => window.pulls(&service, &folder).await,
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
