//! The cloud clock, restarts and copies sharing a schedule. Each test has
//! its own database, including its own fixed value of now_ms().

#[cfg(not(test_database))]
#[path = "common/without_postgres.rs"]
mod skipped;

#[cfg(test_database)]
mod common;

#[cfg(test_database)]
mod postgres {
    use std::time::Duration;

    use api::automation::{self, Action, Automation, Change, Occurrence, Spec, Target};
    use api::testing::Launches;
    use api::{Code, NewRun, Save, Server, Status};
    use runner_core::event::Event;
    use runner_core::project::{Organize, Workspace};
    use server::PgServer;
    use sqlx::{Connection, PgConnection};
    use uuid::Uuid;

    use crate::common::{Database, OpenAi, Replica, eventually};

    const NOW: i64 = 1_704_067_200_123;

    async fn setup() -> (Database, OpenAi, Replica, PgConnection) {
        let database = Database::new().await;
        let openai = OpenAi::start().await;
        let a = Replica::start(&database, &openai).await;
        let mut sql = database.connect().await;
        sqlx::query(
            "CREATE OR REPLACE FUNCTION now_ms() RETURNS BIGINT LANGUAGE SQL VOLATILE \
             RETURN 1704067200123::BIGINT",
        )
        .execute(&mut sql)
        .await
        .unwrap();
        (database, openai, a, sql)
    }

    fn spec(name: &str) -> Spec {
        Spec {
            name: name.into(),
            prompt: "Review the latest changes.\nList any regressions.".into(),
            model: "gpt-test".into(),
            effort: Some("high".into()),
            target: Target::Empty,
            cron: "0 9 * * MON-FRI".into(),
            timezone: "America/New_York".into(),
        }
    }

    async fn saved(server: &PgServer, id: &str) -> Automation {
        server
            .automations()
            .await
            .unwrap()
            .into_iter()
            .find(|saved| saved.id == id)
            .unwrap()
    }

    async fn add(server: &PgServer, name: &str) -> Automation {
        let change = Change::create(spec(name));
        server.change_automation(change.clone()).await.unwrap();
        saved(server, &change.id).await
    }

    /// Make the only schedule in the database many occurrences late.
    async fn overdue(sql: &mut PgConnection) {
        sqlx::query("UPDATE automations SET next_at = 1")
            .execute(sql)
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_restarting_copies_start_one_overdue_run_on_the_database_clock() {
        let (db, openai, first, mut sql) = setup().await;
        let schedule = add(&first.server, "Morning review").await;
        assert_eq!(
            schedule.next_at,
            Some(schedule.spec.next_after(NOW).unwrap())
        );
        first.server.close();
        overdue(&mut sql).await;
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(first.server.runs().await.unwrap().is_empty());

        let launches = Launches::default();
        let (a, b) = tokio::join!(
            Replica::launching(&db, &openai, launches.clone()),
            Replica::launching(&db, &openai, launches.clone()),
        );
        let (runner, run) = launches.next().await;
        assert_eq!(run.title, schedule.spec.name);
        assert_eq!(run.model, schedule.spec.model);
        assert_eq!(run.effort, schedule.spec.effort);
        assert_eq!(run.status, Status::Running);
        let taken = b
            .server
            .save(
                &runner,
                Save {
                    after: 0,
                    change: api::Change::TAKE_INPUTS,
                },
            )
            .await
            .unwrap();
        assert_eq!(taken.inputs, [Event::user(schedule.spec.prompt)]);
        let after = saved(&a.server, &schedule.id).await;
        assert_eq!(after.next_at, schedule.next_at);
        assert_eq!(after.version, schedule.version);
        assert_eq!(
            after.recent,
            [Occurrence {
                run: run.id,
                at: NOW,
                manual: false
            }]
        );
        assert_eq!(b.server.runs().await.unwrap().len(), 1);
    }

    fn one_conflict((a, b): (api::Result<()>, api::Result<()>)) {
        match (a, b) {
            (Ok(()), Err(error)) | (Err(error), Ok(())) => assert_eq!(error.code, Code::Conflict),
            other => panic!("expected one change and one conflict, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_creates_edits_and_manual_retries_are_serialized() {
        let (db, openai, a, mut sql) = setup().await;
        let b = Replica::start(&db, &openai).await;
        let create = Change::create(spec("Daily"));
        one_conflict(tokio::join!(
            a.server.change_automation(create.clone()),
            b.server.change_automation(create.clone()),
        ));
        let first = saved(&a.server, &create.id).await;
        one_conflict(tokio::join!(
            a.server.change_automation(first.change(Action::Pause)),
            b.server.change_automation(first.change(Action::Pause)),
        ));
        let paused = saved(&b.server, &create.id).await;
        let once = paused.change(Action::Run {
            run: Uuid::now_v7().to_string(),
        });
        let (left, right) = tokio::join!(
            a.server.change_automation(once.clone()),
            b.server.change_automation(once),
        );
        left.unwrap();
        right.unwrap();
        let after = saved(&a.server, &create.id).await;
        assert_eq!(after.next_at, None);
        assert_eq!(after.recent.len(), 1);
        let starts: i64 =
            sqlx::query_scalar("SELECT count(*) FROM launches WHERE action = 'start'")
                .fetch_one(&mut sql)
                .await
                .unwrap();
        assert_eq!(starts, 1);
        a.server.delete_run(&after.recent[0].run).await.unwrap();
        let another = || {
            paused.change(Action::Run {
                run: Uuid::now_v7().to_string(),
            })
        };
        one_conflict(tokio::join!(
            a.server.change_automation(another()),
            b.server.change_automation(another()),
        ));
        assert_eq!(saved(&a.server, &create.id).await.recent.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_manual_start_cannot_claim_an_unrelated_run_id() {
        let (db, openai, a, _sql) = setup().await;
        let b = Replica::start(&db, &openai).await;
        let first = add(&a.server, "One").await;
        let second = add(&b.server, "Two").await;
        let other = a
            .server
            .create_run(NewRun::new("", "", "Other", "gpt-test"))
            .await
            .unwrap();
        let claim = first.change(Action::Run {
            run: other.id.clone(),
        });
        assert_eq!(
            a.server.change_automation(claim).await.unwrap_err().code,
            Code::Conflict
        );
        assert_eq!(b.server.run(&other.id).await.unwrap(), other);
        assert_eq!(saved(&b.server, &first.id).await, first);

        // Different automation locks, but the same requested run id.
        let run = Uuid::now_v7().to_string();
        let action = Action::Run { run: run.clone() };
        one_conflict(tokio::join!(
            a.server.change_automation(first.change(action.clone())),
            b.server.change_automation(second.change(action)),
        ));
        let all = a.server.automations().await.unwrap();
        let links: Vec<_> = all.iter().filter(|item| !item.recent.is_empty()).collect();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].recent[0].run, run);
        assert_eq!(b.server.run(&run).await.unwrap().title, links[0].spec.name);
        assert_eq!(links[0].next_at, first.next_at);
    }

    #[tokio::test]
    async fn a_run_outside_the_recent_five_still_blocks_overlap() {
        let (_db, _openai, a, mut sql) = setup().await;
        let schedule = add(&a.server, "Daily").await;
        let mut runs = Vec::new();
        // Make the newest id the oldest run and order activity differently too.
        for at in (1_i64..=7).rev() {
            let id = Uuid::now_v7();
            let change = schedule.change(Action::Run {
                run: id.to_string(),
            });
            a.server.change_automation(change).await.unwrap();
            sqlx::query(
                "UPDATE runs SET status = 'done', created_at = $2, updated_at = -$2 WHERE id = $1",
            )
            .bind(id)
            .bind(at)
            .execute(&mut sql)
            .await
            .unwrap();
            runs.push(id);
        }
        a.server.delete_run(&runs[0].to_string()).await.unwrap();
        let listed = saved(&a.server, &schedule.id).await;
        assert_eq!(
            listed.recent.iter().map(|item| item.at).collect::<Vec<_>>(),
            [6, 5, 4, 3, 2]
        );
        let oldest = runs[6];
        // Idempotence is not limited to the recent five either.
        let retry = schedule.change(Action::Run {
            run: oldest.to_string(),
        });
        a.server.change_automation(retry).await.unwrap();
        let manual = schedule.change(Action::Run {
            run: Uuid::now_v7().to_string(),
        });
        for (status, commands) in [
            ("running", "[]"),
            ("asking", "[]"),
            ("done", r#"["build"]"#),
        ] {
            sqlx::query("UPDATE runs SET status = $2, commands = $3 WHERE id = $1")
                .bind(oldest)
                .bind(status)
                .bind(commands)
                .execute(&mut sql)
                .await
                .unwrap();
            assert_eq!(
                a.server
                    .change_automation(manual.clone())
                    .await
                    .unwrap_err(),
                automation::busy()
            );
            overdue(&mut sql).await;
            eventually("the busy time was skipped", || async {
                saved(&a.server, &schedule.id).await.next_at == schedule.next_at
            })
            .await;
            assert_eq!(a.server.runs().await.unwrap().len(), 6);
        }
        // Commands left in the row no longer count once the runner has gone.
        sqlx::query("UPDATE runs SET waits_until = 0 WHERE id = $1")
            .bind(oldest)
            .execute(&mut sql)
            .await
            .unwrap();
        overdue(&mut sql).await;
        eventually("a fresh run starts", || async {
            a.server.runs().await.unwrap().len() == 7
        })
        .await;
        let listed = saved(&a.server, &schedule.id).await;
        assert_eq!(listed.next_at, schedule.next_at);
        assert!(!listed.recent[0].manual);
        assert_eq!(listed.recent[0].at, NOW);
    }

    #[tokio::test]
    async fn an_unusable_target_advances_with_an_error_instead_of_starting_a_run() {
        let (_db, _openai, a, mut sql) = setup().await;
        let schedule = add(&a.server, "Review").await;
        let mut broken = schedule.spec.clone();
        broken.target = Target::Folder {
            folder: "/tmp/fake".into(),
        };
        sqlx::query("UPDATE automations SET next_at = 1, spec = $1")
            .bind(serde_json::to_string(&broken).unwrap())
            .execute(&mut sql)
            .await
            .unwrap();
        eventually("the error is visible", || async {
            saved(&a.server, &schedule.id).await.last_error.is_some()
        })
        .await;
        let failed = saved(&a.server, &schedule.id).await;
        assert_eq!(failed.next_at, schedule.next_at);
        assert!(a.server.runs().await.unwrap().is_empty());
        // A successful manual start clears the old problem, not the schedule.
        sqlx::query("UPDATE automations SET spec = $1")
            .bind(serde_json::to_string(&schedule.spec).unwrap())
            .execute(&mut sql)
            .await
            .unwrap();
        let run = schedule.change(Action::Run {
            run: Uuid::now_v7().to_string(),
        });
        a.server.change_automation(run).await.unwrap();
        let fixed = saved(&a.server, &schedule.id).await;
        assert!(fixed.last_error.is_none());
        assert_eq!(fixed.next_at, schedule.next_at);
    }

    #[tokio::test]
    async fn schedules_rest_while_their_project_is_archived() {
        let (_db, _openai, a, mut sql) = setup().await;
        let (repo, branch) = ("https://example.com/team/web", "main");
        let create = Organize::Create {
            name: "Shop".into(),
            workspace: Some(Workspace {
                location: repo.into(),
                branch: branch.into(),
            }),
        };
        let project = a.server.organize_project(create).await.unwrap();
        let id = project.id.unwrap();
        let archive = async |archived| {
            let id = id.clone();
            let change = Organize::Archive { id, archived };
            a.server.organize_project(change).await.unwrap();
        };
        for target in [
            Target::Project {
                project: id.clone(),
            },
            Target::InProject {
                project: id.clone(),
            },
            Target::Repository {
                repo: repo.into(),
                branch: branch.into(),
            },
        ] {
            let change = Change::create(Spec {
                target,
                ..spec("Daily")
            });
            a.server.change_automation(change).await.unwrap();
        }
        let next = Some(spec("Daily").next_after(NOW).unwrap());
        let passed = || async {
            let all = a.server.automations().await.unwrap();
            all.iter().all(|automation| automation.next_at == next)
        };
        archive(true).await;
        overdue(&mut sql).await;
        eventually("each time was skipped", passed).await;
        assert!(a.server.runs().await.unwrap().is_empty());
        for automation in a.server.automations().await.unwrap() {
            assert_eq!(automation.last_error, None);
            assert_eq!(automation.recent, []);
        }
        archive(false).await;
        overdue(&mut sql).await;
        eventually("each starts", passed).await;
        let runs = a.server.runs().await.unwrap();
        assert_eq!(runs.len(), 3);
        let lead = runs.iter().find(|run| run.coordinator).unwrap();
        assert_eq!(lead.project.as_ref(), Some(&id));
        let all = a.server.automations().await.unwrap();
        let recent = Occurrence {
            run: lead.id.clone(),
            at: NOW,
            manual: false,
        };
        assert_eq!(all[0].recent, [recent]);

        // Nothing piles up in the conversation while it is at work.
        overdue(&mut sql).await;
        eventually("each time was skipped again", passed).await;
        let waiting: i64 = sqlx::query_scalar("SELECT count(*) FROM inputs WHERE run_id = $1")
            .bind(lead.id.parse::<Uuid>().unwrap())
            .fetch_one(&mut sql)
            .await
            .unwrap();
        assert_eq!(waiting, 1);
        assert_eq!(a.server.runs().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn locked_or_failed_rows_do_not_hold_up_the_next_automation() {
        let (db, openai, a, mut sql) = setup().await;
        let locked = add(&a.server, "Locked").await;
        let failed = add(&a.server, "Failed").await;
        let invalid = add(&a.server, "Invalid").await;
        let good = add(&a.server, "Good").await;
        a.server.close();
        let mut broken = invalid.spec.clone();
        broken.timezone = "Not/AZone".into();
        sqlx::query("UPDATE automations SET spec = $2 WHERE id = $1")
            .bind(invalid.id.parse::<Uuid>().unwrap())
            .bind(serde_json::to_string(&broken).unwrap())
            .execute(&mut sql)
            .await
            .unwrap();
        // Fail the advance *after* inserting and linking the new run.
        sqlx::raw_sql(
            "UPDATE automations SET next_at = CASE WHEN spec LIKE '%Good%' THEN 2 ELSE 1 END;
             ALTER TABLE automations ADD CONSTRAINT fail_advance CHECK (next_at = 1 OR spec NOT LIKE '%Failed%');",
        )
        .execute(&mut sql)
        .await
        .unwrap();
        let mut tx = sql.begin().await.unwrap();
        sqlx::query("SELECT id FROM automations WHERE id = $1 FOR UPDATE")
            .bind(locked.id.parse::<Uuid>().unwrap())
            .execute(&mut *tx)
            .await
            .unwrap();
        let b = Replica::start(&db, &openai).await;
        eventually("the healthy automation started", || async {
            !saved(&b.server, &good.id).await.recent.is_empty()
        })
        .await;
        assert_eq!(saved(&b.server, &locked.id).await.next_at, Some(1));
        assert_eq!(saved(&b.server, &failed.id).await.next_at, Some(1));
        let paused = saved(&b.server, &invalid.id).await;
        assert!(paused.last_error.is_some());
        assert!(paused.next_at.is_none());
        assert_eq!(b.server.runs().await.unwrap().len(), 1);
        let starts: i64 = sqlx::query_scalar("SELECT count(*) FROM launches")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(starts, 1);
        b.server
            .change_automation(failed.change(Action::Pause))
            .await
            .unwrap();
        b.server
            .change_automation(paused.change(Action::Save { spec: invalid.spec }))
            .await
            .unwrap();
        assert!(saved(&b.server, &invalid.id).await.last_error.is_none());
        tx.commit().await.unwrap();
        eventually("the unlocked schedule was not lost", || async {
            !saved(&b.server, &locked.id).await.recent.is_empty()
        })
        .await;
    }
}
