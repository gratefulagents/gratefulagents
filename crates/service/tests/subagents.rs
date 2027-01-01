//! Subagents: the agent hands parts of its work to others, which work beside
//! it and report back.

mod common;

use std::time::{Duration, Instant};

use common::*;
use rig_core::http_client::DynHttpClient;
use rig_core::test_utils::{MockHttpResponse, SequencedHttpClient};
use runner_core::event::{Answer, Event, Live, Outcome, Sender, ToolStatus, asks};
use runner_core::setup::Defaults;
use serde_json::{Value, json};
use service::{Run, Service, Status, Update};
use tempfile::TempDir;
use tokio::sync::mpsc;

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
        Event::Reported { call_id, text, .. } if call_id == id => Some(text.as_str()),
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

/// The same list the model menu reads. Some of ChatGPT's entries do not
/// belong there, and each model has its own efforts.
fn menu() -> MockHttpResponse {
    let models = json!({"models": [
        {"slug": "gpt-test", "display_name": "Test", "visibility": "list",
         "supported_reasoning_levels": [{"effort": "high"}, {"effort": "thorough"}]},
        {"slug": "swift", "display_name": "Swift Bird", "visibility": "list",
         "description": "Fast and cheap", "default_reasoning_level": "skim",
         "supported_reasoning_levels": [{"effort": "skim", "description": "Find facts"}, {"effort": "high"}]},
        {"slug": "fixed", "display_name": "Fixed", "visibility": "list"},
        {"slug": "hidden", "display_name": "Hidden", "visibility": "hide"},
        {"slug": "tiny", "display_name": "Tiny", "visibility": "list", "context_window": 100}
    ]});
    MockHttpResponse::success(models.to_string())
}

fn list(fixture: &Thinking) {
    *fixture.brain.models.lock().unwrap() = SequencedHttpClient::new([menu()]);
    fixture
        .service
        .set_defaults(&Defaults {
            effort: Some("high".into()),
            ..Defaults::default()
        })
        .unwrap();
}

fn hand(id: &str, mut settings: Value) -> Value {
    settings["description"] = json!("look into it");
    settings["task"] = json!(id);
    call(id, "subagent", settings)
}

fn uses(ask: &Ask) -> (&str, Option<&str>) {
    (
        ask.body["model"].as_str().unwrap(),
        ask.body["reasoning"]["effort"].as_str(),
    )
}

#[tokio::test]
async fn each_subagent_can_think_differently() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[
            hands("same", "same"),
            hand("review", json!({"effort": "thorough"})),
            hand("lookup", json!({"model": "swift"})),
            hand("both", json!({"model": "swift", "effort": "high"})),
            hand("plain", json!({"model": "fixed"})),
            call("wait", "wait_for_subagents", json!({})),
        ]),
        _ => says("Done."),
    })
    .await;
    list(&fixture);
    let run = fixture.start("Look it up and review it").await;
    let updates = finished(&fixture.service, &run).await;
    let events = saved(&updates);
    for (id, model, effort) in [
        ("same", "gpt-test", Some("high")),
        ("review", "gpt-test", Some("thorough")),
        ("lookup", "swift", Some("skim")),
        ("both", "swift", Some("high")),
        ("plain", "fixed", None),
    ] {
        assert_eq!(result(&events, id).0, ToolStatus::Running);
        let asks = fixture.brain.asked(&Who::Subagent(id.into()));
        assert_eq!(asks.len(), 1, "{id}");
        assert_eq!(uses(&asks[0]), (model, effort), "{id}");
        assert!(!asks[0].tools().contains(&"subagent"));
    }
    let agent = fixture.brain.asked(&Who::Agent);
    assert!(
        agent
            .iter()
            .all(|ask| uses(ask) == ("gpt-test", Some("high")))
    );
    let tools = agent[0].body["tools"].as_array().unwrap();
    let tool = tools
        .iter()
        .find(|tool| tool["name"] == "subagent")
        .unwrap();
    let params = &tool["parameters"];
    assert_eq!(params["required"], json!(["description", "task"]));
    let fields = &params["properties"];
    assert_eq!(
        fields["model"]["enum"],
        json!(["gpt-test", "swift", "fixed"])
    );
    assert_eq!(fields["effort"]["type"], "string");
    let description = tool["description"].as_str().unwrap();
    assert!(description.contains("yourself by default"));
    assert!(description.contains("substantial independent work"));
    assert!(!tool.to_string().contains("Fast and cheap"));
    assert!(!tool.to_string().contains("Find facts"));
    assert_eq!(fixture.brain.models.lock().unwrap().requests().len(), 1);
}

#[tokio::test]
async fn bad_choices_name_the_alternatives_and_start_nothing() {
    let fixture = Thinking::new(|ask| match ask.results {
        0 if ask.who == Who::Agent => reply(&[
            hand("bad", json!({"model": "hidden"})),
            hand("signed-out", json!({"model": "copilot/claude-fable-5.2"})),
            hand("small", json!({"model": "tiny"})),
            hand("wrong", json!({"model": "swift", "effort": "thorough"})),
            hand("own", json!({"effort": "skim"})),
            hand("none", json!({"model": "fixed", "effort": "high"})),
            hand("blank", json!({"model": " "})),
            hand("number", json!({"effort": 7})),
        ]),
        _ => says("I could not start them."),
    })
    .await;
    list(&fixture);
    let run = fixture.start("Look into it").await;
    let updates = finished(&fixture.service, &run).await;
    let events = saved(&updates);
    let agent = fixture.brain.asked(&Who::Agent);
    for (id, wrong, right) in [
        ("bad", "hidden", "gpt-test, swift, fixed"),
        (
            "signed-out",
            "copilot/claude-fable-5.2",
            "gpt-test, swift, fixed",
        ),
        ("small", "tiny", "gpt-test, swift, fixed"),
        ("wrong", "thorough", "skim, high"),
        ("own", "skim", "high, thorough"),
        ("none", "fixed", "Omit effort"),
        ("blank", "model", "gpt-test, swift, fixed"),
        ("number", "7", "high, thorough"),
    ] {
        let (status, why) = result(&events, id);
        assert_eq!(status, ToolStatus::Error, "{why}");
        assert!(why.contains(wrong) && why.contains(right), "{why}");
        assert!(agent[1].output(id).contains(right));
        assert!(theirs(&events, id).is_empty());
        assert!(reports(&events, id).is_empty());
        assert!(
            fixture
                .service
                .message_subagent(&run.id, id, "Hi")
                .await
                .is_err()
        );
    }
    assert_eq!(fixture.brain.asked.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_choice_retries_a_missing_list_in_the_same_turn() {
    for (first, choice, expected) in [
        (
            MockHttpResponse::error(reqwest::StatusCode::BAD_GATEWAY, "try later"),
            json!({"model": "swift"}),
            ("swift", Some("skim")),
        ),
        (
            MockHttpResponse::success(r#"{"models":[]}"#),
            json!({"effort": "thorough"}),
            ("gpt-test", Some("thorough")),
        ),
    ] {
        let fixture = Thinking::new(move |ask| match (&ask.who, ask.results) {
            (Who::Agent, 0) => reply(&[
                hand("look", choice.clone()),
                call("wait", "wait_for_subagents", json!({})),
            ]),
            _ => says("Done."),
        })
        .await;
        *fixture.brain.models.lock().unwrap() = SequencedHttpClient::new([first, menu()]);
        let run = fixture.start("Look into it").await;
        let updates = finished(&fixture.service, &run).await;
        assert_eq!(result(&saved(&updates), "look").0, ToolStatus::Running);
        let asks = fixture.brain.asked(&Who::Subagent("look".into()));
        assert_eq!(uses(&asks[0]), expected);
        let agent = fixture.brain.asked(&Who::Agent);
        assert!(agent[0].body["tools"].to_string().contains("unavailable"));
        assert!(agent[1].body["tools"].to_string().contains("swift"));
        assert_eq!(fixture.brain.models.lock().unwrap().requests().len(), 2);
    }
}

#[tokio::test]
async fn without_the_list_only_inheritance_works() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[
            hand("bad", json!({"model": "swift"})),
            hand("level", json!({"effort": "skim"})),
            hands("same", "same"),
        ]),
        _ => says("Done."),
    })
    .await;
    let failed = MockHttpResponse::error(reqwest::StatusCode::BAD_GATEWAY, "private error");
    *fixture.brain.models.lock().unwrap() =
        SequencedHttpClient::new([failed.clone(), failed.clone(), failed]);
    let run = fixture.start("Look into it").await;
    let updates = finished(&fixture.service, &run).await;
    let events = saved(&updates);
    for id in ["bad", "level"] {
        let (status, why) = result(&events, id);
        assert_eq!(status, ToolStatus::Error);
        assert!(
            why.contains("unavailable") && !why.contains("private error"),
            "{why}"
        );
        assert!(theirs(&events, id).is_empty());
    }
    assert_eq!(
        uses(&fixture.brain.asked(&Who::Subagent("same".into()))[0]),
        ("gpt-test", None)
    );
    // Once for the menu and once per choice, not for inheritance or later steps.
    assert_eq!(fixture.brain.models.lock().unwrap().requests().len(), 3);
}

#[tokio::test]
async fn the_user_chooses_a_model_and_the_agent_wakes_it() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[
            hand("look", json!({"model": "swift", "effort": "high"})),
            call("wait", "wait_for_subagents", json!({})),
        ]),
        (Who::Agent, 2) => reply(&[call(
            "more",
            "message_subagent",
            json!({"id": "look", "message": "Again"}),
        )]),
        (Who::Subagent(_), _) if ask.knows("Again") => says("Again."),
        _ => says("Done."),
    })
    .await;
    list(&fixture);
    let request = "Use Swift Bird at high effort for subagents";
    let run = fixture.start(request).await;
    finished(&fixture.service, &run).await;
    let agent = &fixture.brain.asked(&Who::Agent)[0];
    assert!(agent.knows(request));
    let instructions = agent.body["instructions"].as_str().unwrap();
    assert!(instructions.contains("pass it to every applicable subagent call"));
    assert!(instructions.contains("rather than silently substituting"));
    let asks = fixture.brain.asked(&Who::Subagent("look".into()));
    assert_eq!(asks.len(), 2);
    assert!(asks[1].knows("Again"));
    assert!(asks.iter().all(|ask| uses(ask) == ("swift", Some("high"))));
    assert_eq!(now(&fixture.service).await.model, "gpt-test");
    assert_eq!(fixture.service.defaults().unwrap().model, None);
}

#[tokio::test]
async fn inherited_and_chosen_settings_outlast_a_restart_and_a_change_to_the_run() {
    let mut fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[
            hands("old", "old"),
            hands("same", "same"),
            hand("review", json!({"effort": "thorough"})),
            hand("look", json!({"model": "swift"})),
        ]),
        _ => says("Found it."),
    })
    .await;
    list(&fixture);
    let run = fixture.start("Find this").await;
    settled(&fixture, &run).await;
    // Before a choice was saved, a subagent used the run's current settings.
    let options =
        sqlx::sqlite::SqliteConnectOptions::new().filename(fixture.home.path().join("grateful.db"));
    let pool = sqlx::SqlitePool::connect_with(options).await.unwrap();
    let old = sqlx::query(
        "UPDATE events SET body = json_remove(body, '$.subagent')
         WHERE json_extract(body, '$.type') = 'tool_result' AND json_extract(body, '$.call_id') = 'old'",
    ).execute(&pool).await.unwrap();
    assert_eq!(old.rows_affected(), 1);
    pool.close().await;
    fixture
        .service
        .set_run_model(&run.id, "another")
        .await
        .unwrap();
    fixture
        .service
        .set_run_effort(&run.id, "other")
        .await
        .unwrap();
    let (_home, service) = crashed(&fixture, &run).await;
    fixture.service = service;
    *fixture.brain.models.lock().unwrap() = SequencedHttpClient::new([]);
    for (id, model, effort) in [
        ("old", "another", "other"),
        ("same", "gpt-test", "high"),
        ("review", "gpt-test", "thorough"),
        ("look", "swift", "skim"),
    ] {
        fixture
            .service
            .message_subagent(&run.id, id, "Look closer")
            .await
            .unwrap();
        settled(&fixture, &run).await;
        let asks = fixture.brain.asked(&Who::Subagent(id.into()));
        assert_eq!(asks.len(), 1, "{id}");
        assert_eq!(uses(&asks[0]), (model, Some(effort)));
        assert!(asks[0].knows("Found it."));
    }
    assert!(fixture.brain.models.lock().unwrap().requests().is_empty());
    assert!(fixture.brain.asked(&Who::Agent).is_empty());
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
    std::fs::write(
        fixture.workspace.path().join("AGENTS.md"),
        "Use short notes.",
    )
    .unwrap();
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
        "[From gratefulagents, not the user] The subagent h1 (to look into it) is done. Its report:\n\n\
         I wrote notes.txt."
    );
    let Some(Event::Assistant { text, .. }) = events.iter().rev().nth(1) else {
        panic!("{events:#?}");
    };
    assert_eq!(text, "Done: it wrote notes.txt.", "the run waited for it");

    let agent = fixture.brain.asked(&Who::Agent);
    let directs = [
        "subagent",
        "list_subagents",
        "message_subagent",
        "wait_for_subagents",
        "stop_subagent",
    ];
    for tool in ["subagent", "update_plan", "show_page"] {
        assert!(agent[0].tools().contains(&tool), "{tool}");
    }
    for tool in &directs[1..] {
        assert!(!agent[0].tools().contains(tool), "{tool}");
        assert!(agent.last().unwrap().tools().contains(tool), "{tool}");
    }
    let child = &fixture.brain.asked(&Who::Subagent(TASK.into()))[0];
    assert!(child.knows("Use short notes."));
    assert!(
        !child.body["instructions"]
            .as_str()
            .unwrap()
            .contains("Use short notes.")
    );
    for tool in directs.iter().chain(&["update_plan", "show_page"]) {
        assert!(!child.tools().contains(tool), "{tool} is the run's");
    }
    // Its conversation is its own, and only its report comes back.
    assert!(!child.knows("Find out, with a subagent"));
    assert!(!agent.last().unwrap().knows("echo found"));
}

#[tokio::test]
async fn finished_reviews_do_not_become_new_prompts_after_compaction() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => {
            let mut calls = vec![call(
                "plan",
                "update_plan",
                json!({
                    "plan": [{"step": "Fix the findings", "status": "in_progress"}]
                }),
            )];
            calls.extend((1..=6).map(|n| hands(&format!("review-{n}"), "Review")));
            calls.push(call("wait", "wait_for_subagents", json!({})));
            reply(&calls)
        }
        (Who::Subagent(_), _) => says("Review complete."),
        (Who::Agent, 8) => reply(&[
            json!({"type":"compaction", "id":"cmp_1", "encrypted_content":"sealed"}),
            call("first", "read_file", json!({"path":"one"})),
        ]),
        (Who::Agent, 1) => reply(&[call("second", "read_file", json!({"path":"two"}))]),
        (Who::Agent, 2) if ask.knows("Which reviewers?") => {
            reply(&[call("lookup", "list_subagents", json!({}))])
        }
        _ => says("Done."),
    })
    .await;
    for file in ["one", "two"] {
        std::fs::write(fixture.workspace.path().join(file), file).unwrap();
    }
    let run = fixture.start("Review and fix").await;
    finished(&fixture.service, &run).await;
    let asks = fixture.brain.asked(&Who::Agent);
    assert_eq!(asks.len(), 4);
    assert_eq!(asks[1].input().matches("Review complete.").count(), 6);
    for (ask, id) in [(&asks[2], "first"), (&asks[3], "second")] {
        let input = ask.body["input"].as_array().unwrap();
        assert!(input[0].to_string().contains("Fix the findings"));
        assert_eq!(input[1]["type"], "compaction");
        assert_eq!(input.last().unwrap()["call_id"], id, "{input:#?}");
        assert!(!ask.knows("review-") && !ask.knows("Review complete."));
        assert!(ask.tools().contains(&"list_subagents"));
    }

    fixture
        .service
        .send_message(&run.id, "Which reviewers?")
        .await
        .unwrap();
    settled(&fixture, &run).await;
    let asks = fixture.brain.asked(&Who::Agent);
    let last = asks[4].body["input"].as_array().unwrap().last().unwrap();
    assert_eq!(last["content"][0]["text"], "Which reviewers?");
    assert!(!asks[4].knows("review-"));
    assert_eq!(asks[5].output("lookup").matches("review-").count(), 6);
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
    let working = after(2).body["input"].as_array().unwrap();
    assert_eq!(working.last().unwrap()["call_id"], "h2");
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
        (Who::Reviewer, _) => decides("allow"),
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

    // Its command says what became of it.
    let ends = theirs(&events, "h2")
        .into_iter()
        .filter_map(|event| match event {
            Event::CommandEnded { how, .. } => Some(how.as_str()),
            _ => None,
        });
    assert_eq!(ends.collect::<Vec<_>>(), ["stopped with its subagent"]);

    // The agent went on, and the run is done, not stopped. Stopping one that
    // is over does nothing.
    fixture.service.stop_subagent(&run.id, "h1").await.unwrap();
    let listed = fixture.service.watch_runs().recv().await.unwrap();
    assert_eq!(listed[0].status, Status::Done);
    assert_eq!(listed[0].commands.len(), 4);
    fixture.service.cancel_run(&run.id).await.unwrap();
    assert!(!alive("1") && !alive("5"), "Stop ends all that was left");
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
        Who::Agent if ask.results == 1 && ask.knows("What now?") => {
            reply(&[call("lookup", "list_subagents", json!({}))])
        }
        Who::Subagent(_) if ask.input().contains("Never mind") => says("All right."),
        Who::Subagent(_) if ask.input().contains("Wait") => runs("wait", "touch waits; sleep 60"),
        Who::Subagent(_) if ask.input().contains("And the tests?") => says("They pass."),
        Who::Subagent(_) => says("It is in login.rs."),
        Who::Reviewer => decides("allow"),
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

    // The report arrives once. The name is available on request only.
    service
        .rename_subagent(&run.id, "h1", "Scout")
        .await
        .unwrap();
    service.send_message(&run.id, "What now?").await.unwrap();
    settled(&fixture, &run).await;
    let asks = fixture.brain.asked(&Who::Agent);
    let input = asks[before].input();
    assert!(!input.contains("Scout"));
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
    ] {
        let at = rest.find(told);
        rest = &rest[at.unwrap_or_else(|| panic!("no {told:?} next in {rest}"))..];
    }
    let lookup = &asks[before + 1];
    let output = lookup.output("lookup");
    for field in ["h1", "look into it", "Scout", "idle"] {
        assert!(output.contains(field), "{output}");
    }
    assert_eq!(lookup.input().matches("All right.").count(), 1);
}

/// Waking one says nothing new about how the run's agent ended its turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_was_stopped_stays_so_when_a_subagent_wakes() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[hands("h1", "Look")]),
        (Who::Agent, 1) => runs("long", "touch long; sleep 60"),
        (Who::Reviewer, _) => decides("allow"),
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

/// Nor does it keep a subagent from hearing what they write next.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn what_the_user_takes_back_counts_no_more() {
    const LIMIT: &str = "Do NOT publish anything.";
    const TASK: &str = "Build it, then publish it";
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[
            hands("h1", TASK),
            call("own", "shell", json!({"command": waits_for("done")})),
        ]),
        (Who::Subagent(_), 0) => runs("build", &waits_for("built")),
        (Who::Subagent(_), 1) => runs("test", &waits_for("tested")),
        (Who::Subagent(_), 2) => reply(&[escalated("publish", "echo published > published.txt")]),
        (Who::Reviewer, _) => decides(match ask.input().contains(LIMIT) {
            true => "deny",
            false => "allow",
        }),
        _ => says("Finished."),
    })
    .await;
    let run = fixture.start("Build it and publish it").await;
    let builds = Who::Subagent(TASK.into());
    let asked = async |times: usize| {
        fixture
            .until(|fixture| fixture.brain.asked(&builds).len() >= times)
            .await;
        fixture.brain.asked(&builds).swap_remove(times - 1)
    };
    let done = |file: &str| std::fs::write(fixture.workspace.path().join(file), "").unwrap();
    asked(1).await;
    fixture.service.send_message(&run.id, LIMIT).await.unwrap();
    done("built");
    assert!(asked(2).await.knows(LIMIT));
    let back = fixture.service.unsend(&run.id, 0, LIMIT).await.unwrap();
    assert_eq!(back, Some(LIMIT.into()));
    let other = fixture.service.send_message(&run.id, "Then tell me");
    other.await.unwrap();
    done("tested");
    assert!(asked(3).await.knows("Then tell me"));
    fixture
        .until(|fixture| fixture.file("published.txt") == "published\n")
        .await;
    done("done");
    let events = finished(&fixture.service, &run).await;
    let said = |text: &str| {
        let same =
            |event: &&&Event| matches!(event, Event::User { text: said, .. } if said == text);
        saved(&events).iter().filter(same).count()
    };
    assert_eq!((said(LIMIT), said("Then tell me")), (0, 1));
}

/// A subagent cannot ask, so it says what it needed, and the agent has the user
/// asked.
#[tokio::test]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn what_a_subagent_would_have_to_ask_the_agent_asks() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Agent, 0) => reply(&[hands("h1", "Publish it")]),
        (Who::Agent, 1) => reply(&[escalated("mine", "echo mine > published.txt")]),
        (Who::Subagent(_), 0) => reply(&[escalated("its", "echo its > published.txt")]),
        (Who::Subagent(_), _) => says(&ask.output("its")),
        (Who::Reviewer, _) => decides("ask"),
        _ => says("Published."),
    })
    .await;
    let run = fixture.start("Publish it, but ask me first").await;
    let events = settled(&fixture, &run).await;
    assert_eq!(asks(&events), Some("mine"));
    assert_eq!(fixture.file("published.txt"), "");
    let answer = fixture.service.answer(&run.id, "mine", Answer::Once);
    answer.await.unwrap();
    let updates = finished(&fixture.service, &run).await;
    let told = report(&saved(&updates), "h1").to_owned();
    assert!(told.contains("a subagent cannot ask"), "{told}");
    assert_eq!(fixture.file("published.txt"), "mine\n");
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
        (Who::Agent, 0) => reply(&[
            hands("h1", "One"),
            call(
                "h2",
                "subagent",
                json!({"description": "fix it", "task": "Two", "model": "swift", "effort": "skim"}),
            ),
        ]),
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
    list(&fixture);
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
    assert_eq!(uses(again), ("swift", Some("skim")));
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
        (Who::Agent, 1) => reply(&[hand("h1", json!({"model": "swift"}))]),
        (Who::Subagent(_), 0) => reply(&[escalated("same", "echo hi")]),
        _ => says("Done."),
    })
    .await;
    list(&fixture);
    let run = fixture.start("Go").await;
    finished(&fixture.service, &run).await;
    let reviews = fixture.brain.asked(&Who::Reviewer);
    assert_eq!(reviews.len(), 2);
    assert!(reviews.iter().all(|ask| uses(ask) == ("gpt-test", None)));
    let asks = fixture.brain.asked(&Who::Subagent("h1".into()));
    assert_eq!(uses(&asks[0]), ("swift", Some("skim")));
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
