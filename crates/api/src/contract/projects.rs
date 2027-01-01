use runner_core::Store;
use runner_core::event::{Answer, Answerer, Call, Event, Outcome};
use runner_core::past::Look;
use runner_core::project::{
    self, Action, Decision, Listing, MAX_WORKERS, MAX_WORKSPACES, Notes, Organize, Project,
    Workspace,
};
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
            auto_resume: true,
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
        Action::Start { prompt, workspace } => (
            project::START,
            json!({"prompt":prompt, "workspace":workspace}),
        ),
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
        workspace: None,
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
    let forged = answered("forged", Answer::Once, Answerer::Reviewer);
    let error = pod.append(&[forged], &[]).await.unwrap_err();
    assert_eq!(
        error.downcast::<crate::Error>().unwrap().code,
        Code::BadRequest
    );
    assert!(
        pod.review_project("forged", &stop(&regular))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        code(pod.project_action("forged", &stop(&regular)).await),
        Code::Forbidden
    );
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
    assert_eq!(
        target.take_inputs().await.unwrap(),
        [crate::Message::from("Verify").delegated()]
    );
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
        workspace: None,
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
        assert_eq!(
            worker.take_inputs().await.unwrap(),
            [crate::Message::from("Review").delegated()]
        );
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
        [crate::Message::from("Again").delegated()]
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

fn at(name: &str, branch: &str) -> Workspace {
    Workspace {
        location: format!("https://example.com/team/{name}"),
        branch: branch.into(),
    }
}

fn on(workspace: &Workspace, prompt: &str) -> NewRun {
    NewRun::new(&workspace.location, &workspace.branch, prompt, "gpt-test")
}

fn create(name: &str, workspace: Option<&Workspace>) -> Organize {
    Organize::Create {
        name: name.into(),
        workspace: workspace.cloned(),
    }
}

fn attach(id: &str, workspace: &Workspace) -> Organize {
    Organize::Attach {
        id: id.into(),
        workspace: workspace.clone(),
    }
}

fn detach(id: &str, workspace: &Workspace) -> Organize {
    Organize::Detach {
        id: id.into(),
        workspace: workspace.clone(),
    }
}

fn rename(id: &str, name: &str) -> Organize {
    Organize::Rename {
        id: id.into(),
        name: name.into(),
    }
}

/// A project with these repositories, and its id.
async fn named(client: &Client, name: &str, workspaces: &[Workspace]) -> (String, Project) {
    let change = create(name, None);
    let mut project = client.organize_project(&change).await.unwrap();
    let id = project.id.clone().unwrap();
    for workspace in workspaces {
        let change = attach(&id, workspace);
        project = client.organize_project(&change).await.unwrap();
    }
    (id, project)
}

pub async fn a_named_project_needs_no_run_and_has_several_repositories(subject: &impl Subject) {
    let client = app(subject);
    assert_eq!(client.projects().await.unwrap(), []);
    let (id, empty) = named(&client, "Website", &[]).await;
    uuid::Uuid::parse_str(&id).unwrap();
    assert_eq!(
        empty,
        Project {
            id: Some(id.clone()),
            name: "Website".into(),
            ..Project::default()
        }
    );
    let notes = Notes {
        brief: "Keep both in step.".into(),
        ..Notes::default()
    };
    let saved = client.save_project_by_id(&id, 0, &notes).await.unwrap();
    assert_eq!((saved.version, &saved.notes), (1, &notes));
    let stale = client.save_project_by_id(&id, 0, &Notes::default()).await;
    assert_eq!(code(stale), Code::Conflict);
    let bad = Notes {
        pins: vec!["../private".into()],
        ..Notes::default()
    };
    let bad = client.save_project_by_id(&id, 1, &bad).await;
    assert_eq!(code(bad), Code::BadRequest);

    let (web, api) = (at("web", "main"), at("api.git", "release"));
    for change in [attach(&id, &web), attach(&id, &api), rename(&id, "Shop")] {
        client.organize_project(&change).await.unwrap();
    }
    let project = client.project_by_id(&id).await.unwrap();
    assert_eq!(
        project,
        Project {
            name: "Shop".into(),
            workspaces: vec![web.clone(), api.clone()],
            ..saved
        }
    );
    let (second, _) = named(&client, "Other", &[]).await;
    assert_eq!(
        client.projects().await.unwrap(),
        [
            Listing {
                id: id.clone(),
                name: "Shop".into(),
                workspaces: vec![web.clone(), api.clone()],
            },
            Listing {
                id: second.clone(),
                name: "Other".into(),
                workspaces: vec![],
            },
        ]
    );

    // However it is written, a repository is in one project only.
    let mut spelled = at("api/", "main");
    spelled.location = spelled.location.replace("example", "EXAMPLE");
    for change in [
        attach(&second, &spelled),
        attach(&id, &spelled),
        create("Mine", Some(&spelled)),
    ] {
        let taken = client.organize_project(&change).await;
        assert_eq!(code(taken), Code::Conflict);
    }
    assert_eq!(client.projects().await.unwrap().len(), 2);

    // A run on any branch of any of them shares the notes.
    let run = client.create_run(&on(&at("api", "fix"), "Fix")).await;
    let run = run.unwrap();
    let pod = runner(subject, &subject.launches().next().await.0);
    let loaded = pod.load().await.unwrap();
    assert_eq!(loaded.project_notes, Some(notes));
    assert_eq!(loaded.project_workspaces, []);
    assert_eq!(client.project(&run.id).await.unwrap(), project);

    let unknown = uuid::Uuid::now_v7().to_string();
    for id in [unknown.as_str(), "not-an-id"] {
        assert_eq!(code(client.project_by_id(id).await), Code::NotFound);
        let save = client.save_project_by_id(id, 0, &Notes::default()).await;
        assert_eq!(code(save), Code::NotFound);
        let free = at("free", "main");
        for change in [rename(id, "New"), attach(id, &free), detach(id, &free)] {
            let changed = client.organize_project(&change).await;
            assert_eq!(code(changed), Code::NotFound);
        }
    }
}

pub async fn a_project_takes_only_plain_repository_addresses(subject: &impl Subject) {
    let client = app(subject);
    let (id, project) = named(&client, "Website", &[]).await;
    for (location, branch) in [
        ("", ""),
        ("", "main"),
        ("/Users/me/code", ""),
        ("/Users/me/code", "main"),
        ("https://example.com/team/repo", ""),
        ("https://example.com/team/repo", "--upload-pack=x"),
        ("https://example.com/team/repo", "a..b"),
        ("https://example.com/team/repo", "a b"),
        ("http://example.com/team/repo", "main"),
        ("ssh://git@example.com/team/repo", "main"),
        ("git@example.com:team/repo", "main"),
        ("file:///etc", "main"),
        ("https://example.com", "main"),
        ("https://user@example.com/team/repo", "main"),
        ("https://user:hunter2@example.com/team/repo", "main"),
        ("https://example.com/team/repo?token=hunter2", "main"),
        ("https://example.com/team/repo#main", "main"),
        ("https://example.com/team/repo\nmore", "main"),
        ("https://example.com/team/../team/repo", "main"),
        ("https://example.com//team/repo", "main"),
        ("https://example.com:443/team/repo", "main"),
    ] {
        let workspace = Workspace {
            location: location.into(),
            branch: branch.into(),
        };
        for change in [attach(&id, &workspace), create("New", Some(&workspace))] {
            let error = client.organize_project(&change).await.unwrap_err();
            assert_eq!(error.code, Code::BadRequest, "{location} {branch}");
            assert!(!error.message.contains("hunter2"), "{}", error.message);
        }
    }
    for name in ["", "  ", "Two\nlines", &"n".repeat(121)] {
        for change in [create(name, None), rename(&id, name)] {
            let refused = client.organize_project(&change).await;
            assert_eq!(code(refused), Code::BadRequest, "{name:?}");
        }
    }
    let token = subject.install_token();
    for body in [
        json!({"op":"attach", "id":id}),
        json!({"op":"delete", "id":id}),
        json!({"op":"rename", "id":id, "name":"New", "version":7}),
    ] {
        let (post, token) = (reqwest::Method::POST, Some(token.as_str()));
        let (status, _) = raw(subject, post, routes::PROJECTS, token, Some(body)).await;
        assert_eq!(status, 400);
    }
    assert_eq!(
        client.projects().await.unwrap(),
        [project.listing().unwrap()]
    );

    for n in 0..MAX_WORKSPACES {
        let change = attach(&id, &at(&format!("repo{n}"), "main"));
        client.organize_project(&change).await.unwrap();
    }
    let more = attach(&id, &at("more", "main"));
    let more = client.organize_project(&more).await;
    assert_eq!(code(more), Code::Conflict);
    let full = client.project_by_id(&id).await.unwrap();
    assert_eq!(full.workspaces.len(), MAX_WORKSPACES);
}

pub async fn a_repository_with_runs_stays_in_its_project(subject: &impl Subject) {
    let client = app(subject);
    // Runs with no project of their own can be given one.
    let (run, _) = start(subject, "First").await;
    let repo = at("repo", "feature");
    let tools = create("Tools", Some(&repo));
    let made = client.organize_project(&tools).await.unwrap();
    let id = made.id.clone().unwrap();
    assert_eq!(made.workspaces, std::slice::from_ref(&repo));
    assert_eq!(client.project(&run.id).await.unwrap(), made);

    // One made by saving notes from a run has no name until it is given one.
    let outside = client.create_run(&other()).await.unwrap();
    subject.launches().next().await;
    let notes = Notes {
        brief: "Mine".into(),
        ..Notes::default()
    };
    let old = client.save_project(&outside.id, 0, &notes).await.unwrap();
    let elsewhere = at("other", "main");
    assert_eq!(old.name, "");
    assert_eq!(old.workspaces, std::slice::from_ref(&elsewhere));
    for change in [attach(&id, &elsewhere), create("New", Some(&elsewhere))] {
        let stolen = client.organize_project(&change).await;
        assert_eq!(code(stolen), Code::Conflict);
    }
    let old_id = old.id.clone().unwrap();
    let renamed = client.organize_project(&rename(&old_id, "Old")).await;
    let expected = Project {
        name: "Old".into(),
        ..old
    };
    assert_eq!(renamed.unwrap(), expected);

    // The branch says where workers start, not which runs these are.
    let unused = at("unused", "main");
    client
        .organize_project(&attach(&id, &unused))
        .await
        .unwrap();
    for change in [
        detach(&id, &repo),
        detach(&id, &at("repo.git", "main")),
        detach(&id, &elsewhere),
        detach(&old_id, &unused),
        detach(&id, &at("absent", "main")),
    ] {
        let refused = client.organize_project(&change).await;
        assert_eq!(code(refused), Code::Conflict, "{change:?}");
    }
    let left = client.organize_project(&detach(&id, &unused)).await;
    assert_eq!(left.unwrap(), made);
    client
        .organize_project(&attach(&old_id, &unused))
        .await
        .unwrap();

    // The conversation counts too, and only a deleted run is gone.
    client.delete_run(&run.id).await.unwrap();
    let plan = on(&repo, "Plan");
    let plan = client.create_project_coordinator(&id, &plan).await.unwrap();
    let refused = client.organize_project(&detach(&id, &repo)).await;
    assert_eq!(code(refused), Code::Conflict);
    client.delete_run(&plan.id).await.unwrap();
    let empty = client.organize_project(&detach(&id, &repo)).await.unwrap();
    assert_eq!(empty.workspaces, []);
    assert_eq!(empty.name, "Tools");
}

pub async fn a_project_conversation_starts_only_in_the_project_shown(subject: &impl Subject) {
    let client = app(subject);
    let (web, api) = (at("web", "main"), at("api", "release"));
    let (id, _) = named(&client, "Shop", &[web.clone(), api.clone()]).await;
    let (second, _) = named(&client, "Other", &[]).await;
    let new = on(&web, "Plan");
    let unknown = uuid::Uuid::now_v7().to_string();
    for (project, expected) in [
        (second.as_str(), Code::Conflict),
        (unknown.as_str(), Code::NotFound),
        ("not-an-id", Code::NotFound),
    ] {
        let refused = client.create_project_coordinator(project, &new).await;
        assert_eq!(code(refused), expected);
    }
    let absent = client.create_project_coordinator(&id, &other()).await;
    assert_eq!(code(absent), Code::Conflict);
    assert_eq!(client.runs().await.unwrap(), []);
    assert_eq!(client.projects().await.unwrap().len(), 2);

    let run = client.create_project_coordinator(&id, &new).await.unwrap();
    assert!(run.coordinator);
    let again = client.create_project_coordinator(&id, &new).await;
    assert_eq!(again.unwrap(), run);
    let project = client.project_by_id(&id).await.unwrap();
    assert_eq!(project.coordinator.as_ref(), Some(&run.id));
    assert_eq!(project.version, 0);
    // One for the project, not one for each of its repositories.
    let another = on(&api, "Plan");
    let refused = client.create_project_coordinator(&id, &another).await;
    assert_eq!(code(refused), Code::Conflict);
    let refused = client.create_coordinator(&another).await;
    assert_eq!(code(refused), Code::Conflict);
    assert_eq!(client.runs().await.unwrap().len(), 1);
}

pub async fn a_coordinator_works_across_the_repositories_of_its_project(subject: &impl Subject) {
    let client = app(subject);
    let (web, api) = (at("web", "main"), at("api", "release"));
    let (id, _) = named(&client, "Shop", &[web.clone(), api.clone()]).await;
    named(&client, "Other", &[at("other", "main")]).await;
    let plan = on(&web, "Plan");
    let plan = client.create_project_coordinator(&id, &plan).await.unwrap();
    let pod = runner(subject, &subject.launches().next().await.0);
    let loaded = pod.load().await.unwrap();
    assert_eq!(loaded.project_workspaces, [web.clone(), api.clone()]);

    let begin = |workspace: Option<String>| Action::Start {
        prompt: "Review".into(),
        workspace,
    };
    for (call, workspace) in [
        ("none", None),
        ("outside", Some(at("other", "main").label())),
        ("branch", Some(at("api", "main").label())),
        ("bare", Some(api.location.clone())),
        ("folder", Some("/Users/me/code".into())),
    ] {
        let action = begin(workspace);
        allow(&client, &pod, call, &action).await;
        let refused = pod.project_action(call, &action).await;
        assert_eq!(code(refused), Code::BadRequest, "{call}");
    }
    let action = begin(Some(api.label()));
    allow(&client, &pod, "start", &action).await;
    for forged in [begin(Some(web.label())), begin(None)] {
        let refused = pod.project_action("start", &forged).await;
        assert_eq!(code(refused), Code::Forbidden);
    }
    assert_eq!(client.runs().await.unwrap().len(), 1);
    pod.project_action("start", &action).await.unwrap();
    let (first, worker) = subject.launches().next().await;
    assert_eq!(worker.repo, api.location);
    assert_eq!(worker.branch, api.branch);
    let hired = runner(subject, &first);
    let loaded = hired.load().await.unwrap();
    assert!(!loaded.run.coordinator);
    assert_eq!(loaded.project_workspaces, []);

    // The branch of a run doesn't keep it out, only its repository does.
    let near = client.create_run(&on(&at("web", "fix"), "Near")).await;
    let near = near.unwrap();
    let beside = runner(subject, &subject.launches().next().await.0);
    let outside = client.create_run(&other()).await.unwrap();
    subject.launches().next().await;
    let list = Look::List { from: 1 };
    let read = |run: &Run| Look::Read {
        run: Some(run.id.clone()),
        from: 1,
    };
    let seen = pod.look_back(&list).await.unwrap();
    for part in [
        &worker.id,
        &near.id,
        &format!("Review in {}", api.label()),
        &format!("Near in {}", web.label()),
    ] {
        assert!(seen.contains(part), "{part} is not in: {seen}");
    }
    assert!(!seen.contains(&outside.id), "{seen}");
    hired.take_inputs().await.unwrap();
    let report = reply("Reviewed the endpoints.");
    hired.append(&[report], &[]).await.unwrap();
    let told = pod.look_back(&read(&worker)).await.unwrap();
    assert!(told.contains("Reviewed the endpoints."), "{told}");
    let told = pod.look_back(&read(&outside)).await.unwrap();
    assert!(told.contains("no other run with that id"), "{told}");

    // Other runs see their own repository, and never the conversation.
    for (one, hidden) in [(&hired, [&near, &plan]), (&beside, [&worker, &plan])] {
        let seen = one.look_back(&list).await.unwrap();
        for run in hidden {
            assert!(!seen.contains(&run.id), "{seen}");
            let told = one.look_back(&read(run)).await.unwrap();
            assert!(told.contains("no other run with that id"), "{told}");
        }
        let action = begin(Some(api.label()));
        allow(&client, one, "own", &action).await;
        let refused = one.project_action("own", &action).await;
        assert_eq!(code(refused), Code::Forbidden);
    }

    let stop = |run: &Run| Action::Stop {
        run: run.id.clone(),
    };
    let refuse = stop(&outside);
    allow(&client, &pod, "refuse", &refuse).await;
    let refused = pod.project_action("refuse", &refuse).await;
    assert_eq!(code(refused), Code::Forbidden);
    let cancel = stop(&worker);
    allow(&client, &pod, "cancel", &cancel).await;
    pod.project_action("cancel", &cancel).await.unwrap();
    let told = timeout(PATIENCE, hired.stopped()).await.unwrap();
    assert_eq!(told.unwrap(), Told::Stop);
}

pub async fn a_run_never_looks_back_in_the_project_conversation(subject: &impl Subject) {
    let client = app(subject);
    let (own, pod) = conversation(subject).await;
    let (regular, first) = start(subject, "Regular").await;
    let ordinary = runner(subject, &first);
    pod.take_inputs().await.unwrap();
    let quoted = reply("Quoted from elsewhere.");
    pod.append(&[quoted], &[]).await.unwrap();
    for look in [
        Look::List { from: 1 },
        Look::Search {
            query: "Quoted".into(),
        },
        Look::Read {
            run: Some(own.id.clone()),
            from: 1,
        },
    ] {
        let told = ordinary.look_back(&look).await.unwrap();
        assert!(!told.contains("from elsewhere"), "{told}");
        assert!(!told.contains("Project conversation"), "{told}");
    }
    // It still sees them, named as before while there is one repository.
    let seen = pod.look_back(&Look::List { from: 1 }).await.unwrap();
    assert!(seen.contains(&regular.id), "{seen}");
    assert!(!seen.contains(" in https://"), "{seen}");
    assert_eq!(client.runs().await.unwrap().len(), 2);
}
