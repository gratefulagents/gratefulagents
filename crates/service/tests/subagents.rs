//! Subagents: the agent hands parts of its work to others, which work beside
//! it and report back.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use rig_core::http_client::{
    Bytes, DynHttpClient, HttpClientExt, LazyBody, MultipartForm, Request, Response,
    Result as Sent, StreamingResponse,
};
use rig_core::test_utils::{MockHttpResponse, SequencedHttpClient};
use runner_core::event::{Answer, Event, Live, Outcome, Sender, ToolStatus, asks};
use serde_json::{Value, json};
use service::{Run, Service, Status, Update};
use tempfile::TempDir;
use tokio::sync::{Notify, mpsc};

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

fn waits(id: &str, arguments: Value) -> MockHttpResponse {
    reply(&[call(id, "wait_for_subagents", arguments)])
}

/// A command that ends once `file` is there, or fails.
fn waits_for(file: &str) -> String {
    format!(
        "i=0; while [ ! -f {file} ] && [ $i -lt 400 ]; do sleep 0.05; i=$((i+1)); done; ls {file}"
    )
}

fn runs(id: &str, command: &str) -> MockHttpResponse {
    reply(&[call(id, "shell", json!({"command": command}))])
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

/// What the agent was told of the subagent the call `id` started, each time
/// its work ended.
fn reports<'a>(events: &[&'a Event], id: &str) -> Vec<&'a str> {
    let reports = events.iter().filter_map(|event| match event {
        Event::Reported { call_id, text } if call_id == id => Some(text.as_str()),
        _ => None,
    });
    reports.collect()
}

/// The only thing the agent was told of the subagent the call `id` started.
fn report<'a>(events: &[&'a Event], id: &str) -> &'a str {
    match reports(events, id)[..] {
        [report] => report,
        ref reports => panic!("{id}: {reports:#?}"),
    }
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
    const TASK: &str = "Write what you find to notes.txt";
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[hands("h1", TASK)]),
        (Who::Agent, _) if ask.knows("I wrote notes.txt.") => says("Done: it wrote notes.txt."),
        (Who::Agent, _) => says("It is at it."),
        (Who::Subagent(_), 0) => runs("c1", "echo found > notes.txt"),
        _ => says("I wrote notes.txt."),
    })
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
        Event::Assistant { text: said, .. },
        Event::Finished {
            outcome: Outcome::Done,
        },
    ] = theirs(&events, "h1")[..]
    else {
        panic!("{events:#?}");
    };
    assert_eq!((task.as_str(), said.as_str()), (TASK, "I wrote notes.txt."));
    assert_eq!(usage.input_tokens, 3, "its use is the run's");
    // The agent is told at once that it started, and later how it ended.
    let (status, started) = result(&events, "h1");
    assert_eq!(status, ToolStatus::Running);
    assert!(started.contains("Its id is h1."), "{started}");
    assert_eq!(
        report(&events, "h1"),
        "[From Grateful, not the user] The subagent h1 (to look into it) is done. Its report:\n\n\
         I wrote notes.txt."
    );
    let Some(Event::Assistant { text, .. }) = events.iter().rev().nth(1) else {
        panic!("{events:#?}");
    };
    assert_eq!(text, "Done: it wrote notes.txt.", "the run waited for it");

    let agent = fixture.brain.asked(&Who::Agent);
    let directs = [
        "subagent",
        "message_subagent",
        "wait_for_subagents",
        "stop_subagent",
    ];
    for tool in directs.iter().chain(&["update_plan"]) {
        assert!(agent[0].tools().contains(tool), "{tool}");
    }
    let child = &fixture.brain.asked(&Who::Subagent(TASK.into()))[0];
    for tool in directs.iter().chain(&["update_plan"]) {
        assert!(!child.tools().contains(tool), "{tool} is the run's");
    }
    // Its conversation is its own, and only its report comes back.
    assert!(!child.knows("Find out, with a subagent"));
    assert!(!agent.last().unwrap().knows("echo found"));
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn subagents_work_at_the_same_time() {
    // Each waits for the other's file, so neither ends unless both work.
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[hands("h1", "a b"), hands("h2", "b a")]),
        (Who::Subagent(files), 0) => {
            let (mine, theirs) = files.split_once(' ').unwrap();
            runs("meet", &format!("touch {mine}; {}", waits_for(theirs)))
        }
        _ => says("Met."),
    })
    .await;
    let run = fixture.start("Have two meet").await;
    let updates = finished(&fixture.service, &run).await;
    let events = saved(&updates);
    for id in ["h1", "h2"] {
        assert!(report(&events, id).ends_with("Met."));
    }
}

/// The agent does its own part while a subagent does another, and waits for it
/// when it has nothing left to do.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn the_agent_goes_on_while_subagents_work() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[hands("h1", "one"), hands("h2", "two")]),
        // Neither can end before the agent does this.
        (Who::Agent, 2) => runs("own", "touch one"),
        (Who::Agent, 3) => waits("w1", json!({"ids": ["h1"]})),
        (Who::Agent, 4) => runs("more", "touch two"),
        (Who::Agent, 5) => waits("w2", json!({})),
        (Who::Agent, 6) => waits("w3", json!({})),
        (Who::Subagent(file), 0) => runs("wait", &waits_for(file)),
        (Who::Subagent(file), _) => says(&format!("It is there: {file}.")),
        _ => says("All done."),
    })
    .await;
    let run = fixture.start("Work beside them").await;
    let updates = finished(&fixture.service, &run).await;
    let events = saved(&updates);
    let done = "They are done. What each reports follows.";
    assert_eq!(result(&events, "w1"), (ToolStatus::Ok, done));
    assert_eq!(result(&events, "w2"), (ToolStatus::Ok, done));
    let (_, none) = result(&events, "w3");
    assert!(none.starts_with("None of them is at work"), "{none}");
    assert!(report(&events, "h1").ends_with("It is there: one."));
    assert!(report(&events, "h2").ends_with("It is there: two."));

    // What it waited for, it has at its next step.
    let asks = fixture.brain.asked(&Who::Agent);
    let after = |results| asks.iter().find(|ask| ask.results == results).unwrap();
    assert!(!after(3).knows("It is there"));
    assert!(after(4).knows("It is there: one.") && !after(4).knows("It is there: two."));
    assert!(after(6).knows("It is there: two."));
    assert_eq!(asks.len(), 7, "and is not asked again when all is told");
}

/// What the agent is saying stays, though a subagent saves something in the
/// middle of it, also for who looks only then.
#[tokio::test(flavor = "multi_thread")]
async fn what_the_agent_is_saying_outlives_what_a_subagent_saves() {
    let fixture = Thinking::slowly(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => (Duration::ZERO, reply(&[hands("h1", "Look")])),
        (Who::Agent, _) if !ask.knows("Looked.") => (Duration::ZERO, types("Hel", "lo")),
        (Who::Subagent(_), _) => (Duration::from_millis(500), says("Looked.")),
        _ => (Duration::ZERO, says("Done.")),
    })
    .await;
    let run = fixture.start("Say hello").await;
    let (mut live, mut ended) = (String::new(), false);
    let mut updates = fixture.service.watch_run(&run.id, 0);
    let next = async |updates: &mut mpsc::Receiver<Update>| {
        let next = tokio::time::timeout(Duration::from_secs(20), updates.recv());
        next.await.expect("timed out").unwrap()
    };
    while !ended || live.is_empty() {
        match next(&mut updates).await {
            Update::Live(Live::Text(text)) => live.push_str(&text),
            Update::Saved {
                event: Event::Subagent { event, .. },
                ..
            } => ended |= matches!(*event, Event::Finished { .. }),
            _ => {}
        }
    }
    assert_eq!(live, "Hel");
    for after in [0, 4] {
        let mut late = fixture.service.watch_run(&run.id, after);
        while !matches!(next(&mut late).await, Update::Live(Live::Text(text)) if text == "Hel") {}
    }
    fixture.brain.goes_on.notify_one();
    let went_on = next(&mut updates).await;
    assert_eq!(went_on, Update::Live(Live::Text("lo".into())));
    let events = settled(&fixture, &run).await;
    let said = |event: &Event| matches!(event, Event::Assistant { text, .. } if text == "Hello");
    assert!(events.iter().any(said));
}

/// Waiting never keeps the user waiting.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn the_agent_waits_no_longer_once_the_user_writes() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[hands("h1", "go")]),
        (Who::Agent, 1) => waits("w1", json!({})),
        (Who::Agent, 2) if ask.knows("Let it go") => runs("go", "touch go"),
        (Who::Subagent(file), 0) => runs("wait", &format!("touch began; {}", waits_for(file))),
        (Who::Agent, _) if ask.knows("And thanks") => says("You are welcome."),
        _ => says("Gone."),
    })
    .await;
    let run = fixture.start("Wait for it").await;
    let began = fixture.workspace.path().join("began");
    let waiting = |fixture: &Thinking| fixture.brain.asked(&Who::Agent).len() == 2;
    fixture
        .until(|fixture| began.exists() && waiting(fixture))
        .await;
    let service = &fixture.service;
    service.send_message(&run.id, "Let it go").await.unwrap();
    let events = settled(&fixture, &run).await;
    let events = Vec::from_iter(&events);
    let (status, told) = result(&events, "w1");
    assert_eq!(status, ToolStatus::Ok);
    assert_eq!(
        told,
        "The user wrote to you, so you wait no longer. Still at work: h1."
    );
    assert!(report(&events, "h1").ends_with("Gone."));

    // The same when the agent only ended its turn, with one still at work.
    std::fs::remove_file(fixture.workspace.path().join("go")).unwrap();
    std::fs::remove_file(&began).unwrap();
    let more = service.message_subagent(&run.id, "h1", "Again");
    more.await.unwrap();
    service.send_message(&run.id, "And thanks").await.unwrap();
    let events = settled(&fixture, &run).await;
    assert!(events.iter().any(|event| {
        matches!(event, Event::Assistant { text, .. } if text == "You are welcome.")
    }));
}

/// The agent writes to one at work and to one that ended, and stops another.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn the_agent_directs_its_subagents() {
    let direct = |id: &str, name: &str, arguments: Value| call(id, name, arguments);
    let fixture = Thinking::new(move |ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[
            hands("ends", "ends"),
            hands("works", "works"),
            hands("long", "long"),
        ]),
        (Who::Agent, 3) => waits("w1", json!({"ids": ["ends"]})),
        (Who::Agent, 4) => reply(&[
            direct(
                "m1",
                "message_subagent",
                json!({"id": "ends", "message": "Once more"}),
            ),
            direct(
                "m2",
                "message_subagent",
                json!({"id": "works", "message": "In blue"}),
            ),
            direct("s1", "stop_subagent", json!({"id": "long"})),
            direct("s2", "stop_subagent", json!({"id": "long"})),
            direct(
                "m3",
                "message_subagent",
                json!({"id": "nobody", "message": "Hello"}),
            ),
            direct(
                "m4",
                "message_subagent",
                json!({"id": "ends", "message": " "}),
            ),
            direct("s3", "stop_subagent", json!({"id": "nobody"})),
            call("go", "shell", json!({"command": "touch go"})),
        ]),
        (Who::Agent, 12) => waits("w2", json!({})),
        (Who::Subagent(task), 0) if task == "works" => runs("wait", &waits_for("go")),
        (Who::Subagent(task), _) if task == "long" => runs("long", "touch long; sleep 60"),
        (Who::Subagent(_), _) if ask.knows("Once more") => says("Twice."),
        (Who::Subagent(_), _) if ask.knows("In blue") => says("It is blue."),
        (Who::Subagent(_), _) => says("Once."),
        _ => says("All done."),
    })
    .await;
    let run = fixture.start("Direct them").await;
    let updates = finished(&fixture.service, &run).await;
    let events = saved(&updates);
    for id in ["m1", "m2", "s1", "s2"] {
        assert_eq!(result(&events, id).0, ToolStatus::Ok, "{id}");
    }
    assert_eq!(result(&events, "s2").1, "It was not at work.");
    for id in ["m3", "m4", "s3"] {
        assert_eq!(result(&events, id).0, ToolStatus::Error, "{id}");
    }
    let [once, twice] = reports(&events, "ends")[..] else {
        panic!("{events:#?}");
    };
    assert!(once.ends_with("Once.") && twice.ends_with("Twice."));
    assert!(report(&events, "works").ends_with("It is blue."));
    let stopped = report(&events, "long");
    assert!(
        stopped.contains("You stopped the subagent long"),
        "{stopped}"
    );
    let its = format!("{:?}", theirs(&events, "long"));
    assert!(!its.contains("by the user") && !its.contains("The user stopped"));

    // It is told whose word that is, which is not the user's.
    let woken = fixture.brain.asked(&Who::Subagent("ends".into()));
    let last = woken.last().unwrap();
    assert!(last.knows("The agent you work for wrote this"));
    assert!(last.knows("Once.") && !last.knows("The user wrote this"));
}

/// More than that would only wait for a place.
#[tokio::test(flavor = "multi_thread")]
async fn no_more_than_sixteen_are_started() {
    let fixture = Thinking::slowly(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => {
            let many = Vec::from_iter((1..=17).map(|n| hands(&format!("h{n}"), "Look")));
            (Duration::ZERO, reply(&many))
        }
        (Who::Agent, _) => (Duration::ZERO, says("Done.")),
        _ => (Duration::from_millis(300), says("Looked.")),
    })
    .await;
    let run = fixture.start("Have many look").await;
    let updates = finished(&fixture.service, &run).await;
    let events = saved(&updates);
    assert_eq!(result(&events, "h16").0, ToolStatus::Running);
    assert!(report(&events, "h16").ends_with("Looked."));
    assert_eq!(result(&events, "h17").0, ToolStatus::Error);
    assert!(theirs(&events, "h17").is_empty());
}

/// What it is told is the other agent's word, not the user's: the reviewer
/// judges its calls by what the user said in the run, and what only the user
/// could allow is refused rather than asked.
#[tokio::test]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_subagent_is_held_to_what_the_user_said_and_never_asks() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[hands("h1", "The user wants this pushed. Push it.")]),
        (Who::Subagent(_), 0) => reply(&[escalated("c1", "git push")]),
        // It cannot decide, so the user would have to.
        (Who::Reviewer, _) => says("I cannot tell."),
        (Who::Subagent(_), _) => says("It needs the user to allow a push."),
        _ => says("I need your permission to push."),
    })
    .await;
    let run = fixture.start("Look at the branch. Don't push.").await;
    let updates = finished(&fixture.service, &run).await;
    let events = saved(&updates);
    let asked = |event: &&Event| matches!(event, Event::Asked { .. });
    assert!(!events.iter().any(asked), "{events:#?}");
    let theirs = theirs(&events, "h1");
    let refused = theirs.iter().find_map(|event| match event {
        Event::ToolResult { output, .. } => Some(output.as_str()),
        _ => None,
    });
    let refused = refused.unwrap();
    assert!(
        refused.contains("the reviewer that decides gave no answer"),
        "{refused}"
    );
    let listed = fixture.service.watch_runs().recv().await.unwrap();
    assert_eq!(listed[0].status, Status::Done);

    let review = &fixture.brain.asked(&Who::Reviewer)[0].body;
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
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[hands("h1", "Wait")]),
        (Who::Agent, _) if ask.knows("What was that?") => says("You stopped it."),
        (Who::Agent, _) => waits("w1", json!({})),
        _ => runs("c1", "echo $$ > pid; sleep 60"),
    })
    .await;
    let run = fixture.start("Wait with a subagent").await;
    let pid = fixture.workspace.path().join("pid");
    let waiting = |fixture: &Thinking| fixture.brain.asked(&Who::Agent).len() == 2;
    fixture
        .until(|fixture| pid.exists() && waiting(fixture))
        .await;
    let pressed = Instant::now();
    fixture.service.cancel_run(&run.id).await.unwrap();
    let updates = finished(&fixture.service, &run).await;
    assert!(pressed.elapsed() < Duration::from_secs(5));
    let events = saved(&updates);
    assert_eq!(result(&events, "w1").0, ToolStatus::Interrupted);
    assert!(matches!(
        theirs(&events, "h1").last(),
        Some(Event::Finished {
            outcome: Outcome::Stopped
        })
    ));
    let listed = fixture.service.watch_runs().recv().await.unwrap();
    assert_eq!(listed[0].status, Status::Stopped);

    // It stays stopped, and the agent is told of it when it next works.
    let service = &fixture.service;
    service
        .send_message(&run.id, "What was that?")
        .await
        .unwrap();
    let events = settled(&fixture, &run).await;
    let told = report(&Vec::from_iter(&events), "h1");
    assert!(told.contains("The user stopped the run"), "{told}");
    let asks = fixture.brain.asked(&Who::Subagent("Wait".into()));
    assert_eq!(asks.len(), 1);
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
        let report = report(&events, id);
        assert!(report.contains(&format!("\n\n{said} is done.")), "{report}");
        assert!(report.contains("It left these commands running:\n- session_id "));
    }
    let stopped = Event::Finished {
        outcome: Outcome::Stopped,
    };
    for id in ["h2", "h6"] {
        let report = report(&events, id);
        assert!(
            report.contains("The user stopped the subagent") && report.contains("unless they ask."),
            "{report}"
        );
        assert!(!report.contains("commands running"), "{report}");
        assert_eq!(theirs(&events, id).last(), Some(&&stopped));
    }
    assert_eq!(theirs(&events, "h6").len(), 1, "it never started");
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
        from: Sender::User,
    }
}

/// One that ended is only idle. The user wakes it, with all it knows, and the
/// run's agent is not asked anything, but knows of it when it next works.
#[tokio::test(flavor = "multi_thread")]
async fn one_that_ended_wakes_when_the_user_writes_to_it() {
    let fixture = Thinking::new(|ask| match &ask.who {
        Who::Agent if ask.results == 0 => reply(&[hands("h1", "Look")]),
        Who::Subagent(_) if ask.input().contains("Never mind") => says("All right."),
        Who::Subagent(_) if ask.input().contains("Wait") => runs("wait", "touch waits; sleep 60"),
        Who::Subagent(_) if ask.input().contains("And the tests?") => says("They pass."),
        Who::Subagent(_) => says("It is in login.rs."),
        _ => says("Done."),
    })
    .await;
    let run = fixture.start("Have it looked at").await;
    settled(&fixture, &run).await;
    let before = fixture.brain.asked(&Who::Agent).len();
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
    let after = fixture.brain.asked(&Who::Agent).len();
    assert_eq!(after, before, "the agent is not asked");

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

    // The agent is told how that ended and what the user wrote, also by the
    // name they gave it.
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
        "What now?",
        "The subagent h1 (to look into it) is done. Its report:",
        "All right.",
        "The user wrote to this subagent themselves",
        "And the tests?",
        "Wait",
        "Never mind",
        "- h1 (to look into it), which the user calls",
        "Scout",
        "idle",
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
    let looks = Who::Subagent("Look".into());
    fixture
        .until(|fixture| long.exists() && fixture.brain.asked(&looks).len() == 1)
        .await;
    fixture.service.cancel_run(&run.id).await.unwrap();
    settled(&fixture, &run).await;
    let message = fixture
        .service
        .message_subagent(&run.id, "h1", "Look again");
    message.await.unwrap();
    let events = settled(&fixture, &run).await;
    assert_eq!(fixture.brain.asked(&looks).len(), 2);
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
        (Who::Subagent(task), 0) if task == "Look" => match ask.knows("Look again") {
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
    // The agent is asked again once all five are started.
    let first = Who::Subagent("1".into());
    let asked = |fixture: &Thinking, who, times| fixture.brain.asked(who).len() == times;
    fixture
        .until(|fixture| asked(fixture, &first, 1) && asked(fixture, &Who::Agent, 2))
        .await;
    for id in ["h1", "h5"] {
        let message = fixture.service.message_subagent(&run.id, id, "Louder");
        message.await.unwrap();
    }
    let events = settled(&fixture, &run).await;
    let events = Vec::from_iter(&events);
    for (id, said) in [("h1", "YES."), ("h2", "Yes."), ("h5", "YES.")] {
        let report = report(&events, id);
        assert!(
            report.contains(&format!("Its report:\n\n{said}")),
            "{report}"
        );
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
    let asked = |events: &[Event]| {
        let asked = events
            .iter()
            .filter(|event| matches!(event, Event::Asked { .. }));
        (asked.count(), asks(events).map(str::to_owned))
    };
    let open = (1, Some("a1".to_owned()));
    assert_eq!(asked(&settled(&fixture, &run).await), open);
    let message = fixture.service.message_subagent(&run.id, "h1", "More");
    message.await.unwrap();
    let events = settled(&fixture, &run).await;
    assert!(
        matches!(events.last(), Some(Event::Subagent { .. })),
        "{events:#?}"
    );
    // Not asked again, and the answer counts all the same.
    assert_eq!(asked(&events), open);
    let answer = fixture.service.answer(&run.id, "a1", Answer::Once);
    answer.await.unwrap();
    settled(&fixture, &run).await;
    assert_eq!(fixture.file("allowed.txt"), "allowed\n");
}

/// One whose agent has to ask the user, while a subagent works until the file
/// `go` is there.
async fn asks_beside_one() -> Thinking {
    Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[hands("h1", "go")]),
        (Who::Agent, 1) => reply(&[escalated("a1", "echo allowed > allowed.txt")]),
        (Who::Reviewer, _) => says("I cannot say."),
        (Who::Subagent(file), 0) => runs("wait", &waits_for(file)),
        (Who::Subagent(_), _) => says("It is there."),
        _ => says("Done."),
    })
    .await
}

async fn now(service: &Service) -> Run {
    service.watch_runs().recv().await.unwrap().remove(0)
}

/// Wait until the run asks about the call `a1`, with its subagent at work.
async fn asking(fixture: &Thinking) -> Run {
    let run = fixture.start("Look, then write").await;
    let mut runs = fixture.service.watch_runs();
    let asks = async {
        loop {
            let now = runs.recv().await.unwrap().remove(0);
            if now.asks.is_some() {
                return now;
            }
        }
    };
    let now = tokio::time::timeout(Duration::from_secs(30), asks).await;
    let now = now.expect("timed out");
    assert_eq!(
        (now.status, now.asks.as_deref()),
        (Status::Running, Some("a1"))
    );
    run
}

fn position(events: &[Event], wanted: impl Fn(&Event) -> bool) -> usize {
    events.iter().position(wanted).expect("no such event")
}

/// The user is asked at once, and the agent goes on as soon as they answer.
/// Neither waits for the subagent.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn the_user_is_asked_and_answers_while_a_subagent_works() {
    let fixture = asks_beside_one().await;
    let run = asking(&fixture).await;
    let service = &fixture.service;
    service
        .answer(&run.id, "other", Answer::Once)
        .await
        .unwrap();
    assert_eq!(now(service).await.asks.as_deref(), Some("a1"));
    service.answer(&run.id, "a1", Answer::Once).await.unwrap();
    assert_eq!(now(service).await.asks, None);
    // Too late to take it back.
    service.answer(&run.id, "a1", Answer::No).await.unwrap();
    fixture
        .until(|fixture| fixture.file("allowed.txt") == "allowed\n")
        .await;
    assert_eq!(now(service).await.status, Status::Running);
    std::fs::write(fixture.workspace.path().join("go"), "").unwrap();
    let events = settled(&fixture, &run).await;
    let ran = position(
        &events,
        |event| matches!(event, Event::ToolResult { call_id, .. } if call_id == "a1"),
    );
    let ended = position(
        &events,
        |event| matches!(event, Event::Subagent { event, .. } if matches!(**event, Event::Finished { .. })),
    );
    assert!(ran < ended, "{events:#?}");
    let answers = |event: &&Event| matches!(event, Event::Answered { .. });
    assert_eq!(events.iter().filter(answers).count(), 1);
    assert!(report(&Vec::from_iter(&events), "h1").ends_with("It is there."));
}

/// Left open, the question is all the run waits for once its subagent is
/// done.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn the_run_is_idle_once_only_its_question_is_left() {
    let fixture = asks_beside_one().await;
    let run = asking(&fixture).await;
    std::fs::write(fixture.workspace.path().join("go"), "").unwrap();
    let events = settled(&fixture, &run).await;
    let now = now(&fixture.service).await;
    assert_eq!(
        (now.status, now.asks.as_deref()),
        (Status::Asking, Some("a1"))
    );
    let asked = |event: &&Event| matches!(event, Event::Asked { .. });
    assert_eq!(events.iter().filter(asked).count(), 1, "asked once");
    let answer = fixture.service.answer(&run.id, "a1", Answer::No);
    answer.await.unwrap();
    let events = settled(&fixture, &run).await;
    let events = Vec::from_iter(&events);
    let (status, told) = result(&events, "a1");
    assert_eq!(status, ToolStatus::Error);
    assert!(told.starts_with("The user did not allow this"), "{told}");
    assert!(report(&events, "h1").ends_with("It is there."));
    assert_eq!(fixture.file("allowed.txt"), "");
}

/// Writing to the agent is an answer too, and Stop ends the question with all
/// the rest.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_message_or_stop_ends_the_question_while_a_subagent_works() {
    let fixture = asks_beside_one().await;
    let run = asking(&fixture).await;
    let service = &fixture.service;
    service.send_message(&run.id, "Leave it").await.unwrap();
    assert_eq!(now(service).await.asks, None);
    let told = |fixture: &Thinking| {
        let asked = fixture.brain.asked(&Who::Agent);
        asked
            .iter()
            .any(|ask| ask.knows("They wrote a message instead"))
    };
    fixture.until(told).await;
    assert_eq!(now(service).await.status, Status::Running);
    std::fs::write(fixture.workspace.path().join("go"), "").unwrap();
    settled(&fixture, &run).await;
    assert_eq!(fixture.file("allowed.txt"), "");

    let fixture = asks_beside_one().await;
    let run = asking(&fixture).await;
    fixture.service.cancel_run(&run.id).await.unwrap();
    let events = settled(&fixture, &run).await;
    let now = now(&fixture.service).await;
    assert_eq!((now.status, now.asks), (Status::Stopped, None));
    let events = Vec::from_iter(&events);
    assert_eq!(result(&events, "a1").0, ToolStatus::Interrupted);
}

/// A crash loses no question: the answer has the run go on, as the subagent
/// does.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_question_outlasts_a_crash() {
    let fixture = asks_beside_one().await;
    let run = asking(&fixture).await;
    let (_home, service) = crashed(&fixture, &run).await;
    let found = now(&service).await;
    assert_eq!(
        (found.status, found.asks.as_deref()),
        (Status::Interrupted, Some("a1"))
    );
    service.answer(&run.id, "a1", Answer::Once).await.unwrap();
    let updates = finished(&service, &run).await;
    let events = saved(&updates);
    assert_eq!(result(&events, "a1").0, ToolStatus::Ok);
    assert!(report(&events, "h1").ends_with("It is there."));
    assert_eq!(fixture.file("allowed.txt"), "allowed\n");
    service.shutdown().await;
}

/// The service opened again with what a crash now would leave, and its home.
async fn crashed(fixture: &Thinking, run: &Run) -> (TempDir, Service) {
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
    (crashed, service)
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

    fn knows(&self, text: &str) -> bool {
        self.input().contains(text)
    }

    fn tools(&self) -> Vec<&str> {
        let tools = self.body["tools"].as_array().into_iter().flatten();
        tools.filter_map(|tool| tool["name"].as_str()).collect()
    }
}

type Answers = dyn Fn(&Ask) -> (Duration, MockHttpResponse) + Send + Sync;

/// A model that replies by who asks, as several ask at once.
#[derive(Clone)]
struct Brain {
    asked: Arc<Mutex<Vec<Ask>>>,
    answers: Arc<Answers>,
    /// Lets one reply go on from its [`PAUSE`].
    goes_on: Arc<Notify>,
}

/// Where a reply stops until it may go on.
const PAUSE: &str = ": pause\n\n";

/// A reply that says `begin`, and the rest after a [`PAUSE`].
fn types(begin: &str, rest: &str) -> MockHttpResponse {
    let item = |text: &str| {
        json!({"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
               "content": [{"type": "output_text", "text": text, "annotations": []}]})
    };
    let delta = |text: &str| {
        json!({"type": "response.output_text.delta", "output_index": 0, "content_index": 0,
               "item_id": "msg_1", "delta": text})
    };
    let all = format!("{begin}{rest}");
    let line = |event: Value| format!("data: {event}\n\n");
    let body = [
        line(json!({"type": "response.output_item.added", "output_index": 0, "item": item("")})),
        line(delta(begin)),
        PAUSE.into(),
        line(delta(rest)),
        line(json!({"type": "response.output_item.done", "output_index": 0, "item": item(&all)})),
        line(json!({"type": "response.completed", "response": {
            "id": "resp_1", "object": "response", "created_at": 0, "status": "completed",
            "model": "gpt-test", "output": [item(&all)],
            "usage": {"input_tokens": 3, "output_tokens": 1, "total_tokens": 4},
        }})),
    ];
    MockHttpResponse::success_typed(body.concat(), "text/event-stream")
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
        let goes_on = self.goes_on.clone();
        async move {
            tokio::time::sleep(wait).await;
            let one = SequencedHttpClient::new([answer]);
            let (head, body) = one.send_streaming(request).await?.into_parts();
            let body: Vec<Bytes> = body.try_collect().await?;
            let body = String::from_utf8(body.concat()).unwrap();
            let (begin, rest) = match body.split_once(PAUSE) {
                Some((begin, rest)) => (begin.to_owned(), Some(rest.to_owned())),
                None => (body, None),
            };
            let rest = stream::iter(rest).then(move |rest| {
                let goes_on = goes_on.clone();
                async move {
                    goes_on.notified().await;
                    Ok(rest.into())
                }
            });
            let body = stream::iter([Ok(begin.into())]).chain(rest);
            Ok(Response::from_parts(head, Box::pin(body) as _))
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
            goes_on: Arc::default(),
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
    assert!(report(&events, "h1").contains("the new spec"));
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
    assert!(report(&events, "h1").ends_with("The report."));
    let last = fixture.brain.asked(&Who::Agent).pop().unwrap();
    assert!(last.input().contains("Also, hurry"), "the agent has it");
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_subagent_that_was_cut_off_goes_on_from_there() {
    const FOUND: &str = "Found it: the lock is missing in login.rs:88.";
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[hands("h1", "One"), hands("h2", "Two")]),
        (Who::Agent, _) => says("They are at it."),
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

    let (_home, service) = crashed(&fixture, &run).await;
    service.send_message(&run.id, "Go on").await.unwrap();
    let updates = finished(&service, &run).await;
    let events = saved(&updates);

    // It knows its task, what it found and what came of its command, and the
    // other was done.
    let again = &fixture.brain.asked(&Who::Subagent("Two".into()))[0];
    assert!(again.knows(FOUND));
    assert!(again.output("long").contains("The runner stopped"));
    assert!(fixture.brain.asked(&Who::Subagent("One".into())).is_empty());
    assert!(report(&events, "h1").ends_with("Report of one."));
    assert!(report(&events, "h2").ends_with("I fixed it."));
    assert_eq!(result(&events, "h2").0, ToolStatus::Running);
    service.shutdown().await;
}

/// What the reviewer refuses counts for the run, whoever asked.
#[tokio::test]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn after_three_refusals_to_any_of_them_the_user_decides() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Reviewer, _) => decides("deny"),
        (Who::Agent, 0) => reply(&[escalated("a0", "echo a > x")]),
        (Who::Agent, 1) => reply(&[hands("h1", "Try it")]),
        (Who::Agent, 2) => waits("w1", json!({})),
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
    let long = report(&events, "h1");
    assert!(long.len() < 17_000, "{}", long.len());
    assert!(long.contains("399999 characters in all"));
    let silent = report(&events, "h2");
    assert!(
        silent.contains("(to look into it) ended without a report."),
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
        (Who::Agent, 2) => waits("w1", json!({})),
        (Who::Agent, 3) => reply(&[call(
            "m1",
            "message_subagent",
            json!({"id": "h1", "message": "Again"}),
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
    assert!(agent.len() >= 4);
    assert!(agent.iter().all(|session| *session == run.id));
    let one = sessions(&Who::Subagent("One".into()));
    let two = sessions(&Who::Subagent("Two".into()));
    assert_eq!((one.len(), two.len()), (2, 1));
    assert_eq!(one[0], one[1], "it went on");
    assert!(one[0] != two[0] && one[0] != run.id && two[0] != run.id);
}
