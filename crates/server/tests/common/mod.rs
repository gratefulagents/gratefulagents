//! What the server's tests share: a database of their own, a stand-in for
//! OpenAI's sign-in service and GitHub, and copies of the server on local ports.

#![allow(dead_code)]

use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use api::testing::Launches;
use api::{Client, Launcher, Runner, RunnerClient, pod};
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use server::{Config, FakeReviews, PgServer, Pods, TokenKey, fake_token};
use sqlx::postgres::PgConnectOptions;
use sqlx::{AssertSqlSafe, ConnectOptions, Connection, PgConnection};
use tokio::net::TcpListener;

pub const INSTALL: &str = "install-token-for-tests-only-0123456789";
pub const NAMESPACE: &str = "runners";
pub const ACCOUNT: &str = "grateful-runner";
/// The key the tests seal tokens with, in base64: 32 bytes of 42.
pub const KEY: &str = "KioqKioqKioqKioqKioqKioqKioqKioqKioqKioqKio=";

pub fn key() -> TokenKey {
    TokenKey::from_base64(KEY).unwrap()
}

/// The token of `runner`'s pod, as the fake reviews take it.
pub fn pod_token(runner: &Runner) -> String {
    fake_token(pod::AUDIENCE, NAMESPACE, ACCOUNT, &pod::name(runner))
}

/// An unsigned JWT that expires at `exp` and names `account`, as OpenAI's
/// access tokens do.
pub fn jwt(exp: i64, account: &str, salt: &str) -> String {
    let claims = json!({
        "exp": exp,
        "https://api.openai.com/auth": {"chatgpt_account_id": account},
        "salt": salt,
    });
    format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(claims.to_string()))
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// A database of its own, made from `TEST_DATABASE_URL` and dropped with
/// this.
pub struct Database {
    pub url: String,
    name: String,
}

impl Database {
    pub async fn new() -> Self {
        let admin = admin_url();
        let name = format!("grateful_test_{}", uuid::Uuid::now_v7().simple());
        let mut connection = PgConnection::connect(&admin).await.unwrap();
        let create = format!("CREATE DATABASE {name}");
        sqlx::query(AssertSqlSafe(create))
            .execute(&mut connection)
            .await
            .unwrap();
        let url = PgConnectOptions::from_str(&admin)
            .unwrap()
            .database(&name)
            .to_url_lossy()
            .to_string();
        Self { url, name }
    }

    pub async fn connect(&self) -> PgConnection {
        PgConnection::connect(&self.url).await.unwrap()
    }

    pub async fn launches_due(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM launches")
            .fetch_one(&mut self.connect().await)
            .await
            .unwrap()
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        let drop = format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name);
        let dropping = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                if let Ok(mut connection) = PgConnection::connect(&admin_url()).await {
                    let _ = sqlx::query(AssertSqlSafe(drop))
                        .execute(&mut connection)
                        .await;
                }
            });
        });
        let _ = dropping.join();
    }
}

fn admin_url() -> String {
    std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL names a Postgres database")
}

/// What the stand-in for OpenAI answers a refresh with.
#[derive(Clone)]
pub enum Answer {
    Tokens { access: String, refresh: String },
    Status(u16, &'static str),
}

/// A stand-in for OpenAI's sign-in service on a local port.
#[derive(Clone)]
pub struct OpenAi(Arc<Seen>);

struct Seen {
    url: String,
    /// The refresh token of each refresh asked for.
    refreshes: Mutex<Vec<String>>,
    revoked: Mutex<Vec<String>>,
    answer: Mutex<Answer>,
}

impl OpenAi {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let seen = Arc::new(Seen {
            url: format!("http://{}", listener.local_addr().unwrap()),
            refreshes: Mutex::default(),
            revoked: Mutex::default(),
            answer: Mutex::new(Answer::Status(500, "{}")),
        });
        let app = Router::new()
            .route("/oauth/token", post(refresh))
            .route("/v1/oauth/token", post(refresh_claude))
            .route("/oauth/revoke", post(revoke))
            .route("/user", get(github_user))
            .with_state(seen.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self(seen)
    }

    pub fn url(&self) -> &str {
        &self.0.url
    }

    pub fn answer(&self, answer: Answer) {
        *lock(&self.0.answer) = answer;
    }

    pub fn refreshes(&self) -> Vec<String> {
        lock(&self.0.refreshes).clone()
    }

    pub fn revoked(&self) -> Vec<String> {
        lock(&self.0.revoked).clone()
    }
}

async fn refresh_claude(
    State(seen): State<Arc<Seen>>,
    body: Bytes,
) -> (StatusCode, [(header::HeaderName, &'static str); 1], String) {
    let json_type = [(header::CONTENT_TYPE, "application/json")];
    let body: Value = serde_json::from_slice(&body).unwrap();
    let token = body["refresh_token"].as_str().unwrap();
    assert_eq!(body, runner_core::claude::refresh_body(token));
    lock(&seen.refreshes).push(token.to_owned());
    match lock(&seen.answer).clone() {
        Answer::Tokens { access, refresh } => {
            let reply = json!({"access_token":access, "expires_in":3600, "refresh_token":refresh});
            (StatusCode::OK, json_type, reply.to_string())
        }
        Answer::Status(status, body) => (
            StatusCode::from_u16(status).unwrap(),
            json_type,
            body.into(),
        ),
    }
}

async fn refresh(
    State(seen): State<Arc<Seen>>,
    body: Bytes,
) -> (StatusCode, [(header::HeaderName, &'static str); 1], String) {
    let json_type = [(header::CONTENT_TYPE, "application/json")];
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    if body["client_id"] != "app_EMoamEEZ73f0CkXaXp7hrann" || body["grant_type"] != "refresh_token"
    {
        let refused = r#"{"error":"invalid_request"}"#.into();
        return (StatusCode::BAD_REQUEST, json_type, refused);
    }
    let token = body["refresh_token"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    lock(&seen.refreshes).push(token);
    // Long enough for every caller to be waiting.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let answer = lock(&seen.answer).clone();
    match answer {
        Answer::Tokens { access, refresh } => {
            let reply = json!({"access_token": access, "refresh_token": refresh, "id_token": null});
            (StatusCode::OK, json_type, reply.to_string())
        }
        Answer::Status(status, body) => (
            StatusCode::from_u16(status).unwrap(),
            json_type,
            body.into(),
        ),
    }
}

async fn revoke(State(seen): State<Arc<Seen>>, body: Bytes) -> StatusCode {
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    let token = body["token"].as_str().unwrap_or_default().to_owned();
    lock(&seen.revoked).push(token);
    StatusCode::OK
}

/// GitHub's word on whose a token is: `octocat`'s, until the end of 2026, for
/// any but one that ends in `refused`.
async fn github_user(headers: HeaderMap) -> (StatusCode, HeaderMap, String) {
    let mut reply = HeaderMap::new();
    let token = headers.get(header::AUTHORIZATION);
    let token = token.and_then(|value| value.to_str().ok()).unwrap_or("");
    if headers.get(header::USER_AGENT).is_none() {
        return (StatusCode::FORBIDDEN, reply, "{}".into());
    }
    if !token.starts_with("Bearer ") || token.ends_with("refused") {
        return (StatusCode::UNAUTHORIZED, reply, "{}".into());
    }
    let expiry = header::HeaderValue::from_static("2026-12-31 09:30:00 UTC");
    reply.insert("github-authentication-token-expiration", expiry);
    let user = json!({"login": "octocat", "id": 583231, "name": null});
    (StatusCode::OK, reply, user.to_string())
}

/// A server on `database`, which takes the fake pods' tokens.
pub async fn open(database: &str, openai: &str) -> PgServer {
    open_with(database, openai, |_| {}).await
}

/// The same, with `change` made to its settings.
pub async fn open_with(database: &str, openai: &str, change: impl FnOnce(&mut Config)) -> PgServer {
    let mut config = Config {
        database_url: database.into(),
        install_token: INSTALL.into(),
        token_key: key(),
        openai: openai.into(),
        github: openai.into(),
        claude_token_url: format!("{}/v1/oauth/token", openai),
        idle: Duration::from_secs(60),
        keep_disks: Duration::from_secs(86400),
        private_web: true,
    };
    change(&mut config);
    let pods = Pods::new(FakeReviews, NAMESPACE, ACCOUNT);
    PgServer::open(config, pods).await.unwrap()
}

/// A copy of the server, serving on a local port until dropped.
pub struct Replica {
    pub server: PgServer,
    pub url: String,
    serving: tokio::task::JoinHandle<()>,
}

impl Replica {
    pub async fn start(database: &Database, openai: &OpenAi) -> Self {
        Self::serve(open(&database.url, openai.url()).await).await
    }

    pub async fn launching(database: &Database, openai: &OpenAi, launcher: impl Launcher) -> Self {
        let server = open(&database.url, openai.url()).await;
        server.launch(launcher);
        Self::serve(server).await
    }

    pub async fn serve(server: PgServer) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let serving = tokio::spawn({
            let server = server.clone();
            async move {
                let _ = server.serve(listener, std::future::pending()).await;
            }
        });
        Self {
            server,
            url,
            serving,
        }
    }

    pub fn client(&self) -> Client {
        let client = Client::new(&self.url, INSTALL).unwrap();
        client.with_patience(Duration::from_secs(5))
    }

    pub fn runner(&self, runner: &Runner) -> RunnerClient {
        let client = RunnerClient::new(&self.url, &runner.run, &pod_token(runner)).unwrap();
        client.with_patience(Duration::from_secs(5))
    }
}

impl Drop for Replica {
    fn drop(&mut self) {
        self.server.close();
        self.serving.abort();
    }
}

/// The contract's subject: a fresh database, and one copy of the server
/// that launches through [`Launches`].
pub struct Subject {
    replica: Replica,
    launches: Launches,
    _openai: OpenAi,
    _database: Database,
}

impl Subject {
    pub async fn new() -> Self {
        let database = Database::new().await;
        let openai = OpenAi::start().await;
        let launches = Launches::default();
        let replica = Replica::launching(&database, &openai, launches.clone()).await;
        Self {
            replica,
            launches,
            _openai: openai,
            _database: database,
        }
    }
}

impl api::contract::Subject for Subject {
    fn url(&self) -> String {
        self.replica.url.clone()
    }

    fn install_token(&self) -> String {
        INSTALL.into()
    }

    fn runner_token(&self, runner: &Runner) -> String {
        pod_token(runner)
    }

    fn launches(&self) -> &Launches {
        &self.launches
    }

    async fn wait_then_disconnect(&self, runner: &Runner) {
        self.replica.server.wait_then_disconnect(runner).await;
    }

    async fn ended(&self, runner: &Runner, why: &str) {
        use api::Ended;
        let told = self.replica.server.ended(runner, why).await;
        told.expect("a run the server knows");
    }

    /// The setup's tables, with what is sealed as its bytes, so a value kept
    /// as text would show.
    async fn stored(&self) -> String {
        let pool = sqlx::PgPool::connect(&self._database.url).await.unwrap();
        let query = "SELECT concat_ws(' ', \
            (SELECT string_agg(encode(sealed_body, 'escape') || ' ' || \
                encode(sealed_values, 'escape'), ' ') FROM setup), \
            (SELECT string_agg(encode(sealed, 'escape'), ' ') FROM setup_changes), \
            (SELECT string_agg(url || ' ' || encode(sealed, 'escape'), ' ') FROM sign_ins), \
            (SELECT string_agg(repo || ' ' || encode(sealed, 'escape'), ' ') FROM environments))";
        let stored: String = sqlx::query_scalar(query).fetch_one(&pool).await.unwrap();
        pool.close().await;
        stored
    }
}

/// Wait up to ten seconds for `check` to hold.
pub async fn eventually<F: Future<Output = bool>>(what: &str, mut check: impl FnMut() -> F) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !check().await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{what}: not within 10 seconds"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A number no other test in this process uses.
pub fn unique() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
