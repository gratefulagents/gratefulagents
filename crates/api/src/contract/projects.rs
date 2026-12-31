use runner_core::Store;
use runner_core::event::{Answer, Answerer, Call, Event, Outcome};
use runner_core::past::Look;
use runner_core::project::{self, Action, Decision, MAX_WORKERS, Notes, Project};
use serde_json::json;
use tokio::time::timeout;

use super::{
    PATIENCE, Subject, answered, app, asked, code, new_run, raw, reply, runner, start, user,
};
use crate::{ChangeRun, Client, Code, MovedOut, NewRun, Run, RunnerClient, Status, Told, routes};

fn branch(prompt: &str) -> NewRun {
    NewRun::new(
        "https://Example.com/team/repo/",
        "feature",
        prompt,
        "gpt-test",
    )
}

fn other() -> NewRun {
    NewRun::new(
        "https://example.com/team/other",
        "main",
        "Elsewhere",
        "gpt-test",
    )
}

pub async fn a_project_follows_the_repository_not_the_branch(subject: &impl Subject) {
    let client = app(subject);
    let (first, one) = start(subject, "First").await;
    let pod = runner(subject, &one);
    let empty = pod.load().await.unwrap();
    assert_eq!(empty.project_notes, Some(Notes::default()));
    assert!(!empty.run.coordinator);
    let second = client.create_run(&branch("Second")).await.unwrap();
    subject.launches().next().await;
    let notes = Notes {
        brief: "Keep the parser small.".into(),
        pins: vec!["src/parser.rs".into()],
        ..Notes::default()
    };
    let (a, b) = tokio::join!(
        client.save_project(&first.id, 0, &notes),
        client.save_project(&second.id, 0, &notes),
    );
    let (Ok(saved), Err(stale)) = (if a.is_ok() { (a, b) } else { (b, a) }) else {
        panic!("only one first edit should succeed")
    };
    assert_eq!(stale.code, Code::Conflict);
    uuid::Uuid::parse_str(saved.id.as_deref().unwrap()).unwrap();
    assert_eq!(saved.version, 1);
    assert_eq!(saved.notes, notes);
    assert_eq!(pod.load().await.unwrap().project_notes, Some(notes));
    let bad = Notes {
        pins: vec!["../private".into()],
        ..Default::default()
    };
    assert_eq!(
        code(client.save_project(&first.id, 1, &bad).await),
        Code::BadRequest
    );
    let (status, _) = raw(
        subject,
        reqwest::Method::PUT,
        &routes::PROJECT.replace("{run}", &first.id),
        Some(&subject.install_token()),
        Some(json!({"version":1,"notes":{},"coordinator":first.id})),
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(client.project(&second.id).await.unwrap(), saved);
    assert!(!pod.load().await.unwrap().run.coordinator);

    let outside = client.create_run(&other()).await.unwrap();
    let elsewhere = runner(subject, &subject.launches().next().await.0);
    assert_eq!(
        client.project(&outside.id).await.unwrap(),
        Project::default()
    );
    assert_eq!(
        elsewhere.load().await.unwrap().project_notes,
        Some(Notes::default())
    );
    let plain = NewRun::new("", "", "Plain", "gpt-test");
    assert_eq!(
        code(client.create_coordinator(&plain).await),
        Code::BadRequest
    );
    let plain = client.create_run(&plain).await.unwrap();
    let pod = runner(subject, &subject.launches().next().await.0);
    assert_eq!(pod.load().await.unwrap().project_notes, None);
    assert_eq!(code(client.project(&plain.id).await), Code::BadRequest);
    assert_eq!(
        code(client.save_project(&plain.id, 0, &saved.notes).await),
        Code::BadRequest
    );
    let action = Action::Remember {
        text: "No project".into(),
    };
    allow(&client, &pod, "plain", &action).await;
    assert_eq!(
        code(pod.project_action("plain", &action).await),
        Code::Forbidden
    );
}

pub async fn a_project_conversation_is_unique_and_stays_in_the_cloud(subject: &impl Subject) {
    let client = app(subject);
    let regular = new_run("Regular");
    client.create_run(&regular).await.unwrap();
    let ordinary = runner(subject, &subject.launches().next().await.0);
    assert_eq!(
        code(client.create_coordinator(&regular).await),
        Code::Conflict
    );
    assert!(!ordinary.load().await.unwrap().run.coordinator);
    let (main, feature) = (new_run("Plan"), branch("Plan"));
    let (a, b) = tokio::join!(
        client.create_coordinator(&main),
        client.create_coordinator(&feature)
    );
    let (created, duplicate, new) = if a.is_ok() {
        (a, b, main)
    } else {
        (b, a, feature)
    };
    let run = created.unwrap();
    let identity = client.project(&run.id).await.unwrap().id.unwrap();
    assert_eq!(code(duplicate), Code::Conflict);
    assert_eq!(run.title, "Project conversation");
    assert!(run.coordinator);
    assert!(
        client
            .runs()
            .await
            .unwrap()
            .iter()
            .any(|r| r.id == run.id && r.coordinator)
    );
    assert_eq!(client.create_coordinator(&new).await.unwrap(), run);
    let stolen = NewRun {
        id: run.id.clone(),
        ..other()
    };
    assert_eq!(
        code(client.create_coordinator(&stolen).await),
        Code::Conflict
    );
    assert_eq!(client.runs().await.unwrap().len(), 2);
    let (first, launched) = subject.launches().next().await;
    assert_eq!(launched.id, run.id);
    // A pod from before project conversations would use the ordinary tools.
    let (status, _) = raw(
        subject,
        reqwest::Method::GET,
        &routes::RUNNER.replace("{run}", &run.id),
        Some(&subject.runner_token(&first)),
        None,
    )
    .await;
    assert_eq!(status, 409);
    let (status, _) = raw(
        subject,
        reqwest::Method::POST,
        &routes::SAVE.replace("{run}", &run.id),
        Some(&subject.runner_token(&first)),
        Some(json!({"after":0,"change":crate::Change::TAKE_INPUTS})),
    )
    .await;
    assert_eq!(status, 409);
    let pod = runner(subject, &first);
    client
        .push_github(&crate::PushGitHub {
            token: "ghp_classic".into(),
        })
        .await
        .unwrap();
    client
        .push_environment(&crate::PushEnvironment {
            repo: run.repo.clone(),
            script: "npm ci".into(),
            variables: Default::default(),
            secrets: Default::default(),
        })
        .await
        .unwrap();
    let setup = super::a_setup("https://notes.example.com");
    client
        .push_setup(&crate::PushSetup {
            setup: setup.clone(),
            values: Default::default(),
        })
        .await
        .unwrap();
    let loaded = pod.load().await.unwrap();
    assert!(loaded.run.coordinator);
    assert_eq!(loaded.github, None);
    assert_eq!(loaded.environment, None);
    assert_eq!(
        loaded.setup,
        Some(crate::RunnerSetup {
            instructions: setup.instructions,
            ..Default::default()
        })
    );
    assert_eq!(
        code(client.work(&run.id, &crate::work::Work::Changes).await),
        Code::Forbidden
    );
    assert_eq!(pod.take_inputs().await.unwrap(), [user("Plan")]);
    pod.finish(Outcome::Done).await.unwrap();
    let notes = Notes {
        brief: "Still here".into(),
        ..Notes::default()
    };
    let saved = client.save_project(&regular.id, 0, &notes).await.unwrap();
    assert_eq!(saved.id.as_ref(), Some(&identity));
    assert_eq!(saved.coordinator.as_ref(), Some(&run.id));
    assert_eq!(
        code(timeout(PATIENCE, client.move_out(&run.id)).await.unwrap()),
        Code::Conflict
    );
    let moved = MovedOut {
        seq: 2,
        left: vec![],
    };
    assert_eq!(
        code(client.moved_out(&run.id, &moved).await),
        Code::Conflict
    );
    client.delete_run(&run.id).await.unwrap();
    let project = client.project(&regular.id).await.unwrap();
    assert_eq!(project.id.as_ref(), Some(&identity));
    assert_eq!(project.coordinator, None);
    assert_eq!(project.notes, notes);
    assert_eq!(
        code(client.create_coordinator(&stolen).await),
        Code::Conflict
    );
    assert_eq!(code(pod.load().await), Code::Replaced);
    let again = client.create_coordinator(&new_run("Again")).await.unwrap();
    assert_eq!(client.project(&again.id).await.unwrap().id, Some(identity));
}

fn proposal(id: &str, action: &Action) -> [Event; 2] {
    let (tool, arguments) = match action {
        Action::Start { prompt } => (project::START, json!({"prompt":prompt})),
        Action::Message { run, prompt } => (project::MESSAGE, json!({"run":run,"prompt":prompt})),
        Action::Stop { run } => (project::STOP, json!({"run":run})),
        Action::Remember { text } => (project::REMEMBER, json!({"text":text})),
    };
    let mut made = reply("");
    let Event::Assistant { calls, .. } = &mut made else {
        unreachable!()
    };
    calls.push(Call {
        id: id.into(),
        name: tool.into(),
        arguments,
    });
    let question = action.question();
    [
        made,
        Event::Asked {
            call_id: id.into(),
            tool: tool.into(),
            scope: question.scope,
            reason: question.reason,
            secrets: vec![],
        },
    ]
}

async fn allow(client: &Client, pod: &RunnerClient, id: &str, action: &Action) {
    pod.take_inputs().await.unwrap();
    pod.append(&proposal(id, action), &[]).await.unwrap();
    client.answer(&pod.id(), id, Answer::Once).await.unwrap();
    assert_eq!(
        pod.take_inputs().await.unwrap(),
        [answered(id, Answer::Once, Answerer::User)]
    );
}

pub async fn a_run_remembers_only_the_exact_decision_allowed_once(subject: &impl Subject) {
    let client = app(subject);
    let (run, first) = start(subject, "Remember").await;
    let pod = runner(subject, &first);
    let action = Action::Remember {
        text: "Keep the file format.".into(),
    };
    pod.take_inputs().await.unwrap();
    pod.append(&proposal("review", &action), &[]).await.unwrap();
    pod.append(&[answered("review", Answer::Once, Answerer::Reviewer)], &[])
        .await
        .unwrap();
    assert_eq!(
        code(pod.project_action("review", &action).await),
        Code::Forbidden
    );
    let mut wrong = proposal("wrong", &action);
    let Event::Asked { scope, .. } = &mut wrong[1] else {
        unreachable!()
    };
    *scope = "Something else".into();
    pod.append(&wrong, &[]).await.unwrap();
    client.answer(&run.id, "wrong", Answer::Once).await.unwrap();
    pod.take_inputs().await.unwrap();
    assert_eq!(
        code(pod.project_action("wrong", &action).await),
        Code::Forbidden
    );
    allow(&client, &pod, "remember", &action).await;
    let other = Action::Remember {
        text: "Change the file format.".into(),
    };
    assert_eq!(
        code(pod.project_action("remember", &other).await),
        Code::Forbidden
    );
    assert_eq!(
        code(pod.project_action("another", &action).await),
        Code::Forbidden
    );
    assert_eq!(client.project(&run.id).await.unwrap(), Project::default());
    let (a, b) = tokio::join!(
        pod.project_action("remember", &action),
        pod.project_action("remember", &action)
    );
    assert_eq!(a.unwrap(), b.unwrap());
    let saved = client.project(&run.id).await.unwrap();
    assert!(saved.id.is_some());
    assert_eq!(saved.version, 1);
    assert_eq!(
        saved.notes.decisions,
        [Decision {
            text: "Keep the file format.".into(),
            run: Some(run.id.clone())
        }]
    );
    assert_eq!(
        code(client.save_project(&run.id, 0, &Notes::default()).await),
        Code::Conflict
    );
    let start = Action::Start {
        prompt: "Another".into(),
    };
    allow(&client, &pod, "start", &start).await;
    assert_eq!(
        code(pod.project_action("start", &start).await),
        Code::Forbidden
    );
    subject.ended(&first, "Gone").await;
    client.send_message(&run.id, "Again").await.unwrap();
    assert_eq!(
        code(pod.project_action("remember", &action).await),
        Code::Replaced
    );
}

async fn conversation(subject: &impl Subject) -> (Run, RunnerClient) {
    let mut new = branch("Plan");
    new.effort = Some("high".into());
    let run = app(subject).create_coordinator(&new).await.unwrap();
    let pod = runner(subject, &subject.launches().next().await.0);
    assert!(pod.load().await.unwrap().run.coordinator);
    (run, pod)
}

pub async fn a_coordinator_directs_only_other_runs_in_its_project(subject: &impl Subject) {
    let client = app(subject);
    let (own, pod) = conversation(subject).await;
    let (regular, first) = start(subject, "Existing").await;
    let target = runner(subject, &first);
    let outside = client.create_run(&other()).await.unwrap();
    subject.launches().next().await;
    let message = |run: &Run| Action::Message {
        run: run.id.clone(),
        prompt: "Verify".into(),
    };
    let stop = |run: &Run| Action::Stop {
        run: run.id.clone(),
    };
    for (id, action) in [
        ("self", message(&own)),
        ("other", message(&outside)),
        ("stop", stop(&outside)),
    ] {
        allow(&client, &pod, id, &action).await;
        assert_eq!(code(pod.project_action(id, &action).await), Code::Forbidden);
    }
    target.take_inputs().await.unwrap();
    target.append(&[asked("push")], &[]).await.unwrap();
    let list = pod.look_back(&Look::List { from: 1 }).await.unwrap();
    assert!(
        list.contains("needs your answer") && !list.contains(&outside.id),
        "{list}"
    );
    let send = message(&regular);
    allow(&client, &pod, "send", &send).await;
    assert_eq!(
        code(pod.project_action("send", &send).await),
        Code::Conflict
    );
    assert_eq!(
        client.run(&regular.id).await.unwrap().asks.as_deref(),
        Some("push")
    );
    client
        .answer(&regular.id, "push", Answer::No)
        .await
        .unwrap();
    target.take_inputs().await.unwrap();
    pod.project_action("send", &send).await.unwrap();
    pod.project_action("send", &send).await.unwrap();
    assert_eq!(target.take_inputs().await.unwrap(), [user("Verify")]);
    let cancel = stop(&regular);
    allow(&client, &pod, "cancel", &cancel).await;
    pod.project_action("cancel", &cancel).await.unwrap();
    assert_eq!(
        timeout(PATIENCE, target.stopped()).await.unwrap().unwrap(),
        Told::Stop
    );
    target.finish(Outcome::Stopped).await.unwrap();
    let seq = client.look(&regular.id, 0).await.unwrap().0.len();
    client
        .moved_out(&regular.id, &MovedOut { seq, left: vec![] })
        .await
        .unwrap();
    allow(&client, &pod, "moved", &send).await;
    assert_eq!(
        code(pod.project_action("moved", &send).await),
        Code::Forbidden
    );
    assert_eq!(client.run(&regular.id).await.unwrap().status, Status::Moved);
}

pub async fn a_coordinator_cannot_start_or_resume_a_fifth_worker(subject: &impl Subject) {
    let client = app(subject);
    let (own, pod) = conversation(subject).await;
    client
        .change_run(
            &own.id,
            &ChangeRun {
                model: Some("gpt-next".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let action = Action::Start {
        prompt: "Review".into(),
    };
    let mut workers = Vec::new();
    for n in 0..MAX_WORKERS {
        let id = format!("worker{n}");
        allow(&client, &pod, &id, &action).await;
        let (a, b) = tokio::join!(
            pod.project_action(&id, &action),
            pod.project_action(&id, &action)
        );
        let (first, worker) = subject.launches().next().await;
        let result = a.unwrap();
        assert_eq!(result, b.unwrap());
        assert!(result.contains(&worker.id));
        assert_eq!(worker.repo, own.repo);
        assert_eq!(worker.branch, own.branch);
        assert_eq!(worker.model, own.model);
        assert_eq!(worker.effort, own.effort);
        let worker = runner(subject, &first);
        let loaded = worker.load().await.unwrap();
        assert!(!loaded.run.coordinator && !loaded.moved);
        assert_eq!(worker.take_inputs().await.unwrap(), [user("Review")]);
        workers.push(worker);
    }
    workers[1].wait(Some(asked("check"))).await.unwrap();
    allow(&client, &pod, "extra", &action).await;
    assert_eq!(
        code(pod.project_action("extra", &action).await),
        Code::Conflict
    );
    assert_eq!(client.runs().await.unwrap().len(), MAX_WORKERS + 1);
    workers[0].finish(Outcome::Done).await.unwrap();
    let result = pod.project_action("extra", &action).await.unwrap();
    let (_, extra) = subject.launches().next().await;
    client.delete_run(&extra.id).await.unwrap();
    assert_eq!(pod.project_action("extra", &action).await.unwrap(), result);
    allow(&client, &pod, "new", &action).await;
    pod.project_action("new", &action).await.unwrap();
    subject.launches().next().await;
    let again = Action::Message {
        run: workers[0].id(),
        prompt: "Again".into(),
    };
    allow(&client, &pod, "resume", &again).await;
    assert_eq!(
        code(pod.project_action("resume", &again).await),
        Code::Conflict
    );
    client.delete_run(&workers[1].id()).await.unwrap();
    pod.project_action("resume", &again).await.unwrap();
    let (next, _) = subject.launches().next().await;
    assert_eq!(next.run, workers[0].id());
    assert_eq!(
        runner(subject, &next).take_inputs().await.unwrap(),
        [user("Again")]
    );
    let (idle, first) = start(subject, "An ordinary run").await;
    let ordinary = runner(subject, &first);
    ordinary.take_inputs().await.unwrap();
    ordinary.finish(Outcome::Done).await.unwrap();
    let adopt = Action::Message {
        run: idle.id,
        prompt: "One more".into(),
    };
    allow(&client, &pod, "adopt", &adopt).await;
    assert_eq!(
        code(pod.project_action("adopt", &adopt).await),
        Code::Conflict
    );
}
