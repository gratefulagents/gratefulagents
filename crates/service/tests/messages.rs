//! What reaches the agent as it works or rests: the user's messages, and the
//! end of commands that were left running.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::*;
use rig_core::test_utils::MockHttpResponse;
use runner_core::commands::session_of;
use runner_core::event::{Event, Outcome, ToolStatus};
use serde_json::json;
use service::{Run, Status};

/// A command that goes on by itself after half a second.
fn leaves(id: &str, command: &str) -> MockHttpResponse {
    let arguments = json!({"command": command, "yield_time_ms": 500});
    reply(&[call(id, "shell", arguments)])
}

/// Wait, for long, for the command that the call `from` left running.
fn waits_on(id: &str, ask: &Ask, from: &str) -> MockHttpResponse {
    let session = session_of(&ask.output(from)).unwrap();
    let arguments = json!({"session_id": session, "yield_time_ms": 3_600_000});
    reply(&[call(id, "write_stdin", arguments)])
}

fn there(fixture: &Thinking, file: &str) -> bool {
    fixture.workspace.path().join(file).exists()
}

fn touch(folder: &Path, file: &str) {
    std::fs::write(folder.join(file), "").unwrap();
}

/// What the run saved once its turn ended `times` times and it rests.
async fn ended(fixture: &Thinking, run: &Run, times: usize) -> Vec<Event> {
    let mut updates = fixture.service.watch_run(&run.id, 0);
    let wait = async {
        let mut left = times;
        while left > 0 {
            if let Some(service::Update::Saved { event, .. }) = updates.recv().await {
                left -= usize::from(matches!(event, Event::Finished { .. }));
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), wait)
        .await
        .expect("timed out");
    settled(fixture, run).await
}

fn finishes(events: &[Event]) -> usize {
    let finished = |event: &&Event| matches!(event, Event::Finished { .. });
    events.iter().filter(finished).count()
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn the_user_has_the_agent_read_their_message_now() {
    let fixture = Thinking::new(|ask| match ask.results {
        0 => leaves("server", "while [ ! -f go ]; do sleep 0.1; done"),
        1 => reply(&[
            call(
                "tests",
                "shell",
                json!({"command": "echo began; touch began; sleep 60", "yield_time_ms": 120_000}),
            ),
            call("after", "shell", json!({"command": "touch after"})),
        ]),
        _ => says("You are right."),
    })
    .await;
    let service = &fixture.service;
    let run = fixture.start("Test it").await;
    fixture.until(|fixture| there(fixture, "began")).await;
    // There is nothing to read yet, so this must not disturb it.
    service.read_now(&run.id).await.unwrap();
    service.send_message(&run.id, "Not that").await.unwrap();
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(fixture.brain.asked(&Who::Agent).len(), 2, "it is at work");

    service.read_now(&run.id).await.unwrap();
    let since = Instant::now();
    let events = ended(&fixture, &run, 1).await;
    assert!(since.elapsed() < Duration::from_secs(8));
    let events = Vec::from_iter(&events);
    let (status, told) = result(&events, "tests");
    assert_eq!(status, ToolStatus::Interrupted);
    assert!(
        told.starts_with("began\n") && told.contains("wants that read now"),
        "{told}"
    );
    let (status, told) = result(&events, "after");
    assert_eq!(status, ToolStatus::Interrupted);
    assert!(told.contains("wants that read first"), "{told}");
    assert!(!there(&fixture, "after"));
    let last = fixture.brain.asked(&Who::Agent).pop().unwrap();
    assert!(last.knows("Not that"));
    // It is no Stop: the turn is done, and what it left running goes on.
    let now = service.watch_runs().recv().await.unwrap().remove(0);
    assert_eq!((now.status, now.commands.len()), (Status::Done, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_is_cut_short_for_a_message_to_be_read_now() {
    let fixture = Thinking::new(|ask| match ask.knows("Shorter") {
        false => types("It all began", " long ago, and this goes on."),
        true => says("Once."),
    })
    .await;
    let run = fixture.start("Tell me a story").await;
    let asked = |fixture: &Thinking| !fixture.brain.asked(&Who::Agent).is_empty();
    fixture.until(asked).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let service = &fixture.service;
    service.send_message(&run.id, "Shorter").await.unwrap();
    service.read_now(&run.id).await.unwrap();
    let events = ended(&fixture, &run, 1).await;
    let said = events.iter().filter_map(|event| match event {
        Event::Assistant { text, .. } | Event::User { text, .. } => Some(text.as_str()),
        _ => None,
    });
    // What the user saw of it stays.
    let said: Vec<&str> = said.collect();
    assert_eq!(
        said,
        ["Tell me a story", "It all began", "Shorter", "Once."]
    );
    assert!(matches!(
        events.last(),
        Some(Event::Finished {
            outcome: Outcome::Done
        })
    ));
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_mere_wait_ends_once_the_user_writes() {
    let fixture = Thinking::new(|ask| match ask.results {
        0 => leaves("deploy", "while [ ! -f go ]; do sleep 0.1; done; echo up"),
        1 => waits_on("wait", ask, "deploy"),
        2 if ask.knows("How is it going?") => reply(&[call(
            "look",
            "shell",
            json!({"command": "echo fine; touch go"}),
        )]),
        3 => waits_on("again", ask, "deploy"),
        _ => says("It is up."),
    })
    .await;
    let run = fixture.start("Roll it out").await;
    let waits = |fixture: &Thinking| fixture.brain.asked(&Who::Agent).len() == 2;
    fixture.until(waits).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let sent = fixture.service.send_message(&run.id, "How is it going?");
    sent.await.unwrap();
    let events = ended(&fixture, &run, 1).await;
    let events = Vec::from_iter(&events);
    let (status, told) = result(&events, "wait");
    assert_eq!(status, ToolStatus::Running, "the command goes on");
    assert!(told.contains("as the user wrote to you"), "{told}");
    let (status, told) = result(&events, "again");
    assert_eq!(status, ToolStatus::Ok);
    assert!(told.starts_with("up\n"), "{told}");
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_subagents_wait_ends_once_it_is_written_to() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[hands("h1", "Roll it out")]),
        (Who::Agent, _) => says("It did."),
        (_, 0) => leaves("deploy", "sleep 300"),
        (_, 1) => waits_on("wait", ask, "deploy"),
        (_, 2) if ask.knows("Leave it") => {
            let session = session_of(&ask.output("deploy"));
            let stop = json!({"session_id": session, "stop": true});
            reply(&[call("stop", "write_stdin", stop)])
        }
        _ => says("Left it."),
    })
    .await;
    let run = fixture.start("Have it rolled out").await;
    let its = Who::Subagent("Roll it out".into());
    fixture
        .until(|fixture| fixture.brain.asked(&its).len() == 2)
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let service = &fixture.service;
    let sent = service.message_subagent(&run.id, "h1", "Leave it").await;
    sent.unwrap();
    ended(&fixture, &run, 1).await;
    assert_eq!(fixture.brain.asked(&its).len(), 4);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_command_that_ends_after_the_turn_has_the_agent_go_on() {
    let build = "while [ ! -f go ]; do sleep 0.1; done; echo broken; exit 3";
    let fixture = Thinking::new(move |ask| match ask.results {
        0 => leaves("build", build),
        _ if ask.knows("broken") => says("The build broke."),
        _ => says("It is building."),
    })
    .await;
    let run = fixture.start("Build it").await;
    let events = ended(&fixture, &run, 1).await;
    assert_eq!(finishes(&events), 1);
    touch(fixture.workspace.path(), "go");
    let events = ended(&fixture, &run, 2).await;
    let [
        ..,
        Event::Finished { .. },
        Event::CommandEnded {
            command,
            status: ToolStatus::Error,
            how,
            text,
        },
        Event::Assistant { text: said, .. },
        Event::Finished {
            outcome: Outcome::Done,
        },
    ] = &events[..]
    else {
        panic!("{events:#?}");
    };
    assert_eq!((&**command, &**how), (build, "exit status: 3"));
    assert!(
        text.starts_with("[From Grateful, not the user]") && text.contains("\nbroken\n"),
        "{text}"
    );
    assert_eq!(said, "The build broke.");
    assert_eq!(finishes(&events), 2, "it is told once");
    let last = fixture.brain.asked(&Who::Agent).pop().unwrap();
    assert!(!last.knows("no longer running"), "{}", last.input());
}

/// As its turn ends is too late for the last reply and too early for the
/// next turn.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_command_that_ends_with_the_turn_is_told_of() {
    let fixture = Thinking::slowly(|ask| match ask.results {
        0 => (
            Duration::ZERO,
            leaves(
                "build",
                "while [ ! -f go ]; do sleep 0.05; done; echo built",
            ),
        ),
        _ if ask.knows("built\\n") => (Duration::ZERO, says("It is built.")),
        // The command ends as this is written.
        _ => (Duration::from_secs(1), says("It is building.")),
    })
    .await;
    let run = fixture.start("Build it").await;
    let asked = |fixture: &Thinking| fixture.brain.asked(&Who::Agent).len() == 2;
    fixture.until(asked).await;
    touch(fixture.workspace.path(), "go");
    let events = ended(&fixture, &run, 1).await;
    let said = events.iter().rev().find_map(|event| match event {
        Event::Assistant { text, .. } => Some(text.as_str()),
        _ => None,
    });
    assert_eq!(said, Some("It is built."));
    assert_eq!(finishes(&events), 1, "the same turn goes on");
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn the_agent_hears_of_a_command_its_subagent_left() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[hands("h1", "Build it")]),
        (Who::Agent, _) if ask.knows("built\\n") => says("It is built."),
        (Who::Agent, _) => says("It is building."),
        (_, 0) => leaves("build", "while [ ! -f go ]; do sleep 0.1; done; echo built"),
        _ => says("It goes on."),
    })
    .await;
    let run = fixture.start("Have it built").await;
    let before = finishes(&ended(&fixture, &run, 1).await);
    touch(fixture.workspace.path(), "go");
    let events = ended(&fixture, &run, before + 1).await;
    let [.., Event::Assistant { text, .. }, Event::Finished { .. }] = &events[..] else {
        panic!("{events:#?}");
    };
    assert_eq!(text, "It is built.");
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn nobody_is_woken_for_what_the_user_stopped_or_undid() {
    let build = || leaves("build", "while [ ! -f go ]; do sleep 0.1; done");
    let fixture = Thinking::new(move |ask| match ask.results {
        0 => build(),
        _ => says("It is building."),
    })
    .await;
    let service = &fixture.service;
    let run = fixture.start("Build it").await;
    ended(&fixture, &run, 1).await;
    service.cancel_run(&run.id).await.unwrap();
    assert_eq!(finishes(&settled(&fixture, &run).await), 1);

    let run = fixture.start("Build it").await;
    let events = ended(&fixture, &run, 1).await;
    let from = events
        .iter()
        .position(|event| matches!(event, Event::User { .. }));
    let undone = service.undo(&run.id, from.unwrap() as i64 + 1);
    undone.await.unwrap();
    touch(fixture.workspace.path(), "go");
    tokio::time::sleep(Duration::from_secs(1)).await;
    let now = service.watch_runs().recv().await.unwrap();
    assert!(now.iter().all(|run| run.commands.is_empty()));
    assert_eq!(finishes(&settled(&fixture, &run).await), 1);
    assert_eq!(fixture.brain.asked(&Who::Agent).len(), 4);
}
