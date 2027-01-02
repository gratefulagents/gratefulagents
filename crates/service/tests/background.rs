//! Runs that work in the background process, apart from the app: they go on
//! while no app is open, and only this user's programs outside the sandbox
//! may reach them.

#![cfg(unix)]

mod script;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use api::automation::{Action, Change, Spec, Target};
use rig_core::http_client::DynHttpClient;
use rig_core::test_utils::{MockHttpResponse, SequencedHttpClient};
use runner_core::computer::Target as Screen;
use runner_core::event::{Event, Outcome, ToolStatus};
use runner_core::project::{Notes, Project};
use runner_core::sandbox::Sandbox;
use script::Script;
use serde_json::{Value, json};
use service::phones::Door;
use service::{ComputerUse, DesktopRequest, Run, Service, Status, Update, WindowTurn};
use tempfile::TempDir;
use tokio::process::Command;
use tokio::task::JoinHandle;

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

fn runs(id: &str, command: &str) -> MockHttpResponse {
    let arguments = json!({"command": command}).to_string();
    reply(&[
        json!({"type": "function_call", "id": format!("fc_{id}"), "call_id": id,
                   "name": "shell", "arguments": arguments, "status": "completed"}),
    ])
}

fn window_step(id: &str, args: Value) -> MockHttpResponse {
    let tool = match id {
        "pick" => "share_window",
        "desktop" => "share_desktop",
        "launch" => "open_app",
        _ => "computer",
    };
    reply(&[
        json!({"type":"function_call","id":format!("fc_{id}"),"call_id":id,"name":tool,
        "arguments":args.to_string(),"status":"completed"}),
    ])
}

// A test window, without asking macOS for permission or using a real screen.
const PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

fn calculator() -> Screen {
    Screen::Window("Calculator".into())
}

fn desktop() -> Screen {
    Screen::Desktop {
        displays: 2.try_into().unwrap(),
    }
}

fn automatic() -> ComputerUse {
    ComputerUse {
        desktop: true,
        automatic: true,
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn automatic_desktop_reviews_each_action_before_contacting_the_mac() {
    let allow = || says(r#"{"decision":"allow","reason":"Routine navigation."}"#);
    let fixture = Fixture::new(
        [
            window_step("launch", json!({"app":"Notes"})),
            allow(),
            window_step("desktop", json!({"purpose":"Use Notes","control":true})),
            allow(),
            window_step("open", json!({"action":"open","app":"Notes","frame":1})),
            allow(),
            window_step("key", json!({"action":"press","key":"cmd+f","frame":2})),
            allow(),
            window_step("key", json!({"action":"press","key":"return","frame":3})),
            says(r#"{"decision":"deny","reason":"Not requested."}"#),
            window_step(
                "type",
                json!({"action":"type","text":"private draft","frame":3}),
            ),
            says(r#"{"decision":"allow","reason":"Type private draft"}"#),
            says("Done."),
            says("Just text."),
        ],
        Duration::from_millis(300),
    );
    let app = fixture.app().await;
    app.offer_windows();
    let mut list = app.watch_runs();
    list.recv().await.unwrap();
    let old = r#"{"enabled":true,"control":true,"desktop":true}"#;
    std::fs::write(fixture.home.path().join("computer-use.json"), old).unwrap();
    assert!(!app.computer_use().automatic);
    let start =
        || app.start_desktop_turn(None, None, "gpt-test".into(), "Find a note in Notes".into());
    assert!(start().await.is_err());
    app.set_computer_use(automatic()).unwrap();
    let (id, session) = start().await.unwrap();
    let mut session = session.unwrap();
    let run = list
        .recv()
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id == id)
        .unwrap();
    let steps = Mutex::new(Vec::new());
    tokio::time::timeout(Duration::from_secs(20), async {
        assert!(matches!(session.request().await.unwrap(), Some(DesktopRequest::Open { app }) if app == "Notes"));
        assert_eq!(fixture.model.requests().len(), 2);
        session.respond(Ok(None)).await.unwrap();
        assert!(matches!(session.request().await.unwrap(), Some(DesktopRequest::Share { control: true })));
        assert_eq!(fixture.model.requests().len(), 4);
        session.respond(Ok(Some(2.try_into().unwrap()))).await.unwrap();
        session.serve(|args| {
            steps.lock().unwrap().push(args);
            async { Ok(serde_json::from_value(json!(PIXEL))?) }
        }).await.unwrap();
    }).await.unwrap();
    let seen = until(&app, &run, finished).await;
    let events = saved(&seen);
    assert!(!events.iter().any(|e| matches!(e, Event::Asked { .. })));
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Event::Answered { .. }))
            .count(),
        6
    );
    let history = serde_json::to_string(&events).unwrap();
    assert!(!history.contains(PIXEL) && !history.contains("private draft"));
    let steps = steps.into_inner().unwrap();
    assert_eq!(
        steps.iter().map(|s| &s["action"]).collect::<Vec<_>>(),
        ["view", "open", "press", "type"]
    );
    assert_eq!(steps[3]["text"], "private draft");
    assert_eq!(steps[3]["reviewed"], true);
    let (same, session) = app
        .start_desktop_turn(Some(id.clone()), None, "gpt-test".into(), "Hello".into())
        .await
        .unwrap();
    assert_eq!(id, same);
    assert!(session.unwrap().request().await.unwrap().is_none());
    let requests = fixture.model.requests();
    let sent = |n: usize| String::from_utf8_lossy(&requests[n].body);
    let first: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let tools = first["tools"].as_array().unwrap();
    assert!(!tools.iter().any(|t| t["name"] == "share_window"));
    assert!(tools.iter().any(|t| t["name"] == "share_desktop"));
    assert!((0..4).all(|i| !sent(i).contains(PIXEL)));
    assert!(
        sent(11).contains(PIXEL)
            && sent(11).contains("private draft")
            && sent(11).contains("user_messages")
    );
    assert!(!sent(12).contains("private draft"));
    assert!(!sent(13).contains(PIXEL));
    drop(list);
    drop(app);
    fixture.ended().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn automatic_desktop_respects_guide_only_refusal_and_manual_fallback() {
    let share = |control| window_step("desktop", json!({"purpose":"Read Notes","control":control}));
    let fixture = Fixture::new(
        [
            window_step("launch", json!({"app":"Notes"})),
            share(true),
            share(false),
            says(r#"{"decision":"deny","reason":"Not requested."}"#),
            says("No access."),
            share(false),
            says(r#"{"decision":"ask","reason":"Which display?"}"#),
            says("No thanks."),
            share(false),
            says("Not shared."),
        ],
        Duration::from_millis(300),
    );
    let app = fixture.app().await;
    app.offer_windows();
    let mut list = app.watch_runs();
    list.recv().await.unwrap();
    app.set_computer_use(ComputerUse {
        control: false,
        ..automatic()
    })
    .unwrap();
    let start =
        |run| app.start_desktop_turn(run, None, "gpt-test".into(), "What can you see?".into());
    let (id, session) = start(None).await.unwrap();
    let run = list
        .recv()
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id == id)
        .unwrap();
    assert!(session.unwrap().request().await.unwrap().is_none());
    let seen = until(&app, &run, finished).await;
    assert_eq!(
        saved(&seen)
            .iter()
            .filter(|e| matches!(
                e,
                Event::ToolResult {
                    status: ToolStatus::Error,
                    ..
                }
            ))
            .count(),
        3
    );
    assert_eq!(fixture.model.requests().len(), 5);
    let (_, session) = start(Some(id.clone())).await.unwrap();
    assert!(session.unwrap().request().await.unwrap().is_none());
    let first = listed(&app, &run, |r| r.status == Status::Asking).await;
    assert_eq!(first.asks.as_deref(), Some("desktop"));
    let updates = until(&app, &run, |update| {
        matches!(
            update,
            Update::Saved {
                event: Event::Asked { .. },
                ..
            }
        )
    })
    .await;
    assert!(
        matches!(saved(&updates).last(), Some(Event::Asked { reviewer: Some(why), .. }) if why == "Which display?")
    );
    assert_eq!(fixture.model.requests().len(), 7);
    app.answer(&id, "desktop", runner_core::event::Answer::No)
        .await
        .unwrap();
    listed(&app, &run, |r| r.status == Status::Done).await;
    // A regular (including remote) submission cannot use the Mac's opt-in.
    app.send_message(&id, "Another look").await.unwrap();
    listed(&app, &run, |r| r.status == Status::Asking).await;
    assert_eq!(fixture.model.requests().len(), 9);
    app.answer(&id, "desktop", runner_core::event::Answer::No)
        .await
        .unwrap();
    listed(&app, &run, |r| r.status == Status::Done).await;
    drop(list);
    drop(app);
    fixture.ended().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn revoking_automatic_access_during_startup_prevents_the_first_view() {
    let fixture = Fixture::new(
        [
            window_step("desktop", json!({"purpose":"Read Notes","control":false})),
            says(r#"{"decision":"allow","reason":"Requested."}"#),
            says("Sharing was turned off."),
        ],
        Duration::from_millis(300),
    );
    let app = fixture.app().await;
    app.offer_windows();
    let mut list = app.watch_runs();
    list.recv().await.unwrap();
    app.set_computer_use(automatic()).unwrap();
    let (_, session) = app
        .start_desktop_turn(None, None, "gpt-test".into(), "Read Notes".into())
        .await
        .unwrap();
    let mut session = session.unwrap();
    assert!(matches!(
        session.request().await.unwrap(),
        Some(DesktopRequest::Share { control: false })
    ));
    app.set_computer_use(ComputerUse {
        automatic: false,
        ..automatic()
    })
    .unwrap();
    session
        .respond(Ok(Some(1.try_into().unwrap())))
        .await
        .unwrap();
    session
        .serve(|_| async { panic!("access was revoked") })
        .await
        .unwrap();
    drop(list);
    drop(app);
    fixture.ended().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_message_revokes_an_unanswered_desktop_request() {
    let fixture = Fixture::new(
        [
            window_step("desktop", json!({"purpose":"Read Notes","control":false})),
            says(r#"{"decision":"allow","reason":"Requested."}"#),
            says("No access."),
        ],
        Duration::from_millis(300),
    );
    let app = fixture.app().await;
    app.offer_windows();
    let mut list = app.watch_runs();
    list.recv().await.unwrap();
    app.set_computer_use(automatic()).unwrap();
    let (id, session) = app
        .start_desktop_turn(None, None, "gpt-test".into(), "Read Notes".into())
        .await
        .unwrap();
    let mut session = session.unwrap();
    assert!(matches!(
        session.request().await.unwrap(),
        Some(DesktopRequest::Share { .. })
    ));
    app.send_message(&id, "Never mind").await.unwrap();
    // Don't reply. The background process must drop the offer on its own,
    // without waiting for a timeout or carrying it into the next message.
    let closed = tokio::time::timeout(Duration::from_secs(5), session.request())
        .await
        .unwrap();
    assert!(closed.unwrap().is_none());
    drop(list);
    drop(app);
    fixture.ended().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_window_sent_with_a_message_lasts_for_only_that_turn() {
    let fixture = Fixture::new(
        [
            window_step("point", json!({"action":"point","frame":1,"x":0,"y":0})),
            says("There."),
            says("No window now."),
            says("Another look."),
        ],
        Duration::from_millis(300),
    );
    let app = fixture.app().await;
    let turn = |run, control| WindowTurn {
        run,
        folder: None,
        model: "gpt-test".into(),
        message: "Where is it?".into(),
        target: calculator(),
        control,
        frame: serde_json::from_value(json!(PIXEL)).unwrap(),
    };
    assert!(app.start_window(turn(None, false)).await.is_err());
    app.offer_windows();
    let mut list = app.watch_runs();
    list.recv().await.unwrap();
    let guide = ComputerUse {
        enabled: true,
        control: false,
        desktop: false,
        automatic: false,
    };
    app.set_computer_use(guide).unwrap();
    assert_eq!(fixture.app().await.computer_use(), guide);
    assert!(app.start_window(turn(None, true)).await.is_err());
    let mut screen = turn(None, false);
    screen.target = desktop();
    assert!(app.start_window(screen).await.is_err());
    let (id, session) = app.start_window(turn(None, false)).await.unwrap();
    let run = list
        .recv()
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id == id)
        .unwrap();
    assert!(run.plain);
    session
        .serve(|args| async move {
            assert_eq!(args["action"], "point");
            Ok(serde_json::from_value(json!(PIXEL))?)
        })
        .await
        .unwrap();
    let seen = until(&app, &run, finished).await;
    assert!(saved(&seen).iter().all(|e| e.images().is_empty()));
    assert!(
        !serde_json::to_string(&saved(&seen))
            .unwrap()
            .contains(PIXEL)
    );
    let off = ComputerUse {
        enabled: false,
        ..guide
    };
    app.set_computer_use(off).unwrap();
    assert!(
        app.start_window(turn(Some(id.clone()), false))
            .await
            .is_err()
    );
    app.send_message(&id, "Is it still there?").await.unwrap();
    listed(&app, &run, |r| r.status == Status::Done).await;
    app.set_computer_use(ComputerUse {
        desktop: true,
        ..guide
    })
    .unwrap();
    let mut wrong = turn(Some(id.clone()), false);
    wrong.model = "different-model".into();
    assert!(app.start_window(wrong).await.is_err());
    let mut screen = turn(Some(id.clone()), false);
    screen.target = desktop();
    let (same, session) = app.start_window(screen).await.unwrap();
    assert_eq!(id, same);
    session
        .serve(|_| async { panic!("no steps requested") })
        .await
        .unwrap();
    let requests = fixture.model.requests();
    assert_eq!(requests.len(), 4);
    let asked = |n: usize| String::from_utf8_lossy(&requests[n].body);
    assert!(asked(0).contains(PIXEL) && asked(0).contains("Guide only"));
    assert!(asked(1).contains(PIXEL));
    assert!(!asked(2).contains(PIXEL) && !asked(2).contains("share_window"));
    assert!(asked(3).contains(PIXEL) && asked(3).contains("Desktop, display 1 of 2"));
    assert!(!asked(0).contains("Desktop, display"));
    std::fs::write(fixture.home.path().join("computer-use.json"), "bad data").unwrap();
    assert!(!app.computer_use().enabled);
    drop(list);
    drop(app);
    fixture.ended().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn desktop_approval_covers_app_changes_and_display_views_for_one_turn() {
    let fixture = Fixture::new(
        [
            window_step(
                "desktop",
                json!({"purpose":"Compare two apps","control":true}),
            ),
            window_step("next", json!({"action":"view","display":2})),
            window_step(
                "open",
                json!({"action":"open","app":"Calculator","frame":2}),
            ),
            window_step("click", json!({"action":"click","x":0,"y":0,"frame":3})),
            says(r#"{"decision":"allow","reason":"Routine navigation."}"#),
            says("Checked both apps."),
            says("No longer shared."),
        ],
        Duration::from_millis(300),
    );
    let app = fixture.app().await;
    let old = r#"{"enabled":true,"control":true}"#;
    std::fs::write(fixture.home.path().join("computer-use.json"), old).unwrap();
    assert!(
        !app.computer_use().desktop,
        "an upgrade must not broaden access"
    );
    let enabled = ComputerUse {
        desktop: true,
        ..app.computer_use()
    };
    app.set_computer_use(enabled).unwrap();
    app.offer_windows();
    let mut list = app.watch_runs();
    list.recv().await.unwrap();
    let run = app
        .create_plain_run("gpt-test", "Compare both apps")
        .await
        .unwrap();
    let asks = |id| {
        move |update: &Update| {
            matches!(update, Update::Saved {
        event: Event::Asked { call_id, .. }, ..
    } if call_id == id)
        }
    };
    let asked = until(&app, &run, asks("desktop")).await;
    let Some(Update::Saved {
        seq,
        event: Event::Asked { reason, .. },
        ..
    }) = asked.last()
    else {
        panic!()
    };
    assert!(reason.contains("all displays") && reason.contains("ChatGPT"));
    let seq = *seq;
    let call =
        runner_core::event::unanswered(&saved(&asked).into_iter().cloned().collect::<Vec<_>>())
            .pop()
            .unwrap();
    let yes = runner_core::event::Answer::Once;
    assert!(app.answer(&run.id, "desktop", yes).await.is_err());
    assert!(
        app.answer_window_request(&run.id, seq, &call, yes)
            .await
            .is_err()
    );
    assert!(
        app.share_window(&run.id, seq, calculator(), true, |_| async {
            panic!("wrong scope")
        })
        .await
        .is_err()
    );
    app.set_computer_use(ComputerUse::default()).unwrap();
    assert!(
        app.share_window(&run.id, seq, desktop(), true, |_| async {
            panic!("desktop revoked")
        })
        .await
        .is_err()
    );
    app.set_computer_use(enabled).unwrap();
    let steps = Mutex::new(Vec::new());
    let share = app.share_window(&run.id, seq, desktop(), true, |step| {
        steps.lock().unwrap().push(step);
        async { Ok(serde_json::from_value(json!(PIXEL))?) }
    });
    let approve = async {
        let asked = until(&app, &run, asks("open")).await;
        let Some(Update::Saved {
            seq,
            event: Event::Asked { scope, .. },
            ..
        }) = asked.last()
        else {
            panic!()
        };
        assert_eq!(scope, "Calculator");
        let call =
            runner_core::event::unanswered(&saved(&asked).into_iter().cloned().collect::<Vec<_>>())
                .pop()
                .unwrap();
        assert_eq!(steps.lock().unwrap().len(), 2, "open waits for approval");
        app.answer_window_request(&run.id, *seq, &call, yes)
            .await
            .unwrap();
        until(&app, &run, finished).await
    };
    let (result, seen) = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(share, approve)
    })
    .await
    .unwrap();
    result.unwrap();
    let steps = steps.into_inner().unwrap();
    assert_eq!(
        steps.iter().map(|s| &s["action"]).collect::<Vec<_>>(),
        ["view", "view", "open", "click"]
    );
    assert_eq!(steps[1]["display"], 2);
    assert_eq!(steps[2]["app"], "Calculator");
    assert!(
        !serde_json::to_string(&saved(&seen))
            .unwrap()
            .contains(PIXEL)
    );
    app.send_message(&run.id, "Still sharing?").await.unwrap();
    listed(&app, &run, |r| r.status == Status::Done).await;
    let requests = fixture.model.requests();
    let sent = |n: usize| String::from_utf8_lossy(&requests[n].body);
    assert!(sent(0).contains("share_desktop") && !sent(0).contains(PIXEL));
    assert!(sent(1).contains("Desktop, display 1 of 2"));
    assert!(sent(2).contains("Desktop, display 2 of 2"));
    assert!(sent(4).contains(PIXEL) && sent(4).contains("user_messages"));
    assert!(!sent(6).contains(PIXEL));
    drop(list);
    drop(app);
    fixture.ended().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn shared_window_steps_are_reviewed_but_pixels_and_typing_are_not_saved() {
    let allow = || says(r#"{"decision":"allow","reason":"Routine navigation."}"#);
    let fixture = Fixture::new(
        [
            window_step("pick", json!({"purpose":"Use Calculator","control":true})),
            window_step("click", json!({"action":"click","x":0,"y":0,"frame":1})),
            allow(),
            window_step(
                "type",
                json!({"action":"type","text":"private draft","frame":2}),
            ),
            allow(),
            window_step("key", json!({"action":"press","key":"return","frame":3})),
            says("I checked the result."),
            says("No longer shared."),
        ],
        Duration::from_millis(300),
    );
    let app = fixture.app().await;
    app.offer_windows();
    let mut list = app.watch_runs();
    list.recv().await.unwrap();
    let run = app
        .create_plain_run("gpt-test", "Use Calculator")
        .await
        .unwrap();
    let asks = |u: &Update| {
        matches!(
            u,
            Update::Saved {
                event: Event::Asked { .. },
                ..
            }
        )
    };
    let seen = until(&app, &run, asks).await;
    let Some(Update::Saved {
        seq,
        event:
            Event::Asked {
                reason,
                reviewer: None,
                ..
            },
        ..
    }) = seen.last()
    else {
        panic!()
    };
    assert!(reason.contains("ChatGPT"));
    let seq = *seq;
    assert!(
        app.answer(&run.id, "pick", runner_core::event::Answer::Once)
            .await
            .is_err()
    );
    let wrong = app.share_window(&run.id, seq - 1, calculator(), true, |_| async {
        panic!("stale question")
    });
    assert!(wrong.await.is_err());
    for (enabled, control) in [(false, false), (true, true)] {
        app.set_computer_use(ComputerUse {
            enabled,
            control: false,
            desktop: false,
            automatic: false,
        })
        .unwrap();
        let blocked = app.share_window(&run.id, seq, calculator(), control, |_| async {
            panic!("a pending request cannot bypass a new limit")
        });
        assert!(blocked.await.is_err());
    }
    app.set_computer_use(ComputerUse {
        desktop: true,
        ..Default::default()
    })
    .unwrap();
    let broader = app.share_window(&run.id, seq, desktop(), true, |_| async {
        panic!("a window request is not desktop consent")
    });
    assert!(broader.await.is_err());
    let posted = Arc::new(Mutex::new(Vec::new()));
    let sharing = {
        let (app, run, posted) = (app.clone(), run.clone(), posted.clone());
        tokio::spawn(async move {
            app.share_window(&run.id, seq, calculator(), true, |args| {
                posted.lock().unwrap().push(args);
                async { Ok(serde_json::from_value(json!(PIXEL))?) }
            })
            .await
        })
    };
    let question = until(
        &app,
        &run,
        |u| matches!(u,Update::Saved {event:Event::Asked {call_id,..},..} if call_id=="key"),
    )
    .await;
    let Some(Update::Saved { seq, .. }) = question.last() else {
        panic!()
    };
    let call =
        runner_core::event::unanswered(&saved(&question).into_iter().cloned().collect::<Vec<_>>())
            .pop()
            .unwrap();
    assert!(
        app.answer(&run.id, &call.id, runner_core::event::Answer::Once)
            .await
            .is_err()
    );
    assert!(
        app.answer_window_request(&run.id, *seq - 1, &call, runner_core::event::Answer::No)
            .await
            .is_err()
    );
    app.answer_window_request(&run.id, *seq, &call, runner_core::event::Answer::Once)
        .await
        .unwrap();
    let seen = until(&app, &run, finished).await;
    tokio::time::timeout(Duration::from_secs(5), sharing)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let steps = posted.lock().unwrap().clone();
    assert_eq!(
        steps.iter().map(|v| &v["action"]).collect::<Vec<_>>(),
        ["view", "click", "type", "press"]
    );
    assert_eq!(steps[2]["text"], "private draft");
    assert!(steps[2].get("reviewed").is_none());
    let events = saved(&seen);
    assert!(events.iter().all(|e| e.images().is_empty()));
    let history = serde_json::to_string(&events).unwrap();
    assert!(!history.contains(PIXEL) && !history.contains("private draft"));
    let requests = fixture.model.requests();
    let asked = |n: usize| String::from_utf8_lossy(&requests[n].body);
    assert!(asked(0).contains("share_window") && !asked(0).contains(PIXEL));
    assert!(asked(1).contains(PIXEL) && asked(1).contains("computer"));
    let during: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert!(
        during["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| { matches!(t["name"].as_str(), Some("computer" | "update_plan")) })
    );
    assert!(asked(2).contains(PIXEL) && asked(2).contains("user_messages"));
    assert!(asked(6).contains(PIXEL));
    app.send_message(&run.id, "Still there?").await.unwrap();
    listed(&app, &run, |r| r.status == Status::Done).await;
    let next = fixture.model.requests();
    assert_eq!(next.len(), 8);
    assert!(!String::from_utf8_lossy(&next[7].body).contains(PIXEL));
    drop(list);
    drop(app);
    fixture.ended().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guide_cannot_escalate_and_closing_the_picker_connection_stops_the_run() {
    let fixture = Fixture::new(
        [
            window_step(
                "pick",
                json!({"purpose":"Explain Calculator","control":false}),
            ),
            window_step("click", json!({"action":"click","frame":1,"x":0,"y":0})),
            runs("unexpected", "echo not-a-window-tool"),
            window_step("point", json!({"action":"point","frame":1,"x":0,"y":0})),
        ],
        Duration::from_millis(300),
    );
    let app = fixture.app().await;
    app.offer_windows();
    let mut list = app.watch_runs();
    list.recv().await.unwrap();
    let run = app
        .create_plain_run("gpt-test", "Show me where to click")
        .await
        .unwrap();
    let seen = until(&app, &run, |u| {
        matches!(
            u,
            Update::Saved {
                event: Event::Asked { .. },
                ..
            }
        )
    })
    .await;
    let Some(Update::Saved { seq, .. }) = seen.last() else {
        panic!()
    };
    let wrong = app.share_window(&run.id, *seq, calculator(), true, |_| async {
        panic!("control not offered")
    });
    assert!(wrong.await.is_err());
    let pointed = tokio::sync::Notify::new();
    let pointed_ref = &pointed;
    let share = app.share_window(&run.id, *seq, calculator(), false, |step| async move {
        if step["action"] == "point" {
            pointed_ref.notify_one();
            std::future::pending().await
        } else {
            assert_eq!(step["action"], "view");
            Ok(serde_json::from_value(json!(PIXEL))?)
        }
    });
    tokio::select! {
        () = pointed.notified() => {},
        result = share => panic!("Unexpected end: {result:?}"),
        () = tokio::time::sleep(Duration::from_secs(10)) => panic!("No guidance"),
    }
    let done = until(&app, &run, finished).await;
    assert!(saved(&done).iter().any(|e| matches!(e,
        Event::ToolResult {call_id, status:ToolStatus::Error, output, ..}
        if call_id == "unexpected" && output.contains("while sharing")
    )));
    assert!(matches!(
        saved(&done).last(),
        Some(Event::Finished {
            outcome: Outcome::Stopped
        })
    ));
    drop(list);
    drop(app);
    fixture.ended().await;
}

/// A data folder with a sign-in, and the background process for it, which
/// apps start as often as they need.
struct Fixture {
    home: TempDir,
    workspace: TempDir,
    model: Script,
    /// Each background process started, in order.
    started: Arc<Mutex<Vec<JoinHandle<anyhow::Result<()>>>>>,
    linger: Duration,
}

impl Fixture {
    fn new(replies: impl IntoIterator<Item = MockHttpResponse>, linger: Duration) -> Self {
        let home = tempfile::tempdir().unwrap();
        let record = json!({"access_token": TOKEN, "refresh_token": "r", "id_token": null,
                            "expires_at": 4102444800_i64, "account_id": "acct_1"});
        std::fs::write(home.path().join("chatgpt.json"), record.to_string()).unwrap();
        Self {
            home,
            workspace: tempfile::tempdir().unwrap(),
            model: Script::new(replies, &[]),
            started: Arc::default(),
            linger,
        }
    }

    fn socket(&self) -> PathBuf {
        self.home.path().join("background.sock")
    }

    /// An app, which starts a background process in this one if it has to.
    async fn app(&self) -> Service {
        let (home, http) = (self.home.path().to_owned(), self.model.clone());
        let (started, linger) = (self.started.clone(), self.linger);
        let start = move || {
            let (home, http) = (home.clone(), DynHttpClient::new(http.clone()));
            let door = Door::default();
            let serving = async move {
                let handed = service::serve(&home, http, linger, |_, _| None, door).await?;
                assert!(!handed, "no newer build is in place");
                Ok(())
            };
            started.lock().unwrap().push(tokio::spawn(serving));
            Ok(())
        };
        // Its own model is never asked.
        let http = DynHttpClient::new(SequencedHttpClient::default());
        Service::attach(self.home.path(), http, start)
            .await
            .unwrap()
    }

    fn starts(&self) -> usize {
        self.started.lock().unwrap().len()
    }

    /// Wait until the background process started last has ended.
    async fn ended(&self) {
        let last = self.started.lock().unwrap().pop().expect("one started");
        let ended = tokio::time::timeout(Duration::from_secs(10), last).await;
        ended.expect("it ended").unwrap().unwrap();
    }

    /// None if the sandbox blocked the connection. An empty reply if the host refused it.
    async fn ask_as(&self, mut client: Command, request: &Value) -> Option<String> {
        let socket = self.socket().canonicalize().unwrap();
        // The host can close the socket before the first write. nc's exit status
        // doesn't tell us whether it was the connect or the write that failed.
        let send = r#"
import socket, sys
s = socket.socket(socket.AF_UNIX)
s.settimeout(10)
try:
    s.connect(sys.argv[1])
except PermissionError:
    sys.exit(0)
print("connected")
try:
    s.sendall((sys.argv[2] + "\n").encode())
    print(s.makefile().readline(), end="")
except (BrokenPipeError, ConnectionResetError):
    pass
"#;
        let output = client
            .args(["-c", send])
            .arg(socket)
            .arg(request.to_string())
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8(output.stdout).unwrap();
        text.strip_prefix("connected\n")
            .map(|s| s.trim().to_owned())
    }
}

/// Every update until `done` accepts one, that one included.
async fn until(app: &Service, run: &Run, done: impl Fn(&Update) -> bool) -> Vec<Update> {
    let mut updates = app.watch_run(&run.id, 0);
    let mut seen = Vec::new();
    let wait = async {
        while let Some(update) = updates.recv().await {
            let last = done(&update);
            seen.push(update);
            if last {
                return;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), wait)
        .await
        .expect("timed out");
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
    let saved = updates.iter().filter_map(|update| match update {
        Update::Saved { event, .. } => Some(event),
        _ => None,
    });
    saved.collect()
}

async fn listed(app: &Service, run: &Run, wanted: impl Fn(&Run) -> bool) -> Run {
    let mut list = app.watch_runs();
    let wait = async {
        loop {
            let runs = list.recv().await.expect("the list goes on");
            if let Some(run) = runs.into_iter().find(|other| other.id == run.id)
                && wanted(&run)
            {
                return run;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), wait)
        .await
        .expect("timed out")
}

#[tokio::test(flavor = "multi_thread")]
async fn the_project_conversation_and_notes_survive_a_background_restart() -> anyhow::Result<()> {
    let remember = reply(&[json!({
        "type":"function_call", "id":"fc_save", "call_id":"save", "name":"save_project_memory",
        "arguments":json!({"text":"Use a local cache."}).to_string(), "status":"completed"
    })]);
    let fixture = Fixture::new(
        [
            says("Ready."),
            remember,
            says("Saved."),
            says("Still here."),
            says("New conversation."),
        ],
        Duration::from_millis(400),
    );
    let app = fixture.app().await;
    let folder = fixture.workspace.path();
    let run = app
        .create_run(folder, "gpt-test", "Project conversation")
        .await?;
    until(&app, &run, finished).await;
    assert_eq!(app.project(&run.id).await?, Project::default());
    let mut notes = Notes {
        brief: "Share the offline guide.".into(),
        pins: vec!["../elsewhere".into()],
        ..Notes::default()
    };
    assert!(app.save_project(&run.id, 0, &notes).await.is_err());
    notes.pins = vec!["docs/guide.md".into()];
    let (first, second) = tokio::join!(
        app.save_project(&run.id, 0, &notes),
        app.save_project(&run.id, 0, &notes)
    );
    assert_ne!(first.is_ok(), second.is_ok());
    let (first, second) = tokio::join!(
        app.create_coordinator(folder, "gpt-test", "Save a decision"),
        app.create_coordinator(folder, "gpt-test", "Save a decision"),
    );
    assert_ne!(first.is_ok(), second.is_ok());
    let lead = first.or(second)?;
    let name = folder.file_name().unwrap().to_str().unwrap();
    assert_eq!(lead.title, name);
    assert!(lead.coordinator);
    assert_eq!(lead.folder(), None);
    assert!(lead.worktree.is_none());
    listed(&app, &lead, |r| r.status == Status::Asking).await;
    let before = app.project(&run.id).await?;
    assert!(before.id.is_some());
    assert_eq!(before.version, 1);
    assert_eq!(before.notes, notes);
    assert_eq!(before.coordinator.as_ref(), Some(&lead.id));
    app.rename_run(&lead.id, "Overview").await?;
    assert!(
        listed(&app, &lead, |r| r.title == "Overview")
            .await
            .coordinator
    );
    assert!(app.changes(&lead.id).await.is_err());
    drop(app);
    fixture.ended().await;

    let app = fixture.app().await;
    assert_eq!(app.project(&lead.id).await?, before);
    app.answer(&lead.id, "save", runner_core::event::Answer::Once)
        .await?;
    until(&app, &lead, finished).await;
    let saved = app.project(&run.id).await?;
    assert_eq!(saved.id, before.id);
    assert_eq!(saved.version, 2);
    let at = saved.notes.decisions[0].at.unwrap();
    notes.remember("Use a local cache.", None, &lead.id, at)?;
    assert_eq!(saved.notes, notes);
    assert!(
        app.save_project(&lead.id, before.version, &before.notes)
            .await
            .is_err()
    );
    assert!(
        app.leaving(&lead.id)
            .await
            .unwrap_err()
            .to_string()
            .contains("project conversation")
    );
    app.send_message(&lead.id, "What did we decide?").await?;
    listed(&app, &lead, |r| r.status == Status::Done).await;
    let requests = fixture.model.requests();
    let request: Value = serde_json::from_slice(&requests.last().unwrap().body)?;
    assert!(request["input"].to_string().contains(&notes.brief));
    assert!(
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "start_run")
    );
    assert_eq!(app.watch_runs().recv().await.unwrap().len(), 2);
    app.delete_run(&lead.id, false).await?;
    assert!(app.project(&lead.id).await.is_err());
    assert_eq!(
        app.project(&run.id).await?,
        Project {
            coordinator: None,
            ..saved
        }
    );
    let next = app
        .create_coordinator(folder, "gpt-test", "Start over")
        .await?;
    until(&app, &next, finished).await;
    assert_ne!(next.id, lead.id);
    let reopened = app.project(&run.id).await?;
    assert_eq!(reopened.id, before.id);
    assert_eq!(reopened.coordinator, Some(next.id));
    drop(app);
    fixture.ended().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_automation_keeps_the_background_process_and_runs_once_after_a_restart() {
    let fixture = Fixture::new(
        [says("All clear."), says("Still clear.")],
        Duration::from_millis(450),
    );
    let app = fixture.app().await;
    let spec = Spec {
        name: "Morning checks".into(),
        prompt: "What changed?".into(),
        model: "gpt-test".into(),
        effort: None,
        target: Target::Folder {
            folder: fixture.workspace.path().to_str().unwrap().into(),
        },
        cron: "0 9 * * 1-5".into(),
        timezone: "America/Vancouver".into(),
    };
    app.change_automation(Change::create(spec)).await.unwrap();
    let first = app.automations().await.unwrap().pop().unwrap();
    assert!(first.next_at.is_some() && first.recent.is_empty());
    drop(app);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let app = fixture.app().await;
    assert_eq!(fixture.starts(), 1, "an active schedule keeps it alive");
    app.change_automation(first.change(Action::Pause))
        .await
        .unwrap();
    assert!(
        app.change_automation(first.change(Action::Resume))
            .await
            .is_err()
    );
    drop(app);
    fixture.ended().await;

    // Stand in for a long sleep. No real clock or calendar boundary to wait for.
    let options =
        sqlx::sqlite::SqliteConnectOptions::new().filename(fixture.home.path().join("grateful.db"));
    let db = sqlx::SqlitePool::connect_with(options).await.unwrap();
    sqlx::query("UPDATE automations SET next_at=1")
        .execute(&db)
        .await
        .unwrap();
    let app = fixture.app().await;
    let mut list = app.watch_runs();
    let run = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(run) = list.recv().await.unwrap().pop() {
                break run;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(run.title, first.spec.name);
    let events = until(&app, &run, finished).await;
    assert!(matches!(saved(&events)[0], Event::User { text, .. } if text == "What changed?"));
    let saved = app.automations().await.unwrap().pop().unwrap();
    assert_eq!(saved.recent.len(), 1);
    assert!(!saved.recent[0].manual);
    assert!(saved.next_at.unwrap() > run.updated_at);
    app.change_automation(saved.change(Action::Pause))
        .await
        .unwrap();
    let paused = app.automations().await.unwrap().pop().unwrap();
    let manual = paused.run_now();
    let (first, retry) = tokio::join!(
        app.change_automation(manual.clone()),
        app.change_automation(manual.clone()),
    );
    first.unwrap();
    retry.unwrap();
    app.change_automation(manual).await.unwrap();
    let paused = app.automations().await.unwrap().pop().unwrap();
    assert!(paused.next_at.is_none());
    assert_eq!(paused.recent.len(), 2);
    assert!(paused.recent[0].manual);
    app.change_automation(paused.change(Action::Delete))
        .await
        .unwrap();
    assert!(app.automations().await.unwrap().is_empty());
    drop(list);
    drop(app);
    fixture.ended().await;
    assert_eq!(fixture.model.requests().len(), 2);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM runs WHERE automation_id IS NULL")
            .fetch_one(&db)
            .await
            .unwrap(),
        2
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_run_goes_on_while_no_app_is_open() {
    let fixture = Fixture::new(
        [
            runs("c1", "sleep 1; echo built"),
            says("It is built."),
            says("Still here."),
        ],
        Duration::from_millis(500),
    );
    let app = fixture.app().await;
    assert_eq!(fixture.starts(), 1);
    let mode = std::fs::metadata(fixture.socket()).unwrap().permissions();
    assert_eq!(mode.mode() & 0o777, 0o600, "for this user alone");
    let run = app.create_run(fixture.workspace.path(), "gpt-test", "Build it");
    let run = run.await.unwrap();
    listed(&app, &run, |run| run.status == Status::Running).await;
    // The app quits while the command works.
    app.shutdown().await;
    drop(app);

    let app = fixture.app().await;
    assert_eq!(fixture.starts(), 1, "the same one goes on");
    let updates = until(&app, &run, finished).await;
    let events = saved(&updates);
    let [
        Event::User { .. },
        Event::Assistant { .. },
        Event::ToolResult {
            status: ToolStatus::Ok,
            output,
            ..
        },
        Event::Assistant { .. },
        Event::Finished {
            outcome: Outcome::Done,
        },
    ] = events[..]
    else {
        panic!("{events:#?}");
    };
    assert!(output.contains("built"), "{output}");

    // Once no app is open and nothing works, it ends by itself.
    drop(app);
    fixture.ended().await;
    assert!(!fixture.socket().exists());

    // The next app starts another, which the run goes on in.
    let app = fixture.app().await;
    assert_eq!(fixture.starts(), 1);
    app.send_message(&run.id, "Still there?").await.unwrap();
    let updates = until(
        &app,
        &run,
        |update| matches!(update, Update::Saved { event: Event::Assistant { text, .. }, .. } if text == "Still here."),
    );
    updates.await;
    listed(&app, &run, |run| run.status == Status::Done).await;
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_subagent_in_the_background_is_stopped_alone() {
    let task = json!({"description": "wait", "task": "Wait."}).to_string();
    let hands = json!({"type": "function_call", "id": "fc_h1", "call_id": "h1",
                       "name": "subagent", "arguments": task, "status": "completed"});
    let waits = json!({"type": "function_call", "id": "fc_w1", "call_id": "w1",
                       "name": "wait_for_subagents", "arguments": "{}", "status": "completed"});
    let replies = [
        reply(&[hands, waits]),
        runs("c1", "sleep 60"),
        says("Went on without it."),
    ];
    let fixture = Fixture::new(replies, Duration::from_secs(60));
    let app = fixture.app().await;
    let run = app.create_run(fixture.workspace.path(), "gpt-test", "Wait");
    let run = run.await.unwrap();
    until(&app, &run, |update| {
        matches!(
            update,
            Update::Saved {
                event: Event::Subagent { event, .. },
                ..
            } if matches!(**event, Event::Assistant { .. })
        )
    })
    .await;
    app.stop_subagent(&run.id, "h1").await.unwrap();
    listed(&app, &run, |run| run.status == Status::Done).await;
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn stop_and_delete_reach_a_run_in_the_background() {
    let fixture = Fixture::new([runs("c1", "sleep 60")], Duration::from_secs(60));
    let app = fixture.app().await;
    let run = app.create_run(fixture.workspace.path(), "gpt-test", "Wait");
    let run = run.await.unwrap();
    until(&app, &run, |update| {
        matches!(
            update,
            Update::Saved {
                event: Event::Assistant { .. },
                ..
            }
        )
    })
    .await;
    app.cancel_run(&run.id).await.unwrap();
    let stopped = listed(&app, &run, |run| run.status == Status::Stopped);
    stopped.await;

    app.delete_run(&run.id, false).await.unwrap();
    let mut list = app.watch_runs();
    let gone = async { while !list.recv().await.unwrap().is_empty() {} };
    tokio::time::timeout(Duration::from_secs(10), gone)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "Mac app handover")]
async fn a_newer_build_takes_over_once_nothing_works() {
    let fixture = Fixture::new([says("Done.")], Duration::from_secs(60));
    let app = fixture.app().await;
    let run = app.create_run(fixture.workspace.path(), "gpt-test", "Go");
    let run = run.await.unwrap();
    until(&app, &run, finished).await;
    let mut list = app.watch_runs();
    list.recv().await.unwrap();

    // An older one does not.
    let hello = |built: u64| json!({"do": "hello", "built": built});
    let answer = fixture.ask_as(Command::new("python3"), &hello(0)).await;
    assert_eq!(answer.as_deref(), Some(r#"{"Ok":null}"#));
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(fixture.socket().exists());

    fixture
        .ask_as(Command::new("python3"), &hello(u64::MAX))
        .await
        .unwrap();
    fixture.ended().await;
    // The app goes on with the next, which it starts, and the list with it.
    let started = fixture.starts();
    app.rename_run(&run.id, "Renamed").await.unwrap();
    let renamed = listed(&app, &run, |run| run.title == "Renamed").await;
    assert_eq!(renamed.status, Status::Done);
    assert_eq!(fixture.starts(), started + 1);
    let next = tokio::time::timeout(Duration::from_secs(10), list.recv());
    assert!(next.await.unwrap().is_some(), "the list it watched goes on");
}

/// A command the agent runs is in the sandbox, which can reach servers on
/// this machine. Through the socket it could answer its own questions.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "there is no sandbox here")]
async fn only_this_users_programs_outside_the_sandbox_may_connect() {
    let fixture = Fixture::new([], Duration::from_secs(60));
    let _app = fixture.app().await;
    let idle = json!({"do": "idle", "run": "none"});
    let client = Path::new("python3");
    let answer = fixture.ask_as(Command::new(client), &idle).await;
    assert_eq!(answer.as_deref(), Some(r#"{"Ok":true}"#));

    let outputs = fixture.home.path().join("outputs").join("none");
    let sandbox = Sandbox::new(fixture.workspace.path(), fixture.home.path(), &outputs).unwrap();
    for (which, command) in [
        ("a command in the sandbox", sandbox.limit(client)),
        ("one the reviewer let go further", sandbox.reviewed(client)),
    ] {
        let answer = fixture.ask_as(command, &idle).await;
        assert_eq!(answer, None, "{which}");
    }
    // Even one whose sandbox lets it connect is turned away.
    let mut open = Command::new("/usr/bin/sandbox-exec");
    open.args(["-p", "(version 1)(allow default)"]).arg(client);
    assert_eq!(fixture.ask_as(open, &idle).await, Some(String::new()));
}

/// The app asks the background process whether an agent is at work, so
/// nothing is undone under it.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn nothing_is_undone_while_an_agent_works_in_the_background() {
    let fixture = Fixture::new([runs("c1", "sleep 60")], Duration::from_secs(60));
    let app = fixture.app().await;
    let run = app.create_run(fixture.workspace.path(), "gpt-test", "Wait");
    let run = run.await.unwrap();
    until(&app, &run, |update| {
        matches!(
            update,
            Update::Saved {
                event: Event::Assistant { .. },
                ..
            }
        )
    })
    .await;
    assert!(app.at_work(&run.id).await.unwrap());
    let refused = app.undo(&run.id, 1).await.unwrap_err();
    assert!(refused.to_string().contains("still at work"), "{refused}");

    app.cancel_run(&run.id).await.unwrap();
    listed(&app, &run, |run| run.status == Status::Stopped).await;
    let message = app.undo(&run.id, 1).await.unwrap();
    assert_eq!(message.text, "Wait");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_claude_run_in_the_background_uses_its_own_sign_in() {
    let model = runner_core::claude::DEFAULT_MODEL;
    let events = [
        json!({"type":"message_start","message":{
            "id":"msg_test","type":"message","role":"assistant","model":model,
            "content":[], "usage":{"input_tokens":5,"output_tokens":0}
        }}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"Hello"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":1}}),
        json!({"type":"message_stop"}),
    ];
    let data: String = events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect();
    let fixture = Fixture::new(
        [MockHttpResponse::success_typed(data, "text/event-stream")],
        Duration::from_millis(400),
    );
    std::fs::write(
        fixture.home.path().join("claude.json"),
        json!({
            "access_token":"claude-only","refresh_token":"synthetic","expires_at":4102444800_i64
        })
        .to_string(),
    )
    .unwrap();
    let app = fixture.app().await;
    let run = app
        .create_run(fixture.workspace.path(), model, "Hello")
        .await
        .unwrap();
    let updates = until(&app, &run, finished).await;
    assert!(
        matches!(
            saved(&updates).last(),
            Some(Event::Finished {
                outcome: Outcome::Done
            })
        ),
        "{updates:?}"
    );
    let requests = fixture.model.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].uri,
        "https://api.anthropic.com/v1/messages?beta=true"
    );
    assert_eq!(requests[0].headers["authorization"], "Bearer claude-only");
    app.shutdown().await;
    drop(app);
    fixture.ended().await;
}
