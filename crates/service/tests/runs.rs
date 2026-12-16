//! Whole runs: the real loop, tools and database, with a scripted model.

use std::path::Path;
use std::time::Duration;

use rig_core::http_client::DynHttpClient;
use rig_core::test_utils::{CapturedHttpRequest, MockHttpResponse, SequencedHttpClient};
use runner_core::event::{Answer, Event, Live, Outcome, ToolStatus};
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
        if item["type"] == "message" {
            events.push(
                json!({"type": "response.output_text.delta", "output_index": index,
                "content_index": 0, "item_id": item["id"], "delta": item["content"][0]["text"]}),
            );
        }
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

fn says(text: &str) -> Value {
    json!({"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
           "content": [{"type": "output_text", "text": text, "annotations": []}]})
}

fn calls(id: &str, name: &str, arguments: Value) -> Value {
    json!({"type": "function_call", "id": format!("fc_{id}"), "call_id": id, "name": name,
           "arguments": arguments.to_string(), "status": "completed"})
}

fn body(request: &CapturedHttpRequest) -> Value {
    serde_json::from_slice(&request.body).unwrap()
}

struct Fixture {
    home: TempDir,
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
        let service = open(home.path(), &http).await;
        Self {
            home,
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
}

async fn open(home: &Path, http: &SequencedHttpClient) -> Service {
    Service::open(home, DynHttpClient::new(http.clone()))
        .await
        .unwrap()
}

/// Every update until `done` accepts one, that one included.
async fn until(service: &Service, run: &Run, done: impl Fn(&Update) -> bool) -> Vec<Update> {
    let mut updates = service.watch_run(&run.id, 0);
    let mut seen = Vec::new();
    let wait = async {
        while let Some(update) = updates.recv().await {
            let last = done(&update);
            seen.push(update);
            if last {
                return;
            }
        }
        panic!("the run's updates ended early");
    };
    if tokio::time::timeout(Duration::from_secs(20), wait)
        .await
        .is_err()
    {
        panic!("timed out");
    }
    seen
}

fn finished(update: &Update) -> bool {
    matches!(
        update,
        Update::Saved {
            event: Event::Finished { .. },
            ..
        }
    )
}

fn saved(updates: &[Update]) -> Vec<&Event> {
    updates
        .iter()
        .filter_map(|update| match update {
            Update::Saved { event, .. } => Some(event),
            _ => None,
        })
        .collect()
}

async fn status(service: &Service, run: &Run) -> Status {
    let runs = service.watch_runs().recv().await.unwrap();
    runs.iter().find(|other| other.id == run.id).unwrap().status
}

#[tokio::test]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_run_edits_a_file_checks_it_and_answers() {
    let patch = "*** Begin Patch\n*** Add File: hello.txt\n+hi\n*** End Patch";
    let fixture = Fixture::new([
        reply(&[
            says("Creating it."),
            calls("c1", "apply_patch", json!({"patch": patch})),
        ]),
        reply(&[calls("c2", "shell", json!({"command": "cat hello.txt"}))]),
        reply(&[says("Done.")]),
    ])
    .await;
    let run = fixture.start("Make hello.txt\nsaying hi").await;
    assert_eq!(run.title, "Make hello.txt");

    let updates = until(&fixture.service, &run, finished).await;
    let events = saved(&updates);
    let [
        Event::User { .. },
        Event::Assistant { text, .. },
        Event::ToolResult {
            status: ToolStatus::Ok,
            ..
        },
        Event::Assistant { .. },
        Event::ToolResult { output, .. },
        Event::Assistant { text: last, .. },
        Event::Finished {
            outcome: Outcome::Done,
        },
    ] = events[..]
    else {
        panic!("{events:#?}");
    };
    assert_eq!((text.as_str(), last.as_str()), ("Creating it.", "Done."));
    assert!(output.starts_with("hi\n"), "{output}");
    assert_eq!(status(&fixture.service, &run).await, Status::Done);

    // The model was shown each call with its result.
    let requests = fixture.http.requests();
    assert_eq!(requests.len(), 3);
    let input = body(&requests[2])["input"].to_string();
    for expected in ["c1", "added hello.txt", "c2", "hi\\n"] {
        assert!(
            input.contains(expected),
            "{expected} is missing from {input}"
        );
    }
}

#[tokio::test]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_message_sent_while_tools_run_is_read_after_them() {
    let fixture = Fixture::new([
        reply(&[calls(
            "c1",
            "shell",
            json!({"command": "sleep 1; echo slept"}),
        )]),
        reply(&[says("Understood.")]),
    ])
    .await;
    let run = fixture.start("wait").await;
    until(&fixture.service, &run, |update| {
        matches!(
            update,
            Update::Saved {
                event: Event::Assistant { .. },
                ..
            }
        )
    })
    .await;
    fixture
        .service
        .send_message(&run.id, "also this")
        .await
        .unwrap();

    let updates = until(&fixture.service, &run, finished).await;
    let kinds: Vec<&str> = saved(&updates)
        .iter()
        .map(|event| match event {
            Event::User { .. } => "user",
            Event::Assistant { .. } => "assistant",
            Event::ToolResult { .. } => "result",
            Event::Asked { .. } => "asked",
            Event::Answered { .. } => "answered",
            Event::Finished { .. } => "finished",
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "user",
            "assistant",
            "result",
            "user",
            "assistant",
            "finished"
        ]
    );
    let input = body(&fixture.http.requests()[1])["input"].to_string();
    assert!(input.find("slept") < input.find("also this"), "{input}");
}

#[tokio::test]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn stopping_kills_the_command_and_the_run_can_go_on() {
    let fixture = Fixture::new([
        reply(&[calls(
            "c1",
            "shell",
            json!({"command": "echo started; sleep 60"}),
        )]),
        reply(&[says("Carrying on.")]),
    ])
    .await;
    let run = fixture.start("wait").await;
    until(&fixture.service, &run, |update| {
        matches!(
            update,
            Update::Saved {
                event: Event::Assistant { .. },
                ..
            }
        )
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    fixture.service.cancel_run(&run.id).await.unwrap();

    let updates = until(&fixture.service, &run, finished).await;
    let events = saved(&updates);
    let [
        ..,
        Event::ToolResult {
            status: stopped,
            output,
            ..
        },
        Event::Finished { outcome },
    ] = events[..]
    else {
        panic!("{events:#?}");
    };
    assert_eq!(
        (stopped, outcome),
        (&ToolStatus::Interrupted, &Outcome::Stopped)
    );
    assert!(output.contains("started"), "{output}");

    fixture
        .service
        .send_message(&run.id, "go on")
        .await
        .unwrap();
    until(&fixture.service, &run, |update| {
        matches!(
            update,
            Update::Saved {
                event: Event::Finished {
                    outcome: Outcome::Done
                },
                ..
            }
        )
    })
    .await;
}

#[tokio::test]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_run_cut_off_by_a_crash_does_not_repeat_its_command() {
    let fixture = Fixture::new([
        reply(&[calls(
            "c1",
            "shell",
            json!({"command": "echo ran >> log; sleep 60"}),
        )]),
        reply(&[says("I checked.")]),
    ])
    .await;
    let run = fixture.start("go").await;
    let log = fixture.workspace.path().join("log");
    while !log.exists() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // What a crash leaves behind is the database as it is now.
    let crashed = tempfile::tempdir().unwrap();
    for file in std::fs::read_dir(fixture.home.path()).unwrap() {
        let file = file.unwrap();
        if file.file_type().unwrap().is_file() {
            std::fs::copy(file.path(), crashed.path().join(file.file_name())).unwrap();
        }
    }

    let service = open(crashed.path(), &fixture.http).await;
    assert_eq!(status(&service, &run).await, Status::Interrupted);
    service
        .send_message(&run.id, "what happened?")
        .await
        .unwrap();
    let updates = until(&service, &run, finished).await;
    let events = saved(&updates);
    assert!(
        matches!(
            events[2],
            Event::ToolResult {
                status: ToolStatus::Interrupted,
                ..
            }
        ),
        "{events:#?}"
    );
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "ran\n");
    fixture.service.shutdown().await;
}

#[tokio::test]
async fn a_failed_model_call_is_retried_then_reported() {
    let down = || {
        MockHttpResponse::error(
            rig_core::http_client::StatusCode::SERVICE_UNAVAILABLE,
            "down",
        )
    };
    let refused = MockHttpResponse::error(
        rig_core::http_client::StatusCode::BAD_REQUEST,
        "no such model",
    );
    let fixture = Fixture::new([down(), reply(&[says("Back.")]), refused]).await;
    let run = fixture.start("hi").await;
    let updates = until(&fixture.service, &run, finished).await;
    assert!(updates.contains(&Update::Live(Live::Restart)));
    assert_eq!(status(&fixture.service, &run).await, Status::Done);

    fixture
        .service
        .send_message(&run.id, "again")
        .await
        .unwrap();
    let updates = until(&fixture.service, &run, |update| {
        matches!(
            update,
            Update::Saved {
                event: Event::Finished {
                    outcome: Outcome::Failed { .. }
                },
                ..
            }
        )
    })
    .await;
    let Some(Event::Finished {
        outcome: Outcome::Failed { error },
    }) = saved(&updates).last().copied()
    else {
        unreachable!()
    };
    assert!(error.contains("no such model"), "{error}");
}

#[tokio::test]
async fn live_text_is_never_shown_after_it_is_saved() {
    let long: String = "word ".repeat(50);
    let fixture = Fixture::new((0..30).map(|_| reply(&[says(&long)]))).await;
    for _ in 0..30 {
        let run = fixture.start("hi").await;
        let updates = until(&fixture.service, &run, finished).await;
        let saved_at = updates
            .iter()
            .position(|update| {
                matches!(
                    update,
                    Update::Saved {
                        event: Event::Assistant { .. },
                        ..
                    }
                )
            })
            .unwrap();
        assert!(
            !updates[saved_at..]
                .iter()
                .any(|update| matches!(update, Update::Live(_))),
            "{updates:#?}"
        );
    }
}

#[tokio::test]
async fn one_home_is_open_once() {
    let fixture = Fixture::new([]).await;
    let http = DynHttpClient::new(fixture.http.clone());
    assert!(Service::open(fixture.home.path(), http).await.is_err());
}

#[tokio::test]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_condensed_run_goes_on_from_the_condensed_part_alone() {
    let condensed = json!({"type": "compaction", "id": "cmp_1", "encrypted_content": "sealed"});
    let fixture = Fixture::new([
        reply(&[calls("c1", "shell", json!({"command": "echo first"}))]),
        reply(&[
            condensed.clone(),
            says("Going on."),
            calls("c2", "shell", json!({"command": "echo second"})),
        ]),
        reply(&[says("Done.")]),
    ])
    .await;
    let run = fixture.start("A long task").await;
    until(&fixture.service, &run, finished).await;

    let requests = fixture.http.requests();
    let [first, _, last] = &requests[..] else {
        panic!("{} requests", requests.len());
    };
    let setting = &body(first)["context_management"][0];
    assert_eq!(setting["type"], "compaction");
    assert!(setting["compact_threshold"].as_u64().unwrap() < 272_000);

    let sent = body(last)["input"].as_array().unwrap().clone();
    let kinds: Vec<_> = sent.iter().map(|item| item["type"].as_str()).collect();
    let expected = [
        "compaction",
        "message",
        "function_call",
        "function_call_output",
    ];
    assert_eq!(kinds, expected.map(Some), "{sent:#?}");
    assert_eq!(sent[0], condensed);

    // The user still sees everything.
    let updates = until(&fixture.service, &run, finished).await;
    assert!(matches!(saved(&updates)[0], Event::User { text } if text == "A long task"));
}

/// A reply with one command that needs permission. It leaves a line in `log`
/// each time it runs.
fn asks(id: &str) -> MockHttpResponse {
    let arguments = json!({"command": "echo ran >> log", "justification": "May I?",
                           "sandbox_permissions": "require_escalated"});
    reply(&[calls(id, "shell", arguments)])
}

/// Follow `run` until it has asked about call `id` and gone idle.
async fn asked(service: &Service, run: &Run, id: &str) {
    until(service, run, |update| {
        matches!(update, Update::Saved { event: Event::Asked { call_id, .. }, .. } if call_id == id)
    })
    .await;
    assert_eq!(status(service, run).await, Status::Asking);
}

fn times_run(fixture: &Fixture) -> usize {
    std::fs::read_to_string(fixture.workspace.path().join("log"))
        .map_or(0, |log| log.lines().count())
}

fn result(updates: &[Update], id: &str) -> (ToolStatus, String) {
    let found = saved(updates).into_iter().find_map(|event| match event {
        Event::ToolResult {
            call_id,
            status,
            output,
        } if call_id == id => Some((*status, output.clone())),
        _ => None,
    });
    found.unwrap_or_else(|| panic!("no result for {id}: {updates:#?}"))
}

#[tokio::test]
async fn a_command_waits_to_be_allowed() {
    let fixture = Fixture::new([asks("c1"), asks("c2"), asks("c3"), reply(&[says("Done.")])]).await;
    let run = fixture.start("go").await;
    asked(&fixture.service, &run, "c1").await;
    assert_eq!(times_run(&fixture), 0);

    // An answer to some other question changes nothing.
    let answer = |id: &'static str, answer| fixture.service.answer(&run.id, id, answer);
    answer("c9", Answer::Once).await.unwrap();
    assert_eq!(status(&fixture.service, &run).await, Status::Asking);

    // Once is once: the same command asks again.
    answer("c1", Answer::Once).await.unwrap();
    asked(&fixture.service, &run, "c2").await;
    assert_eq!(times_run(&fixture), 1);

    // Always covers the third.
    answer("c2", Answer::Always).await.unwrap();
    let updates = until(&fixture.service, &run, finished).await;
    assert_eq!(times_run(&fixture), 3);
    assert_eq!(result(&updates, "c3").0, ToolStatus::Ok);
    assert_eq!(status(&fixture.service, &run).await, Status::Done);

    // Answering again does not start it again.
    answer("c2", Answer::Once).await.unwrap();
    assert_eq!(status(&fixture.service, &run).await, Status::Done);
}

#[tokio::test]
async fn a_refused_command_does_not_run_and_the_model_is_told() {
    let fixture = Fixture::new([asks("c1"), asks("c2"), reply(&[says("All right.")])]).await;
    let run = fixture.start("go").await;
    asked(&fixture.service, &run, "c1").await;
    let refuse = fixture.service.answer(&run.id, "c1", Answer::No);
    refuse.await.unwrap();

    // A message is a no as well, and is read.
    asked(&fixture.service, &run, "c2").await;
    let write = fixture.service.send_message(&run.id, "do it by hand");
    write.await.unwrap();
    let updates = until(&fixture.service, &run, finished).await;
    for id in ["c1", "c2"] {
        let (status, output) = result(&updates, id);
        assert_eq!(status, ToolStatus::Error);
        assert!(output.contains("did not allow"), "{output}");
    }
    assert_eq!(times_run(&fixture), 0);
    let input = body(&fixture.http.requests()[2])["input"].to_string();
    assert!(
        input.rfind("did not allow") < input.find("do it by hand"),
        "{input}"
    );
}

#[tokio::test]
async fn a_question_is_still_open_after_a_restart() {
    let mut fixture = Fixture::new([asks("c1"), reply(&[says("Done.")])]).await;
    let run = fixture.start("go").await;
    asked(&fixture.service, &run, "c1").await;

    fixture.service.shutdown().await;
    let elsewhere = tempfile::tempdir().unwrap();
    for file in std::fs::read_dir(fixture.home.path()).unwrap() {
        let file = file.unwrap();
        if file.file_type().unwrap().is_file() {
            std::fs::copy(file.path(), elsewhere.path().join(file.file_name())).unwrap();
        }
    }
    fixture.service = open(elsewhere.path(), &fixture.http).await;
    assert_eq!(status(&fixture.service, &run).await, Status::Asking);

    let allow = fixture.service.answer(&run.id, "c1", Answer::Once);
    allow.await.unwrap();
    let updates = until(&fixture.service, &run, finished).await;
    assert_eq!(result(&updates, "c1").0, ToolStatus::Ok);
    assert_eq!(times_run(&fixture), 1);
}

#[tokio::test]
async fn a_run_can_be_stopped_while_it_asks() {
    let fixture = Fixture::new([asks("c1")]).await;
    let run = fixture.start("go").await;
    asked(&fixture.service, &run, "c1").await;
    fixture.service.cancel_run(&run.id).await.unwrap();
    let updates = until(&fixture.service, &run, finished).await;
    assert_eq!(result(&updates, "c1").0, ToolStatus::Interrupted);
    assert_eq!(status(&fixture.service, &run).await, Status::Stopped);
    assert_eq!(times_run(&fixture), 0);
}
