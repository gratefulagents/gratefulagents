//! The page with made-up runs, to look at it in a browser:
//!
//! ```sh
//! cargo test -p remote --test page -- --ignored --nocapture
//! ```
//!
//! What is written to a run, or to start one, says what its made-up agent
//! does: "ask" or "patch" has it ask something, "fail" has it fail, "work" has
//! it work until it is stopped, "remove" signs the phone out, and all else is
//! answered. The bell notifies a real browser too, through its push service.

mod common;

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use api::Status;
use common::{Did, Memory, call, model, reply, run, shell};
use remote::{Folder, Models, Run};
use runner_core::claude;
use runner_core::event::{Answer, Answerer, Browse, Event, Outcome, ToolStatus};
use runner_core::model::{ModelChoice, effort_for};
use serde_json::json;
use tokio::time::sleep;

const MINUTE: i64 = 60_000;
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

fn now() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    now.as_millis() as i64
}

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

fn read(id: &str, path: &str) -> runner_core::event::Call {
    call(id, "read_file", json!({ "path": path }))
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
            secrets: Vec::new(),
        },
    ]
}

/// The one that shows about all there is to show.
fn long(memory: &Memory) -> Vec<Event> {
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
    let finished = |outcome| Event::Finished { outcome };
    let mut events: Vec<Event> = Vec::new();
    for turn in 1..=40 {
        events.push(Event::user(format!("Question {turn} from before")));
        events.push(reply(&format!("Answer {turn}."), vec![]));
        events.push(finished(Outcome::Done));
    }
    events.extend([
        Event::user("Why does signing in time out on slow networks? It worked last week, and I see it only on the train."),
        reply(
            "I'll look at how the client waits first.",
            vec![
                shell("a", "rg -n 'timeout' --type rust"),
                read("b", "crates/client/src/session.rs"),
                read("c", "crates/client/src/client.rs"),
                shell("d", "cargo test -p client"),
            ],
        ),
        result("a", ToolStatus::Ok, "crates/client/src/session.rs:41: const TIMEOUT: Duration = Duration::from_secs(8);"),
        result("b", ToolStatus::Ok, "fn wait(&self) -> Duration {"),
        result("c", ToolStatus::Ok, "pub struct Client {"),
        result("d", ToolStatus::Error, "running 14 tests\ntest session::slow ... FAILED\n\ntest result: FAILED. 13 passed; 1 failed"),
        Event::Browsed {
            step: Browse::Search {
                queries: vec!["exponential backoff reset after success".into()],
            },
        },
        reply("That test already fails, which is a good place to start.", vec![call("shot", "view_image", json!({"path": "docs/retries.png"}))]),
        looked,
        reply("", vec![shell("e", "git push --force origin main")]),
        Event::Answered {
            call_id: "e".into(),
            answer: Answer::No,
            by: Answerer::Reviewer,
            reason: Some("It would replace what others pushed, and nobody asked for that".into()),
        },
        result("e", ToolStatus::Error, "Not allowed."),
        reply("", vec![call("f", "subagent", json!({"description": "check the other clients", "task": "Look for the same mistake in the other clients."}))]),
        result("f", ToolStatus::Ok, "The **CLI** has the same timer. The others do not retry."),
        reply(ANSWER, vec![]),
        finished(Outcome::Done),
        Event::user("Mock up how we could tell people that the network is slow"),
        reply("", vec![call("g", "show_page", json!({"path": "/tmp/slow.html", "title": "Sign-in screen with a notice for slow networks"}))]),
        showed,
        reply("The notice comes once you press Continue.", vec![]),
        finished(Outcome::Done),
    ]);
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
    let working = vec![
        Event::user("Rounding is off by a cent for Swiss francs. Can you fix that?"),
        reply(
            "Francs round to 0.05, so I'll add that per currency.",
            vec![
                shell(
                    "a",
                    "cargo test -p money --test rounding -- --nocapture --test-threads 1",
                ),
                read("b", "crates/money/src/currency.rs"),
            ],
        ),
    ];
    memory.add(
        sample(
            "working",
            "Round Swiss francs to five centimes",
            "calculator",
            Status::Running,
            0,
        ),
        working,
    );
    let title = "Deploy the documentation site once all of its tests pass, and check that it is up";
    let mut events = vec![Event::user("Ship the docs once they build")];
    events.extend(asks_to_deploy("a"));
    memory.add(
        sample("deploy", title, "docs-site", Status::Asking, 4 * MINUTE),
        events,
    );
    let mut events = vec![Event::user("Move the release build to the new runners")];
    events.extend(asks_to_edit("a"));
    memory.add(
        sample(
            "edit",
            "Move the release build to new runners",
            "grateful-next",
            Status::Asking,
            9 * MINUTE,
        ),
        events,
    );
    memory.add(
        Run {
            model: claude::DEFAULT_MODEL.into(),
            effort: None,
            ..sample(
                "long",
                "Why signing in times out on slow networks",
                "client",
                Status::Done,
                26 * MINUTE,
            )
        },
        long(memory),
    );
    let failed = |error: &str| Event::Finished {
        outcome: Outcome::Failed {
            error: error.into(),
        },
    };
    memory.add(
        Run {
            // On no list any more.
            model: "gpt-5-codex-preview".into(),
            ..sample(
                "failed",
                "Keep settings in SQLite",
                "calculator",
                Status::Failed,
                3 * HOUR,
            )
        },
        vec![
            Event::user("Move the settings to SQLite"),
            failed("the model provider is overloaded. Send a message to go on."),
        ],
    );
    memory.add(
        sample(
            "stopped",
            "Try the new date picker",
            "website",
            Status::Stopped,
            7 * HOUR,
        ),
        vec![
            Event::user("Try the new date picker"),
            reply("", vec![shell("a", "npm run dev")]),
            Event::Finished {
                outcome: Outcome::Stopped,
            },
        ],
    );
    memory.add(
        sample(
            "cut",
            "Write release notes for 1.8",
            "grateful-next",
            Status::Interrupted,
            DAY,
        ),
        vec![Event::user("Write the release notes")],
    );
    memory.add(
        sample(
            "moved",
            "Rename the exporter crate",
            "exporter",
            Status::Moved,
            2 * DAY,
        ),
        vec![Event::user("Rename it")],
    );
    for (at, title) in [
        "Sort imports",
        "Drop Python 3.9",
        "Find who still calls the old endpoint",
        "Shorter error messages",
        "Faster cold start",
        "Dark mode for emails",
        "Update the lockfile",
        "Explain the cache",
        "Split the big test",
    ]
    .into_iter()
    .enumerate()
    {
        let at = at as i64;
        memory.add(
            sample(
                &format!("old-{at}"),
                title,
                "website",
                Status::Done,
                (3 + 4 * at) * DAY,
            ),
            vec![Event::user(title), reply("Done.", vec![])],
        );
    }
}

/// Take a turn as the made-up agent of `run`, which was told `text`.
async fn turn(memory: Memory, run: String, text: String) {
    let run = run.as_str();
    let working = |status| {
        memory.set(run, |run| {
            run.status = status;
            run.asks = status == Status::Asking;
            run.updated_at = now();
        })
    };
    memory.wait(run, &[&text]);
    working(Status::Running);
    sleep(Duration::from_millis(700)).await;
    memory.save(run, Event::user(&text));
    memory.wait(run, &[]);
    sleep(Duration::from_millis(900)).await;
    let ask = match text.trim() {
        "ask" => Some(asks_to_deploy("q")),
        "patch" => Some(asks_to_edit("q")),
        _ => None,
    };
    if let Some(events) = ask {
        events.into_iter().for_each(|event| memory.save(run, event));
        return working(Status::Asking);
    }
    if text.trim() == "fail" {
        let error = "the model provider is overloaded. Send a message to go on.".into();
        memory.save(
            run,
            Event::Finished {
                outcome: Outcome::Failed { error },
            },
        );
        return working(Status::Failed);
    }
    let files = [
        "currency.rs",
        "round.rs",
        "money.rs",
        "parse.rs",
        "display.rs",
        "lib.rs",
    ];
    let reads = files
        .iter()
        .map(|file| read(file, &format!("crates/money/src/{file}")));
    memory.save(run, reply("I'll read how it is done now.", reads.collect()));
    for file in files {
        sleep(Duration::from_millis(350)).await;
        memory.save(run, result(file, ToolStatus::Ok, "fn round() {}"));
    }
    if text.trim() == "work" {
        memory.save(run, reply("", vec![shell("w", "sleep 1000")]));
        std::future::pending::<()>().await;
    }
    let letters: Vec<char> = ANSWER.chars().collect();
    for some in letters.chunks(4) {
        memory.live(run, &some.iter().collect::<String>());
        sleep(Duration::from_millis(12)).await;
    }
    memory.save(run, reply(ANSWER, vec![]));
    memory.save(
        run,
        Event::Finished {
            outcome: Outcome::Done,
        },
    );
    working(Status::Done);
}

#[tokio::test]
#[ignore = "it serves the page until it is stopped"]
async fn page() {
    let (memory, mut did) = Memory::new();
    samples(&memory);
    memory.offer(models(), folders());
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
    let mut turns: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
    while let Some((run, did)) = did.recv().await {
        let last = turns.remove(&run);
        match did {
            Did::Start(new) => {
                let turn = turn(memory.clone(), run.clone(), new.text);
                turns.insert(run, tokio::spawn(turn));
            }
            Did::Choose(model, effort) => {
                turns.extend(last.map(|last| (run.clone(), last)));
                memory.set(&run, |run| {
                    run.model = model.unwrap_or(run.model.clone());
                    let effort = effort.or(run.effort.take());
                    run.effort = effort_for(&models().list, &run.model, effort.as_deref());
                });
            }
            Did::Send(text) if text.trim() == "remove" => {
                memory
                    .phones()
                    .iter()
                    .for_each(|phone| memory.remove(phone));
            }
            Did::Send(text) => {
                turns.insert(run.clone(), tokio::spawn(turn(memory.clone(), run, text)));
            }
            Did::Answer(_, yes) => {
                let events = remote::Place::events(&memory, &run).await.unwrap();
                let Some(Event::Asked { call_id, .. }) = events.last() else {
                    continue;
                };
                let answer = match yes {
                    true => Answer::Once,
                    false => Answer::No,
                };
                memory.save(
                    &run,
                    Event::Answered {
                        call_id: call_id.clone(),
                        answer,
                        by: Answerer::User,
                        reason: None,
                    },
                );
                memory.set(&run, |run| {
                    (run.status, run.asks) = (Status::Running, false)
                });
                sleep(Duration::from_millis(1500)).await;
                let status = match yes {
                    true => ToolStatus::Ok,
                    false => ToolStatus::Error,
                };
                memory.save(&run, result(call_id, status, "It is up."));
                memory.save(
                    &run,
                    reply(
                        if yes {
                            "It is up."
                        } else {
                            "Then I leave it as it is."
                        },
                        vec![],
                    ),
                );
                memory.save(
                    &run,
                    Event::Finished {
                        outcome: Outcome::Done,
                    },
                );
                memory.set(&run, |run| run.status = Status::Done);
            }
            Did::Stop => {
                if let Some(last) = last {
                    last.abort();
                }
                let events = remote::Place::events(&memory, &run).await.unwrap();
                for call in runner_core::event::unanswered(&events) {
                    memory.save(&run, result(&call.id, ToolStatus::Interrupted, ""));
                }
                memory.save(
                    &run,
                    Event::Finished {
                        outcome: Outcome::Stopped,
                    },
                );
                memory.set(&run, |run| {
                    (run.status, run.asks) = (Status::Stopped, false)
                });
            }
        }
    }
}
