//! A pod's calls to the user's web servers, through a server that may not
//! reach private networks or its own machine, as in the cloud.

#[cfg(test_database)]
mod common;

#[cfg(test_database)]
mod on_postgres {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use api::testing::Launches;
    use api::{NewRun, PushSetup, Setup};
    use runner_core::mcp::Server;

    use crate::common::{Database, OpenAi, Replica, open_with};

    /// A server the user approved that points at a private, loopback,
    /// link-local or metadata address is refused, also when its name resolves
    /// there, and nothing reaches it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_web_server_off_the_public_internet_is_not_reached() {
        let database = Database::new().await;
        let openai = OpenAi::start().await;
        let launches = Launches::default();
        let server = open_with(&database.url, openai.url(), |config| {
            config.private_web = false;
        })
        .await;
        server.launch(launches.clone());
        let replica = Replica::serve(server).await;

        let reached = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let counted = reached.clone();
        let web = axum::Router::new().fallback(move || {
            let counted = counted.clone();
            async move {
                counted.fetch_add(1, Ordering::Relaxed);
                "{}"
            }
        });
        tokio::spawn(async move { axum::serve(listener, web).await });

        let servers = [
            ("named", format!("http://localhost:{port}/mcp")),
            ("loopback", format!("http://127.0.0.1:{port}/mcp")),
            ("six", format!("http://[::1]:{port}/mcp")),
            (
                "metadata",
                "http://169.254.169.254/latest/meta-data".to_owned(),
            ),
            ("link", "http://[fe80::1]/mcp".to_owned()),
            ("private", "http://10.1.2.3/mcp".to_owned()),
        ];
        let setup = Setup {
            servers: servers
                .iter()
                .map(|(name, url)| (name.to_string(), Server::url(url)))
                .collect(),
            ..Setup::default()
        };
        let app = replica.client();
        let values = Default::default();
        app.push_setup(&PushSetup { setup, values }).await.unwrap();
        let new = NewRun::new("https://example.com/r", "main", "go", "gpt-test");
        app.create_run(&new).await.unwrap();
        let (runner, _) = launches.next().await;
        let pod = replica.runner(&runner);
        let token = crate::common::pod_token(&runner);
        for (name, _) in servers {
            let reply = reqwest::Client::new()
                .post(pod.mcp_url(name))
                .bearer_auth(&token)
                .body("{}")
                .send()
                .await
                .unwrap();
            let status = reply.status();
            let said = reply.text().await.unwrap();
            assert_eq!(status, 400, "{name}: {said}");
            assert!(
                said.contains("not on the public internet"),
                "{name}: {said}"
            );
        }
        assert_eq!(reached.load(Ordering::Relaxed), 0);
    }
}

#[cfg(not(test_database))]
#[test]
fn skipped_set_test_database_url_to_run_it_on_postgres() {
    eprintln!("Skipped: set TEST_DATABASE_URL to a Postgres database to run it.");
}
