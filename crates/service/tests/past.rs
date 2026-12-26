//! An agent that looks back: in the other runs of its folder, and in its own
//! conversation once that was condensed.

mod common;

use common::{Ask, Thinking, Who, call, finished, hands, reply, result, saved, says, waits};
use runner_core::event::ToolStatus;
use serde_json::{Value, json};

/// The id of the first run that the search `call_id` told of.
fn first_found(ask: &Ask, call_id: &str) -> String {
    let told = ask.output(call_id);
    let run = told
        .split("\\n\\n")
        .nth(1)
        .unwrap_or_else(|| panic!("{told}"));
    run.split(' ').next().unwrap().to_owned()
}

fn search(id: &str, query: &str) -> Value {
    call(id, "search_runs", json!({"query": query}))
}

#[tokio::test]
async fn an_agent_looks_back_in_the_other_runs_of_its_folder() {
    let fixture = Thinking::new(|ask| match ask.results {
        _ if !ask.knows("How often") => says("The webhook retries three times."),
        0 => reply(&[
            search("s", "webhook retries"),
            search("undone", "seventeen"),
            search("latest", ""),
        ]),
        3 => {
            let run = first_found(ask, "s");
            reply(&[call("r", "read_run", json!({"run": run}))])
        }
        _ => says("Three times."),
    })
    .await;
    let service = &fixture.service;
    let other = tempfile::tempdir().unwrap();
    let elsewhere = service.create_run(other.path(), "gpt-test", "Set the webhook retries here");
    let elsewhere = elsewhere.await.unwrap();
    finished(service, &elsewhere).await;
    let first = fixture.start("Set the webhook retries").await;
    finished(service, &first).await;
    service
        .send_message(&first.id, "Make them seventeen")
        .await
        .unwrap();
    common::settled(&fixture, &first).await;
    assert!(fixture.brain.asked.lock().unwrap()[2].knows("seventeen"));
    service.undo(&first.id, 4).await.unwrap();

    let run = fixture.start("How often does the webhook retry?").await;
    let updates = finished(service, &run).await;
    let events = saved(&updates);
    let (status, found) = result(&events, "s");
    assert_eq!(status, ToolStatus::Ok, "{found}");
    assert!(found.contains(&format!("{} \"Set the webhook retries\" (done, ", first.id)));
    assert!(found.contains("\n#1 user: Set the webhook retries\n"));
    for none in [&elsewhere.id, &run.id, "How often"] {
        assert!(!found.contains(none), "{none}: {found}");
    }
    let (_, undone) = result(&events, "undone");
    assert!(
        undone.starts_with("None of these words come up"),
        "{undone}"
    );
    let (_, latest) = result(&events, "latest");
    assert!(latest.contains(&first.id) && !latest.contains(&elsewhere.id));
    let (status, read) = result(&events, "r");
    assert_eq!(status, ToolStatus::Ok, "{read}");
    assert!(read.contains("\n#2 agent: The webhook retries three times.\n[This is the end.]"));
    assert!(read.contains("for that run alone"), "{read}");

    // What is deleted is gone from here, too.
    service.delete_run(&first.id, true).await.unwrap();
    let run = fixture.start("How often, again?").await;
    let updates = finished(service, &run).await;
    let (_, found) = result(&saved(&updates), "s");
    assert!(!found.contains(&first.id), "{found}");
}

#[tokio::test]
async fn a_run_without_a_folder_is_in_no_project() {
    let fixture = Thinking::new(|ask| match ask.results {
        0 if ask.knows("Look around") => reply(&[search("s", "teapot")]),
        _ => says("The teapot is red."),
    })
    .await;
    let service = &fixture.service;
    let folder = fixture.start("Paint the teapot").await;
    finished(service, &folder).await;
    let plain = service.create_plain_run("gpt-test", "Is the teapot red?");
    let plain = plain.await.unwrap();
    finished(service, &plain).await;

    // It sees neither of them, nor does one in a folder see it.
    let looks = service.create_plain_run("gpt-test", "Look around");
    let updates = finished(service, &looks.await.unwrap()).await;
    let (status, found) = result(&saved(&updates), "s");
    assert_eq!(status, ToolStatus::Ok);
    assert_eq!(found, "This run is in no project, so there are no others.");
    let looks = fixture.start("Look around").await;
    let updates = finished(service, &looks).await;
    let (_, found) = result(&saved(&updates), "s");
    assert!(found.contains(&folder.id), "{found}");
    assert!(!found.contains(&plain.id), "{found}");
}

#[tokio::test]
async fn an_agent_looks_back_in_its_own_conversation_once_it_was_condensed() {
    let fixture = Thinking::new(|ask| match ask.results {
        _ if !ask.knows("Which port") => reply(&[
            json!({"type": "compaction", "id": "cmp_1", "encrypted_content": "sealed"}),
            json!({"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
                   "content": [{"type": "output_text", "text": "Noted.", "annotations": []}]}),
        ]),
        0 => reply(&[
            search("s", "staging port"),
            call("r", "read_run", json!({"from": 1})),
        ]),
        _ => says("4117."),
    })
    .await;
    let service = &fixture.service;
    let run = fixture.start("The staging port is 4117").await;
    finished(service, &run).await;
    service
        .send_message(&run.id, "Which port was it?")
        .await
        .unwrap();
    let events = common::settled(&fixture, &run).await;
    let events: Vec<_> = events.iter().collect();

    // It no longer has it, and finds it when it looks.
    let asked = fixture.brain.asked(&Who::Agent);
    assert!(!asked[1].knows("4117"));
    let (status, found) = result(&events, "s");
    assert_eq!(status, ToolStatus::Ok, "{found}");
    assert!(found.contains("\n#1 user: The staging port is 4117"));
    assert!(!found.contains("Which port"), "{found}");
    let (status, read) = result(&events, "r");
    assert_eq!(status, ToolStatus::Ok, "{read}");
    assert!(read.contains("Items 1 to 1 were condensed"), "{read}");
    assert!(read.contains("\n#1 user: The staging port is 4117\n#2 agent: Noted.\n#3 user: Which"));
}

#[tokio::test]
async fn a_subagent_looks_back_in_the_same_runs_and_in_what_it_did_itself() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Subagent(_), 0) => reply(&[search("s", "teapot")]),
        (Who::Subagent(_), 1) => reply(&[call("r", "read_run", json!({}))]),
        (Who::Subagent(_), _) => says(&ask.output("r")),
        _ if !ask.knows("Ask around") => says("The teapot is red."),
        (_, 0) => reply(&[hands("h", "Find the colour of the teapot")]),
        (_, 1) => waits("w", json!({})),
        _ => says("Red."),
    })
    .await;
    let first = fixture.start("Paint the teapot").await;
    finished(&fixture.service, &first).await;
    let run = fixture.start("Ask around").await;
    finished(&fixture.service, &run).await;
    let asked = fixture.brain.asked.lock().unwrap();
    let last = asked.iter().rfind(|ask| ask.who != Who::Agent).unwrap();
    assert!(last.output("s").contains("#2 agent: The teapot is red."));
    let own = last.output("r");
    assert!(
        own.contains("#1 user: Find the colour of the teapot"),
        "{own}"
    );
    assert!(own.contains("#2 agent called search_runs"), "{own}");
    assert!(!own.contains("Ask around"), "{own}");
}
