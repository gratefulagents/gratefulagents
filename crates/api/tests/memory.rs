//! The in-memory server: the contract, and whole runs of the real agent with
//! a scripted model through the clients, while faults are injected.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use api::testing::TestServer;
use api::{
    Client, Code, Message, NewRun, PushLogin, Run, RunnerClient, Status, Update, routes, slack,
};
use rig_core::http_client::DynHttpClient;
use rig_core::test_utils::{MockHttpResponse, SequencedHttpClient};
use runner_core::Provider::ChatGpt;
use runner_core::Store;
use runner_core::agent::Agent;
use runner_core::event::{Event, Live, Outcome, ToolStatus};
use runner_core::model::RunModel;
use runner_core::picture::Picture;
use runner_core::project::{Organize, Workspace};
use runner_core::tools::Tools;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

api::contract_tests!(TestServer::start);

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

/// A server signed in to a scripted model, and an operator that runs the real
/// agent for each runner the server starts, as a pod would.
struct Fixture {
    server: TestServer,
    model: SequencedHttpClient,
    workspace: TempDir,
}

impl Fixture {
    async fn new(replies: impl IntoIterator<Item = MockHttpResponse>) -> Self {
        let server = TestServer::start().await;
        let login = PushLogin {
            access_token: TOKEN.into(),
            refresh_token: "refresh".into(),
            id_token: None,
            expires_at: 4_102_444_800,
            account_id: Some("acct_1".into()),
        };
        server.client().push_login(ChatGpt, &login).await.unwrap();
        let models = MockHttpResponse::success(r#"{"models":[]}"#);
        let model = SequencedHttpClient::new([models].into_iter().chain(replies));
        let workspace = tempfile::tempdir().unwrap();
        let operator = operate(server.clone(), model.clone(), workspace.path().into());
        tokio::spawn(operator);
        Self {
            server,
            model,
            workspace,
        }
    }

    async fn start(&self, prompt: &str) -> Run {
        let new = new_run(prompt);
        self.server.client().create_run(&new).await.unwrap()
    }
}

fn new_run(prompt: &str) -> NewRun {
    let repo = "https://example.com/team/repo.git";
    NewRun::new(repo, "main", prompt, "gpt-test")
}

async fn operate(server: TestServer, model: SequencedHttpClient, workspace: PathBuf) {
    while let Some((runner, run)) = server.launches().next_within(Duration::from_secs(60)).await {
        let client = server.runner_client(&runner);
        let model = DynHttpClient::new(model.clone());
        tokio::spawn(drive(client, model, workspace.clone(), run));
    }
}

/// What a pod does: run the agent, stop it when told to, and record a
/// failure unless it was replaced.
async fn drive(client: RunnerClient, http: DynHttpClient, workspace: PathBuf, run: Run) {
    let cancel = CancellationToken::new();
    let stop = tokio::spawn({
        let (client, cancel) = (client.clone(), cancel.clone());
        async move {
            if client.stopped().await.is_ok() {
                cancel.cancel();
            }
        }
    });
    let agent = Agent {
        store: client.clone(),
        model: RunModel {
            tokens: client.clone(),
            http,
            model: run.model,
            effort: run.effort,
            run_id: run.id,
            log: None,
        },
        tools: Tools {
            outputs: workspace.join(".outputs"),
            reviewer: runner_core::review::guidance(&workspace, None)
                .await
                .unwrap(),
            workspace,
            commands: Default::default(),
            sandbox: None,
            rules: Vec::new(),
            mcp: Default::default(),
            setup: None,
            past: None,
            github: None,
            env: Vec::new(),
            secrets: Vec::new(),
        },
        subagent_names: Default::default(),
    };
    if let Err(error) = agent.run(&cancel).await {
        let replaced = error
            .downcast_ref::<api::Error>()
            .is_some_and(|error| error.code == Code::Replaced);
        if !replaced {
            let error = format!("{error:#}");
            let _ = Store::finish(&client, Outcome::Failed { error }).await;
        }
    }
    stop.abort();
}

/// Every update from the start until `done` accepts one, that one included.
async fn until(client: &Client, run: &Run, done: impl Fn(&Update) -> bool) -> Vec<Update> {
    let mut updates = client.watch_run(&run.id, 0).await.unwrap();
    let mut seen = Vec::new();
    let wait = async {
        while let Some(update) = updates.recv().await {
            let last = done(&update);
            seen.push(update);
            if last {
                return;
            }
        }
        panic!("the run's updates ended early: {seen:#?}");
    };
    if tokio::time::timeout(Duration::from_secs(30), wait)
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

/// The saved events in `updates`, which must be numbered from 1 in order.
fn saved(updates: &[Update]) -> Vec<Event> {
    let mut events = Vec::new();
    for update in updates {
        if let Update::Saved { seq, event, .. } = update {
            assert_eq!(*seq, events.len() as i64 + 1, "{updates:#?}");
            events.push(event.clone());
        }
    }
    events
}

/// Check that the live text shown for each reply is never more than what
/// was then saved of it: none lost to a restart is shown twice.
fn shows_no_text_twice(updates: &[Update]) {
    let mut shown = String::new();
    for update in updates {
        match update {
            Update::Live(Live::Text(text)) => shown.push_str(text),
            Update::Live(Live::Restart) => shown.clear(),
            Update::Saved { event, .. } => {
                if let Event::Assistant { text, .. } = event {
                    assert!(text.starts_with(&shown), "{shown:?} for {text:?}");
                }
                shown.clear();
            }
            Update::Live(Live::Thinking(_)) | Update::Waiting(_) => {}
        }
    }
}

fn user(text: &str) -> Event {
    Event::user(text)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_whole_run_goes_through_the_clients_despite_faults() {
    let patch = "*** Begin Patch\n*** Add File: hello.txt\n+hi\n*** End Patch";
    let fixture = Fixture::new([
        reply(&[
            says("Creating it."),
            calls("c1", "apply_patch", json!({"patch": patch})),
        ]),
        reply(&[calls("c2", "read_file", json!({"path": "hello.txt"}))]),
        reply(&[says("Done.")]),
    ])
    .await;
    let faults = fixture.server.faults();
    faults.lose_every_reply("/save", 2);
    faults.cut_streams_after(Some(2));
    let run = fixture.start("Make hello.txt\nsaying hi").await;
    faults.away(Duration::from_millis(300));

    let client = fixture.server.client();
    let updates = until(&client, &run, finished).await;
    shows_no_text_twice(&updates);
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
    ] = &events[..]
    else {
        panic!("{events:#?}");
    };
    assert_eq!((text.as_str(), last.as_str()), ("Creating it.", "Done."));
    assert!(output.contains("hi"), "{output}");
    let file = std::fs::read_to_string(fixture.workspace.path().join("hello.txt"));
    assert_eq!(file.unwrap(), "hi\n");
    assert_eq!(
        fixture
            .model
            .requests()
            .iter()
            .filter(|r| !r.body.is_empty())
            .count(),
        3,
        "no model call was repeated"
    );
    assert!(faults.injected() >= 6, "only {} faults", faults.injected());
    // A pod cannot reach the user's setup, so it offers no way to change it.
    let first: serde_json::Value =
        serde_json::from_slice(&fixture.model.requests()[1].body).unwrap();
    assert!(!first["tools"].to_string().contains("change_setup"));
    assert!(
        first["instructions"]
            .to_string()
            .contains("cannot change it")
    );

    // What a watch without faults sees is the same.
    faults.clear();
    assert_eq!(saved(&until(&client, &run, finished).await), events);
    assert_eq!(client.run(&run.id).await.unwrap().status, Status::Done);
}

/// A PNG of one red pixel.
const RED: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

/// Subagents work in a pod as here, and what they save reaches the server
/// in order, one save at a time, despite lost replies.
#[tokio::test(flavor = "multi_thread")]
async fn subagents_work_in_the_cloud_too() {
    let hand = |id: &str, file: &str| {
        let task = format!("Read {file} and say what it holds");
        calls(
            id,
            "subagent",
            json!({"description": "read it", "task": task}),
        )
    };
    let read = |id: &str, file: &str| reply(&[calls(id, "read_file", json!({"path": file}))]);
    let fixture = Fixture::new([
        reply(&[
            hand("h1", "a.txt"),
            hand("h2", "b.txt"),
            calls("w1", "wait_for_subagents", json!({})),
        ]),
        read("c1", "a.txt"),
        read("c2", "b.txt"),
        reply(&[says("It holds what it holds.")]),
        reply(&[says("It holds that too.")]),
        reply(&[says("Both read.")]),
    ])
    .await;
    for file in ["a.txt", "b.txt"] {
        std::fs::write(fixture.workspace.path().join(file), file).unwrap();
    }
    fixture.server.faults().lose_every_reply("/save", 3);
    let run = fixture.start("Read both, with subagents").await;
    let updates = until(&fixture.server.client(), &run, finished).await;
    let events = saved(&updates);
    let theirs = |id: &str| {
        let theirs = events.iter().filter_map(|event| match event {
            Event::Subagent { call_id, event, .. } if call_id == id => Some(&**event),
            _ => None,
        });
        theirs.cloned().collect::<Vec<_>>()
    };
    for id in ["h1", "h2"] {
        let theirs = theirs(id);
        assert!(
            matches!(
                &theirs[..],
                [
                    Event::User { .. },
                    Event::Assistant { .. },
                    Event::ToolResult {
                        status: ToolStatus::Ok,
                        ..
                    },
                    Event::Assistant { .. },
                    Event::Finished {
                        outcome: Outcome::Done
                    },
                ]
            ),
            "{events:#?}"
        );
    }
    // The agent is told of both before it goes on.
    let [
        ..,
        Event::Reported { .. },
        Event::Reported { .. },
        Event::Assistant { text, .. },
        Event::Finished { .. },
    ] = &events[..]
    else {
        panic!("{events:#?}");
    };
    assert_eq!(text, "Both read.");
}

#[tokio::test(flavor = "multi_thread")]
async fn images_reach_the_model_and_the_app_whole() {
    let fixture = Fixture::new([
        reply(&[calls("c1", "view_image", json!({"path": "shot.png"}))]),
        reply(&[says("Both are red.")]),
    ])
    .await;
    let red: Picture = serde_json::from_value(json!(RED)).unwrap();
    std::fs::write(fixture.workspace.path().join("shot.png"), red.bytes()).unwrap();
    let faults = fixture.server.faults();
    faults.lose_every_reply("/save", 2);
    faults.lose_every_reply(&red.image.id, 2);
    let client = fixture.server.client();
    let new = NewRun {
        images: vec![red.clone()],
        ..new_run("Is it as red as shot.png?")
    };
    let run = client.create_run(&new).await.unwrap();

    let events = saved(&until(&client, &run, finished).await);
    let [
        Event::User { images: sent, .. },
        Event::Assistant { .. },
        Event::ToolResult {
            images: looked_at,
            output,
            ..
        },
        Event::Assistant { .. },
        Event::Finished { .. },
    ] = &events[..]
    else {
        panic!("{events:#?}");
    };
    assert_eq!(*sent, std::slice::from_ref(&red.image));
    assert!(output.contains("1 x 1 pixels."), "{output}");
    for image in sent.iter().chain(looked_at) {
        let shown = client.image(&run.id, &image.id).await.unwrap().unwrap();
        assert_eq!(shown.image, *image);
    }

    let body = |index: usize| -> Value {
        serde_json::from_slice(&fixture.model.requests()[index].body).unwrap()
    };
    let image = json!({"type": "input_image", "detail": "high",
                       "image_url": format!("data:image/png;base64,{RED}")});
    // rig makes an item of each part of a message.
    let input = &body(1)["input"];
    assert_eq!(input[0]["content"][0]["text"], "Is it as red as shot.png?");
    assert_eq!(input[1]["content"][0], image, "{input:#}");
    let input = body(2)["input"].as_array().unwrap().clone();
    let result = input.last().unwrap();
    assert_eq!(result["type"], "function_call_output");
    assert_eq!(result["output"][0]["type"], "input_text");
    assert_eq!(result["output"][1]["type"], "input_image");
    assert_eq!(result["output"][1]["detail"], "high");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_older_server_cannot_mistake_new_requests_for_old_ones() {
    use api::automation::{Change, Spec, Target};
    use axum::http::StatusCode;
    use runner_core::Provider::{Claude, Copilot};

    // As a server from before there were images or a choice of providers answers.
    let sent = Arc::new(AtomicUsize::new(0));
    let count = sent.clone();
    let taken = move || {
        count.fetch_add(1, Ordering::SeqCst);
        async { "{}" }
    };
    let older = || async {
        let error = json!({"code": "not_found", "message": "There is no such route."});
        (StatusCode::NOT_FOUND, error.to_string())
    };
    // Nor does it know every change to a project.
    let unread = || async {
        let message = "The request is not in the expected form, at line 1 column 14.";
        let error = json!({"code": "bad_request", "message": message});
        (StatusCode::BAD_REQUEST, error.to_string())
    };
    let app = axum::Router::new()
        .route(api::routes::PROJECTS, axum::routing::post(unread))
        .route(api::routes::RUNS, axum::routing::post(taken.clone()))
        .route(api::routes::RUN, axum::routing::patch(taken.clone()))
        .route(api::routes::AUTOMATIONS, axum::routing::post(taken.clone()))
        .route(api::routes::MESSAGES, axum::routing::post(taken))
        .fallback(older);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });

    let client = Client::new(&url, "t").unwrap();
    let red: Picture = serde_json::from_value(json!(RED)).unwrap();
    let message = Message {
        text: "look".into(),
        images: vec![red.clone()],
    };
    let refused = client.send_message("r", message).await.unwrap_err();
    assert!(refused.message.contains("older than this app"), "{refused}");
    let new = NewRun {
        images: vec![red],
        ..new_run("look")
    };
    let refused = client.create_run(&new).await.unwrap_err();
    assert!(refused.message.contains("older than this app"), "{refused}");

    for provider in [Claude, Copilot] {
        let new = NewRun {
            model: provider.default_model().into(),
            ..new_run("This provider only")
        };
        let change = api::ChangeRun {
            model: Some(new.model.clone()),
            ..Default::default()
        };
        let schedule = Change::create(Spec {
            name: "Check".into(),
            model: new.model.clone(),
            prompt: new.prompt.clone(),
            effort: None,
            cron: "0 8 * * *".into(),
            timezone: "UTC".into(),
            target: Target::Empty,
        });
        for refused in [
            client.create_run(&new).await.unwrap_err(),
            client.change_run("r", &change).await.unwrap_err(),
            client.change_automation(&schedule).await.unwrap_err(),
        ] {
            assert!(refused.message.contains("older than this app"), "{refused}");
        }
    }
    let refused = client.unsend("r", 0, "look").await.unwrap_err();
    assert!(refused.message.contains("older than this app"), "{refused}");
    let archive = Organize::Archive {
        id: "p".into(),
        archived: true,
    };
    let refused = client.organize_project(&archive).await.unwrap_err();
    assert!(refused.message.contains("older than this app"), "{refused}");

    // An unsupported route is not a disconnected workspace or a successful change.
    let probe = slack::Probe::default();
    let update = slack::Update::default();
    let in_project = NewRun {
        repo: String::new(),
        branch: String::new(),
        project: Some("p".into()),
        ..new_run("Look")
    };
    for refused in [
        client
            .create_coordinator(&new_run("Coordinate"))
            .await
            .unwrap_err(),
        client.slack(None).await.unwrap_err(),
        client.check_slack(None, &probe).await.unwrap_err(),
        client.save_slack(None, &update).await.unwrap_err(),
        client.delete_slack(None, 1).await.unwrap_err(),
        client.slack(Some("p")).await.unwrap_err(),
        client.save_slack(Some("p"), &update).await.unwrap_err(),
        client.slack_connections().await.unwrap_err(),
        client.create_run(&in_project).await.unwrap_err(),
    ] {
        assert_eq!(refused.code, Code::NotFound);
        assert!(refused.message.contains("older than this app"));
    }
    assert_eq!(sent.load(Ordering::SeqCst), 0);
    client.send_message("r", "words alone").await.unwrap();
    assert_eq!(sent.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn the_slack_stand_in_checks_saves_edits_and_disconnects() {
    let server = TestServer::start().await;
    let client = server.client();
    let none = slack::Status {
        lists_people: true,
        ..Default::default()
    };
    let mut probe = slack::Probe {
        version: 0,
        owner: String::new(),
        tokens: slack::Tokens {
            app: "xapp-fake".into(),
            bot: "xoxb-fake".into(),
            ..Default::default()
        },
    };
    // Nobody was chosen yet, so the check says who could be.
    let check = client.check_slack(None, &probe).await.unwrap();
    assert!(check.owner.is_empty());
    assert_eq!(check.people[0].id, "U1");
    let nobody = slack::Update {
        tokens: probe.tokens.clone(),
        ..Default::default()
    };
    let error = client.save_slack(None, &nobody).await.unwrap_err();
    assert_eq!(error.code, Code::BadRequest);
    probe.owner = "U1".into();
    let check = client.check_slack(None, &probe).await.unwrap();
    assert_eq!(check.workspace, "Example");
    assert_eq!(check.channels.len(), 2);
    assert_eq!(check.channels[0].id, "C1");
    assert_eq!(check.channels[1].id, "C2");
    assert!(check.channels[1].private);
    assert_eq!(client.slack(None).await.unwrap(), none);

    probe.tokens.user = "xoxp-fake-extra".into();
    let error = client.check_slack(None, &probe).await.unwrap_err();
    assert_eq!(error.code, Code::BadRequest);
    assert!(!error.message.contains("xoxp-fake-extra"));
    probe.tokens.user = "xoxp-fake".into();
    let mut update = slack::Update {
        version: probe.version,
        config: slack::Config {
            team: check.team,
            owner: check.owner,
            channels: vec!["C2".into()],
            commanders: vec!["U2".into()],
            ..Default::default()
        },
        tokens: probe.tokens,
    };
    let saved = client.save_slack(None, &update).await.unwrap();
    assert!(saved.connected && saved.has_user_token);
    assert_eq!(saved.personal, Some(false));
    assert_eq!(saved.version, 1);
    assert_eq!(client.slack(None).await.unwrap(), saved);
    assert_eq!(
        client.delete_slack(None, 0).await.unwrap_err().code,
        Code::Conflict
    );

    update.version = saved.version;
    update.tokens = slack::Tokens::default();
    update.tokens.personal = Some("xoxp-fake".into());
    update.config.direct = true;
    let edited = client.save_slack(None, &update).await.unwrap();
    assert!(edited.has_user_token);
    assert_eq!(edited.personal, Some(true));
    assert!(!serde_json::to_string(&edited).unwrap().contains("xoxp-"));
    assert!(edited.config.as_ref().unwrap().commanders.is_empty());
    assert!(edited.config.unwrap().direct);
    update.version = edited.version;
    update.tokens.personal = None;
    update.tokens.remove_user = true;
    let removed = client.save_slack(None, &update).await.unwrap();
    assert!(!removed.has_user_token);
    assert_eq!(removed.personal, Some(true));
    assert!(removed.config.unwrap().commanders.is_empty());
    update.version = removed.version;
    update.tokens.personal = Some(String::new());
    let signed_out = client.save_slack(None, &update).await.unwrap();
    assert_eq!(signed_out.personal, Some(false));
    assert!(signed_out.config.unwrap().commanders.is_empty());
    let deleted = client.delete_slack(None, signed_out.version).await.unwrap();
    assert_eq!(deleted, slack::Status { version: 5, ..none });
    assert_eq!(client.slack(None).await.unwrap(), deleted);
}

#[tokio::test]
async fn a_project_has_a_slack_of_its_own_in_the_stand_in() {
    let server = TestServer::start().await;
    let client = server.client();
    let create = Organize::Create {
        name: "Acme".into(),
        workspace: Some(Workspace {
            location: "https://github.com/acme/web".into(),
            branch: "main".into(),
        }),
    };
    let project = client.organize_project(&create).await.unwrap();
    let id = project.id.as_deref();
    let error = client.slack(Some("gone")).await.unwrap_err();
    assert_eq!(error.code, Code::NotFound);

    let mut update = slack::Update {
        version: 0,
        config: slack::Config {
            owner: "U1".into(),
            repos: vec!["someone/else".into()],
            conversation: true,
            ..Default::default()
        },
        tokens: slack::Tokens {
            app: "xapp-fake".into(),
            bot: "xoxb-fake".into(),
            ..Default::default()
        },
    };
    let saved = client.save_slack(id, &update).await.unwrap();
    let own = saved.config.clone().unwrap();
    assert!(own.repos == ["acme/web"] && own.conversation);
    assert!(client.slack(None).await.unwrap().config.is_none());
    let all = client.slack_connections().await.unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!((all[0].project.as_deref(), &all[0].status), (id, &saved));
    let delete = Organize::Delete {
        id: id.unwrap().into(),
    };
    let error = client.organize_project(&delete).await.unwrap_err();
    assert_eq!(error, api::project::has_slack());

    let back = slack::Move {
        version: saved.version,
        from: project.id.clone(),
        to: None,
    };
    let moved = client.move_slack(&back).await.unwrap();
    assert!(moved.version > saved.version && !moved.config.unwrap().conversation);
    assert!(client.slack(id).await.unwrap().config.is_none());
    let error = client.move_slack(&back).await.unwrap_err();
    assert_eq!(error.code, Code::Conflict);
    update.version = client.slack(id).await.unwrap().version;
    client.save_slack(id, &update).await.unwrap();
    let onto = slack::Move {
        version: moved.version,
        from: None,
        to: project.id.clone(),
    };
    let error = client.move_slack(&onto).await.unwrap_err();
    assert_eq!(error.message, slack::TAKEN);
    let version = client.slack(id).await.unwrap().version;
    client.delete_slack(id, version).await.unwrap();
    client.organize_project(&delete).await.unwrap();
}

#[tokio::test]
async fn a_slack_check_or_change_is_not_repeated_after_a_lost_reply() {
    let server = TestServer::start().await;
    let client = server.client();
    let faults = server.faults();

    faults.lose_next_reply(routes::SLACK_CHECK);
    let check = client.check_slack(None, &slack::Probe::default()).await;
    assert_eq!(check.unwrap_err().code, Code::Unreachable);
    faults.lose_next_reply(routes::SLACK);
    let save = client.save_slack(None, &slack::Update::default()).await;
    assert_eq!(save.unwrap_err().code, Code::Unreachable);
    faults.lose_next_reply(routes::SLACK);
    let delete = client.delete_slack(None, 1).await;
    assert_eq!(delete.unwrap_err().code, Code::Unreachable);
    assert_eq!(faults.injected(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_watch_cut_anywhere_loses_and_repeats_nothing() {
    for lines in 1..=5 {
        let fixture = Fixture::new([
            reply(&[
                says("Looking."),
                calls("c1", "read_file", json!({"path": "a"})),
            ]),
            reply(&[
                says("Again."),
                calls("c2", "read_file", json!({"path": "b"})),
            ]),
            reply(&[says("Neither is there.")]),
        ])
        .await;
        fixture.server.faults().cut_streams_after(Some(lines));
        let run = fixture.start("Read a and b").await;
        let client = fixture.server.client();
        let updates = until(&client, &run, finished).await;
        shows_no_text_twice(&updates);
        let events = saved(&updates);
        assert_eq!(events.len(), 7, "{events:#?}");
        assert_eq!(events[0], user("Read a and b"));
        // Seven events need at least ⌈7 / lines⌉ connections.
        assert!(fixture.server.faults().injected() >= 6 / lines);

        fixture.server.faults().clear();
        assert_eq!(saved(&until(&client, &run, finished).await), events);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_save_whose_reply_was_lost_is_saved_once() {
    let server = TestServer::start().await;
    let client = server.client();
    let run = client.create_run(&new_run("go")).await.unwrap();
    let (runner, _) = server.launches().next().await;
    let store = server.runner_client(&runner);
    let faults = server.faults();
    Store::load(&store).await.unwrap();

    faults.lose_next_reply("/save");
    assert_eq!(Store::take_inputs(&store).await.unwrap(), [user("go")]);
    let answer = |text: &str| Event::Assistant {
        text: text.into(),
        calls: Vec::new(),
        usage: Default::default(),
        compacted: false,
        paused: false,
        native: Default::default(),
    };
    let (answer, another) = (answer("one"), answer("two"));
    faults.lose_next_reply("/save");
    Store::append(&store, std::slice::from_ref(&answer), &[])
        .await
        .unwrap();

    // Every reply lost until the runner gives up: it was saved all the same,
    // and the runner finds that out before its next save.
    faults.lose_every_reply("/save", 1);
    let impatient = store.clone().with_patience(Duration::from_millis(500));
    let lost = Store::append(&impatient, std::slice::from_ref(&another), &[]).await;
    let code = lost.unwrap_err().downcast::<api::Error>().unwrap().code;
    assert_eq!(code, Code::Unreachable);
    faults.clear();
    faults.lose_next_reply("/save");
    assert!(
        Store::finish(&store, Outcome::Done)
            .await
            .unwrap()
            .is_empty()
    );

    let events = saved(&until(&client, &run, finished).await);
    let done = Event::Finished {
        outcome: Outcome::Done,
    };
    assert_eq!(events, [user("go"), answer, another, done]);
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_reaches_a_working_agent_quickly() {
    let command = json!({"command": "echo started; touch ready; sleep 30"});
    let fixture = Fixture::new([reply(&[calls("c1", "shell", command)])]).await;
    let run = fixture.start("wait").await;
    let client = fixture.server.client();
    // The tool call is saved before the shell has even started.
    let ready = fixture.workspace.path().join("ready");
    let started = Instant::now();
    while !ready.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "shell did not start"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let pressed = Instant::now();
    client.cancel_run(&run.id).await.unwrap();
    let updates = until(&client, &run, finished).await;
    assert!(
        pressed.elapsed() < Duration::from_secs(3),
        "{:?}",
        pressed.elapsed()
    );
    let events = saved(&updates);
    let [
        ..,
        Event::ToolResult {
            status: ToolStatus::Interrupted,
            output,
            ..
        },
        Event::Finished {
            outcome: Outcome::Stopped,
        },
    ] = &events[..]
    else {
        panic!("{events:#?}");
    };
    assert!(output.contains("started"), "{output}");
    assert_eq!(client.run(&run.id).await.unwrap().status, Status::Stopped);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_whose_reply_was_lost_can_be_looked_for() {
    let server = TestServer::start().await;
    let client = server.client();
    let run = client.create_run(&new_run("go")).await.unwrap();
    let (runner, _) = server.launches().next().await;
    let store = server.runner_client(&runner);
    assert_eq!(
        client.look(&run.id, 0).await.unwrap(),
        (vec![], vec!["go".into()])
    );

    Store::take_inputs(&store).await.unwrap();
    server.faults().lose_next_reply("/messages");
    let lost = client.send_message(&run.id, "more").await.unwrap_err();
    assert_eq!(lost.code, Code::Unreachable);
    let (events, waiting) = client.look(&run.id, 0).await.unwrap();
    assert_eq!((events, waiting), (vec![user("go")], vec!["more".into()]));
    assert_eq!(
        client.look(&run.id, 1).await.unwrap(),
        (vec![], vec!["more".into()])
    );

    Store::take_inputs(&store).await.unwrap();
    let after_one = client.look(&run.id, 1).await.unwrap();
    assert_eq!(after_one, (vec![user("more")], vec![]));
    let missing = uuid::Uuid::now_v7().to_string();
    assert_eq!(
        client.look(&missing, 0).await.unwrap_err().code,
        Code::NotFound
    );
}

/// A server that does what it is first asked but loses the reply, and after
/// that says it can do nothing just now. Counts what it is asked.
async fn loses_then_unavailable() -> (String, Arc<AtomicUsize>) {
    use axum::body::{Body, Bytes};
    use axum::response::{IntoResponse, Response};

    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    let answer = move || {
        let first = count.fetch_add(1, Ordering::SeqCst) == 0;
        async move {
            if first {
                let broken = Err::<Bytes, _>(std::io::Error::other("the reply was lost"));
                return Response::new(Body::from_stream(futures_util::stream::iter([broken])));
            }
            api::Error::new(Code::Unavailable, "Not now.").into_response()
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(answer);
    tokio::spawn(async move { axum::serve(listener, app).await });
    (url, asked)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_reply_stays_in_doubt_whatever_comes_after() {
    let (url, asked) = loses_then_unavailable().await;
    let client = Client::new(&url, "token").unwrap();
    let client = client.with_patience(Duration::from_millis(600));
    let error = client.create_run(&new_run("go")).await.unwrap_err();
    assert_eq!(error.code, Code::Unreachable, "{error:?}");
    assert!(asked.load(Ordering::SeqCst) > 1, "it was tried again");

    // A sign-in is not even sent again: the server may be refreshing it.
    let (url, asked) = loses_then_unavailable().await;
    let client = Client::new(&url, "token").unwrap();
    let login = PushLogin {
        access_token: "a".into(),
        refresh_token: "r".into(),
        id_token: None,
        expires_at: 4_102_444_800,
        account_id: None,
    };
    let error = client.push_login(ChatGpt, &login).await.unwrap_err();
    assert_eq!(error.code, Code::Unreachable, "{error:?}");
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}
