//! Runners that wait between turns: until when, on any copy of the server,
//! for how long they are waited for, and who goes when there is no room. And
//! the disks of runs, which go once the runs are unused.

#[cfg(not(test_database))]
#[path = "common/without_postgres.rs"]
mod skipped;

#[cfg(test_database)]
mod common;

#[cfg(test_database)]
mod postgres {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use api::testing::Launches;
    use api::{
        Change, Code, Ended, Launcher, NewRun, Run, Runner, RunnerClient, Save, Status, Told,
    };
    use runner_core::event::Outcome;
    use sqlx::PgConnection;
    use tokio::task::JoinHandle;
    use tokio::time::{Instant, timeout};

    use crate::common::*;

    fn new_run(prompt: &str) -> NewRun {
        let repo = "https://example.com/team/repo.git";
        NewRun::new(repo, "main", prompt, "gpt-test")
    }

    /// A run on `on` whose first runner has finished its turn.
    async fn finished(on: &Replica, launches: &Launches, prompt: &str) -> (Run, Runner) {
        let run = on.client().create_run(&new_run(prompt)).await.unwrap();
        let (first, _) = launches.next().await;
        finish(&on.runner(&first), 0).await;
        (run, first)
    }

    /// Take what waits after the event numbered `after`, which is one
    /// message, and end the turn.
    async fn finish(runner: &RunnerClient, after: i64) {
        let done = Change::Finish {
            outcome: Outcome::Done,
        };
        for (after, change) in [(after, Change::TAKE_INPUTS), (after + 1, done)] {
            runner.save(&Save { after, change }).await.unwrap();
        }
    }

    type Waiting = JoinHandle<api::Result<bool>>;

    /// Have `runner` wait, as the server knows once this returns.
    async fn wait(runner: RunnerClient) -> Waiting {
        let waiting = tokio::spawn(async move { runner.next().await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!waiting.is_finished(), "there is nothing to do yet");
        waiting
    }

    /// What a waiting runner is told: whether there is work.
    async fn told(waiting: Waiting) -> bool {
        let told = timeout(Duration::from_secs(2), waiting).await;
        told.expect("an answer").unwrap().unwrap()
    }

    /// Make `column` of every run's row `by` milliseconds earlier.
    async fn earlier(connection: &mut PgConnection, column: &str, by: i64) {
        let update = format!("UPDATE runs SET {column} = {column} - {by}");
        sqlx::query(sqlx::AssertSqlSafe(update))
            .execute(connection)
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_waiting_runner_is_told_to_go_when_its_time_is_up() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let launches = Launches::default();
        let idle = Duration::from_millis(1500);
        let server = open_with(&database.url, openai.url(), |c| c.idle = idle).await;
        server.launch(launches.clone());
        let a = Replica::serve(server).await;
        let (run, first) = finished(&a, &launches, "go").await;
        let started = Instant::now();
        let waiting = wait(a.runner(&first)).await;
        assert!(!told(waiting).await, "it may go");
        let waited = started.elapsed();
        assert!(waited >= idle && waited < idle * 2, "{waited:?}");
        // For good: asking again, as after a restart, does not change that.
        assert!(!a.runner(&first).next().await.unwrap());
        a.client().send_message(&run.id, "more").await.unwrap();
        let (second, _) = launches.next().await;
        assert!(second.attempt > first.attempt);

        // One whose pod has been up for long goes at once: a pod may only
        // run for so long, and the next turn could be cut short.
        finish(&a.runner(&second), 2).await;
        let mut connection = database.connect().await;
        earlier(&mut connection, "launched_at", 7 * 3600 * 1000).await;
        let started = Instant::now();
        assert!(!a.runner(&second).next().await.unwrap());
        assert!(started.elapsed() < Duration::from_secs(1));

        // And any, with no time to wait.
        let none = open_with(&database.url, openai.url(), |c| c.idle = Duration::ZERO).await;
        let b = Replica::serve(none).await;
        a.client().send_message(&run.id, "on").await.unwrap();
        let (third, _) = launches.next().await;
        finish(&b.runner(&third), 4).await;
        assert!(!b.runner(&third).next().await.unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_runner_that_waits_on_one_copy_hears_from_another() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let launches = Launches::default();
        let a = Replica::launching(&database, &openai, launches.clone()).await;
        let b = Replica::launching(&database, &openai, launches.clone()).await;
        let (run, first) = finished(&a, &launches, "go").await;
        for after in [2, 4, 6] {
            let waiting = wait(a.runner(&first)).await;
            let sent = Instant::now();
            b.client().send_message(&run.id, "more").await.unwrap();
            assert!(told(waiting).await, "there is work");
            assert!(sent.elapsed() < Duration::from_millis(500));
            finish(&b.runner(&first), after).await;
        }
        // The copy it waits on stops, and it finds the other.
        let waiting = a.runner(&first);
        let asking = tokio::spawn(async move { waiting.next().await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(a);
        assert!(asking.await.unwrap().is_err(), "a is gone");
        let waiting = wait(b.runner(&first)).await;
        b.client().send_message(&run.id, "more").await.unwrap();
        assert!(told(waiting).await);
        let none = launches.next_within(Duration::from_millis(300)).await;
        assert_eq!(none, None, "one runner did it all");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_waiting_runner_that_stays_silent_is_replaced() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let launches = Launches::default();
        let a = Replica::launching(&database, &openai, launches.clone()).await;
        let (run, first) = finished(&a, &launches, "go").await;
        a.server.wait_then_disconnect(&first).await;
        a.client().send_message(&run.id, "more").await.unwrap();
        a.client().cancel_run(&run.id).await.unwrap();
        let none = launches.next_within(Duration::from_millis(300)).await;
        assert_eq!(none, None, "it still has time to take it up");

        // As if that was a minute ago.
        let mut connection = database.connect().await;
        earlier(&mut connection, "called_at", 60_000).await;
        let (second, launched) = launches.next().await;
        assert_eq!(second.attempt, first.attempt + 1);
        assert_eq!((launched.status, launched.problem), (Status::Running, None));
        assert!(launches.stopped().contains(&first));
        assert!(!a.runner(&first).next().await.unwrap());
        // It is told of the Stop too.
        let two = a.runner(&second);
        let stop = timeout(Duration::from_secs(1), two.stopped()).await;
        assert_eq!(stop.unwrap().unwrap(), Told::Stop);

        // One that took its work up is left alone, however long it takes.
        finish(&two, 2).await;
        let waiting = wait(a.runner(&second)).await;
        a.client().send_message(&run.id, "on").await.unwrap();
        assert!(told(waiting).await);
        earlier(&mut connection, "called_at", 60_000).await;
        let none = launches.next_within(Duration::from_secs(6)).await;
        assert_eq!(none, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn who_has_waited_longest_makes_room() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let launches = Launches::default();
        let a = Replica::launching(&database, &openai, launches.clone()).await;
        let mut waiting = Vec::new();
        for prompt in ["one", "two", "three"] {
            let (run, runner) = finished(&a, &launches, prompt).await;
            waiting.push((run, wait(a.runner(&runner)).await));
        }
        let (second, third) = (waiting.remove(1), waiting.remove(1));
        let (_, first) = waiting.remove(0);

        // No room for a new one, until the first has gone.
        launches.full_for(1);
        let new = a.client().create_run(&new_run("new")).await.unwrap();
        assert!(!told(first).await, "it has to go");
        let (runner, started) = launches.next().await;
        assert_eq!((&runner.run, started.status), (&new.id, Status::Running));
        assert!(!second.1.is_finished() && !third.1.is_finished());

        // Started, but with no machine to run on.
        a.server.crowded(&runner).await.unwrap();
        assert!(!told(second.1).await, "it has to go");
        assert!(!third.1.is_finished());
        // One that is not needed any more frees nothing.
        let old = Runner {
            attempt: 0,
            ..runner.clone()
        };
        a.server.crowded(&old).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!third.1.is_finished());

        // Who made room carries on in a new runner.
        a.client().send_message(&second.0.id, "more").await.unwrap();
        let (again, _) = launches.next().await;
        assert_eq!((again.run, again.attempt), (second.0.id, 2));

        // With nobody left to go, the user is told.
        a.server.crowded(&runner).await.unwrap();
        assert!(!told(third.1).await);
        launches.full_for(1);
        let late = a.client().create_run(&new_run("late")).await.unwrap();
        eventually("the run is interrupted", || async {
            a.client().run(&late.id).await.unwrap().status == Status::Interrupted
        })
        .await;
        let problem = a.client().run(&late.id).await.unwrap().problem.unwrap();
        assert!(problem.starts_with("There is no room"), "{problem}");
    }

    /// Fails to delete the first disk it is asked to.
    #[derive(Clone, Default)]
    struct Stubborn {
        launches: Launches,
        failed: Arc<AtomicBool>,
        order: Arc<Mutex<Vec<String>>>,
    }

    impl Launcher for Stubborn {
        async fn start(&self, runner: &Runner, run: &Run) -> anyhow::Result<()> {
            lock(&self.order).push(format!("start {}", runner.attempt));
            self.launches.start(runner, run).await
        }

        async fn stop(&self, runner: &Runner) -> anyhow::Result<()> {
            self.launches.stop(runner).await
        }

        async fn forget(&self, run: &str) -> anyhow::Result<()> {
            if !self.failed.swap(true, Ordering::SeqCst) {
                anyhow::bail!("not now");
            }
            lock(&self.order).push("forget".into());
            self.launches.forget(run).await
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_disk_goes_once_its_run_is_unused_for_long() {
        const TWO_DAYS: i64 = 2 * 86400 * 1000;
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let stubborn = Stubborn::default();
        let launches = stubborn.launches.clone();
        let a = Replica::launching(&database, &openai, stubborn.clone()).await;
        let mut connection = database.connect().await;

        // Neither a run at work, nor one whose runner waits, nor a recent one.
        let (run, first) = finished(&a, &launches, "unused").await;
        let (_, other) = finished(&a, &launches, "waits").await;
        let waiting = wait(a.runner(&other)).await;
        a.client().create_run(&new_run("at work")).await.unwrap();
        launches.next().await;
        earlier(&mut connection, "updated_at", TWO_DAYS).await;
        finished(&a, &launches, "recent").await;
        eventually("the disk is deleted", || async {
            !launches.forgotten().is_empty()
        })
        .await;
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(
            launches.forgotten(),
            std::slice::from_ref(&run.id),
            "once, and no other"
        );
        assert!(!waiting.is_finished());

        // The run goes on, with a new disk that goes in its turn.
        lock(&stubborn.order).clear();
        a.client().send_message(&run.id, "more").await.unwrap();
        let (second, _) = launches.next().await;
        assert_eq!(second.attempt, first.attempt + 1);
        finish(&a.runner(&second), 2).await;
        sqlx::query("UPDATE runs SET updated_at = updated_at - $1 WHERE id = $2::uuid")
            .bind(TWO_DAYS)
            .bind(&run.id)
            .execute(&mut connection)
            .await
            .unwrap();
        eventually("the disk is deleted", || async {
            launches.forgotten().len() == 2
        })
        .await;
        assert_eq!(*lock(&stubborn.order), ["start 2", "forget"]);
        let gone = a.runner(&second).load().await.unwrap_err();
        assert_eq!(gone.code, Code::Replaced);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_deleted_runs_disk_is_deleted_though_it_fails_at_first() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let stubborn = Stubborn::default();
        let launches = stubborn.launches.clone();
        let a = Replica::launching(&database, &openai, stubborn).await;
        let (run, first) = finished(&a, &launches, "go").await;
        let (kept, _) = finished(&a, &launches, "kept").await;
        a.client().delete_run(&run.id).await.unwrap();
        // The launcher reports success before the server commits the deletion.
        eventually("the disk deletion is committed", || async {
            !launches.forgotten().is_empty() && database.launches_due().await == 0
        })
        .await;
        assert_eq!(launches.forgotten(), std::slice::from_ref(&run.id));
        // Stopped each time, which is safe to repeat.
        assert!(launches.stopped().iter().all(|stopped| *stopped == first));

        let mut connection = database.connect().await;
        for (table, left) in [("runs", 1), ("events", 2), ("inputs", 0)] {
            let count = format!("SELECT COUNT(*) FROM {table}");
            let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(count))
                .fetch_one(&mut connection)
                .await
                .unwrap();
            assert_eq!(count, left, "{table}");
        }
        // What other runs saved still cannot be taken away.
        let erased = sqlx::query("DELETE FROM events").execute(&mut connection);
        let why = erased.await.unwrap_err().to_string();
        assert!(why.contains("events are only ever added"), "{why}");
        assert_eq!(a.client().runs().await.unwrap()[0].id, kept.id);
    }
}
