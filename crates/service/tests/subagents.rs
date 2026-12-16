//! Subagents: the agent hands parts of its work to others, which report back.

use std::path::Path;
use std::time::{Duration, Instant};

use rig_core::http_client::DynHttpClient;
use rig_core::test_utils::{CapturedHttpRequest, MockHttpResponse, SequencedHttpClient};
use runner_core::event::{Event, Outcome, ToolStatus};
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
        Event::Subagent { call_id, event } if call_id == id => Some(&**event),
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
    assert!(refused.unwrap().contains("a subagent cannot ask"));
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
