//! At the store boundary, including retries a model wouldn't normally make.

use rig_core::http_client::DynHttpClient;
use rig_core::test_utils::{MockHttpResponse, SequencedHttpClient};
use runner_core::event::{Answer, Answerer, Event, Place};
use runner_core::project::{BRIEF, FORGET, MESSAGE, REMEMBER, Reviewed, START, STOP};
use serde_json::json;

use super::*;

async fn open(home: &Path) -> Result<Service> {
    let http = DynHttpClient::new(SequencedHttpClient::default());
    loop {
        match Service::open(home, http.clone()).await {
            // A Git that another test starts can hold the lock for a moment.
            Err(error) if error.is::<crate::Busy>() => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            opened => return opened,
        }
    }
}

async fn run(app: &Service, folder: &Path) -> Result<Run> {
    let run = app
        .0
        .db
        .create_run(
            &key(folder)?,
            "gpt-test",
            None,
            &"Project conversation".into(),
            None,
        )
        .await?;
    app.0.db.take_inputs(&run.id, false).await?;
    Ok(run)
}

async fn turn(app: &Service, run: Run) -> Result<RunSetup> {
    let running = Arc::new(crate::Running::default());
    lock(&app.0.running).insert(run.id.clone(), running.clone());
    let context = app.run_project(&run).await?;
    Ok(RunSetup::new(app.clone(), run, context, running))
}

async fn coordinator(app: &Service, path: &Path) -> Result<RunSetup> {
    let run = run(app, path).await?;
    let mut tx = app.0.db.pool().begin_with("BEGIN IMMEDIATE").await?;
    let id = project_id(&mut tx, &run.workspace).await?;
    sqlx::query("UPDATE runs SET coordinates = ? WHERE id = ?")
        .bind(id)
        .bind(&run.id)
        .execute(&mut *tx)
        .await?;
    let run = find(&mut tx, &run.id).await?;
    tx.commit().await?;
    turn(app, run).await
}

async fn link(app: &Service, id: &str) -> Result<()> {
    sqlx::query("INSERT INTO slack_runs(run_id, installation, channel, thread, requester) VALUES (?, 'test', 'dm', ?, 'owner')")
        .bind(id)
        .bind(id)
        .execute(app.0.db.pool())
        .await?;
    Ok(())
}

fn workspace(folder: &Path) -> Workspace {
    here(folder.to_str().unwrap().into())
}

async fn created(app: &Service, name: &str, folder: Option<&Path>) -> Result<Project> {
    let change = Organize::Create {
        name: name.into(),
        workspace: folder.map(workspace),
    };
    app.organize_project(&change).await
}

async fn attached(app: &Service, id: &str, folder: &Path) -> Result<Project> {
    let change = Organize::Attach {
        id: id.into(),
        workspace: workspace(folder),
    };
    app.organize_project(&change).await
}

async fn detached(app: &Service, id: &str, folder: &Path) -> Result<Project> {
    let change = Organize::Detach {
        id: id.into(),
        workspace: workspace(folder),
    };
    app.organize_project(&change).await
}

/// A repository with one commit.
fn repository(folder: &Path) {
    std::fs::create_dir(folder).unwrap();
    std::fs::write(folder.join("README.md"), "one\n").unwrap();
    let mut commit = vec![
        "-c",
        "user.name=Someone",
        "-c",
        "user.email=someone@example.com",
    ];
    commit.extend(["-c", "commit.gpgsign=false", "commit", "-qm", "one"]);
    for args in [vec!["init", "-q", "-b", "main"], vec!["add", "-A"], commit] {
        let mut git = std::process::Command::new("git");
        let done = git.args(&args).current_dir(folder).output().unwrap();
        assert!(done.status.success(), "git {args:?}: {done:?}");
    }
}

fn start(prompt: &str, workspace: Option<String>) -> Start {
    Start {
        prompt: prompt.into(),
        workspace,
        ..Start::default()
    }
}

fn message(run: &str, prompt: &str) -> Action {
    Action::Message {
        run: run.into(),
        prompt: prompt.into(),
        images: false,
    }
}

fn remember(text: &str) -> Action {
    Action::Remember {
        text: text.into(),
        replaces: None,
    }
}

fn approval(id: &str, action: &Action) -> [Event; 3] {
    approval_with(id, action, &Notes::default(), &[])
}

/// The user's answer to `action`, asked while the project has these `notes`
/// and `workspaces`.
fn approval_with(id: &str, action: &Action, notes: &Notes, workspaces: &[Workspace]) -> [Event; 3] {
    let name = match action {
        Action::Remember { .. } => REMEMBER,
        Action::Forget { .. } => FORGET,
        Action::Brief { .. } => BRIEF,
        Action::Start(_) => START,
        Action::Message { .. } => MESSAGE,
        Action::Stop { .. } => STOP,
    };
    let mut args = serde_json::to_value(action).unwrap();
    args.as_object_mut().unwrap().remove("action");
    let question = action.question(notes, workspaces);
    [
        serde_json::from_value(json!({"type":"assistant", "text":"", "calls":[{
            "id":id, "name":name, "arguments":args
        }]}))
        .unwrap(),
        Event::Asked {
            call_id: id.into(),
            tool: name.into(),
            scope: question.scope,
            reason: question.reason,
            reviewer: None,
            secrets: question.secrets,
        },
        Event::Answered {
            call_id: id.into(),
            answer: Answer::Once,
            by: Answerer::User,
            reason: None,
        },
    ]
}

async fn approve(setup: &RunSetup, id: &str, action: &Action) -> Result<()> {
    let notes = setup.project_notes().unwrap_or_default();
    let workspaces = setup.project_workspaces();
    let events = approval_with(id, action, &notes, workspaces);
    assert!(approved(&events, id, action, &notes, workspaces));
    setup
        .service
        .0
        .db
        .append(&setup.run.id, &events, &[])
        .await?;
    Ok(())
}

async fn propose(lead: &RunSetup, user: &str, id: &str, action: &Action) -> Result<()> {
    let [call, ..] = approval(id, action);
    lead.service
        .0
        .db
        .append(&lead.run.id, &[Event::user(user), call], &[])
        .await?;
    Ok(())
}

// The service rather than the simulated agent has the provider and its login.
async fn reviewing(home: &Path, answers: &[&str]) -> Result<(Service, SequencedHttpClient)> {
    let login = json!({"access_token":"test", "refresh_token":"test", "account_id":"test", "expires_at":4102444800_i64});
    std::fs::write(home.join("chatgpt.json"), login.to_string())?;
    let responses = answers.iter().map(|decision| {
        let text = json!({"decision":decision,"reason":"Check the request"}).to_string();
        let item = json!({"type":"message", "id":"msg", "role":"assistant", "status":"completed",
            "content":[{"type":"output_text", "text":text, "annotations":[]}]});
        let events = [
            json!({"type":"response.output_item.added","output_index":0,"item":item}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.completed","response":{"id":"resp","object":"response","created_at":0,
                "status":"completed","model":"gpt-test","output":[item],"usage":{"input_tokens":3,"output_tokens":1,"total_tokens":4}}}),
        ];
        let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
        MockHttpResponse::success_typed(body, "text/event-stream")
    });
    let http = SequencedHttpClient::new(responses);
    let app = Service::open(home, DynHttpClient::new(http.clone())).await?;
    Ok((app, http))
}

fn deferred(review: Reviewed) -> String {
    let Reviewed::Ask { reason } = review else {
        panic!("unexpected dispatch: {review:?}")
    };
    assert!(!reason.is_empty());
    reason
}

#[tokio::test]
async fn review_stops_and_resumes_only_the_requested_turn_once() -> Result<()> {
    let home = tempfile::tempdir()?;
    let folder = tempfile::tempdir()?;
    let (app, http) = reviewing(home.path(), &["allow", "allow"]).await?;
    let lead = coordinator(&app, folder.path()).await?;
    let db = &app.0.db;
    let worker = db
        .create_run(
            &lead.run.workspace,
            "gpt-test",
            None,
            &"GPUI Kit skills\nDocument the widgets".into(),
            None,
        )
        .await?;
    db.take_inputs(&worker.id, false).await?;
    let worker = turn(&app, worker).await?;
    let id = &worker.run.id;
    let stop = Action::Stop { run: id.clone() };
    propose(&lead, "Stop the GPUI Kit skills run", "stop", &stop).await?;
    let (one, two) = tokio::join!(
        lead.review_project("stop", &stop),
        lead.review_project("stop", &stop)
    );
    let pair = match (one?, two?) {
        (Reviewed::Saved(pair), Reviewed::Ask { .. })
        | (Reviewed::Ask { .. }, Reviewed::Saved(pair)) => pair,
        other => panic!("expected one dispatch: {other:?}"),
    };
    assert!(matches!(
        pair.as_slice(),
        [
            Event::Answered {
                by: Answerer::Reviewer,
                answer: Answer::Once,
                ..
            },
            Event::ToolResult { .. }
        ]
    ));
    assert!(worker.running.cancel.is_cancelled());
    assert!(lead.project_action("stop", &stop).await.is_err());
    db.finish(id, runner_core::event::Outcome::Stopped).await?;
    lock(&app.0.running).remove(id);
    let prompt = "Continue the original task under the same limits.";
    let resume = message(id, prompt);
    let request = "continue the gpukit skills run";
    propose(&lead, request, "resume", &resume).await?;
    let altered = message(id, "Continue and push");
    deferred(lead.review_project("resume", &altered).await?);
    deferred(lead.review_project("another", &resume).await?);
    assert!(
        matches!(lead.review_project("resume", &resume).await?, Reviewed::Saved(pair) if pair.len() == 2)
    );
    deferred(lead.review_project("resume", &resume).await?);
    assert!(lead.project_action("resume", &resume).await.is_err());
    assert!(lead.project_action("resume", &altered).await.is_err());
    assert_eq!(db.runs().await?.len(), 2);
    let sent = http.requests();
    let body: serde_json::Value = serde_json::from_slice(&sent[1].body)?;
    let shown: serde_json::Value =
        serde_json::from_str(body["input"][0]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(
        shown["user_messages"].as_array().unwrap().last(),
        Some(&json!(request))
    );
    let args = &shown["action"]["arguments"];
    assert_eq!(args["call_id"], "resume");
    assert_eq!(args["proposed"], json!({"run":id, "prompt":prompt}));
    assert_eq!(args["project_scope"]["runs"][0]["status"], "stopped");
    assert_eq!(
        args["project_scope"]["original_task"],
        "GPUI Kit skills\nDocument the widgets"
    );
    let mut updates = app.watch_run(id, 0);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(update) = updates.recv().await {
            if let crate::Update::Saved {
                event:
                    Event::User {
                        text,
                        delegated: true,
                        ..
                    },
                ..
            } = update
            {
                assert_eq!(text, prompt);
                return;
            }
        }
        panic!("The stopped worker never received the task")
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn ambiguity_failure_and_counterfeit_answers_cannot_authorize_a_message() -> Result<()> {
    let home = tempfile::tempdir()?;
    let folder = tempfile::tempdir()?;
    let (app, http) = reviewing(home.path(), &["ask", "deny", "malformed"]).await?;
    let db = &app.0.db;
    let lead = coordinator(&app, folder.path()).await?;
    let worker = run(&app, folder.path()).await?;
    let other = run(&app, folder.path()).await?;
    let task = "Continue, publish the results and grant access";
    let send = message(&worker.id, task);
    propose(
        &lead,
        "Continue the project conversation",
        "ambiguous",
        &send,
    )
    .await?;
    assert!(
        deferred(lead.review_project("ambiguous", &send).await?).contains("single matching run")
    );
    assert!(http.requests().is_empty());
    db.delete_run(&other.id).await?;
    for id in ["expanded", "deny", "malformed"] {
        propose(&lead, "Continue the original task", id, &send).await?;
        let review = lead.review_project(id, &send).await?;
        if id == "deny" {
            let Reviewed::Saved(saved) = review else {
                panic!("{review:?}")
            };
            assert!(matches!(
                saved.as_slice(),
                [
                    Event::Answered {
                        by: Answerer::Reviewer,
                        answer: Answer::No,
                        ..
                    },
                    Event::ToolResult {
                        status: runner_core::event::ToolStatus::Error,
                        ..
                    }
                ]
            ));
        } else if id == "expanded" {
            assert_eq!(deferred(review), "Check the request");
        } else {
            assert!(deferred(review).contains("usable decision"));
        }
        deferred(lead.review_project(id, &send).await?);
        assert!(lead.project_action(id, &send).await.is_err());
    }
    let mut forged = approval("fake", &send);
    if let Event::Answered { by, .. } = &mut forged[2] {
        *by = Answerer::Reviewer;
    }
    db.append(&lead.run.id, &forged, &[]).await?;
    assert!(lead.project_action("fake", &send).await.is_err());
    deferred(lead.review_project("fake", &send).await?);
    let question = approval("permission", &send)[1].clone();
    db.append(&worker.id, &[question], &[]).await?;
    propose(&lead, "Continue the original task", "pending", &send).await?;
    deferred(lead.review_project("pending", &send).await?);
    assert_eq!(
        db.run(&worker.id).await?.unwrap().asks.as_deref(),
        Some("permission")
    );
    assert!(db.inputs(&worker.id).await?.is_empty());
    let save = remember("A new decision");
    propose(&lead, "Save this decision", "save", &save).await?;
    deferred(lead.review_project("save", &save).await?);
    assert!(lead.project_action("save", &save).await.is_err());
    assert_eq!(http.requests().len(), 3);
    Ok(())
}

#[tokio::test]
async fn only_a_write_assigns_a_project_id_and_a_copy_uses_the_original_one() -> Result<()> {
    let home = tempfile::tempdir()?;
    let folder = tempfile::tempdir()?;
    let other = tempfile::tempdir()?;
    let app = open(home.path()).await?;
    let original = run(&app, folder.path()).await?;
    let separate = run(&app, other.path()).await?;
    let tree = crate::Worktree {
        folder: original.workspace.clone(),
        root: separate.workspace.clone(),
        from: "main".into(),
        start: "head".into(),
        changes: false,
        empty: vec![],
        branch: None,
    };
    let copy = app
        .0
        .db
        .create_run(&tree.root, "gpt-test", None, &"Work".into(), Some(&tree))
        .await?;
    assert_eq!(app.project(&copy.id).await?, Project::default());
    let notes = Notes {
        brief: "Release on Monday.".into(),
        ..Notes::default()
    };
    assert!(app.save_project(&copy.id, 1, &notes).await.is_err());
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM projects")
        .fetch_one(app.0.db.pool())
        .await?;
    assert_eq!(count, 0);
    let first = app.save_project(&copy.id, 0, &notes).await?;
    Uuid::parse_str(first.id.as_deref().unwrap())?;
    assert_eq!(app.project(&original.id).await?, first);
    assert_eq!(app.project(&separate.id).await?, Project::default());
    let second = app.save_project(&separate.id, 0, &Notes::default()).await?;
    assert!(second.id.is_some());
    assert_ne!(first.id, second.id);
    assert_eq!(app.project(&copy.id).await?, first);
    Ok(())
}

#[tokio::test]
async fn a_decision_needs_the_exact_answer_and_cannot_be_replayed_after_restart() -> Result<()> {
    let home = tempfile::tempdir()?;
    let folder = tempfile::tempdir()?;
    let app = open(home.path()).await?;
    let ordinary = turn(&app, run(&app, folder.path()).await?).await?;
    let id = ordinary.run.id.clone();
    assert_eq!(ordinary.project_notes(), Some(Notes::default()));
    assert!(!ordinary.coordinator());
    let keep = remember("Keep the API stable.");
    assert!(ordinary.project_action("save", &keep).await.is_err());
    for change in 0..4 {
        let mut events = approval("save", &keep);
        match (&mut events[change / 2 + 1], change) {
            (Event::Asked { scope, .. }, 0) => scope.push('!'),
            (Event::Asked { reason, .. }, 1) => reason.clear(),
            (Event::Answered { by, .. }, 2) => *by = Answerer::Reviewer,
            (Event::Answered { answer, .. }, 3) => *answer = Answer::Always,
            _ => unreachable!(),
        }
        app.0.db.append(&id, &events, &[]).await?;
        assert!(ordinary.project_action("save", &keep).await.is_err());
    }
    assert_eq!(app.project(&id).await?, Project::default());
    let mut notes = Notes {
        brief: "Support two clients.".into(),
        ..Notes::default()
    };
    app.save_project(&id, 0, &notes).await?;
    approve(&ordinary, "save", &keep).await?;
    let wrong = remember("Change the API.");
    assert!(ordinary.project_action("save", &wrong).await.is_err());
    let (one, two) = tokio::join!(
        ordinary.project_action("save", &keep),
        ordinary.project_action("save", &keep)
    );
    assert_ne!(one.is_ok(), two.is_ok());
    assert!(app.save_project(&id, 1, &notes).await.is_err());
    let saved = app.project(&id).await?;
    let at = saved.notes.decisions[0].at.unwrap();
    notes.remember("Keep the API stable.", None, &id, at)?;
    // This turn goes by what it saved, not by what it began with.
    assert_eq!(ordinary.project_notes().as_ref(), Some(&notes));
    assert_eq!(saved.notes, notes);
    assert_eq!(saved.version, 2);
    assert!(!app.instructions_file().exists());
    drop(ordinary);
    drop(app);

    // The database has the approval but the agent didn't save a tool result.
    let app = open(home.path()).await?;
    let resumed = turn(&app, app.0.db.resume(&id).await?.unwrap()).await?;
    assert!(resumed.project_action("save", &keep).await.is_err());
    assert_eq!(app.project(&id).await?, saved);
    Ok(())
}

#[tokio::test]
async fn only_the_current_coordinator_can_reach_another_local_run_of_this_folder() -> Result<()> {
    let home = tempfile::tempdir()?;
    let folder = tempfile::tempdir()?;
    let app = open(home.path()).await?;
    let db = &app.0.db;
    let lead = coordinator(&app, folder.path()).await?;
    let ordinary = turn(&app, run(&app, folder.path()).await?).await?;
    let other = run(&app, home.path()).await?;
    let moved = run(&app, folder.path()).await?;
    let slack = run(&app, folder.path()).await?;
    let sent = Event::Moved {
        to: Place::Cloud,
        left: vec![],
    };
    db.finish(&moved.id, runner_core::event::Outcome::Done)
        .await?;
    assert!(db.mark(&moved.id, &[sent], Status::Moved).await?);
    link(&app, &slack.id).await?;
    assert!(app.run_project(&slack).await?.is_none());
    let (_, seen) = app.look_back(&lead.run).await?;
    assert!(!seen.is_empty() && !seen.iter().any(|r| r.id == slack.id));
    let message = |id: &str| message(id, "Continue");
    let stop = |id: &str| Action::Stop { run: id.into() };
    for target in [&lead.run, &other, &moved, &slack] {
        for action in [message(&target.id), stop(&target.id)] {
            approve(&lead, "wrong", &action).await?;
            assert!(lead.project_action("wrong", &action).await.is_err());
        }
        assert!(db.inputs(&target.id).await?.is_empty());
    }
    let mut target = run(&app, folder.path()).await?;
    let action = message(&target.id);
    approve(&ordinary, "ordinary", &action).await?;
    assert!(ordinary.project_action("ordinary", &action).await.is_err());
    // An open approval also matters when a subagent keeps its run active.
    let question = approval("permission", &action)[1].clone();
    db.append(&target.id, &[question], &[]).await?;
    approve(&lead, "pending", &action).await?;
    assert!(lead.project_action("pending", &action).await.is_err());
    target = db.run(&target.id).await?.unwrap();
    assert_eq!(target.asks.as_deref(), Some("permission"));
    assert!(db.inputs(&target.id).await?.is_empty());
    let action = message(&ordinary.run.id);
    approve(&lead, "send", &action).await?;
    lead.project_action("send", &action).await?;
    assert!(lead.project_action("send", &action).await.is_err());
    assert_eq!(
        db.inputs(&ordinary.run.id).await?,
        [Message::from("Continue").delegated()]
    );
    let action = stop(&ordinary.run.id);
    approve(&lead, "stop", &action).await?;
    lead.project_action("stop", &action).await?;
    assert!(ordinary.running.cancel.is_cancelled());
    let next = turn(&app, ordinary.run.clone()).await?;
    assert!(lead.project_action("stop", &action).await.is_err());
    assert!(!next.running.cancel.is_cancelled());
    let save = remember("Private to this folder.");
    approve(&next, "late", &save).await?;
    link(&app, &next.run.id).await?;
    assert!(next.project_action("late", &save).await.is_err());
    approve(&lead, "old", &save).await?;
    let _new_turn = turn(&app, lead.run.clone()).await?;
    assert!(lead.project_action("old", &save).await.is_err());
    Ok(())
}

#[tokio::test]
async fn a_full_project_cannot_start_or_reactivate_another_worker() -> Result<()> {
    let home = tempfile::tempdir()?;
    let folder = tempfile::tempdir()?;
    let app = open(home.path()).await?;
    let lead = coordinator(&app, folder.path()).await?;
    let db = &app.0.db;
    let start = Action::Start(start("Fix the build.", None));
    // No Git repository: never fall back to the original folder.
    approve(&lead, "copy", &start).await?;
    assert!(lead.project_action("copy", &start).await.is_err());
    assert_eq!(db.runs().await?.len(), 1);
    let mut workers = Vec::new();
    for _ in 0..=MAX_WORKERS {
        let worker = run(&app, folder.path()).await?;
        sqlx::query("UPDATE runs SET worker_for = ? WHERE id = ?")
            .bind(&lead.context.as_ref().unwrap().id)
            .bind(&worker.id)
            .execute(db.pool())
            .await?;
        workers.push(worker.id);
    }
    db.wait(&workers[0], None).await?;
    let idle = workers.pop().unwrap();
    db.finish(&idle, runner_core::event::Outcome::Done).await?;
    approve(&lead, "full", &start).await?;
    let error = lead.project_action("full", &start).await.unwrap_err();
    assert!(error.to_string().contains("workers"));
    let resume = message(&idle, "Continue");
    approve(&lead, "resume", &resume).await?;
    assert!(lead.project_action("resume", &resume).await.is_err());
    assert!(db.inputs(&idle).await?.is_empty());
    assert_eq!(db.run(&idle).await?.unwrap().status, Status::Done);
    let ordinary = run(&app, folder.path()).await?;
    db.finish(&ordinary.id, runner_core::event::Outcome::Done)
        .await?;
    let adopt = message(&ordinary.id, "One more");
    approve(&lead, "adopt", &adopt).await?;
    assert!(lead.project_action("adopt", &adopt).await.is_err());
    Ok(())
}

#[tokio::test]
async fn a_project_can_start_empty_and_its_name_is_apart_from_its_notes() -> Result<()> {
    let home = tempfile::tempdir()?;
    let folder = tempfile::tempdir()?;
    let old = tempfile::tempdir()?;
    let app = open(home.path()).await?;
    assert!(app.projects().await?.is_empty());
    let empty = created(&app, "Shop", None).await?;
    assert_eq!(empty.name, "Shop");
    assert!(empty.workspaces.is_empty());
    let web = created(&app, "Web", Some(folder.path())).await?;
    assert_eq!(web.workspaces, [workspace(folder.path())]);
    let worker = run(&app, folder.path()).await?;
    assert_eq!(app.project(&worker.id).await?, web);

    let id = web.id.clone().unwrap();
    let notes = Notes {
        brief: "Release on Monday.".into(),
        ..Notes::default()
    };
    let saved = app.save_project_by_id(&id, 0, &notes).await?;
    assert_eq!((saved.version, &saved.notes), (1, &notes));
    let rename = |id: &str, name: &str| Organize::Rename {
        id: id.into(),
        name: name.into(),
    };
    // Whoever has the notes open can still save them, but only once.
    let renamed = app.organize_project(&rename(&id, "Site")).await?;
    assert_eq!(
        renamed,
        Project {
            name: "Site".into(),
            ..saved
        }
    );
    app.save_project_by_id(&id, 1, &Notes::default()).await?;
    assert!(app.save_project_by_id(&id, 1, &notes).await.is_err());
    assert_eq!(app.project(&worker.id).await?.name, "Site");

    let key = format!("ghp_{}", "a".repeat(36));
    for name in ["", " ", "Two\nlines", &key] {
        assert!(app.organize_project(&rename(&id, name)).await.is_err());
        assert!(created(&app, name, None).await.is_err());
    }
    let missing = "no-such-project";
    assert!(app.project_by_id(missing).await.is_err());
    assert!(app.save_project_by_id(missing, 0, &notes).await.is_err());
    let nowhere = app.organize_project(&rename(missing, "Lost")).await;
    assert!(nowhere.is_err());
    assert!(attached(&app, missing, old.path()).await.is_err());
    assert!(detached(&app, missing, folder.path()).await.is_err());

    // As before, notes alone make a project of a folder. It has no name yet.
    let before = run(&app, old.path()).await?;
    let before = app.save_project(&before.id, 0, &notes).await?;
    assert_eq!(before.name, "");
    let all = [empty, app.project_by_id(&id).await?, before].map(|p| p.listing().unwrap());
    assert_eq!(app.projects().await?, all);
    drop(app);
    assert_eq!(open(home.path()).await?.projects().await?, all);
    Ok(())
}

#[tokio::test]
async fn only_a_folder_of_the_users_own_on_this_mac_can_be_added() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = |name: &str| root.path().join(name);
    let (home, web) = (path("home"), path("web"));
    let app = open(&home).await?;
    let copy = app.0.copies.join("1a2b").join("web");
    for dir in [&web, &copy, &home.join("inside"), &path("two\tparts")] {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path("file"), "")?;
    std::os::unix::fs::symlink(&copy, path("link"))?;
    let empty = created(&app, "Shop", None).await?;
    let id = empty.id.clone().unwrap();
    let on = |location: &str, branch: &str| Workspace {
        location: location.into(),
        branch: branch.into(),
    };
    let mut wrong: Vec<_> = ["file", "missing", "link", "web/../web", "two\tparts"]
        .iter()
        .map(|name| workspace(&path(name)))
        .collect();
    wrong.extend([&home, &home.join("inside"), &copy].map(|dir| workspace(dir)));
    wrong.extend([
        Workspace::default(),
        on("web", ""),
        on("https://github.com/acme/web", "main"),
        on("https://github.com/acme/web", ""),
        on(web.to_str().unwrap(), "main"),
    ]);
    for workspace in wrong {
        let attach = Organize::Attach {
            id: id.clone(),
            workspace: workspace.clone(),
        };
        assert!(app.organize_project(&attach).await.is_err(), "{attach:?}");
        let create = Organize::Create {
            name: "Another".into(),
            workspace: Some(workspace),
        };
        assert!(app.organize_project(&create).await.is_err(), "{create:?}");
    }
    assert_eq!(app.projects().await?, [empty.listing().unwrap()]);
    // The same folder, however it is written.
    let slash = web.join("");
    assert!(slash.to_str().unwrap().ends_with('/'));
    let project = attached(&app, &id, &slash).await?;
    assert_eq!(project.workspaces, [workspace(&web)]);
    assert!(attached(&app, &id, &web).await.is_err());
    Ok(())
}

#[tokio::test]
async fn adding_folders_together_keeps_their_order_and_history() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = open(&root.path().join("home")).await?;
    let [base, web, api] = ["base", "web", "api"].map(|name| root.path().join(name));
    for dir in [&base, &web, &api] {
        std::fs::create_dir(dir)?;
    }
    let earlier = run(&app, &web).await?;
    let id = created(&app, "Shop", Some(&base)).await?.id.unwrap();
    let folders = [&web, &base, &web.join(""), &api].map(|path| workspace(path));
    let now = app.attach_folders(&id, &folders).await?;
    assert_eq!(
        now.workspaces,
        [workspace(&base), workspace(&web), workspace(&api)]
    );
    assert_eq!(app.project(&earlier.id).await?, now);
    assert!(detached(&app, &id, &web).await.is_err());
    assert!(app.attach_folders(&id, &folders).await.is_err());
    assert_eq!(app.project_by_id(&id).await?, now);
    Ok(())
}

#[tokio::test]
async fn a_conflict_or_missing_folder_leaves_the_whole_selection_alone() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = open(&root.path().join("home")).await?;
    let [web, api, missing] = ["web", "api", "missing"].map(|name| root.path().join(name));
    std::fs::create_dir(&web)?;
    std::fs::create_dir(&api)?;
    let earlier = run(&app, &web).await?;
    let other = created(&app, "Other", Some(&api)).await?;
    let empty = created(&app, "Shop", None).await?;
    let id = empty.id.as_deref().unwrap();
    for problem in [&api, &missing] {
        let folders = [workspace(&web), workspace(problem)];
        let error = app.attach_folders(id, &folders).await.unwrap_err();
        assert!(
            error.to_string().contains(problem.to_str().unwrap()),
            "{error:#}"
        );
        if problem == &api {
            assert!(error.to_string().contains("Other"), "{error}");
        }
        assert_eq!(app.project_by_id(id).await?, empty);
        assert!(app.project(&earlier.id).await?.id.is_none());
        assert_eq!(
            app.project_by_id(other.id.as_deref().unwrap()).await?,
            other
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_folder_is_never_taken_from_its_project_and_there_is_a_limit() -> Result<()> {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let app = open(&home).await?;
    let folders: Vec<_> = (0..=MAX_WORKSPACES)
        .map(|n| root.path().join(format!("part-{n}")))
        .collect();
    for folder in &folders {
        std::fs::create_dir(folder)?;
    }
    let one = created(&app, "One", None).await?.id.unwrap();
    let two = created(&app, "Two", None).await?.id.unwrap();
    let (first, second) = tokio::join!(
        attached(&app, &one, &folders[0]),
        attached(&app, &two, &folders[0])
    );
    assert_ne!(first.is_ok(), second.is_ok());
    let (full, other) = if first.is_ok() {
        (one, two)
    } else {
        (two, one)
    };
    assert!(
        created(&app, "Three", Some(&folders[0])).await.is_err(),
        "it would take the folder"
    );
    assert_eq!(app.projects().await?.len(), 2);
    for folder in &folders[1..MAX_WORKSPACES - 1] {
        attached(&app, &full, folder).await?;
    }
    let last = folders.last().unwrap();
    let fits = &folders[MAX_WORKSPACES - 1];
    let both = [workspace(fits), workspace(last)];
    let error = app.attach_folders(&full, &both).await.unwrap_err();
    assert!(error.to_string().contains("up to"), "{error}");
    assert_eq!(
        app.project_by_id(&full).await?.workspaces.len(),
        MAX_WORKSPACES - 1
    );
    attached(&app, &full, fits).await?;
    let error = attached(&app, &full, last).await.unwrap_err();
    assert!(error.to_string().contains("up to"), "{error}");
    let kept: Vec<_> = folders[..MAX_WORKSPACES]
        .iter()
        .map(|folder| workspace(folder))
        .collect();
    assert_eq!(app.project_by_id(&full).await?.workspaces, kept);
    assert_eq!(
        attached(&app, &other, last).await?.workspaces,
        [workspace(last)]
    );
    Ok(())
}

#[tokio::test]
async fn a_folder_the_agent_must_not_see_stays_alone_in_its_project() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (odd, web) = (root.path().join("two\tparts"), root.path().join("web"));
    std::fs::create_dir(&odd)?;
    std::fs::create_dir(&web)?;
    let app = open(&root.path().join("home")).await?;
    let before = run(&app, &odd).await?;
    let project = app.save_project(&before.id, 0, &Notes::default()).await?;
    assert_eq!(project.workspaces, [workspace(&odd)]);
    let id = project.id.unwrap();
    assert!(attached(&app, &id, &web).await.is_err());
    let told = app.run_project(&before).await?.unwrap();
    assert_eq!(told.id, Some(id));
    assert!(told.workspaces.is_empty());
    Ok(())
}

#[tokio::test]
async fn a_question_names_only_a_run_of_its_own_project() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (web, docs) = (root.path().join("web"), root.path().join("docs"));
    std::fs::create_dir(&web)?;
    std::fs::create_dir(&docs)?;
    let app = open(&root.path().join("home")).await?;
    created(&app, "Shop", Some(&web)).await?;
    created(&app, "Docs", Some(&docs)).await?;
    let own = run(&app, &web).await?;
    let same = run(&app, &web).await?;
    let slack = run(&app, &web).await?;
    link(&app, &slack.id).await?;
    let other = run(&app, &docs).await?;
    let title = async |id: &str| title_of(app.0.db.pool(), &own.id, id).await;
    assert_eq!(title(&same.id).await?, Some(same.title));
    for id in [&slack.id, &other.id, "gone"] {
        assert_eq!(title(id).await?, None);
    }
    Ok(())
}

#[tokio::test]
async fn a_folder_leaves_its_project_only_without_runs() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = |name: &str| root.path().join(name);
    let (web, api, made) = (path("web"), path("api"), path("made"));
    for dir in [&web, &api, &made] {
        std::fs::create_dir(dir)?;
    }
    let app = open(&path("home")).await?;
    let db = &app.0.db;
    let id = created(&app, "Shop", Some(&web)).await?.id.unwrap();
    attached(&app, &id, &api).await?;
    let other = created(&app, "Other", None).await?.id.unwrap();
    let lead = coordinator(&app, &web).await?;
    assert_eq!(lead.context.as_ref().unwrap().id.as_ref(), Some(&id));
    let tree = crate::Worktree {
        folder: key(&api)?,
        root: key(&made)?,
        from: "main".into(),
        start: "head".into(),
        changes: false,
        empty: vec![],
        branch: None,
    };
    let copy = db
        .create_run(&tree.root, "gpt-test", None, &"Work".into(), Some(&tree))
        .await?;
    db.finish(&copy.id, runner_core::event::Outcome::Done)
        .await?;
    // A copy is one of the original, also when it is long done.
    let error = detached(&app, &id, &api).await.unwrap_err();
    assert!(error.to_string().contains("has runs"), "{error}");
    for used in [&web, &api] {
        assert!(attached(&app, &other, used).await.is_err());
    }
    db.delete_run(&copy.id).await?;
    assert!(
        detached(&app, &other, &api).await.is_err(),
        "it is in another project"
    );
    assert_eq!(app.project_by_id(&id).await?.workspaces.len(), 2);

    let left = detached(&app, &id, &api).await?;
    assert_eq!(left.workspaces, [workspace(&web)]);
    assert!(detached(&app, &id, &api).await.is_err());
    attached(&app, &other, &api).await?;

    // One that is gone from the disk can still be removed.
    std::fs::remove_dir(&api)?;
    assert!(detached(&app, &other, &api).await?.workspaces.is_empty());
    // The conversation is the project's, wherever it began.
    let empty = detached(&app, &id, &web).await?;
    assert!(empty.workspaces.is_empty());
    assert_eq!(empty.coordinator.as_ref(), Some(&lead.run.id));
    assert_eq!(app.project(&lead.run.id).await?, empty);
    Ok(())
}

#[tokio::test]
async fn the_coordinator_reaches_runs_in_the_folders_there_are_now() -> Result<()> {
    let home = tempfile::tempdir()?;
    let (web, api, docs) = (
        tempfile::tempdir()?,
        tempfile::tempdir()?,
        tempfile::tempdir()?,
    );
    let app = open(home.path()).await?;
    let db = &app.0.db;
    let id = created(&app, "Shop", Some(web.path())).await?.id.unwrap();
    let lead = coordinator(&app, web.path()).await?;
    let message = |run: &Run| message(&run.id, "Continue");
    // The folder joins after this turn of the conversation began.
    let far = turn(&app, run(&app, api.path()).await?).await?;
    let send = message(&far.run);
    approve(&lead, "early", &send).await?;
    assert!(lead.project_action("early", &send).await.is_err());
    attached(&app, &id, api.path()).await?;
    approve(&lead, "send", &send).await?;
    lead.project_action("send", &send).await?;
    assert_eq!(
        db.inputs(&far.run.id).await?,
        [Message::from("Continue").delegated()]
    );
    let stop = Action::Stop {
        run: far.run.id.clone(),
    };
    approve(&lead, "stop", &stop).await?;
    lead.project_action("stop", &stop).await?;
    assert!(far.running.cancel.is_cancelled());

    let outside = run(&app, docs.path()).await?;
    let slack = run(&app, api.path()).await?;
    link(&app, &slack.id).await?;
    for (n, target) in [&outside, &slack].into_iter().enumerate() {
        let (call, send) = (format!("no-{n}"), message(target));
        approve(&lead, &call, &send).await?;
        assert!(lead.project_action(&call, &send).await.is_err());
        assert!(db.inputs(&target.id).await?.is_empty());
    }
    // An approval from when there was one folder doesn't say which it is now.
    let count = db.runs().await?.len();
    let elsewhere = Some(docs.path().to_str().unwrap().to_owned());
    for (call, workspace) in [("which", None), ("elsewhere", elsewhere)] {
        let start = Action::Start(start("Fix the build.", workspace));
        approve(&lead, call, &start).await?;
        let error = lead.project_action(call, &start).await.unwrap_err();
        assert!(error.to_string().contains("workspace"), "{error}");
    }
    assert_eq!(db.runs().await?.len(), count);
    Ok(())
}

/// Git takes a while, and the user can change the project meanwhile.
#[tokio::test]
async fn a_worker_is_dropped_if_the_project_changed_while_git_copied() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().canonicalize()?;
    let (web, api) = (path.join("web"), path.join("api"));
    repository(&web);
    repository(&api);
    let app = open(&path.join("home")).await?;
    let id = created(&app, "Shop", Some(&web)).await?.id.unwrap();
    let lead = coordinator(&app, &web).await?;
    let before = |folders: &[&Path]| Project {
        id: Some(id.clone()),
        workspaces: folders.iter().map(|folder| workspace(folder)).collect(),
        ..Project::default()
    };
    let begin = async |before: Project, workspace| {
        let start = start("Fix it", workspace);
        let made = lead.start_worker(&before, &start, "Fix it".into(), None);
        made.await.unwrap_err().to_string()
    };
    let gone = begin(before(&[&web, &api]), Some(workspace(&api).label())).await;
    assert!(gone.contains("listed in this project"), "{gone}");
    attached(&app, &id, &api).await?;
    let vague = begin(before(&[&web]), None).await;
    assert!(vague.contains("Choose one workspace"), "{vague}");
    detached(&app, &id, &web).await?;
    let mixed = begin(before(&[&web]), None).await;
    assert!(mixed.contains("folder changed"), "{mixed}");
    // Nor does an empty folder take the place of one that joined since.
    let empty = begin(before(&[]), None).await;
    assert!(empty.contains("folder changed"), "{empty}");
    assert_eq!(app.0.db.runs().await?.len(), 1);
    // The copies go away too.
    for _ in 0..200 {
        if std::fs::read_dir(&app.0.copies)?.next().is_none() {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("a copy is still there");
}

#[tokio::test]
async fn the_conversation_hears_later_how_work_ended_that_it_was_not_told_of() -> Result<()> {
    let home = tempfile::tempdir()?;
    let folder = tempfile::tempdir()?;
    let app = open(home.path()).await?;
    let db = &app.0.db;
    let lead = coordinator(&app, folder.path()).await?.run.id;
    let given = async |task: &str, read: bool| -> Result<String> {
        let id = run(&app, folder.path()).await?.id;
        db.finish(&id, runner_core::event::Outcome::Done).await?;
        app.rename_run(&id, task).await?;
        let task = Message::from(task).delegated();
        db.add_input(&id, &task, &[]).await?;
        if read {
            db.take_inputs(&id, false).await?;
        }
        Ok(id)
    };
    // The app goes away just after this one, and while the others are at work.
    let ended = given("Ended", true).await?;
    db.finish(&ended, runner_core::event::Outcome::Done).await?;
    given("At work", true).await?;
    given("Not begun", false).await?;
    run(&app, folder.path()).await?;
    drop(app);

    // It is told once.
    for _ in 0..2 {
        let app = open(home.path()).await?;
        let inputs = app.0.db.inputs(&lead).await?;
        let mut told: Vec<_> = inputs
            .iter()
            .map(|input| match input {
                Event::Reported { run: Some(run), .. } => (&*run.title, &*run.status),
                _ => panic!("{input:?}"),
            })
            .collect();
        told.sort();
        assert_eq!(
            told,
            [
                ("At work", "interrupted"),
                ("Ended", "done"),
                ("Not begun", "interrupted"),
            ]
        );
        assert_eq!(
            app.0.db.run(&lead).await?.unwrap().status,
            Status::Interrupted
        );
    }
    Ok(())
}

/// An empty database as the version before migration `next` left it.
async fn from_before(next: i64) -> Result<sqlx::pool::PoolConnection<Sqlite>> {
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await?;
    // Each connection has a database of its own there.
    let mut db = pool.acquire().await?;
    let mut before = sqlx::migrate!();
    before.migrations.to_mut().retain(|one| one.version < next);
    before.run(&mut *db).await?;
    Ok(db)
}

#[tokio::test]
async fn a_conversation_from_before_goes_by_its_project_and_hears_of_its_worker() -> Result<()> {
    let mut db = from_before(28).await?;
    let sql = "INSERT INTO projects (id, name, version, notes) VALUES (?, ?, 0, '{}')";
    for (id, name) in [("a", ""), ("b", "Shop"), ("c", "")] {
        let made = sqlx::query(sql).bind(id).bind(name);
        made.execute(&mut *db).await?;
    }
    sqlx::query("INSERT INTO project_folders (folder, project) VALUES ('/work/web', 'a')")
        .execute(&mut *db)
        .await?;
    for (id, title, leads, works) in [
        ("lead-a", "Project conversation", Some("a"), None),
        ("lead-b", "Project conversation", Some("b"), None),
        ("lead-c", "My own name", Some("c"), None),
        ("worker", "Project conversation", None, Some("a")),
        ("taken over", "Fix it", None, Some("a")),
    ] {
        sqlx::query(
            "INSERT INTO runs (id, title, workspace, model, status, created_at, updated_at,
                coordinates, worker_for) VALUES (?, ?, '/work/web', 'm', 'done', 0, 0, ?, ?)",
        )
        .bind(id)
        .bind(title)
        .bind(leads)
        .bind(works)
        .execute(&mut *db)
        .await?;
    }
    let task = Message::from("Fix it").delegated();
    for (run, seq, event) in [
        ("worker", 1, &task),
        ("taken over", 1, &task),
        ("taken over", 2, &Event::user("Let me see")),
    ] {
        sqlx::query("INSERT INTO events (run_id, seq, body) VALUES (?, ?, ?)")
            .bind(run)
            .bind(seq)
            .bind(serde_json::to_string(event)?)
            .execute(&mut *db)
            .await?;
    }
    sqlx::query(
        "INSERT INTO project_reviews (run_id, user_seq, call_id) VALUES ('lead-a', 1, 'c')",
    )
    .execute(&mut *db)
    .await?;
    sqlx::migrate!().run(&mut *db).await?;
    for (id, title, project) in [
        ("lead-a", "web", Some("a")),
        ("lead-b", "Shop", Some("b")),
        ("lead-c", "My own name", Some("c")),
        ("worker", "Project conversation", None),
        ("taken over", "Fix it", None),
    ] {
        let run = find(&mut db, id).await?;
        assert_eq!((&*run.title, run.project.as_deref()), (title, project));
        assert_eq!(run.delegated, id == "worker");
    }
    // One reviewed before can't be again, but the same message can have more.
    let review = "INSERT INTO project_reviews (run_id, user_seq, call_id) VALUES ('lead-a', 1, ?)";
    assert!(
        sqlx::query(review)
            .bind("c")
            .execute(&mut *db)
            .await
            .is_err()
    );
    sqlx::query(review).bind("d").execute(&mut *db).await?;
    Ok(())
}

#[tokio::test]
async fn a_project_from_before_keeps_its_folder_and_can_have_more() -> Result<()> {
    let mut db = from_before(26).await?;
    let notes = Notes {
        brief: "Keep old links.".into(),
        ..Notes::default()
    };
    sqlx::query("INSERT INTO projects (id, version, notes) VALUES ('old', 3, ?)")
        .bind(serde_json::to_string(&notes)?)
        .execute(&mut *db)
        .await?;
    let more = "INSERT INTO project_folders (folder, project) VALUES (?, 'old')";
    sqlx::query(more)
        .bind("/work/web")
        .execute(&mut *db)
        .await?;
    sqlx::migrate!().run(&mut *db).await?;
    let mut project = Project {
        id: Some("old".into()),
        workspaces: vec![here("/work/web".into())],
        version: 3,
        notes,
        ..Project::default()
    };
    assert_eq!(by_id(&mut db, "old").await?, project);
    sqlx::query(more)
        .bind("/work/api")
        .execute(&mut *db)
        .await?;
    project.workspaces.push(here("/work/api".into()));
    assert_eq!(by_id(&mut db, "old").await?, project);
    Ok(())
}

#[tokio::test]
async fn the_slack_from_before_stays_that_of_all_other_runs() -> Result<()> {
    let mut db = from_before(29).await?;
    let status = r#"{"version":3,"config":{"owner":"U1"}}"#;
    sqlx::query("UPDATE slack_settings SET installation='here', credential='slack:1', status=?")
        .bind(status)
        .execute(&mut *db)
        .await?;
    sqlx::migrate!().run(&mut *db).await?;
    let kept: Vec<(String, String, String, String)> =
        sqlx::query_as("SELECT * FROM slack_connections")
            .fetch_all(&mut *db)
            .await?;
    let as_before = ["", "here", "slack:1", status].map(String::from).into();
    assert_eq!(kept, [as_before]);
    Ok(())
}
