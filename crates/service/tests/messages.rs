//! What reaches the agent as it works or rests: the user's messages, and the
//! end of commands that were left running.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::*;
use rig_core::test_utils::MockHttpResponse;
use runner_core::commands::{ended_in, session_of};
use runner_core::event::{Event, Outcome, ToolStatus};
use runner_core::picture::{Message, Picture};
use runner_core::rules;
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

/// A PNG of one red pixel.
const RED: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn the_agent_never_reads_what_the_user_took_back() {
    let fixture = Thinking::new(|ask| match ask.results {
        0 => runs("build", &format!("touch began; {}", waits_for("go"))),
        _ => says("Built."),
    })
    .await;
    let service = &fixture.service;
    let run = fixture.start("Build it").await;
    fixture.until(|fixture| there(fixture, "began")).await;
    let red: Picture = serde_json::from_value(json!(RED)).unwrap();
    let wrong = Message {
        text: "Then delte it".into(),
        images: vec![red.clone()],
    };
    service.send_message(&run.id, wrong.clone()).await.unwrap();
    service.send_message(&run.id, "And test it").await.unwrap();
    let mut updates = service.watch_run(&run.id, 0);
    let mut waits = async |messages: &[&str]| {
        let same = |update| matches!(update, service::Update::Waiting(now) if now == messages);
        let wait = async { while !same(updates.recv().await.unwrap()) {} };
        tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .unwrap_or_else(|_| panic!("{messages:?} never waited"));
    };
    waits(&["Then delte it [1 image]", "And test it"]).await;
    let back = service.unsend(&run.id, 0, "Then delte it [1 image]").await;
    assert_eq!(back.unwrap(), Some(wrong));
    waits(&["And test it"]).await;
    let kept = service.image(&run.id, &red.image.id).await.unwrap();
    assert_eq!(kept, None);
    // Put right, it waits like any other.
    let right = service.send_message(&run.id, "Then deploy it");
    right.await.unwrap();

    touch(fixture.workspace.path(), "go");
    let events = ended(&fixture, &run, 1).await;
    let said = events.iter().filter_map(|event| match event {
        Event::User { text, .. } => Some(text.as_str()),
        _ => None,
    });
    let said: Vec<&str> = said.collect();
    assert_eq!(said, ["Build it", "And test it", "Then deploy it"]);
    let last = fixture.brain.asked(&Who::Agent).pop().unwrap();
    assert!(last.knows("Then deploy it") && !last.knows("delte"));
    // What it has read stays.
    let late = service.unsend(&run.id, 0, "And test it").await;
    assert_eq!(late.unwrap(), None);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_mere_wait_ends_once_the_user_writes() {
    let fixture = Thinking::new(|ask| match ask.results {
        0 => leaves("deploy", "while [ ! -f go ]; do sleep 0.1; done; echo up"),
        1 => waits_on("wait", ask, "deploy"),
        2 if ask.knows("How is it going?") => {
            reply(&[call("look", "shell", json!({"command": "echo fine"}))])
        }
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
    // Otherwise the agent may report the end before it even asks to wait again.
    fixture
        .until(|f| f.brain.asked(&Who::Agent).len() == 4)
        .await;
    touch(fixture.workspace.path(), "go");
    let events = ended(&fixture, &run, 1).await;
    let events = Vec::from_iter(&events);
    let (status, told) = result(&events, "wait");
    assert_eq!(status, ToolStatus::Running, "the command goes on");
    assert!(told.contains("as the user wrote to you"), "{told}");
    let (status, told) = result(&events, "again");
    assert_eq!(status, ToolStatus::Ok, "{told}");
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
        text.starts_with("[From gratefulagents, not the user]") && text.contains("\nbroken\n"),
        "{text}"
    );
    assert_eq!(said, "The build broke.");
    assert_eq!(finishes(&events), 2, "it is told once");
    let last = fixture.brain.asked(&Who::Agent).pop().unwrap();
    assert!(!last.knows("no longer running"), "{}", last.input());
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_monitor_wakes_a_finished_run_before_it_exits() {
    let command = "echo diagnostic >&2; printf part; touch ready; \
        while [ ! -f go ]; do sleep 0.05; done; printf 'ial\\nsecond\\ntail'; \
        while [ ! -f end ]; do sleep 0.05; done; exit 3";
    let fixture = Thinking::new(move |ask| match ask.results {
        0 => {
            assert!(ask.tools().contains(&"monitor"));
            reply(&[call("watch", "monitor", json!({"command": command}))])
        }
        _ if ask.knows("is over: exit status: 3") => says("It ended."),
        _ if ask.knows("partial\\nsecond") => says("Two new lines."),
        _ => says("Watching."),
    })
    .await;
    let run = fixture.start("Watch the output").await;
    let events = ended(&fixture, &run, 1).await;
    let (status, output) = result(&Vec::from_iter(&events), "watch");
    assert_eq!(status, ToolStatus::Running);
    let id = session_of(output).unwrap();
    fixture.until(|f| there(f, "ready")).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(fixture.brain.asked(&Who::Agent).len(), 2, "no line yet");

    touch(fixture.workspace.path(), "go");
    let events = ended(&fixture, &run, 2).await;
    let [
        ..,
        Event::CommandOutput {
            session, output, ..
        },
        Event::Assistant { text, .. },
        Event::Finished { .. },
    ] = &events[..]
    else {
        panic!("{events:#?}");
    };
    assert_eq!(*session, id);
    assert_eq!(output, "partial\nsecond");
    assert_eq!(text, "Two new lines.");
    assert_eq!(
        fixture.service.watch_runs().recv().await.unwrap()[0]
            .commands
            .len(),
        1
    );

    touch(fixture.workspace.path(), "end");
    let events = ended(&fixture, &run, 3).await;
    let [
        ..,
        Event::CommandEnded { text, how, .. },
        Event::Assistant { .. },
        Event::Finished { .. },
    ] = &events[..]
    else {
        panic!("{events:#?}");
    };
    assert_eq!(how, "exit status: 3");
    assert!(text.contains("\ntail\n[stderr]\ndiagnostic\n"), "{text}");
    assert!(!text.contains("partial"));
    let asked = fixture.brain.asked(&Who::Agent);
    assert_eq!(asked.len(), 4);
    assert_eq!(asked[3].input().matches("partial\\nsecond").count(), 1);
    assert!(asked[3].knows("Untrusted command output"));
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_monitor_is_delivered_during_a_turn_after_open_calls() {
    let fixture = Thinking::new(|ask| match ask.results {
        0 => reply(&[
            call("watch", "monitor", json!({"command":"echo alert; touch ready; exec sleep 60"})),
            call("work", "shell", json!({"command":"while [ ! -f ready ]; do sleep 0.05; done; sleep 1; echo checked"})),
        ]),
        _ => says("I saw it."),
    }).await;
    let run = fixture.start("Watch as you work").await;
    let events = ended(&fixture, &run, 1).await;
    let [
        ..,
        Event::ToolResult { call_id, .. },
        Event::CommandOutput {
            session, output, ..
        },
        Event::Assistant { .. },
        Event::Finished { .. },
    ] = &events[..]
    else {
        panic!("{events:#?}");
    };
    assert_eq!(call_id, "work");
    assert_eq!(output, "alert");
    let input = fixture.brain.asked(&Who::Agent)[1].input();
    assert!(input.rfind("checked").unwrap() < input.find("Untrusted command output").unwrap());
    fixture
        .service
        .stop_command(&run.id, *session)
        .await
        .unwrap();
    let events = settled(&fixture, &run).await;
    assert_eq!(ends(&events), [(*session, "stopped by the user")]);
    assert_eq!(fixture.brain.asked(&Who::Agent).len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_monitor_interrupts_a_passive_wait_without_stopping_the_other_command() {
    let fixture = Thinking::new(|ask| match ask.results {
        0 => leaves("test", "exec sleep 60"),
        1 => reply(&[call(
            "watch",
            "monitor",
            json!({"command": "while [ ! -f go ]; do sleep 0.05; done; echo alert; exec sleep 60"}),
        )]),
        2 => waits_on("wait", ask, "test"),
        _ => says("I saw it."),
    })
    .await;
    let run = fixture.start("Watch while testing").await;
    fixture
        .until(|f| f.brain.asked(&Who::Agent).len() == 3)
        .await;
    touch(fixture.workspace.path(), "go");
    let events = ended(&fixture, &run, 1).await;
    let (status, text) = result(&Vec::from_iter(&events), "wait");
    assert_eq!(status, ToolStatus::Running);
    assert!(text.contains("monitor has news"), "{text}");
    assert_eq!(
        fixture.service.watch_runs().recv().await.unwrap()[0]
            .commands
            .len(),
        2
    );
    fixture.service.cancel_run(&run.id).await.unwrap();
}

/// Also where the command runs with no sandbox at all, as the user always lets
/// it. They are not asked about each thing typed into it.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn typing_into_a_command_with_no_sandbox_is_the_reviewers_to_allow() {
    const COMMAND: &str = "make explore";
    let types = |id: &str, ask: &Ask, chars: &str| {
        let session = session_of(&ask.output("start")).unwrap();
        // Wait for make to exit, not just the terminal echo. ended() bounds the test.
        let arguments = json!({"session_id": session, "chars": chars, "yield_time_ms": 60_000});
        reply(&[call(id, "write_stdin", arguments)])
    };
    let fixture = Thinking::new(move |ask| match (&ask.who, ask.results) {
        (Who::Reviewer, _) => {
            let decision = match ask.knows("evil") {
                true => "deny",
                false => "allow",
            };
            says(&json!({"decision": decision, "reason": "So it is."}).to_string())
        }
        (_, 0) => {
            let arguments = json!({"command": COMMAND, "tty": true, "yield_time_ms": 1000});
            reply(&[call("start", "shell", arguments)])
        }
        (_, 1) => types("bad", ask, "evil\n"),
        (_, 2) => types("good", ask, "click\n"),
        _ => says("It works."),
    })
    .await;
    let project = fixture.workspace.path();
    let makefile = "explore:\n\t@read -r word; echo got $$word\n";
    std::fs::write(project.join("Makefile"), makefile).unwrap();
    let always = rules::offer(COMMAND, true).unwrap();
    fixture.service.add_rules(project, always).unwrap();

    let run = fixture.start("Try it").await;
    let events = ended(&fixture, &run, 1).await;
    let asked = |event: &Event| matches!(event, Event::Asked { .. });
    assert!(!events.iter().any(asked), "{events:#?}");
    let events = Vec::from_iter(&events);
    let (status, told) = result(&events, "bad");
    assert_eq!(status, ToolStatus::Error);
    assert!(told.contains("did not allow"), "{told}");
    let (status, told) = result(&events, "good");
    assert_eq!(status, ToolStatus::Ok, "{told}");
    assert!(told.contains("got click"), "{told}");
    let reviews = fixture.brain.asked(&Who::Reviewer);
    assert_eq!(reviews.len(), 2, "each on its own, and not the command");
    assert!(reviews.iter().all(|ask| ask.knows(COMMAND)));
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

/// How each command that ended by itself or by the user did, by its session,
/// as the conversation of `events` says.
fn ends(events: &[Event]) -> Vec<(u32, &str)> {
    let ends = events.iter().filter_map(|event| match event {
        Event::CommandEnded { text, .. } => Some(ended_in(text).unwrap()),
        _ => None,
    });
    ends.collect()
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn stop_in_a_turn_leaves_what_the_agent_left_running() {
    let fixture = Thinking::new(|ask| match ask.results {
        0 => leaves("server", "echo up; exec sleep 300"),
        1 => reply(&[call(
            "tests",
            "shell",
            json!({"command": "read -r word && touch began && exec sleep 300",
                   "tty": true, "yield_time_ms": 500}),
        )]),
        2 => {
            let session = session_of(&ask.output("tests")).unwrap();
            let args = json!({"session_id": session, "chars": "go\n", "yield_time_ms": 60_000});
            reply(&[call("wait", "write_stdin", args)])
        }
        _ => says("I see."),
    })
    .await;
    let service = &fixture.service;
    let run = fixture.start("Start both").await;
    // The terminal received the input, so we know write_stdin is in progress.
    fixture.until(|f| there(f, "began")).await;
    service.cancel_run(&run.id).await.unwrap();
    let events = ended(&fixture, &run, 1).await;
    let (status, told) = result(&Vec::from_iter(&events), "wait");
    assert_eq!(status, ToolStatus::Running, "{told}");
    assert!(
        told.contains("The user stopped you while you waited"),
        "{told}"
    );
    assert!(ends(&events).is_empty(), "nothing ended");
    assert!(matches!(
        events.last(),
        Some(Event::Finished {
            outcome: Outcome::Stopped
        })
    ));
    let now = async || service.watch_runs().recv().await.unwrap().remove(0);
    assert_eq!(now().await.commands.len(), 2);

    // Once it rests, Stop is for them, and the conversation says so once.
    service.cancel_run(&run.id).await.unwrap();
    assert!(now().await.commands.is_empty());
    let session = |id: &str| session_of(result(&Vec::from_iter(&events), id).1).unwrap();
    let stopped = "stopped by the user";
    let events = settled(&fixture, &run).await;
    assert_eq!(
        ends(&events),
        [(session("server"), stopped), (session("tests"), stopped)]
    );
    service.send_message(&run.id, "And now?").await.unwrap();
    let events = ended(&fixture, &run, 2).await;
    assert_eq!(ends(&events).len(), 2);
    let last = fixture.brain.asked(&Who::Agent).pop().unwrap();
    assert!(!last.knows("no longer running"));
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn the_user_stops_one_command_and_the_rest_goes_on() {
    let fixture = Thinking::new(|ask| match ask.results {
        0 => leaves("server", "echo up; exec sleep 300"),
        1 => leaves("tests", "exec sleep 300"),
        2 if ask.knows("Wait for the tests") => waits_on("wait", ask, "tests"),
        3 => reply(&[call("look", "shell", json!({"command": "touch looked"}))]),
        _ => says("Both run."),
    })
    .await;
    let service = &fixture.service;
    let run = fixture.start("Start both").await;
    let events = ended(&fixture, &run, 1).await;
    let session = |id: &str| session_of(result(&Vec::from_iter(&events), id).1).unwrap();
    let (server, tests) = (session("server"), session("tests"));
    let now = async || service.watch_runs().recv().await.unwrap().remove(0);
    assert_eq!(now().await.commands.len(), 2);
    let printed = service.printed(&run.id, "server").await.unwrap();
    assert_eq!(printed.as_deref(), Some("up"));
    assert_eq!(service.printed(&run.id, "none").await.unwrap(), None);
    assert_eq!(service.printed("../x", "server").await.unwrap(), None);

    // Between turns: the conversation says so, and the agent does not go on.
    service.stop_command(&run.id, server).await.unwrap();
    service.stop_command(&run.id, server).await.unwrap();
    let left = now().await;
    assert_eq!((left.status, left.commands.len()), (Status::Done, 1));
    let events = settled(&fixture, &run).await;
    let stopped = "stopped by the user";
    assert_eq!(ends(&events), [(server, stopped)]);
    assert_eq!(fixture.brain.asked(&Who::Agent).len(), 3);

    // While the agent waits for it: it hears that, and goes on.
    let sent = service.send_message(&run.id, "Wait for the tests");
    sent.await.unwrap();
    let waits = |fixture: &Thinking| fixture.brain.asked(&Who::Agent).len() == 4;
    fixture.until(waits).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    service.stop_command(&run.id, tests).await.unwrap();
    let events = ended(&fixture, &run, 2).await;
    let (status, told) = result(&Vec::from_iter(&events), "wait");
    assert_eq!(status, ToolStatus::Interrupted);
    assert!(told.contains(stopped), "{told}");
    assert!(there(&fixture, "looked"));
    assert_eq!(ends(&events).len(), 1, "what it waited for said it");
    assert!(now().await.commands.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn the_agent_hears_of_a_command_stopped_while_it_does_something_else() {
    let fixture = Thinking::new(|ask| match ask.results {
        0 => leaves("server", "exec sleep 300"),
        1 => reply(&[call(
            "other",
            "shell",
            json!({"command": "touch began; while [ ! -f go ]; do sleep 0.1; done",
                   "yield_time_ms": 60_000}),
        )]),
        _ => says("I see you stopped it."),
    })
    .await;
    let service = &fixture.service;
    let run = fixture.start("Start it").await;
    fixture.until(|fixture| there(fixture, "began")).await;
    let mut updates = service.watch_run(&run.id, 0);
    let server = loop {
        if let Some(service::Update::Saved {
            event: Event::ToolResult { output, .. },
            ..
        }) = updates.recv().await
        {
            break session_of(&output).unwrap();
        }
    };
    service.stop_command(&run.id, server).await.unwrap();
    std::fs::write(fixture.workspace.path().join("go"), "").unwrap();
    let events = ended(&fixture, &run, 1).await;
    assert_eq!(ends(&events), [(server, "stopped by the user")]);
    let asked = fixture.brain.asked(&Who::Agent);
    assert_eq!(asked.len(), 3);
    assert!(asked[2].knows("The user stopped a command"));
    // Its last word is what it said, not that end.
    assert!(matches!(
        events.last(),
        Some(Event::Finished {
            outcome: Outcome::Done
        })
    ));
}
