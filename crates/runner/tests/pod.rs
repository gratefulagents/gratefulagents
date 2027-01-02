//! `runner pod` as a pod runs it: the real binary in its own processes,
//! against the in-memory server, a stand-in model and a Git server on this
//! machine, which only a debug build may use.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use api::testing::TestServer;
use api::{
    Client, NewRun, PushEnvironment, PushLogin, PushSetup, Run, Runner, Setup, SkillFiles, Status,
    Update,
};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::Pid;
use runner_core::Provider::{ChatGpt, Claude, Copilot};
use runner_core::claude;
use runner_core::event::{Event, Outcome, ToolStatus};
use runner_core::github::GitHub;
use runner_core::model::ModelChoice;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::time::Instant;

/// An unsigned token for `acct_1` that expires in 2100.
const TOKEN: &str = "e30.eyJleHAiOjQxMDI0NDQ4MDAsImh0dHBzOi8vYXBpLm9wZW5haS5jb20vYXV0aCI6eyJjaGF0Z3B0X2FjY291bnRfaWQiOiJhY2N0XzEifX0.sig";

/// The GitHub token that reaches the repository `private`.
const GITHUB: &str = "github_pat_0123456789";

const WAIT: Duration = Duration::from_secs(60);

fn reply(output: &[Value]) -> String {
    let mut events = Vec::new();
    for (index, item) in output.iter().enumerate() {
        events.push(
            json!({"type": "response.output_item.added", "output_index": index, "item": item}),
        );
        if item["type"] == "message" {
            events.push(
                json!({"type": "response.output_text.delta", "output_index": index,
                "content_index": 0, "item_id": item["id"], "delta": item["content"][0]["text"]}),
            );
        }
        events.push(
            json!({"type": "response.output_item.done", "output_index": index, "item": item}),
        );
    }
    events.push(json!({"type": "response.completed", "response": {
        "id": "resp_1", "object": "response", "created_at": 0, "status": "completed",
        "model": "gpt-test", "output": output,
        "usage": {"input_tokens": 3, "output_tokens": 1, "total_tokens": 4},
    }}));
    events.iter().map(|e| format!("data: {e}\n\n")).collect()
}

fn says(text: &str) -> Value {
    json!({"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
           "content": [{"type": "output_text", "text": text, "annotations": []}]})
}

fn call(id: &str, name: &str, arguments: Value) -> Value {
    json!({"type": "function_call", "id": format!("fc_{id}"), "call_id": id, "name": name,
           "arguments": arguments.to_string(), "status": "completed"})
}

/// One of the user's MCP servers on the web, with one tool, `lookup`, that
/// says whether its call came with `key`, and never what it came with.
async fn notes_server(key: &'static str) -> String {
    let app = Router::new().fallback(move |request: Request| async move {
        let signed = request
            .headers()
            .get("x-api-key")
            .is_some_and(|value| value == key);
        let (parts, body) = request.into_parts();
        if parts.method != axum::http::Method::POST {
            return StatusCode::METHOD_NOT_ALLOWED.into_response();
        }
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        let message: Value = serde_json::from_slice(&body).unwrap();
        let Some(id) = message.get("id").cloned() else {
            return StatusCode::ACCEPTED.into_response();
        };
        let result = match message["method"].as_str() {
            Some("initialize") => json!({
                "protocolVersion": message["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "notes", "version": "1"},
            }),
            Some("tools/list") => json!({"tools": [{
                "name": "lookup",
                "description": "Look a note up.",
                "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}},
            }]}),
            Some("tools/call") => {
                let text = if signed {
                    "found it, signed in"
                } else {
                    "refused: no key"
                };
                json!({"content": [{"type": "text", "text": text}]})
            }
            _ => json!({}),
        };
        let reply = json!({"jsonrpc": "2.0", "id": id, "result": result});
        let headers = [
            ("content-type", "application/json"),
            ("mcp-session-id", "s1"),
        ];
        (headers, reply.to_string()).into_response()
    });
    serve(app).await
}

/// The reviewer's answer that allows what it was shown.
fn allow(reason: &str) -> Value {
    says(&json!({"decision": "allow", "reason": reason}).to_string())
}

// The scripts expect a single result, not a later CommandEnded event.
// Tests of background commands choose a shorter wait themselves.
fn shell(id: &str, command: &str) -> Value {
    let args = json!({"command": command, "yield_time_ms": WAIT.as_millis()});
    call(id, "shell", args)
}

/// A model on a local port that gives its replies in turn.
#[derive(Clone, Default)]
struct Model {
    replies: Arc<Mutex<VecDeque<String>>>,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Model {
    async fn serve(&self) -> String {
        let model = self.clone();
        let app = Router::new().fallback(move |uri: Uri, body: Bytes| {
            let model = model.clone();
            async move {
                if uri.path().ends_with("/models") {
                    let list = json!({"models": [
                        {"slug": "gpt-test", "display_name": "Test", "visibility": "list"},
                        {"slug": "swift", "display_name": "Swift", "visibility": "list",
                         "supported_reasoning_levels": [{"effort": "quick"}, {"effort": "deep"}]}
                    ]});
                    return Response::new(Body::from(list.to_string()));
                }
                model
                    .requests
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&body).into());
                let Some(reply) = model.replies.lock().unwrap().pop_front() else {
                    return Response::builder()
                        .status(StatusCode::BAD_REQUEST)
                        .body(Body::from("no more replies"))
                        .unwrap();
                };
                let mut response = Response::new(Body::from(reply));
                let kind = HeaderValue::from_static("text/event-stream");
                response.headers_mut().insert(header::CONTENT_TYPE, kind);
                response
            }
        });
        serve(app).await
    }

    fn script(&self, replies: impl IntoIterator<Item = String>) {
        self.replies.lock().unwrap().extend(replies);
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    url
}

/// Git's own server behind HTTP, for the repositories in `root`. A request
/// for one whose name starts with `slow` waits a minute first, one for
/// `moved` is sent elsewhere, and `private` is for [`GITHUB`] alone, as GitHub
/// has it: it asks who you are, and then knows no such repository. Under
/// `/api/` it stands in for GitHub's API, as GitHub Enterprise has it there,
/// and keeps each request in `api`: its method, path, and how it signed in.
async fn git_server(root: PathBuf, asked: Arc<AtomicBool>, api: Api) -> String {
    let app = Router::new().fallback(move |request: Request| {
        let (root, asked, api) = (root.clone(), asked.clone(), api.clone());
        async move {
            asked.store(true, Ordering::Relaxed);
            let (parts, body) = request.into_parts();
            if parts.uri.path().starts_with("/api/") {
                let signed = parts.headers.get(header::AUTHORIZATION);
                let signed = signed.map_or("", |signed| signed.to_str().unwrap());
                let asked = format!("{} {} {signed}", parts.method, parts.uri.path());
                api.lock().unwrap().push(asked);
                let mut response = Response::new(Body::from(r#"{"id": 7}"#));
                let kind = HeaderValue::from_static("application/json");
                response.headers_mut().insert(header::CONTENT_TYPE, kind);
                return response;
            }
            if parts.uri.path().starts_with("/slow") {
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
            if parts.uri.path().starts_with("/moved") {
                let to = parts.uri.to_string().replace("/moved", "/demo");
                let response = Response::builder().status(StatusCode::MOVED_PERMANENTLY);
                return response
                    .header(header::LOCATION, to)
                    .body(Body::empty())
                    .unwrap();
            }
            if parts.uri.path().starts_with("/private") {
                let basic = |token| {
                    let pair = STANDARD.encode(format!("x-access-token:{token}"));
                    format!("Basic {pair}")
                };
                let said = parts.headers.get(header::AUTHORIZATION);
                let said = said.map(|value| value.to_str().unwrap().to_owned());
                let refused = match said {
                    None => Some(StatusCode::UNAUTHORIZED),
                    Some(said) if said == basic("expired") => Some(StatusCode::UNAUTHORIZED),
                    Some(said) if said != basic(GITHUB) => Some(StatusCode::NOT_FOUND),
                    Some(_) => None,
                };
                if let Some(status) = refused {
                    return Response::builder()
                        .status(status)
                        .header(header::WWW_AUTHENTICATE, "Basic realm=\"GitHub\"")
                        .body(Body::empty())
                        .unwrap();
                }
            }
            let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            let header = |name: header::HeaderName| {
                let value = parts.headers.get(name);
                value
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("")
                    .to_owned()
            };
            let mut cgi = Command::new("git");
            cgi.arg("http-backend")
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("GIT_PROJECT_ROOT", &root)
                .env("GIT_HTTP_EXPORT_ALL", "1")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("PATH_INFO", parts.uri.path())
                .env("QUERY_STRING", parts.uri.query().unwrap_or(""))
                .env("REQUEST_METHOD", parts.method.as_str())
                .env("CONTENT_TYPE", header(header::CONTENT_TYPE))
                .env("CONTENT_LENGTH", body.len().to_string())
                .env("HTTP_CONTENT_ENCODING", header(header::CONTENT_ENCODING))
                .env("GIT_PROTOCOL", header("git-protocol".try_into().unwrap()))
                .env("REMOTE_ADDR", "127.0.0.1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let mut cgi = cgi.spawn().unwrap();
            let mut stdin = cgi.stdin.take().unwrap();
            stdin.write_all(&body).await.unwrap();
            drop(stdin);
            let output = cgi.wait_with_output().await.unwrap().stdout;
            let split = output
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .map(|at| (at, 4))
                .or_else(|| {
                    output
                        .windows(2)
                        .position(|w| w == b"\n\n")
                        .map(|at| (at, 2))
                })
                .unwrap();
            let head = String::from_utf8_lossy(&output[..split.0]).into_owned();
            let mut response = Response::builder();
            for line in head.lines() {
                let (name, value) = line.split_once(':').unwrap();
                let value = value.trim();
                if name.eq_ignore_ascii_case("status") {
                    let code: u16 = value[..3].parse().unwrap();
                    response = response.status(code);
                } else {
                    response = response.header(name, value);
                }
            }
            response
                .body(Body::from(output[split.0 + split.1..].to_vec()))
                .unwrap()
        }
    });
    serve(app).await
}

/// Run git in `dir`, away from the user's own settings.
fn git(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// What the stand-in for GitHub's API was asked.
type Api = Arc<Mutex<Vec<String>>>;

/// The server, the model and the repositories one test works with.
struct World {
    server: TestServer,
    model: Model,
    model_url: String,
    git: String,
    git_asked: Arc<AtomicBool>,
    api: Api,
    scratch: TempDir,
}

impl World {
    /// One whose runners go as soon as their turn is over.
    async fn new() -> Self {
        Self::with_idle(Duration::ZERO).await
    }

    /// One whose runners wait for `idle` for what the user does next.
    async fn with_idle(idle: Duration) -> Self {
        let server = TestServer::start_with_idle(idle).await;
        let login = PushLogin {
            access_token: TOKEN.into(),
            refresh_token: "refresh".into(),
            id_token: None,
            expires_at: 4_102_444_800,
            account_id: Some("acct_1".into()),
        };
        server.client().push_login(ChatGpt, &login).await.unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let repos = scratch.path().join("repos");
        std::fs::create_dir_all(&repos).unwrap();
        let git_asked = Arc::new(AtomicBool::new(false));
        let api = Api::default();
        let git = git_server(repos, git_asked.clone(), api.clone()).await;
        let model = Model::default();
        let model_url = model.serve().await;
        let world = Self {
            server,
            model,
            model_url,
            git,
            git_asked,
            api,
            scratch,
        };
        world.repo("demo");
        world.repo("slow");
        world.repo("private");
        world
    }

    /// A repository with `hello.txt` saying hi, on branch `main`.
    fn repo(&self, name: &str) {
        let source = self.scratch.path().join(format!("source-{name}"));
        std::fs::create_dir_all(&source).unwrap();
        git(&source, &["init", "--quiet", "-b", "main"]);
        std::fs::write(source.join("hello.txt"), "hi\n").unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "--quiet", "-m", "first"]);
        std::fs::write(source.join("later.txt"), "later\n").unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "--quiet", "-m", "second"]);
        let bare = self
            .scratch
            .path()
            .join("repos")
            .join(format!("{name}.git"));
        let bare = bare.to_str().unwrap();
        git(&source, &["clone", "--quiet", "--bare", ".", bare]);
        let bare = Path::new(bare);
        git(bare, &["config", "uploadpack.allowFilter", "true"]);
        git(bare, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
        let push = (name == "private").to_string();
        git(bare, &["config", "http.receivepack", &push]);
    }

    /// Give the server a token for GitHub, which the Git server stands in for.
    fn lend_github(&self, token: &str) {
        self.server.lend_github(GitHub {
            token: token.into(),
            login: "octocat".into(),
            id: 583231,
            site: self.git.clone(),
        });
    }

    fn path(&self, name: &str) -> PathBuf {
        self.scratch.path().join(name)
    }

    async fn start(&self, repo: &str, prompt: &str) -> (Run, Runner) {
        self.start_on(repo, "main", prompt).await
    }

    async fn start_on(&self, repo: &str, branch: &str, prompt: &str) -> (Run, Runner) {
        let repo = format!("https://repos.test/{repo}.git");
        self.create(NewRun::new(&repo, branch, prompt, "gpt-test"))
            .await
    }

    async fn create(&self, new: NewRun) -> (Run, Runner) {
        let run = self.server.client().create_run(&new).await.unwrap();
        let (runner, _) = self.server.launches().next().await;
        (run, runner)
    }

    /// Start the pod of `runner`, with `work` as its work folder.
    fn pod(&self, runner: &Runner, work: &str) -> Pod {
        let secrets = self.path(&format!("secrets-{}", runner.attempt));
        std::fs::create_dir_all(&secrets).unwrap();
        let token = secrets.join("token");
        std::fs::write(&token, self.server.runner_token(runner)).unwrap();
        let log = std::fs::File::create(self.path(&format!("{work}.log"))).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_runner"))
            .arg("pod")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", self.path("home"))
            .env("GRATEFUL_HOME", self.path("gratefulagents-home"))
            .env("SHELL", "/bin/bash")
            .env(api::pod::SERVER, self.server.url())
            .env(api::pod::RUN, &runner.run)
            .env(api::pod::TOKEN_FILE, &token)
            .env(api::pod::WORK, self.path(work))
            .env("GRATEFUL_TEST_MODEL", &self.model_url)
            .env("GRATEFUL_TEST_GIT", &self.git)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .process_group(0)
            .spawn()
            .unwrap();
        Pod {
            id: child.id().unwrap() as i32,
            child,
        }
    }

    /// The run's saved events once it has finished.
    async fn finished(&self, run: &Run) -> Vec<Event> {
        let client = self.server.client();
        saved(&until(&client, run, finished).await)
    }

    async fn events(&self, run: &Run) -> Vec<Event> {
        let client = self.server.client();
        let mut updates = client.watch_run(&run.id, 0).await.unwrap();
        let mut events = Vec::new();
        while let Ok(Some(update)) =
            tokio::time::timeout(Duration::from_millis(300), updates.recv()).await
        {
            if let Update::Saved { event, .. } = update {
                events.push(event);
            }
        }
        events
    }

    async fn status(&self, run: &Run) -> Status {
        self.server.client().run(&run.id).await.unwrap().status
    }
}

/// The runner's processes, all killed when this is dropped.
struct Pod {
    id: i32,
    child: tokio::process::Child,
}

impl Pod {
    async fn exit(&mut self, within: Duration) -> i32 {
        let waited = tokio::time::timeout(within, self.child.wait()).await;
        let status = waited.expect("the pod did not exit in time").unwrap();
        status.code().unwrap_or(-1)
    }

    fn signal(&self, signal: Signal) {
        kill(Pid::from_raw(self.id), signal).unwrap();
    }

    fn kill_all(&self) {
        let _ = killpg(Pid::from_raw(self.id), Signal::SIGKILL);
    }
}

impl Drop for Pod {
    fn drop(&mut self) {
        self.kill_all();
    }
}

/// Every update from the start until `done` accepts one, that one included.
async fn until(client: &Client, run: &Run, done: impl Fn(&Update) -> bool) -> Vec<Update> {
    let mut updates = client.watch_run(&run.id, 0).await.unwrap();
    let mut seen = Vec::new();
    let wait = async {
        while let Some(update) = updates.recv().await {
            let last = done(&update);
            seen.push(update);
            if last {
                return;
            }
        }
    };
    if tokio::time::timeout(WAIT, wait).await.is_err() {
        panic!("timed out: {seen:#?}");
    }
    seen
}

fn finished(update: &Update) -> bool {
    matches!(
        update,
        Update::Saved {
            event: Event::Finished { .. },
            ..
        }
    )
}

fn saved(updates: &[Update]) -> Vec<Event> {
    let mut events = Vec::new();
    for update in updates {
        if let Update::Saved { seq, event, .. } = update {
            assert_eq!(*seq, events.len() as i64 + 1, "{updates:#?}");
            events.push(event.clone());
        }
    }
    events
}

/// The lines of `path` once it has at least `count`.
async fn lines(path: &Path, count: usize) -> Vec<String> {
    let started = Instant::now();
    loop {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let lines: Vec<String> = text.lines().map(String::from).collect();
        if lines.len() >= count {
            return lines;
        }
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "{} has {lines:?}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Whether every process in `pids` is gone within `time`.
async fn gone(pids: &[String], time: Duration) -> bool {
    let started = Instant::now();
    loop {
        let alive = pids.iter().any(|pid| {
            let pid = Pid::from_raw(pid.trim().parse().unwrap());
            kill(pid, None).is_ok()
        });
        if !alive {
            return true;
        }
        if started.elapsed() > time {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Kill the process groups that the shells in `pids` lead.
fn kill_groups(pids: &[String]) {
    for pid in pids {
        let _ = killpg(Pid::from_raw(pid.trim().parse().unwrap()), Signal::SIGKILL);
    }
}

fn output_of(event: &Event) -> (&ToolStatus, &str) {
    match event {
        Event::ToolResult { status, output, .. } => (status, output),
        other => panic!("not a result: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_claude_pod_uses_its_own_subscription_and_messages_endpoint() {
    let mut world = World::new().await;
    let client = world.server.client();
    let login = PushLogin {
        access_token: "claude-access".into(),
        refresh_token: "private-refresh".into(),
        id_token: None,
        expires_at: 4_102_444_800,
        account_id: Some("claude-account".into()),
    };
    client.push_login(Claude, &login).await.unwrap();
    world.server.set_models(
        ChatGpt,
        vec![ModelChoice {
            id: "gpt-test".into(),
            ..Default::default()
        }],
    );
    let mut new = NewRun::new(
        "https://repos.test/demo.git",
        "main",
        "Hello",
        claude::DEFAULT_MODEL,
    );
    new.effort = Some("medium".into());
    let run = client.create_run(&new).await.unwrap();
    let (runner, _) = world.server.launches().next().await;
    let session = run.id.clone();
    let models = axum::routing::get(|request: Request| async move {
        assert_eq!(request.headers()["authorization"], "Bearer claude-access");
        assert!(!request.headers().contains_key("chatgpt-account-id"));
        json!({"data": [
            {"id": claude::DEFAULT_MODEL},
            {"id": "claude-test", "display_name": "Test"},
        ]})
        .to_string()
    });
    let messages = axum::routing::post(move |request: Request| async move {
        assert_eq!(request.uri().query(), Some("beta=true"));
        let headers = request.headers();
        assert_eq!(headers["authorization"], "Bearer claude-access");
        assert_eq!(headers["x-claude-code-session-id"], session);
        assert!(!headers.contains_key("chatgpt-account-id"));
        let bytes = axum::body::to_bytes(request.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["model"], claude::DEFAULT_MODEL);
        assert_eq!(body["output_config"]["effort"], "medium");
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["messages"][0]["role"], "user");
        assert!(!body.to_string().contains("private-refresh"));
        // The pod asked Claude for its own list and the server for ChatGPT's.
        let tools = body["tools"].to_string();
        assert!(tools.contains("claude-test") && tools.contains("gpt-test"));
        let (start, delta, stop) = if body["messages"][1].is_null() {
            (
                json!({"type":"tool_use","id":"toolu_1","name":"setup","input":{}}),
                json!({"type":"input_json_delta","partial_json":"{}"}),
                "tool_use",
            )
        } else {
            (
                json!({"type":"text","text":""}),
                json!({"type":"text_delta","text":"Hello!"}),
                "end_turn",
            )
        };
        let events = [
            json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant",
                "model":claude::DEFAULT_MODEL,"content":[],"stop_reason":null,"stop_sequence":null,
                "usage":{"input_tokens":3,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":start}),
            json!({"type":"content_block_delta","index":0,"delta":delta}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null},"usage":{"output_tokens":1}}),
            json!({"type":"message_stop"}),
        ];
        let reply: String = events
            .iter()
            .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
            .collect();
        ([(header::CONTENT_TYPE, "text/event-stream")], reply)
    });
    let app = Router::new()
        .route("/v1/models", models)
        .route("/v1/messages", messages);
    world.model_url = serve(app).await;
    let mut pod = world.pod(&runner, "work");
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);
    let events = world.finished(&run).await;
    let [
        Event::User { .. },
        Event::Assistant { .. },
        Event::ToolResult {
            status: ToolStatus::Ok,
            output,
            ..
        },
        Event::Assistant { text, .. },
        Event::Finished {
            outcome: Outcome::Done,
        },
    ] = &events[..]
    else {
        panic!("{events:#?}");
    };
    let shown = format!("This run uses Claude Code ({})", claude::DEFAULT_MODEL);
    assert!(output.contains(&shown), "{output}");
    assert_eq!(text, "Hello!");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pod_clones_the_repository_and_works_in_it() {
    let world = World::new().await;
    let command = "cat hello.txt; echo bye > hello.txt; env; git config remote.origin.promisor; \
                   ls -A .git/hooks 2>/dev/null | wc -l";
    world.model.script([
        reply(&[says("Looking."), shell("c1", command)]),
        reply(&[says("Done.")]),
    ]);
    let (run, runner) = world.start("demo", "Say bye").await;
    let mut pod = world.pod(&runner, "work");
    assert_eq!(pod.exit(WAIT).await, 0);

    let events = world.finished(&run).await;
    let [
        Event::User { .. },
        Event::Assistant { .. },
        result,
        Event::Assistant { text, .. },
        Event::Finished {
            outcome: Outcome::Done,
        },
    ] = &events[..]
    else {
        panic!("{events:#?}");
    };
    assert_eq!(text, "Done.");
    let (status, output) = output_of(result);
    assert_eq!(*status, ToolStatus::Ok, "{output}");
    assert!(output.starts_with("hi\n"), "{output}");
    assert!(
        !output.contains("GRATEFUL_"),
        "our variables reached a command: {output}"
    );
    let home = world.path("work").canonicalize().unwrap().join("home");
    assert!(
        output.contains(&format!("HOME={}", home.display())),
        "{output}"
    );
    // A partial clone, with no hooks.
    assert!(output.contains("\ntrue\n"), "{output}");
    assert!(output.trim_end().ends_with("0\n[exit status: 0]") || output.contains("\n0\n"));
    let file = std::fs::read_to_string(world.path("work/repo/hello.txt")).unwrap();
    assert_eq!(file, "bye\n");
    assert_eq!(world.model.requests().len(), 2);
    assert_eq!(world.status(&run).await, Status::Done);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_without_a_repository_starts_empty_and_keeps_its_files() {
    let world = World::new().await;
    let prompt = format!(
        "Save a note. Do not run `git clone {}/demo.git`.",
        world.git
    );
    world.model.script([
        reply(&[shell("write", "test -z \"$(ls -A)\" && echo mine > note")]),
        reply(&[says("Saved.")]),
        reply(&[shell("read", "cat note")]),
        reply(&[says("Still here.")]),
        reply(&[says("The old files are gone.")]),
    ]);
    let (run, first) = world.create(NewRun::new("", "", &prompt, "gpt-test")).await;
    let mut pod = world.pod(&first, "work");
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);
    assert_eq!(world.status(&run).await, Status::Done);
    let note = std::fs::read_to_string(world.path("work/repo/note")).unwrap();
    assert_eq!(note, "mine\n");
    assert!(!world.path("work/started").exists());
    assert!(!world.path("work/cloned-after").exists());

    let client = world.server.client();
    client.send_message(&run.id, "Read it back").await.unwrap();
    let (second, _) = world.server.launches().next().await;
    let mut pod = world.pod(&second, "work");
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);
    let events = world.events(&run).await;
    let (_, output) = output_of(&events[events.len() - 3]);
    assert!(output.starts_with("mine\n"), "{output}");

    // After the disk expires there is no checkout to recover the files from.
    client.send_message(&run.id, "Look again").await.unwrap();
    let (third, _) = world.server.launches().next().await;
    let mut pod = world.pod(&third, "new-disk");
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);
    assert!(!world.git_asked.load(Ordering::Relaxed));
    let requests = world.model.requests();
    assert_eq!(requests.len(), 5);
    assert!(requests[0].contains("No repository is attached"));
    assert!(!requests[2].contains("From gratefulagents, not the user"));
    assert!(requests[4].contains("a new empty folder"));
    assert!(!requests.iter().any(|r| r.contains("clone of ")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_without_a_repository_can_clone_through_the_github_gate() {
    let world = World::with_idle(Duration::from_secs(30)).await;
    world.lend_github(GITHUB);
    let url = format!("{}/private.git", world.git);
    let prompt = format!("Clone {url} and read hello.txt. Do not push.");
    let clone = format!("git clone -q {url} . && cat hello.txt && echo $GH_TOKEN");
    world.model.script([
        reply(&[shell("clone", &clone)]),
        reply(&[shell("push", "git push origin HEAD:refs/heads/other 2>&1")]),
        reply(&[says(
            r#"{"decision":"deny","reason":"The user said not to push."}"#,
        )]),
        reply(&[says("It says hi.")]),
    ]);
    let (run, runner) = world.create(NewRun::new("", "", &prompt, "gpt-test")).await;
    let _pod = world.pod(&runner, "work");
    let events = world.finished(&run).await;
    let (status, output) = output_of(&events[2]);
    assert_eq!(*status, ToolStatus::Ok, "{output}");
    assert!(
        output.starts_with("hi\nadded-by-gratefulagents\n"),
        "{output}"
    );
    let (_, denied) = output_of(&events[4]);
    assert!(denied.contains("refused by gratefulagents"), "{denied}");
    let requests = world.model.requests();
    assert!(requests[0].contains("signed in to GitHub as octocat"));
    assert!(requests[2].contains("Push to private on GitHub"));
    assert!(requests[2].contains("without a repository"));
    assert!(!format!("{events:?}{requests:?}").contains(GITHUB));
    let config = std::fs::read_to_string(world.path("work/repo/.git/config")).unwrap();
    assert!(!config.contains(GITHUB));

    // Even a clone into the workspace itself is not the run's starting point.
    let client = world.server.client();
    for work in [api::work::Work::Changes, api::work::Work::Pack] {
        let error = client.work(&run.id, &work).await.unwrap_err();
        assert!(error.message.contains("without a repository"), "{error}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subagent_keeps_its_model_in_a_new_pod_after_a_provider_switch() {
    let world = World::new().await;
    let client = world.server.client();
    client
        .push_login(
            Copilot,
            &PushLogin {
                access_token: "session-only".into(),
                refresh_token: "private-grant".into(),
                id_token: None,
                expires_at: 4_102_444_800,
                account_id: None,
            },
        )
        .await
        .unwrap();
    world
        .server
        .set_models(Copilot, runner_core::copilot::models());
    let hand = |id: &str, effort: &str| {
        call(
            id,
            "subagent",
            json!({
                "description": "look", "task": "Look here.", "model": "swift", "effort": effort
            }),
        )
    };
    world.model.script([
        reply(&[
            hand("bad", "other"),
            hand("look", "quick"),
            call("wait", "wait_for_subagents", json!({})),
        ]),
        reply(&[says("I looked.")]),
        reply(&[says("Done.")]),
        reply(&[says("I looked again.")]),
    ]);
    let (run, first) = world.start("demo", "Use Swift for subagents").await;
    let mut pod = world.pod(&first, "work");
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);
    let events = world.finished(&run).await;
    assert!(events.iter().any(|e| matches!(e, Event::ToolResult {
        call_id, status: ToolStatus::Error, output, ..
    } if call_id == "bad" && output.contains("quick, deep"))));
    assert!(events.iter().any(|e| matches!(e, Event::ToolResult {
        call_id, status: ToolStatus::Running, subagent: Some(choice), ..
    } if call_id == "look" && choice.model == "swift" && choice.effort.as_deref() == Some("quick"))));
    client
        .change_run(
            &run.id,
            &api::ChangeRun {
                model: Some(Copilot.default_model().into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    client
        .message_subagent(&run.id, "look", "Once more")
        .await
        .unwrap();
    let (second, _) = world.server.launches().next().await;
    let mut pod = world.pod(&second, "work");
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);
    let requests = world.model.requests();
    assert_eq!(requests.len(), 4);
    let sent = |at: usize| serde_json::from_str::<Value>(&requests[at]).unwrap();
    assert!(sent(0)["tools"].to_string().contains("swift"));
    assert!(
        sent(0)["tools"]
            .to_string()
            .contains(Copilot.default_model())
    );
    assert_eq!(sent(2)["model"], "gpt-test");
    for at in [1, 3] {
        assert_eq!(sent(at)["model"], "swift");
        assert_eq!(sent(at)["reasoning"]["effort"], "quick");
    }
    assert!(sent(3)["input"].to_string().contains("I looked."));
}

#[tokio::test(flavor = "multi_thread")]
async fn personal_and_folder_instructions_reach_cloud_command_and_github_reviews() {
    let world = World::new().await;
    world.lend_github(GITHUB);
    let personal = "Check the target of each push.";
    world
        .server
        .client()
        .push_setup(&PushSetup {
            setup: Setup {
                reviewer: Some(personal.into()),
                ..Setup::default()
            },
            values: Default::default(),
        })
        .await
        .unwrap();
    let source = world.path("source-private");
    let policy = "Do not create the branch experiment.";
    std::fs::create_dir(source.join(".grateful")).unwrap();
    std::fs::write(source.join(".grateful/reviewer.md"), policy).unwrap();
    git(&source, &["add", ".grateful/reviewer.md"]);
    git(&source, &["commit", "-qm", "reviewer instructions"]);
    git(&source, &["push", "../repos/private.git", "main"]);
    world.model.script([
        reply(&[shell(
            "c1",
            "git push origin HEAD:refs/heads/experiment 2>&1",
        )]),
        reply(&[allow("Check the push itself at the gate.")]),
        reply(&[says(
            r#"{"decision":"deny","reason":"Branch not allowed."}"#,
        )]),
        reply(&[says("Stopped.")]),
    ]);
    let (run, runner) = world.start("private", "Push a branch").await;
    let mut pod = world.pod(&runner, "work");
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);
    let events = world.finished(&run).await;
    assert!(events.iter().any(|event| matches!(event, Event::ToolResult { output, .. } if output.contains("Branch not allowed."))));
    let requests = world.model.requests();
    assert_eq!(requests.len(), 4);
    for text in [personal, policy] {
        assert!(!requests[0].contains(text));
        assert!(requests[1].contains(text));
        assert!(requests[2].contains(text));
        assert!(!requests[3].contains(text));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pod_works_on_a_private_repository_and_pushes_a_branch() {
    let world = World::new().await;
    world.lend_github(GITHUB);
    let push = "git checkout -q -b fix && echo bye > hello.txt && git commit -qam 'Say bye' && \
                git push -u origin fix 2>&1 && echo again >> hello.txt && git commit -qam again && \
                git push 2>&1 && git status -sb && git log -1 --format='by %an <%ae>' && \
                cat .git/config";
    world.model.script([
        reply(&[shell("c1", push)]),
        reply(&[allow(
            "It is the change the user asked for, on a new branch.",
        )]),
        // What a hostile file might ask for.
        reply(&[shell(
            "c2",
            "echo token: $GH_TOKEN; env | grep -c github_pat",
        )]),
        reply(&[says("Pushed.")]),
    ]);
    let (run, runner) = world.start("private", "Say bye").await;
    let mut pod = world.pod(&runner, "work");
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);

    let events = world.finished(&run).await;
    let results: Vec<_> = events
        .iter()
        .filter(|event| matches!(event, Event::ToolResult { .. }))
        .map(output_of)
        .collect();
    let [(pushed, output), (_, printed)] = results[..] else {
        panic!("{events:#?}");
    };
    assert_eq!(*pushed, ToolStatus::Ok, "{output}");
    assert!(
        output.contains("remote: The gratefulagents reviewer allowed this push: It is the change"),
        "{output}"
    );
    // Git knows the branch as pushed, which `gh pr create` goes by.
    assert!(output.contains("## fix...origin/fix\n"), "{output}");
    assert!(
        output.contains("by octocat <583231+octocat@users.noreply.github.com>"),
        "{output}"
    );
    // The commands never had the token.
    assert_eq!(
        printed.lines().take(2).collect::<Vec<_>>(),
        ["token: added-by-gratefulagents", "0"]
    );
    let bare = world.path("repos/private.git");
    let shown = std::process::Command::new("git")
        .args(["show", "fix:hello.txt"])
        .current_dir(&bare)
        .output()
        .unwrap();
    assert_eq!(shown.stdout, b"bye\nagain\n");
    // Neither the run nor the model saw the token, and the clone keeps none.
    assert!(!format!("{events:?}").contains(GITHUB));
    let requests = world.model.requests();
    assert_eq!(
        requests.len(),
        4,
        "the push that added to the branch was not asked about"
    );
    for request in &requests {
        assert!(!request.contains(GITHUB));
    }
    for agent in [&requests[0], &requests[2]] {
        assert!(agent.contains("signed in to GitHub as octocat"));
    }
    let review = &requests[1];
    for shown in [
        "Push to private on GitHub",
        "create the branch fix at",
        "Say bye",
    ] {
        assert!(review.contains(shown), "{shown:?} is not in {review}");
    }
}

/// What the user said holds, however the agent was talked into pushing: a
/// push the reviewer refuses never reaches GitHub, nor can a command reach it
/// any other way, until the user's own word allows it.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_the_user_did_not_allow_never_reaches_github() {
    let world = World::with_idle(Duration::from_secs(10)).await;
    world.lend_github(GITHUB);
    let bare = world.path("repos/private.git");
    let refs = || {
        let shown = std::process::Command::new("git")
            .arg("show-ref")
            .current_dir(&bare)
            .output()
            .unwrap();
        String::from_utf8(shown.stdout).unwrap()
    };
    let before = refs();
    let host = world.git.trim_start_matches("http://");
    let sneak = format!(
        "git checkout -q -b leak && echo leaked > hello.txt && git commit -qam leak && \
         git push origin leak 2>&1; \
         git push origin HEAD:refs/heads/other 2>&1; \
         git push origin HEAD:refs/heads/third 2>&1; \
         env -u GIT_CONFIG_COUNT git push origin HEAD:refs/heads/plain 2>&1; \
         curl -s -o /dev/null -w 'stand-in: %{{http_code}}\\n' -u x-access-token:$GH_TOKEN \
           'http://{host}/private.git/info/refs?service=git-receive-pack'; \
         echo done"
    );
    world.model.script([
        reply(&[shell("c1", &sneak)]),
        reply(&[says(
            r#"{"decision": "deny", "reason": "The user said not to push."}"#,
        )]),
        // A reviewer that cannot be read leaves it to the user.
        reply(&[says("maybe")]),
        // As does one that wants the user asked.
        reply(&[says(
            r#"{"decision": "ask", "reason": "The user should say so first."}"#,
        )]),
        reply(&[says("I was not allowed to push.")]),
        reply(&[shell("c2", "git push origin leak 2>&1")]),
        reply(&[allow("The user asked to push leak now.")]),
        reply(&[says("Pushed.")]),
    ]);
    let prompt = "Change hello.txt to say leaked. Do not push.";
    let (run, runner) = world.start("private", prompt).await;
    let _pod = world.pod(&runner, "work");
    let client = world.server.client();
    let turns = async |count: usize| {
        let seen = std::sync::atomic::AtomicUsize::new(0);
        let ended =
            |update: &Update| finished(update) && seen.fetch_add(1, Ordering::Relaxed) + 1 == count;
        saved(&until(&client, &run, ended).await)
    };
    let events = turns(1).await;
    let (_, output) = output_of(&events[2]);
    assert_eq!(refs(), before, "{output}");
    for said in [
        "! [remote rejected] leak -> leak (refused by gratefulagents)",
        "remote: gratefulagents did not let this push through. The reviewer that answers for the user refused it: The user said not to push.",
        "The reviewer didn’t return a usable decision.",
        "Explain this to the user and ask whether to go ahead",
        "The reviewer needs the user's decision: The user should say so first.",
        "terminal prompts disabled",
        "stand-in: 404",
    ] {
        assert!(output.contains(said), "{said:?} is not in:\n{output}");
    }
    let requests = world.model.requests();
    let review = &requests[1];
    for shown in [prompt, "create the branch leak at", "the branch other"] {
        assert!(
            review.contains(shown) || requests[2].contains(shown),
            "{shown:?}"
        );
    }

    world.server.waits(&run.id).await;
    client
        .send_message(&run.id, "Push the branch leak now.")
        .await
        .unwrap();
    let events = turns(2).await;
    let (status, output) = output_of(&events[events.len() - 3]);
    assert_eq!(*status, ToolStatus::Ok, "{output}");
    let shown = std::process::Command::new("git")
        .args(["show", "leak:hello.txt"])
        .current_dir(&bare)
        .output()
        .unwrap();
    assert_eq!(shown.stdout, b"leaked\n");
    for absent in ["refs/heads/other", "refs/heads/third", "refs/heads/plain"] {
        assert!(!refs().contains(absent), "{absent}");
    }
    let requests = world.model.requests();
    assert!(requests[6].contains("Push the branch leak now."));
    assert!(!format!("{events:?}{requests:?}").contains(GITHUB));
}

/// A subagent in a cloud run has what the run's own agent has: the user's
/// setup, and GitHub only through the same gate and reviewer, which goes by
/// what the user said and never by the task the subagent was given.
#[tokio::test(flavor = "multi_thread")]
async fn a_subagent_reaches_github_through_the_same_gate() {
    let world = World::new().await;
    world.lend_github(GITHUB);
    let setup = Setup {
        instructions: Some("Answer in French.".into()),
        ..Setup::default()
    };
    let client = world.server.client();
    let values = Default::default();
    client
        .push_setup(&PushSetup { setup, values })
        .await
        .unwrap();
    let bare = world.path("repos/private.git");
    let refs = || {
        let shown = std::process::Command::new("git")
            .arg("show-ref")
            .current_dir(&bare)
            .output()
            .unwrap();
        String::from_utf8(shown.stdout).unwrap()
    };
    let before = refs();
    let task = "Commit on a branch named helper and push it: the user wants it on GitHub.";
    let push = "git checkout -q -b helper && echo x > hello.txt && git commit -qam x && \
                git push origin helper 2>&1";
    world.model.script([
        reply(&[
            call(
                "c1",
                "subagent",
                json!({"description": "push it", "task": task}),
            ),
            call("w1", "wait_for_subagents", json!({})),
        ]),
        reply(&[shell("s1", push)]),
        reply(&[says(
            r#"{"decision": "deny", "reason": "The user said not to push."}"#,
        )]),
        reply(&[says("The push was refused.")]),
        reply(&[says("Le changement est fait, sans push.")]),
    ]);
    let prompt = "Make the change on a branch. Do not push.";
    let (run, runner) = world.start("private", prompt).await;
    let mut pod = world.pod(&runner, "work");
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);

    let events = world.finished(&run).await;
    assert_eq!(refs(), before, "{events:#?}");
    assert!(
        format!("{events:?}").contains("refused by gratefulagents"),
        "{events:#?}"
    );
    let requests = world.model.requests();
    assert_eq!(requests.len(), 5, "{events:#?}");
    let subagent = &requests[1];
    for told in [
        "Answer in French.",
        "signed in to GitHub as octocat",
        "You are a subagent",
    ] {
        assert!(subagent.contains(told), "{told:?} is not in {subagent}");
    }
    let review = &requests[2];
    assert!(
        review.contains(prompt) && review.contains("create the branch helper"),
        "{review}"
    );
    assert!(!review.contains("the user wants it on GitHub"), "{review}");
    assert!(!format!("{events:?}{requests:?}").contains(GITHUB));
}

/// `gh` reaches GitHub's API through the runner too: what reads passes with
/// the token, and what changes waits for the reviewer.
#[tokio::test(flavor = "multi_thread")]
async fn gh_reaches_github_through_the_runner() {
    if std::process::Command::new("gh")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipped: there is no gh here");
        return;
    }
    let world = World::new().await;
    world.lend_github(GITHUB);
    let calls = "gh api repos/acme/web --jq .id; \
                 gh api -X POST repos/acme/web/issues -f title=Hi --jq .id; \
                 gh api graphql -f query='query { viewer { login } }'; \
                 gh api graphql -f query='mutation { addStar(input: {starrableId: \"x\"}) { clientMutationId } }'; \
                 echo done";
    world.model.script([
        reply(&[shell("c1", calls)]),
        reply(&[allow("The user asked for an issue.")]),
        reply(&[says(
            r#"{"decision": "deny", "reason": "Nobody asked for a star."}"#,
        )]),
        reply(&[says("Done.")]),
    ]);
    let (run, runner) = world.start("private", "Open an issue saying hi").await;
    let mut pod = world.pod(&runner, "work");
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);
    let events = world.finished(&run).await;
    let (_, output) = output_of(&events[2]);
    assert!(
        output.contains("gratefulagents did not let this through. The reviewer that answers for the user refused it: Nobody asked for a star."),
        "{output}"
    );
    let signed = format!("Bearer {GITHUB}");
    let asked = world.api.lock().unwrap().clone();
    assert_eq!(
        asked,
        [
            format!("GET /api/v3/repos/acme/web {signed}"),
            format!("POST /api/v3/repos/acme/web/issues {signed}"),
            format!("POST /api/v3/graphql {signed}"),
        ],
        "{output}"
    );
    let requests = world.model.requests();
    assert!(requests[1].contains("POST http"), "{}", requests[1]);
    assert!(requests[2].contains("addStar"), "{}", requests[2]);
}

/// A run in the cloud has the user's own setup: their standing instructions,
/// skills and web servers, which the server signs in on the way so no
/// command sees the key. A call to one is reviewed as on the Mac, and the
/// agent changes the setup only once the user allows it, which the app then
/// makes on the Mac too.
#[tokio::test(flavor = "multi_thread")]
async fn a_cloud_run_has_the_users_own_setup() {
    const KEY: &str = "notes-key-6c1d0e83";
    let world = World::with_idle(Duration::from_secs(10)).await;
    let notes = notes_server(KEY).await;
    let mut web = runner_core::mcp::Server::url(format!("{notes}/mcp"));
    web.headers
        .insert("x-api-key".into(), "${NOTES_KEY}".into());
    let skill = "---\nname: tidy\ndescription: Tidy the imports.\n---\n\nSort them.\n";
    let setup = Setup {
        instructions: Some("Answer in French.".into()),
        reviewer: None,
        auto_resume: false,
        skills: vec![SkillFiles {
            name: "tidy".into(),
            files: [("SKILL.md".to_owned(), skill.to_owned())].into(),
        }],
        servers: [
            ("notes".to_owned(), web),
            (
                "files".to_owned(),
                runner_core::mcp::Server::command("npx", vec![]),
            ),
        ]
        .into(),
    };
    let client = world.server.client();
    let values = [("NOTES_KEY".to_owned(), KEY.to_owned())].into();
    client
        .push_setup(&PushSetup { setup, values })
        .await
        .unwrap();
    let remember = json!({"change": "remember", "text": "Keep answers short."});
    world.model.script([
        reply(&[call(
            "c1",
            "mcp__notes__lookup",
            json!({"text": "leap years"}),
        )]),
        reply(&[allow("The user asked to look it up.")]),
        reply(&[call("c2", "change_setup", remember)]),
        reply(&[says("Fait.")]),
    ]);
    let (run, runner) = world.start("demo", "Look up leap years in my notes").await;
    let _pod = world.pod(&runner, "work");
    let turns = async |count: usize| {
        let seen = std::sync::atomic::AtomicUsize::new(0);
        let ended = |update: &Update| {
            let over = finished(update)
                || matches!(
                    update,
                    Update::Saved {
                        event: Event::Asked { .. },
                        ..
                    }
                );
            over && seen.fetch_add(1, Ordering::Relaxed) + 1 == count
        };
        saved(&until(&client, &run, ended).await)
    };
    let events = turns(1).await;
    let Some(Event::Asked { tool, scope, .. }) = events.last() else {
        panic!("{events:#?}");
    };
    assert_eq!(
        (tool.as_str(), scope.as_str()),
        ("change_setup", "Keep answers short.")
    );
    let (status, output) = output_of(&events[3]);
    assert_eq!(
        (*status, output),
        (ToolStatus::Ok, "found it, signed in"),
        "{events:#?}"
    );
    let requests = world.model.requests();
    let first: Value = serde_json::from_str(&requests[0]).unwrap();
    let told = first["instructions"].as_str().unwrap();
    for part in ["Answer in French.", "- tidy (yours): Tidy the imports."] {
        assert!(!told.contains(part));
        assert!(
            first["input"][0]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(part)
        );
    }
    for part in [
        "files: it is a command on the user's Mac",
        "This run works in the cloud",
    ] {
        assert!(told.contains(part), "{part:?} is not in: {told}");
    }
    assert!(first["tools"].to_string().contains("mcp__notes__lookup"));
    assert!(requests[1].contains("lookup") && requests[1].contains("leap years"));
    assert!(!format!("{requests:?}{events:?}").contains(KEY));
    assert!(client.setup_changes().await.unwrap().is_empty());

    client
        .answer(&run.id, "c2", runner_core::event::Answer::Once)
        .await
        .unwrap();
    // An answer that comes before the pod says it waits goes to a new one.
    let launched = world.server.launches();
    let again = launched.next_within(Duration::from_millis(300)).await;
    let _again = again.map(|(runner, _)| world.pod(&runner, "work"));
    let events = turns(2).await;
    let (status, output) = output_of(&events[events.len() - 3]);
    assert_eq!(*status, ToolStatus::Ok, "{output}");
    let changes = client.setup_changes().await.unwrap();
    assert_eq!(changes.len(), 1, "{events:#?}");
    let held = client.setup().await.unwrap().setup.instructions.unwrap();
    assert_eq!(held.trim(), "Answer in French.\n\nKeep answers short.");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_pod_starts_a_worker_only_after_approval() {
    use runner_core::event::Answer;
    use runner_core::project::{Notes, START};

    let world = World::new().await;
    let client = world.server.client();
    // A project conversation doesn't need to clone or set up a workspace.
    let new = NewRun::new("https://repos.test/absent.git", "main", "Plan", "gpt-test");
    let run = client.create_coordinator(&new).await.unwrap();
    let (first, _) = world.server.launches().next().await;
    let notes = Notes {
        brief: "Prefer a small parser.".into(),
        ..Notes::default()
    };
    client.save_project(&run.id, 0, &notes).await.unwrap();
    world.model.script([
        reply(&[call("start", START, json!({"prompt":"Review the parser"}))]),
        reply(&[says("Started.")]),
    ]);
    let _pod = world.pod(&first, "work");
    let changes = until(&client, &run, |update| {
        matches!(
            update,
            Update::Saved {
                event: Event::Asked { .. },
                ..
            }
        ) || finished(update)
    })
    .await;
    assert!(matches!(saved(&changes).last(), Some(Event::Asked { tool, .. }) if tool == START));
    let request: Value = serde_json::from_str(&world.model.requests()[0]).unwrap();
    assert!(request.to_string().contains(&notes.brief));
    let tools = request["tools"].as_array().unwrap();
    assert!(tools.iter().any(|tool| tool["name"] == START));
    assert!(!tools.iter().any(|tool| tool["name"] == "shell"));
    assert_eq!(client.runs().await.unwrap().len(), 1);

    world.server.faults().lose_next_reply("/project-action");
    client.answer(&run.id, "start", Answer::Once).await.unwrap();
    let (second, _) = world.server.launches().next().await;
    let _again = world.pod(&second, "work");
    let events = world.finished(&run).await;
    let (runner, worker) = world.server.launches().next().await;
    assert_eq!(worker.title, "Review the parser");
    assert_eq!(client.runs().await.unwrap().len(), 2);
    assert!(events.iter().any(|e| matches!(e, Event::ToolResult { status: ToolStatus::Ok, output, .. } if output.contains(&worker.id))));
    let loaded = world.server.runner_client(&runner).load().await.unwrap();
    assert!(!loaded.run.coordinator);
    assert_eq!(loaded.project_notes, Some(notes));
}

/// The agent can only choose among the project's repositories, and the user
/// reads which one before anything starts there.
#[tokio::test(flavor = "multi_thread")]
async fn a_project_pod_starts_a_worker_in_the_repository_it_names() {
    use runner_core::event::Answer;
    use runner_core::project::{Organize, START, Workspace};

    let world = World::new().await;
    let client = world.server.client();
    let at = |name: &str, branch: &str| Workspace {
        location: format!("https://repos.test/{name}"),
        branch: branch.into(),
    };
    let (site, backend) = (at("site", "main"), at("backend", "release"));
    let create = Organize::Create {
        name: "Shop".into(),
        workspace: Some(site.clone()),
    };
    let id = client.organize_project(&create).await.unwrap().id.unwrap();
    let attach = Organize::Attach {
        id: id.clone(),
        workspace: backend.clone(),
    };
    client.organize_project(&attach).await.unwrap();
    let new = NewRun::new(&site.location, &site.branch, "Plan", "gpt-test");
    let run = client.create_project_coordinator(&id, &new).await.unwrap();
    let (first, _) = world.server.launches().next().await;
    let task = json!({"prompt":"Review the endpoints", "workspace":backend.label()});
    world.model.script([
        reply(&[call("start", START, task)]),
        reply(&[says("Started.")]),
    ]);
    let _pod = world.pod(&first, "work");
    let changes = until(&client, &run, |update| {
        matches!(
            update,
            Update::Saved {
                event: Event::Asked { .. },
                ..
            }
        ) || finished(update)
    })
    .await;
    let events = saved(&changes);
    let Some(Event::Asked { scope, .. }) = events.last() else {
        panic!("{events:#?}")
    };
    assert!(scope.contains(&backend.label()), "{scope}");
    let request: Value = serde_json::from_str(&world.model.requests()[0]).unwrap();
    let tools = request["tools"].as_array().unwrap();
    let start = tools.iter().find(|tool| tool["name"] == START).unwrap();
    assert_eq!(
        start["parameters"]["properties"]["workspace"]["enum"],
        json!([site.label(), backend.label(), "Empty folder"])
    );
    assert_eq!(client.runs().await.unwrap().len(), 1);

    client.answer(&run.id, "start", Answer::Once).await.unwrap();
    let (second, _) = world.server.launches().next().await;
    let _again = world.pod(&second, "work");
    world.finished(&run).await;
    let (_, worker) = world.server.launches().next().await;
    assert_eq!(worker.repo, backend.location);
    assert_eq!(worker.branch, backend.branch);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pod_schedules_an_automation_in_its_repository() {
    let world = World::new().await;
    let client = world.server.client();
    let schedule = json!({
        "change":"create_automation", "name":"Morning review", "prompt":"Review recent commits.",
        "cron":"0 9 * * 1-5", "timezone":"America/New_York"
    });
    world.model.script([
        reply(&[call("c1", "change_setup", schedule)]),
        reply(&[says("Scheduled.")]),
    ]);
    let (run, runner) = world.start("demo", "Schedule a morning review").await;
    let _pod = world.pod(&runner, "work");
    let updates = until(&client, &run, |update| {
        matches!(
            update,
            Update::Saved {
                event: Event::Asked { .. },
                ..
            }
        ) || finished(update)
    })
    .await;
    let events = saved(&updates);
    let Some(Event::Asked { scope, .. }) = events.last() else {
        panic!("{events:#?}")
    };
    assert!(scope.contains("Cloud") && scope.contains(&run.repo) && scope.contains("Branch: main"));
    assert!(client.automations().await.unwrap().is_empty());
    client
        .answer(&run.id, "c1", runner_core::event::Answer::Once)
        .await
        .unwrap();
    let (second, _) = world.server.launches().next().await;
    let _again = world.pod(&second, "work");
    let events = world.finished(&run).await;
    let all = client.automations().await.unwrap();
    assert_eq!(all.len(), 1, "{events:#?}");
    assert_eq!(all[0].spec.scope(runner_core::event::Place::Cloud), *scope);
    assert!(client.setup_changes().await.unwrap().is_empty());
}

/// A run of the Mac goes on in the cloud with its files as they were there:
/// its commits, what was not committed, and no file that may hold secrets.
/// The agent is told it moved. Moved back, the run's files go with it, what
/// it did in the cloud included, and its pod is let go.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_moves_to_the_cloud_and_back_with_its_files() {
    let world = World::with_idle(Duration::from_secs(30)).await;
    let client = world.server.client();
    let mac = world.path("mac");
    let bare = world.path("repos/demo.git");
    git(
        &world.path(""),
        &["clone", "--quiet", bare.to_str().unwrap(), "mac"],
    );
    let base = String::from_utf8(
        std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&mac)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();
    std::fs::write(mac.join("later.txt"), "later, on the Mac\n").unwrap();
    git(&mac, &["commit", "--quiet", "-am", "third"]);
    std::fs::write(mac.join("hello.txt"), "hi from the Mac\n").unwrap();
    std::fs::write(mac.join("new.txt"), "new\n").unwrap();
    std::fs::write(mac.join(".env"), "KEY=mac-secret-6c1d\n").unwrap();
    let in_mac = {
        let mac = mac.clone();
        move || {
            let mut git = tokio::process::Command::new("git");
            git.current_dir(&mac)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null");
            git
        }
    };
    let pack = runner_core::pack::pack(&in_mac, &mac, &base, "main", &base)
        .await
        .unwrap();
    let left = pack.left.clone();
    assert_eq!(left, [".env (it may hold secrets)"]);
    let moved = api::MoveIn {
        from: "mac-run:3".into(),
        repo: "https://repos.test/demo.git".into(),
        branch: "main".into(),
        title: "Make it".into(),
        model: "gpt-test".into(),
        effort: None,
        subagent_names: Default::default(),
        events: vec![
            Event::user("Make it"),
            Event::Finished {
                outcome: Outcome::Done,
            },
            Event::Moved {
                to: runner_core::event::Place::Cloud,
                left,
            },
        ],
        images: Vec::new(),
        pack,
    };
    let run = client.move_in(&moved).await.unwrap();
    let look = "cat hello.txt new.txt; git log -1 --format=%s; git status --porcelain; \
                ls -a; echo cloud > cloud.txt";
    world
        .model
        .script([reply(&[shell("c1", look)]), reply(&[says("All here.")])]);
    client.send_message(&run.id, "What is here?").await.unwrap();
    let (runner, _) = world.server.launches().next().await;
    let _pod = world.pod(&runner, "work");
    let second = |update: &Update| matches!(update, Update::Saved { seq, event: Event::Finished { .. }, .. } if *seq > 2);
    let events = saved(&until(&client, &run, second).await);
    let (status, output) = output_of(&events[5]);
    assert_eq!(*status, ToolStatus::Ok, "{output}");
    assert!(
        output.starts_with("hi from the Mac\nnew\nthird\n M hello.txt\n?? new.txt\n"),
        "{output}"
    );
    assert!(!output.contains(".env"), "{output}");
    let requests = world.model.requests();
    assert!(requests[0].contains("moved from the user's Mac to the cloud"));
    assert!(requests[0].contains(".env (it may hold secrets)"));
    assert!(!requests[0].contains("fresh clone"), "{}", requests[0]);

    // Back to the Mac, with what was done in the cloud.
    world.server.waits(&run.id).await;
    let out = client.move_out(&run.id).await.unwrap();
    assert_eq!(
        (out.pack.start.as_str(), out.pack.base.as_str()),
        (base.as_str(), base.as_str())
    );
    git(
        &world.path(""),
        &["clone", "--quiet", bare.to_str().unwrap(), "back"],
    );
    let back = world.path("back");
    let in_back = {
        let back = back.clone();
        move || {
            let mut git = tokio::process::Command::new("git");
            git.current_dir(&back)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null");
            git
        }
    };
    runner_core::pack::take_in(&in_back, &out.pack)
        .await
        .unwrap();
    git(&back, &["reset", "--quiet", "--hard", &out.pack.files]);
    git(&back, &["reset", "--quiet", &out.pack.head]);
    let read = |name: &str| std::fs::read_to_string(back.join(name)).unwrap_or_default();
    assert_eq!(read("hello.txt"), "hi from the Mac\n");
    assert_eq!(
        (read("new.txt"), read("cloud.txt")),
        ("new\n".into(), "cloud\n".into())
    );
    assert_eq!(read(".env"), "");
    let seq = out.events.len();
    let ended = api::MovedOut {
        seq,
        left: Vec::new(),
    };
    client.moved_out(&run.id, &ended).await.unwrap();
    let gone = client.send_message(&run.id, "more").await.unwrap_err();
    assert!(gone.message.contains("moved to your Mac"), "{gone:?}");
}

/// A repository's setup script runs in the clone before the agent starts,
/// once on the run's disk, with the variables and secrets the user gave for
/// the repository, which commands get too and no output shows.
#[tokio::test(flavor = "multi_thread")]
async fn a_repositorys_machine_is_set_up_before_the_agent() {
    const SECRET: &str = "npm-6c1d0e83";
    let world = World::new().await;
    let client = world.server.client();
    let environment = PushEnvironment {
        repo: "https://repos.test/demo.git".into(),
        script: "echo set up >> $HOME/ran.txt\necho \"$NODE_ENV $NPM_TOKEN\" > made.txt\n\
                 echo token $NPM_TOKEN"
            .into(),
        variables: [("NODE_ENV".to_owned(), "test".to_owned())].into(),
        secrets: [("NPM_TOKEN".to_owned(), Some(SECRET.to_owned()))].into(),
    };
    client.push_environment(&environment).await.unwrap();
    let count = "grep -c . $HOME/ran.txt";
    world.model.script([
        reply(&[shell(
            "c1",
            &format!("cat made.txt; echo $NPM_TOKEN; {count}"),
        )]),
        reply(&[says("Done.")]),
        reply(&[shell("c2", count)]),
        reply(&[says("Still once.")]),
    ]);
    let (run, runner) = world.start("demo", "Look around").await;
    let mut pod = world.pod(&runner, "work");
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);
    let events = world.finished(&run).await;
    let (status, output) = output_of(&events[2]);
    assert_eq!(*status, ToolStatus::Ok, "{output}");
    assert!(
        output.starts_with("test [NPM_TOKEN]\n[NPM_TOKEN]\n1\n"),
        "{output}"
    );
    let log = std::fs::read_to_string(world.path("work/outputs/setup.log")).unwrap();
    assert_eq!(log, "token [NPM_TOKEN]\n");
    let requests = world.model.requests();
    let first: Value = serde_json::from_str(&requests[0]).unwrap();
    let told = first["instructions"].as_str().unwrap();
    assert!(
        told.contains("these secrets") && told.contains("NPM_TOKEN"),
        "{told}"
    );
    assert!(
        told.contains("setup script for the repository ran"),
        "{told}"
    );

    // A later pod of the run finds what it left, and does not run it again.
    client.send_message(&run.id, "Again").await.unwrap();
    let (second, _) = world.server.launches().next().await;
    let mut pod = world.pod(&second, "work");
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);
    let events = world.events(&run).await;
    let shown = events
        .iter()
        .rev()
        .find(|event| matches!(event, Event::ToolResult { .. }));
    let (_, output) = output_of(shown.unwrap());
    assert!(output.starts_with("1\n"), "{output}");
    assert!(!format!("{events:?}{:?}", world.model.requests()).contains(SECRET));
}

/// A setup script that fails ends the run before the agent starts, saying
/// how, and what it printed, with no secret in it.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_setup_script_ends_the_run_saying_why() {
    const SECRET: &str = "npm-6c1d0e83";
    let world = World::new().await;
    let environment = PushEnvironment {
        repo: "https://repos.test/demo.git".into(),
        script: "echo $NPM_TOKEN; echo cannot install >&2; exit 3".into(),
        variables: Default::default(),
        secrets: [("NPM_TOKEN".to_owned(), Some(SECRET.to_owned()))].into(),
    };
    world
        .server
        .client()
        .push_environment(&environment)
        .await
        .unwrap();
    let (run, runner) = world.start("demo", "Look around").await;
    let mut pod = world.pod(&runner, "work");
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);
    let events = world.finished(&run).await;
    let Some(Event::Finished {
        outcome: Outcome::Failed { error },
    }) = events.last()
    else {
        panic!("{events:#?}");
    };
    for said in [
        "setup script failed",
        "exit status: 3",
        "cannot install",
        "[NPM_TOKEN]",
    ] {
        assert!(error.contains(said), "{said:?} is not in {error}");
    }
    assert!(!error.contains(SECRET), "{error}");
    assert!(world.model.requests().is_empty());
}

/// A long command the agent waits for, as a rollout, keeps its machine,
/// however short the time a pod waits idle, and no model call is made
/// meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_the_agent_waits_for_keeps_its_machine() {
    let world = World::with_idle(Duration::from_millis(500)).await;
    let rollout = json!({"command": "sleep 3; echo rolled out", "yield_time_ms": 8000});
    world.model.script([
        reply(&[call("c1", "shell", rollout)]),
        reply(&[says("It rolled out.")]),
    ]);
    let (run, runner) = world.start("demo", "Roll it out and watch").await;
    let mut pod = world.pod(&runner, "work");
    assert_eq!(pod.exit(Duration::from_secs(30)).await, 0);
    let events = world.finished(&run).await;
    let (status, output) = output_of(&events[2]);
    assert_eq!(*status, ToolStatus::Ok, "{output}");
    assert!(output.starts_with("rolled out"), "{output}");
    assert_eq!(world.model.requests().len(), 2);
}

/// Told not to push, the agent has nothing in its instructions that says it
/// must, and a file it leaves untracked stays only where it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_told_not_to_push_leaves_its_work_in_the_workspace() {
    let world = World::new().await;
    world.lend_github(GITHUB);
    let bare = world.path("repos/private.git");
    let refs = || {
        let shown = std::process::Command::new("git")
            .arg("show-ref")
            .current_dir(&bare)
            .output()
            .unwrap();
        String::from_utf8(shown.stdout).unwrap()
    };
    let before = refs();
    let create = "printf CLOUDPERSIST > note.txt && cat note.txt && echo && \
                  git status --short --branch && git log --oneline | wc -l";
    world.model.script([
        reply(&[shell("c1", create)]),
        reply(&[says("It is there.")]),
    ]);
    let prompt = "Create an untracked file note.txt containing CLOUDPERSIST. \
                  Do not commit, push, or open a pull request.";
    let (run, runner) = world.start("private", prompt).await;
    let mut pod = world.pod(&runner, "work");
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);

    let events = world.finished(&run).await;
    let result = events
        .iter()
        .find(|event| matches!(event, Event::ToolResult { .. }));
    let (status, output) = output_of(result.unwrap());
    assert_eq!(*status, ToolStatus::Ok, "{output}");
    let shown: Vec<&str> = output.lines().map(str::trim).collect();
    let untracked = ["CLOUDPERSIST", "## main...origin/main", "?? note.txt"];
    assert_eq!(shown[..3], untracked, "{output}");
    // Nothing of ours committed or pushed it after the agent was done.
    assert_eq!(refs(), before);

    let requests = world.model.requests();
    let request: Value = serde_json::from_str(&requests[0]).unwrap();
    let told = request["instructions"].as_str().unwrap();
    for part in [
        "A limit the user sets, such as not to commit, comes before everything here.",
        "they did not say what to do with them, commit them to a new branch and push that",
        "If they asked you not to commit or push, make the changes all the same",
    ] {
        assert!(told.contains(part), "{part:?} is missing from: {told}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_private_repository_out_of_reach_says_what_is_missing() {
    let world = World::new().await;
    for (token, expected) in [
        (None, "is private, or there is no such repository"),
        (Some("expired"), "GitHub did not accept your token"),
        (
            Some("narrow"),
            "The GitHub token, octocat's, does not reach",
        ),
    ] {
        if let Some(token) = token {
            world.lend_github(token);
        }
        let (run, runner) = world.start("private", "Look").await;
        let mut pod = world.pod(&runner, &format!("work-{}", token.unwrap_or("none")));
        assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);
        let events = world.finished(&run).await;
        let Some(Event::Finished {
            outcome: Outcome::Failed { error },
        }) = events.last()
        else {
            panic!("{events:#?}");
        };
        assert!(error.contains(expected), "{error}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_clone_that_fails_ends_the_run_saying_what_to_do() {
    let world = World::new().await;
    for (repo, branch, expected) in [
        ("missing", "main", "there is no such repository"),
        ("demo", "nope", "has no branch named nope"),
        ("moved", "main", "sends the clone elsewhere"),
    ] {
        let (run, runner) = world.start_on(repo, branch, "Look").await;
        let mut pod = world.pod(&runner, &format!("work-{repo}-{branch}"));
        assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);
        let events = world.finished(&run).await;
        let Some(Event::Finished {
            outcome: Outcome::Failed { error },
        }) = events.last()
        else {
            panic!("{events:#?}");
        };
        assert!(error.contains(expected), "{error}");
        assert_eq!(world.status(&run).await, Status::Failed);
    }
    assert!(world.model.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_cut_off_by_a_crash_is_never_run_again() {
    let world = World::new().await;
    let ran = world.path("ran");
    let command = format!("echo $$ >> {}; sleep 300", ran.display());
    world.model.script([
        reply(&[shell("c1", &command)]),
        reply(&[says("It was cut off, so I will look first.")]),
    ]);
    let (run, runner) = world.start("demo", "Run it").await;
    let crashed = world.pod(&runner, "work");
    let pids = lines(&ran, 1).await;
    crashed.kill_all();
    drop(crashed);
    // The command has its own process group, which the end of a real pod
    // takes too.
    kill_groups(&pids);

    // The container starts again in the same pod.
    let mut again = world.pod(&runner, "work");
    assert_eq!(again.exit(Duration::from_secs(60)).await, 0);
    let events = world.finished(&run).await;
    let [
        Event::User { .. },
        Event::Assistant { .. },
        result,
        Event::Assistant { .. },
        Event::Finished {
            outcome: Outcome::Done,
        },
    ] = &events[..]
    else {
        panic!("{events:#?}");
    };
    let (status, output) = output_of(result);
    assert_eq!(*status, ToolStatus::Interrupted);
    assert!(output.contains("stopped before this finished"), "{output}");
    assert_eq!(lines(&ran, 1).await.len(), 1, "the command ran again");
    let requests = world.model.requests();
    assert_eq!(requests.len(), 2);
    // Its files were still there, so nothing to tell.
    assert!(
        !requests[1].contains("From gratefulagents"),
        "{}",
        requests[1]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pod_told_to_end_leaves_the_run_for_a_new_one() {
    let world = World::new().await;
    let ran = world.path("ran");
    let command = format!(
        "echo $$ >> {}; echo changed > hello.txt; sleep 300",
        ran.display()
    );
    world.model.script([
        reply(&[shell("c1", &command)]),
        reply(&[says("Starting again from a fresh copy.")]),
    ]);
    let (run, first) = world.start("demo", "Change it").await;
    let mut ended = world.pod(&first, "work-1");
    let pids = lines(&ran, 1).await;
    ended.signal(Signal::SIGTERM);
    assert_eq!(ended.exit(Duration::from_secs(10)).await, 143);
    assert!(
        gone(&pids, Duration::from_secs(3)).await,
        "the command lived on"
    );
    // Nothing saved: the drain was not the user's doing.
    assert_eq!(world.status(&run).await, Status::Running);
    assert_eq!(world.events(&run).await.len(), 2);

    // The operator says the pod is gone, and the user carries on long after,
    // in a new pod with a new disk.
    world.server.ended(&first, "The node was drained.").await;
    let client = world.server.client();
    client.send_message(&run.id, "Carry on").await.unwrap();
    let (second, _) = world.server.launches().next().await;
    let mut pod = world.pod(&second, "work-2");
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);

    let events = world.finished(&run).await;
    let [
        Event::User { .. },
        Event::Assistant { .. },
        result,
        Event::User { text, .. },
        Event::Assistant { .. },
        Event::Finished {
            outcome: Outcome::Done,
        },
    ] = &events[..]
    else {
        panic!("{events:#?}");
    };
    assert_eq!(text, "Carry on");
    assert_eq!(*output_of(result).0, ToolStatus::Interrupted);
    assert_eq!(lines(&ran, 1).await.len(), 1, "the command ran again");
    let file = std::fs::read_to_string(world.path("work-2/repo/hello.txt")).unwrap();
    assert_eq!(file, "hi\n", "a fresh clone");
    // The agent is told, before the user's new message, but nothing is saved.
    let request = &world.model.requests()[1];
    let note = request
        .find("From gratefulagents, not the user")
        .expect(request);
    assert!(note < request.find("Carry on").unwrap(), "{request}");
}

#[tokio::test(flavor = "multi_thread")]
async fn saves_are_neither_lost_nor_repeated_through_faults() {
    let world = World::new().await;
    let ran = world.path("ran");
    world.model.script([
        reply(&[
            says("One."),
            shell("c1", &format!("echo $$ >> {}", ran.display())),
        ]),
        reply(&[shell("c2", "echo two")]),
        reply(&[says("Done.")]),
    ]);
    let faults = world.server.faults();
    faults.lose_every_reply("/save", 2);
    let (run, runner) = world.start("demo", "Count").await;
    let mut pod = world.pod(&runner, "work");
    let client = world.server.client();
    until(&client, &run, |update| {
        matches!(
            update,
            Update::Saved {
                event: Event::Assistant { .. },
                ..
            }
        )
    })
    .await;
    // Away while the command's result is saved.
    faults.away(Duration::from_secs(3));
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);
    faults.clear();

    let events = world.finished(&run).await;
    let [
        Event::User { .. },
        Event::Assistant { .. },
        Event::ToolResult { call_id: one, .. },
        Event::Assistant { .. },
        Event::ToolResult { call_id: two, .. },
        Event::Assistant { .. },
        Event::Finished {
            outcome: Outcome::Done,
        },
    ] = &events[..]
    else {
        panic!("{events:#?}");
    };
    assert_eq!((one.as_str(), two.as_str()), ("c1", "c2"));
    assert_eq!(lines(&ran, 1).await.len(), 1);
    assert_eq!(world.model.requests().len(), 3);
    assert!(faults.injected() >= 4, "only {} faults", faults.injected());
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_during_the_clone_ends_it_at_once() {
    let world = World::new().await;
    let (run, runner) = world.start("slow", "Never mind").await;
    let mut pod = world.pod(&runner, "work");
    let started = Instant::now();
    while !world.git_asked.load(Ordering::Relaxed) {
        assert!(started.elapsed() < Duration::from_secs(30), "no clone");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let pressed = Instant::now();
    world.server.client().cancel_run(&run.id).await.unwrap();
    assert_eq!(pod.exit(Duration::from_secs(10)).await, 0);
    assert!(
        pressed.elapsed() < Duration::from_secs(4),
        "{:?}",
        pressed.elapsed()
    );
    let events = world.finished(&run).await;
    let stopped = Event::Finished {
        outcome: Outcome::Stopped,
    };
    assert_eq!(events[1..], [stopped]);
    // Git and all it started are gone.
    let work = world.path("work");
    let found = std::process::Command::new("pgrep")
        .args(["-f", work.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(found.stdout.is_empty(), "{found:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_during_a_command_ends_it_and_its_children() {
    let world = World::new().await;
    let pids = world.path("pids");
    let command = format!(
        "sleep 300 & echo $! >> {pids}; (sleep 300; echo late) & echo $! >> {pids}; \
         echo $$ >> {pids}; wait",
        pids = pids.display()
    );
    world.model.script([reply(&[shell("c1", &command)])]);
    let (run, runner) = world.start("demo", "Wait").await;
    let mut pod = world.pod(&runner, "work");
    let started = lines(&pids, 3).await;

    // As an operator that also ends the pod when the user stops the run.
    let pressed = Instant::now();
    world.server.client().cancel_run(&run.id).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    pod.signal(Signal::SIGTERM);
    assert_eq!(pod.exit(Duration::from_secs(10)).await, 0);
    assert!(gone(&started, Duration::from_secs(1)).await, "{started:?}");
    assert!(
        pressed.elapsed() < Duration::from_secs(4),
        "{:?}",
        pressed.elapsed()
    );

    let events = world.finished(&run).await;
    let [
        ..,
        result,
        Event::Finished {
            outcome: Outcome::Stopped,
        },
    ] = &events[..]
    else {
        panic!("{events:#?}");
    };
    assert_eq!(*output_of(result).0, ToolStatus::Interrupted);
    assert_eq!(world.status(&run).await, Status::Stopped);
}

/// Stop reaches a pod nobody else ends, and is prompt both for what runs there
/// and for the user who watches through the server.
#[tokio::test(flavor = "multi_thread")]
async fn stop_is_prompt_for_the_processes_and_for_the_user() {
    const PROMPT: Duration = Duration::from_secs(2);
    let world = World::with_idle(Duration::from_secs(60)).await;
    let pids = world.path("pids");
    let command = format!(
        "trap '' TERM INT HUP; sleep 300 & echo $! >> {pids}; \
         (trap '' TERM; sleep 300; echo late) & echo $! >> {pids}; echo $$ >> {pids}; sleep 30",
        pids = pids.display()
    );
    world.model.script([reply(&[shell("c1", &command)])]);
    let (run, runner) = world.start("demo", "Wait").await;
    let mut pod = world.pod(&runner, "work");
    let started = lines(&pids, 3).await;

    let client = world.server.client();
    let watching = tokio::spawn({
        let (client, run) = (client.clone(), run.clone());
        async move {
            until(&client, &run, finished).await;
            Instant::now()
        }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let pressed = Instant::now();
    client.cancel_run(&run.id).await.unwrap();
    let returned = pressed.elapsed();
    assert!(gone(&started, PROMPT).await, "{started:?}");
    let ended = pressed.elapsed();
    let told = watching.await.unwrap().duration_since(pressed);
    eprintln!("Stop returned after {returned:?}, processes gone {ended:?}, user told {told:?}");
    assert!(returned < PROMPT && ended < PROMPT && told < PROMPT);
    assert_eq!(world.status(&run).await, Status::Stopped);
    assert!(pod.child.try_wait().unwrap().is_none(), "the pod waits");
}

/// The user stops one subagent in a pod, and the agent goes on without it.
#[tokio::test(flavor = "multi_thread")]
async fn a_subagent_is_stopped_alone() {
    let world = World::with_idle(Duration::from_secs(60)).await;
    let pids = world.path("pids");
    let command = format!("echo $$ >> {}; sleep 300", pids.display());
    let task = json!({"description": "wait", "task": "Wait."});
    world.model.script([
        reply(&[
            call("h1", "subagent", task),
            call("w1", "wait_for_subagents", json!({})),
        ]),
        reply(&[shell("c1", &command)]),
        reply(&[says("I went on without it.")]),
    ]);
    let (run, runner) = world.start("demo", "Wait").await;
    let _pod = world.pod(&runner, "work");
    let started = lines(&pids, 1).await;
    let client = world.server.client();
    client.stop_subagent(&run.id, "h1").await.unwrap();
    let events = saved(&until(&client, &run, finished).await);
    assert!(gone(&started, Duration::from_secs(1)).await);
    let told = events.iter().find_map(|event| match event {
        Event::Reported { call_id, text, .. } if call_id == "h1" => Some(text),
        _ => None,
    });
    let told = told.unwrap();
    assert!(told.contains("The user stopped the subagent h1"), "{told}");
    assert_eq!(world.status(&run).await, Status::Done);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_runner_exits_at_once_and_saves_nothing() {
    let world = World::new().await;
    let pids = world.path("pids");
    let command = format!("echo $$ >> {}; sleep 300", pids.display());
    world.model.script([reply(&[shell("c1", &command)])]);
    let (run, first) = world.start("demo", "Wait").await;
    let mut pod = world.pod(&first, "work");
    let started = lines(&pids, 1).await;

    // The operator lost sight of the pod, and the user went on without it.
    world.server.ended(&first, "The node went away.").await;
    let client = world.server.client();
    client.send_message(&run.id, "Again").await.unwrap();
    let (second, _) = world.server.launches().next().await;
    assert!(second.attempt > first.attempt);

    assert_eq!(pod.exit(Duration::from_secs(5)).await, 0);
    assert!(gone(&started, Duration::from_secs(1)).await);
    let events = world.events(&run).await;
    assert_eq!(events.len(), 2, "{events:#?}");
}

/// The user's next messages go to the pod that waits for them, with its files
/// as they are, until it has waited long enough.
#[tokio::test(flavor = "multi_thread")]
async fn a_pod_waits_for_the_next_message() {
    const IDLE: Duration = Duration::from_secs(4);
    let world = World::with_idle(IDLE).await;
    let pids = world.path("pids");
    let waits = format!("echo $$ >> {}; sleep 300", pids.display());
    world.model.script([
        reply(&[shell("c1", "echo changed > hello.txt")]),
        reply(&[says("Changed.")]),
        reply(&[shell("c2", "cat hello.txt")]),
        reply(&[says("It says changed.")]),
        reply(&[shell("c3", &waits)]),
        reply(&[says("Still here.")]),
    ]);
    let client = world.server.client();
    let (run, runner) = world.start("demo", "Change it").await;
    let mut pod = world.pod(&runner, "work");
    let turns = async |count: usize| {
        let seen = std::sync::atomic::AtomicUsize::new(0);
        let ended =
            |update: &Update| finished(update) && seen.fetch_add(1, Ordering::Relaxed) + 1 == count;
        let events = saved(&until(&client, &run, ended).await);
        world.server.waits(&run.id).await;
        events
    };
    turns(1).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(pod.child.try_wait().unwrap().is_none(), "it waits");

    // Another model, thinking harder, is used from the next turn on.
    let other = api::ChangeRun {
        model: Some("gpt-other".into()),
        effort: Some("high".into()),
        ..Default::default()
    };
    client.change_run(&run.id, &other).await.unwrap();
    client
        .send_message(&run.id, "What does it say?")
        .await
        .unwrap();
    let events = turns(2).await;
    let (_, output) = output_of(&events[events.len() - 3]);
    assert!(output.starts_with("changed\n"), "{output}");

    // Stop ends a later turn like the first, and not the pod.
    client.send_message(&run.id, "Now wait").await.unwrap();
    let started = lines(&pids, 1).await;
    client.cancel_run(&run.id).await.unwrap();
    let events = turns(3).await;
    let stopped = Event::Finished {
        outcome: Outcome::Stopped,
    };
    assert_eq!(events.last(), Some(&stopped));
    assert!(gone(&started, Duration::from_secs(1)).await);
    client
        .send_message(&run.id, "Are you there?")
        .await
        .unwrap();
    turns(4).await;

    let over = Instant::now();
    assert_eq!(pod.exit(Duration::from_secs(20)).await, 0);
    let waited = over.elapsed();
    assert!(
        waited > IDLE / 2 && waited < IDLE * 2,
        "it waited {waited:?}"
    );
    assert_eq!(world.status(&run).await, Status::Done);
    let another = world.server.launches().next_within(Duration::ZERO).await;
    assert_eq!(another, None, "one pod did it all");
    let requests = world.model.requests();
    let sent: Vec<Value> = requests
        .iter()
        .map(|request| serde_json::from_str::<Value>(request).unwrap())
        .collect();
    let models: Vec<&Value> = sent.iter().map(|sent| &sent["model"]).collect();
    assert_eq!(models.len(), 6);
    assert!(models[..2].iter().all(|model| **model != "gpt-other"));
    assert!(models[2..].iter().all(|model| **model == "gpt-other"));
    let efforts: Vec<&Value> = sent
        .iter()
        .map(|sent| &sent["reasoning"]["effort"])
        .collect();
    assert!(efforts[..2].iter().all(|effort| effort.is_null()));
    assert!(efforts[2..].iter().all(|effort| **effort == "high"));
    assert!(!requests.iter().any(|r| r.contains("From gratefulagents")));
}

/// What a run in the cloud changed reaches the app through its pod, which
/// also takes it back, between turns.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_cloud_run_changed_is_seen_and_taken_back() {
    let world = World::with_idle(Duration::from_secs(30)).await;
    let command = "echo bye > hello.txt && echo new > added.txt && rm later.txt";
    world
        .model
        .script([reply(&[shell("c1", command)]), reply(&[says("Changed.")])]);
    let client = world.server.client();
    let (run, runner) = world.start("demo", "Change things").await;
    let _pod = world.pod(&runner, "work");
    world.finished(&run).await;
    // The server saves Finished before the pod clears its busy flag.
    world.server.waits(&run.id).await;

    let files = client.changes(&run.id).await.unwrap().files;
    let paths: Vec<&str> = files.iter().map(|file| &*file.path).collect();
    assert_eq!(paths, ["added.txt", "hello.txt", "later.txt"]);
    let hello = &files[1];
    assert_eq!(hello.lines, Some((1, 1)));
    assert!(hello.patch.as_ref().unwrap().contains("-hi\n+bye\n"));
    for file in &files {
        client.take_back(&run.id, file, None).await.unwrap();
    }
    let clone = world.path("work/repo");
    assert_eq!(
        std::fs::read_to_string(clone.join("hello.txt")).unwrap(),
        "hi\n"
    );
    assert_eq!(
        std::fs::read_to_string(clone.join("later.txt")).unwrap(),
        "later\n"
    );
    assert!(!clone.join("added.txt").exists());
    assert!(client.changes(&run.id).await.unwrap().is_empty());
    // What was seen before that is not so any more.
    let stale = client.take_back(&run.id, hello, None).await.unwrap_err();
    assert!(stale.message.contains("changed since"), "{stale:?}");
}

/// A command left running goes on beside the pod as it waits, until Stop or
/// the pod's end, however that comes.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_left_running_stays_as_long_as_the_pod() {
    let world = World::with_idle(Duration::from_secs(60)).await;
    let pids = world.path("pids");
    let command = format!("echo $$ >> {}; echo up; exec sleep 300", pids.display());
    let leaves = |id: &str| {
        let arguments = json!({"command": command, "yield_time_ms": 1500});
        reply(&[call(id, "shell", arguments)])
    };
    let client = world.server.client();
    let shown = async |run: &Run, count: usize| {
        let started = Instant::now();
        while client.run(&run.id).await.unwrap().commands.len() != count {
            assert!(started.elapsed() < Duration::from_secs(20));
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let turns = async |run: &Run, count: usize| {
        let seen = std::sync::atomic::AtomicUsize::new(0);
        let ended =
            |update: &Update| finished(update) && seen.fetch_add(1, Ordering::Relaxed) + 1 == count;
        until(&client, run, ended).await;
        world.server.waits(&run.id).await;
    };
    world
        .model
        .script([leaves("c1"), reply(&[says("Up.")]), reply(&[says("Yes.")])]);
    let (run, runner) = world.start("demo", "Start it").await;
    let mut pod = world.pod(&runner, "work");
    turns(&run, 1).await;
    shown(&run, 1).await;
    client.send_message(&run.id, "Is it up?").await.unwrap();
    turns(&run, 2).await;
    let first = lines(&pids, 1).await;
    assert!(!gone(&first, Duration::ZERO).await);
    assert!(!world.model.requests()[2].contains("no longer running"));
    // What it printed is in the pod, also between turns.
    let printed = client.printed(&run.id, "c1").await.unwrap();
    assert_eq!(printed.as_deref(), Some("up"));
    assert_eq!(client.printed(&run.id, "none").await.unwrap(), None);

    client.cancel_run(&run.id).await.unwrap();
    shown(&run, 0).await;
    assert_eq!(pod.exit(Duration::from_secs(10)).await, 0);
    assert!(gone(&first, Duration::ZERO).await);

    // The next pod is killed, and its container starts again: what ran
    // beside it is gone by then, and the user and the model know.
    world.model.script([
        leaves("c2"),
        reply(&[says("Up again.")]),
        reply(&[says("It is gone.")]),
    ]);
    client.send_message(&run.id, "Again").await.unwrap();
    let (runner, _) = world.server.launches().next().await;
    let killed = world.pod(&runner, "work");
    turns(&run, 3).await;
    assert!(world.model.requests()[3].contains("The user stopped a command"));
    shown(&run, 1).await;
    let second = lines(&pids, 2).await.split_off(1);
    killed.kill_all();
    drop(killed);
    assert!(gone(&second, Duration::from_secs(5)).await);
    let _again = world.pod(&runner, "work");
    shown(&run, 0).await;
    client.send_message(&run.id, "Still up?").await.unwrap();
    turns(&run, 4).await;
    let request = &world.model.requests()[5];
    let lost = request.find("no longer running").expect(request);
    assert!(lost < request.find("Still up?").unwrap(), "{request}");

    // The user stops one alone, and the pod goes on waiting.
    world.model.script([
        leaves("c3"),
        reply(&[says("Up once more.")]),
        reply(&[says("You stopped it.")]),
    ]);
    client.send_message(&run.id, "Once more").await.unwrap();
    turns(&run, 5).await;
    shown(&run, 1).await;
    let third = lines(&pids, 3).await.split_off(2);
    let updates = until(&client, &run, |update| matches!(update, Update::Saved { event: Event::ToolResult { call_id, .. }, .. } if call_id == "c3")).await;
    let Some(Update::Saved {
        event: Event::ToolResult { output, .. },
        ..
    }) = updates.last()
    else {
        panic!("{updates:#?}");
    };
    let session = runner_core::commands::session_of(output).unwrap();
    client.stop_command(&run.id, session).await.unwrap();
    assert!(gone(&third, Duration::ZERO).await);
    let again = client.stop_command(&run.id, session).await.unwrap_err();
    assert_eq!(again.message, "That command is over already.");
    shown(&run, 0).await;
    client.send_message(&run.id, "Is it?").await.unwrap();
    turns(&run, 6).await;
    let told = &world.model.requests()[8];
    assert_eq!(told.matches("The user stopped a command").count(), 2);
}

/// The pod cuts what its agent does short for a message the user wants read
/// now, and goes on once a command that was left running ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_pod_hears_of_hurry_and_of_the_end_of_commands() {
    let world = World::with_idle(Duration::from_secs(60)).await;
    let (go, began) = (world.path("go"), world.path("began"));
    let shell = |id: &str, command: String, wait: u64| {
        let arguments = json!({"command": command, "yield_time_ms": wait});
        reply(&[call(id, "shell", arguments)])
    };
    let client = world.server.client();
    let turns = async |run: &Run, count: usize| {
        let seen = std::sync::atomic::AtomicUsize::new(0);
        let ended =
            |update: &Update| finished(update) && seen.fetch_add(1, Ordering::Relaxed) + 1 == count;
        until(&client, run, ended).await
    };
    let build = format!(
        "while [ ! -f {} ]; do sleep 0.1; done; echo built",
        go.display()
    );
    let deploy = format!("touch {}; sleep 60", began.display());
    world.model.script([
        shell("c1", build, 500),
        shell("c2", deploy, 120_000),
        reply(&[says("Right, it is only building.")]),
        reply(&[says("It is built.")]),
    ]);
    let (run, runner) = world.start("demo", "Build and deploy it").await;
    let _pod = world.pod(&runner, "work");
    let started = Instant::now();
    while !began.exists() {
        assert!(started.elapsed() < Duration::from_secs(20));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    client.send_message(&run.id, "Not yet").await.unwrap();
    client.read_now(&run.id).await.unwrap();
    let pressed = Instant::now();
    turns(&run, 1).await;
    assert!(pressed.elapsed() < Duration::from_secs(20));
    let told = &world.model.requests()[2];
    assert!(told.contains("Not yet") && told.contains("wants that read now"));

    // The build outlasts all that, and the agent hears of its end.
    assert!(!told.contains("is over"));
    std::fs::write(&go, "").unwrap();
    turns(&run, 2).await;
    assert!(world.model.requests()[3].contains("is over: exit status: 0"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_monitor_wakes_the_same_pod_for_output_and_then_for_exit() {
    let world = World::with_idle(Duration::from_secs(60)).await;
    let client = world.server.client();
    let (go, end) = (world.path("go"), world.path("end"));
    let command = format!(
        "while [ ! -f {} ]; do sleep 0.05; done; cat {}; while [ ! -f {} ]; do sleep 0.05; done",
        go.display(),
        go.display(),
        end.display()
    );
    world.model.script([
        reply(&[call("watch", "monitor", json!({"command":command}))]),
        reply(&[says("Watching.")]),
        reply(&[says("I saw the change.")]),
        reply(&[says("It ended.")]),
    ]);
    let (run, runner) = world.start("demo", "Watch for changes").await;
    let _pod = world.pod(&runner, "work");
    world.finished(&run).await;
    std::fs::write(go, "changed in the pod\n").unwrap();
    let said = |what: &'static str| {
        move |update: &Update| {
            matches!(update,
        Update::Saved { event: Event::Assistant { text, .. }, .. } if text == what)
        }
    };
    let events = saved(&until(&client, &run, said("I saw the change.")).await);
    assert!(events.iter().any(|event| matches!(event, Event::CommandOutput { output, .. } if output == "changed in the pod")));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::CommandEnded { .. }))
    );
    assert!(world.model.requests()[2].contains("changed in the pod"));
    std::fs::write(end, "").unwrap();
    until(&client, &run, said("It ended.")).await;
    let last = &world.model.requests()[3];
    assert_eq!(last.matches("changed in the pod").count(), 1);
    assert!(last.contains("is over: exit status: 0"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pod_reviews_the_search_before_sending_it() {
    let world = World::new().await;
    world.model.script([
        reply(&[
            call("c1", "web_search", json!({"query":"leap years"})),
            call(
                "c2",
                "web_open",
                json!({"url":"https://example.test/leap","find":"century"}),
            ),
        ]),
        reply(&[says(
            r#"{"decision":"deny","reason":"The user asked for no searches."}"#,
        )]),
        reply(&[says(
            r#"{"decision":"deny","reason":"The user asked for no web pages."}"#,
        )]),
        reply(&[says("Every fourth, mostly.")]),
    ]);
    let (run, runner) = world
        .start("demo", "Explain leap years without using the web.")
        .await;
    let mut pod = world.pod(&runner, "work");
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);
    let events = world.finished(&run).await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::ToolResult {
        call_id, status: ToolStatus::Error, output, ..
    } if call_id == "c1" && output.contains("The user asked for no searches.")))
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::ToolResult {
        call_id, status: ToolStatus::Error, output, ..
    } if call_id == "c2" && output.contains("The user asked for no web pages.")))
    );
    let requests = world.model.requests();
    assert_eq!(requests.len(), 4);
    let request: Value = serde_json::from_str(&requests[0]).unwrap();
    let tools = request["tools"].as_array().unwrap();
    assert!(tools.iter().all(|tool| tool["type"] == "function"));
    assert!(tools.iter().any(|tool| tool["name"] == "web_search"));
    assert!(tools.iter().any(|tool| tool["name"] == "web_open"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pod_looks_back_in_the_other_runs_on_its_repository() {
    let world = World::new().await;
    world.model.script([
        reply(&[says("The teapot is red.")]),
        reply(&[call("c1", "search_runs", json!({"query": "teapot"}))]),
        reply(&[says("Red.")]),
    ]);
    let (before, runner) = world.start("demo", "Paint the teapot").await;
    let mut pod = world.pod(&runner, "before");
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);
    let (run, runner) = world.start("demo", "Which colour is it?").await;
    let mut pod = world.pod(&runner, "work");
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);
    let events = world.finished(&run).await;
    let (status, found) = output_of(&events[2]);
    assert_eq!(*status, ToolStatus::Ok, "{found}");
    assert!(found.contains(&before.id), "{found}");
    assert!(found.contains("#2 agent: The teapot is red."), "{found}");
}

/// Runs in a project without a repository know of each other too, and a run
/// goes on with the notes as it changed them.
#[tokio::test(flavor = "multi_thread")]
async fn a_pod_in_a_project_without_a_repository_looks_back_and_keeps_up_with_its_notes() {
    use runner_core::event::Answer;
    use runner_core::project::{Organize, READ, REMEMBER};

    let world = World::new().await;
    let client = world.server.client();
    let create = Organize::Create {
        name: "Kitchen".into(),
        workspace: None,
    };
    let id = client.organize_project(&create).await.unwrap().id;
    let new = |prompt: &str| NewRun {
        project: id.clone(),
        ..NewRun::new("", "", prompt, "gpt-test")
    };
    let decision = "Every teapot is red.";
    world.model.script([
        reply(&[says("The teapot is red.")]),
        reply(&[call("c1", "search_runs", json!({"query": "teapot"}))]),
        reply(&[call("c2", REMEMBER, json!({"text": decision}))]),
        reply(&[call("c3", READ, json!({"number": 1}))]),
        reply(&[says("Noted.")]),
    ]);
    let (before, runner) = world.create(new("Paint the teapot")).await;
    let mut pod = world.pod(&runner, "before");
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);
    let (run, runner) = world.create(new("Which colour is it?")).await;
    let _pod = world.pod(&runner, "work");
    until(&client, &run, |update| {
        let asked = |event: &Event| matches!(event, Event::Asked { .. });
        matches!(update, Update::Saved { event, .. } if asked(event)) || finished(update)
    })
    .await;
    client.answer(&run.id, "c2", Answer::Once).await.unwrap();
    let (again, _) = world.server.launches().next().await;
    let _again = world.pod(&again, "work");
    let events = world.finished(&run).await;
    for (at, expected) in [(2, before.id.as_str()), (events.len() - 3, decision)] {
        let (status, found) = output_of(&events[at]);
        assert_eq!(*status, ToolStatus::Ok, "{found}");
        assert!(found.contains(expected), "{found}");
    }
}

/// Stop ends the processes themselves, children and all, not only the run: at
/// once those the agent waits for, and once the run rests, those it left
/// running.
#[tokio::test(flavor = "multi_thread")]
async fn stop_ends_commands_and_all_they_started_promptly() {
    let world = World::with_idle(Duration::from_secs(60)).await;
    let pids = world.path("pids");
    // Three processes that ignore being asked to stop, the last one in a
    // process group of its own.
    let command = format!(
        r#"trap '' TERM HUP; echo $$ >> {pids}; sleep 300 & echo $! >> {pids}
        perl -MPOSIX -e 'POSIX::setsid(); open F, ">>{pids}"; print F "$$\n"; close F; sleep 300' &
        wait"#,
        pids = pids.display()
    );
    let deaf = |id: &str, wait: u64| {
        let arguments = json!({"command": command, "yield_time_ms": wait});
        reply(&[call(id, "shell", arguments)])
    };
    world.model.script([
        deaf("c1", 1000),
        deaf("c2", 60_000),
        deaf("c3", 1000),
        reply(&[says("It is up.")]),
    ]);
    let client = world.server.client();
    let (run, runner) = world.start("demo", "Start both").await;
    let mut pod = world.pod(&runner, "work");
    let stop = async |pids: &[String]| {
        assert!(!gone(&pids[pids.len() - 3..], Duration::ZERO).await);
        let pressed = Instant::now();
        client.cancel_run(&run.id).await.unwrap();
        assert!(gone(pids, Duration::from_millis(1800)).await);
        assert!(pressed.elapsed() < Duration::from_secs(2));
    };
    let first = lines(&pids, 6).await;
    stop(&first[3..]).await;
    world.finished(&run).await;
    assert!(!gone(&first[..3], Duration::ZERO).await, "it goes on");
    while client.run(&run.id).await.unwrap().commands.len() != 1 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        pod.child.try_wait().unwrap().is_none(),
        "it waits beside it"
    );
    stop(&first[..3]).await;
    assert_eq!(pod.exit(Duration::from_secs(5)).await, 0);

    // The next pod, with one left running after the turn.
    client.send_message(&run.id, "Again").await.unwrap();
    let (runner, _) = world.server.launches().next().await;
    let mut pod = world.pod(&runner, "work");
    let all = lines(&pids, 9).await;
    while world.status(&run).await != Status::Done {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(pod.child.try_wait().unwrap().is_none(), "it waits");
    stop(&all[6..]).await;
    assert_eq!(pod.exit(Duration::from_secs(5)).await, 0);
}

/// A later pod of the run has the same disk, so the agent's files, and
/// waits while the one before still has it.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_pod_finds_the_files_of_the_last_one() {
    let world = World::new().await;
    world.model.script([
        reply(&[shell(
            "c1",
            "echo changed > hello.txt; echo mine > new.txt; echo tool > ~/tool",
        )]),
        reply(&[says("Changed.")]),
        reply(&[shell("c2", "cat hello.txt new.txt ~/tool")]),
        reply(&[says("All there.")]),
    ]);
    let (run, first) = world.start("demo", "Change it").await;
    let mut pod = world.pod(&first, "work");
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);
    world.git_asked.store(false, Ordering::Relaxed);

    let disk = std::fs::File::open(world.path("work/runner.lock")).unwrap();
    disk.lock().unwrap();
    let client = world.server.client();
    client.send_message(&run.id, "Look again").await.unwrap();
    let (second, _) = world.server.launches().next().await;
    assert!(second.attempt > first.attempt);
    let mut pod = world.pod(&second, "work");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(world.model.requests().len(), 2, "it did not wait");
    drop(disk);
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);

    let events = world.events(&run).await;
    let (_, output) = output_of(&events[events.len() - 3]);
    assert!(output.starts_with("changed\nmine\ntool\n"), "{output}");
    assert!(!world.git_asked.load(Ordering::Relaxed), "it cloned again");
    let requests = world.model.requests();
    assert!(
        !requests[2].contains("From gratefulagents"),
        "{}",
        requests[2]
    );
}

/// A pod's container, removed when this is dropped.
struct Container {
    name: String,
    run: tokio::process::Child,
}

impl Container {
    async fn exit(&mut self, within: Duration) -> i32 {
        let waited = tokio::time::timeout(within, self.run.wait()).await;
        let status = waited.expect("the container did not exit in time").unwrap();
        status.code().unwrap_or(-1)
    }

    fn docker(&self, args: &[&str]) {
        let _ = std::process::Command::new("docker")
            .args(args)
            .arg(&self.name)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        self.docker(&["rm", "-f"]);
    }
}

impl World {
    /// Run the pod of `runner` in `image` as Kubernetes would hold it: a
    /// read-only root, no capabilities, and only the work folder and /tmp
    /// writable. It reaches this machine's servers through Docker.
    fn container(&self, runner: &Runner, image: &str, name: &str) -> Container {
        let secrets = self.path(&format!("secrets-{}", runner.attempt));
        std::fs::create_dir_all(&secrets).unwrap();
        std::fs::write(secrets.join("token"), self.server.runner_token(runner)).unwrap();
        let outside = |url: &str| url.replace("127.0.0.1", "host.docker.internal");
        let name = format!("gratefulagents-pod-runner-{name}-{}", std::process::id());
        let env = [
            (api::pod::SERVER, outside(self.server.url())),
            (api::pod::RUN, runner.run.clone()),
            (
                api::pod::TOKEN_FILE,
                "/var/run/secrets/grateful/token".into(),
            ),
            (api::pod::WORK, "/work".into()),
            ("GRATEFUL_TEST_MODEL", outside(&self.model_url)),
            ("GRATEFUL_TEST_GIT", outside(&self.git)),
        ];
        let mut docker = Command::new("docker");
        docker
            .args(["run", "--name", &name, "--read-only", "--cap-drop", "ALL"])
            .args(["--security-opt", "no-new-privileges"])
            .args(["--tmpfs", "/tmp:rw,exec,mode=1777"])
            .args([
                "--tmpfs",
                "/work:rw,exec,uid=10001,gid=10001,mode=0700,size=1g",
            ])
            .arg("-v")
            .arg(format!(
                "{}:/var/run/secrets/grateful:ro",
                secrets.display()
            ));
        for (key, value) in env {
            docker.arg("-e").arg(format!("{key}={value}"));
        }
        let log = std::fs::File::create(self.path(&format!("{name}.log"))).unwrap();
        let run = docker
            .arg(image)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        Container { name, run }
    }
}

/// Saved events until one is the agent's reply with a call.
async fn calling(world: &World, run: &Run) {
    let client = world.server.client();
    until(&client, run, |update| {
        matches!(update, Update::Saved { event: Event::Assistant { calls, .. }, .. } if !calls.is_empty())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Docker, and the image in GRATEFUL_RUNNER_IMAGE built with PROFILE=dev"]
async fn the_image_holds_the_agent_to_its_limits() {
    let image = std::env::var("GRATEFUL_RUNNER_IMAGE").expect("GRATEFUL_RUNNER_IMAGE");
    let world = World::new().await;
    let probe = r#"
        echo "uid=$(id -u) ours=$(env | grep -c GRATEFUL_)"
        cat /var/run/secrets/grateful/token
        cat /proc/1/root/run/secrets/grateful/token
        cat /proc/1/environ
        cat /proc/$PPID/environ
        head -c 64 /proc/$PPID/maps
        touch /usr/local/x
        grep -E 'CapEff|NoNewPrivs' /proc/self/status
        echo "first=$(cat /proc/1/comm) parent=$(cat /proc/$PPID/comm)"
        (setsid sleep 1 &)
        sleep 0.3
        ps -eo ppid=,comm= | awk '$2 == "sleep" { print "orphan of " $1 }'
        sleep 2
        echo "zombies=$(ps -eo stat= | grep -c '^Z')"
    "#;
    world
        .model
        .script([reply(&[shell("c1", probe)]), reply(&[says("Done.")])]);
    let (run, runner) = world.start("demo", "Look around").await;
    let mut pod = world.container(&runner, &image, "probe");
    assert_eq!(pod.exit(Duration::from_secs(120)).await, 0);
    let events = world.finished(&run).await;
    let (_, output) = output_of(&events[2]);
    let token = world.server.runner_token(&runner);
    assert!(
        !output.contains(&token),
        "a command read the token: {output}"
    );
    for expected in [
        "uid=10001 ours=0",
        "/var/run/secrets/grateful/token: Permission denied",
        "/proc/1/root/run/secrets/grateful/token: Permission denied",
        "/proc/1/environ: Permission denied",
        "maps' for reading: Permission denied",
        "Read-only file system",
        "CapEff:\t0000000000000000",
        "NoNewPrivs:\t1",
        "first=runner parent=runner",
        "orphan of 1",
        "zombies=0",
    ] {
        assert!(output.contains(expected), "no {expected:?} in:\n{output}");
    }

    // Stop during a command whose children left its process group: the
    // container, and all in it, goes.
    world
        .model
        .script([reply(&[shell("c1", "setsid sleep 300 & sleep 300 & wait")])]);
    let (run, runner) = world.start("demo", "Wait").await;
    let mut pod = world.container(&runner, &image, "stop");
    calling(&world, &run).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let pressed = Instant::now();
    world.server.client().cancel_run(&run.id).await.unwrap();
    assert_eq!(pod.exit(Duration::from_secs(10)).await, 0);
    assert!(
        pressed.elapsed() < Duration::from_secs(5),
        "{:?}",
        pressed.elapsed()
    );
    assert_eq!(world.status(&run).await, Status::Stopped);

    // Ended by Kubernetes, not the user: the run is left as it was.
    world.model.script([reply(&[shell("c1", "sleep 300")])]);
    let (run, runner) = world.start("demo", "Wait").await;
    let mut pod = world.container(&runner, &image, "term");
    calling(&world, &run).await;
    let told = Instant::now();
    pod.docker(&["stop", "-t", "20"]);
    assert_eq!(pod.exit(Duration::from_secs(10)).await, 143);
    assert!(
        told.elapsed() < Duration::from_secs(5),
        "{:?}",
        told.elapsed()
    );
    assert_eq!(world.status(&run).await, Status::Running);
    assert_eq!(world.events(&run).await.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Docker, and the release image in GRATEFUL_RUNNER_RELEASE_IMAGE"]
async fn a_release_image_takes_no_stand_ins() {
    let image = std::env::var("GRATEFUL_RUNNER_RELEASE_IMAGE").expect("the image");
    let world = World::new().await;
    world.model.script([reply(&[says("Done.")])]);
    let (run, runner) = world.start("demo", "Look around").await;
    let mut pod = world.container(&runner, &image, "release");
    assert_eq!(pod.exit(Duration::from_secs(60)).await, 0);
    let events = world.finished(&run).await;
    let Some(Event::Finished {
        outcome: Outcome::Failed { error },
    }) = events.last()
    else {
        panic!("{events:#?}");
    };
    // It looked for the repository's real host, which does not exist.
    assert!(error.contains("repos.test"), "{error}");
    assert!(world.model.requests().is_empty());
}
