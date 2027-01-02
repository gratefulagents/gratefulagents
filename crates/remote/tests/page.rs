//! The page with made-up runs, to look at it in a browser:
//!
//! ```sh
//! cargo test -p remote --test page -- --ignored --nocapture
//! ```
//!
//! What is written to a run, or to start one, says what its made-up agent
//! does: "ask" or "patch" has it ask something, "fail" has it fail, "work" has
//! it work until it is stopped, "remove" signs the phone out, and all else is
//! answered. What is written to it while it works waits until it is done with
//! that, or is told to read it now. Its changes can be committed and pushed.
//! One has subagents and commands that go on, which can be told things and
//! stopped.
//! Turned on in its settings, a real browser is notified too, through its push
//! service.

mod common;
#[path = "page/team.rs"]
mod team;

use std::collections::HashMap;
use std::time::Duration;

use api::Status;
use common::{Did, Memory, call, model, now, reply, run, shell};
use remote::{Folder, Models, Run, Shipping, ToCommit, ToPush};
use runner_core::Provider;
use runner_core::changes::{Changed, Changes};
use runner_core::claude;
use runner_core::event::{Answer, Answerer, Browse, Call, Event, Outcome, Place, ToolStatus};
use runner_core::model::{Allowance, Limits, ModelChoice, Window, effort_for};
use serde_json::json;
use tokio::task::JoinHandle;
use tokio::time::sleep;

const SECOND: i64 = 1_000;
const MINUTE: i64 = 60 * SECOND;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

const PATCH: &str = "*** Begin Patch
*** Update File: .github/workflows/release.yml
@@ jobs:
   build:
-    runs-on: macos-14
+    runs-on: macos-15
     steps:
       - uses: actions/checkout@v5
+      - name: Pick the newest Xcode on the machine, so that the build uses the same one as the app does here
+        run: sudo xcode-select -s /Applications/Xcode.app
*** End Patch";

const ANSWER: &str = "It was the **retry timer**. Each failed sign-in doubled the wait, but nothing \
reset it once one had worked, so the next slow answer already counted as the fifth.

## What I changed

- `session.rs` resets the wait after every sign-in that works
- `client.rs` gives a slow network 30 seconds instead of 8
- one new test signs in over a connection that drops every second packet

```rust
fn wait(&self) -> Duration {
    let failed = self.failed.load(Ordering::Relaxed).min(6);
    Duration::from_millis(250) * 2_u32.pow(failed)
}
```

| Network | Before | After |
| --- | --- | --- |
| Fast | 0.4 s | 0.4 s |
| Slow | timed out | 6.1 s |
| Drops packets | timed out | 11.8 s |

> The server still closes a sign-in after 60 seconds, so nothing waits longer than that.

The details are in [the notes on retries](https://example.test/retries). Größe, naïve and 日本語 come through too. ✅";

const SESSION: &str = r#"diff --git a/crates/client/src/session.rs b/crates/client/src/session.rs
index 3f1c2aa..9b04e1d 100644
--- a/crates/client/src/session.rs
+++ b/crates/client/src/session.rs
@@ -38,14 +38,18 @@ impl Session {
 
     /// Sign in, trying again for as long as the network may come back.
     pub async fn sign_in(&self, account: &Account) -> Result<Token> {
-        let wait = self.wait();
+        // One slow answer is not the fifth in a row.
+        let failed = self.failed.load(Ordering::Relaxed).min(6);
+        let wait = Duration::from_millis(250) * 2_u32.pow(failed);
         match timeout(TIMEOUT, self.ask(account)).await {
-            Ok(Ok(token)) => Ok(token),
+            Ok(Ok(token)) => {
+                self.failed.store(0, Ordering::Relaxed);
+                Ok(token)
+            }
             _ => {
                 self.failed.fetch_add(1, Ordering::Relaxed);
                 sleep(wait).await;
-                Err(Error::Slow("the server took more than 8 seconds to answer".into()))
+                Err(Error::Slow(format!("the server took more than {TIMEOUT:?} to answer")))
             }
         }
     }
@@ -71,7 +75,7 @@ impl Drop for Session {
     fn drop(&mut self) {
         // The server ends it by itself if this never arrives.
         if let Some(token) = self.token.take() {
-            let _ = self.leaving.try_send(token);
+            self.leaving.try_send(token).ok();
         }
     }
 }
"#;

const CLIENT: &str = "diff --git a/crates/client/src/client.rs b/crates/client/src/client.rs
index 81aa0c3..5d9be42 100644
--- a/crates/client/src/client.rs
+++ b/crates/client/src/client.rs
@@ -9,7 +9,7 @@ use crate::session::Session;
 
 /// How long the server may take to answer. A train in a tunnel needs most of
 /// it.
-const TIMEOUT: Duration = Duration::from_secs(8);
+const TIMEOUT: Duration = Duration::from_secs(30);
 
 pub struct Client {
     http: reqwest::Client,
";

const TEST: &str = "diff --git a/crates/client/tests/slow.rs b/crates/client/tests/slow.rs
new file mode 100644
index 0000000..c4d1f7e
--- /dev/null
+++ b/crates/client/tests/slow.rs
@@ -0,0 +1,18 @@
+//! Signing in over networks that drop packets.
+
+use client::{Account, Client};
+
+mod network;
+
+#[tokio::test]
+async fn it_signs_in_though_every_second_packet_is_lost() {
+    let network = network::dropping(2).await;
+    let client = Client::new(network.address());
+    for _ in 0..3 {
+        let account = Account::new(\"ada@example.test\", \"correct horse\");
+        let token = client.sign_in(&account).await.expect(\"it is only slow\");
+        assert!(!token.is_expired(), \"{token:?}\");
+    }
+    // It does not wait longer each time.
+    assert!(network.took() < std::time::Duration::from_secs(20));
+}
";

const NOTES: &str = "diff --git a/docs/old-retries.md b/docs/old-retries.md
deleted file mode 100644
index 77ab120..0000000
--- a/docs/old-retries.md
+++ /dev/null
@@ -1,4 +0,0 @@
-# Retries
-
-Each time a sign-in fails, the next one waits twice as long. There is no upper
-limit, which has been fine so far.
";

const MONEY: &str = "diff --git a/crates/money/src/currency.rs b/crates/money/src/currency.rs
index 0f3a9d1..6c2e8b7 100644
--- a/crates/money/src/currency.rs
+++ b/crates/money/src/currency.rs
@@ -21,6 +21,15 @@ impl Currency {
     pub fn digits(self) -> u32 {
         self.0.digits
     }
+
+    /// The smallest amount that is paid in cash, in its smallest unit.
+    pub fn step(self) -> i64 {
+        match self.code() {
+            \"CHF\" => 5,
+            _ => 1,
+        }
+    }
 }
";

const MOCKUP: &str = "<!doctype html>
<title>Sign in</title>
<style>
  :root { color-scheme: light dark; font: 16px/1.5 system-ui, sans-serif }
  body { min-height: 100vh; margin: 0; display: grid; place-items: center }
  form { width: min(20rem, 86vw); display: grid; gap: 0.75rem }
  h1, p { margin: 0 }
  h1 { font-size: 1.4rem }
  p { padding: 0.6rem 0.8rem; border-radius: 8px; background: #e2a64f33; font-size: 0.9rem }
  input, button { padding: 0.6rem 0.8rem; border: 1px solid #8886; border-radius: 8px; font: inherit }
  button { border: none; background: #3b6cf6; color: white; font-weight: 600 }
</style>
<form>
  <h1>Sign in</h1>
  <input type=\"email\" placeholder=\"Email\" required>
  <button>Continue</button>
  <p role=\"status\" hidden>This network is slow, so signing in can take a minute.</p>
</form>
<script>
  document.querySelector('form').addEventListener('submit', (event) => {
    event.preventDefault();
    document.querySelector('p').hidden = false;
  });
</script>";

fn result(id: &str, status: ToolStatus, output: &str) -> Event {
    Event::ToolResult {
        call_id: id.into(),
        status,
        output: output.into(),
        images: Vec::new(),
        subagent: None,
        page: None,
    }
}

fn read(id: &str, path: &str) -> Call {
    call(id, "read_file", json!({ "path": path }))
}

fn finished(outcome: Outcome) -> Event {
    Event::Finished { outcome }
}

fn failed(error: &str) -> Event {
    let error = error.into();
    finished(Outcome::Failed { error })
}

/// Its plan with the first `done` steps done, and at work on the next.
fn plans(id: &str, done: usize) -> Call {
    let steps = [
        "Find how each currency is rounded",
        "Add the smallest coin to each currency",
        "Round totals, not single items",
        "Test francs, crowns and forints",
        "Say it in the changelog",
    ];
    let status = |at: usize| match at.cmp(&done) {
        std::cmp::Ordering::Less => "completed",
        std::cmp::Ordering::Equal => "in_progress",
        std::cmp::Ordering::Greater => "pending",
    };
    let steps = steps.iter().enumerate();
    let steps = steps.map(|(at, step)| json!({"step": step, "status": status(at)}));
    call(
        id,
        "update_plan",
        json!({"plan": steps.collect::<Vec<_>>()}),
    )
}

fn asks_to_deploy(id: &str) -> Vec<Event> {
    let said =
        "The site has to be built where the deploy key is, so this cannot run in the sandbox.";
    let command =
        "make deploy ENVIRONMENT=production && curl -fsS https://docs.example.test/health";
    let arguments = json!({"command": command, "justification": said});
    vec![
        reply(
            "The tests pass, so this is ready to go out.",
            vec![call(id, "shell", arguments)],
        ),
        Event::Asked {
            call_id: id.into(),
            tool: "shell".into(),
            scope: command.into(),
            reason: format!("{said} It would reach your files, your network and your sign-ins."),
            reviewer: Some("You asked for a build, but this also deploys to production.".into()),
            secrets: Vec::new(),
        },
    ]
}

fn asks_to_edit(id: &str) -> Vec<Event> {
    vec![
        reply("", vec![call(id, "apply_patch", json!({ "patch": PATCH }))]),
        Event::Asked {
            call_id: id.into(),
            tool: "apply_patch".into(),
            scope: ".github/workflows/release.yml".into(),
            reason: "Change files that need your permission?".into(),
            reviewer: Some("You asked to confirm changes to the release workflow.".into()),
            secrets: Vec::new(),
        },
    ]
}

/// The one that shows about all there is to show, each event with how long
/// ago it was.
fn long(memory: &Memory) -> Vec<(Event, i64)> {
    let looked = Event::ToolResult {
        call_id: "shot".into(),
        status: ToolStatus::Ok,
        output: "The image is attached.".into(),
        images: vec![memory.image()],
        subagent: None,
        page: None,
    };
    let showed = Event::ToolResult {
        call_id: "g".into(),
        status: ToolStatus::Ok,
        output: "The user can see it now.".into(),
        images: Vec::new(),
        subagent: None,
        page: Some(MOCKUP.into()),
    };
    let mut events: Vec<(Event, i64)> = Vec::new();
    for turn in 1..=40 {
        let ago = 2 * DAY - turn * MINUTE;
        events.push((Event::user(format!("Question {turn} from before")), ago));
        events.push((reply(&format!("Answer {turn}."), vec![]), ago));
        events.push((finished(Outcome::Done), ago));
    }
    let deny = Event::Answered {
        call_id: "e".into(),
        answer: Answer::No,
        by: Answerer::Reviewer,
        reason: Some("It would replace what others pushed, and nobody asked for that".into()),
    };
    let search = Event::Browsed {
        step: Browse::Search {
            queries: vec!["exponential backoff reset after success".into()],
        },
    };
    let others = json!({"description": "check the other clients",
                        "task": "Look for the same mistake in the other clients."});
    let slow = json!({"path": "/tmp/slow.html",
                      "title": "Sign-in screen with a notice for slow networks"});
    let failing = "running 14 tests\ntest session::slow ... FAILED\n\ntest result: FAILED. \
                   13 passed; 1 failed";
    let first = [
        Event::user(
            "Why does signing in time out on slow networks? It worked last week, and I see it \
             only on the train.",
        ),
        reply(
            "I'll look at how the client waits first.",
            vec![
                shell("a", "rg -n 'timeout' --type rust"),
                read("b", "crates/client/src/session.rs"),
                read("c", "crates/client/src/client.rs"),
                shell("d", "cargo test -p client"),
            ],
        ),
        result(
            "a",
            ToolStatus::Ok,
            "crates/client/src/session.rs:41: const TIMEOUT: Duration = Duration::from_secs(8);",
        ),
        result("b", ToolStatus::Ok, "fn wait(&self) -> Duration {"),
        result("c", ToolStatus::Ok, "pub struct Client {"),
        result("d", ToolStatus::Error, failing),
        search,
        reply(
            "That test already fails, which is a good place to start.",
            vec![call(
                "shot",
                "view_image",
                json!({"path": "docs/retries.png"}),
            )],
        ),
        looked,
        reply("", vec![shell("e", "git push --force origin main")]),
        deny,
        result("e", ToolStatus::Error, "Not allowed."),
        reply("", vec![call("f", "subagent", others)]),
        result(
            "f",
            ToolStatus::Ok,
            "The **CLI** has the same timer. The others do not retry.",
        ),
        reply(ANSWER, vec![]),
        finished(Outcome::Done),
    ];
    let second = [
        Event::user("Mock up how we could tell people that the network is slow"),
        reply("", vec![call("g", "show_page", slow)]),
        showed,
        reply("The notice comes once you press **Continue**.", vec![]),
        finished(Outcome::Done),
    ];
    let steps = (0..).zip(first);
    events.extend(steps.map(|(at, event)| (event, HOUR - at * 17 * SECOND)));
    let steps = (0..).zip(second);
    events.extend(steps.map(|(at, event)| (event, 31 * MINUTE - at * 23 * SECOND)));
    events
}

fn models() -> Models {
    let all = ["low", "medium", "high", "xhigh"];
    let mut list = vec![
        model("gpt-6.2-sol", "GPT-6.2 Sol", &all, "medium"),
        model("gpt-6.2-luna", "GPT-6.2 Luna", &all[..3], "low"),
        ModelChoice {
            id: "gpt-6-lite".into(),
            name: "GPT-6 Lite".into(),
            ..ModelChoice::default()
        },
    ];
    list.extend(claude::models());
    list.extend(runner_core::copilot::models());
    Models {
        list,
        model: "gpt-6.2-sol".into(),
        effort: Some("xhigh".into()),
    }
}

fn folders() -> Vec<Folder> {
    let folder = |path: &str, copies, copy, busy| Folder {
        name: path.rsplit('/').next().unwrap().into(),
        path: Some(path.into()),
        copies,
        copy,
        busy,
    };
    let long = "~/code/clients/northwind-trading/storefront-and-checkout-service";
    vec![
        folder("~/code/calculator", true, true, false),
        folder("~/code/docs-site", true, false, true),
        Folder::none(),
        folder("~/code/website", true, false, false),
        folder("~/Documents/Notes", false, false, false),
        folder(long, true, true, false),
    ]
}

fn plan(minutes: i64, used_percent: f64, resets_in: i64) -> Window {
    Window {
        minutes: Some(minutes),
        used_percent,
        resets_at: Some((now() + resets_in) / 1000),
    }
}

fn limits() -> Vec<(Provider, api::Result<Allowance>)> {
    let windows = |windows| Limits {
        windows,
        reached: false,
        at: now() / 1000,
    };
    let chatgpt = Allowance {
        credits: Some("12 credits left.".into()),
        ..windows(vec![
            plan(300, 38.0, 2 * HOUR + 14 * MINUTE),
            plan(10_080, 61.0, 3 * DAY),
        ])
        .into()
    };
    let claude = Allowance {
        named: vec![("Opus".into(), plan(10_080, 12.0, 5 * DAY))],
        ..windows(vec![
            plan(300, 94.0, 47 * MINUTE),
            plan(10_080, 55.0, 5 * DAY),
        ])
        .into()
    };
    vec![
        (Provider::ChatGpt, Ok(chatgpt)),
        (Provider::Claude, Ok(claude)),
        (Provider::Copilot, Ok(Allowance::default())),
    ]
}

fn changed(path: &str, lines: (usize, usize), patch: &str) -> Changed {
    Changed {
        path: path.into(),
        lines: Some(lines),
        was: !patch.contains("\nnew file mode"),
        is: !patch.contains("\ndeleted file mode"),
        now: "abc".into(),
        others: false,
        patch: Some(patch.into()),
    }
}

/// What the run about slow networks changed, a long file and an image too.
fn changes() -> Changes {
    let mut lock = String::from(
        "diff --git a/Cargo.lock b/Cargo.lock\nindex 1..2 100644\n--- a/Cargo.lock\n\
         +++ b/Cargo.lock\n@@ -1,2 +1,2402 @@\n # This file is generated by Cargo.\n version = 4\n",
    );
    for at in 0..600 {
        lock.push_str(&format!(
            "+\n+[[package]]\n+name = \"package-{at}\"\n+version = \"1.{at}.0\"\n"
        ));
    }
    let image = Changed {
        lines: None,
        patch: None,
        ..changed("docs/retries.png", (0, 0), "")
    };
    let client = Changed {
        others: true,
        ..changed("crates/client/src/client.rs", (1, 1), CLIENT)
    };
    Changes {
        files: vec![
            changed("Cargo.lock", (2400, 0), &lock),
            client,
            changed("crates/client/src/session.rs", (10, 5), SESSION),
            changed("crates/client/tests/slow.rs", (18, 0), TEST),
            changed("docs/old-retries.md", (0, 4), NOTES),
            image,
        ],
    }
}

/// Where that work stands before it is committed, after, and once pushed.
fn shipping(step: usize) -> Shipping {
    let about = "Commits all of the copy’s work to the branch below, as Ada Lovelace \
                 <ada@example.test>. Your own folder stays as it is. Your Git hooks do not run, as \
                 they could start what the agent changed outside its limits.";
    let push = "Sends 1 commit on fix/slow-sign-in, as at commit 9b04e1d2, to the branch \
                fix/slow-sign-in on origin, at git@github.com:example/client.git. It uses your own \
                Git sign-in, but your Git hooks do not run, so a pre-push hook does not either.";
    let files = changes().files.into_iter().map(|file| file.path);
    let branch = "fix/slow-sign-in".to_owned();
    match step {
        0 => Shipping {
            told: "On no branch yet".into(),
            commit: Some(ToCommit {
                about: about.into(),
                files: files.collect(),
                branch: Some(branch),
            }),
            ..Shipping::default()
        },
        1 => Shipping {
            told: format!("On {branch}, 1 commit not pushed to origin"),
            push: Some(ToPush {
                about: push.into(),
                branch,
                shown: "1".into(),
            }),
            ..Shipping::default()
        },
        _ => Shipping {
            told: format!("On {branch}, all pushed to origin"),
            pull: Some("https://github.com/example/client/compare/main...fix/slow-sign-in".into()),
            ..Shipping::default()
        },
    }
}

fn samples(memory: &Memory) {
    let now = now();
    let sample = |id: &str, title: &str, project: &str, status, ago: i64| Run {
        title: title.into(),
        project: project.into(),
        folder: format!("~/code/{project}"),
        status,
        asks: status == Status::Asking,
        model: "gpt-6.2-sol".into(),
        updated_at: now - ago,
        ..run(id)
    };
    // Each `every` milliseconds after the one before, the last `ago`.
    let add = |run: Run, every: i64, events: Vec<Event>| {
        let (last, end) = (events.len() as i64 - 1, run.updated_at);
        let events = (0..).zip(events);
        let events = events.map(|(at, event)| (event, Some(end - (last - at) * every)));
        memory.add_timed(run, events.collect());
    };
    let title = "Deploy the documentation site once all of its tests pass, and check that it is up";
    let mut events = vec![
        Event::user("Ship the docs once they build"),
        reply("", vec![shell("t", "make test")]),
        result("t", ToolStatus::Ok, "ok"),
    ];
    events.extend(asks_to_deploy("a"));
    team::samples(memory);
    add(
        sample("deploy", title, "docs-site", Status::Asking, 4 * MINUTE),
        40 * SECOND,
        events,
    );
    let title = "Round Swiss francs to five centimes";
    let working = vec![
        Event::user("Rounding is off by a cent for Swiss francs. Can you fix that?"),
        reply(
            "Francs have no coin below five centimes, so the smallest coin has to be part of each \
             currency.",
            vec![plans("p", 0), shell("a", "rg -n 'fn round' crates")],
        ),
        result("p", ToolStatus::Ok, "Plan updated."),
        result(
            "a",
            ToolStatus::Ok,
            "crates/money/src/round.rs:12: pub fn round(",
        ),
        reply(
            "",
            vec![
                read("b", "crates/money/src/currency.rs"),
                read("c", "crates/money/src/round.rs"),
            ],
        ),
        result("b", ToolStatus::Ok, "pub struct Currency"),
        result("c", ToolStatus::Ok, "pub fn round("),
        reply("", vec![plans("q", 1)]),
        result("q", ToolStatus::Ok, "Plan updated."),
        reply(
            "",
            vec![call(
                "d",
                "apply_patch",
                json!({"patch": "*** Begin Patch\n*** Update File: crates/money/src/currency.rs\n@@ impl Currency\n+    pub fn step(self) -> i64 {\n*** End Patch"}),
            )],
        ),
        result("d", ToolStatus::Ok, "Done."),
        reply(
            "",
            vec![shell(
                "e",
                "cargo test -p money --test rounding -- --nocapture --test-threads 1",
            )],
        ),
    ];
    add(
        sample("working", title, "calculator", Status::Running, 0),
        9 * SECOND,
        working,
    );
    let mut files = Changes::default();
    let path = "crates/money/src/currency.rs";
    files.files.push(changed(path, (8, 0), MONEY));
    let told = "On main, all pushed to origin".into();
    let shipping_now = Shipping {
        told,
        ..Shipping::default()
    };
    memory.worked("working", files, shipping_now);
    let mut events = vec![Event::user("Move the release build to the new runners")];
    events.extend(asks_to_edit("a"));
    let title = "Move the release build to new runners";
    add(
        sample("edit", title, "grateful-next", Status::Asking, 9 * MINUTE),
        20 * SECOND,
        events,
    );
    let title = "Why signing in times out on slow networks";
    let slow = Run {
        model: claude::DEFAULT_MODEL.into(),
        effort: None,
        unread: true,
        ..sample("long", title, "client", Status::Done, 26 * MINUTE)
    };
    let events = long(memory).into_iter();
    let events = events.map(|(event, ago)| (event, Some(now - ago)));
    memory.add_timed(slow, events.collect());
    memory.worked("long", changes(), shipping(0));
    let settings = Run {
        // On no list any more.
        model: "gpt-5-codex-preview".into(),
        unread: true,
        ..sample(
            "failed",
            "Keep settings in SQLite",
            "calculator",
            Status::Failed,
            3 * HOUR,
        )
    };
    let error = "the model provider is overloaded. Send a message to go on.";
    add(
        settings,
        MINUTE,
        vec![Event::user("Move the settings to SQLite"), failed(error)],
    );
    let title = "Try the new date picker";
    add(
        sample("stopped", title, "website", Status::Stopped, 7 * HOUR),
        MINUTE,
        vec![
            Event::user("Try the new date picker"),
            reply("", vec![shell("a", "npm run dev")]),
            result("a", ToolStatus::Interrupted, ""),
            finished(Outcome::Stopped),
        ],
    );
    let title = "Write release notes for 1.8";
    add(
        sample("cut", title, "grateful-next", Status::Interrupted, DAY),
        MINUTE,
        vec![
            Event::user("Write the release notes"),
            reply("", vec![shell("a", "git log --oneline v1.7..")]),
        ],
    );
    let title = "Rename the exporter crate";
    add(
        sample("moved", title, "exporter", Status::Moved, 2 * DAY),
        MINUTE,
        vec![
            Event::user("Rename it"),
            Event::Moved {
                to: Place::Cloud,
                left: vec![".env".into()],
            },
        ],
    );
    for (at, (title, project, said)) in (0..).zip([
        (
            "Sort imports",
            "website",
            "All 214 files sort their imports the same way now.",
        ),
        (
            "Drop Python 3.9",
            "exporter",
            "CI and the packages start at 3.10. Two shims are gone.",
        ),
        (
            "Find who still calls the old endpoint",
            "client",
            "Only the Android app does, in 4.1 and older.",
        ),
        (
            "Shorter error messages",
            "client",
            "The longest one fits on a phone in two lines.",
        ),
        (
            "Faster cold start",
            "website",
            "It starts in 380 ms instead of 1.2 s. Fonts were most of that.",
        ),
        (
            "Dark mode for emails",
            "website",
            "They follow the reader’s setting, but for Outlook on Windows.",
        ),
        (
            "Update the lockfile",
            "calculator",
            "11 packages are newer, and none of them breaks anything.",
        ),
        (
            "Explain the cache",
            "calculator",
            "It keeps each result for as long as the file it is from stays the same.",
        ),
        (
            "Split the big test",
            "exporter",
            "It is now six, which run at the same time.",
        ),
    ]) {
        add(
            sample(
                &format!("old-{at}"),
                title,
                project,
                Status::Done,
                (3 + 4 * at) * DAY,
            ),
            40 * SECOND,
            vec![
                Event::user(title),
                reply("", vec![shell("a", "rg -l TODO")]),
                result("a", ToolStatus::Ok, ""),
                reply(said, vec![]),
                finished(Outcome::Done),
            ],
        );
    }
}

/// The made-up agent of `run`, which is told `message`.
struct Agent {
    memory: Memory,
    run: String,
}

impl Agent {
    fn is(&self, status: Status) {
        self.memory.set(&self.run, |run| {
            run.asks = status == Status::Asking;
            run.unread = matches!(status, Status::Done | Status::Failed);
            run.status = status;
            run.updated_at = now();
        });
    }

    fn save(&self, event: Event) {
        self.memory.save_at(&self.run, event, Some(now()));
    }

    async fn think(&self, about: &str) {
        self.memory.think(&self.run, &format!("**{about}**\n\n"));
        sleep(Duration::from_millis(1200)).await;
    }

    /// Take what the user wrote meanwhile. The last of it, if there was any.
    fn reads(&self) -> Option<String> {
        let mut last = None;
        for message in self.memory.waited(&self.run) {
            self.save(message.event());
            last = Some(message.text);
        }
        last
    }

    async fn work(self) {
        self.is(Status::Running);
        sleep(Duration::from_millis(700)).await;
        while let Some(text) = self.reads() {
            self.turn(text.trim()).await;
        }
        self.is(Status::Done);
    }

    async fn turn(&self, text: &str) {
        self.think("Working out what is meant").await;
        let ask = match text {
            "ask" => Some(asks_to_deploy("q")),
            "patch" => Some(asks_to_edit("q")),
            _ => None,
        };
        if let Some(events) = ask {
            events.into_iter().for_each(|event| self.save(event));
            self.is(Status::Asking);
            return std::future::pending().await;
        }
        if text == "fail" {
            self.save(failed(
                "the model provider is overloaded. Send a message to go on.",
            ));
            self.is(Status::Failed);
            return std::future::pending().await;
        }
        let files = ["currency.rs", "round.rs", "money.rs", "parse.rs", "lib.rs"];
        let reads = files
            .iter()
            .map(|file| read(file, &format!("crates/money/src/{file}")));
        self.save(reply("I'll read how it is done now.", reads.collect()));
        for file in files {
            sleep(Duration::from_millis(350)).await;
            self.save(result(file, ToolStatus::Ok, "fn round() {}"));
        }
        if text == "work" {
            self.save(reply("", vec![shell("w", "sleep 1000")]));
            return std::future::pending().await;
        }
        self.think("Putting it together").await;
        let letters: Vec<char> = ANSWER.chars().collect();
        for some in letters.chunks(4) {
            self.memory
                .live(&self.run, &some.iter().collect::<String>());
            sleep(Duration::from_millis(12)).await;
        }
        self.save(reply(ANSWER, vec![]));
        self.save(finished(Outcome::Done));
    }

    /// Go on once the user answered the question it asked.
    async fn answered(self, yes: bool) {
        let events = remote::Place::events(&self.memory, &self.run).await;
        let Some(Event::Asked { call_id, .. }) = events.unwrap().pop() else {
            return;
        };
        self.save(Event::Answered {
            call_id: call_id.clone(),
            answer: if yes { Answer::Once } else { Answer::No },
            by: Answerer::User,
            reason: None,
        });
        self.is(Status::Running);
        sleep(Duration::from_millis(2500)).await;
        let (status, said) = match yes {
            true => (ToolStatus::Ok, "It is up."),
            false => (ToolStatus::Error, "Then I leave it as it is."),
        };
        self.save(result(&call_id, status, "HTTP/2 200"));
        self.save(reply(said, vec![]));
        self.save(finished(Outcome::Done));
        self.is(Status::Done);
    }

    async fn stop(self) {
        let events = remote::Place::events(&self.memory, &self.run).await;
        for call in runner_core::event::unanswered(&events.unwrap()) {
            self.save(result(&call.id, ToolStatus::Interrupted, ""));
        }
        self.save(finished(Outcome::Stopped));
        self.is(Status::Stopped);
    }
}

/// What the run that is at work from the start does all the time.
async fn busy(agent: Agent) {
    let think = async || {
        for about in [
            "Reading how totals are rounded",
            "Weighing where the smallest coin belongs",
            "Checking what crowns and forints do",
        ] {
            sleep(Duration::from_secs(6)).await;
            agent.think(about).await;
        }
    };
    think().await;
    agent.save(result("e", ToolStatus::Ok, "ok"));
    agent.save(reply(
        "",
        vec![plans("r", 2), shell("w", "cargo test -p money")],
    ));
    agent.save(result("r", ToolStatus::Ok, "Plan updated."));
    loop {
        think().await;
    }
}

#[tokio::test]
#[ignore = "it serves the page until it is stopped"]
async fn page() {
    let (memory, mut did) = Memory::new();
    samples(&memory);
    memory.offer(models(), folders());
    memory.used(limits());
    memory.copying_takes(Duration::from_secs(3));
    let url = memory.serve(0).await.replace("127.0.0.1", "localhost");
    let codes = memory.clone();
    tokio::spawn(async move {
        loop {
            if codes.code_used() {
                println!("Open {url}/#pair={}", codes.code());
            }
            sleep(Duration::from_millis(200)).await;
        }
    });
    let agent = |run: &str| Agent {
        memory: memory.clone(),
        run: run.into(),
    };
    let mut turns: HashMap<String, JoinHandle<()>> = HashMap::new();
    turns.insert("working".into(), tokio::spawn(busy(agent("working"))));
    let payment = format!("{}/payment", team::TEAM);
    turns.insert(payment, tokio::spawn(team::works(memory.clone())));
    while let Some((run, did)) = did.recv().await {
        let at_work = |turns: &HashMap<String, JoinHandle<()>>| {
            turns.get(&run).is_some_and(|turn| !turn.is_finished())
        };
        match did {
            Did::Start(new) => {
                memory.wait(&run, vec![new.prompt]);
                let turn = tokio::spawn(agent(&run).work());
                turns.insert(run, turn);
            }
            Did::Send(message) if message.text.trim() == "remove" => {
                let phones = memory.phones();
                phones.iter().for_each(|phone| memory.remove(phone));
            }
            Did::Send(message) => {
                let mut waits = memory.waited(&run);
                waits.push(message);
                memory.wait(&run, waits);
                let status = memory.listed(&run).status;
                let idle = matches!(status, Status::Asking | Status::Failed);
                if idle || !at_work(&turns) {
                    let turn = tokio::spawn(agent(&run).work());
                    if let Some(last) = turns.insert(run, turn) {
                        last.abort();
                    }
                }
            }
            Did::ReadNow => {
                let turn = tokio::spawn(agent(&run).work());
                if let Some(last) = turns.insert(run, turn) {
                    last.abort();
                }
            }
            Did::Choose(model, effort) => {
                memory.set(&run, |run| {
                    run.model = model.unwrap_or(run.model.clone());
                    let effort = effort.or(run.effort.take());
                    run.effort = effort_for(&models().list, &run.model, effort.as_deref());
                });
            }
            Did::Answer(_, yes) => {
                let turn = tokio::spawn(agent(&run).answered(yes));
                if let Some(last) = turns.insert(run, turn) {
                    last.abort();
                }
            }
            Did::Stop => {
                if let Some(last) = turns.remove(&run) {
                    last.abort();
                }
                agent(&run).stop().await;
            }
            Did::Commit(_) => memory.worked(&run, changes(), shipping(1)),
            Did::Push(_) => memory.worked(&run, changes(), shipping(2)),
            Did::Unsend(..) | Did::Rename(_) | Did::Saw | Did::Undo(_) | Did::Redo => {}
            did => {
                let started = team::does(&memory, &mut turns, &run, did).await;
                if let Some(started) = started {
                    let turn = tokio::spawn(agent(&started).work());
                    turns.insert(started, turn);
                }
            }
        }
    }
}
