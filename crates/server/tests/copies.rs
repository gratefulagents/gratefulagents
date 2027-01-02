//! Copies of the server on one database, as a cluster runs them, and what
//! the contract does not cover: refreshing the sign-in, sealing it, pods'
//! tokens, launching in order, stopping by force and restarting.

#[cfg(not(test_database))]
#[path = "common/without_postgres.rs"]
mod skipped;

#[cfg(test_database)]
mod common;

#[cfg(test_database)]
mod postgres {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use api::testing::Launches;
    use api::{
        Change, Code, Ended, Launcher, LiveItem, LiveText, NewRun, PushGitHub, PushLogin, Run,
        Runner, RunnerClient, Save, Server, Status, Told, Update, pod,
    };
    use runner_core::Provider::{ChatGpt, Claude, Copilot};
    use runner_core::event::{Event, Live};
    use server::{Config, PgServer, Pods, TokenKey, fake_token};
    use tokio::sync::{Notify, mpsc};
    use tokio::time::timeout;

    use crate::common::*;

    fn new_run(prompt: &str) -> NewRun {
        let repo = "https://example.com/team/repo.git";
        NewRun::new(repo, "main", prompt, "gpt-test")
    }

    async fn next<T>(updates: &mut mpsc::Receiver<T>) -> T {
        let next = timeout(Duration::from_secs(5), updates.recv()).await;
        next.expect("an update within 5 seconds")
            .expect("the watch goes on")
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

    async fn save(runner: &RunnerClient, after: i64, change: Change) -> api::Result<api::Saved> {
        runner.save(&Save { after, change }).await
    }

    fn login(access: &str, refresh: &str, expires_at: i64) -> PushLogin {
        PushLogin {
            access_token: access.into(),
            refresh_token: refresh.into(),
            id_token: None,
            expires_at,
            account_id: Some("acct_1".into()),
        }
    }

    #[tokio::test]
    async fn project_actions_and_notes_stay_out_of_slack_even_if_linked_after_approval() {
        use runner_core::Store;
        use runner_core::event::{Answer, Call};
        use runner_core::past::Look;
        use runner_core::project::{Action, Notes, STOP};

        let (database, issuer) = (Database::new().await, OpenAi::start().await);
        let a = Replica::start(&database, &issuer).await;
        let b = Replica::start(&database, &issuer).await;
        let client = a.client();
        let own = client.create_coordinator(&new_run("Plan")).await.unwrap();
        let other = client.create_run(&new_run("Check")).await.unwrap();
        let notes = Notes {
            brief: "Private context".into(),
            ..Notes::default()
        };
        let project = client.save_project(&own.id, 0, &notes).await.unwrap();
        assert_eq!(b.client().project(&other.id).await.unwrap(), project);
        let pod = b.runner(&Runner {
            run: own.id,
            attempt: 1,
        });
        let target = a.runner(&Runner {
            run: other.id.clone(),
            attempt: 1,
        });
        assert_eq!(target.load().await.unwrap().project_notes, Some(notes));
        let action = Action::Stop {
            run: other.id.clone(),
        };
        let question = action.question(&Notes::default(), &[]);
        let mut made = reply("");
        let Event::Assistant { calls, .. } = &mut made else {
            unreachable!()
        };
        calls.push(Call {
            id: "stop".into(),
            name: STOP.into(),
            arguments: serde_json::json!({"run":other.id}),
        });
        let asked = Event::Asked {
            call_id: "stop".into(),
            tool: STOP.into(),
            reason: question.reason,
            reviewer: None,
            scope: question.scope,
            secrets: vec![],
        };
        pod.take_inputs().await.unwrap();
        pod.append(&[made, asked], &[]).await.unwrap();
        client
            .answer(&pod.id(), "stop", Answer::Once)
            .await
            .unwrap();
        pod.take_inputs().await.unwrap();

        let mut sql = database.connect().await;
        sqlx::query("INSERT INTO slack_runs(run_id,team,bot,owner,requester,channel,thread) VALUES ($1,'T1','UB','U1','U2','C1','10.5')")
            .bind(uuid::Uuid::parse_str(&other.id).unwrap()).execute(&mut sql).await.unwrap();
        assert_eq!(target.load().await.unwrap().project_notes, None);
        let list = Look::List { from: 1 };
        assert!(!pod.look_back(&list).await.unwrap().contains(&other.id));
        assert!(!target.look_back(&list).await.unwrap().contains(&pod.id()));
        assert_eq!(
            pod.project_action("stop", &action).await.unwrap_err().code,
            Code::Forbidden
        );
    }

    #[tokio::test]
    async fn projects_from_before_names_keep_their_notes_and_say_where_they_work() {
        use runner_core::project::{Organize, Workspace};

        let (database, issuer) = (Database::new().await, OpenAi::start().await);
        let mut sql = database.connect().await;
        let mut before = sqlx::migrate!();
        let migrations = before.migrations.iter().filter(|one| one.version < 46);
        before.migrations = migrations.cloned().collect();
        before.run(&mut sql).await.unwrap();
        let id = |n: u128| uuid::Uuid::from_u128(n);
        for (project, repo) in [
            (id(1), "https://example.com/team/repo"),
            (id(2), "https://me:hunter2@example.com/team/private"),
            (id(3), "https://example.com/team/empty"),
        ] {
            sqlx::query(
                "INSERT INTO projects (id, version, notes) VALUES ($1, 3, '{\"brief\":\"Kept.\"}')",
            )
            .bind(project)
            .execute(&mut sql)
            .await
            .unwrap();
            sqlx::query("INSERT INTO project_repositories (repo, project) VALUES ($1, $2)")
                .bind(repo)
                .bind(project)
                .execute(&mut sql)
                .await
                .unwrap();
        }
        for (run, repo, branch, coordinates) in [
            (
                id(11),
                "https://Example.com/team/repo.git",
                "release",
                Some(id(1)),
            ),
            (id(12), "https://example.com/team/repo", "later", None),
            (
                id(13),
                "https://me:hunter2@example.com/team/private",
                "main",
                None,
            ),
        ] {
            sqlx::query(
                "INSERT INTO runs (id, title, repo, branch, model, status, attempt, created_at, \
                 updated_at, coordinates) VALUES ($1, 'Old', $2, $3, 'gpt-test', 'done', 1, $4, \
                 1, $5)",
            )
            .bind(run)
            .bind(repo)
            .bind(branch)
            .bind(run.as_u128() as i64)
            .bind(coordinates)
            .execute(&mut sql)
            .await
            .unwrap();
        }

        let a = Replica::start(&database, &issuer).await;
        let client = a.client();
        let at = |location: &str, branch: &str| Workspace {
            location: location.into(),
            branch: branch.into(),
        };
        let own = at("https://Example.com/team/repo.git", "release");
        let old = client.project_by_id(&id(1).to_string()).await.unwrap();
        assert_eq!((old.name.as_str(), old.version), ("", 3));
        assert_eq!(old.notes.brief, "Kept.");
        assert_eq!(old.coordinator, Some(id(11).to_string()));
        assert_eq!(old.workspaces, std::slice::from_ref(&own));
        assert_eq!(client.project(&id(12).to_string()).await.unwrap(), old);
        let listed = client.projects().await.unwrap();
        let ids: Vec<_> = listed.iter().map(|one| one.id.clone()).collect();
        assert_eq!(ids, [1, 2, 3].map(|n| id(n).to_string()));
        let empty = at("https://example.com/team/empty", "main");
        assert_eq!(listed[2].workspaces, [empty]);

        // It is still known once the conversation is gone.
        let more = at("https://example.com/team/more", "main");
        let attach = |project: u128, workspace: &Workspace| Organize::Attach {
            id: id(project).to_string(),
            workspace: workspace.clone(),
        };
        client.organize_project(&attach(1, &more)).await.unwrap();
        client.delete_run(&id(11).to_string()).await.unwrap();
        let now = client.project_by_id(&id(1).to_string()).await.unwrap();
        assert_eq!(now.workspaces, [own, more.clone()]);
        assert_eq!((now.version, now.notes), (old.version, old.notes));

        // The agent would have to be shown the address with the password.
        let free = at("https://example.com/team/free", "main");
        let refused = client.organize_project(&attach(2, &free)).await;
        let refused = refused.unwrap_err();
        assert_eq!(refused.code, Code::Conflict);
        assert!(!refused.message.contains("hunter2"), "{}", refused.message);
    }

    #[tokio::test]
    async fn projects_from_before_reports_name_their_conversations_and_slack_goes_on() {
        let (database, issuer) = (Database::new().await, OpenAi::start().await);
        let mut sql = database.connect().await;
        let mut before = sqlx::migrate!();
        let migrations = before.migrations.iter().filter(|one| one.version < 48);
        before.migrations = migrations.cloned().collect();
        before.run(&mut sql).await.unwrap();
        let id = |n: u128| uuid::Uuid::from_u128(n);
        let begun = "Project conversation";
        for (n, name, location, title) in [
            (1, "Acme", Some("https://example.com/team/web"), begun),
            (2, "", Some("https://Example.com/team/Shop.git"), begun),
            (3, "", None, begun),
            (4, "Mine", Some("https://example.com/team/more"), "Plan"),
        ] {
            let repo = match location {
                Some(location) => api::repository(location),
                None => "https://example.com/team/old".into(),
            };
            sqlx::query("INSERT INTO projects (id, name) VALUES ($1, $2)")
                .bind(id(n))
                .bind(name)
                .execute(&mut sql)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO project_repositories (repo, project, location, branch) \
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(&repo)
            .bind(id(n))
            .bind(location)
            .bind(location.map(|_| "main"))
            .execute(&mut sql)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO runs (id, title, repo, branch, model, status, attempt, created_at, \
                 updated_at, coordinates) VALUES ($1, $2, $3, 'main', 'gpt-test', 'done', 1, 1, 1, $4)",
            )
            .bind(id(10 + n))
            .bind(title)
            .bind(&repo)
            .bind(id(n))
            .execute(&mut sql)
            .await
            .unwrap();
        }
        // Whose word a run last had, and whether it has read it yet.
        let given = || api::Message::from("Check").delegated();
        for (n, read, waiting) in [
            (21, vec![user("Start"), given()], None),
            (22, vec![given(), user("Wait")], None),
            (23, vec![given(), user("Wait")], Some(given())),
        ] {
            sqlx::query(
                "INSERT INTO runs (id, title, repo, branch, model, status, attempt, created_at, \
                 updated_at, worker_for) VALUES ($1, 'Check', 'https://example.com/team/web', \
                 'main', 'gpt-test', 'done', 1, 1, 1, $2)",
            )
            .bind(id(n))
            .bind(id(1))
            .execute(&mut sql)
            .await
            .unwrap();
            for (event, seq) in read.iter().zip(1_i64..) {
                sqlx::query("INSERT INTO events (run_id, seq, body) VALUES ($1, $2, $3)")
                    .bind(id(n))
                    .bind(seq)
                    .bind(serde_json::to_string(event).unwrap())
                    .execute(&mut sql)
                    .await
                    .unwrap();
            }
            if let Some(event) = &waiting {
                sqlx::query("INSERT INTO inputs (run_id, body) VALUES ($1, $2)")
                    .bind(id(n))
                    .bind(serde_json::to_string(event).unwrap())
                    .execute(&mut sql)
                    .await
                    .unwrap();
            }
        }
        sqlx::query("UPDATE slack_settings SET revision = 4, sealed = 'kept'")
            .execute(&mut sql)
            .await
            .unwrap();

        sqlx::migrate!().run(&mut sql).await.unwrap();
        sqlx::query("INSERT INTO slack_connections (project, revision, sealed) VALUES ($1, 9, '')")
            .bind(id(1))
            .execute(&mut sql)
            .await
            .unwrap();
        // An older copy of the server goes on with the only one it knows of.
        let old: Vec<(i64, Vec<u8>)> =
            sqlx::query_as("SELECT revision, sealed FROM slack_settings WHERE sealed IS NOT NULL")
                .fetch_all(&mut sql)
                .await
                .unwrap();
        assert_eq!(old, [(4, b"kept".to_vec())]);
        let edit = "UPDATE slack_settings SET revision = revision + 1, sealed = NULL";
        let edited = sqlx::query(edit).execute(&mut sql).await.unwrap();
        assert_eq!(edited.rows_affected(), 1);
        let now: Vec<(Option<uuid::Uuid>, i64)> = sqlx::query_as(
            "DELETE FROM slack_connections WHERE project IS NOT NULL RETURNING project, revision",
        )
        .fetch_all(&mut sql)
        .await
        .unwrap();
        assert_eq!(now, [(Some(id(1)), 9)]);

        let a = Replica::start(&database, &issuer).await;
        let client = a.client();
        let run = async |n| client.run(&id(n).to_string()).await.unwrap();
        for (n, title) in [(11, "Acme"), (12, "Shop"), (13, "old"), (14, "Plan")] {
            assert_eq!(run(n).await.title, title);
        }
        for (n, delegated) in [(21, true), (22, false), (23, true)] {
            assert_eq!(run(n).await.delegated, delegated, "{n}");
        }
        assert_eq!(client.slack(None).await.unwrap().version, 5);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn copies_agree_on_which_project_a_repository_is_in() {
        use runner_core::project::{Organize, Workspace};

        let (database, issuer) = (Database::new().await, OpenAi::start().await);
        let a = Replica::start(&database, &issuer).await;
        let b = Replica::start(&database, &issuer).await;
        let (one, two) = (a.client(), b.client());
        let new = new_run("Plan");
        let workspace = Workspace {
            location: new.repo.clone(),
            branch: new.branch.clone(),
        };
        let mut ids = Vec::new();
        for name in ["First", "Second"] {
            let create = Organize::Create {
                name: name.into(),
                workspace: None,
            };
            ids.push(one.organize_project(&create).await.unwrap().id.unwrap());
        }
        let attach = |id: &str| Organize::Attach {
            id: id.into(),
            workspace: workspace.clone(),
        };
        let detach = |id: &str| Organize::Detach {
            id: id.into(),
            workspace: workspace.clone(),
        };
        for _ in 0..5 {
            let (first, second) = (attach(&ids[0]), attach(&ids[1]));
            let (first, second) =
                tokio::join!(one.organize_project(&first), two.organize_project(&second));
            let (owner, refused) = match (first, second) {
                (Ok(_), Err(refused)) => (&ids[0], refused),
                (Err(refused), Ok(_)) => (&ids[1], refused),
                both => panic!("one project should have it: {both:?}"),
            };
            assert_eq!(refused.code, Code::Conflict);

            // The conversation begins in the project it was for, or never.
            let (new, remove) = (new_run("Plan"), detach(owner));
            let (began, removed) = tokio::join!(
                one.create_project_coordinator(owner, &new),
                two.organize_project(&remove)
            );
            assert_eq!(removed.unwrap().workspaces, []);
            match began {
                Ok(run) => {
                    assert_eq!(run.project.as_ref(), Some(owner));
                    one.delete_run(&run.id).await.unwrap();
                }
                Err(refused) => assert_eq!(refused.code, Code::Conflict),
            }
            assert_eq!(one.runs().await.unwrap(), []);
        }
    }

    #[tokio::test]
    async fn legacy_login_survives_migration_and_cannot_touch_other_providers() {
        let database = Database::new().await;
        let mut conn = database.connect().await;
        sqlx::raw_sql(concat!(
            include_str!("../migrations/0001_init.sql"),
            include_str!("../migrations/0002_waiting.sql"),
            include_str!("../migrations/0003_github.sql"),
            include_str!("../migrations/0004_delete_runs.sql"),
            "INSERT INTO login (access_token,refresh_token,expires_at,account_id) VALUES ('access','refresh',123,'acct');",
            include_str!("../migrations/0038_provider_logins.sql"),
            "INSERT INTO provider_logins (provider,access_token,refresh_token,expires_at) VALUES ('claude','other','separate',456);",
            include_str!("../migrations/0044_copilot_login.sql"),
            "INSERT INTO provider_logins (provider,access_token,refresh_token,expires_at) VALUES ('copilot','session','grant',789);",
        )).execute(&mut conn).await.unwrap();
        let preserved: bool = sqlx::query_scalar(
            "SELECT access_token = 'access' AND refresh_token = 'refresh' AND expires_at = 123 AND account_id = 'acct'
             FROM provider_logins WHERE provider = 'chatgpt'"
        ).fetch_one(&mut conn).await.unwrap();
        assert!(preserved);
        // Older servers still write and delete through the singleton table.
        sqlx::raw_sql(
            "INSERT INTO login (access_token,refresh_token,expires_at) VALUES ('new','rotated',789)
            ON CONFLICT (only_one) DO UPDATE SET access_token = EXCLUDED.access_token;
            DELETE FROM login;",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        let remaining: Vec<String> =
            sqlx::query_scalar("SELECT provider FROM provider_logins ORDER BY provider")
                .fetch_all(&mut conn)
                .await
                .unwrap();
        assert_eq!(remaining, ["claude", "copilot"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn claude_outage_keeps_only_unexpired_unrejected_access() {
        let (database, issuer) = (Database::new().await, OpenAi::start().await);
        let a = Replica::start(&database, &issuer).await;
        a.server
            .push_login(Claude, login("current", "first", now() + 180))
            .await
            .unwrap();
        issuer.answer(Answer::Status(503, r#"{"error":"private_error"}"#));
        for _ in 0..2 {
            assert_eq!(
                a.server.access_token(Claude).await.unwrap().access_token,
                "current"
            );
        }
        let bad = runner_core::RejectedToken::of("current");
        let error = a
            .client()
            .access_after(Claude, Some(bad))
            .await
            .unwrap_err();
        assert_eq!(error.code, Code::Unavailable);
        assert_eq!(
            a.server.access_token(Claude).await.unwrap_err().code,
            Code::Unavailable
        );
        assert_eq!(issuer.refreshes(), ["first"]);
        a.server
            .push_login(Claude, login("expired", "next", 0))
            .await
            .unwrap();
        let error = a.server.access_token(Claude).await.unwrap_err();
        assert_eq!(error.code, Code::Unavailable);
        assert!(!error.message.contains("private_error"));
        assert!(a.server.login(Claude).await.unwrap().signed_in);
        a.server
            .push_login(Claude, login("expired", "spent", 0))
            .await
            .unwrap();
        issuer.answer(Answer::Status(
            400,
            r#"{"error":{"type":"refresh_token_reused"}}"#,
        ));
        assert_eq!(
            a.server.access_token(Claude).await.unwrap_err().code,
            Code::SignedOut
        );
        assert!(!a.server.login(Claude).await.unwrap().signed_in);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn claude_refresh_and_sign_out_leave_chatgpt_alone() {
        let (database, issuer) = (Database::new().await, OpenAi::start().await);
        let a = Replica::start(&database, &issuer).await;
        let b = Replica::start(&database, &issuer).await;
        issuer.answer(Answer::Tokens {
            access: "claude-new".into(),
            refresh: "rotated".into(),
        });
        a.server
            .push_login(ChatGpt, login("gpt", "other", now() + 3600))
            .await
            .unwrap();
        a.server
            .push_login(Claude, login("stale", "claude-refresh", 1))
            .await
            .unwrap();
        let (first, second) =
            tokio::join!(a.server.access_token(Claude), b.server.access_token(Claude));
        assert_eq!(first.unwrap().access_token, "claude-new");
        assert_eq!(second.unwrap().access_token, "claude-new");
        assert_eq!(issuer.refreshes(), ["claude-refresh"]);
        // A refusal can arrive after another process has already refreshed.
        let old = runner_core::RejectedToken::of("stale");
        let current = b.client().access_after(Claude, Some(old)).await.unwrap();
        assert_eq!(current.access_token, "claude-new");
        assert_eq!(issuer.refreshes(), ["claude-refresh"]);
        let bad = runner_core::RejectedToken::of(&current.access_token);
        b.client().access_after(Claude, Some(bad)).await.unwrap();
        assert_eq!(issuer.refreshes(), ["claude-refresh", "rotated"]);
        a.server.delete_login(Claude).await.unwrap();
        assert!(issuer.revoked().is_empty());
        assert!(!b.server.login(Claude).await.unwrap().signed_in);
        assert_eq!(
            b.server.access_token(ChatGpt).await.unwrap().access_token,
            "gpt"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_watch_on_one_copy_sees_what_another_changes() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let launches = Launches::default();
        let a = Replica::launching(&database, &openai, launches.clone()).await;
        let b = Replica::start(&database, &openai).await;

        let mut list = a.client().watch_runs().await.unwrap();
        assert!(next(&mut list).await.is_empty());
        let run = b.client().create_run(&new_run("go")).await.unwrap();
        let (first, _) = launches.next().await;
        while next(&mut list).await.is_empty() {}

        let mut watch = a.client().watch_run(&run.id, 0).await.unwrap();
        assert_eq!(next(&mut watch).await, Update::Waiting(vec!["go".into()]));
        let one = b.runner(&first);
        save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
        let saved = next(&mut watch).await;
        assert!(
            matches!(&saved, Update::Saved { seq: 1, event, at: Some(_) } if *event == user("go")),
            "{saved:?}"
        );
        assert_eq!(next(&mut watch).await, Update::Waiting(vec![]));
        let live = LiveText {
            after: 1,
            live: vec![LiveItem(Live::Text("Hel".into()))],
        };
        one.post_live(&live).await.unwrap();
        assert_eq!(
            next(&mut watch).await,
            Update::Live(Live::Text("Hel".into()))
        );
        b.client().send_message(&run.id, "more").await.unwrap();
        let waiting = Update::Waiting(vec!["more".into()]);
        assert_eq!(next(&mut watch).await, waiting);

        // Stop, pressed on one copy, reaches the runner waiting on the other.
        let told = tokio::spawn({
            let one = one.clone();
            async move { one.stopped().await }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        a.client().cancel_run(&run.id).await.unwrap();
        let told = timeout(Duration::from_secs(1), told).await;
        assert!(matches!(told, Ok(Ok(Ok(Told::Stop)))), "{told:?}");

        // And the list on one copy follows what the other changes.
        b.client().send_message(&run.id, "last").await.unwrap();
        let sent = b.client().run(&run.id).await.unwrap();
        while next(&mut list).await[0] != sent {}
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn text_postgres_will_not_keep_as_it_is_is_kept_anyway() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let launches = Launches::default();
        let a = Replica::launching(&database, &openai, launches.clone()).await;
        // Postgres keeps no NUL in text.
        let run = a.client().create_run(&new_run("a\0b\nmore")).await.unwrap();
        assert_eq!(run.title, "ab");
        let (first, _) = launches.next().await;
        a.client().send_message(&run.id, "x\0y").await.unwrap();
        let one = a.runner(&first);
        let taken = save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
        assert_eq!(taken.inputs, [user("a\0b\nmore"), user("x\0y")]);
        let append = Change::Append {
            events: vec![reply("\0")],
            images: Vec::new(),
        };
        save(&one, 2, append).await.unwrap();
        assert_eq!(one.load().await.unwrap().events[2], reply("\0"));

        // Live text past a mebibyte waits until it is saved.
        let mut watch = a.client().watch_run(&run.id, 3).await.unwrap();
        assert_eq!(next(&mut watch).await, Update::Waiting(vec![]));
        let live = |text: String| LiveText {
            after: 3,
            live: vec![LiveItem(Live::Text(text))],
        };
        one.post_live(&live("\0a".into())).await.unwrap();
        assert_eq!(next(&mut watch).await, Update::Live(Live::Text("a".into())));
        one.post_live(&live("b".repeat(1 << 20))).await.unwrap();
        one.post_live(&live("c".into())).await.unwrap();
        assert_eq!(next(&mut watch).await, Update::Live(Live::Text("c".into())));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_runner_waiting_to_be_told_hears_at_once_that_it_was_replaced() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let launches = Launches::default();
        let a = Replica::launching(&database, &openai, launches.clone()).await;
        let b = Replica::start(&database, &openai).await;
        let run = a.client().create_run(&new_run("go")).await.unwrap();
        let (first, _) = launches.next().await;
        let one = b.runner(&first);
        save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
        let waiting = |one: RunnerClient| tokio::spawn(async move { one.stopped().await });

        // Its pod went away, as far as the launcher knows.
        let told = waiting(one.clone());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!told.is_finished());
        a.server.ended(&first, "gone").await.unwrap();
        let told = timeout(Duration::from_secs(1), told).await;
        assert!(matches!(told, Ok(Ok(Ok(Told::Replaced)))), "{told:?}");

        // Another runner took over.
        a.client().send_message(&run.id, "again").await.unwrap();
        let (second, _) = launches.next().await;
        let two = b.runner(&second);
        let told = waiting(two.clone());
        tokio::time::sleep(Duration::from_millis(300)).await;
        a.server.ended(&second, "gone").await.unwrap();
        a.client().send_message(&run.id, "and again").await.unwrap();
        let told = timeout(Duration::from_secs(1), told).await;
        assert!(matches!(told, Ok(Ok(Ok(Told::Replaced)))), "{told:?}");
        let (third, _) = launches.next().await;
        let told = timeout(Duration::from_secs(1), b.runner(&first).stopped()).await;
        assert!(matches!(told, Ok(Ok(Told::Replaced))), "{told:?}");
        assert_eq!(third.attempt, 3);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_lost_listener_misses_nothing() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let launches = Launches::default();
        let a = Replica::launching(&database, &openai, launches.clone()).await;
        let b = Replica::start(&database, &openai).await;
        let run = a.client().create_run(&new_run("go")).await.unwrap();
        let (first, _) = launches.next().await;
        let one = b.runner(&first);
        save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
        let mut watch = a.client().watch_run(&run.id, 1).await.unwrap();

        let mut connection = database.connect().await;
        let mut cut = 0;
        for i in 0..20 {
            // Both copies' listeners are cut, and the run changes at once.
            let mut cuts: Vec<bool> = Vec::new();
            while cuts.len() < 2 {
                cuts = sqlx::query_scalar(
                    "WITH listening AS (SELECT pid FROM pg_stat_activity \
                     WHERE application_name = 'gratefulagents-listen' AND state = 'idle' \
                     AND query LIKE 'LISTEN%' AND datname = current_database()) \
                     SELECT pg_terminate_backend(pid) FROM listening \
                     WHERE (SELECT count(*) FROM listening) = 2",
                )
                .fetch_all(&mut connection)
                .await
                .unwrap();
            }
            cut += cuts.into_iter().filter(|cut| *cut).count();
            let append = Change::Append {
                events: vec![reply(&i.to_string())],
                images: Vec::new(),
            };
            save(&one, i + 1, append).await.unwrap();
        }
        let mut seen = Vec::new();
        while seen.len() < 20 {
            if let Update::Saved { seq, event, .. } = next(&mut watch).await {
                seen.push((seq, event));
            }
        }
        let all: Vec<_> = (0..20).map(|i| (i + 2, reply(&i.to_string()))).collect();
        assert_eq!(seen, all);
        assert_eq!(cut, 40);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn twenty_callers_on_two_copies_cause_one_refresh() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let a = Replica::start(&database, &openai).await;
        let b = Replica::start(&database, &openai).await;
        let fresh = jwt(now() + 3600, "acct_1", "fresh");
        openai.answer(Answer::Tokens {
            access: fresh.clone(),
            refresh: "refresh-2".into(),
        });
        let stale = jwt(now() - 10, "acct_1", "stale");
        let pushed = login(&stale, "refresh-1", now() - 10);
        a.client().push_login(ChatGpt, &pushed).await.unwrap();

        let callers: Vec<_> = (0..20)
            .map(|i| {
                let app = if i % 2 == 0 { a.client() } else { b.client() };
                tokio::spawn(async move { app.access_token(ChatGpt).await })
            })
            .collect();
        for caller in callers {
            let token = caller.await.unwrap().unwrap();
            assert_eq!(token.access_token, fresh);
            assert_eq!(token.account_id.as_deref(), Some("acct_1"));
        }
        assert_eq!(openai.refreshes(), ["refresh-1"]);

        // The new refresh token was kept for the next time.
        let mut connection = database.connect().await;
        sqlx::query("UPDATE provider_logins SET expires_at = 0")
            .execute(&mut connection)
            .await
            .unwrap();
        let expires_at = now() + 7200;
        let fresher = jwt(expires_at, "acct_1", "fresher");
        openai.answer(Answer::Tokens {
            access: fresher.clone(),
            refresh: "refresh-3".into(),
        });
        let token = b.server.access_token(ChatGpt).await.unwrap();
        assert_eq!(token.access_token, fresher);
        assert_eq!(token.expires_at, expires_at);
        assert_eq!(openai.refreshes(), ["refresh-1", "refresh-2"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_refresh_signs_out_and_a_failed_one_does_not() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let a = Replica::start(&database, &openai).await;
        let stale = jwt(now() - 10, "acct_1", "stale");
        let code = |result: api::Result<api::AccessToken>| result.unwrap_err().code;

        a.server
            .push_login(ChatGpt, login(&stale, "r1", 0))
            .await
            .unwrap();
        openai.answer(Answer::Status(503, "{}"));
        assert_eq!(
            code(a.server.access_token(ChatGpt).await),
            Code::Unavailable
        );
        // Those who ask meanwhile hear the same, without asking OpenAI.
        assert_eq!(
            code(a.server.access_token(ChatGpt).await),
            Code::Unavailable
        );
        assert!(a.server.login(ChatGpt).await.unwrap().signed_in);
        assert_eq!(openai.refreshes(), ["r1"]);
        // A new sign-in is tried at once, and an answer that is not about
        // the token is not taken as its end.
        a.server
            .push_login(ChatGpt, login(&stale, "r2", 0))
            .await
            .unwrap();
        openai.answer(Answer::Status(400, r#"{"error":"invalid_request"}"#));
        assert_eq!(
            code(a.server.access_token(ChatGpt).await),
            Code::Unavailable
        );
        assert!(a.server.login(ChatGpt).await.unwrap().signed_in);
        assert_eq!(openai.refreshes(), ["r1", "r2"]);

        // Every way OpenAI says a refresh token will not do again.
        for (status, body) in [
            (400, r#"{"error":"invalid_grant","error_description":"no"}"#),
            (401, r#"{"error":{"code":"token_expired"}}"#),
            (
                400,
                r#"{"error":{"code":"refresh_token_reused","message":"used"}}"#,
            ),
            (403, r#"{"error":{"code":"refresh_token_invalidated"}}"#),
        ] {
            a.server
                .push_login(ChatGpt, login(&stale, "spent", 0))
                .await
                .unwrap();
            openai.answer(Answer::Status(status, body));
            let refreshes = openai.refreshes().len();
            assert_eq!(
                code(a.server.access_token(ChatGpt).await),
                Code::SignedOut,
                "{body}"
            );
            assert!(!a.server.login(ChatGpt).await.unwrap().signed_in);
            // And it is not tried again.
            assert_eq!(code(a.server.access_token(ChatGpt).await), Code::SignedOut);
            assert_eq!(openai.refreshes().len(), refreshes + 1);
        }

        // OpenAI out of reach: nothing listens where it should be.
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let nowhere = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let c = Replica::serve(open(&database.url, &nowhere).await).await;
        c.server
            .push_login(ChatGpt, login(&stale, "r3", 0))
            .await
            .unwrap();
        assert_eq!(
            code(c.server.access_token(ChatGpt).await),
            Code::Unavailable
        );
        assert!(c.server.login(ChatGpt).await.unwrap().signed_in);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_token_chatgpt_refused_is_replaced_once_and_never_handed_out_again() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let a = Replica::start(&database, &openai).await;
        let b = Replica::start(&database, &openai).await;
        let bad = Some(runner_core::RejectedToken::of("refused"));

        // With OpenAI down, what is left of a token goes on working until
        // ChatGPT refuses it, and then on no copy.
        let last_minutes = login("refused", "r1", now() + 180);
        a.server.push_login(ChatGpt, last_minutes).await.unwrap();
        openai.answer(Answer::Status(503, "{}"));
        let token = a.server.access_token(ChatGpt).await.unwrap();
        assert_eq!(token.access_token, "refused");
        let error = b.client().access_after(ChatGpt, bad).await.unwrap_err();
        assert_eq!(error.code, Code::Unavailable);
        let error = a.server.access_token(ChatGpt).await.unwrap_err();
        assert_eq!(error.code, Code::Unavailable);
        assert!(a.server.login(ChatGpt).await.unwrap().signed_in);

        // All who report the same refusal get the one that took its place.
        let hours = login("refused", "r2", now() + 7200);
        a.server.push_login(ChatGpt, hours).await.unwrap();
        let fresh = jwt(now() + 3600, "acct_1", "fresh");
        openai.answer(Answer::Tokens {
            access: fresh.clone(),
            refresh: "r3".into(),
        });
        for copy in [&a, &b, &a] {
            let token = copy.client().access_after(ChatGpt, bad).await.unwrap();
            assert_eq!(token.access_token, fresh);
        }
        assert_eq!(openai.refreshes(), ["r1", "r1", "r2"]);
    }

    /// OpenAI spends the old refresh token as it answers, so a refresh cut
    /// short there would sign the user out.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refresh_is_saved_though_its_caller_hung_up_or_the_server_stops() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let stale = jwt(now() - 10, "acct_1", "stale");
        let kept = |salt: &str| jwt(now() + 3600, "acct_1", salt);
        let a = Replica::start(&database, &openai).await;

        // The caller hangs up while OpenAI is answering.
        let fresh = kept("hung up");
        openai.answer(Answer::Tokens {
            access: fresh.clone(),
            refresh: "r2".into(),
        });
        a.server
            .push_login(ChatGpt, login(&stale, "r1", 0))
            .await
            .unwrap();
        let app = a.client();
        let caller = tokio::spawn(async move { app.access_token(ChatGpt).await });
        eventually("a refresh", || async { openai.refreshes() == ["r1"] }).await;
        caller.abort();
        let mut connection = database.connect().await;
        let expires_at = "SELECT expires_at FROM provider_logins";
        for _ in 0..100 {
            let at: i64 = sqlx::query_scalar(expires_at)
                .fetch_one(&mut connection)
                .await
                .unwrap();
            if at > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            a.server.access_token(ChatGpt).await.unwrap().access_token,
            fresh
        );
        assert_eq!(openai.refreshes(), ["r1"]);

        // The server is told to stop while OpenAI is answering, and nobody
        // waits for the answer.
        let fresh = kept("stopped");
        openai.answer(Answer::Tokens {
            access: fresh.clone(),
            refresh: "r4".into(),
        });
        let b = open(&database.url, openai.url()).await;
        b.push_login(ChatGpt, login(&stale, "r3", 0)).await.unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopping) = tokio::sync::oneshot::channel::<()>();
        let serving = tokio::spawn({
            let b = b.clone();
            async move {
                let stopping = async {
                    let _ = stopping.await;
                };
                b.serve(listener, stopping).await
            }
        });
        let app = api::Client::new(&url, INSTALL).unwrap();
        let caller = tokio::spawn(async move { app.access_token(ChatGpt).await });
        eventually("a refresh", || async { openai.refreshes() == ["r1", "r3"] }).await;
        caller.abort();
        stop.send(()).unwrap();
        serving.await.unwrap().unwrap();
        // By the time it has stopped, the new tokens are saved.
        let at: i64 = sqlx::query_scalar(expires_at)
            .fetch_one(&mut connection)
            .await
            .unwrap();
        assert!(at > now(), "stopped before the refresh was saved");
        assert_eq!(
            a.server.access_token(ChatGpt).await.unwrap().access_token,
            fresh
        );
        assert_eq!(openai.refreshes(), ["r1", "r3"]);
    }

    /// The app takes its sign-in back when told that nothing was done, so a
    /// push that may have been saved never says so.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_cut_off_as_it_commits_is_in_doubt() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let a = Replica::start(&database, &openai).await;
        let mut connection = database.connect().await;
        for statement in [
            "CREATE FUNCTION cut_off() RETURNS TRIGGER LANGUAGE plpgsql AS $$ \
             BEGIN PERFORM pg_terminate_backend(pg_backend_pid()); RETURN NULL; END $$",
            "CREATE CONSTRAINT TRIGGER cut_off AFTER INSERT ON provider_logins \
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION cut_off()",
        ] {
            sqlx::query(statement)
                .execute(&mut connection)
                .await
                .unwrap();
        }
        let access = jwt(now() + 3600, "acct_1", "a");
        let pushed = login(&access, "r1", now() + 3600);
        let doubt = a.client().push_login(ChatGpt, &pushed).await.unwrap_err();
        assert_eq!(doubt.code, Code::Internal, "{doubt:?}");
        assert!(doubt.message.contains("may or may not"), "{doubt:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn signing_out_revokes_and_forgets() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let a = Replica::start(&database, &openai).await;
        a.server.delete_login(ChatGpt).await.unwrap();
        assert!(openai.revoked().is_empty());
        let access = jwt(now() + 3600, "acct_1", "a");
        a.client()
            .push_login(ChatGpt, &login(&access, "to-revoke", now() + 3600))
            .await
            .unwrap();
        a.client().delete_login(ChatGpt).await.unwrap();
        assert_eq!(openai.revoked(), ["to-revoke"]);
        assert!(!a.server.login(ChatGpt).await.unwrap().signed_in);
        let mut connection = database.connect().await;
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM provider_logins")
            .fetch_one(&mut connection)
            .await
            .unwrap();
        assert_eq!(left, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tokens_are_sealed_in_the_database() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let a = Replica::start(&database, &openai).await;
        let access = jwt(now() + 3600, "acct_1", "access-secret-8d1f");
        let refresh = "refresh-secret-5b2e";
        a.client()
            .push_login(ChatGpt, &login(&access, refresh, now() + 3600))
            .await
            .unwrap();
        let claude_access = "claude-access-secret";
        let claude_refresh = "claude-refresh-secret";
        a.client()
            .push_login(Claude, &login(claude_access, claude_refresh, now() + 3600))
            .await
            .unwrap();
        let session = "copilot-session-secret";
        let grant = "github-grant-secret";
        a.client()
            .push_login(Copilot, &login(session, grant, now() + 3600))
            .await
            .unwrap();
        let github = "github_pat_secret_77aa";
        let pushed = PushGitHub {
            token: github.into(),
        };
        let account = a.client().push_github(&pushed).await.unwrap().account;
        // The end of 2026, as GitHub said.
        assert_eq!(account.unwrap().expires_at, Some(1_798_709_400));
        a.client().create_run(&new_run("go")).await.unwrap();

        let mut connection = database.connect().await;
        let hex = |text: &str| text.bytes().map(|b| format!("{b:02x}")).collect::<String>();
        for table in [
            "provider_logins",
            "github",
            "runs",
            "events",
            "inputs",
            "launches",
            "replies",
        ] {
            let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT t::text FROM {table} t"
            )))
            .fetch_all(&mut connection)
            .await
            .unwrap();
            for row in rows {
                for secret in [
                    access.as_str(),
                    refresh,
                    "access-secret-8d1f",
                    claude_access,
                    claude_refresh,
                    session,
                    grant,
                    github,
                ] {
                    assert!(!row.contains(secret), "{table}: {row}");
                    assert!(!row.contains(&hex(secret)), "{table} holds it in hex");
                }
            }
        }
        assert_eq!(
            a.server.access_token(ChatGpt).await.unwrap().access_token,
            access
        );

        // Even with the same key, a grant cannot be substituted for a session.
        sqlx::query(
            "UPDATE provider_logins SET access_token = refresh_token WHERE provider = 'copilot'",
        )
        .execute(&mut connection)
        .await
        .unwrap();
        let error = a.server.access_token(Copilot).await.unwrap_err();
        assert_eq!(error.code, Code::SignedOut);
        let error = a.client().limits(Copilot).await.unwrap_err();
        assert_eq!(error.code, Code::SignedOut);

        // Changing the label on a sealed credential cannot move it from
        // one subscription to the other, even under the same token key.
        sqlx::query("UPDATE provider_logins SET access_token = (SELECT access_token FROM provider_logins WHERE provider = 'chatgpt') WHERE provider = 'claude'")
            .execute(&mut connection).await.unwrap();
        let error = a.server.access_token(Claude).await.unwrap_err();
        assert_eq!(error.code, Code::SignedOut);

        // Another key cannot read it, and asks for a new sign-in.
        let config = Config {
            database_url: database.url.clone(),
            install_token: INSTALL.into(),
            token_key: TokenKey::from_base64("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=")
                .unwrap(),
            openai: openai.url().into(),
            github: openai.url().into(),
            claude_token_url: format!("{}/v1/oauth/token", openai.url()),
            idle: Duration::from_secs(60),
            keep_disks: Duration::from_secs(86400),
            private_web: true,
        };
        let pods = Pods::new(server::FakeReviews, NAMESPACE, ACCOUNT);
        let other = PgServer::open(config, pods).await.unwrap();
        let unread = other.access_token(ChatGpt).await.unwrap_err();
        assert_eq!(unread.code, Code::SignedOut);
        assert!(!unread.message.contains(refresh));
        assert_eq!(other.github().await.unwrap().account, None);
        other
            .push_login(ChatGpt, login(&access, refresh, now() + 3600))
            .await
            .unwrap();
        assert_eq!(
            other.access_token(ChatGpt).await.unwrap().access_token,
            access
        );
        other.close();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_pod_is_known_only_by_a_token_for_its_audience_account_and_namespace() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let launches = Launches::default();
        let a = Replica::launching(&database, &openai, launches.clone()).await;
        let run = a.client().create_run(&new_run("go")).await.unwrap();
        let (first, _) = launches.next().await;
        let name = pod::name(&first);
        for token in [
            fake_token("other", NAMESPACE, ACCOUNT, &name),
            fake_token(pod::AUDIENCE, "elsewhere", ACCOUNT, &name),
            fake_token(pod::AUDIENCE, NAMESPACE, "default", &name),
            fake_token(pod::AUDIENCE, NAMESPACE, ACCOUNT, "server-0"),
            fake_token(pod::AUDIENCE, NAMESPACE, ACCOUNT, &format!("{name}x")),
            "not-a-token".into(),
        ] {
            let pod = RunnerClient::new(&a.url, &run.id, &token).unwrap();
            assert_eq!(
                pod.load().await.unwrap_err().code,
                Code::Unauthorized,
                "{token}"
            );
        }
        assert_eq!(a.runner(&first).load().await.unwrap().run.id, run.id);
        // Nor does a pod reach another run.
        let other = a.client().create_run(&new_run("other")).await.unwrap();
        let elsewhere = RunnerClient::new(&a.url, &other.id, &pod_token(&first)).unwrap();
        assert_eq!(elsewhere.load().await.unwrap_err().code, Code::Forbidden);
    }

    /// Records what it is asked, and holds the start of one run until told.
    #[derive(Clone, Default)]
    struct Slow {
        done: Arc<Mutex<Vec<String>>>,
        hold: Arc<Mutex<Option<String>>>,
        release: Arc<Notify>,
    }

    impl Launcher for Slow {
        async fn start(&self, runner: &Runner, _: &Run) -> anyhow::Result<()> {
            let held = lock(&self.hold).clone();
            if held.as_deref() == Some(runner.run.as_str()) {
                self.release.notified().await;
            }
            lock(&self.done).push(format!("start {} {}", runner.run, runner.attempt));
            Ok(())
        }

        async fn stop(&self, runner: &Runner) -> anyhow::Result<()> {
            lock(&self.done).push(format!("stop {} {}", runner.run, runner.attempt));
            Ok(())
        }

        async fn forget(&self, run: &str) -> anyhow::Result<()> {
            lock(&self.done).push(format!("forget {run}"));
            Ok(())
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn launches_go_in_order_and_a_slow_one_holds_up_no_other_run() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let slow = Slow::default();
        let a = Replica::launching(&database, &openai, slow.clone()).await;
        let x = new_run("x");
        *lock(&slow.hold) = Some(x.id.clone());
        a.client().create_run(&x).await.unwrap();
        let y = a.client().create_run(&new_run("y")).await.unwrap();
        let started_y = format!("start {} 1", y.id);
        eventually("the other run starts", || async {
            lock(&slow.done).contains(&started_y)
        })
        .await;

        // While x's first start hangs, its runner goes and a message
        // starts another: those wait their turn.
        let first = Runner {
            run: x.id.clone(),
            attempt: 1,
        };
        a.server.ended(&first, "gone").await.unwrap();
        a.client().send_message(&x.id, "again").await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!lock(&slow.done).iter().any(|done| done.contains(&x.id)));
        *lock(&slow.hold) = None;
        slow.release.notify_one();
        let want = [
            format!("start {} 1", x.id),
            format!("stop {} 1", x.id),
            format!("start {} 2", x.id),
        ];
        eventually("x's launches are done", || async {
            let done = lock(&slow.done).clone();
            let of_x: Vec<_> = done
                .into_iter()
                .filter(|done| done.contains(&x.id))
                .collect();
            of_x == want
        })
        .await;
        assert_eq!(a.client().run(&x.id).await.unwrap().status, Status::Running);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_deleted_as_its_runner_starts_leaves_no_runner() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let slow = Slow::default();
        let a = Replica::launching(&database, &openai, slow.clone()).await;
        let b = Replica::launching(&database, &openai, slow.clone()).await;
        let run = new_run("go");
        *lock(&slow.hold) = Some(run.id.clone());
        a.client().create_run(&run).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        b.client().delete_run(&run.id).await.unwrap();
        assert!(a.client().runs().await.unwrap().is_empty());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(lock(&slow.done).is_empty(), "the start comes first");
        slow.release.notify_one();
        let want = [
            format!("start {} 1", run.id),
            format!("stop {} 1", run.id),
            format!("forget {}", run.id),
        ];
        eventually("its runner is stopped and its disk deleted", || async {
            *lock(&slow.done) == want
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_runner_that_ignores_stop_is_stopped_by_force() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let launches = Launches::default();
        let a = Replica::launching(&database, &openai, launches.clone()).await;
        let run = a.client().create_run(&new_run("go")).await.unwrap();
        let (first, _) = launches.next().await;
        let one = a.runner(&first);
        save(&one, 0, Change::TAKE_INPUTS).await.unwrap();
        a.client().cancel_run(&run.id).await.unwrap();
        let mut connection = database.connect().await;
        // As if Stop was pressed two minutes ago.
        sqlx::query("UPDATE runs SET stop_asked_at = stop_asked_at - 120000")
            .execute(&mut connection)
            .await
            .unwrap();
        eventually("the run is interrupted", || async {
            a.client().run(&run.id).await.unwrap().status == Status::Interrupted
        })
        .await;
        let now = a.client().run(&run.id).await.unwrap();
        let problem = now.problem.unwrap();
        assert!(problem.contains("did not stop"), "{problem}");
        eventually("its runner is stopped", || async {
            launches.stopped().contains(&first)
        })
        .await;
        let append = Change::Append {
            events: vec![reply("late")],
            images: Vec::new(),
        };
        assert_eq!(
            save(&one, 1, append).await.unwrap_err().code,
            Code::Replaced
        );
    }

    /// One asked before questions were kept by the run.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_question_from_before_an_update_is_still_open() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let mut connection = database.connect().await;
        let mut before = sqlx::migrate!();
        let migrations = before.migrations.iter().filter(|one| one.version < 36);
        before.migrations = migrations.cloned().collect();
        before.run(&mut connection).await.unwrap();
        let id = uuid::Uuid::now_v7();
        sqlx::query(
            "INSERT INTO runs (id, title, repo, branch, model, status, attempt, created_at, \
             updated_at) VALUES ($1, 'Old', 'https://example.com/a', 'main', 'gpt-test', \
             'asking', 1, 1, 1)",
        )
        .bind(id)
        .execute(&mut connection)
        .await
        .unwrap();
        let asked = Event::Asked {
            call_id: "c1".into(),
            tool: "shell".into(),
            scope: "printf '\0'".into(),
            reason: "May I?".into(),
            reviewer: None,
            secrets: Vec::new(),
        };
        for (event, seq) in [user("go"), asked].iter().zip(1_i64..) {
            sqlx::query("INSERT INTO events (run_id, seq, body) VALUES ($1, $2, $3)")
                .bind(id)
                .bind(seq)
                .bind(serde_json::to_string(event).unwrap())
                .execute(&mut connection)
                .await
                .unwrap();
        }
        let launches = Launches::default();
        let a = Replica::launching(&database, &openai, launches.clone()).await;
        let app = a.client();
        let id = id.to_string();
        assert_eq!(app.run(&id).await.unwrap().asks.as_deref(), Some("c1"));
        app.answer(&id, "c1", runner_core::event::Answer::Once)
            .await
            .unwrap();
        assert_eq!(launches.next().await.0.attempt, 2);
        assert_eq!(app.run(&id).await.unwrap().asks, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_restart_interrupts_nothing_and_starts_nothing_twice() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let launches = Launches::default();
        let a = Replica::launching(&database, &openai, launches.clone()).await;
        let run = a.client().create_run(&new_run("go")).await.unwrap();
        let (first, _) = launches.next().await;
        save(&a.runner(&first), 0, Change::TAKE_INPUTS)
            .await
            .unwrap();
        drop(a);

        let b = Replica::launching(&database, &openai, launches.clone()).await;
        let again = launches.next_within(Duration::from_millis(500)).await;
        assert_eq!(again, None);
        assert_eq!(
            b.client().run(&run.id).await.unwrap().status,
            Status::Running
        );
        let append = Change::Append {
            events: vec![reply("on")],
            images: Vec::new(),
        };
        let saved = save(&b.runner(&first), 1, append).await.unwrap();
        assert_eq!(saved.last, 2);
    }
}
