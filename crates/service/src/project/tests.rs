//! At the store boundary, including retries a model wouldn't normally make.

use rig_core::http_client::DynHttpClient;
use rig_core::test_utils::SequencedHttpClient;
use runner_core::event::{Answer, Answerer, Event, Place};
use runner_core::project::{MESSAGE, REMEMBER, START, STOP};
use serde_json::json;

use super::*;

async fn open(home: &Path) -> Result<Service> {
    let http = DynHttpClient::new(SequencedHttpClient::default());
    Service::open(home, http).await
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
    Ok(RunSetup {
        service: app.clone(),
        context: app.run_project(&run).await?,
        run,
        running,
    })
}

async fn coordinator(app: &Service, path: &Path) -> Result<RunSetup> {
    let mut run = run(app, path).await?;
    let mut tx = app.0.db.pool().begin_with("BEGIN IMMEDIATE").await?;
    let id = project_id(&mut tx, &run.workspace).await?;
    sqlx::query("UPDATE runs SET coordinates = ? WHERE id = ?")
        .bind(id)
        .bind(&run.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    run.coordinator = true;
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

fn approval(id: &str, action: &Action) -> [Event; 3] {
    let name = match action {
        Action::Remember { .. } => REMEMBER,
        Action::Start { .. } => START,
        Action::Message { .. } => MESSAGE,
        Action::Stop { .. } => STOP,
    };
    let mut args = serde_json::to_value(action).unwrap();
    args.as_object_mut().unwrap().remove("action");
    let question = action.question();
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
    let events = approval(id, action);
    assert!(approved(&events, id, action));
    setup
        .service
        .0
        .db
        .append(&setup.run.id, &events, &[])
        .await?;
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
    assert_eq!(ordinary.project_notes(), Some(&Notes::default()));
    assert!(!ordinary.coordinator());
    let remember = Action::Remember {
        text: "Keep the API stable.".into(),
    };
    assert!(ordinary.project_action("save", &remember).await.is_err());
    for change in 0..4 {
        let mut events = approval("save", &remember);
        match (&mut events[change / 2 + 1], change) {
            (Event::Asked { scope, .. }, 0) => scope.push('!'),
            (Event::Asked { reason, .. }, 1) => reason.clear(),
            (Event::Answered { by, .. }, 2) => *by = Answerer::Reviewer,
            (Event::Answered { answer, .. }, 3) => *answer = Answer::Always,
            _ => unreachable!(),
        }
        app.0.db.append(&id, &events, &[]).await?;
        assert!(ordinary.project_action("save", &remember).await.is_err());
    }
    assert_eq!(app.project(&id).await?, Project::default());
    let mut notes = Notes {
        brief: "Support two clients.".into(),
        ..Notes::default()
    };
    app.save_project(&id, 0, &notes).await?;
    approve(&ordinary, "save", &remember).await?;
    let wrong = Action::Remember {
        text: "Change the API.".into(),
    };
    assert!(ordinary.project_action("save", &wrong).await.is_err());
    let (one, two) = tokio::join!(
        ordinary.project_action("save", &remember),
        ordinary.project_action("save", &remember)
    );
    assert_ne!(one.is_ok(), two.is_ok());
    assert!(app.save_project(&id, 1, &notes).await.is_err());
    notes.remember("Keep the API stable.", &id)?;
    let saved = app.project(&id).await?;
    assert_eq!(saved.notes, notes);
    assert_eq!(saved.version, 2);
    assert!(!app.instructions_file().exists());
    drop(ordinary);
    drop(app);

    // The database has the approval but the agent didn't save a tool result.
    let app = open(home.path()).await?;
    let resumed = turn(&app, app.0.db.resume(&id).await?.unwrap()).await?;
    assert!(resumed.project_action("save", &remember).await.is_err());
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
    assert!(db.for_look_back(&slack.id).await?.is_empty());
    assert!(
        !db.for_look_back(&lead.run.id)
            .await?
            .iter()
            .any(|r| r.id == slack.id)
    );
    let message = |id: &str| Action::Message {
        run: id.into(),
        prompt: "Continue".into(),
    };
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
        [Event::user("Continue")]
    );
    let action = stop(&ordinary.run.id);
    approve(&lead, "stop", &action).await?;
    lead.project_action("stop", &action).await?;
    assert!(ordinary.running.cancel.is_cancelled());
    let next = turn(&app, ordinary.run.clone()).await?;
    assert!(lead.project_action("stop", &action).await.is_err());
    assert!(!next.running.cancel.is_cancelled());
    let save = Action::Remember {
        text: "Private to this folder.".into(),
    };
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
    let start = Action::Start {
        prompt: "Fix the build.".into(),
    };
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
    let message = Action::Message {
        run: idle.clone(),
        prompt: "Continue".into(),
    };
    approve(&lead, "resume", &message).await?;
    assert!(lead.project_action("resume", &message).await.is_err());
    assert!(db.inputs(&idle).await?.is_empty());
    assert_eq!(db.run(&idle).await?.unwrap().status, Status::Done);
    let ordinary = run(&app, folder.path()).await?;
    db.finish(&ordinary.id, runner_core::event::Outcome::Done)
        .await?;
    let adopt = Action::Message {
        run: ordinary.id,
        prompt: "One more".into(),
    };
    approve(&lead, "adopt", &adopt).await?;
    assert!(lead.project_action("adopt", &adopt).await.is_err());
    Ok(())
}
