//! What every server must do, as tests any server can be run against. A
//! server's tests run them all with [`contract_tests!`](crate::contract_tests):
//!
//! ```ignore
//! async fn subject() -> MySubject { /* a fresh server */ }
//! api::contract_tests!(subject);
//! ```
//!
//! Each test gets its own subject: a fresh server with no sign-in, which
//! starts and stops runners through a [`Launches`]. The calling crate needs
//! tokio with the `macros` and `rt-multi-thread` features.

mod projects;
pub use projects::{
    a_coordinator_cannot_start_or_resume_a_fifth_worker,
    a_coordinator_changes_the_notes_only_as_the_user_saw_them,
    a_coordinator_chooses_how_a_run_starts, a_coordinator_directs_only_other_runs_in_its_project,
    a_coordinator_hears_how_the_work_it_gave_ended,
    a_coordinator_schedules_only_messages_to_itself,
    a_coordinator_works_across_the_repositories_of_its_project,
    a_message_the_user_takes_back_leaves_a_run_to_its_coordinator,
    a_named_project_needs_no_run_and_has_several_repositories,
    a_project_chooses_which_servers_its_runs_use,
    a_project_conversation_is_unique_and_stays_in_the_cloud,
    a_project_conversation_starts_only_in_the_project_shown,
    a_project_follows_the_repository_not_the_branch,
    a_project_is_archived_with_all_it_has_or_deleted_without_runs,
    a_project_takes_only_plain_repository_addresses,
    a_project_without_repositories_has_a_conversation_and_runs,
    a_repository_with_runs_stays_in_its_project,
    a_run_never_looks_back_in_the_project_conversation,
    a_run_remembers_only_the_exact_decision_allowed_once,
    a_run_starts_only_where_the_user_saw_it_would, a_worker_whose_pod_goes_away_is_reported_too,
    an_automation_starts_runs_without_a_repository_in_a_project,
    an_automation_writes_to_the_conversation_of_its_project,
};

use std::time::Duration;

use runner_core::Provider::ChatGpt;
use runner_core::Store;
use runner_core::changes::{Changed, Changes};
use runner_core::event::{
    Answer, Answerer, Call, Event, Image, Live, Outcome, Place, Sender, ToolStatus,
};
use runner_core::past::Look;
use runner_core::picture::{MAX_IMAGES, Picture};
use runner_core::project::Organize;
use serde_json::json;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout};

use crate::testing::{Launches, TestServer};
use crate::work::{Did, Work, Worked};
use crate::{
    Change, ChangeRun, Client, Code, Error, GitHubStatus, LeftRunning, LiveItem, LiveText,
    LoginStatus, Message, MoveIn, MovedOut, NewRun, Pack, PushEnvironment, PushGitHub, PushLogin,
    PushSetup, PushSignIn, Result, Run, Runner, RunnerClient, Save, Saved, Setup, SetupStatus,
    SkillFiles, Status, Told, Update, routes, slack,
};

/// A server under test.
pub trait Subject: Send + Sync {
    fn url(&self) -> String;
    fn install_token(&self) -> String;
    /// A token the server takes as `runner`'s pod.
    fn runner_token(&self, runner: &Runner) -> String;
    fn launches(&self) -> &Launches;
    /// Register `runner` as waiting, then drop the request on the server.
    /// Aborting the client alone can still let the server hand it work.
    fn wait_then_disconnect(&self, runner: &Runner) -> impl Future<Output = ()> + Send;
    /// Tell the server that `runner` is gone, through its [`crate::Ended`].
    fn ended(&self, runner: &Runner, why: &str) -> impl Future<Output = ()> + Send;
    /// What the server keeps where it keeps things, as text: its database, if
    /// it has one.
    fn stored(&self) -> impl Future<Output = String> + Send {
        async { String::new() }
    }
}

impl Subject for TestServer {
    fn url(&self) -> String {
        TestServer::url(self).into()
    }

    fn install_token(&self) -> String {
        TestServer::install_token(self).into()
    }

    fn runner_token(&self, runner: &Runner) -> String {
        TestServer::runner_token(self, runner)
    }

    fn launches(&self) -> &Launches {
        TestServer::launches(self)
    }

    async fn wait_then_disconnect(&self, runner: &Runner) {
        TestServer::wait_then_disconnect(self, runner).await;
    }

    async fn ended(&self, runner: &Runner, why: &str) {
        TestServer::ended(self, runner, why).await;
    }
}

/// One `#[tokio::test]` for each contract test, each with a subject from the
/// async function `$subject`.
#[macro_export]
macro_rules! contract_tests {
    ($subject:path) => {
        $crate::contract_tests!(@each $subject;
            callers_reach_only_what_is_theirs,
            a_replaced_runner_may_do_nothing_more,
            a_runner_that_goes_away_interrupts_its_run,
            a_save_sent_again_saves_nothing_twice,
            a_message_while_the_run_finishes_is_read,
            a_message_while_the_run_asks_is_read,
            stop_reaches_the_runner_quickly,
            a_subagent_is_stopped_alone,
            a_subagent_wakes_when_written_to,
            subagents_work_beside_the_agent,
            the_agent_asks_while_subagents_work,
            a_waiting_runner_gets_what_the_user_does_next,
            a_waiting_runner_that_is_gone_is_replaced,
            commands_left_running_show_and_stop,
            one_command_is_stopped_alone,
            a_run_goes_on_as_a_command_left_running_ends,
            a_message_is_read_now,
            a_message_is_taken_back_until_it_is_read,
            a_watch_carries_on_from_any_event,
            the_refresh_token_never_comes_out,
            copilot_lends_only_the_session_to_its_own_pod,
            the_github_token_goes_only_to_the_runs_pod_and_the_app,
            slack_requires_the_app_and_never_echoes_bad_input,
            automations_start_ordinary_runs_without_changing_the_schedule,
            runs_only_receive_their_own_providers_token,
            a_subagents_subscription_is_available_only_while_it_works,
            switching_providers_takes_effect_on_the_next_turn,
            a_run_is_made_once_and_listed,
            a_run_gets_another_name_and_model,
            a_deleted_run_leaves_nothing,
            images_go_with_what_names_them,
            the_setup_goes_in_and_its_secrets_never_come_out,
            a_run_changes_the_setup_only_as_the_user_allowed,
            a_run_schedules_only_the_approved_cloud_automation_once,
            a_pods_call_to_a_web_server_is_signed_in_on_the_way,
            a_repositorys_environment_goes_to_its_runs_alone,
            a_run_looks_back_only_in_those_on_its_repository,
            a_project_follows_the_repository_not_the_branch,
            a_project_conversation_is_unique_and_stays_in_the_cloud,
            a_run_remembers_only_the_exact_decision_allowed_once,
            a_coordinator_directs_only_other_runs_in_its_project,
            a_coordinator_cannot_start_or_resume_a_fifth_worker,
            a_named_project_needs_no_run_and_has_several_repositories,
            a_project_takes_only_plain_repository_addresses,
            a_repository_with_runs_stays_in_its_project,
            a_project_conversation_starts_only_in_the_project_shown,
            a_coordinator_works_across_the_repositories_of_its_project,
            a_run_never_looks_back_in_the_project_conversation,
            a_coordinator_hears_how_the_work_it_gave_ended,
            a_worker_whose_pod_goes_away_is_reported_too,
            a_message_the_user_takes_back_leaves_a_run_to_its_coordinator,
            a_run_starts_only_where_the_user_saw_it_would,
            a_coordinator_chooses_how_a_run_starts,
            a_coordinator_changes_the_notes_only_as_the_user_saw_them,
            a_project_without_repositories_has_a_conversation_and_runs,
            a_project_is_archived_with_all_it_has_or_deleted_without_runs,
            an_automation_writes_to_the_conversation_of_its_project,
            an_automation_starts_runs_without_a_repository_in_a_project,
            a_coordinator_schedules_only_messages_to_itself,
            a_project_chooses_which_servers_its_runs_use,
            a_run_moves_between_the_mac_and_the_cloud,
            work_on_the_files_goes_to_the_runner_and_back,
        );
    };
    (@each $subject:path; $($test:ident),* $(,)?) => {
        $(
            #[tokio::test(flavor = "multi_thread")]
            async fn $test() {
                $crate::contract::$test(&$subject().await).await;
            }
        )*
    };
}

const PATIENCE: Duration = Duration::from_secs(3);

/// A token's expiry long after any test.
const FAR_OFF: i64 = 4_102_444_800;

pub async fn callers_reach_only_what_is_theirs(subject: &impl Subject) {
    let (a, runner_a) = start(subject, "a").await;
    let (b, _) = start(subject, "b").await;
    let url = subject.url();

    let (status, body) = raw(subject, reqwest::Method::GET, routes::RUNS, None, None).await;
    assert_eq!(status, 401, "{body}");
    let error: Error = serde_json::from_str(&body).unwrap();
    assert_eq!(error.code, Code::Unauthorized);
    let stranger = Client::new(&url, "not-a-token").unwrap();
    assert_eq!(code(stranger.runs().await), Code::Unauthorized);

    // Each kind of caller on the other's routes.
    let pod = subject.runner_token(&runner_a);
    let pod_as_app = Client::new(&url, &pod).unwrap();
    assert_eq!(code(pod_as_app.runs().await), Code::Forbidden);
    assert_eq!(code(pod_as_app.automations().await), Code::Forbidden);
    assert_eq!(code(pod_as_app.project(&a.id).await), Code::Forbidden);
    assert_eq!(
        code(pod_as_app.save_project(&a.id, 0, &Default::default()).await),
        Code::Forbidden
    );
    assert_eq!(
        code(pod_as_app.create_coordinator(&new_run("Manage")).await),
        Code::Forbidden
    );
    // A project's id is no secret, so only the kind of caller protects it.
    let named = Organize::Create {
        name: "Tools".into(),
        workspace: None,
    };
    assert_eq!(
        code(stranger.organize_project(&named).await),
        Code::Unauthorized
    );
    assert_eq!(code(stranger.projects().await), Code::Unauthorized);
    let project = app(subject).organize_project(&named).await.unwrap();
    let id = project.id.as_deref().unwrap();
    assert_eq!(code(pod_as_app.projects().await), Code::Forbidden);
    assert_eq!(code(pod_as_app.project_by_id(id).await), Code::Forbidden);
    let notes = Default::default();
    let save = pod_as_app.save_project_by_id(id, 0, &notes).await;
    assert_eq!(code(save), Code::Forbidden);
    let rename = Organize::Rename {
        id: id.into(),
        name: "Mine".into(),
    };
    assert_eq!(
        code(pod_as_app.organize_project(&rename).await),
        Code::Forbidden
    );
    let manage = new_run("Manage");
    let manage = pod_as_app.create_project_coordinator(id, &manage).await;
    assert_eq!(code(manage), Code::Forbidden);
    assert_eq!(
        app(subject).project_by_id(id).await.unwrap(),
        project,
        "a pod changed the project"
    );
    let (status, _) = raw(
        subject,
        reqwest::Method::POST,
        routes::AUTOMATIONS,
        Some(&pod),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(code(pod_as_app.run(&a.id).await), Code::Forbidden);
    assert_eq!(code(pod_as_app.cancel_run(&a.id).await), Code::Forbidden);
    for provider in runner_core::Provider::ALL {
        assert_eq!(code(pod_as_app.limits(provider).await), Code::Forbidden);
    }
    let app_as_pod = RunnerClient::new(&url, &a.id, &subject.install_token()).unwrap();
    assert_eq!(code(app_as_pod.load().await), Code::Forbidden);

    // A pod for one run on another.
    let elsewhere = RunnerClient::new(&url, &b.id, &pod).unwrap();
    assert_eq!(code(elsewhere.load().await), Code::Forbidden);
    let action = runner_core::project::Action::Remember {
        text: "Not mine".into(),
        replaces: None,
    };
    for forbidden in [&app_as_pod, &elsewhere] {
        assert_eq!(
            code(forbidden.project_action("c1", &action).await),
            Code::Forbidden
        );
    }
    let take = Save {
        after: 0,
        change: Change::TAKE_INPUTS,
    };
    assert_eq!(code(elsewhere.save(&take).await), Code::Forbidden);
    let live = LiveText {
        after: 0,
        live: vec![],
    };
    assert_eq!(code(elsewhere.post_live(&live).await), Code::Forbidden);
    assert_eq!(code(elsewhere.token().await), Code::Forbidden);
    for provider in runner_core::Provider::ALL {
        let path = routes::sign_in(provider)
            .runner_models
            .replace("{run}", &b.id);
        let (status, _) = raw(subject, reqwest::Method::GET, &path, Some(&pod), None).await;
        assert_eq!(status, 403);
    }
    assert_eq!(code(elsewhere.stopped().await), Code::Forbidden);
    assert_eq!(code(elsewhere.next().await), Code::Forbidden);
    assert!(events(subject, &b.id).await.is_empty());

    let own = runner(subject, &runner_a).load().await.unwrap();
    assert_eq!(own.run.id, a.id);
}

pub async fn a_replaced_runner_may_do_nothing_more(subject: &impl Subject) {
    let app = app(subject);
    app.push_login(ChatGpt, &login("access")).await.unwrap();
    let (run, first) = start(subject, "go").await;
    let old = runner(subject, &first);
    assert!(old.load().await.unwrap().events.is_empty());
    save(&old, 0, Change::TAKE_INPUTS).await.unwrap();
    let question = Change::Wait {
        question: Some(asked("c1")),
    };
    save(&old, 1, question.clone()).await.unwrap();
    assert_eq!(status(subject, &run).await, Status::Asking);

    app.answer(&run.id, "c1", Answer::Once).await.unwrap();
    let (second, _) = subject.launches().next().await;
    assert_eq!(second.run, run.id);
    assert!(second.attempt > first.attempt, "{first:?} then {second:?}");
    assert!(subject.launches().stopped().contains(&first));

    // Not even what it did before.
    assert_eq!(code(old.load().await), Code::Replaced);
    assert_eq!(code(save(&old, 1, question).await), Code::Replaced);
    assert_eq!(
        code(save(&old, 2, Change::TAKE_INPUTS).await),
        Code::Replaced
    );
    let live = LiveText {
        after: 2,
        live: vec![LiveItem(Live::Text("old".into()))],
    };
    assert_eq!(code(old.post_live(&live).await), Code::Replaced);
    assert_eq!(code(old.token().await), Code::Replaced);
    let told = timeout(Duration::from_secs(2), old.stopped()).await;
    assert_eq!(told.unwrap().unwrap(), Told::Replaced);
    assert!(!old.next().await.unwrap(), "it has to go");

    let new = runner(subject, &second);
    assert_eq!(new.load().await.unwrap().events.len(), 2);
    let taken = save(&new, 2, Change::TAKE_INPUTS).await.unwrap();
    assert_eq!(taken.inputs, [answered("c1", Answer::Once, Answerer::User)]);
    assert_eq!(new.token().await.unwrap().access_token, "access");
    assert_eq!(
        code(save(&old, 3, Change::TAKE_INPUTS).await),
        Code::Replaced
    );
}

pub async fn a_runner_that_goes_away_interrupts_its_run(subject: &impl Subject) {
    let app = app(subject);
    let (run, first) = start(subject, "go").await;
    let mut list = app.watch_runs().await.unwrap();
    next(&mut list).await;
    subject.ended(&first, "It ran out of memory.").await;
    let now = app.run(&run.id).await.unwrap();
    let why = |run: &Run| run.problem.clone();
    assert_eq!(now.status, Status::Interrupted);
    assert_eq!(why(&now).as_deref(), Some("It ran out of memory."));
    while next(&mut list).await[0] != now {}
    let gone = runner(subject, &first);
    assert_eq!(code(gone.load().await), Code::Replaced);

    // The next message carries on, with nothing said lost.
    app.send_message(&run.id, "again").await.unwrap();
    let (second, launched) = subject.launches().next().await;
    assert_eq!((launched.status, why(&launched)), (Status::Running, None));
    subject.ended(&first, "Said late.").await;
    assert_eq!(app.run(&run.id).await.unwrap().status, Status::Running);
    let two = runner(subject, &second);
    let taken = save(&two, 0, Change::TAKE_INPUTS).await.unwrap();
    assert_eq!(taken.inputs, [user("go"), user("again")]);

    // One that had finished its work, or waits for the user, is no problem.
    let question = Change::Wait {
        question: Some(asked("c1")),
    };
    save(&two, 2, question).await.unwrap();
    subject.ended(&second, "It is gone.").await;
    let now = app.run(&run.id).await.unwrap();
    assert_eq!((now.status, why(&now)), (Status::Asking, None));
    app.answer(&run.id, "c1", Answer::No).await.unwrap();
    let (third, _) = subject.launches().next().await;
    let three = runner(subject, &third);
    save(&three, 3, Change::TAKE_INPUTS).await.unwrap();
    let done = Change::Finish {
        outcome: Outcome::Done,
    };
    save(&three, 4, done).await.unwrap();
    subject.ended(&third, "It is gone.").await;
    let now = app.run(&run.id).await.unwrap();
    assert_eq!((now.status, why(&now)), (Status::Done, None));

    // One that cannot start is the same as one that went away.
    subject.launches().fail_next("There is no room for it.");
    app.send_message(&run.id, "more").await.unwrap();
    let failed = async {
        while status(subject, &run).await != Status::Interrupted {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    timeout(Duration::from_secs(5), failed).await.unwrap();
    let now = app.run(&run.id).await.unwrap();
    assert_eq!(why(&now).as_deref(), Some("There is no room for it."));
}

pub async fn a_save_sent_again_saves_nothing_twice(subject: &impl Subject) {
    let app = app(subject);
    let (run, first) = start(subject, "go").await;
    let one = runner(subject, &first);

    let taken = twice(&one, 0, Change::TAKE_INPUTS).await;
    assert_eq!(taken, saved(1, [user("go")]));
    let appended = twice(&one, 1, append([reply("one")])).await;
    assert_eq!(appended, saved(2, []));
    app.send_message(&run.id, "more").await.unwrap();
    let done = Change::Finish {
        outcome: Outcome::Done,
    };
    assert_eq!(twice(&one, 2, done).await, saved(3, [user("more")]));
    assert_eq!(status(subject, &run).await, Status::Running);
    let question = Change::Wait {
        question: Some(asked("c1")),
    };
    assert_eq!(twice(&one, 3, question).await, saved(4, []));
    assert_eq!(status(subject, &run).await, Status::Asking);
    let all = [user("go"), reply("one"), user("more"), asked("c1")];
    assert_eq!(events(subject, &run.id).await, all);

    // Something else after an event that already has a follower, or after
    // one there is not.
    let other = save(&one, 3, append([reply("two")])).await;
    assert_eq!(code(other), Code::Conflict);
    assert_eq!(
        code(save(&one, 9, Change::TAKE_INPUTS).await),
        Code::Conflict
    );

    let (run, first) = start(subject, "two").await;
    let two = runner(subject, &first);
    twice(&two, 0, Change::TAKE_INPUTS).await;
    // The reviewer's answer is the runner's to save, and the user's is not.
    let reviewed = answered("c0", Answer::No, Answerer::Reviewer);
    let saved_review = twice(&two, 1, append([reviewed.clone()])).await;
    assert_eq!(saved_review, saved(2, []));
    let forged = answered("c0", Answer::Once, Answerer::User);
    for forged in [forged, user("from the runner")] {
        assert_eq!(
            code(save(&two, 2, append([forged])).await),
            Code::BadRequest
        );
    }
    app.send_message(&run.id, "late").await.unwrap();
    let stopped = Change::Finish {
        outcome: Outcome::Stopped,
    };
    assert_eq!(twice(&two, 2, stopped).await, saved(4, []));
    assert_eq!(status(subject, &run).await, Status::Stopped);
    let ended = Event::Finished {
        outcome: Outcome::Stopped,
    };
    let all = [user("two"), reviewed, user("late"), ended];
    assert_eq!(events(subject, &run.id).await, all);
    let after_end = save(&two, 2, append([reply("x")])).await;
    assert_eq!(code(after_end), Code::Conflict);
}

pub async fn a_message_while_the_run_finishes_is_read(subject: &impl Subject) {
    let app = app(subject);
    let (run, first) = start(subject, "go").await;
    let one = runner(subject, &first);
    save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
    save(&one, 1, append([reply("done")])).await.unwrap();
    app.send_message(&run.id, "also this").await.unwrap();
    let done = Change::Finish {
        outcome: Outcome::Done,
    };
    let carried_on = save(&one, 2, done.clone()).await.unwrap();
    assert_eq!(carried_on, saved(3, [user("also this")]));
    assert_eq!(status(subject, &run).await, Status::Running);
    no_launch(subject).await;

    save(&one, 3, append([reply("ok")])).await.unwrap();
    assert_eq!(save(&one, 4, done).await.unwrap(), saved(5, []));
    assert_eq!(status(subject, &run).await, Status::Done);

    app.send_message(&run.id, "again").await.unwrap();
    let (second, _) = subject.launches().next().await;
    assert!(second.attempt > first.attempt);
    assert_eq!(status(subject, &run).await, Status::Running);
    let two = runner(subject, &second);
    assert_eq!(two.load().await.unwrap().events.len(), 5);
    let taken = save(&two, 5, Change::TAKE_INPUTS).await.unwrap();
    assert_eq!(taken.inputs, [user("again")]);
}

pub async fn a_message_while_the_run_asks_is_read(subject: &impl Subject) {
    let app = app(subject);
    let (run, first) = start(subject, "go").await;
    let one = runner(subject, &first);
    let ask = |id: &str| Change::Wait {
        question: Some(asked(id)),
    };
    save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
    app.send_message(&run.id, "wait").await.unwrap();
    assert_eq!(
        save(&one, 1, ask("c1")).await.unwrap(),
        saved(3, [user("wait")])
    );
    assert_eq!(status(subject, &run).await, Status::Running);
    no_launch(subject).await;
    assert_eq!(save(&one, 3, ask("c2")).await.unwrap(), saved(4, []));
    assert_eq!(status(subject, &run).await, Status::Asking);

    // An answer to some other question does nothing, and nobody may answer
    // as the reviewer.
    app.answer(&run.id, "c1", Answer::Once).await.unwrap();
    let path = routes::ANSWER.replace("{run}", &run.id);
    let as_reviewer = json!({"call_id": "c2", "answer": "once", "by": "reviewer"});
    let token = subject.install_token();
    let post = reqwest::Method::POST;
    let (refused, body) = raw(subject, post, &path, Some(&token), Some(as_reviewer)).await;
    assert_eq!(refused, 400, "{body}");
    assert_eq!(status(subject, &run).await, Status::Asking);
    no_launch(subject).await;

    // Writing instead starts a runner that reads it.
    app.send_message(&run.id, "instead").await.unwrap();
    let (second, _) = subject.launches().next().await;
    let two = runner(subject, &second);
    let taken = save(&two, 4, Change::TAKE_INPUTS).await.unwrap();
    assert_eq!(taken.inputs, [user("instead")]);

    save(&two, 5, ask("c3")).await.unwrap();
    app.answer(&run.id, "c3", Answer::Always).await.unwrap();
    let (third, _) = subject.launches().next().await;
    let taken = save(&runner(subject, &third), 6, Change::TAKE_INPUTS).await;
    let answered = answered("c3", Answer::Always, Answerer::User);
    assert_eq!(taken.unwrap().inputs, [answered]);
    // Answering again starts nothing.
    app.answer(&run.id, "c3", Answer::Once).await.unwrap();
    no_launch(subject).await;
}

pub async fn a_subagent_is_stopped_alone(subject: &impl Subject) {
    let app = app(subject);
    let (run, first) = start(subject, "go").await;
    let one = runner(subject, &first);
    save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
    let told = tokio::spawn({
        let one = one.clone();
        async move { one.stopped().await }
    });
    let second = || one.subagent_stopped("call-2");
    let early = timeout(Duration::from_millis(300), second()).await;
    assert!(early.is_err(), "nobody stopped it");
    for call in ["call-2", "call-2", "call-3"] {
        app.stop_subagent(&run.id, call).await.unwrap();
    }
    timeout(Duration::from_secs(1), second()).await.unwrap();
    let third = one.subagent_stopped("call-3");
    timeout(Duration::from_secs(1), third).await.unwrap();
    let other = one.subagent_stopped("call-1");
    let other = timeout(Duration::from_millis(300), other).await;
    assert!(other.is_err() && !told.is_finished(), "the rest goes on");

    // Each is told once, in order, and not at all to a runner from before.
    let path = routes::STOP.replace("{run}", &run.id);
    let ask = |query: &'static str| {
        let (path, token) = (format!("{path}{query}"), subject.runner_token(&first));
        async move {
            let sent = raw(subject, reqwest::Method::GET, &path, Some(&token), None);
            timeout(Duration::from_millis(500), sent).await
        }
    };
    let (status, body) = ask("?changes=1").await.unwrap();
    let heard: crate::Stop = serde_json::from_str(&body).unwrap();
    assert_eq!((status, heard.stop), (200, false));
    assert_eq!(heard.subagents, ["call-2", "call-3"]);
    assert!(ask("?changes=2").await.is_err(), "it knows of both");
    assert!(ask("").await.is_err(), "it would not know what to do");
    assert_eq!(ask("?changes=x").await.unwrap().0, 400);

    // Stop still stops it all.
    app.cancel_run(&run.id).await.unwrap();
    let told = timeout(Duration::from_secs(1), told).await;
    assert!(matches!(told, Ok(Ok(Ok(Told::Stop)))), "{told:?}");
    let stopped = Change::Finish {
        outcome: Outcome::Stopped,
    };
    save(&one, 1, stopped).await.unwrap();
    // Too late, which is no mistake.
    app.stop_subagent(&run.id, "call-4").await.unwrap();
}

pub async fn a_subagent_wakes_when_written_to(subject: &impl Subject) {
    let app = app(subject);
    let (run, first) = start(subject, "go").await;
    let one = runner(subject, &first);
    save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
    let hands = Event::Assistant {
        text: String::new(),
        calls: vec![Call {
            id: "h1".into(),
            name: runner_core::subagents::TOOL.into(),
            arguments: json!({"description": "look", "task": "Look.", "model": "swift"}),
        }],
        usage: Default::default(),
        compacted: false,
        paused: false,
        native: Default::default(),
    };
    let started = Event::ToolResult {
        call_id: "h1".into(),
        status: ToolStatus::Running,
        output: "Started.".into(),
        images: Vec::new(),
        subagent: Some(runner_core::subagents::Choice {
            model: "swift".into(),
            effort: Some("skim".into()),
        }),
        page: Some("<!doctype html>\n<p>Größe: \"5\" 🎉</p>".into()),
    };
    save(&one, 1, append([hands, started.clone()]))
        .await
        .unwrap();
    assert_eq!(one.load().await.unwrap().events[2], started);

    // At work, and stopped until the user writes to it again.
    app.stop_subagent(&run.id, "h1").await.unwrap();
    let mut watch = app.watch_run(&run.id, 3).await.unwrap();
    app.message_subagent(&run.id, "h1", " Look closer. ")
        .await
        .unwrap();
    let wrote = Event::Subagent {
        call_id: "h1".into(),
        event: Box::new(user("Look closer.")),
        from: Sender::User,
    };
    let path = routes::STOP.replace("{run}", &run.id) + "?changes=0";
    let token = subject.runner_token(&first);
    let (_, body) = raw(subject, reqwest::Method::GET, &path, Some(&token), None).await;
    let heard: crate::Stop = serde_json::from_str(&body).unwrap();
    assert_eq!((heard.subagents, heard.changes), (vec![], 2));
    assert_eq!(
        twice(&one, 3, Change::TAKE_INPUTS).await,
        saved(4, [wrote.clone()])
    );
    // It does not wait for the run's own agent, and no runner can say it.
    saw_waiting_then(&mut watch, 4, &wrote).await;
    let forged = append([wrote.clone()]);
    assert_eq!(code(save(&one, 4, forged).await), Code::BadRequest);

    // Idle, the run goes on for it. Only subagents it has can be written to.
    let done = Change::Finish {
        outcome: Outcome::Done,
    };
    save(&one, 4, done).await.unwrap();
    for (call, text) in [("h2", "Hello"), ("h1", "  ")] {
        let refused = app.message_subagent(&run.id, call, text).await;
        assert_eq!(code(refused), Code::BadRequest);
    }
    assert_eq!(status(subject, &run).await, Status::Done);
    app.message_subagent(&run.id, "h1", "Look closer.")
        .await
        .unwrap();
    assert_eq!(status(subject, &run).await, Status::Running);

    // The user's name for it, until they take it back.
    let named = app
        .rename_subagent(&run.id, "h1", " The  scout ")
        .await
        .unwrap();
    assert_eq!(named.subagent_names["h1"], "The scout");
    let named = app.rename_subagent(&run.id, "h1", "").await.unwrap();
    assert!(named.subagent_names.is_empty());
    assert_eq!(named.title, run.title);
}

/// What subagents save and are told leaves what the agent does alone.
pub async fn subagents_work_beside_the_agent(subject: &impl Subject) {
    let app = app(subject);
    let (run, first) = start(subject, "go").await;
    let one = runner(subject, &first);
    let loaded = one.load().await.unwrap();
    assert!(loaded.events.is_empty());
    Store::take_inputs(&one).await.unwrap();
    let event = |event, from| Event::Subagent {
        call_id: "h1".into(),
        event: Box::new(event),
        from,
    };
    let its = |text: &str| event(user(text), Sender::Itself);
    let hands = Event::Assistant {
        text: String::new(),
        calls: vec![Call {
            id: "h1".into(),
            name: runner_core::subagents::TOOL.into(),
            arguments: json!({"description": "look", "task": "Look."}),
        }],
        usage: Default::default(),
        compacted: false,
        paused: false,
        native: Default::default(),
    };
    Store::append(&one, &[hands, its("Look.")], &[])
        .await
        .unwrap();

    // The reply being written goes on through what one of them saves, also
    // for who starts to watch then, until the agent saves something.
    let mut watch = app.watch_run(&run.id, 0).await.unwrap();
    let text = |text: &str| Live::Text(text.into());
    Store::live(&one, text("Hel"));
    loop {
        if next(&mut watch).await == Update::Live(text("Hel")) {
            break;
        }
    }
    Store::append(&one, &[its("a note")], &[]).await.unwrap();
    Store::live(&one, text("lo"));
    saw(&mut watch, 4, its("a note")).await;
    assert_eq!(next(&mut watch).await, Update::Live(text("lo")));
    let mut late = app.watch_run(&run.id, 4).await.unwrap();
    assert_eq!(next(&mut late).await, Update::Waiting(vec![]));
    assert_eq!(next(&mut late).await, Update::Live(text("Hello")));

    // What the user writes to one is taken without what they write to the
    // agent, which is told to the subagents all the same.
    app.send_message(&run.id, "And hurry").await.unwrap();
    app.message_subagent(&run.id, "h1", "Look closer.")
        .await
        .unwrap();
    let told = tokio::spawn({
        let one = one.clone();
        async move { one.stopped().await }
    });
    timeout(Duration::from_secs(1), Store::wrote(&one))
        .await
        .unwrap();
    let wrote = event(user("Look closer."), Sender::User);
    let only = Change::TakeInputs {
        only_for_subagents: true,
    };
    let taken = Saved {
        waiting: vec![user("And hurry")],
        ..saved(5, [wrote.clone()])
    };
    assert_eq!(twice(&one, 4, only).await, taken);
    let none = timeout(Duration::from_millis(300), Store::wrote(&one)).await;
    assert!(none.is_err(), "nothing more was written");
    one.load().await.unwrap();
    assert_eq!(Store::take_inputs(&one).await.unwrap(), [user("And hurry")]);

    // One that the user stopped goes on once its agent writes to it.
    app.stop_subagent(&run.id, "h1").await.unwrap();
    let stopped = || timeout(Duration::from_millis(500), one.subagent_stopped("h1"));
    stopped().await.unwrap();
    let wakes = event(user("Go on."), Sender::Agent);
    Store::append(&one, &[wakes], &[]).await.unwrap();
    assert!(stopped().await.is_err(), "it was woken");
    // And its agent is told how its work ended.
    let reported = Event::Reported {
        call_id: "h1".into(),
        text: "It is done.".into(),
        run: None,
    };
    Store::append(&one, &[reported], &[]).await.unwrap();
    told.abort();
}

/// A question to the user is open from when it is saved until they answer,
/// whatever its subagents save and whoever works on the run.
pub async fn the_agent_asks_while_subagents_work(subject: &impl Subject) {
    let app = app(subject);
    let (run, first) = start(subject, "go").await;
    let one = runner(subject, &first);
    save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
    let hands = Event::Assistant {
        text: String::new(),
        calls: vec![Call {
            id: "h1".into(),
            name: runner_core::subagents::TOOL.into(),
            arguments: json!({"description": "look", "task": "Look."}),
        }],
        usage: Default::default(),
        compacted: false,
        paused: false,
        native: Default::default(),
    };
    let its = |event| Event::Subagent {
        call_id: "h1".into(),
        event: Box::new(event),
        from: Sender::Itself,
    };
    let stands = async || {
        let run = app.run(&run.id).await.unwrap();
        (run.status, run.asks)
    };
    let open = |call: &str| Some(call.to_owned());
    save(&one, 1, append([hands, its(user("Look."))]))
        .await
        .unwrap();
    assert_eq!(stands().await, (Status::Running, None));
    let mut list = app.watch_runs().await.unwrap();
    assert_eq!(next(&mut list).await[0].asks, None);
    assert_eq!(twice(&one, 3, append([asked("c1")])).await, saved(4, []));
    while next(&mut list).await[0].asks != open("c1") {}
    save(&one, 4, append([its(reply("a note"))])).await.unwrap();
    assert_eq!(stands().await, (Status::Running, open("c1")));
    // A subagent has nobody to ask.
    let theirs = append([its(asked("c2"))]);
    assert_eq!(code(save(&one, 5, theirs).await), Code::BadRequest);

    // The answer reaches the runner that is at work, and only the first one
    // to the question that is open.
    let told = tokio::spawn({
        let one = one.clone();
        async move { one.stopped().await }
    });
    app.answer(&run.id, "c2", Answer::Once).await.unwrap();
    assert_eq!(stands().await, (Status::Running, open("c1")));
    app.answer(&run.id, "c1", Answer::Once).await.unwrap();
    assert_eq!(stands().await, (Status::Running, None));
    app.answer(&run.id, "c1", Answer::No).await.unwrap();
    timeout(Duration::from_secs(1), Store::wrote(&one))
        .await
        .unwrap();
    told.abort();
    let answer = answered("c1", Answer::Once, Answerer::User);
    let only = Change::TakeInputs {
        only_for_subagents: true,
    };
    let left = Saved {
        waiting: vec![answer.clone()],
        ..saved(5, [])
    };
    assert_eq!(twice(&one, 5, only).await, left);
    let taken = twice(&one, 5, Change::TAKE_INPUTS).await;
    assert_eq!(taken, saved(6, [answer]));

    // Still open once nobody works, and as the user wakes a subagent rather
    // than answer.
    save(&one, 6, append([asked("c3")])).await.unwrap();
    let idle = Change::Wait { question: None };
    assert_eq!(twice(&one, 7, idle).await, saved(7, []));
    assert_eq!(stands().await, (Status::Asking, open("c3")));
    app.message_subagent(&run.id, "h1", "Look closer.")
        .await
        .unwrap();
    assert_eq!(stands().await, (Status::Running, open("c3")));
    let (second, _) = subject.launches().next().await;
    let two = runner(subject, &second);
    save(&two, 7, Change::TAKE_INPUTS).await.unwrap();
    assert_eq!(stands().await, (Status::Running, open("c3")));

    // Nor does it end with a runner that goes away: the answer starts another.
    subject.ended(&second, "It is gone.").await;
    assert_eq!(stands().await, (Status::Interrupted, open("c3")));
    app.answer(&run.id, "c3", Answer::No).await.unwrap();
    assert_eq!(stands().await, (Status::Running, None));
    let (third, _) = subject.launches().next().await;
    let three = runner(subject, &third);
    let taken = save(&three, 8, Change::TAKE_INPUTS).await.unwrap();
    assert_eq!(taken.inputs, [answered("c3", Answer::No, Answerer::User)]);

    // A message is an answer too.
    save(&three, 9, append([asked("c4")])).await.unwrap();
    app.send_message(&run.id, "Leave it").await.unwrap();
    assert_eq!(stands().await, (Status::Running, None));
    app.answer(&run.id, "c4", Answer::Once).await.unwrap();
    let taken = save(&three, 10, Change::TAKE_INPUTS).await.unwrap();
    assert_eq!(taken.inputs, [user("Leave it")]);
}

/// Expect `event` next as the one numbered `seq`, or after word that no
/// message waits for the agent.
async fn saw_waiting_then(watch: &mut mpsc::Receiver<Update>, seq: i64, event: &Event) {
    loop {
        match next(watch).await {
            Update::Waiting(waiting) => assert_eq!(waiting, Vec::<String>::new()),
            Update::Saved {
                seq: at, event: it, ..
            } => {
                assert_eq!((at, &it), (seq, event));
                return;
            }
            update => panic!("{update:?}"),
        }
    }
}

pub async fn stop_reaches_the_runner_quickly(subject: &impl Subject) {
    let app = app(subject);
    let (run, first) = start(subject, "go").await;
    let one = runner(subject, &first);
    save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
    let told = tokio::spawn({
        let one = one.clone();
        async move { one.stopped().await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!told.is_finished(), "nobody pressed Stop");
    let pressed = Instant::now();
    app.cancel_run(&run.id).await.unwrap();
    let told = timeout(Duration::from_secs(1), told).await;
    assert!(matches!(told, Ok(Ok(Ok(Told::Stop)))), "{told:?}");
    assert!(pressed.elapsed() < Duration::from_secs(1));
    // The runner records how it ended.
    assert_eq!(status(subject, &run).await, Status::Running);
    let stopped = Change::Finish {
        outcome: Outcome::Stopped,
    };
    save(&one, 1, stopped).await.unwrap();
    assert_eq!(status(subject, &run).await, Status::Stopped);
    app.cancel_run(&run.id).await.unwrap();
    no_launch(subject).await;

    // One that is asking gets a runner told to stop from the start.
    let (run, first) = start(subject, "ask").await;
    let one = runner(subject, &first);
    save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
    let question = Change::Wait {
        question: Some(asked("c1")),
    };
    save(&one, 1, question).await.unwrap();
    app.cancel_run(&run.id).await.unwrap();
    let (second, _) = subject.launches().next().await;
    let told = timeout(Duration::from_secs(1), runner(subject, &second).stopped()).await;
    assert!(matches!(told, Ok(Ok(Told::Stop))), "{told:?}");
}

pub async fn a_waiting_runner_gets_what_the_user_does_next(subject: &impl Subject) {
    let app = app(subject);
    let (run, first) = start(subject, "go").await;
    let one = runner(subject, &first);
    // There is work from the start, and asking again changes nothing.
    assert!(one.next().await.unwrap());
    assert!(one.next().await.unwrap());
    save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
    let done = Change::Finish {
        outcome: Outcome::Done,
    };
    save(&one, 1, done).await.unwrap();

    // A message goes to the runner that waits, and no other is started.
    let waiting = wait(&one).await;
    // Waiting is all it may do.
    assert_eq!(code(one.load().await), Code::Replaced);
    assert_eq!(code(one.token().await), Code::Replaced);
    app.send_message(&run.id, "more").await.unwrap();
    assert!(called(waiting).await);
    assert_eq!(status(subject, &run).await, Status::Running);
    assert_eq!(one.load().await.unwrap().events.len(), 2);
    let taken = save(&one, 2, Change::TAKE_INPUTS).await.unwrap();
    assert_eq!(taken.inputs, [user("more")]);

    // So does an answer.
    let ask = |id: &str| Change::Wait {
        question: Some(asked(id)),
    };
    save(&one, 3, ask("c1")).await.unwrap();
    let waiting = wait(&one).await;
    app.answer(&run.id, "c1", Answer::Once).await.unwrap();
    assert!(called(waiting).await);
    let taken = save(&one, 4, Change::TAKE_INPUTS).await.unwrap();
    assert_eq!(taken.inputs, [answered("c1", Answer::Once, Answerer::User)]);

    // And Stop, for it to record how the run ended.
    save(&one, 5, ask("c2")).await.unwrap();
    let waiting = wait(&one).await;
    app.cancel_run(&run.id).await.unwrap();
    assert!(called(waiting).await);
    let told = timeout(Duration::from_secs(1), one.stopped()).await;
    assert!(matches!(told, Ok(Ok(Told::Stop))), "{told:?}");
    let stopped = Change::Finish {
        outcome: Outcome::Stopped,
    };
    save(&one, 6, stopped).await.unwrap();

    // The Stop was for that turn only.
    let waiting = wait(&one).await;
    app.send_message(&run.id, "on").await.unwrap();
    assert!(called(waiting).await);
    let told = timeout(Duration::from_millis(300), one.stopped()).await;
    assert!(told.is_err(), "{told:?}");
    no_launch(subject).await;
    assert!(subject.launches().stopped().is_empty());
}

pub async fn a_waiting_runner_that_is_gone_is_replaced(subject: &impl Subject) {
    let app = app(subject);
    let done = || Change::Finish {
        outcome: Outcome::Done,
    };
    let (run, first) = start(subject, "go").await;
    let one = runner(subject, &first);
    save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
    save(&one, 1, done()).await.unwrap();
    subject.wait_then_disconnect(&first).await;
    subject.ended(&first, "It is gone.").await;
    let now = app.run(&run.id).await.unwrap();
    assert_eq!((now.status, now.problem), (Status::Done, None));
    assert!(!one.next().await.unwrap(), "it may not wait again");
    app.send_message(&run.id, "two").await.unwrap();
    let (second, _) = subject.launches().next().await;

    // It goes just as the user writes, so before it took that up: the user
    // hears nothing of it.
    let two = runner(subject, &second);
    assert!(two.next().await.unwrap());
    save(&two, 2, Change::TAKE_INPUTS).await.unwrap();
    save(&two, 3, done()).await.unwrap();
    subject.wait_then_disconnect(&second).await;
    app.send_message(&run.id, "three").await.unwrap();
    no_launch(subject).await;
    subject.ended(&second, "It is gone.").await;
    let (third, launched) = subject.launches().next().await;
    assert!(third.attempt > second.attempt);
    assert_eq!((launched.status, launched.problem), (Status::Running, None));
    assert!(!two.next().await.unwrap());
    let three = runner(subject, &third);
    let taken = save(&three, 4, Change::TAKE_INPUTS).await.unwrap();
    assert_eq!(taken.inputs, [user("three")]);

    // The same with Stop, which its successor is told.
    let question = Change::Wait {
        question: Some(asked("c1")),
    };
    save(&three, 5, question).await.unwrap();
    subject.wait_then_disconnect(&third).await;
    app.cancel_run(&run.id).await.unwrap();
    subject.ended(&third, "It is gone.").await;
    let (fourth, _) = subject.launches().next().await;
    let four = runner(subject, &fourth);
    let told = timeout(Duration::from_secs(1), four.stopped()).await;
    assert!(matches!(told, Ok(Ok(Told::Stop))), "{told:?}");
    let stopped = Change::Finish {
        outcome: Outcome::Stopped,
    };
    save(&four, 6, stopped).await.unwrap();

    // Once it has taken the work up, its going interrupts the run.
    let waiting = wait(&four).await;
    app.send_message(&run.id, "four").await.unwrap();
    assert!(called(waiting).await);
    subject.ended(&fourth, "It ran out of memory.").await;
    let now = app.run(&run.id).await.unwrap();
    assert_eq!(now.status, Status::Interrupted);
    assert_eq!(now.problem.as_deref(), Some("It ran out of memory."));
    no_launch(subject).await;
}

pub async fn commands_left_running_show_and_stop(subject: &impl Subject) {
    let app = app(subject);
    let (run, first) = start(subject, "go").await;
    let mut list = app.watch_runs().await.unwrap();
    let one = runner(subject, &first);
    let left = |commands: &[&str]| LeftRunning {
        commands: commands.iter().map(|text| (*text).into()).collect(),
        ended: false,
    };
    let shown = async || app.run(&run.id).await.unwrap().commands;
    let done = || Change::Finish {
        outcome: Outcome::Done,
    };
    save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
    one.left_running(&left(&["npm run dev", "npm test"]))
        .await
        .unwrap();
    assert_eq!(shown().await, ["npm run dev", "npm test"]);

    // They go on between turns, and the list says so as one ends.
    save(&one, 1, done()).await.unwrap();
    let waiting = wait(&one).await;
    one.left_running(&left(&["npm run dev"])).await.unwrap();
    while next(&mut list).await[0].commands != ["npm run dev"] {}
    assert!(!waiting.is_finished());

    // Stop has the runner go, and them with it. The next one starts with none.
    app.cancel_run(&run.id).await.unwrap();
    let told = timeout(Duration::from_secs(1), waiting).await;
    assert!(!told.expect("told within a second").unwrap().unwrap());
    assert!(shown().await.is_empty());
    assert_eq!(status(subject, &run).await, Status::Done);
    // The conversation says so, once.
    app.cancel_run(&run.id).await.unwrap();
    let mut updates = app.watch_run(&run.id, 2).await.unwrap();
    let Update::Saved { seq, event, .. } = next(&mut updates).await else {
        panic!("nothing was saved");
    };
    let Event::CommandEnded { command, how, .. } = event else {
        panic!("{event:?}");
    };
    assert_eq!((seq, command.as_str()), (3, "npm run dev"));
    assert_eq!(how, "stopped by the user");
    app.send_message(&run.id, "more").await.unwrap();
    let (second, _) = subject.launches().next().await;
    assert!(shown().await.is_empty());
    let late = one.left_running(&left(&["npm run dev"])).await;
    assert_eq!(code(late), Code::Replaced);

    // With nothing left running, Stop leaves the runner waiting.
    let two = runner(subject, &second);
    save(&two, 3, Change::TAKE_INPUTS).await.unwrap();
    save(&two, 4, done()).await.unwrap();
    let waiting = wait(&two).await;
    app.cancel_run(&run.id).await.unwrap();
    app.send_message(&run.id, "on").await.unwrap();
    assert!(called(waiting).await);

    // One that goes away takes them along.
    two.left_running(&left(&["npm run dev"])).await.unwrap();
    assert_eq!(shown().await, ["npm run dev"]);
    subject.ended(&second, "It is gone.").await;
    assert!(shown().await.is_empty());
}

/// The runner stops the one, and the conversation says so: at once between
/// turns, and else as its agent goes on.
pub async fn one_command_is_stopped_alone(subject: &impl Subject) {
    let app = app(subject);
    let (run, first) = start(subject, "go").await;
    let one = runner(subject, &first);
    save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
    let call = Call {
        id: "c1".into(),
        name: "shell".into(),
        arguments: serde_json::json!({"command": "npm run dev"}),
    };
    let left = [
        Event::Assistant {
            text: String::new(),
            calls: vec![call],
            usage: Default::default(),
            compacted: false,
            paused: false,
            native: serde_json::Value::Null,
        },
        Event::ToolResult {
            call_id: "c1".into(),
            status: runner_core::event::ToolStatus::Running,
            output: "up\n[still running, session_id 7]".into(),
            images: Vec::new(),
            subagent: None,
            page: None,
        },
    ];
    save(&one, 1, append(left)).await.unwrap();
    let pod = runner(subject, &first);
    let serving = tokio::spawn(async move {
        let mut seen = Vec::new();
        while seen.len() < 4 {
            let Some(asked) = pod.next_work().await.unwrap() else {
                continue;
            };
            let worked = match (&asked.work, seen.len()) {
                (Work::Printed { .. }, _) => Worked::Printed {
                    text: Some("up".into()),
                },
                (_, 3) => Worked::Failed {
                    why: "That command is over already.".into(),
                },
                _ => Worked::Done,
            };
            seen.push(asked.work);
            let id = asked.id;
            pod.did(&Did { id, worked }).await.unwrap();
        }
        seen
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let count = async || app.run(&run.id).await.unwrap().status;
    let printed = app.printed(&run.id, "c1").await.unwrap();
    assert_eq!(printed.as_deref(), Some("up"));
    app.stop_command(&run.id, 7).await.unwrap();
    assert_eq!(count().await, Status::Running);
    let done = Change::Finish {
        outcome: Outcome::Done,
    };
    // Nothing was added, or this would not be what comes next.
    save(&one, 3, done).await.unwrap();

    app.stop_command(&run.id, 7).await.unwrap();
    assert_eq!(count().await, Status::Done);
    let over = app.stop_command(&run.id, 7).await.unwrap_err();
    assert_eq!(over.message, "That command is over already.");
    let mut updates = app.watch_run(&run.id, 4).await.unwrap();
    let Update::Saved { seq, event, .. } = next(&mut updates).await else {
        panic!("nothing was saved");
    };
    let Event::CommandEnded { command, text, .. } = event else {
        panic!("{event:?}");
    };
    assert_eq!((seq, command.as_str()), (5, "npm run dev"));
    let ended = runner_core::commands::ended_in(&text);
    assert_eq!(ended, Some((7, "stopped by the user")));
    let seen = timeout(Duration::from_secs(5), serving).await.unwrap();
    let call_id = "c1".into();
    assert_eq!(seen.unwrap()[0], Work::Printed { call_id });
}

pub async fn a_run_goes_on_as_a_command_left_running_ends(subject: &impl Subject) {
    let app = app(subject);
    let (run, first) = start(subject, "go").await;
    let one = runner(subject, &first);
    let ended = || LeftRunning {
        commands: Vec::new(),
        ended: true,
    };
    let finish = |outcome| Change::Finish { outcome };
    save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
    // While it works, the agent hears of it anyway.
    one.left_running(&ended()).await.unwrap();
    save(&one, 1, finish(Outcome::Done)).await.unwrap();

    // Before the runner has asked what is next, and while it waits.
    one.left_running(&ended()).await.unwrap();
    assert_eq!(status(subject, &run).await, Status::Running);
    assert!(one.next().await.unwrap());
    let told = Event::CommandEnded {
        command: "npm test".into(),
        status: runner_core::event::ToolStatus::Ok,
        how: "exit status: 0".into(),
        text: "It passed.".into(),
    };
    save(&one, 2, append([told])).await.unwrap();
    save(&one, 3, finish(Outcome::Done)).await.unwrap();
    let waiting = wait(&one).await;
    one.left_running(&ended()).await.unwrap();
    assert!(called(waiting).await);
    no_launch(subject).await;

    // Not a run that ended in another way, nor for a runner that is gone.
    save(&one, 4, finish(Outcome::Stopped)).await.unwrap();
    one.left_running(&ended()).await.unwrap();
    assert_eq!(status(subject, &run).await, Status::Stopped);
    subject.ended(&first, "It is gone.").await;
    app.send_message(&run.id, "more").await.unwrap();
    let (second, _) = subject.launches().next().await;
    let late = one.left_running(&ended()).await;
    assert_eq!(code(late), Code::Replaced);
    let two = runner(subject, &second);
    save(&two, 5, Change::TAKE_INPUTS).await.unwrap();
    save(&two, 6, finish(Outcome::Done)).await.unwrap();
    subject.ended(&second, "It is gone.").await;
    two.left_running(&ended()).await.unwrap();
    assert_eq!(status(subject, &run).await, Status::Done);
    no_launch(subject).await;
}

pub async fn a_message_is_read_now(subject: &impl Subject) {
    let app = app(subject);
    let (run, first) = start(subject, "go").await;
    let one = runner(subject, &first);
    save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
    let told = tokio::spawn({
        let one = one.clone();
        async move { one.stopped().await }
    });
    // Nothing to read is nothing to hurry for.
    app.read_now(&run.id).await.unwrap();
    app.send_message(&run.id, "also this").await.unwrap();
    timeout(Duration::from_secs(1), one.wrote()).await.unwrap();
    let early = timeout(Duration::from_millis(300), one.hurried()).await;
    assert!(early.is_err(), "it may read that after its step");
    app.read_now(&run.id).await.unwrap();
    let hurried = timeout(Duration::from_secs(1), one.hurried()).await;
    hurried.unwrap();
    // Once for each time, and not for what the user does after.
    app.stop_subagent(&run.id, "call-1").await.unwrap();
    let again = timeout(Duration::from_millis(300), one.hurried()).await;
    assert!(again.is_err() && !told.is_finished());

    save(&one, 1, Change::TAKE_INPUTS).await.unwrap();
    let done = Change::Finish {
        outcome: Outcome::Done,
    };
    save(&one, 2, done).await.unwrap();
    app.read_now(&run.id).await.unwrap();
    assert_eq!(status(subject, &run).await, Status::Done);
    no_launch(subject).await;
}

pub async fn a_message_is_taken_back_until_it_is_read(subject: &impl Subject) {
    let app = app(subject);
    let [red, clear] = [RED, CLEAR].map(picture);
    let with = |text: &str, pictures: &[&Picture]| Message {
        text: text.into(),
        images: pictures.iter().copied().cloned().collect(),
    };
    let (run, first) = start(subject, "go").await;
    let one = runner(subject, &first);
    let unsend = async |at, text: &str| app.unsend(&run.id, at, text).await.unwrap();
    let waiting = async || app.look(&run.id, 0).await.unwrap().1;
    // It alone set the run going, whose agent is about to read it.
    assert_eq!(unsend(0, "go").await, None);
    save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
    assert_eq!(unsend(0, "go").await, None, "it was read");

    // They come back as they were sent, whichever is meant, and the runner
    // looks again each time.
    let told = tokio::spawn({
        let one = one.clone();
        async move { one.stopped().await }
    });
    let shown = with("look", &[&red, &clear, &red]);
    for message in [
        shown.clone(),
        with("b", &[]),
        with("", &[&red]),
        with("b", &[]),
    ] {
        app.send_message(&run.id, message).await.unwrap();
    }
    let wrote = async || timeout(Duration::from_secs(1), one.wrote()).await;
    while timeout(Duration::from_millis(300), one.wrote())
        .await
        .is_ok()
    {}
    assert_eq!(unsend(3, "b").await, Some(with("b", &[])));
    wrote().await.unwrap();
    assert_eq!(waiting().await, ["look [3 images]", "b", "[1 image]"]);
    // Never another than the user saw, and wherever it is by now.
    assert_eq!(unsend(1, "c").await, None);
    assert_eq!(unsend(9, "look [3 images]").await, Some(shown));
    assert_eq!(waiting().await, ["b", "[1 image]"]);
    // An image goes once nothing names it.
    let kept = async |picture: &Picture| app.image(&run.id, &picture.image.id).await.unwrap();
    assert_eq!(kept(&clear).await, None);
    assert_eq!(kept(&red).await.as_ref(), Some(&red));

    // The agent is not given it, and has what it was given.
    assert_eq!(unsend(0, "b").await, Some(with("b", &[])));
    let taken = save(&one, 1, Change::TAKE_INPUTS).await.unwrap();
    assert_eq!(taken, saved(2, [with("", &[&red]).event()]));
    assert_eq!(unsend(0, "[1 image]").await, None);
    assert_eq!(kept(&red).await.as_ref(), Some(&red));

    // As the turn goes on without it, so it ends.
    app.send_message(&run.id, "wait").await.unwrap();
    assert_eq!(unsend(0, "wait").await, Some(with("wait", &[])));
    let done = Change::Finish {
        outcome: Outcome::Done,
    };
    assert_eq!(save(&one, 2, done).await.unwrap(), saved(3, []));
    assert_eq!(status(subject, &run).await, Status::Done);
    // What sets it going again stays, unless there is more.
    app.send_message(&run.id, "again").await.unwrap();
    let (second, _) = subject.launches().next().await;
    assert_eq!(unsend(0, "again").await, None);
    app.send_message(&run.id, "and this").await.unwrap();
    assert_eq!(unsend(0, "again").await, Some(with("again", &[])));
    assert_eq!(unsend(0, "and this").await, None);
    assert_eq!(waiting().await, ["and this"]);

    // Nobody is about to read what a runner that is gone has left.
    subject.ended(&second, "It is gone.").await;
    assert_eq!(status(subject, &run).await, Status::Interrupted);
    assert_eq!(unsend(0, "and this").await, Some(with("and this", &[])));
    assert_eq!(status(subject, &run).await, Status::Interrupted);
    no_launch(subject).await;
    assert_eq!(code(app.unsend("none", 0, "go").await), Code::NotFound);
    drop(told);
}

pub async fn a_watch_carries_on_from_any_event(subject: &impl Subject) {
    let app = app(subject);
    let (run, first) = start(subject, "go").await;
    let one = runner(subject, &first);
    let mut all = app.watch_run(&run.id, 0).await.unwrap();
    assert_eq!(next(&mut all).await, Update::Waiting(vec!["go".into()]));

    save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
    saw(&mut all, 1, user("go")).await;
    assert_eq!(next(&mut all).await, Update::Waiting(vec![]));
    save(&one, 1, append([reply("one"), reply("two")]))
        .await
        .unwrap();
    saw(&mut all, 2, reply("one")).await;
    saw(&mut all, 3, reply("two")).await;

    // Live text that follows the last event, and none that does not.
    live(&one, 3, [Live::Text("Hel".into())]).await;
    assert_eq!(next(&mut all).await, text("Hel"));
    live(&one, 2, [Live::Text("stale".into())]).await;
    live(&one, 3, [Live::Text("lo".into())]).await;
    assert_eq!(next(&mut all).await, text("lo"));

    // From the middle: the rest, then the reply so far.
    let mut later = app.watch_run(&run.id, 2).await.unwrap();
    saw(&mut later, 3, reply("two")).await;
    assert_eq!(next(&mut later).await, Update::Waiting(vec![]));
    assert_eq!(next(&mut later).await, text("Hello"));

    live(&one, 3, [Live::Restart, Live::Text("Hi".into())]).await;
    assert_eq!(next(&mut all).await, Update::Live(Live::Restart));
    assert_eq!(next(&mut all).await, text("Hi"));

    // The model's thinking comes before the reply's text, also to a watch
    // that starts midway, and goes with it when the reply starts again.
    live(&one, 3, [Live::Thinking("**Plan**".into())]).await;
    assert_eq!(next(&mut all).await, thinking("**Plan**"));
    live(
        &one,
        3,
        [Live::Thinking(" ahead".into()), Live::Text("!".into())],
    )
    .await;
    assert_eq!(next(&mut all).await, thinking(" ahead"));
    assert_eq!(next(&mut all).await, text("!"));
    let mut later = app.watch_run(&run.id, 3).await.unwrap();
    assert_eq!(next(&mut later).await, Update::Waiting(vec![]));
    assert_eq!(next(&mut later).await, thinking("**Plan** ahead"));
    assert_eq!(next(&mut later).await, text("Hi!"));
    live(&one, 3, [Live::Restart, Live::Text("Hi".into())]).await;
    assert_eq!(next(&mut all).await, Update::Live(Live::Restart));
    assert_eq!(next(&mut all).await, text("Hi"));
    save(&one, 3, append([reply("Hi")])).await.unwrap();
    saw(&mut all, 4, reply("Hi")).await;
    live(&one, 3, [Live::Text("late".into())]).await;
    app.send_message(&run.id, "more").await.unwrap();
    assert_eq!(next(&mut all).await, Update::Waiting(vec!["more".into()]));
    let quiet = timeout(Duration::from_millis(300), all.recv()).await;
    assert!(quiet.is_err(), "{quiet:?}");
}

/// The subject's GitHub takes any token as `octocat`'s, except one that ends
/// in `refused`.
pub async fn the_github_token_goes_only_to_the_runs_pod_and_the_app(subject: &impl Subject) {
    const SECRET: &str = "github_pat_6c1d0e83";
    let app = app(subject);
    let (run, first) = start(subject, "go").await;
    let pod = runner(subject, &first);
    assert_eq!(app.github().await.unwrap(), GitHubStatus::default());
    assert_eq!(app.github_token().await.unwrap(), None);
    assert_eq!(pod.load().await.unwrap().github, None);

    let push = |token: &str| PushGitHub {
        token: token.into(),
    };
    for bad in ["", "two words", "github_pat_refused"] {
        assert_eq!(code(app.push_github(&push(bad)).await), Code::BadRequest);
    }
    assert_eq!(app.github().await.unwrap(), GitHubStatus::default());

    let pushed = push(&format!(" {SECRET}\n"));
    assert!(!format!("{pushed:?}").contains(SECRET));
    let account = app.push_github(&pushed).await.unwrap().account.unwrap();
    assert_eq!((account.login.as_str(), account.limited), ("octocat", true));

    // The app gets it on asking, and a pod only with its own run, while it is
    // in charge.
    let lent = app.github_token().await.unwrap().unwrap();
    assert_eq!(
        (lent.token.as_str(), lent.login.as_str()),
        (SECRET, "octocat")
    );
    let github = pod.load().await.unwrap().github.unwrap();
    assert_eq!(
        (github.token.as_str(), github.login.as_str()),
        (SECRET, "octocat")
    );
    let token = subject.runner_token(&first);
    let install = subject.install_token();
    let at = |route: &str| route.replace("{run}", &run.id);
    use reqwest::Method as M;
    for (method, path, token) in [
        (M::GET, at(routes::GITHUB), &install),
        (M::GET, at(routes::GITHUB), &token),
        (M::GET, at(routes::GITHUB_TOKEN), &token),
        (M::PUT, at(routes::GITHUB), &token),
        (M::DELETE, at(routes::GITHUB), &token),
        (M::GET, at(routes::RUN), &install),
        (M::GET, at(routes::RUNNER), &install),
    ] {
        let body = (method == M::PUT).then(|| json!({"token": "github_pat_other"}));
        let (_, reply) = raw(subject, method.clone(), &path, Some(token), body).await;
        assert!(!reply.contains(SECRET), "{method} {path}: {reply}");
    }
    assert_eq!(pod.load().await.unwrap().github.unwrap().token, SECRET);
    subject.ended(&first, "gone").await;
    assert_eq!(code(pod.load().await), Code::Replaced);

    // Another takes its place, and then there is none.
    let classic = app.push_github(&push("ghp_classic")).await.unwrap();
    assert!(!classic.account.unwrap().limited);
    app.delete_github().await.unwrap();
    app.delete_github().await.unwrap();
    assert_eq!(app.github().await.unwrap(), GitHubStatus::default());
    assert_eq!(app.github_token().await.unwrap(), None);
}

pub async fn switching_providers_takes_effect_on_the_next_turn(subject: &impl Subject) {
    use runner_core::Provider::Claude;
    let client = app(subject);
    client.push_login(ChatGpt, &login("gpt")).await.unwrap();
    client.push_login(Claude, &login("claude")).await.unwrap();
    let (run, first) = start(subject, "one").await;
    let pod = runner(subject, &first);
    assert_eq!(pod.load().await.unwrap().run.model, "gpt-test");
    save(&pod, 0, Change::TAKE_INPUTS).await.unwrap();

    // A reload can pick up another level for this same model.
    client
        .change_run(
            &run.id,
            &ChangeRun {
                effort: Some("low".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(pod.load().await.unwrap().run.effort.as_deref(), Some("low"));

    let change = ChangeRun {
        model: Some("claude-sonnet-4-6".into()),
        effort: Some("high".into()),
        ..Default::default()
    };
    let changed = client.change_run(&run.id, &change).await.unwrap();
    assert_eq!(changed.model, "claude-sonnet-4-6");
    assert_eq!(pod.load().await.unwrap().run.effort.as_deref(), Some("low"));
    assert_eq!(pod.load().await.unwrap().run.model, "gpt-test");
    assert_eq!(pod.token_for(ChatGpt).await.unwrap().access_token, "gpt");
    assert_eq!(code(pod.token_for(Claude).await), Code::Forbidden);

    save(
        &pod,
        1,
        Change::Finish {
            outcome: Outcome::Done,
        },
    )
    .await
    .unwrap();
    let waiting = wait(&pod).await;
    client.send_message(&run.id, "two").await.unwrap();
    assert!(called(waiting).await);
    assert_eq!(pod.load().await.unwrap().run.model, changed.model);
    assert_eq!(
        pod.load().await.unwrap().run.effort.as_deref(),
        Some("high")
    );
    assert_eq!(pod.token_for(Claude).await.unwrap().access_token, "claude");
    assert_eq!(code(pod.token_for(ChatGpt).await), Code::Forbidden);
    client.delete_run(&run.id).await.unwrap();
    assert_eq!(code(pod.token_for(Claude).await), Code::Replaced);
}

pub async fn runs_only_receive_their_own_providers_token(subject: &impl Subject) {
    use runner_core::Provider::Claude;

    let client = app(subject);
    client.push_login(ChatGpt, &login("chatgpt")).await.unwrap();
    client
        .push_login(
            Claude,
            &PushLogin {
                account_id: Some("claude-uuid".into()),
                refresh_token: "claude-secret".into(),
                ..login("claude")
            },
        )
        .await
        .unwrap();
    assert_eq!(
        client.login(Claude).await.unwrap().account_id.as_deref(),
        Some("claude-uuid")
    );
    assert_eq!(
        client.login(ChatGpt).await.unwrap().account_id.as_deref(),
        Some("acct_1")
    );
    let (run, first) = start(subject, "one").await;
    let mut new = new_run("two");
    new.model = runner_core::claude::DEFAULT_MODEL.into();
    client.create_run(&new).await.unwrap();
    let (second, _) = subject.launches().next().await;
    let gpt = runner(subject, &first);
    let claude = runner(subject, &second);
    assert_eq!(
        gpt.token_for(ChatGpt).await.unwrap().access_token,
        "chatgpt"
    );
    assert_eq!(
        claude.token_for(Claude).await.unwrap().access_token,
        "claude"
    );
    // Asking for a token before loading the run must also pin the turn:
    // a change in between must not hand this runner both subscriptions.
    let change = ChangeRun {
        model: Some(new.model),
        ..Default::default()
    };
    client.change_run(&run.id, &change).await.unwrap();
    assert_eq!(code(gpt.token_for(Claude).await), Code::Forbidden);
    assert_eq!(gpt.load().await.unwrap().run.model, "gpt-test");
    assert_eq!(code(claude.token_for(ChatGpt).await), Code::Forbidden);
    let pod = Client::new(&subject.url(), &subject.runner_token(&second)).unwrap();
    assert_eq!(code(pod.delete_login(Claude).await), Code::Forbidden);
    assert_eq!(code(pod.access_token(Claude).await), Code::Forbidden);

    // A rejection reported after a token was replaced gets the new access
    // token. The caller still cannot ask for another run's subscription.
    let old = Some(runner_core::RejectedToken::of("stale"));
    for (own, other, provider, token) in [
        (&claude, &gpt, Claude, "claude"),
        (&gpt, &claude, ChatGpt, "chatgpt"),
    ] {
        let access = runner_core::Tokens::access_token(own, provider, old);
        assert_eq!(access.await.unwrap().api_key.expose(), token);
        let access = client.access_after(provider, old).await.unwrap();
        assert_eq!(access.access_token, token);
        assert!(
            runner_core::Tokens::access_token(other, provider, old)
                .await
                .is_err()
        );
    }

    client.delete_login(Claude).await.unwrap();
    assert!(!client.login(Claude).await.unwrap().signed_in);
    assert_eq!(code(claude.token_for(Claude).await), Code::SignedOut);
    assert_eq!(
        gpt.token_for(ChatGpt).await.unwrap().access_token,
        "chatgpt"
    );
}

pub async fn a_subagents_subscription_is_available_only_while_it_works(subject: &impl Subject) {
    use runner_core::Provider::{Claude, Copilot};

    let client = app(subject);
    let (run, first) = start(subject, "Review the UI").await;
    let pod = runner(subject, &first);
    let token = subject.runner_token(&first);
    let path = routes::COPILOT_RUNNER_MODELS.replace("{run}", &run.id);
    let (status, body) = raw(subject, reqwest::Method::GET, &path, Some(&token), None).await;
    assert_eq!((status, body.as_str()), (200, "[]"));
    client.push_login(ChatGpt, &login("gpt")).await.unwrap();
    client.push_login(Copilot, &login("session")).await.unwrap();
    save(&pod, 0, Change::TAKE_INPUTS).await.unwrap();
    let model = "copilot/claude-fable-5.2";
    let hand = Event::Assistant {
        text: String::new(),
        calls: vec![Call {
            id: "review".into(),
            name: runner_core::subagents::TOOL.into(),
            arguments: json!({"description":"review", "task":"Check the UI.", "model":model}),
        }],
        usage: Default::default(),
        compacted: false,
        paused: false,
        native: Default::default(),
    };
    save(&pod, 1, append([hand])).await.unwrap();
    // A request from the model alone isn't an accepted choice.
    assert_eq!(code(pod.token_for(Copilot).await), Code::Forbidden);
    let started = Event::ToolResult {
        call_id: "review".into(),
        status: ToolStatus::Running,
        output: "Started.".into(),
        images: vec![],
        subagent: Some(runner_core::subagents::Choice {
            model: model.into(),
            effort: Some("xhigh".into()),
        }),
        page: None,
    };
    save(&pod, 2, append([started])).await.unwrap();
    assert_eq!(
        pod.token_for(Copilot).await.unwrap().access_token,
        "session"
    );
    assert_eq!(pod.token_for(ChatGpt).await.unwrap().access_token, "gpt");
    assert_eq!(code(pod.token_for(Claude).await), Code::Forbidden);
    let ended = Event::Subagent {
        call_id: "review".into(),
        event: Box::new(Event::Finished {
            outcome: Outcome::Done,
        }),
        from: Sender::Itself,
    };
    save(&pod, 3, append([ended])).await.unwrap();
    assert_eq!(code(pod.token_for(Copilot).await), Code::Forbidden);
    client
        .message_subagent(&run.id, "review", "Look again.")
        .await
        .unwrap();
    save(&pod, 4, Change::TAKE_INPUTS).await.unwrap();
    assert_eq!(
        pod.token_for(Copilot).await.unwrap().access_token,
        "session"
    );
    assert_eq!(pod.load().await.unwrap().run.model, "gpt-test");
}

pub async fn copilot_lends_only_the_session_to_its_own_pod(subject: &impl Subject) {
    use runner_core::Provider::{Claude, Copilot};

    const GRANT: &str = "github-grant-for-copilot-only";
    let client = app(subject);
    let pushed = PushLogin {
        refresh_token: GRANT.into(),
        account_id: None,
        ..login("session")
    };
    let wrong = PushLogin {
        access_token: GRANT.into(),
        ..pushed.clone()
    };
    assert_eq!(
        code(client.push_login(Copilot, &wrong).await),
        Code::BadRequest
    );
    for secret in [GRANT, pushed.access_token.as_str()] {
        let wrong = PushLogin {
            account_id: Some(format!(" {secret} ")),
            ..pushed.clone()
        };
        assert!(!format!("{wrong:?}").contains(secret));
        assert_eq!(
            code(client.push_login(Copilot, &wrong).await),
            Code::BadRequest
        );
    }
    assert_eq!(code(client.limits(Copilot).await), Code::SignedOut);
    client.push_login(Copilot, &pushed).await.unwrap();
    assert!(client.login(Copilot).await.unwrap().signed_in);
    assert!(client.github_token().await.unwrap().is_none());
    let (_, other) = start(subject, "one").await;
    let other = runner(subject, &other);
    assert_eq!(code(other.token_for(Copilot).await), Code::Forbidden);

    let mut new = new_run("two");
    new.model = Copilot.default_model().into();
    client.create_run(&new).await.unwrap();
    let (own, _) = subject.launches().next().await;
    let pod = runner(subject, &own);
    assert_eq!(code(pod.token_for(ChatGpt).await), Code::Forbidden);
    assert_eq!(code(pod.token_for(Claude).await), Code::Forbidden);
    assert_eq!(
        pod.token_for(Copilot).await.unwrap().access_token,
        "session"
    );

    // Inspect the wire too: deserializing an AccessToken ignores extra fields.
    let install = subject.install_token();
    let token = subject.runner_token(&own);
    let (status, reply) = raw(
        subject,
        reqwest::Method::GET,
        routes::COPILOT_LIMITS,
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, 403);
    assert!(!reply.contains(GRANT));
    let path = routes::COPILOT_RUNNER_TOKEN.replace("{run}", &new.id);
    let stale = serde_json::to_value(runner_core::RejectedToken::of("old")).unwrap();
    for (route, caller) in [
        (routes::COPILOT_LOGIN_TOKEN, &install),
        (path.as_str(), &token),
    ] {
        for (method, body) in [
            (reqwest::Method::GET, None),
            (reqwest::Method::POST, Some(stale.clone())),
        ] {
            let (status, reply) = raw(subject, method, route, Some(caller), body).await;
            assert_eq!(status, 200);
            assert!(reply.contains("session") && !reply.contains(GRANT));
        }
    }
    client.delete_login(Copilot).await.unwrap();
    assert_eq!(code(pod.token_for(Copilot).await), Code::SignedOut);
}

pub async fn slack_requires_the_app_and_never_echoes_bad_input(subject: &impl Subject) {
    use reqwest::Method as M;

    let (_, first) = start(subject, "go").await;
    let pod = subject.runner_token(&first);
    let install = subject.install_token();
    // A token in a boolean field would be quoted in serde's error.
    const SECRET: &str = "made-up-slack-secret";
    let tokens = json!({"app": SECRET, "bot": SECRET, "user": SECRET, "remove_user": SECRET});
    let probe = json!({"version": 1, "owner": "U1", "tokens": tokens});
    let update = json!({"version": 1, "config": slack::Config::default(), "tokens": tokens});
    let change = json!({"version": SECRET, "from": SECRET, "to": SECRET});
    let of_project = |route: &str| route.replace("{project}", SECRET);
    for (method, path, body) in [
        (M::GET, routes::SLACK, None),
        (M::POST, routes::SLACK_CHECK, Some(probe.clone())),
        (M::PUT, routes::SLACK, Some(update.clone())),
        (M::DELETE, routes::SLACK, None), // Missing version.
        (M::GET, routes::SLACK_CONNECTIONS, None),
        (M::POST, routes::SLACK_CONNECTIONS, Some(change)),
        (
            M::POST,
            &of_project(routes::PROJECT_SLACK_CHECK),
            Some(probe),
        ),
        (M::PUT, &of_project(routes::PROJECT_SLACK), Some(update)),
        (M::DELETE, &of_project(routes::PROJECT_SLACK), None),
    ] {
        // Check the caller before reading even a malformed request.
        for (token, expected) in [(None, 401), (Some(pod.as_str()), 403)] {
            let (status, reply) = raw(subject, method.clone(), path, token, body.clone()).await;
            assert_eq!(status, expected, "{method} {path}");
            assert!(!reply.contains(SECRET));
        }
        if method != M::GET {
            let (status, reply) = raw(subject, method, path, Some(&install), body).await;
            assert_eq!(status, 400);
            assert!(!reply.contains(SECRET));
            let error: Error = serde_json::from_str(&reply).unwrap();
            assert_eq!(error.code, Code::BadRequest);
        }
    }
    // A project it can't read must not pass for none, which has one too.
    let unread = routes::PROJECT_SLACK.replace("{project}", "%FF");
    let (status, _) = raw(subject, M::GET, &unread, Some(&install), None).await;
    assert_eq!(status, 400);
}

pub async fn the_refresh_token_never_comes_out(subject: &impl Subject) {
    const SECRET: &str = "refresh-6c1d0e83-never-shown";
    let app = app(subject);
    assert_eq!(app.login(ChatGpt).await.unwrap(), LoginStatus::default());
    assert_eq!(code(app.access_token(ChatGpt).await), Code::SignedOut);
    let pushed = PushLogin {
        refresh_token: SECRET.into(),
        ..login("access")
    };
    assert!(!format!("{pushed:?}").contains(SECRET));
    let (run, first) = start(subject, "go").await;
    let pod = subject.runner_token(&first);
    let install = subject.install_token();
    let at = |route: &str| route.replace("{run}", &run.id);
    let pushed = serde_json::to_value(&pushed).unwrap();
    let wrong = json!({"access_token": SECRET, "refresh_token": SECRET, "expires_at": SECRET});
    let refused = serde_json::to_value(runner_core::RejectedToken::of("stale")).unwrap();
    use reqwest::Method as M;
    let requests = [
        (M::PUT, at(routes::LOGIN), &install, Some(pushed.clone())),
        (M::PUT, at(routes::LOGIN), &install, Some(wrong.clone())),
        (M::PUT, at(routes::LOGIN), &pod, Some(pushed)),
        (M::GET, at(routes::LOGIN), &install, None),
        (M::GET, at(routes::LOGIN_TOKEN), &install, None),
        (
            M::POST,
            at(routes::LOGIN_TOKEN),
            &install,
            Some(refused.clone()),
        ),
        (M::POST, at(routes::LOGIN_TOKEN), &install, Some(wrong)),
        (M::GET, at(routes::RUNNER_TOKEN), &pod, None),
        (M::POST, at(routes::RUNNER_TOKEN), &pod, Some(refused)),
        (M::GET, at(routes::RUNNER), &pod, None),
        (M::GET, at(routes::RUNS), &install, None),
    ];
    for (method, path, token, body) in requests {
        let (status, body) = raw(subject, method, &path, Some(token.as_str()), body).await;
        assert!(!body.contains(SECRET), "{path} ({status}): {body}");
    }
    assert!(!format!("{:?}", events(subject, &run.id).await).contains(SECRET));

    let signed_in = LoginStatus {
        signed_in: true,
        account_id: Some("acct_1".into()),
    };
    assert_eq!(app.login(ChatGpt).await.unwrap(), signed_in);
    assert_eq!(
        app.access_token(ChatGpt).await.unwrap().access_token,
        "access"
    );
    let one = runner(subject, &first);
    assert_eq!(one.token().await.unwrap().access_token, "access");
    app.delete_login(ChatGpt).await.unwrap();
    assert_eq!(app.login(ChatGpt).await.unwrap(), LoginStatus::default());
    assert_eq!(code(app.access_token(ChatGpt).await), Code::SignedOut);
    assert_eq!(code(one.token().await), Code::SignedOut);
}

pub async fn automations_start_ordinary_runs_without_changing_the_schedule(subject: &impl Subject) {
    use crate::automation::{Action, Change, Spec, Target};

    let app = app(subject);
    let new = new_run("Summarize the changes");
    let mut spec = Spec {
        name: "Morning review".into(),
        prompt: new.prompt,
        model: new.model,
        effort: Some("high".into()),
        cron: "0 8 * * MON-FRI".into(),
        timezone: "Europe/London".into(),
        target: Target::Folder {
            folder: "/tmp/project".into(),
        },
    };
    let local = Change::create(spec.clone());
    assert_eq!(code(app.change_automation(&local).await), Code::BadRequest);
    spec.target = Target::Repository {
        repo: new.repo.clone(),
        branch: new.branch.clone(),
    };
    let create = Change::create(spec.clone());
    app.change_automation(&create).await.unwrap();
    let first = app.automations().await.unwrap().pop().unwrap();
    assert_eq!(first.spec, spec);
    assert!(first.next_at.is_some());
    assert!(first.recent.is_empty());
    assert!(app.runs().await.unwrap().is_empty());
    app.change_automation(&first.change(Action::Pause))
        .await
        .unwrap();
    assert_eq!(
        code(app.change_automation(&first.change(Action::Delete)).await),
        Code::Conflict
    );
    let paused = app.automations().await.unwrap().pop().unwrap();
    assert!(paused.next_at.is_none());
    let once = paused.change(Action::Run {
        run: new.id.clone(),
    });
    app.change_automation(&once).await.unwrap();
    app.change_automation(&once).await.unwrap();
    let (started, run) = subject.launches().next().await;
    assert_eq!(started.run, new.id);
    assert_eq!(run.title, spec.name);
    assert_eq!(run.model, spec.model);
    assert_eq!(run.effort, spec.effort);
    assert_eq!((run.repo, run.branch), (new.repo, new.branch));
    let listed = app.automations().await.unwrap().pop().unwrap();
    assert_eq!(listed.next_at, None);
    assert_eq!(listed.recent.len(), 1);
    assert_eq!(listed.recent[0].run, new.id);
    assert!(listed.recent[0].manual);
    let busy = listed.change(Action::Run {
        run: new_run("other").id,
    });
    assert_eq!(code(app.change_automation(&busy).await), Code::Conflict);
    app.change_automation(&listed.change(Action::Resume))
        .await
        .unwrap();
    let saved = app.automations().await.unwrap().pop().unwrap();
    assert!(saved.next_at.is_some());
    app.change_automation(&saved.change(Action::Delete))
        .await
        .unwrap();
    assert!(app.automations().await.unwrap().is_empty());
    assert_eq!(app.run(&new.id).await.unwrap().status, Status::Running);
    no_launch(subject).await;
}

pub async fn a_run_is_made_once_and_listed(subject: &impl Subject) {
    let app = app(subject);
    let mut list = app.watch_runs().await.unwrap();
    assert!(next(&mut list).await.is_empty());

    let new = new_run("Fix the build\nand the tests");
    let run = app.create_run(&new).await.unwrap();
    assert_eq!(run.title, "Fix the build");
    assert_eq!(run.status, Status::Running);
    assert_eq!(app.create_run(&new).await.unwrap().id, run.id);
    let (runner, launched) = subject.launches().next().await;
    assert_eq!(
        (runner.run.as_str(), launched.id.as_str()),
        (&*run.id, &*run.id)
    );
    no_launch(subject).await;
    loop {
        if let [listed] = &next(&mut list).await[..] {
            assert_eq!(listed.id, run.id);
            break;
        }
    }

    // Newest activity first.
    let other = start(subject, "other").await.0;
    assert_eq!(app.runs().await.unwrap()[0].id, other.id);
    tokio::time::sleep(Duration::from_millis(5)).await;
    app.send_message(&run.id, "more").await.unwrap();
    assert_eq!(app.runs().await.unwrap()[0].id, run.id);
    no_launch(subject).await;

    // What is wrong is said, and nothing is made.
    for bad in [
        NewRun {
            prompt: " ".into(),
            ..new_run("x")
        },
        NewRun {
            repo: "git@github.com:team/repo.git".into(),
            ..new_run("x")
        },
        NewRun {
            id: "7".into(),
            ..new_run("x")
        },
        NewRun {
            model: "copilot/".into(),
            ..new_run("x")
        },
    ] {
        assert_eq!(code(app.create_run(&bad).await), Code::BadRequest);
    }
    assert_eq!(code(app.send_message(&run.id, " ").await), Code::BadRequest);
    let missing = uuid::Uuid::now_v7().to_string();
    assert_eq!(code(app.run(&missing).await), Code::NotFound);
    assert_eq!(code(app.send_message(&missing, "hi").await), Code::NotFound);
    assert_eq!(
        code(app.answer(&missing, "c1", Answer::No).await),
        Code::NotFound
    );
    assert_eq!(code(app.cancel_run(&missing).await), Code::NotFound);
    assert_eq!(code(app.watch_run(&missing, 0).await), Code::NotFound);
    assert_eq!(app.runs().await.unwrap().len(), 2);
}

pub async fn a_run_gets_another_name_and_model(subject: &impl Subject) {
    let app = app(subject);
    let (run, first) = start(subject, "Fix the build").await;
    let other = start(subject, "other").await.0;
    let mut list = app.watch_runs().await.unwrap();
    next(&mut list).await;

    let title = |title: &str| ChangeRun {
        title: Some(title.into()),
        ..ChangeRun::default()
    };
    let model = |model: &str| ChangeRun {
        model: Some(model.into()),
        ..ChangeRun::default()
    };
    let effort = |effort: &str| ChangeRun {
        effort: Some(effort.into()),
        ..ChangeRun::default()
    };
    let named = app.change_run(&run.id, &title("  Build\nfixes ")).await;
    let named = named.unwrap();
    assert_eq!((&*named.title, &*named.model), ("Build", "gpt-test"));
    let changed = app.change_run(&run.id, &model("gpt-other")).await.unwrap();
    assert_eq!(
        (&*changed.title, &*changed.model, changed.updated_at),
        ("Build", "gpt-other", named.updated_at)
    );
    assert_eq!(app.run(&run.id).await.unwrap(), changed);
    // Watchers see it, and it does not count as activity.
    loop {
        let runs = next(&mut list).await;
        if runs[1] == changed {
            assert_eq!(runs[0].id, other.id);
            break;
        }
    }
    // The runner, at its next turn.
    let loaded = runner(subject, &first).load().await.unwrap();
    assert_eq!(loaded.run.model, "gpt-other");
    assert_eq!(loaded.run.effort, None, "none chosen, so none is sent");
    let thinks = app.change_run(&run.id, &effort(" xhigh ")).await.unwrap();
    assert_eq!(
        (&*thinks.model, thinks.effort.as_deref()),
        ("gpt-other", Some("xhigh"))
    );
    let loaded = runner(subject, &first).load().await.unwrap();
    assert_eq!(loaded.run.effort.as_deref(), Some("xhigh"));
    let changed = app.change_run(&run.id, &model("gpt-other")).await.unwrap();
    assert_eq!(changed.effort.as_deref(), Some("xhigh"), "it stays");
    // A new run starts with the level it is given.
    let new = NewRun {
        effort: Some("low".into()),
        ..new_run("think less")
    };
    let made = app.create_run(&new).await.unwrap();
    assert_eq!(made.effort.as_deref(), Some("low"));
    subject.launches().next().await;

    for bad in [
        title(" \n "),
        model(" "),
        model("gpt 5"),
        model(" copilot/ "),
        model("copilot/nested/model"),
        effort("very high"),
    ] {
        assert_eq!(code(app.change_run(&run.id, &bad).await), Code::BadRequest);
    }
    let missing = uuid::Uuid::now_v7().to_string();
    let lost = app.change_run(&missing, &title("x")).await;
    assert_eq!(code(lost), Code::NotFound);
    assert_eq!(app.run(&run.id).await.unwrap(), changed);
    no_launch(subject).await;
}

pub async fn a_deleted_run_leaves_nothing(subject: &impl Subject) {
    let app = app(subject);
    let (run, first) = start(subject, "go").await;
    let (kept, other) = start(subject, "other").await;
    let one = runner(subject, &first);
    save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
    save(&one, 1, append([reply("so far")])).await.unwrap();
    live(&one, 2, [Live::Text("and".into())]).await;
    app.send_message(&run.id, "unread").await.unwrap();
    let mut list = app.watch_runs().await.unwrap();
    assert_eq!(next(&mut list).await.len(), 2);
    let mut watched = app.watch_run(&run.id, 0).await.unwrap();
    next(&mut watched).await;
    let stopped = tokio::spawn({
        let one = one.clone();
        async move { one.stopped().await }
    });

    // Even while its agent is at work, and again if the reply is lost.
    app.delete_run(&run.id).await.unwrap();
    app.delete_run(&run.id).await.unwrap();
    assert_eq!(code(app.run(&run.id).await), Code::NotFound);
    assert_eq!(code(app.watch_run(&run.id, 0).await), Code::NotFound);
    assert_eq!(code(app.send_message(&run.id, "x").await), Code::NotFound);
    loop {
        if let [left] = &next(&mut list).await[..] {
            assert_eq!(left.id, kept.id);
            break;
        }
    }
    let ended = async { while watched.recv().await.is_some() {} };
    timeout(PATIENCE, ended).await.expect("its watch to end");

    // Its runner is to go, is stopped, and its disk is deleted.
    let told = timeout(PATIENCE, stopped).await.unwrap().unwrap();
    assert_eq!(told.unwrap(), Told::Replaced);
    let after = save(&one, 2, append([reply("more")])).await;
    assert_eq!(code(after), Code::Replaced);
    assert_eq!(code(one.load().await), Code::Replaced);
    assert_eq!(code(one.token().await), Code::Replaced);
    assert!(!one.next().await.unwrap());
    let deleted = async {
        while subject.launches().forgotten() != [run.id.clone()] {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    timeout(PATIENCE, deleted).await.expect("its disk to go");
    assert_eq!(subject.launches().stopped(), std::slice::from_ref(&first));
    subject.ended(&first, "It was stopped.").await;

    // Other runs go on.
    let two = runner(subject, &other);
    save(&two, 0, Change::TAKE_INPUTS).await.unwrap();
    assert_eq!(app.runs().await.unwrap().len(), 1);
    no_launch(subject).await;
}

pub async fn images_go_with_what_names_them(subject: &impl Subject) {
    let app = app(subject);
    let [one, two, three] = [RED, CLEAR, BLACK].map(picture);
    let with = |text: &str, pictures: &[&Picture]| Message {
        text: text.into(),
        images: pictures.iter().copied().cloned().collect(),
    };
    let (other, other_runner) = start(subject, "other").await;

    // A run can start with nothing else, and is made once.
    let new = NewRun {
        images: vec![one.clone()],
        ..new_run(" ")
    };
    let run = app.create_run(&new).await.unwrap();
    assert_eq!(run.title, "1 image");
    assert_eq!(app.create_run(&new).await.unwrap().id, run.id);
    let (first, _) = subject.launches().next().await;
    let waiting = app.look(&run.id, 0).await.unwrap().1;
    assert_eq!(waiting, ["[1 image]"]);
    app.send_message(&run.id, with("and these", &[&two, &one]))
        .await
        .unwrap();
    let waiting = app.look(&run.id, 0).await.unwrap().1;
    assert_eq!(waiting, ["[1 image]", "and these [2 images]"]);

    // The runner reads each with what it came with.
    let pod = runner(subject, &first);
    let taken = twice(&pod, 0, Change::TAKE_INPUTS).await;
    let said = [
        with("", &[&one]).event(),
        with("and these", &[&two, &one]).event(),
    ];
    assert_eq!(taken, saved(2, said.clone()));
    let seen = |image: &Image| {
        let (pod, image) = (pod.clone(), image.clone());
        async move { Store::picture(&pod, &image).await.unwrap() }
    };
    for picture in [&one, &two] {
        assert_eq!(seen(&picture.image).await.as_ref(), Some(picture));
        let shown = app.image(&run.id, &picture.image.id).await.unwrap();
        assert_eq!(shown.as_ref(), Some(picture));
    }

    // What it saves carries its own, which no one can ask for before.
    assert_eq!(seen(&three.image).await, None);
    let result = |pictures: &[&Picture]| Event::ToolResult {
        call_id: "c1".into(),
        status: ToolStatus::Ok,
        output: "a.png".into(),
        subagent: None,
        page: None,
        images: pictures
            .iter()
            .map(|picture| picture.image.clone())
            .collect(),
    };
    let append = |event, images: &[&Picture]| Change::Append {
        events: vec![event],
        images: images.iter().copied().cloned().collect(),
    };
    let mut lying = three.clone();
    lying.image.width = 2000;
    for bad in [
        append(result(&[&three]), &[]),
        append(result(&[]), &[&three]),
        append(result(&[&three]), &[&one]),
        append(result(&[&lying]), &[&three]),
        append(result(&[&three; MAX_IMAGES + 1]), &[&three]),
    ] {
        assert_eq!(code(save(&pod, 2, bad).await), Code::BadRequest);
    }
    assert_eq!(seen(&three.image).await, None);
    let shown = append(result(&[&three, &one]), &[&three, &one]);
    assert_eq!(twice(&pod, 2, shown).await, saved(3, []));
    assert_eq!(seen(&three.image).await, Some(three.clone()));
    // So does what a subagent saves.
    let its = |pictures: &[&Picture]| Event::Subagent {
        call_id: "h1".into(),
        event: Box::new(result(pictures)),
        from: Sender::Itself,
    };
    let bad = append(its(&[&three]), &[]);
    assert_eq!(code(save(&pod, 3, bad).await), Code::BadRequest);
    let shown = append(its(&[&three]), &[&three]);
    assert_eq!(twice(&pod, 3, shown).await, saved(4, []));
    let all = [
        said[0].clone(),
        said[1].clone(),
        result(&[&three, &one]),
        its(&[&three]),
    ];
    assert_eq!(events(subject, &run.id).await, all);

    // Only what was made to be kept, and only so many.
    let path = routes::MESSAGES.replace("{run}", &run.id);
    for images in [json!(["aGVsbG8="]), json!([""]), json!(["%"]), json!([GIF])] {
        let body = json!({"text": "look", "images": images});
        let token = subject.install_token();
        let post = reqwest::Method::POST;
        let (status, reply) = raw(subject, post, &path, Some(&token), Some(body)).await;
        assert_eq!(status, 400, "{reply}");
    }
    let many = with("look", &[&one; MAX_IMAGES + 1]);
    assert_eq!(
        code(app.send_message(&run.id, many).await),
        Code::BadRequest
    );

    // They are this run's alone, and go with it.
    let elsewhere = runner(subject, &other_runner);
    let theirs = Store::picture(&elsewhere, &one.image).await.unwrap();
    assert_eq!(theirs, None);
    assert_eq!(app.image(&other.id, &one.image.id).await.unwrap(), None);
    let pod_as_app = Client::new(&subject.url(), &subject.runner_token(&first)).unwrap();
    let asked = pod_as_app.image(&run.id, &one.image.id).await;
    assert_eq!(code(asked), Code::Forbidden);
    app.delete_run(&run.id).await.unwrap();
    assert_eq!(app.image(&run.id, &one.image.id).await.unwrap(), None);
}

/// The smallest images there are, each a PNG of one pixel.
const RED: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
const CLEAR: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
const BLACK: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";
const GIF: &str = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";

/// The setup the tests give: a web server whose header needs a value, a
/// command with keys written straight into it, a skill and an instruction.
fn a_setup(url: &str) -> Setup {
    let mut web = runner_core::mcp::Server::url(format!("{url}/mcp"));
    web.headers
        .insert("x-api-key".into(), "${NOTES_KEY}".into());
    let args = vec!["files".into(), "--key".into(), LITERAL_ARG.into()];
    let mut command = runner_core::mcp::Server::command("/usr/local/bin/npx", args);
    command.env.insert("FILES_KEY".into(), LITERAL_ENV.into());
    let skill_md = "---\nname: tidy\ndescription: Tidy up.\n---\n\nTidy.\n";
    Setup {
        instructions: Some("Use British spelling.".into()),
        reviewer: Some("Ask before publishing.".into()),
        auto_resume: true,
        skills: vec![SkillFiles {
            name: "tidy".into(),
            files: [("SKILL.md".to_owned(), skill_md.to_owned())].into(),
        }],
        servers: [("notes".to_owned(), web), ("files".to_owned(), command)].into(),
    }
}

/// What the user typed in for `${NOTES_KEY}`.
const NOTES_KEY: &str = "notes-key-6c1d0e83";
/// Keys written straight into the settings: a command's argument and
/// variable, and a web server's header and query.
const LITERAL_ARG: &str = "arg-key-6c1d0e83";
const LITERAL_ENV: &str = "env-key-6c1d0e83";
const LITERAL_HEADER: &str = "header-key-6c1d0e83";
const LITERAL_QUERY: &str = "query-key-6c1d0e83";

pub async fn the_setup_goes_in_and_its_secrets_never_come_out(subject: &impl Subject) {
    const SIGN_IN: &str = "sign-in-6c1d0e83";
    let app = app(subject);
    assert_eq!(app.setup().await.unwrap(), SetupStatus::default());
    let (run, first) = start(subject, "go").await;
    let pod = runner(subject, &first);
    assert_eq!(pod.load().await.unwrap().setup, None);

    let mut setup = a_setup("https://notes.example.com");
    let address =
        format!("https://user:{LITERAL_QUERY}@search.example.com/mcp?key={LITERAL_QUERY}");
    let mut literal = runner_core::mcp::Server::url(address);
    literal
        .headers
        .insert("authorization".into(), format!("Bearer {LITERAL_HEADER}"));
    setup.servers.insert("search".into(), literal);
    let in_path = runner_core::mcp::Server::url("https://keyed.example.com/${NOTES_KEY}/mcp");
    setup.servers.insert("keyed".into(), in_path);
    let push = PushSetup {
        setup: setup.clone(),
        values: [("NOTES_KEY".to_owned(), NOTES_KEY.to_owned())].into(),
    };
    assert!(!format!("{push:?}").contains(NOTES_KEY));
    let held = app.push_setup(&push).await.unwrap();
    assert_eq!(
        (&held.setup, &held.values[..]),
        (&setup, &["NOTES_KEY".to_owned()][..])
    );
    // A runner is told what each server is, and nothing that signs one in.
    let loaded = pod.load().await.unwrap().setup.unwrap();
    assert_eq!(loaded.instructions, setup.instructions);
    assert_eq!(loaded.reviewer, setup.reviewer);
    assert!(loaded.auto_resume);
    let search = &loaded.servers["search"];
    let shown = search.address.as_deref();
    assert_eq!(shown, Some("https://search.example.com/mcp"));
    // A value is never filled in for it.
    let keyed = loaded.servers["keyed"].address.as_deref();
    assert_eq!(keyed, Some("https://keyed.example.com/${NOTES_KEY}/mcp"));
    let files = &loaded.servers["files"];
    assert_eq!(
        (files.address.as_deref(), files.program.as_deref()),
        (None, Some("npx"))
    );

    let sign_in = PushSignIn {
        url: "https://notes.example.com/mcp".into(),
        sign_in: json!({"client_id": "c", "token_response": {"access_token": SIGN_IN}}).to_string(),
    };
    assert!(!format!("{sign_in:?}").contains(SIGN_IN));
    let held = app.push_sign_in(&sign_in).await.unwrap();
    assert_eq!(held.signed_in, std::slice::from_ref(&sign_in.url));

    // Neither comes out, to the app or a pod.
    let pod_token = subject.runner_token(&first);
    let install = subject.install_token();
    let at = |route: &str| route.replace("{run}", &run.id);
    use reqwest::Method as M;
    for (method, path, token) in [
        (M::GET, at(routes::SETUP), &install),
        (M::GET, at(routes::SETUP), &pod_token),
        (M::GET, at(routes::RUNNER), &pod_token),
        (M::GET, at(routes::SETUP_CHANGES), &install),
    ] {
        let (_, reply) = raw(subject, method.clone(), &path, Some(token), None).await;
        assert!(!reply.contains(NOTES_KEY), "{method} {path}: {reply}");
        assert!(!reply.contains(SIGN_IN), "{method} {path}: {reply}");
    }
    let (_, loaded) = raw(subject, M::GET, &at(routes::RUNNER), Some(&pod_token), None).await;
    for literal in [LITERAL_ARG, LITERAL_ENV, LITERAL_HEADER, LITERAL_QUERY] {
        assert!(
            !loaded.contains(literal),
            "a runner got {literal}: {loaded}"
        );
    }
    let stored = subject.stored().await;
    // It is what is kept, where there is anything to look at.
    assert!(
        stored.is_empty() || stored.contains("notes.example.com"),
        "{stored}"
    );
    for secret in [
        NOTES_KEY,
        SIGN_IN,
        LITERAL_ARG,
        LITERAL_ENV,
        LITERAL_HEADER,
        LITERAL_QUERY,
    ] {
        assert!(
            !stored.contains(secret),
            "{secret} is kept as text: {stored}"
        );
    }
    let (refused, _) = raw(subject, M::GET, routes::SETUP, Some(&pod_token), None).await;
    assert_eq!(refused, 403);

    // What cannot be kept is refused, and changes nothing.
    let mut named = setup.clone();
    let elsewhere = runner_core::mcp::Server::url("https://x.example.com");
    named.servers.insert("a__b".into(), elsewhere);
    let mut outside = setup.clone();
    outside.skills[0].files = [("../SKILL.md".to_owned(), String::new())].into();
    for bad in [named, outside] {
        let bad = PushSetup {
            setup: bad,
            values: Default::default(),
        };
        assert_eq!(code(app.push_setup(&bad).await), Code::BadRequest);
    }
    assert_eq!(app.setup().await.unwrap().setup, setup);

    let held = app.forget_sign_in(&sign_in.url).await.unwrap();
    assert!(held.signed_in.is_empty());
    assert_eq!(app.forget_sign_in(&sign_in.url).await.unwrap(), held);
}

pub async fn a_run_changes_the_setup_only_as_the_user_allowed(subject: &impl Subject) {
    use runner_core::event::Call;
    use runner_core::setup::{CHANGE, Change as SetupChange};
    let app = app(subject);
    let setup = a_setup("https://notes.example.com");
    let values = Default::default();
    app.push_setup(&PushSetup {
        setup: setup.clone(),
        values,
    })
    .await
    .unwrap();
    let (run, first) = start(subject, "Remember that I use tabs").await;
    let one = runner(subject, &first);
    let remember = SetupChange::Remember {
        text: "Indent with tabs.".into(),
    };
    let call = Call {
        id: "c1".into(),
        name: CHANGE.into(),
        arguments: json!({"change": "remember", "text": "Indent with tabs."}),
    };
    let made = Event::Assistant {
        text: String::new(),
        calls: vec![call],
        usage: Default::default(),
        compacted: false,
        paused: false,
        native: Default::default(),
    };
    save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
    save(&one, 1, append([made])).await.unwrap();
    // Not before the user is asked and says yes.
    assert_eq!(code(one.change_setup(&remember).await), Code::Forbidden);
    let question = Event::Asked {
        call_id: "c1".into(),
        tool: CHANGE.into(),
        scope: "Indent with tabs.".into(),
        reason: "Add this?".into(),
        reviewer: None,
        secrets: Vec::new(),
    };
    save(
        &one,
        2,
        Change::Wait {
            question: Some(question),
        },
    )
    .await
    .unwrap();
    assert_eq!(code(one.change_setup(&remember).await), Code::Replaced);
    app.answer(&run.id, "c1", Answer::Once).await.unwrap();
    let (second, _) = subject.launches().next().await;
    let two = runner(subject, &second);
    save(&two, 3, Change::TAKE_INPUTS).await.unwrap();

    // Only what was asked, and once however often it is sent.
    let other = SetupChange::RemoveServer {
        name: "notes".into(),
    };
    assert_eq!(code(two.change_setup(&other).await), Code::Forbidden);
    let held = two.change_setup(&remember).await.unwrap();
    let both = "Use British spelling.\n\nIndent with tabs.";
    assert_eq!(held.instructions.as_deref().map(str::trim), Some(both));
    assert!(!format!("{held:?}").contains(LITERAL_ENV));
    assert_eq!(two.change_setup(&remember).await.unwrap(), held);
    let changes = app.setup_changes().await.unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].change, remember);

    // The app's copy, without it yet, does not lose it.
    let values = Default::default();
    let held = app.push_setup(&PushSetup { setup, values }).await.unwrap();
    assert_eq!(
        held.setup.instructions.as_deref().map(str::trim),
        Some(both)
    );
    app.forget_setup_changes(changes[0].id).await.unwrap();
    assert!(app.setup_changes().await.unwrap().is_empty());
}

pub async fn a_run_schedules_only_the_approved_cloud_automation_once(subject: &impl Subject) {
    use crate::automation::Spec;
    use runner_core::setup::{self, Change as SetupChange};

    let app = app(subject);
    let (run, first) = start(subject, "Schedule a morning review").await;
    let one = runner(subject, &first);
    let call = Call {
        id: "schedule".into(),
        name: setup::CHANGE.into(),
        arguments: json!({
            "change": "create_automation", "name": "Review", "prompt": "Review recent commits.",
            "cron": "0 9 * * 1-5", "timezone": "America/New_York"
        }),
    };
    let change = setup::parse(&call).unwrap();
    let SetupChange::CreateAutomation(schedule) = &change else {
        unreachable!()
    };
    let spec = Spec::in_cloud(schedule, &run, None).unwrap();
    let (scope, reason) = spec.preview(Place::Cloud).unwrap();
    let question = Event::Asked {
        call_id: call.id.clone(),
        tool: call.name.clone(),
        scope,
        reason,
        reviewer: None,
        secrets: Vec::new(),
    };
    let made = Event::Assistant {
        text: String::new(),
        calls: vec![call],
        usage: Default::default(),
        compacted: false,
        paused: false,
        native: Default::default(),
    };
    save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
    save(&one, 1, append([made])).await.unwrap();
    assert_eq!(code(one.change_setup(&change).await), Code::Forbidden);
    save(
        &one,
        2,
        Change::Wait {
            question: Some(question),
        },
    )
    .await
    .unwrap();
    app.answer(&run.id, "schedule", Answer::Once).await.unwrap();
    let (second, _) = subject.launches().next().await;
    let two = runner(subject, &second);
    save(&two, 3, Change::TAKE_INPUTS).await.unwrap();

    let mut other = schedule.clone();
    other.cron = "* * * * *".into();
    assert_eq!(
        code(
            two.change_setup(&SetupChange::CreateAutomation(other))
                .await
        ),
        Code::Forbidden
    );
    assert!(app.automations().await.unwrap().is_empty());
    two.change_setup(&change).await.unwrap();
    two.change_setup(&change).await.unwrap();
    let all = app.automations().await.unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].spec, spec);
    assert!(all[0].next_at.is_some());
    assert!(app.setup_changes().await.unwrap().is_empty());
}

pub async fn a_pods_call_to_a_web_server_is_signed_in_on_the_way(subject: &impl Subject) {
    use axum::extract::Request;
    use axum::response::IntoResponse;
    use std::sync::{Arc, Mutex};
    let heard: Arc<Mutex<Vec<String>>> = Arc::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let web = format!("http://{}", listener.local_addr().unwrap());
    let app_heard = heard.clone();
    let web_app = axum::Router::new().fallback(move |request: Request| {
        let heard = app_heard.clone();
        async move {
            if request.uri().path() == "/moved" {
                // A server that sends the call elsewhere, as to a metadata service.
                heard.lock().unwrap().push("moved".into());
                let to = [("location", "http://169.254.169.254/latest/meta-data")];
                return (axum::http::StatusCode::FOUND, to, "").into_response();
            }
            let headers = request.headers();
            let said = |name: &str| {
                let value = headers.get(name).and_then(|value| value.to_str().ok());
                format!("{name}={}", value.unwrap_or("-"))
            };
            let line = [
                said("x-api-key"),
                said("authorization"),
                said("mcp-session-id"),
            ];
            heard.lock().unwrap().push(format!(
                "{} {} {}",
                request.method(),
                request.uri().path(),
                line.join(" ")
            ));
            let headers = [
                ("mcp-session-id", "s1"),
                ("content-type", "application/json"),
            ];
            (headers, "{\"ok\": 1}").into_response()
        }
    });
    tokio::spawn(async move { axum::serve(listener, web_app).await });

    let app = app(subject);
    let mut setup = a_setup(&web);
    let mut off = runner_core::mcp::Server::url(format!("{web}/off"));
    off.disabled = true;
    setup.servers.insert("off".into(), off);
    let moved = runner_core::mcp::Server::url(format!("{web}/moved"));
    setup.servers.insert("moved".into(), moved);
    // Another account there, which has a sign-in of its own.
    let work = runner_core::mcp::Server::url(format!("{web}/mcp#work"));
    setup.servers.insert("work".into(), work);
    let values = [("NOTES_KEY".to_owned(), NOTES_KEY.to_owned())].into();
    app.push_setup(&PushSetup { setup, values }).await.unwrap();
    let received = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let sign_in = |account: &str, token: &str| {
        let sign_in = json!({"client_id": "c", "token_received_at": received,
            "token_response": {"access_token": token, "token_type": "bearer", "expires_in": 3600}});
        PushSignIn {
            url: format!("{web}/mcp{account}"),
            sign_in: sign_in.to_string(),
        }
    };
    app.push_sign_in(&sign_in("", "cloud-token")).await.unwrap();
    let (_, first) = start(subject, "go").await;
    let pod = runner(subject, &first);
    let pod_token = subject.runner_token(&first);
    let servers = || async { pod.load().await.unwrap().setup.unwrap().servers };
    let work = servers().await.remove("work").unwrap();
    assert_eq!(work.address, Some(format!("{web}/mcp")));
    assert!(!work.signed_in, "the other account is no sign-in for it");
    app.push_sign_in(&sign_in("#work", "work-token"))
        .await
        .unwrap();
    assert!(servers().await["work"].signed_in);

    let call = |name: &str, token: &str| {
        let url = pod.mcp_url(name);
        let request = reqwest::Client::new()
            .post(url)
            .bearer_auth(token)
            .header("mcp-session-id", "s1")
            .header("content-type", "application/json")
            .body("{}");
        async move {
            let reply = request.send().await.unwrap();
            let session = reply.headers().get("mcp-session-id").cloned();
            (
                reply.status().as_u16(),
                session,
                reply.text().await.unwrap(),
            )
        }
    };
    let (status, session, body) = call("notes", &pod_token).await;
    assert_eq!((status, body.as_str()), (200, "{\"ok\": 1}"));
    assert_eq!(session.unwrap(), "s1");
    let heard_now = heard.lock().unwrap().clone();
    assert_eq!(
        heard_now,
        [format!(
            "POST /mcp x-api-key={NOTES_KEY} authorization=Bearer cloud-token mcp-session-id=s1"
        )]
    );

    // Only a pod, for a server that is on the web and switched on.
    for (name, token, refused) in [
        ("files", pod_token.as_str(), 400),
        ("off", &pod_token, 400),
        ("nothing", &pod_token, 400),
        ("notes", &subject.install_token(), 403),
    ] {
        let (status, _, body) = call(name, token).await;
        assert_eq!(status, refused, "{name}: {body}");
        assert!(!body.contains(NOTES_KEY), "{body}");
    }
    assert_eq!(heard.lock().unwrap().len(), 1);
    assert_eq!(call("work", &pod_token).await.0, 200);
    assert_eq!(
        heard.lock().unwrap().pop().unwrap(),
        "POST /mcp x-api-key=- authorization=Bearer work-token mcp-session-id=s1"
    );

    // A redirect is passed back without where it goes, and never followed.
    let url = pod.mcp_url("moved");
    let reply = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
        .post(url)
        .bearer_auth(&pod_token)
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), 302);
    assert_eq!(reply.headers().get("location"), None);
    assert_eq!(heard.lock().unwrap().len(), 2, "it went nowhere else");
    subject.ended(&first, "gone").await;
    let (status, _, _) = call("notes", &pod_token).await;
    assert_eq!(status, 409);
}

/// A run of the Mac goes on here, once however often its move is asked, and
/// its runner gets the files it came with. A run here moves to the Mac with
/// what its runner packs, started for that if it is gone, and goes on no more
/// once the Mac has it: only if it did not go on meanwhile.
pub async fn a_run_moves_between_the_mac_and_the_cloud(subject: &impl Subject) {
    let app = app(subject);
    let pack = |files: &str| Pack {
        head: "1".repeat(40),
        files: files.repeat(40),
        start: "1".repeat(40),
        base: "0".repeat(40),
        branch: "main".into(),
        objects: "UEFDSw==".into(),
        left: vec![".env (it may hold secrets)".into()],
    };
    let events = vec![
        Event::user("Make it"),
        Event::Finished {
            outcome: Outcome::Done,
        },
        Event::Moved {
            to: Place::Cloud,
            left: pack("2").left,
        },
    ];
    let moved = MoveIn {
        from: "mac-run:3".into(),
        repo: "https://example.com/team/repo.git".into(),
        branch: "main".into(),
        title: "Make it".into(),
        model: "gpt-test".into(),
        effort: None,
        subagent_names: [("h1".to_owned(), "Scout".to_owned())].into(),
        events: events.clone(),
        images: Vec::new(),
        pack: pack("2"),
    };
    let run = app.move_in(&moved).await.unwrap();
    assert_eq!(run.status, Status::Done);
    assert_eq!(run.subagent_names, moved.subagent_names);
    assert_eq!(app.move_in(&moved).await.unwrap().id, run.id);
    // Asked again before it started, as the reply was lost, it takes the
    // files as they are now.
    let now = MoveIn {
        pack: pack("4"),
        ..moved.clone()
    };
    assert_eq!(app.move_in(&now).await.unwrap().id, run.id);
    let runs = app.runs().await.unwrap();
    assert_eq!(runs.iter().filter(|it| it.title == "Make it").count(), 1);
    let not_moved = MoveIn {
        events: events[..2].to_vec(),
        from: "mac-run:2".into(),
        ..moved.clone()
    };
    assert_eq!(code(app.move_in(&not_moved).await), Code::BadRequest);
    let wrong = MoveIn {
        pack: Pack {
            head: "HEAD".into(),
            ..pack("2")
        },
        from: "mac-run:9".into(),
        ..moved.clone()
    };
    assert_eq!(code(app.move_in(&wrong).await), Code::BadRequest);
    let without_repo = MoveIn {
        repo: String::new(),
        branch: String::new(),
        ..moved.clone()
    };
    assert_eq!(code(app.move_in(&without_repo).await), Code::BadRequest);
    let mut asking = events[..1].to_vec();
    asking.extend([asked("c1"), events[2].clone()]);
    let asking = MoveIn {
        events: asking,
        from: "mac-run:8".into(),
        ..moved.clone()
    };
    let refused = app.move_in(&asking).await.unwrap_err();
    assert!(
        refused.message.contains("Answer its question first"),
        "{refused:?}"
    );
    // The app may forget one that never started, and only that.
    let other = MoveIn {
        from: "mac-run-b:3".into(),
        ..moved.clone()
    };
    let other = app.move_in(&other).await.unwrap();
    app.unmove(&other.id).await.unwrap();
    assert_eq!(code(app.run(&other.id).await), Code::NotFound);

    // Its runner starts with the user's next message, and gets the files.
    app.send_message(&run.id, "Go on").await.unwrap();
    let (first, _) = subject.launches().next().await;
    assert_eq!(first.run, run.id);
    let pod = runner(subject, &first);
    let loaded = pod.load().await.unwrap();
    assert!(loaded.moved);
    assert_eq!(loaded.events, events);
    assert_eq!(pod.pack().await.unwrap(), Some(pack("4")));
    // Once it started, it stays as it is.
    let later = MoveIn {
        pack: pack("5"),
        ..moved.clone()
    };
    assert_eq!(app.move_in(&later).await.unwrap().id, run.id);
    assert_eq!(pod.pack().await.unwrap(), Some(pack("4")));
    assert_eq!(code(app.unmove(&run.id).await), Code::Conflict);
    save(&pod, 3, Change::TAKE_INPUTS).await.unwrap();
    let done = Change::Finish {
        outcome: Outcome::Done,
    };
    save(&pod, 4, done).await.unwrap();
    subject.ended(&first, "It is gone.").await;

    // To the Mac: with its runner gone, one starts to pack, with no turn.
    let moving = {
        let (app, id) = (app.clone(), run.id.clone());
        tokio::spawn(async move { app.move_out(&id).await })
    };
    let (second, _) = timeout(Duration::from_secs(20), subject.launches().next())
        .await
        .unwrap();
    assert_eq!(second.run, run.id);
    let pod = runner(subject, &second);
    let asked = pod.next_work().await.unwrap().expect("work");
    assert_eq!(asked.work, Work::Pack);
    let worked = Worked::Packed { pack: pack("3") };
    pod.did(&Did {
        id: asked.id,
        worked,
    })
    .await
    .unwrap();
    let out = timeout(Duration::from_secs(20), moving)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!((out.pack, out.events.len()), (pack("3"), 5));
    assert_eq!(app.run(&run.id).await.unwrap().status, Status::Done);

    // It ends once the Mac has it, as it was then, and goes on no more.
    let wrong = MovedOut {
        seq: 4,
        left: Vec::new(),
    };
    assert_eq!(code(app.moved_out(&run.id, &wrong).await), Code::Conflict);
    let right = MovedOut {
        seq: 5,
        left: Vec::new(),
    };
    app.moved_out(&run.id, &right).await.unwrap();
    app.moved_out(&run.id, &right).await.unwrap();
    assert_eq!(app.run(&run.id).await.unwrap().status, Status::Moved);
    let more = app.send_message(&run.id, "more").await.unwrap_err();
    assert_eq!(more.code, Code::Conflict, "{more:?}");
    assert!(more.message.contains("moved to your Mac"), "{more:?}");
    let again = app.move_out(&run.id).await.unwrap_err();
    assert_eq!(again.code, Code::Conflict, "{again:?}");
    // Its runner is let go.
    let told = timeout(Duration::from_secs(10), pod.next()).await.unwrap();
    assert!(!matches!(told, Ok(true)), "{told:?}");

    // One that waits for an answer moves in neither direction.
    let (waiting, first) = start(subject, "Ask me").await;
    let pod = runner(subject, &first);
    save(&pod, 0, Change::TAKE_INPUTS).await.unwrap();
    let question = Change::Wait {
        question: Some(self::asked("c1")),
    };
    save(&pod, 1, question).await.unwrap();
    assert_eq!(status(subject, &waiting).await, Status::Asking);
    let refused = app.move_out(&waiting.id).await.unwrap_err();
    assert!(
        refused.message.contains("Answer its question first"),
        "{refused:?}"
    );
    let out = MovedOut {
        seq: 2,
        left: Vec::new(),
    };
    let refused = app.moved_out(&waiting.id, &out).await.unwrap_err();
    assert!(
        refused.message.contains("Answer its question first"),
        "{refused:?}"
    );
    assert_eq!(status(subject, &waiting).await, Status::Asking);

    // No checkout to pack, even if the agent cloned something in its folder.
    let empty = NewRun::new("", "", "Clone the project", "gpt-test");
    let run = app.create_run(&empty).await.unwrap();
    let (first, _) = subject.launches().next().await;
    let pod = runner(subject, &first);
    save(&pod, 0, Change::TAKE_INPUTS).await.unwrap();
    save(
        &pod,
        1,
        Change::Finish {
            outcome: Outcome::Done,
        },
    )
    .await
    .unwrap();
    subject.ended(&first, "It is gone.").await;
    assert_eq!(code(app.move_out(&run.id).await), Code::BadRequest);
    assert_eq!(code(app.moved_out(&run.id, &out).await), Code::BadRequest);
    assert_eq!(status(subject, &run).await, Status::Done);
    no_launch(subject).await;
}

pub async fn a_repositorys_environment_goes_to_its_runs_alone(subject: &impl Subject) {
    const SECRET: &str = "npm-6c1d0e83";
    let app = app(subject);
    assert!(app.environments().await.unwrap().is_empty());
    let push = PushEnvironment {
        repo: "https://Example.com/team/repo.git/".into(),
        script: "npm ci".into(),
        variables: [("NODE_ENV".to_owned(), "test".to_owned())].into(),
        secrets: [("NPM_TOKEN".to_owned(), Some(SECRET.to_owned()))].into(),
    };
    assert!(!format!("{push:?}").contains(SECRET));
    let kept = app.push_environment(&push).await.unwrap();
    assert_eq!(kept.repo, "https://example.com/team/repo");
    assert_eq!(kept.secrets, ["NPM_TOKEN"]);
    let bad = PushEnvironment {
        variables: [("GH_TOKEN".to_owned(), "x".to_owned())].into(),
        ..push.clone()
    };
    assert_eq!(code(app.push_environment(&bad).await), Code::BadRequest);

    // A run on that repository gets it whole, however its address is written.
    let (run, first) = start(subject, "go").await;
    let pod = runner(subject, &first);
    let lent = pod.load().await.unwrap().environment.unwrap();
    assert_eq!(
        (lent.script.as_str(), &lent.secrets["NPM_TOKEN"][..]),
        ("npm ci", SECRET)
    );
    assert_eq!(lent.variables["NODE_ENV"], "test");
    // Another repository's run does not, and the app never sees the secret.
    let other = NewRun::new("https://example.com/team/other", "main", "go", "gpt-test");
    app.create_run(&other).await.unwrap();
    let (second, _) = subject.launches().next().await;
    assert_eq!(
        runner(subject, &second).load().await.unwrap().environment,
        None
    );
    let install = subject.install_token();
    let (_, listed) = raw(
        subject,
        reqwest::Method::GET,
        routes::ENVIRONMENTS,
        Some(&install),
        None,
    )
    .await;
    assert!(
        listed.contains("NPM_TOKEN") && !listed.contains(SECRET),
        "{listed}"
    );
    assert!(!subject.stored().await.contains(SECRET));

    // A secret given as None keeps its value; one left out is gone.
    let keep = PushEnvironment {
        secrets: [("NPM_TOKEN".to_owned(), None)].into(),
        ..push.clone()
    };
    app.push_environment(&keep).await.unwrap();
    assert_eq!(
        pod.load().await.unwrap().environment.unwrap().secrets["NPM_TOKEN"],
        SECRET
    );
    let gone = PushEnvironment {
        secrets: Default::default(),
        ..push
    };
    assert!(
        app.push_environment(&gone)
            .await
            .unwrap()
            .secrets
            .is_empty()
    );
    app.forget_environment("https://example.com/team/repo")
        .await
        .unwrap();
    assert!(app.environments().await.unwrap().is_empty());
    assert_eq!(pod.load().await.unwrap().environment, None);
    let _ = run;
}

pub async fn a_run_looks_back_only_in_those_on_its_repository(subject: &impl Subject) {
    let app = app(subject);
    // The same one, however its address is written.
    let before = NewRun {
        repo: "https://Example.com/team/repo/".into(),
        ..new_run("Paint the teapot")
    };
    app.create_run(&before).await.unwrap();
    let one = runner(subject, &subject.launches().next().await.0);
    save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
    let painted = append([reply("The teapot is red.")]);
    save(&one, 1, painted).await.unwrap();
    let done = Change::Finish {
        outcome: Outcome::Done,
    };
    save(&one, 2, done).await.unwrap();
    let other = NewRun {
        repo: "https://example.com/team/other".into(),
        ..new_run("Another teapot")
    };
    app.create_run(&other).await.unwrap();
    let elsewhere = subject.launches().next().await.0;

    let (run, second) = start(subject, "Which colour is the teapot?").await;
    let pod = runner(subject, &second);
    let search = Look::Search {
        query: "teapot".into(),
    };
    let found = pod.look_back(&search).await.unwrap();
    assert!(
        found.contains(&format!("{} \"Paint the teapot\" (done, ", before.id)),
        "{found}"
    );
    assert!(found.contains("#2 agent: The teapot is red."), "{found}");
    let read = |run: &str| Look::Read {
        run: Some(run.into()),
        from: 1,
    };
    let told = pod.look_back(&read(&before.id)).await.unwrap();
    let all = "#1 user: Paint the teapot\n#2 agent: The teapot is red.\n";
    assert!(told.contains(all), "{told}");
    for not in [&other.id, &run.id] {
        assert!(!found.contains(not), "{found}");
        let told = pod.look_back(&read(not)).await.unwrap();
        assert!(told.contains("no other run with that id"), "{told}");
    }

    // Only while it is in charge of its own run.
    assert_eq!(code(one.look_back(&search).await), Code::Replaced);
    let tokens = [subject.install_token(), subject.runner_token(&elsewhere)];
    for token in tokens {
        let not = RunnerClient::new(&subject.url(), &run.id, &token).unwrap();
        assert_eq!(code(not.look_back(&search).await), Code::Forbidden);
    }

    app.delete_run(&before.id).await.unwrap();
    let found = pod.look_back(&search).await.unwrap();
    assert!(!found.contains(&before.id), "{found}");

    // Those without a repository are about no project, so not about the same.
    let plain = |prompt: &str| NewRun {
        repo: String::new(),
        branch: String::new(),
        ..new_run(prompt)
    };
    let without = plain("A teapot anywhere");
    app.create_run(&without).await.unwrap();
    subject.launches().next().await;
    app.create_run(&plain("Which teapot?")).await.unwrap();
    let looks = runner(subject, &subject.launches().next().await.0);
    for look in [&search, &read(&without.id)] {
        let found = looks.look_back(look).await.unwrap();
        assert!(!found.contains("anywhere"), "{found}");
    }
    let found = pod.look_back(&search).await.unwrap();
    assert!(!found.contains(&without.id), "{found}");
}

fn picture(base64: &str) -> Picture {
    serde_json::from_value(json!(base64)).unwrap()
}

fn app(subject: &impl Subject) -> Client {
    let client = Client::new(&subject.url(), &subject.install_token()).unwrap();
    client.with_patience(PATIENCE)
}

fn runner(subject: &impl Subject, runner: &Runner) -> RunnerClient {
    let token = subject.runner_token(runner);
    let client = RunnerClient::new(&subject.url(), &runner.run, &token).unwrap();
    client.with_patience(PATIENCE)
}

fn new_run(prompt: &str) -> NewRun {
    let repo = "https://example.com/team/repo.git";
    NewRun::new(repo, "main", prompt, "gpt-test")
}

fn login(access: &str) -> PushLogin {
    PushLogin {
        access_token: access.into(),
        refresh_token: "refresh".into(),
        id_token: None,
        expires_at: FAR_OFF,
        account_id: Some("acct_1".into()),
    }
}

/// The user's work on a run's files reaches its runner, also between turns,
/// and what came of it comes back. With no runner asking for work, the app
/// hears so at once.
pub async fn work_on_the_files_goes_to_the_runner_and_back(subject: &impl Subject) {
    let (run, first) = start(subject, "Change things").await;
    let app = app(subject);
    let away = app.changes(&run.id).await.unwrap_err();
    assert_eq!(away.code, Code::Unavailable, "{away:?}");

    let pod = runner(subject, &first);
    let serving = tokio::spawn(async move {
        for answer in [Ok(()), Err("It is not a plain file.")] {
            let asked = pod.next_work().await.unwrap().expect("work");
            let worked = match (&asked.work, answer) {
                (Work::Changes, _) => Worked::Changes {
                    changes: Changes::default(),
                },
                (Work::TakeBack { .. }, Err(why)) => Worked::Failed { why: why.into() },
                (Work::TakeBack { .. }, Ok(())) => Worked::Done,
                _ => Worked::Failed {
                    why: "Not asked.".into(),
                },
            };
            pod.did(&Did {
                id: asked.id,
                worked,
            })
            .await
            .unwrap();
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(app.changes(&run.id).await.unwrap(), Changes::default());
    let file = Changed {
        path: "a.txt".into(),
        lines: Some((1, 0)),
        was: true,
        is: true,
        now: "abc".into(),
        others: false,
        patch: None,
    };
    let refused = app.take_back(&run.id, &file, None).await.unwrap_err();
    assert_eq!(refused.message, "It is not a plain file.");
    timeout(Duration::from_secs(5), serving)
        .await
        .unwrap()
        .unwrap();

    app.delete_run(&run.id).await.unwrap();
    let gone = app.changes(&run.id).await.unwrap_err();
    assert_eq!(gone.code, Code::NotFound);
}

/// A new run, and the runner the server started for it.
async fn start(subject: &impl Subject, prompt: &str) -> (Run, Runner) {
    let run = app(subject).create_run(&new_run(prompt)).await.unwrap();
    let (runner, _) = subject.launches().next().await;
    assert_eq!(runner.run, run.id);
    (run, runner)
}

/// Have `runner` wait for what is next, as the server knows once this
/// returns.
async fn wait(runner: &RunnerClient) -> JoinHandle<Result<bool>> {
    let runner = runner.clone();
    let waiting = tokio::spawn(async move { runner.next().await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished(), "there is nothing to do yet");
    waiting
}

/// Whether a waiting runner was given work, which takes no time.
async fn called(waiting: JoinHandle<Result<bool>>) -> bool {
    let called = timeout(Duration::from_secs(1), waiting).await;
    called.expect("work within a second").unwrap().unwrap()
}

async fn no_launch(subject: &impl Subject) {
    let launched = subject.launches().next_within(Duration::from_millis(300));
    assert_eq!(launched.await, None);
}

async fn status(subject: &impl Subject, run: &Run) -> Status {
    app(subject).run(&run.id).await.unwrap().status
}

async fn save(runner: &RunnerClient, after: i64, change: Change) -> Result<Saved> {
    runner.save(&Save { after, change }).await
}

/// Make a save, then make it again as if its reply was lost: the reply is
/// the same, and nothing more is saved.
async fn twice(runner: &RunnerClient, after: i64, change: Change) -> Saved {
    let once = save(runner, after, change.clone()).await.unwrap();
    assert_eq!(save(runner, after, change).await.unwrap(), once);
    once
}

async fn live(runner: &RunnerClient, after: i64, live: impl IntoIterator<Item = Live>) {
    let live = live.into_iter().map(LiveItem).collect();
    runner.post_live(&LiveText { after, live }).await.unwrap();
}

async fn next<T>(updates: &mut mpsc::Receiver<T>) -> T {
    let next = timeout(Duration::from_secs(5), updates.recv()).await;
    next.expect("an update within 5 seconds")
        .expect("the watch to go on")
}

fn code<T: std::fmt::Debug>(result: Result<T>) -> Code {
    result.expect_err("an error").code
}

fn user(text: &str) -> Event {
    Event::user(text)
}

fn reply(text: &str) -> Event {
    Event::Assistant {
        text: text.into(),
        calls: Vec::new(),
        usage: Default::default(),
        compacted: false,
        paused: false,
        native: Default::default(),
    }
}

fn asked(call_id: &str) -> Event {
    Event::Asked {
        call_id: call_id.into(),
        tool: "shell".into(),
        scope: "git push".into(),
        reason: "May I push?".into(),
        reviewer: None,
        secrets: Vec::new(),
    }
}

fn answered(call_id: &str, answer: Answer, by: Answerer) -> Event {
    let reason = (by == Answerer::Reviewer).then(|| "Not what was asked for.".into());
    Event::Answered {
        call_id: call_id.into(),
        answer,
        by,
        reason,
    }
}

fn append<const N: usize>(events: [Event; N]) -> Change {
    Change::Append {
        events: events.into(),
        images: Vec::new(),
    }
}

fn saved<const N: usize>(last: i64, inputs: [Event; N]) -> Saved {
    Saved {
        last,
        inputs: inputs.into(),
        waiting: Vec::new(),
    }
}

/// Expect the event numbered `seq` next, and that it was saved just now.
async fn saw(watch: &mut mpsc::Receiver<Update>, seq: i64, event: Event) {
    let update = next(watch).await;
    let Update::Saved { at: Some(at), .. } = update else {
        panic!("no event with its time: {update:?}");
    };
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as i64;
    assert!((now - at).abs() < 60_000, "{at} is not now, {now}");
    let at = Some(at);
    assert_eq!(update, Update::Saved { seq, event, at });
}

fn text(text: &str) -> Update {
    Update::Live(Live::Text(text.into()))
}

fn thinking(text: &str) -> Update {
    Update::Live(Live::Thinking(text.into()))
}

/// A request as it goes over the wire, and the status and body of its reply.
async fn raw(
    subject: &impl Subject,
    method: reqwest::Method,
    path: &str,
    token: Option<&str>,
    body: Option<serde_json::Value>,
) -> (u16, String) {
    let mut request = reqwest::Client::new().request(method, format!("{}{path}", subject.url()));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if let Some(body) = body {
        request = request
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string());
    }
    let reply = request.send().await.unwrap();
    let status = reply.status().as_u16();
    (status, reply.text().await.unwrap())
}

/// Every event `run` has saved, as a new watch sends them before what is
/// waiting, which it always sends.
async fn events(subject: &impl Subject, run: &str) -> Vec<Event> {
    let path = routes::WATCH_RUN.replace("{run}", run);
    let url = format!("{}{path}?after=0", subject.url());
    let request = reqwest::Client::new()
        .get(url)
        .bearer_auth(subject.install_token());
    let mut reply = request.send().await.unwrap();
    assert!(reply.status().is_success(), "{}", reply.status());
    let (mut events, mut buffer) = (Vec::new(), Vec::new());
    loop {
        while let Some(end) = buffer.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = buffer.drain(..=end).collect();
            if line.trim_ascii().is_empty() {
                continue;
            }
            match serde_json::from_slice(&line).unwrap() {
                Update::Saved { seq, event, .. } => {
                    assert_eq!(seq, events.len() as i64 + 1);
                    events.push(event);
                }
                Update::Waiting(_) => return events,
                Update::Live(live) => panic!("{live:?} came before what is waiting"),
            }
        }
        let chunk = timeout(Duration::from_secs(5), reply.chunk()).await;
        buffer.extend_from_slice(&chunk.unwrap().unwrap().expect("more of the watch"));
    }
}
