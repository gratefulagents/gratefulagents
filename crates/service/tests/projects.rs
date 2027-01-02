//! A project's conversation and the runs it directs, from its first message to
//! what it says of their work.

mod common;

use std::time::Duration;

use api::automation::{self, Change, Spec, Target};
use common::{Ask, Thinking, Who, call, finished, reply, result, saved, says, types};
use rig_core::test_utils::MockHttpResponse;
use runner_core::event::{Answer, Event, ToolStatus};
use runner_core::picture::{Message, Picture};
use runner_core::project::{Notes, Organize, Workspace};
use serde_json::{Value, json};
use service::{Run, Service, Status, Update};

/// One red pixel, as a PNG.
const RED: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

/// Whether the project's conversation asks, and not one of its workers.
fn leads(ask: &Ask) -> bool {
    ask.tools().contains(&"start_run")
}

fn starts(id: &str, title: &str, prompt: &str) -> MockHttpResponse {
    let task = json!({"prompt":prompt, "title":title});
    reply(&[call(id, "start_run", task)])
}

fn allows() -> MockHttpResponse {
    says(r#"{"decision":"allow","reason":"They asked for it"}"#)
}

/// What the reviewer was shown of the proposal.
fn shown(ask: &Ask) -> Value {
    let text = ask.body["input"][0]["content"][0]["text"].as_str().unwrap();
    serde_json::from_str::<Value>(text).unwrap()["action"]["arguments"].clone()
}

async fn research(app: &Service) -> String {
    let create = Organize::Create {
        name: "Research".into(),
        workspace: None,
    };
    app.organize_project(&create).await.unwrap().id.unwrap()
}

/// The run once it is as `wanted`.
async fn listed(app: &Service, wanted: impl Fn(&Run) -> bool) -> Run {
    let mut list = app.watch_runs();
    let wait = async {
        loop {
            let runs = list.recv().await.expect("the list goes on");
            if let Some(run) = runs.into_iter().find(|run| wanted(run)) {
                return run;
            }
        }
    };
    let found = tokio::time::timeout(Duration::from_secs(30), wait).await;
    found.expect("timed out")
}

async fn runs(app: &Service) -> Vec<Run> {
    app.watch_runs().recv().await.unwrap()
}

/// Every event of `run` until now, and those that come soon.
async fn events(app: &Service, run: &str) -> Vec<Event> {
    let mut updates = app.watch_run(run, 0);
    let mut events = Vec::new();
    let quiet = Duration::from_millis(300);
    while let Ok(Some(update)) = tokio::time::timeout(quiet, updates.recv()).await {
        if let Update::Saved { event, .. } = update {
            events.push(event);
        }
    }
    events
}

/// The runs that the conversation was told of, and how they ended.
fn reports(events: &[Event]) -> Vec<(&str, &str)> {
    let reports = events.iter().filter_map(|event| match event {
        Event::Reported {
            run: Some(ended), ..
        } => Some((&*ended.title, &*ended.status)),
        _ => None,
    });
    reports.collect()
}

fn last_words(events: &[Event]) -> &str {
    let mut latest = events.iter().rev();
    let words = latest.find_map(|event| match event {
        Event::Assistant { text, .. } => Some(text.as_str()),
        _ => None,
    });
    words.unwrap()
}

#[tokio::test]
async fn the_conversation_goes_on_with_what_was_asked_as_its_runs_end() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Reviewer, _) => allows(),
        (_, 0) if leads(ask) => starts("one", "Vendors", "Compare the vendors"),
        (_, 1) if leads(ask) && ask.knows("Acme is cheaper") => {
            starts("two", "Mail", "Draft a mail that says Acme is cheaper")
        }
        (_, 1) if leads(ask) => says("Comparing them."),
        (_, 2) if leads(ask) && ask.knows("Dear Acme") => says("Both are done."),
        (_, 2) if leads(ask) => says("Writing the mail."),
        _ if ask.knows("Compare the vendors") => says("Acme is cheaper."),
        _ => says("Dear Acme, we would like to talk."),
    })
    .await;
    let app = &fixture.service;
    let id = research(app).await;
    let task = "Compare the vendors, then have a mail drafted to the cheaper one";
    let lead = app.create_project_coordinator(&id, "gpt-test", task);
    let lead = lead.await.unwrap();
    assert_eq!(lead.title, "Research");
    assert_eq!(lead.folder(), None);
    let over = async { while last_words(&events(app, &lead.id).await) != "Both are done." {} };
    let over = tokio::time::timeout(Duration::from_secs(30), over).await;
    over.expect("timed out");

    // Nobody had to allow either, or to write again for the second.
    let events = events(app, &lead.id).await;
    let asked = |event: &Event| matches!(event, Event::Asked { .. });
    assert!(!events.iter().any(asked), "{events:?}");
    let users = events
        .iter()
        .filter(|event| matches!(event, Event::User { .. }));
    assert_eq!(users.count(), 1);
    assert_eq!(reports(&events), [("Vendors", "done"), ("Mail", "done")]);
    let [first, second] = &fixture.brain.asked(&Who::Reviewer)[..] else {
        panic!("each is reviewed once")
    };
    let (first, second) = (shown(first), shown(second));
    assert_eq!(first["follow_up"], false);
    assert_eq!(first["project_scope"]["destination"], Value::Null);
    assert_eq!(second["follow_up"], true);
    assert_eq!(second["already_done"][0]["arguments"]["title"], "Vendors");
    // What another agent said is no reason to allow anything.
    assert!(!second["already_done"].to_string().contains("cheaper"));

    let runs = runs(app).await;
    assert_eq!(runs.len(), 3);
    for worker in runs.iter().filter(|run| run.id != lead.id) {
        assert!(worker.plain && worker.delegated, "{worker:?}");
        assert_eq!(worker.project.as_ref(), Some(&id));
        assert!(std::path::Path::new(&worker.workspace).is_dir());
        assert_eq!(app.project(&worker.id).await.unwrap().name, "Research");
    }
}

#[tokio::test]
async fn a_report_waits_while_the_conversation_asks_the_user() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Reviewer, _) => allows(),
        (_, 0) if leads(ask) => starts("one", "Vendors", "Compare the vendors"),
        (_, 1) if leads(ask) => reply(&[call(
            "save",
            "save_project_memory",
            json!({"text":"Ask Acme first."}),
        )]),
        _ if leads(ask) => says("Noted."),
        // It is at work until the test lets it go on.
        _ => types("Acme is ", "cheaper."),
    })
    .await;
    let app = &fixture.service;
    let id = research(app).await;
    let lead = app.create_project_coordinator(&id, "gpt-test", "Compare them");
    let lead = lead.await.unwrap();
    listed(app, |run| run.id == lead.id && run.status == Status::Asking).await;
    fixture.brain.goes_on.notify_one();
    listed(app, |run| {
        run.title == "Vendors" && run.status == Status::Done
    })
    .await;
    let before = events(app, &lead.id).await;
    assert!(matches!(
        before.last(),
        Some(Event::Asked { reviewer: None, .. })
    ));
    assert_eq!(reports(&before), []);
    app.answer(&lead.id, "save", Answer::Once).await.unwrap();
    listed(app, |run| run.id == lead.id && run.status == Status::Done).await;
    let after = events(app, &lead.id).await;
    assert_eq!(reports(&after), [("Vendors", "done")]);
    assert_eq!(last_words(&after), "Noted.");
    let notes = app.project_by_id(&id).await.unwrap().notes;
    assert_eq!(notes.decisions[0].text, "Ask Acme first.");
}

#[tokio::test]
async fn a_run_the_user_stopped_or_took_over_does_not_set_the_conversation_going() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Reviewer, _) => allows(),
        (_, 0) if leads(ask) => starts("one", "Vendors", "Compare the vendors"),
        _ if leads(ask) && ask.knows("What of it") => says("You stopped it."),
        _ if leads(ask) => says("Comparing them."),
        _ if ask.knows("Only Acme") => says("Acme is cheaper."),
        _ => types("Acme is ", "cheaper."),
    })
    .await;
    let app = &fixture.service;
    let id = research(app).await;
    let lead = app.create_project_coordinator(&id, "gpt-test", "Compare them");
    let lead = lead.await.unwrap();
    listed(app, |run| run.id == lead.id && run.status == Status::Done).await;
    let worker = listed(app, |run| run.title == "Vendors").await;
    app.cancel_run(&worker.id).await.unwrap();
    listed(app, |run| {
        run.id == worker.id && run.status == Status::Stopped
    })
    .await;
    assert_eq!(reports(&events(app, &lead.id).await), []);

    // They took it over, so what comes of it is between the two of them.
    app.send_message(&worker.id, "Only Acme").await.unwrap();
    let worker = listed(app, |run| run.id == worker.id && run.status == Status::Done).await;
    assert!(!worker.delegated);
    assert_eq!(reports(&events(app, &lead.id).await), []);
    app.send_message(&lead.id, "What of it?").await.unwrap();
    let told = async { while last_words(&events(app, &lead.id).await) != "You stopped it." {} };
    let told = tokio::time::timeout(Duration::from_secs(30), told).await;
    told.expect("timed out");
    let events = events(app, &lead.id).await;
    assert_eq!(reports(&events), [("Vendors", "stopped")]);
}

#[tokio::test]
async fn an_image_goes_along_with_the_task_the_user_allowed() {
    let fixture = Thinking::new(|ask| match (&ask.who, ask.results) {
        (Who::Reviewer, _) => says(r#"{"decision":"ask","reason":"You didn’t specify which workspace should get the mockup."}"#),
        (_, 0) if leads(ask) => {
            let task = json!({"prompt":"Match the mockup", "title":"Header", "images":true});
            reply(&[call("one", "start_run", task)])
        }
        _ => says("Done."),
    })
    .await;
    let app = &fixture.service;
    let red: Picture = serde_json::from_value(json!(RED)).unwrap();
    let id = research(app).await;
    let sent = Message {
        text: "Start a run that matches this".into(),
        images: vec![red],
    };
    let lead = app.create_project_coordinator(&id, "gpt-test", sent);
    let lead = lead.await.unwrap();
    listed(app, |run| run.id == lead.id && run.status == Status::Asking).await;
    let events = events(app, &lead.id).await;
    let Some(Event::Asked {
        scope, reviewer, ..
    }) = events.last()
    else {
        panic!("{events:?}")
    };
    assert_eq!(
        reviewer.as_deref(),
        Some("You didn’t specify which workspace should get the mockup.")
    );
    assert!(
        scope.contains("With the images you last sent here"),
        "{scope}"
    );
    app.answer(&lead.id, "one", Answer::Once).await.unwrap();
    let worker = listed(app, |run| run.title == "Header").await;
    finished(app, &worker).await;
    let asked = fixture.brain.asked(&Who::Agent);
    let worker = asked.iter().find(|ask| !leads(ask)).unwrap();
    assert!(worker.knows("Match the mockup") && worker.knows("data:image/"));
}

#[tokio::test]
async fn the_notes_change_only_as_the_user_allowed_each_time() {
    let fixture = Thinking::new(|ask| {
        let use_of = |id: &str, name: &str, arguments| reply(&[call(id, name, arguments)]);
        match ask.results {
            0 => use_of("a", "save_project_memory", json!({"text":"Use npm."})),
            1 => use_of("b", "read_project_memory", json!({"number":1})),
            2 => use_of(
                "c",
                "save_project_memory",
                json!({"text":"Use pnpm.", "replaces":1}),
            ),
            3 => use_of(
                "d",
                "save_project_brief",
                json!({"text":"A shop, in Rust."}),
            ),
            4 => use_of("e", "forget_project_memory", json!({"number":1})),
            5 => use_of("f", "forget_project_memory", json!({"number":1})),
            _ => says("Done."),
        }
    })
    .await;
    let app = &fixture.service;
    let id = research(app).await;
    let lead = app.create_project_coordinator(&id, "gpt-test", "Keep the notes");
    let lead = lead.await.unwrap();
    let notes = async || app.project_by_id(&id).await.unwrap().notes;
    let mut scopes = Vec::new();
    for call in ["a", "c", "d", "e"] {
        listed(app, |run| run.asks.as_deref() == Some(call)).await;
        if let Some(Event::Asked { scope, .. }) = events(app, &lead.id).await.pop() {
            scopes.push(scope);
        }
        app.answer(&lead.id, call, Answer::Once).await.unwrap();
    }
    let all = finished(app, &lead).await;
    let all = saved(&all);
    assert_eq!(
        scopes,
        [
            "Use npm.",
            "Decision 1 now:\nUse npm.\n\nIt becomes:\nUse pnpm.",
            "A shop, in Rust.",
            "Use pnpm.",
        ]
    );
    // It goes by its own changes at once, and is not asked for one that is gone.
    let (status, read) = result(&all, "b");
    assert_eq!(status, ToolStatus::Ok, "{read}");
    assert!(read.contains("Use npm.") && read.contains(&lead.id));
    let (status, gone) = result(&all, "f");
    assert_eq!(status, ToolStatus::Error);
    assert!(gone.contains("no decision with that number"), "{gone}");
    let notes = notes().await;
    assert_eq!(
        (&*notes.brief, notes.decisions.len()),
        ("A shop, in Rust.", 0)
    );
    assert!(fixture.brain.asked(&Who::Reviewer).is_empty());
}

#[tokio::test]
async fn runs_without_a_folder_share_their_project_and_see_only_each_other() {
    let fixture = Thinking::new(|ask| match ask.results {
        0 if ask.knows("Look around") || leads(ask) => {
            reply(&[call("s", "search_runs", json!({"query":""}))])
        }
        _ => says("Done."),
    })
    .await;
    let app = &fixture.service;
    let id = research(app).await;
    let notes = Notes {
        brief: "We buy only from Acme.".into(),
        ..Notes::default()
    };
    app.save_project_by_id(&id, 0, &notes).await.unwrap();
    let attach = Organize::Attach {
        id: id.clone(),
        workspace: Workspace {
            location: fixture.workspace.path().to_str().unwrap().into(),
            branch: String::new(),
        },
    };
    app.organize_project(&attach).await.unwrap();
    assert!(
        app.create_project_run("none-such", "gpt-test", "Hi")
            .await
            .is_err()
    );
    let one = app.create_project_run(&id, "gpt-test", "Note the prices");
    let one = one.await.unwrap();
    assert!(one.plain);
    finished(app, &one).await;
    let near = fixture.start("Work on the pages").await;
    finished(app, &near).await;
    let outside = app.create_plain_run("gpt-test", "Something else");
    let outside = outside.await.unwrap();
    finished(app, &outside).await;
    let lead = app.create_project_coordinator(&id, "gpt-test", "What is there?");
    let lead = lead.await.unwrap();
    let all = finished(app, &lead).await;
    let (_, found) = result(&saved(&all), "s");
    let line = found.lines().find(|line| line.contains(&one.id)).unwrap();
    assert!(line.contains("in an empty folder"), "{found}");
    assert!(found.contains(&near.id) && !found.contains(&outside.id));

    let look = app.create_project_run(&id, "gpt-test", "Look around");
    let look = look.await.unwrap();
    let all = finished(app, &look).await;
    let (status, found) = result(&saved(&all), "s");
    assert_eq!(status, ToolStatus::Ok, "{found}");
    assert!(found.contains(&one.id), "{found}");
    for hidden in [&near, &outside, &lead] {
        assert!(!found.contains(&hidden.id), "{found}");
    }
    let asked = fixture.brain.asked(&Who::Agent);
    let looks = asked.iter().find(|ask| ask.knows("Look around")).unwrap();
    assert!(looks.knows("We buy only from Acme."));
    assert!(looks.tools().contains(&"save_project_memory") && !leads(looks));
    let told = looks.body["instructions"].to_string();
    assert!(told.contains("part of a project of the user's"), "{told}");
}

#[tokio::test]
async fn a_project_is_kept_out_of_the_way_or_goes_with_its_conversation() {
    let fixture = Thinking::new(|_| says("Done.")).await;
    let app = &fixture.service;
    let id = research(app).await;
    let of_it = app.create_project_run(&id, "gpt-test", "Note the prices");
    let of_it = of_it.await.unwrap();
    finished(app, &of_it).await;
    let lead = app.create_project_coordinator(&id, "gpt-test", "What is there?");
    let lead = lead.await.unwrap();
    finished(app, &lead).await;
    for archived in [true, false] {
        let archive = Organize::Archive {
            id: id.clone(),
            archived,
        };
        let project = app.organize_project(&archive).await.unwrap();
        assert_eq!(project.archived, archived);
        assert_eq!(app.projects().await.unwrap()[0].archived, archived);
        assert_eq!(project.coordinator.as_ref(), Some(&lead.id));
    }
    let rename = |name: &str| Organize::Rename {
        id: id.clone(),
        name: name.into(),
    };
    app.organize_project(&rename("Buying")).await.unwrap();
    listed(app, |run| run.id == lead.id && run.title == "Buying").await;
    app.rename_run(&lead.id, "Mine").await.unwrap();
    app.organize_project(&rename("Purchases")).await.unwrap();
    listed(app, |run| run.id == lead.id && run.title == "Mine").await;

    let delete = Organize::Delete { id: id.clone() };
    let error = app.organize_project(&delete).await.unwrap_err();
    assert!(error.to_string().contains("has runs"), "{error}");
    assert_eq!(runs(app).await.len(), 2);
    app.delete_run(&of_it.id, true).await.unwrap();
    app.organize_project(&delete).await.unwrap();
    assert!(app.projects().await.unwrap().is_empty());
    assert!(runs(app).await.is_empty());
    assert!(!std::path::Path::new(&lead.workspace).exists());
    assert!(app.project_by_id(&id).await.is_err());
    assert!(app.organize_project(&delete).await.is_err());
}

#[tokio::test]
async fn a_project_goes_while_its_conversation_works_or_asks() {
    let fixture = Thinking::new(|ask| match ask.knows("Note this") {
        true => reply(&[call(
            "save",
            "save_project_memory",
            json!({"text":"Ask Acme first."}),
        )]),
        // It is at work for as long as the test wants.
        false => types("There is ", "nothing."),
    })
    .await;
    let app = &fixture.service;
    for (prompt, status) in [
        ("What is there?", Status::Running),
        ("Note this", Status::Asking),
    ] {
        let id = research(app).await;
        let lead = app.create_project_coordinator(&id, "gpt-test", prompt);
        let lead = lead.await.unwrap();
        fixture
            .until(|fixture| {
                fixture
                    .brain
                    .asked(&Who::Agent)
                    .iter()
                    .any(|ask| ask.knows(prompt))
            })
            .await;
        listed(app, |run| run.id == lead.id && run.status == status).await;
        app.organize_project(&Organize::Delete { id })
            .await
            .unwrap();
        assert!(app.projects().await.unwrap().is_empty());
        assert!(runs(app).await.is_empty());
        assert!(!std::path::Path::new(&lead.workspace).exists());
    }
}

#[tokio::test]
async fn an_automation_writes_to_the_conversation_of_its_project() {
    let fixture = Thinking::new(|ask| match ask.results {
        0 if ask.knows("Keep this in mind") => reply(&[call(
            "save",
            "save_project_memory",
            json!({"text":"Ask Acme first."}),
        )]),
        _ => says("Nothing new."),
    })
    .await;
    let app = &fixture.service;
    let id = research(app).await;
    let create = |project: &str| {
        Change::create(Spec {
            name: "Morning check".into(),
            prompt: "What needs me today?".into(),
            model: "gpt-test".into(),
            effort: None,
            target: Target::Project {
                project: project.into(),
            },
            cron: "0 9 * * *".into(),
            timezone: "UTC".into(),
        })
    };
    let unknown = uuid::Uuid::now_v7().to_string();
    assert!(app.change_automation(create(&unknown)).await.is_err());
    app.change_automation(create(&id)).await.unwrap();
    let automation = async || app.automations().await.unwrap().remove(0);
    let said = async |lead: &Run| {
        listed(app, |run| run.id == lead.id && run.status == Status::Done).await;
        let all = events(app, &lead.id).await.into_iter();
        let texts = all.filter_map(|event| match event {
            Event::User { text, .. } => Some(text),
            _ => None,
        });
        texts.collect::<Vec<_>>()
    };
    let words = "Scheduled by the automation “Morning check”:\n\nWhat needs me today?";

    // The first message starts the conversation, and is sent just once.
    let once = automation().await.run_now();
    app.change_automation(once.clone()).await.unwrap();
    let lead = listed(app, |run| run.coordinator).await;
    assert_eq!((&*lead.title, lead.folder()), ("Research", None));
    assert_eq!(said(&lead).await, [words]);
    app.change_automation(once).await.unwrap();
    assert_eq!(said(&lead).await, [words]);

    // Later ones go to it too, and the user's own also while it rests.
    let archive = Organize::Archive {
        id: id.clone(),
        archived: true,
    };
    app.organize_project(&archive).await.unwrap();
    let again = automation().await.run_now();
    app.change_automation(again).await.unwrap();
    assert_eq!(said(&lead).await, [words, words]);
    let recent = automation().await.recent;
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].run, lead.id);
    assert!(recent[0].manual);

    // It waits for no answer that the user owes the conversation.
    app.send_message(&lead.id, "Keep this in mind")
        .await
        .unwrap();
    listed(app, |run| run.asks.is_some()).await;
    let busy = app.change_automation(automation().await.run_now()).await;
    let busy = busy.unwrap_err();
    assert_eq!(busy.downcast_ref(), Some(&automation::busy()));
    app.answer(&lead.id, "save", Answer::Once).await.unwrap();
    assert_eq!(said(&lead).await.len(), 3);

    app.organize_project(&Organize::Delete { id })
        .await
        .unwrap();
    assert!(app.automations().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_run_without_a_folder_schedules_others_in_its_project() {
    let fixture = Thinking::new(|ask| match ask.results {
        0 if ask.knows("every morning") => reply(&[call(
            "a",
            "change_setup",
            json!({
                "change":"create_automation", "name":"Prices", "prompt":"Compare them again.",
                "cron":"0 9 * * *", "timezone":"UTC"
            }),
        )]),
        _ => says("Done."),
    })
    .await;
    let app = &fixture.service;
    let id = research(app).await;
    let run = app.create_project_run(&id, "gpt-test", "Compare prices every morning");
    let run = run.await.unwrap();
    listed(app, |run| run.asks.is_some()).await;
    let Some(Event::Asked { scope, .. }) = events(app, &run.id).await.pop() else {
        panic!("it asks")
    };
    assert!(scope.contains("No folder, in this project"), "{scope}");
    app.answer(&run.id, "a", Answer::Once).await.unwrap();
    finished(app, &run).await;
    let automation = app.automations().await.unwrap().remove(0);
    let project = id.clone();
    assert_eq!(automation.spec.target, Target::InProject { project });

    app.change_automation(automation.run_now()).await.unwrap();
    let next = listed(app, |run| {
        run.title == "Prices" && run.status == Status::Done
    })
    .await;
    assert_eq!((next.project.as_ref(), next.folder()), (Some(&id), None));
    assert!(!next.coordinator);
    for run in [run, next] {
        app.delete_run(&run.id, false).await.unwrap();
    }
    let delete = Organize::Delete { id };
    app.organize_project(&delete).await.unwrap();
    assert!(app.automations().await.unwrap().is_empty());
}

#[tokio::test]
async fn the_conversation_schedules_only_messages_to_itself() {
    let fixture = Thinking::new(|ask| {
        let change = |id: &str, arguments| reply(&[call(id, "change_setup", arguments)]);
        let schedule = |target: &str| {
            json!({
                "change":"create_automation", "name":"Morning check", "target":target,
                "prompt":"What needs me today?", "cron":"0 9 * * *", "timezone":"UTC"
            })
        };
        match ask.results {
            0 => change("a", json!({"change":"remember", "text":"Use tabs."})),
            1 => change("b", schedule("empty")),
            2 => change("c", schedule("current")),
            _ => says("Done."),
        }
    })
    .await;
    let app = &fixture.service;
    let id = research(app).await;
    let lead = app.create_project_coordinator(&id, "gpt-test", "Check every morning");
    let lead = lead.await.unwrap();
    listed(app, |run| run.asks.as_deref() == Some("c")).await;
    let Some(Event::Asked { scope, reason, .. }) = events(app, &lead.id).await.pop() else {
        panic!("it asks")
    };
    assert!(scope.contains("This project’s conversation"), "{scope}");
    assert!(reason.contains("as your message"), "{reason}");
    assert!(app.automations().await.unwrap().is_empty());
    app.answer(&lead.id, "c", Answer::Once).await.unwrap();
    let all = finished(app, &lead).await;
    let all = saved(&all);
    for call in ["a", "b"] {
        let (status, refused) = result(&all, call);
        assert_eq!(status, ToolStatus::Error);
        let why = "can only schedule a message to itself";
        assert!(refused.contains(why), "{refused}");
    }
    assert_eq!(result(&all, "c").0, ToolStatus::Ok);
    assert!(!app.instructions_file().exists());
    let [automation] = &app.automations().await.unwrap()[..] else {
        panic!("just the one it asked for")
    };
    assert_eq!(automation.spec.target, Target::Project { project: id });
    assert_eq!(automation.spec.model, "gpt-test");
    assert_eq!(automation.recent, []);
}
