//! The server as a process of its own, killed at awkward moments, and its
//! logs at the most verbose level. The process is this test binary again,
//! running `server_process`, which launches through an operator played by
//! the test.

#[cfg(not(test_database))]
#[test]
fn skipped_set_test_database_url_to_run_these_on_postgres() {
    eprintln!("Skipped: set TEST_DATABASE_URL to a Postgres database to run these.");
}

#[cfg(test_database)]
mod common;

#[cfg(test_database)]
mod postgres {
    use runner_core::Provider::ChatGpt;
    use std::process::Stdio;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use anyhow::ensure;
    use api::{
        Change, Client, Code, Launcher, NewRun, PushGitHub, PushLogin, Run, Runner, RunnerClient,
        Save, Status, Update, routes,
    };
    use axum::Router;
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::routing::post;
    use runner_core::Store;
    use runner_core::event::Event;
    use serde_json::{Value, json};
    use sqlx::Connection;
    use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
    use tokio::net::TcpListener;
    use tokio::sync::{mpsc, watch};
    use tokio::time::timeout;

    use crate::common::*;

    /// The server the other tests start, as a process of its own.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "the server process that the other tests start"]
    async fn server_process() {
        let Ok(database) = std::env::var("GRATEFUL_TEST_DATABASE") else {
            return;
        };
        let var = |name: &str| std::env::var(name).unwrap();
        server::init_logs();
        let server = open(&database, &var("GRATEFUL_TEST_OPENAI")).await;
        server.launch(Remote {
            url: var("GRATEFUL_TEST_OPERATOR"),
            http: reqwest::Client::new(),
        });
        let listener = TcpListener::bind(var("GRATEFUL_TEST_LISTEN"))
            .await
            .unwrap();
        println!("listening on {}", listener.local_addr().unwrap());
        server
            .serve(listener, std::future::pending())
            .await
            .unwrap();
    }

    /// Asks the test's operator to start and stop runners.
    struct Remote {
        url: String,
        http: reqwest::Client,
    }

    impl Remote {
        async fn ask(&self, what: &str, body: Value) -> anyhow::Result<()> {
            let url = format!("{}/{what}", self.url);
            let reply = self.http.post(url).json(&body).send().await?;
            ensure!(reply.status().is_success(), "{}", reply.text().await?);
            Ok(())
        }
    }

    impl Launcher for Remote {
        async fn start(&self, runner: &Runner, run: &Run) -> anyhow::Result<()> {
            self.ask("start", json!({"runner": runner, "run": run}))
                .await
        }

        async fn stop(&self, runner: &Runner) -> anyhow::Result<()> {
            self.ask("stop", json!({"runner": runner})).await
        }

        async fn forget(&self, run: &str) -> anyhow::Result<()> {
            self.ask("forget", json!({"run": run})).await
        }
    }

    /// The operator, played by the test: it records what it is asked, and
    /// can hold starts unanswered.
    #[derive(Clone)]
    struct Operator(Arc<Asked>);

    struct Asked {
        url: String,
        starts: Mutex<Vec<Runner>>,
        hold: watch::Sender<bool>,
    }

    impl Operator {
        async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let asked = Arc::new(Asked {
                url: format!("http://{}", listener.local_addr().unwrap()),
                starts: Mutex::default(),
                hold: watch::Sender::new(false),
            });
            let app = Router::new()
                .route("/start", post(start))
                .route("/stop", post(|| async { StatusCode::OK }))
                .route("/forget", post(|| async { StatusCode::OK }))
                .with_state(asked.clone());
            tokio::spawn(async move { axum::serve(listener, app).await });
            Self(asked)
        }

        fn starts(&self) -> Vec<Runner> {
            lock(&self.0.starts).clone()
        }

        fn hold(&self, hold: bool) {
            self.0.hold.send_replace(hold);
        }
    }

    async fn start(State(asked): State<Arc<Asked>>, body: Bytes) -> StatusCode {
        let body: Value = serde_json::from_slice(&body).unwrap();
        let runner: Runner = serde_json::from_value(body["runner"].clone()).unwrap();
        lock(&asked.starts).push(runner);
        let _ = asked.hold.subscribe().wait_for(|hold| !hold).await;
        StatusCode::OK
    }

    /// A server process, killed when dropped.
    struct Process {
        child: tokio::process::Child,
        addr: String,
        output: Arc<Mutex<String>>,
        reading: Vec<tokio::task::JoinHandle<()>>,
    }

    impl Process {
        async fn start(
            database: &Database,
            openai: &OpenAi,
            operator: &Operator,
            listen: &str,
            log: &str,
        ) -> Self {
            let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args(["postgres::server_process", "--exact", "--ignored"])
                .args(["--nocapture", "--test-threads=1"])
                .env("GRATEFUL_TEST_DATABASE", &database.url)
                .env("GRATEFUL_TEST_OPENAI", openai.url())
                .env("GRATEFUL_TEST_OPERATOR", &operator.0.url)
                .env("GRATEFUL_TEST_LISTEN", listen)
                .env("RUST_LOG", log)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let output = Arc::new(Mutex::new(String::new()));
            let (lines, mut addrs) = mpsc::unbounded_channel();
            let reading = vec![
                tokio::spawn(read(
                    child.stdout.take().unwrap(),
                    output.clone(),
                    Some(lines),
                )),
                tokio::spawn(read(child.stderr.take().unwrap(), output.clone(), None)),
            ];
            let addr = timeout(Duration::from_secs(30), addrs.recv()).await;
            let addr = addr.expect("the server started").expect("the server is up");
            Self {
                child,
                addr,
                output,
                reading,
            }
        }

        fn url(&self) -> String {
            format!("http://{}", self.addr)
        }

        /// Kill it, as a crash or the kernel would. Returns its address
        /// and all it wrote.
        async fn kill(mut self) -> (String, String) {
            self.child.start_kill().unwrap();
            self.child.wait().await.unwrap();
            for reading in std::mem::take(&mut self.reading) {
                let _ = timeout(Duration::from_secs(5), reading).await;
            }
            let output = lock(&self.output).clone();
            (self.addr.clone(), output)
        }
    }

    /// Keep all `from` writes, and pass on the address it says it listens
    /// on.
    async fn read(
        from: impl AsyncRead + Unpin,
        output: Arc<Mutex<String>>,
        addrs: Option<mpsc::UnboundedSender<String>>,
    ) {
        let mut lines = BufReader::new(from).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            // After what the test harness says of the test, on the same line.
            if let (Some(addrs), Some((_, addr))) = (&addrs, line.split_once("listening on ")) {
                let _ = addrs.send(addr.to_owned());
            }
            let mut output = lock(&output);
            output.push_str(&line);
            output.push('\n');
        }
    }

    fn new_run(prompt: &str) -> NewRun {
        let repo = "https://example.com/team/repo.git";
        NewRun::new(repo, "main", prompt, "gpt-test")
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

    fn runner_client(url: &str, runner: &Runner) -> RunnerClient {
        RunnerClient::new(url, &runner.run, &pod_token(runner)).unwrap()
    }

    async fn events(database: &Database, run: &str) -> Vec<(i64, Event)> {
        let mut connection = database.connect().await;
        let rows: Vec<(i64, String)> =
            sqlx::query_as("SELECT seq, body FROM events WHERE run_id = $1::uuid ORDER BY seq")
                .bind(run)
                .fetch_all(&mut connection)
                .await
                .unwrap();
        let events = rows.into_iter();
        events
            .map(|(seq, body)| (seq, serde_json::from_str(&body).unwrap()))
            .collect()
    }

    async fn due(database: &Database) -> i64 {
        let mut connection = database.connect().await;
        sqlx::query_scalar("SELECT count(*) FROM launches")
            .fetch_one(&mut connection)
            .await
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_launch_cut_short_by_a_crash_still_happens() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let operator = Operator::start().await;
        let server = Process::start(&database, &openai, &operator, "127.0.0.1:0", "info").await;
        let app = Client::new(&server.url(), INSTALL).unwrap();

        // Saved, and not launched at all: another holds the run's launches.
        let held = new_run("held");
        let mut holder = database.connect().await;
        sqlx::query("SELECT pg_advisory_lock(hashtextextended($1::text, 0))")
            .bind(&held.id)
            .execute(&mut holder)
            .await
            .unwrap();
        app.create_run(&held).await.unwrap();
        // Saved, and the launcher asked, with no answer yet.
        operator.hold(true);
        let asked = app.create_run(&new_run("asked")).await.unwrap();
        eventually("the launcher is asked", || async {
            operator
                .starts()
                .iter()
                .any(|runner| runner.run == asked.id)
        })
        .await;
        assert_eq!(due(&database).await, 2);

        let (addr, _) = server.kill().await;
        holder.close().await.unwrap();
        operator.hold(false);
        let server = Process::start(&database, &openai, &operator, &addr, "info").await;
        eventually("both are launched", || async { due(&database).await == 0 }).await;
        let first = |run: &str| Runner {
            run: run.into(),
            attempt: 1,
        };
        let starts = operator.starts();
        assert!(starts.contains(&first(&held.id)), "{starts:?}");
        assert_eq!(
            starts
                .iter()
                .filter(|runner| runner.run == asked.id)
                .count(),
            2
        );
        assert!(starts.iter().all(|runner| runner.attempt == 1));
        // A restart interrupts nothing.
        let app = Client::new(&server.url(), INSTALL).unwrap();
        for run in [&held.id, &asked.id] {
            assert_eq!(app.run(run).await.unwrap().status, Status::Running);
        }
        server.kill().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_save_cut_short_by_a_crash_is_saved_once() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let operator = Operator::start().await;
        let server = Process::start(&database, &openai, &operator, "127.0.0.1:0", "info").await;
        let app = Client::new(&server.url(), INSTALL).unwrap();
        let run = app.create_run(&new_run("go")).await.unwrap();
        let runner = Runner {
            run: run.id.clone(),
            attempt: 1,
        };
        let one = runner_client(&server.url(), &runner);
        let take = Save {
            after: 0,
            change: Change::TAKE_INPUTS,
        };
        one.save(&take).await.unwrap();

        // The run's row is held, so the next save waits inside the server.
        let mut holder = database.connect().await;
        let mut held = holder.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM runs WHERE id = $1::uuid FOR UPDATE")
            .bind(&run.id)
            .execute(&mut *held)
            .await
            .unwrap();
        let saving = tokio::spawn({
            let one = one.clone();
            async move {
                let append = Change::Append {
                    events: vec![reply("once")],
                    images: Vec::new(),
                };
                one.save(&Save {
                    after: 1,
                    change: append,
                })
                .await
            }
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!saving.is_finished());
        let (addr, _) = server.kill().await;
        held.rollback().await.unwrap();

        let server = Process::start(&database, &openai, &operator, &addr, "info").await;
        let saved = saving.await.unwrap().unwrap();
        assert_eq!((saved.last, saved.inputs), (2, vec![]));
        let user = Event::user("go");
        assert_eq!(
            events(&database, &run.id).await,
            [(1, user), (2, reply("once"))]
        );
        server.kill().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn crashes_lose_nothing_and_save_nothing_twice() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let operator = Operator::start().await;
        let mut server = Process::start(&database, &openai, &operator, "127.0.0.1:0", "info").await;
        let url = server.url();
        let app = Client::new(&url, INSTALL).unwrap();
        let run = app.create_run(&new_run("go")).await.unwrap();
        let runner = Runner {
            run: run.id.clone(),
            attempt: 1,
        };
        let mut watch = app.watch_run(&run.id, 0).await.unwrap();
        // The agent's own store: it saves each change until it is answered.
        let one = runner_client(&url, &runner);
        let writing = tokio::spawn(async move {
            Store::take_inputs(&one).await.unwrap();
            for i in 0..60 {
                Store::append(&one, &[reply(&i.to_string())], &[])
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        });
        for wait in [150, 400, 250, 300, 50, 200] {
            tokio::time::sleep(Duration::from_millis(wait)).await;
            assert!(!writing.is_finished(), "the runner is still saving");
            let (addr, _) = server.kill().await;
            server = Process::start(&database, &openai, &operator, &addr, "info").await;
        }
        timeout(Duration::from_secs(60), writing)
            .await
            .expect("the runner saves everything")
            .unwrap();

        let user = Event::user("go");
        let mut all = vec![(1, user)];
        all.extend((0..60).map(|i| (i + 2, reply(&i.to_string()))));
        assert_eq!(events(&database, &run.id).await, all);
        // The watch, open throughout, saw each once, in order.
        let mut seen = Vec::new();
        while seen.len() < all.len() {
            let next = timeout(Duration::from_secs(20), watch.recv()).await;
            if let Update::Saved { seq, event, .. } = next.unwrap().unwrap() {
                seen.push((seq, event));
            }
        }
        assert_eq!(seen, all);
        assert_eq!(app.run(&run.id).await.unwrap().status, Status::Running);
        server.kill().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_token_is_logged_or_kept_in_the_clear() {
        let (database, openai) = (Database::new().await, OpenAi::start().await);
        let operator = Operator::start().await;
        let server = Process::start(&database, &openai, &operator, "127.0.0.1:0", "trace").await;
        let url = server.url();
        let app = Client::new(&url, INSTALL).unwrap();
        let stale = jwt(now() - 10, "acct_1", "secret-access-1");
        let fresh = jwt(now() + 3600, "acct_1", "secret-access-2");
        let secrets = [
            stale.as_str(),
            fresh.as_str(),
            "secret-refresh-1",
            "secret-refresh-2",
            "secret-refresh-3",
            "secret_github_1",
            "secret_github_refused",
            INSTALL,
        ];
        let login = |access: &str, refresh: &str| PushLogin {
            access_token: access.into(),
            refresh_token: refresh.into(),
            id_token: Some(jwt(now() + 3600, "acct_1", "id")),
            expires_at: now() - 10,
            account_id: None,
        };
        openai.answer(Answer::Tokens {
            access: fresh.clone(),
            refresh: "secret-refresh-2".into(),
        });
        app.push_login(ChatGpt, &login(&stale, "secret-refresh-1"))
            .await
            .unwrap();
        assert_eq!(app.access_token(ChatGpt).await.unwrap().access_token, fresh);
        let github = |token: &str| PushGitHub {
            token: token.into(),
        };
        app.push_github(&github("secret_github_1")).await.unwrap();
        let refused = app.push_github(&github("secret_github_refused")).await;
        assert!(!refused.unwrap_err().message.contains("secret"));
        let run = app.create_run(&new_run("go")).await.unwrap();
        let runner = Runner {
            run: run.id.clone(),
            attempt: 1,
        };
        let pod = pod_token(&runner);
        let one = runner_client(&url, &runner);
        assert_eq!(one.token().await.unwrap().access_token, fresh);
        // A sign-in in the wrong form, and one for a pod to push.
        let http = reqwest::Client::new();
        let wrong =
            json!({"access_token": stale, "refresh_token": "secret-refresh-1", "expires_at": "x"});
        for (token, body) in [
            (INSTALL, wrong),
            (pod.as_str(), json!(login(&stale, "secret-refresh-1"))),
        ] {
            let put = http
                .put(format!("{url}{}", routes::LOGIN))
                .bearer_auth(token)
                .json(&body);
            let reply = put.send().await.unwrap().text().await.unwrap();
            assert!(
                secrets.iter().all(|secret| !reply.contains(secret)),
                "{reply}"
            );
        }
        // OpenAI refuses the next refresh, repeating the token as it does.
        let mut connection = database.connect().await;
        sqlx::query("UPDATE provider_logins SET expires_at = 0")
            .execute(&mut connection)
            .await
            .unwrap();
        openai.answer(Answer::Status(
            400,
            r#"{"error":"invalid_grant","error_description":"secret-refresh-2 was used"}"#,
        ));
        let refused = app.access_token(ChatGpt).await.unwrap_err();
        assert_eq!(refused.code, Code::SignedOut);
        assert!(!refused.message.contains("secret"), "{}", refused.message);
        app.push_login(ChatGpt, &login(&stale, "secret-refresh-3"))
            .await
            .unwrap();
        // The database holds none in the clear.
        for table in [
            "provider_logins",
            "github",
            "runs",
            "events",
            "inputs",
            "launches",
            "replies",
        ] {
            let all = format!("SELECT t::text FROM {table} t");
            let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(all))
                .fetch_all(&mut connection)
                .await
                .unwrap();
            for row in rows {
                assert!(
                    secrets.iter().all(|secret| !row.contains(secret)),
                    "{table}: {row}"
                );
            }
        }
        app.delete_login(ChatGpt).await.unwrap();
        assert_eq!(openai.revoked(), ["secret-refresh-3"]);

        let (_, output) = server.kill().await;
        assert!(
            output.contains("TRACE"),
            "the server logged at the trace level"
        );
        assert!(output.contains("refreshed the ChatGPT sign-in"));
        for secret in secrets.iter().chain([&pod.as_str()]) {
            assert!(!output.contains(secret), "the log holds {secret}");
        }
    }
}
