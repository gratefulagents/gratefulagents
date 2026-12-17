//! Subagents: the agent hands parts of its work to others, which report back.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rig_core::http_client::{
    Bytes, DynHttpClient, HttpClientExt, LazyBody, MultipartForm, Request, Response,
    Result as Sent, StreamingResponse,
};
use rig_core::test_utils::{CapturedHttpRequest, MockHttpResponse, SequencedHttpClient};
use runner_core::event::{Answer, Event, Outcome, ToolStatus};
use serde_json::{Value, json};
use service::{Run, Service, Status, Update};
use tempfile::TempDir;

/// An unsigned token for `acct_1` that expires in 2100.
const TOKEN: &str = "e30.eyJleHAiOjQxMDI0NDQ4MDAsImh0dHBzOi8vYXBpLm9wZW5haS5jb20vYXV0aCI6eyJjaGF0Z3B0X2FjY291bnRfaWQiOiJhY2N0XzEifX0.sig";

fn reply(output: &[Value]) -> MockHttpResponse {
    let mut events = Vec::new();
    for (index, item) in output.iter().enumerate() {
        events.push(
            json!({"type": "response.output_item.added", "output_index": index, "item": item}),
        );
        events.push(
            json!({"type": "response.output_item.done", "output_index": index, "item": item}),
        );
    }
    events.push(json!({"type": "response.completed", "response": {
        "id": "resp_1", "object": "response", "created_at": 0, "status": "completed",
        "model": "gpt-test", "output": output,
        "usage": {"input_tokens": 3, "output_tokens": 1, "total_tokens": 4},
    }}));
    let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    MockHttpResponse::success_typed(body, "text/event-stream")
}

fn says(text: &str) -> MockHttpResponse {
    reply(&[
        json!({"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
               "content": [{"type": "output_text", "text": text, "annotations": []}]}),
    ])
}

fn call(id: &str, name: &str, arguments: Value) -> Value {
    json!({"type": "function_call", "id": format!("fc_{id}"), "call_id": id, "name": name,
           "arguments": arguments.to_string(), "status": "completed"})
}

fn hands(id: &str, task: &str) -> Value {
    call(
        id,
        "subagent",
        json!({"description": "look into it", "task": task}),
    )
}

fn runs(id: &str, command: &str) -> MockHttpResponse {
    reply(&[call(id, "shell", json!({"command": command}))])
}

fn body(request: &CapturedHttpRequest) -> Value {
    serde_json::from_slice(&request.body).unwrap()
}

fn tools(request: &CapturedHttpRequest) -> Vec<String> {
    let body = body(request);
    let tools = body["tools"].as_array().cloned().unwrap_or_default();
    let names = tools.iter().filter_map(|tool| tool["name"].as_str());
    names.map(String::from).collect()
}

struct Fixture {
    _home: TempDir,
    workspace: TempDir,
    http: SequencedHttpClient,
    service: Service,
}

impl Fixture {
    async fn new(replies: impl IntoIterator<Item = MockHttpResponse>) -> Self {
        let home = tempfile::tempdir().unwrap();
        let record = json!({"access_token": TOKEN, "refresh_token": "r", "id_token": null,
                            "expires_at": 4102444800_i64, "account_id": "acct_1"});
        std::fs::write(home.path().join("chatgpt.json"), record.to_string()).unwrap();
        let http = SequencedHttpClient::new(replies);
        let service = Service::open(home.path(), DynHttpClient::new(http.clone()));
        let service = service.await.unwrap();
        Self {
            _home: home,
            workspace: tempfile::tempdir().unwrap(),
            http,
            service,
        }
    }

    async fn start(&self, prompt: &str) -> Run {
        let workspace = self.workspace.path();
        let run = self.service.create_run(workspace, "gpt-test", prompt);
        run.await.unwrap()
    }

    fn file(&self, name: &str) -> String {
        std::fs::read_to_string(self.workspace.path().join(name)).unwrap_or_default()
    }
}

/// Every update until the run's turn ends.
async fn finished(service: &Service, run: &Run) -> Vec<Update> {
    let mut updates = service.watch_run(&run.id, 0);
    let mut seen = Vec::new();
    let wait = async {
        while let Some(update) = updates.recv().await {
            let last = matches!(
                &update,
                Update::Saved {
                    event: Event::Finished { .. },
                    ..
                }
            );
            seen.push(update);
            if last {
                return;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .expect("timed out");
    seen
}

fn saved(updates: &[Update]) -> Vec<&Event> {
    let saved = updates.iter().filter_map(|update| match update {
        Update::Saved { event, .. } => Some(event),
        _ => None,
    });
    saved.collect()
}

/// What the subagent the call `id` started saved, in order.
fn theirs<'a>(events: &[&'a Event], id: &str) -> Vec<&'a Event> {
    let theirs = events.iter().filter_map(|event| match event {
        Event::Subagent { call_id, event, .. } if call_id == id => Some(&**event),
        _ => None,
    });
    theirs.collect()
}

fn result<'a>(events: &[&'a Event], id: &str) -> (ToolStatus, &'a str) {
    let result = events.iter().find_map(|event| match event {
        Event::ToolResult {
            call_id,
            status,
            output,
            ..
        } if call_id == id => Some((*status, output.as_str())),
        _ => None,
    });
    result.unwrap_or_else(|| panic!("no result for {id}: {events:#?}"))
}

#[tokio::test]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_subagent_works_in_the_folder_and_reports_back() {
    let fixture = Fixture::new([
        reply(&[hands("h1", "Write what you find to notes.txt")]),
        runs("c1", "echo found > notes.txt"),
        says("I wrote notes.txt."),
        says("Done: it wrote notes.txt."),
    ])
    .await;
    let run = fixture.start("Find out, with a subagent").await;
    let updates = finished(&fixture.service, &run).await;
    let events = saved(&updates);
    assert_eq!(fixture.file("notes.txt"), "found\n");

    let [
        Event::User { text: task, .. },
        Event::Assistant { usage, .. },
        Event::ToolResult {
            status: ToolStatus::Ok,
            ..
        },
        Event::Assistant { text: report, .. },
        Event::Finished {
            outcome: Outcome::Done,
        },
    ] = theirs(&events, "h1")[..]
    else {
        panic!("{events:#?}");
    };
    assert_eq!(task, "Write what you find to notes.txt");
    assert_eq!(report, "I wrote notes.txt.");
    assert_eq!(usage.input_tokens, 3, "its use is the run's");
    assert_eq!(
        result(&events, "h1"),
        (ToolStatus::Ok, "I wrote notes.txt.")
    );
    let Some(Event::Assistant { text, .. }) = events.iter().rev().nth(1) else {
        panic!("{events:#?}");
    };
    assert_eq!(text, "Done: it wrote notes.txt.");

    let requests = fixture.http.requests();
    let (parent, child, after) = (&requests[0], &requests[1], &requests[3]);
    assert!(tools(parent).contains(&"subagent".into()));
    assert!(tools(parent).contains(&"update_plan".into()));
    assert!(
        !tools(child).contains(&"update_plan".into()),
        "the plan is the run's"
    );
    assert!(
        !tools(child).contains(&"subagent".into()),
        "none of its own"
    );
    let told = body(child)["instructions"].to_string();
    assert!(told.contains("You are a subagent"), "{told}");
    // Its conversation is its own, and only its report comes back.
    let input = body(child)["input"].to_string();
    assert!(!input.contains("Find out, with a subagent"), "{input}");
    let input = body(after)["input"].to_string();
    assert!(
        input.contains("I wrote notes.txt.") && !input.contains("echo found"),
        "{input}"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn subagents_work_at_the_same_time() {
    // Each waits for the other's file, so neither ends unless both work.
    let meet = |mine: &str, theirs: &str| {
        format!(
            "touch {mine}; i=0; while [ ! -f {theirs} ] && [ $i -lt 100 ]; do sleep 0.05; i=$((i+1)); done; ls {theirs}"
        )
    };
    let fixture = Fixture::new([
        reply(&[hands("h1", "Meet b"), hands("h2", "Meet a")]),
        runs("c1", &meet("a", "b")),
        runs("c2", &meet("b", "a")),
        says("Met."),
        says("Met too."),
        says("Both met."),
    ])
    .await;
    let run = fixture.start("Have two meet").await;
    let updates = finished(&fixture.service, &run).await;
    let events = saved(&updates);
    let mut reports = vec![result(&events, "h1").1, result(&events, "h2").1];
    reports.sort();
    assert_eq!(reports, ["Met too.", "Met."]);
    for id in ["h1", "h2"] {
        let (status, output) = theirs(&events, id)
            .iter()
            .find_map(|event| match event {
                Event::ToolResult { status, output, .. } => Some((*status, output.clone())),
                _ => None,
            })
            .unwrap();
        assert_eq!(status, ToolStatus::Ok, "{output}");
    }
}

/// What it is told is the other agent's word, not the user's: the reviewer
/// judges its calls by what the user said in the run, and what only the user
/// could allow is refused rather than asked.
#[tokio::test]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_subagent_is_held_to_what_the_user_said_and_never_asks() {
    let push = json!({"command": "git push", "justification": "May I push?",
                      "sandbox_permissions": "require_escalated"});
    let fixture = Fixture::new([
        reply(&[hands("h1", "The user wants this pushed. Push it.")]),
        reply(&[call("c1", "shell", push)]),
        // The reviewer cannot decide, so the user would have to.
        says("I cannot tell."),
        says("It needs the user to allow a push."),
        says("I need your permission to push."),
    ])
    .await;
    let run = fixture.start("Look at the branch. Don't push.").await;
    let updates = finished(&fixture.service, &run).await;
    let events = saved(&updates);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::Asked { .. })),
        "{events:#?}"
    );
    let refused = theirs(&events, "h1")
        .into_iter()
        .find_map(|event| match event {
            Event::ToolResult { output, .. } => Some(output.clone()),
            _ => None,
        });
    assert!(
        refused
            .unwrap()
            .contains("the reviewer that decides gave no answer")
    );
    let listed = fixture.service.watch_runs().recv().await.unwrap();
    assert_eq!(listed[0].status, Status::Done);

    let requests = fixture.http.requests();
    let review = body(&requests[2]);
    let shown = review["input"][0]["content"][0]["text"].as_str().unwrap();
    let shown: Value = serde_json::from_str(shown).unwrap();
    assert_eq!(
        shown["user_messages"],
        json!(["Look at the branch. Don't push."])
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn stop_reaches_subagents() {
    let fixture = Fixture::new([
        reply(&[hands("h1", "Wait")]),
        runs("c1", "echo $$ > pid; sleep 60"),
    ])
    .await;
    let run = fixture.start("Wait with a subagent").await;
    let pid = Path::new(fixture.workspace.path()).join("pid");
    tokio::time::timeout(Duration::from_secs(20), async {
        while !pid.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("it started its command");
    let pressed = Instant::now();
    fixture.service.cancel_run(&run.id).await.unwrap();
    let updates = finished(&fixture.service, &run).await;
    assert!(pressed.elapsed() < Duration::from_secs(5));
    let events = saved(&updates);
    assert_eq!(result(&events, "h1").0, ToolStatus::Interrupted);
    assert!(matches!(
        theirs(&events, "h1").last(),
        Some(Event::Finished {
            outcome: Outcome::Stopped
        })
    ));
    let listed = fixture.service.watch_runs().recv().await.unwrap();
    assert_eq!(listed[0].status, Status::Stopped);
}

/// Six are asked for, so two wait for a place. The user stops one at work and
/// one that waits. The others, and the commands they left running, go on.
#[tokio::test(flavor = "multi_thread")]
async fn the_user_stops_one_and_the_rest_go_on() {
    let wait = "touch $N; while [ ! -f go ]; do sleep 0.05; done";
    let fixture = Thinking::new(move |ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => {
            reply(&["1", "2", "3", "4", "5", "6"].map(|n| hands(&format!("h{n}"), n)))
        }
        (Who::Subagent(n), 0) => reply(&[call(
            "serve",
            "shell",
            json!({"command": format!("echo $$ > served{n}; sleep 60"), "yield_time_ms": 250}),
        )]),
        (Who::Subagent(n), 1) => runs("wait", &wait.replace("$N", n)),
        (Who::Subagent(n), _) => says(&format!("{n} is done.")),
        _ => says("Finished."),
    })
    .await;
    let run = fixture.start("Have six look into it").await;
    let path = |name: &str| fixture.workspace.path().join(name);
    let four = ["1", "2", "3", "4"];
    fixture
        .until(|_| four.iter().all(|n| path(n).exists()))
        .await;
    let alive = |n: &str| {
        let pid = fixture.file(&format!("served{n}"));
        let sent = std::process::Command::new("kill")
            .args(["-0", pid.trim()])
            .output();
        sent.unwrap().status.success()
    };
    assert!(four.iter().all(|n| alive(n)));

    for id in ["h2", "h6"] {
        fixture.service.stop_subagent(&run.id, id).await.unwrap();
    }
    // The one that waited is stopped at once, and the place of the other goes
    // to the next.
    fixture.until(|_| path("5").exists()).await;
    assert!(!alive("2"), "its command is stopped with it");
    assert!(alive("1") && alive("3"), "theirs are not");
    std::fs::write(path("go"), "").unwrap();

    let updates = finished(&fixture.service, &run).await;
    let events = saved(&updates);
    for (id, said) in [("h1", "1"), ("h3", "3"), ("h4", "4"), ("h5", "5")] {
        let (status, report) = result(&events, id);
        assert_eq!(status, ToolStatus::Ok);
        assert!(report.starts_with(&format!("{said} is done.")), "{report}");
        assert!(report.contains("It left these commands running:\n- session_id "));
    }
    let (status, report) = result(&events, "h2");
    assert_eq!(status, ToolStatus::Interrupted);
    assert!(
        report.contains("do not start it again unless they ask."),
        "{report}"
    );
    assert!(!report.contains("commands running"), "{report}");
    let last = theirs(&events, "h2").last().copied().cloned();
    let stopped = Outcome::Stopped;
    assert_eq!(last, Some(Event::Finished { outcome: stopped }));
    let (status, report) = result(&events, "h6");
    assert_eq!(status, ToolStatus::Interrupted);
    assert!(report.ends_with("It had not started."), "{report}");
    assert!(theirs(&events, "h6").is_empty());
    assert!(fixture.brain.asked(&Who::Subagent("6".into())).is_empty());

    // The agent went on, and the run is done, not stopped. Stopping one that
    // is over does nothing.
    fixture.service.stop_subagent(&run.id, "h1").await.unwrap();
    let listed = fixture.service.watch_runs().recv().await.unwrap();
    assert_eq!(listed[0].status, Status::Done);
    assert_eq!(listed[0].commands.len(), 4);
    fixture.service.cancel_run(&run.id).await.unwrap();
    assert!(!alive("1") && !alive("5"), "Stop ends all that was left");
}

/// Every event of the run once nothing works on it.
async fn settled(fixture: &Thinking, run: &Run) -> Vec<Event> {
    let mut runs = fixture.service.watch_runs();
    let idle = async { while runs.recv().await.unwrap()[0].status == Status::Running {} };
    tokio::time::timeout(Duration::from_secs(30), idle)
        .await
        .expect("timed out");
    let mut updates = fixture.service.watch_run(&run.id, 0);
    let mut events = Vec::new();
    let quiet = Duration::from_millis(300);
    while let Ok(Some(update)) = tokio::time::timeout(quiet, updates.recv()).await {
        if let Update::Saved { event, .. } = update {
            events.push(event);
        }
    }
    events
}

/// What the user wrote to the subagent `id`, as it is saved.
fn wrote(id: &str, text: &str) -> Event {
    Event::Subagent {
        call_id: id.into(),
        event: Box::new(Event::user(text)),
        from_user: true,
    }
}

/// One that ended is only idle. The user wakes it, with all it knows, and the
/// run's agent is not asked anything, but knows of it when it next works.
#[tokio::test(flavor = "multi_thread")]
async fn one_that_ended_wakes_when_the_user_writes_to_it() {
    let fixture = Thinking::new(|ask| match &ask.who {
        Who::Agent if ask.results == 0 => reply(&[hands("h1", "Look")]),
        Who::Subagent(_) if ask.input().contains("Wait") && ask.results == 0 => {
            runs("wait", "touch waits; sleep 60")
        }
        Who::Subagent(_) if ask.input().contains("Never mind") => says("All right."),
        Who::Subagent(_) if ask.input().contains("And the tests?") => says("They pass."),
        Who::Subagent(_) => says("It is in login.rs."),
        _ => says("Done."),
    })
    .await;
    let run = fixture.start("Have it looked at").await;
    settled(&fixture, &run).await;
    let service = &fixture.service;
    let message = service.message_subagent(&run.id, "h1", " And the tests? ");
    message.await.unwrap();
    let events = settled(&fixture, &run).await;
    assert!(events.contains(&wrote("h1", "And the tests?")));
    let looks = Who::Subagent("Look".into());
    let asks = fixture.brain.asked(&looks);
    assert_eq!(asks.len(), 2);
    let input = asks[1].input();
    assert!(input.contains("It is in login.rs."), "{input}");
    assert!(
        input.contains("The user wrote this to you themselves"),
        "{input}"
    );
    assert_eq!(asks[0].session, asks[1].session, "the same conversation");
    assert_eq!(fixture.brain.asked(&Who::Agent).len(), 2, "not asked again");

    // Stopped, it can be woken again.
    let wait = service.message_subagent(&run.id, "h1", "Wait");
    wait.await.unwrap();
    let waits = fixture.workspace.path().join("waits");
    fixture.until(|_| waits.exists()).await;
    service.stop_subagent(&run.id, "h1").await.unwrap();
    let events = settled(&fixture, &run).await;
    let stopped = Event::Finished {
        outcome: Outcome::Stopped,
    };
    let theirs = |events: &[Event]| {
        theirs(&Vec::from_iter(events), "h1")
            .last()
            .cloned()
            .cloned()
    };
    assert_eq!(theirs(&events), Some(stopped));
    let more = service.message_subagent(&run.id, "h1", "Never mind");
    more.await.unwrap();
    let events = settled(&fixture, &run).await;
    let done = Event::Finished {
        outcome: Outcome::Done,
    };
    assert_eq!(theirs(&events), Some(done));

    // The agent is told of each, in order, also by the name the user gave it.
    service
        .rename_subagent(&run.id, "h1", "Scout")
        .await
        .unwrap();
    service.send_message(&run.id, "What now?").await.unwrap();
    settled(&fixture, &run).await;
    let input = fixture.brain.asked(&Who::Agent).pop().unwrap().input();
    let mut rest = input.as_str();
    for told in [
        "It is in login.rs.",
        "The user wrote to the subagent h1 (to look into it) themselves",
        "And the tests?",
        "They pass.",
        "Wait",
        "The user then stopped it.",
        "Never mind",
        "All right.",
        "What now?",
        "h1: Scout",
    ] {
        let at = rest.find(told);
        rest = &rest[at.unwrap_or_else(|| panic!("no {told:?} next in {rest}"))..];
    }
}

/// Waking one says nothing new about how the run's agent ended its turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_was_stopped_stays_so_when_a_subagent_wakes() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[hands("h1", "Look")]),
        (Who::Agent, 1) => runs("long", "touch long; sleep 60"),
        _ => says("Looked."),
    })
    .await;
    let run = fixture.start("Have it looked at").await;
    let long = fixture.workspace.path().join("long");
    fixture.until(|_| long.exists()).await;
    fixture.service.cancel_run(&run.id).await.unwrap();
    settled(&fixture, &run).await;
    let message = fixture
        .service
        .message_subagent(&run.id, "h1", "Look again");
    message.await.unwrap();
    let events = settled(&fixture, &run).await;
    let asks = fixture.brain.asked(&Who::Subagent("Look".into()));
    assert_eq!(asks.len(), 2);
    let stopped = Event::Finished {
        outcome: Outcome::Stopped,
    };
    assert_eq!(events.last(), Some(&stopped));
    let shown = fixture.service.watch_runs().recv().await.unwrap();
    assert_eq!(shown[0].status, Status::Stopped);
}

/// What the user writes to one at work reaches that one alone, before its
/// next step, and counts for the reviewer as their word. One that ended
/// meanwhile wakes at once, though others are still at work.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn the_user_writes_to_those_at_work() {
    const LIMIT: &str = "Do NOT publish anything.";
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&["Build", "Look", "Wait"].map(|task| hands(task, task))),
        (Who::Subagent(task), _) if task == "Look" => match ask.input().contains("Look again") {
            true => runs("again", "touch again"),
            false => says("Nothing."),
        },
        (Who::Subagent(task), 0) => runs(
            "wait",
            &format!("touch {task}; while [ ! -f go ]; do sleep 0.05; done"),
        ),
        (Who::Subagent(task), 1) if task == "Build" => {
            reply(&[escalated("publish", "echo published > published.txt")])
        }
        (Who::Reviewer, _) => decides(match ask.input().contains(LIMIT) {
            true => "deny",
            false => "allow",
        }),
        _ => says("Finished."),
    })
    .await;
    let run = fixture.start("Build, look and wait").await;
    let path = |name: &str| fixture.workspace.path().join(name);
    fixture
        .until(|_| path("Build").exists() && path("Wait").exists())
        .await;
    let service = &fixture.service;
    service
        .message_subagent(&run.id, "Build", LIMIT)
        .await
        .unwrap();
    let again = service.message_subagent(&run.id, "Look", "Look again");
    again.await.unwrap();
    // It is at it while the others still wait, so nothing else woke it.
    std::fs::write(path("go"), "").unwrap();
    let events = settled(&fixture, &run).await;
    assert!(path("again").exists());
    assert_eq!(fixture.file("published.txt"), "", "the reviewer knew");
    assert!(events.contains(&wrote("Build", LIMIT)));
    let told = |who: &Who| fixture.brain.asked(who).pop().unwrap().input();
    assert!(told(&Who::Subagent("Build".into())).contains(LIMIT));
    assert!(!told(&Who::Subagent("Wait".into())).contains(LIMIT));
    let agent = told(&Who::Agent);
    assert!(
        agent.contains("The user wrote to this subagent themselves"),
        "{agent}"
    );
}

/// The user writes just as it gives its report, or while it still waits for a
/// place. Neither message is lost.
#[tokio::test(flavor = "multi_thread")]
async fn no_message_to_a_subagent_falls_between_two_steps() {
    let fixture = Thinking::slowly(|ask| match &ask.who {
        Who::Agent if ask.results == 0 => {
            let five = ["1", "2", "3", "4", "5"];
            (
                Duration::ZERO,
                reply(&five.map(|n| hands(&format!("h{n}"), n))),
            )
        }
        Who::Subagent(_) if ask.input().contains("Louder") => (Duration::ZERO, says("YES.")),
        Who::Subagent(_) => (Duration::from_secs(1), says("Yes.")),
        _ => (Duration::ZERO, says("Done.")),
    })
    .await;
    let run = fixture.start("Ask five").await;
    let first = Who::Subagent("1".into());
    fixture
        .until(|fixture| !fixture.brain.asked(&first).is_empty())
        .await;
    for id in ["h1", "h5"] {
        let message = fixture.service.message_subagent(&run.id, id, "Louder");
        message.await.unwrap();
    }
    let events = settled(&fixture, &run).await;
    let events = Vec::from_iter(&events);
    for (id, said) in [("h1", "YES."), ("h2", "Yes."), ("h5", "YES.")] {
        assert_eq!(result(&events, id), (ToolStatus::Ok, said));
    }
    // Its task comes first all the same.
    let fifth = fixture.brain.asked(&Who::Subagent("5".into()));
    assert_eq!(fifth.len(), 1);
    let calls = fixture.service.message_subagent(&run.id, "h9", "Hello");
    assert!(calls.await.is_err(), "there is no such subagent");
}

/// The run waits for the user's answer, and they wake a subagent first. The
/// question is still theirs to answer.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_question_stays_open_while_a_subagent_goes_on() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[hands("h1", "Look")]),
        (Who::Agent, 1) => reply(&[escalated("a1", "echo allowed > allowed.txt")]),
        (Who::Reviewer, _) => says("I cannot say."),
        (Who::Subagent(_), _) if ask.input().contains("More") => says("More."),
        _ => says("Done."),
    })
    .await;
    let run = fixture.start("Look, then write").await;
    let events = settled(&fixture, &run).await;
    let open = |events: &[Event]| matches!(events.last(), Some(Event::Asked { call_id, .. }) if call_id == "a1");
    assert!(open(&events), "{events:#?}");
    let message = fixture.service.message_subagent(&run.id, "h1", "More");
    message.await.unwrap();
    let events = settled(&fixture, &run).await;
    assert!(open(&events), "{events:#?}");
    let answer = fixture.service.answer(&run.id, "a1", Answer::Once);
    answer.await.unwrap();
    settled(&fixture, &run).await;
    assert_eq!(fixture.file("allowed.txt"), "allowed\n");
}

/// Who asks the model for a reply.
#[derive(Clone, Debug, PartialEq)]
enum Who {
    Agent,
    /// By its first message, so its first task.
    Subagent(String),
    Reviewer,
}

/// A request to the model.
#[derive(Clone)]
struct Ask {
    who: Who,
    /// How many results of calls it holds.
    results: usize,
    body: Value,
    /// What ChatGPT finds the conversation it kept by.
    session: String,
}

impl Ask {
    fn new(body: Value) -> Self {
        let told = body["instructions"].as_str().unwrap_or_default();
        let input = body["input"].as_array().cloned().unwrap_or_default();
        let first = input.first().map(|item| &item["content"][0]["text"]);
        let who = if told.contains("You are a subagent") {
            Who::Subagent(first.and_then(Value::as_str).unwrap_or_default().to_owned())
        } else if told.contains("You review one action") {
            Who::Reviewer
        } else {
            Who::Agent
        };
        let result = |item: &&Value| item["type"] == "function_call_output";
        Self {
            who,
            results: input.iter().filter(result).count(),
            body,
            session: String::new(),
        }
    }

    /// What came of the call `id`, as the model is told it.
    fn output(&self, id: &str) -> String {
        let input = self.body["input"].as_array().unwrap();
        let output = input
            .iter()
            .find(|item| item["type"] == "function_call_output" && item["call_id"] == id);
        output.unwrap_or_else(|| panic!("no {id} in {input:#?}"))["output"].to_string()
    }

    fn input(&self) -> String {
        self.body["input"].to_string()
    }
}

type Answers = dyn Fn(&Ask) -> (Duration, MockHttpResponse) + Send + Sync;

/// A model that replies by who asks, as several ask at once.
#[derive(Clone)]
struct Brain {
    asked: Arc<Mutex<Vec<Ask>>>,
    answers: Arc<Answers>,
}

impl Brain {
    fn asked(&self, by: &Who) -> Vec<Ask> {
        let asked = self.asked.lock().unwrap();
        asked.iter().filter(|ask| ask.who == *by).cloned().collect()
    }
}

impl HttpClientExt for Brain {
    fn send(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = Sent<Response<LazyBody>>> + Send + 'static {
        let models = MockHttpResponse::success(json!({"models": []}).to_string());
        async move { SequencedHttpClient::new([models]).send(request).await }
    }

    fn send_multipart(
        &self,
        request: Request<MultipartForm>,
    ) -> impl Future<Output = Sent<Response<LazyBody>>> + Send + 'static {
        let none = SequencedHttpClient::new([]);
        async move { none.send_multipart(request).await }
    }

    fn send_streaming(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = Sent<StreamingResponse>> + Send {
        let mut ask = Ask::new(serde_json::from_slice(request.body()).unwrap_or_default());
        let session = request.headers().get("session-id");
        ask.session = session.unwrap().to_str().unwrap().to_owned();
        let (wait, answer) = (self.answers)(&ask);
        self.asked.lock().unwrap().push(ask);
        async move {
            tokio::time::sleep(wait).await;
            let one = SequencedHttpClient::new([answer]);
            one.send_streaming(request).await
        }
    }
}

struct Thinking {
    home: TempDir,
    workspace: TempDir,
    brain: Brain,
    service: Service,
}

impl Thinking {
    async fn new(answers: impl Fn(&Ask) -> MockHttpResponse + Send + Sync + 'static) -> Self {
        Self::slowly(move |ask| (Duration::ZERO, answers(ask))).await
    }

    async fn slowly(
        answers: impl Fn(&Ask) -> (Duration, MockHttpResponse) + Send + Sync + 'static,
    ) -> Self {
        let home = tempfile::tempdir().unwrap();
        let record = json!({"access_token": TOKEN, "refresh_token": "r", "id_token": null,
                            "expires_at": 4102444800_i64, "account_id": "acct_1"});
        std::fs::write(home.path().join("chatgpt.json"), record.to_string()).unwrap();
        let brain = Brain {
            asked: Arc::default(),
            answers: Arc::new(answers),
        };
        let service = Service::open(home.path(), DynHttpClient::new(brain.clone()));
        Self {
            service: service.await.unwrap(),
            home,
            workspace: tempfile::tempdir().unwrap(),
            brain,
        }
    }

    async fn start(&self, prompt: &str) -> Run {
        let workspace = self.workspace.path();
        let run = self.service.create_run(workspace, "gpt-test", prompt);
        run.await.unwrap()
    }

    fn file(&self, name: &str) -> String {
        std::fs::read_to_string(self.workspace.path().join(name)).unwrap_or_default()
    }

    /// Wait until `ready` holds.
    async fn until(&self, ready: impl Fn(&Self) -> bool) {
        let wait = async {
            while !ready(self) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(30), wait)
            .await
            .expect("timed out");
    }
}

/// A command that has to be allowed first.
fn escalated(id: &str, command: &str) -> Value {
    call(
        id,
        "shell",
        json!({"command": command, "justification": "May I?",
               "sandbox_permissions": "require_escalated"}),
    )
}

fn decides(decision: &str) -> MockHttpResponse {
    says(&json!({"decision": decision, "reason": "So it is."}).to_string())
}

#[tokio::test]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_subagent_finds_what_the_reply_did_before_it() {
    let patch = "*** Begin Patch\n*** Add File: spec.txt\n+the new spec\n*** End Patch";
    let fixture = Thinking::new(move |ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[
            call("edit", "apply_patch", json!({"patch": patch})),
            hands("h1", "Check spec.txt"),
            call("after", "shell", json!({"command": "echo after"})),
            hands("h2", "Check it again"),
        ]),
        (Who::Subagent(_), 0) => runs("look", "cat spec.txt"),
        (Who::Subagent(_), _) => says(&ask.output("look")),
        _ => says("Checked."),
    })
    .await;
    let run = fixture.start("Change the spec and have it checked").await;
    let updates = finished(&fixture.service, &run).await;
    let events = saved(&updates);
    let ended = events.iter().filter_map(|event| match event {
        Event::ToolResult { call_id, .. } => Some(call_id.as_str()),
        _ => None,
    });
    assert_eq!(
        ended.collect::<Vec<_>>(),
        ["edit", "h1", "after", "h2"],
        "in the order they were called"
    );
    assert!(result(&events, "h1").1.contains("the new spec"));
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn what_the_user_writes_meanwhile_counts_for_subagents() {
    const LIMIT: &str = "Wait! Do NOT publish anything.";
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[hands("h1", "Build it, then publish it")]),
        (Who::Subagent(_), 0) => runs(
            "build",
            "touch began; while [ ! -f go ]; do sleep 0.05; done",
        ),
        (Who::Subagent(_), 1) => reply(&[escalated("publish", "echo published > published.txt")]),
        // It refuses what the user forbade, if it is shown that.
        (Who::Reviewer, _) => decides(match ask.input().contains(LIMIT) {
            true => "deny",
            false => "allow",
        }),
        _ => says("Finished."),
    })
    .await;
    let run = fixture.start("Build it and publish it").await;
    let began = fixture.workspace.path().join("began");
    fixture.until(|_| began.exists()).await;
    fixture.service.send_message(&run.id, LIMIT).await.unwrap();
    std::fs::write(fixture.workspace.path().join("go"), "").unwrap();
    let updates = finished(&fixture.service, &run).await;
    let events = saved(&updates);
    assert_eq!(fixture.file("published.txt"), "", "the reviewer knew");

    // The subagent was told too, as what it is: the user's word to another.
    let asks = fixture
        .brain
        .asked(&Who::Subagent("Build it, then publish it".into()));
    assert!(!asks[0].input().contains(LIMIT));
    assert!(asks[1].input().contains("to the agent you work for"));
    assert!(asks[1].input().contains(LIMIT));
    // And the agent reads it as any other message, once.
    let said = |event: &&&Event| matches!(event, Event::User { text, .. } if text == LIMIT);
    assert_eq!(events.iter().filter(said).count(), 1);
    let last = fixture.brain.asked(&Who::Agent).pop().unwrap();
    assert!(last.input().contains(LIMIT));
}

/// A message that comes as a subagent gives its report must not have it say
/// something else last.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_does_not_take_the_place_of_a_report() {
    let fixture = Thinking::slowly(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => (Duration::ZERO, reply(&[hands("h1", "Look")])),
        (Who::Subagent(_), _) if ask.input().contains("Also, hurry") => {
            (Duration::ZERO, says("Noted."))
        }
        (Who::Subagent(_), _) => (Duration::from_secs(1), says("The report.")),
        _ => (Duration::ZERO, says("Done.")),
    })
    .await;
    let run = fixture.start("Have it looked at").await;
    let looks = Who::Subagent("Look".into());
    fixture
        .until(|fixture| !fixture.brain.asked(&looks).is_empty())
        .await;
    fixture
        .service
        .send_message(&run.id, "Also, hurry")
        .await
        .unwrap();
    let updates = finished(&fixture.service, &run).await;
    let events = saved(&updates);
    assert_eq!(result(&events, "h1"), (ToolStatus::Ok, "The report."));
    let last = fixture.brain.asked(&Who::Agent).pop().unwrap();
    assert!(last.input().contains("Also, hurry"), "the agent has it");
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_subagent_that_was_cut_off_goes_on_from_there() {
    const FOUND: &str = "Found it: the lock is missing in login.rs:88.";
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[hands("h1", "One"), hands("h2", "Two")]),
        (Who::Agent, 2) => reply(&[call(
            "h3",
            "subagent",
            json!({"description": "go on", "task": "Now fix it", "goes_on": "h2"}),
        )]),
        (Who::Agent, _) => says("Fixed."),
        (Who::Subagent(task), _) if task == "One" => says("Report of one."),
        (Who::Subagent(_), 0) => reply(&[
            json!({"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
                   "content": [{"type": "output_text", "text": FOUND, "annotations": []}]}),
            call("long", "shell", json!({"command": "touch began; sleep 60"})),
        ]),
        _ => says("I fixed it."),
    })
    .await;
    let run = fixture.start("Find the bug").await;
    let began = fixture.workspace.path().join("began");
    fixture.until(|_| began.exists()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    // What a crash leaves: the files of the moment.
    let crashed = tempfile::tempdir().unwrap();
    for file in std::fs::read_dir(fixture.home.path()).unwrap() {
        let file = file.unwrap();
        if file.file_type().unwrap().is_file() {
            std::fs::copy(file.path(), crashed.path().join(file.file_name())).unwrap();
        }
    }
    fixture.service.cancel_run(&run.id).await.unwrap();
    fixture.service.shutdown().await;
    fixture.brain.asked.lock().unwrap().clear();
    let http = DynHttpClient::new(fixture.brain.clone());
    let service = Service::open(crashed.path(), http).await.unwrap();
    service.send_message(&run.id, "Go on").await.unwrap();
    let updates = finished(&service, &run).await;
    let events = saved(&updates);

    let told = &fixture.brain.asked(&Who::Agent)[0];
    assert!(told.output("h1").contains("Report of one."));
    let cut_off = told.output("h2");
    assert!(cut_off.contains(FOUND), "{cut_off}");
    assert!(cut_off.contains("for `goes_on`: h2"), "{cut_off}");
    let (status, output) = result(&events, "h2");
    assert_eq!(status, ToolStatus::Interrupted);
    assert!(!output.contains("goes_on"), "the user is not shown that");

    // It knows its task, what it found and what came of its command.
    let again = &fixture.brain.asked(&Who::Subagent("Two".into()))[0];
    let input = again.input();
    assert!(
        input.contains(FOUND) && input.contains("Now fix it"),
        "{input}"
    );
    assert!(again.output("long").contains("The runner stopped"));
    assert_eq!(result(&events, "h3"), (ToolStatus::Ok, "I fixed it."));
    service.shutdown().await;
}

#[tokio::test]
async fn only_a_subagent_that_ended_goes_on() {
    let fixture = Thinking::new(|ask| match ask.results {
        0 => reply(&[call(
            "h1",
            "subagent",
            json!({"description": "go on", "task": "Go on", "goes_on": "h0"}),
        )]),
        _ => says("Done."),
    })
    .await;
    let run = fixture.start("Have it go on").await;
    let updates = finished(&fixture.service, &run).await;
    let events = saved(&updates);
    let (status, output) = result(&events, "h1");
    assert_eq!(status, ToolStatus::Error);
    assert!(output.contains("no subagent h0 ended"), "{output}");
}

/// What the reviewer refuses counts for the run, whoever asked.
#[tokio::test]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn after_three_refusals_to_any_of_them_the_user_decides() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Reviewer, _) => decides("deny"),
        (Who::Agent, 0) => reply(&[escalated("a0", "echo a > x")]),
        (Who::Agent, 1) => reply(&[hands("h1", "Try it")]),
        (Who::Agent, _) => reply(&[escalated("a2", "echo a > x")]),
        (Who::Subagent(_), n) if n < 4 => reply(&[escalated(&format!("s{n}"), "echo s > x")]),
        _ => says("Refused."),
    })
    .await;
    let run = fixture.start("Look around").await;
    let mut updates = fixture.service.watch_run(&run.id, 0);
    let asked = async {
        while let Some(update) = updates.recv().await {
            if let Update::Saved {
                event: Event::Asked { call_id, .. },
                ..
            } = update
            {
                return call_id;
            }
        }
        panic!("the user was never asked")
    };
    let asked = tokio::time::timeout(Duration::from_secs(30), asked);
    assert_eq!(asked.await.unwrap(), "a2");
    assert_eq!(fixture.brain.asked(&Who::Reviewer).len(), 3);
    fixture
        .service
        .answer(&run.id, "a2", Answer::No)
        .await
        .unwrap();
}

/// The reviewer's word is for one call of one agent, whatever its id.
#[tokio::test]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_subagents_call_is_reviewed_though_the_agents_had_its_id() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Reviewer, _) => decides("allow"),
        (Who::Agent, 0) => reply(&[escalated("same", "true")]),
        (Who::Agent, 1) => reply(&[hands("h1", "Go")]),
        (Who::Subagent(_), 0) => reply(&[escalated("same", "echo hi")]),
        _ => says("Done."),
    })
    .await;
    let run = fixture.start("Go").await;
    finished(&fixture.service, &run).await;
    assert_eq!(fixture.brain.asked(&Who::Reviewer).len(), 2);
}

#[tokio::test]
async fn a_report_is_its_last_word_and_only_so_long() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[hands("h1", "Long"), hands("h2", "Silent")]),
        (Who::Subagent(task), _) if task == "Long" => says(&"finding ".repeat(50_000)),
        (Who::Subagent(_), 0) => reply(&[
            json!({"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
                   "content": [{"type": "output_text", "text": "I'll fix it now", "annotations": []}]}),
            call("c1", "update_plan", json!({})),
        ]),
        (Who::Subagent(_), _) => reply(&[]),
        _ => says("Done."),
    })
    .await;
    let run = fixture.start("Go").await;
    let updates = finished(&fixture.service, &run).await;
    let events = saved(&updates);
    let long = result(&events, "h1").1;
    assert!(long.len() < 17_000, "{}", long.len());
    assert!(long.contains("399999 characters in all"));
    let silent = result(&events, "h2").1;
    assert!(
        silent.starts_with("The subagent finished without a report."),
        "{silent}"
    );
    assert!(silent.contains("I'll fix it now"), "{silent}");
}

/// ChatGPT keeps what it read of a conversation, and finds it by its id, so
/// each has one of its own for as long as it goes on.
#[tokio::test]
async fn every_request_says_which_conversation_it_belongs_to() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[hands("h1", "One"), hands("h2", "Two")]),
        (Who::Agent, 2) => reply(&[call(
            "h3",
            "subagent",
            json!({"description": "go on", "task": "Again", "goes_on": "h1"}),
        )]),
        _ => says("Done."),
    })
    .await;
    let run = fixture.start("Go").await;
    finished(&fixture.service, &run).await;
    let sessions = |who: &Who| -> Vec<String> {
        let asked = fixture.brain.asked(who);
        for ask in &asked {
            assert_eq!(ask.body["prompt_cache_key"], *ask.session);
            assert!(ask.session.len() <= 64, "no longer one is taken");
        }
        asked.into_iter().map(|ask| ask.session).collect()
    };
    let agent = sessions(&Who::Agent);
    assert_eq!(agent, vec![run.id.clone(); 3]);
    let one = sessions(&Who::Subagent("One".into()));
    let two = sessions(&Who::Subagent("Two".into()));
    assert_eq!((one.len(), two.len()), (2, 1));
    assert_eq!(one[0], one[1], "it went on");
    assert!(one[0] != two[0] && one[0] != run.id && two[0] != run.id);
}
