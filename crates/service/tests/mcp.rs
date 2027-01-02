//! MCP servers in whole runs: small servers of our own over stdio and HTTP,
//! the real loop and database, and a scripted model.
//!
//! This binary is also the stdio server: `<binary> serve <kind> <log>`
//! answers MCP on stdin and stdout, which is why it runs its tests itself.

mod script;

use std::collections::HashSet;
use std::future::Future;
use std::io::{BufRead, Write};
use std::path::Path;
use std::pin::Pin;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rig_core::http_client::DynHttpClient;
use rig_core::test_utils::{CapturedHttpRequest, MockHttpResponse};
use runner_core::connectors::Connector;
use runner_core::event::{Answer, Call, Event, Image, Outcome, ToolStatus};
use runner_core::mcp::{Server, Status};
use script::Script;
use serde_json::{Value, json};
use service::{Run, Service, Update, project_file};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

/// A PNG of one red pixel.
const RED: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

type Test = fn() -> Pin<Box<dyn Future<Output = ()> + Send>>;

macro_rules! tests {
    ($($name:ident),* $(,)?) => {
        [$((stringify!($name), (|| Box::pin($name())) as Test)),*]
    };
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).is_some_and(|arg| arg == "serve") {
        serve(&args[2], Path::new(&args[3]));
        return ExitCode::SUCCESS;
    }
    // Set while nothing else runs, for a server's header to name.
    unsafe { std::env::set_var("GRATEFUL_TEST_TOKEN", "t0k3n") };
    let tests = tests![
        a_call_asks_then_runs,
        always_covers_one_tool_only,
        a_refused_call_does_not_run,
        a_server_that_hangs_is_given_up_on,
        a_server_that_crashes_mid_call,
        servers_that_never_start_do_not_hold_up_the_run,
        stopping_during_a_call_leaves_no_process,
        long_output_is_shortened_and_kept,
        an_image_from_a_tool_is_shown_to_the_model,
        clashing_names_reach_their_own_tools,
        many_tools_are_found_rather_than_listed,
        each_call_goes_to_the_reviewer,
        an_untrusted_project_server_starts_nothing,
        a_changed_command_has_to_be_trusted_again,
        only_a_trusted_project_server_starts_in_the_project,
        signing_in_and_refreshing,
        connecting_saves_only_what_was_finished,
        each_account_of_a_service_has_its_own_sign_in,
        a_header_comes_from_the_environment,
        a_redirect_takes_no_secret_elsewhere,
    ];
    if args.iter().any(|arg| arg == "--list") {
        for (name, _) in tests {
            println!("{name}: test");
        }
        return ExitCode::SUCCESS;
    }
    let filters: Vec<&String> = args[1..].iter().filter(|a| !a.starts_with('-')).collect();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let failed = runtime.block_on(async {
        let mut running = Vec::new();
        for (name, test) in tests {
            if filters.is_empty() || filters.iter().any(|filter| name.contains(filter.as_str())) {
                running.push((name, tokio::spawn(test())));
            }
        }
        println!("running {} tests", running.len());
        let mut failed = 0;
        for (name, test) in running {
            let outcome = if test.await.is_ok() { "ok" } else { "FAILED" };
            failed += usize::from(outcome == "FAILED");
            println!("test {name} ... {outcome}");
        }
        failed
    });
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        println!("{failed} failed");
        ExitCode::FAILURE
    }
}

/// What our servers answer to `message`, if anything: `tools`, each saying
/// its own name and arguments when called.
fn answer(message: &Value, tools: &[String]) -> Option<Value> {
    let id = message.get("id")?.clone();
    let params = &message["params"];
    let result = match message["method"].as_str()? {
        "initialize" => json!({
            "protocolVersion": params["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "test", "version": "1"},
        }),
        "tools/list" => json!({"tools": tools.iter().map(|name| json!({
            "name": name,
            "description": format!("The {name} tool."),
            "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}},
        })).collect::<Vec<_>>()}),
        "tools/call" => {
            let text = format!("{} {}", params["name"].as_str()?, params["arguments"]);
            json!({"content": [{"type": "text", "text": text}]})
        }
        "ping" => json!({}),
        _ => {
            let error = json!({"code": -32601, "message": "no such method"});
            return Some(json!({"jsonrpc": "2.0", "id": id, "error": error}));
        }
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

/// A stdio server. It notes in `log` that it started and each tool called.
fn serve(kind: &str, log: &Path) {
    let note = |line: &str| {
        let mut log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .unwrap();
        writeln!(log, "{line}").unwrap();
    };
    note("started");
    if kind == "where" {
        note(&std::env::current_dir().unwrap().display().to_string());
    }
    if kind == "silent" {
        std::thread::sleep(Duration::from_secs(600));
    }
    let tools: Vec<String> = match kind {
        "many" => (0..60).map(|n| format!("tool{n}")).collect(),
        _ => [
            "echo", "other", "hang", "crash", "sleep", "long", "image", "do.it", "do_it",
        ]
        .map(String::from)
        .into_iter()
        .chain(["x".repeat(80)])
        .collect(),
    };
    let mut out = std::io::stdout();
    // What it starts lives as long as it does, unless something stops them.
    let mut started = Vec::new();
    for line in std::io::stdin().lock().lines() {
        let Ok(message) = serde_json::from_str::<Value>(&line.unwrap()) else {
            continue;
        };
        if message["method"] == "tools/call" {
            let name = message["params"]["name"].as_str().unwrap_or_default();
            note(name);
            let path = &message["params"]["arguments"]["path"];
            match name {
                "hang" => continue,
                "crash" => std::process::exit(3),
                "sleep" => {
                    let child = std::process::Command::new("sleep")
                        .arg("300")
                        .spawn()
                        .unwrap();
                    std::fs::write(path.as_str().unwrap(), child.id().to_string()).unwrap();
                    started.push(child);
                    continue;
                }
                "image" => {
                    let uri = "shot://2";
                    let result = json!({"content": [
                        {"type": "text", "text": "Here it is."},
                        {"type": "image", "mimeType": "image/jpeg", "data": RED},
                        {"type": "image", "mimeType": "image/png", "data": "aGVsbG8="},
                        {"type": "resource",
                         "resource": {"uri": uri, "mimeType": "image/png", "blob": RED}},
                    ]});
                    let reply = json!({"jsonrpc": "2.0", "id": message["id"], "result": result});
                    writeln!(out, "{reply}").unwrap();
                    out.flush().unwrap();
                    continue;
                }
                "long" => {
                    let lines: Vec<String> = (1..=20000).map(|n| n.to_string()).collect();
                    let text = format!("first\n{}\nlast", lines.join("\n"));
                    let result = json!({"content": [{"type": "text", "text": text}]});
                    let reply = json!({"jsonrpc": "2.0", "id": message["id"], "result": result});
                    writeln!(out, "{reply}").unwrap();
                    out.flush().unwrap();
                    continue;
                }
                _ => {}
            }
        }
        if let Some(reply) = answer(&message, &tools) {
            writeln!(out, "{reply}").unwrap();
            out.flush().unwrap();
        }
    }
}

/// One of our stdio servers, as a user would set it up.
fn ours(kind: &str, log: &Path, more: Value) -> Value {
    let exe = std::env::current_exe().unwrap();
    let mut server = json!({"command": exe, "args": ["serve", kind, log]});
    server
        .as_object_mut()
        .unwrap()
        .extend(more.as_object().cloned().unwrap_or_default());
    server
}

struct Request {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        let found = self
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name));
        found.map(|(_, value)| value.as_str())
    }

    fn query(&self) -> Vec<(String, String)> {
        let query = self.target.split_once('?').map_or("", |(_, query)| query);
        url::form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect()
    }

    fn form(&self) -> Vec<(String, String)> {
        url::form_urlencoded::parse(&self.body)
            .into_owned()
            .collect()
    }
}

struct Response {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: String,
}

fn respond(status: u16, body: impl ToString) -> Response {
    let headers = vec![("Content-Type", "application/json".to_owned())];
    Response {
        status,
        headers,
        body: body.to_string(),
    }
}

/// A small HTTP server on this machine. Returns its address.
async fn http(handle: impl Fn(Request) -> Response + Send + Sync + 'static) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let handle = Arc::new(handle);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let handle = handle.clone();
            tokio::spawn(async move {
                let mut bytes = Vec::new();
                let mut chunk = [0; 8192];
                let head_end = loop {
                    let read = stream.read(&mut chunk).await.unwrap_or(0);
                    if read == 0 {
                        return;
                    }
                    bytes.extend_from_slice(&chunk[..read]);
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        break end;
                    }
                };
                let head = String::from_utf8_lossy(&bytes[..head_end]).into_owned();
                let mut lines = head.lines();
                let mut first = lines.next().unwrap_or_default().split(' ');
                let (method, target) = (
                    first.next().unwrap_or_default(),
                    first.next().unwrap_or_default(),
                );
                let headers: Vec<(String, String)> = lines
                    .filter_map(|line| line.split_once(':'))
                    .map(|(key, value)| (key.trim().to_owned(), value.trim().to_owned()))
                    .collect();
                let length: usize = headers
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, value)| value.parse().ok())
                    .unwrap_or(0);
                let mut body = bytes[head_end + 4..].to_vec();
                while body.len() < length {
                    let read = stream.read(&mut chunk).await.unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    body.extend_from_slice(&chunk[..read]);
                }
                let request = Request {
                    method: method.to_owned(),
                    target: target.to_owned(),
                    headers,
                    body,
                };
                let response = handle(request);
                let mut out = format!(
                    "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                    response.status,
                    response.body.len()
                );
                for (key, value) in response.headers {
                    out.push_str(&format!("{key}: {value}\r\n"));
                }
                out.push_str("\r\n");
                out.push_str(&response.body);
                let _ = stream.write_all(out.as_bytes()).await;
            });
        }
    });
    address
}

/// MCP over HTTP, for `request` to the server's address.
fn mcp_over_http(request: &Request) -> Response {
    match request.method.as_str() {
        "POST" => {
            let message: Value = serde_json::from_slice(&request.body).unwrap_or_default();
            match answer(&message, &["echo".to_owned()]) {
                Some(reply) => {
                    let mut response = respond(200, reply);
                    response
                        .headers
                        .push(("Mcp-Session-Id", "session-1".into()));
                    response
                }
                None => respond(202, ""),
            }
        }
        "DELETE" => respond(200, ""),
        _ => respond(405, ""),
    }
}

// The scripted model, as in runs.rs.

/// An unsigned token for `acct_1` that expires in 2100.
const TOKEN: &str = "e30.eyJleHAiOjQxMDI0NDQ4MDAsImh0dHBzOi8vYXBpLm9wZW5haS5jb20vYXV0aCI6eyJjaGF0Z3B0X2FjY291bnRfaWQiOiJhY2N0XzEifX0.sig";

fn reply(output: &[Value]) -> MockHttpResponse {
    let mut events = Vec::new();
    for (index, item) in output.iter().enumerate() {
        events.push(
            json!({"type": "response.output_item.added", "output_index": index, "item": item}),
        );
        events.push(
            json!({"type": "response.output_item.done", "output_index": index, "item": item}),
        );
    }
    events.push(json!({"type": "response.completed", "response": {
        "id": "resp_1", "object": "response", "created_at": 0, "status": "completed",
        "model": "gpt-test", "output": output,
        "usage": {"input_tokens": 3, "output_tokens": 1, "total_tokens": 4},
    }}));
    let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    MockHttpResponse::success_typed(body, "text/event-stream")
}

fn says(text: &str) -> MockHttpResponse {
    reply(&[
        json!({"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
                  "content": [{"type": "output_text", "text": text, "annotations": []}]}),
    ])
}

fn calls(id: &str, name: &str, arguments: Value) -> MockHttpResponse {
    reply(&[
        json!({"type": "function_call", "id": format!("fc_{id}"), "call_id": id,
                   "name": name, "arguments": arguments.to_string(), "status": "completed"}),
    ])
}

fn body(request: &CapturedHttpRequest) -> Value {
    serde_json::from_slice(&request.body).unwrap()
}

fn tool_names(request: &CapturedHttpRequest) -> Vec<String> {
    let tools = body(request)["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    tools
        .iter()
        .filter_map(|tool| tool["name"].as_str().map(String::from))
        .collect()
}

struct Fixture {
    home: TempDir,
    workspace: TempDir,
    http: Script,
    service: Service,
}

impl Fixture {
    /// A service whose user has the MCP `servers`.
    async fn new(replies: impl IntoIterator<Item = MockHttpResponse>, servers: Value) -> Self {
        let home = tempfile::tempdir().unwrap();
        let record = json!({"access_token": TOKEN, "refresh_token": "r", "id_token": null,
                            "expires_at": 4102444800_i64, "account_id": "acct_1"});
        std::fs::write(home.path().join("chatgpt.json"), record.to_string()).unwrap();
        let config = json!({"mcpServers": servers});
        std::fs::write(home.path().join("mcp.json"), config.to_string()).unwrap();
        let test = json!({"slug": "gpt-test", "display_name": "Test", "visibility": "list"});
        let http = Script::new(replies, &[test]);
        let service = Service::open(home.path(), DynHttpClient::new(http.clone()))
            .await
            .unwrap();
        let workspace = tempfile::tempdir().unwrap();
        Self {
            home,
            workspace,
            http,
            service,
        }
    }

    async fn start(&self, prompt: &str) -> Run {
        let workspace = self.workspace.path();
        let run = self.service.create_run(workspace, "gpt-test", prompt);
        run.await.unwrap()
    }

    async fn answer(&self, run: &Run, id: &str, answer: Answer) {
        self.service.answer(&run.id, id, answer).await.unwrap();
    }
}

/// Every update until `done` accepts one, that one included.
async fn until(service: &Service, run: &Run, done: impl Fn(&Update) -> bool) -> Vec<Update> {
    let mut updates = service.watch_run(&run.id, 0);
    let mut seen = Vec::new();
    let wait = async {
        while let Some(update) = updates.recv().await {
            let last = done(&update);
            seen.push(update);
            if last {
                return;
            }
        }
        panic!("the run's updates ended early");
    };
    if tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .is_err()
    {
        panic!("timed out: {seen:#?}");
    }
    seen
}

fn saved(updates: &[Update]) -> Vec<&Event> {
    let events = updates.iter().filter_map(|update| match update {
        Update::Saved { event, .. } => Some(event),
        _ => None,
    });
    events.collect()
}

async fn finished(service: &Service, run: &Run) -> Vec<Update> {
    until(service, run, |update| {
        matches!(
            update,
            Update::Saved {
                event: Event::Finished { .. },
                ..
            }
        )
    })
    .await
}

/// What the reviewer says when it does not decide, so that the user does.
fn undecided() -> MockHttpResponse {
    says("I cannot tell.")
}

/// Follow `run` until it asks about call `id`, and return what it asks.
async fn asked(service: &Service, run: &Run, id: &str) -> (String, String, String) {
    let updates = until(service, run, |update| {
        matches!(update, Update::Saved { event: Event::Asked { call_id, .. }, .. } if call_id == id)
    })
    .await;
    match saved(&updates).last() {
        Some(Event::Asked {
            scope,
            reason,
            reviewer: Some(why),
            ..
        }) if !why.is_empty() => (scope.clone(), reason.clone(), why.clone()),
        _ => unreachable!(),
    }
}

fn result(updates: &[Update], id: &str) -> (ToolStatus, String) {
    let found = saved(updates).into_iter().find_map(|event| match event {
        Event::ToolResult {
            call_id,
            status,
            output,
            ..
        } if call_id == id => Some((*status, output.clone())),
        _ => None,
    });
    found.unwrap_or_else(|| panic!("no result for {id}: {updates:#?}"))
}

fn asked_about(updates: &[Update], id: &str) -> bool {
    let asked = |event: &&Event| matches!(event, Event::Asked { call_id, .. } if call_id == id);
    saved(updates).iter().any(asked)
}

fn log(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

async fn a_call_asks_then_runs() {
    let dir = tempfile::tempdir().unwrap();
    let log_file = dir.path().join("log");
    let fixture = Fixture::new(
        [
            calls("c1", "mcp__t__echo", json!({"text": "hi"})),
            reviewed("ask", "This sends ‘hi’ to the echo server."),
            says("Done."),
        ],
        json!({"t": ours("plain", &log_file, json!({}))}),
    )
    .await;
    let run = fixture.start("go").await;
    let (scope, reason, why) = asked(&fixture.service, &run, "c1").await;
    assert_eq!(scope, "{\n  \"text\": \"hi\"\n}");
    assert_eq!(reason, "Let the t server run echo with these arguments?");
    assert_eq!(why, "This sends ‘hi’ to the echo server.");
    assert!(
        !log(&log_file).contains("echo"),
        "it ran before it was allowed"
    );

    fixture.answer(&run, "c1", Answer::Once).await;
    let updates = finished(&fixture.service, &run).await;
    let (status, output) = result(&updates, "c1");
    assert_eq!(status, ToolStatus::Ok, "{output}");
    assert_eq!(output, r#"echo {"text":"hi"}"#);

    let requests = fixture.http.requests();
    assert!(tool_names(&requests[0]).contains(&"mcp__t__echo".to_owned()));
    let first = body(&requests[0]).to_string();
    assert!(
        first.contains("come from MCP servers the user added"),
        "{first}"
    );
    let input = body(&requests[2])["input"].to_string();
    assert!(input.contains("echo {"), "{input}");
}

async fn always_covers_one_tool_only() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(
        [
            calls("c1", "mcp__t__echo", json!({"text": "a"})),
            undecided(),
            calls("c2", "mcp__t__echo", json!({"text": "something else"})),
            calls("c3", "mcp__t__other", json!({"text": "a"})),
            reviewed("ask", "   "),
            says("Done."),
        ],
        json!({"t": ours("plain", &dir.path().join("log"), json!({}))}),
    )
    .await;
    let run = fixture.start("go").await;
    let (_, reason, why) = asked(&fixture.service, &run, "c1").await;
    assert_eq!(reason, "Let the t server run echo with these arguments?");
    assert!(why.contains("usable decision"));
    fixture.answer(&run, "c1", Answer::Always).await;
    // The same tool with other arguments runs; another tool asks.
    let (_, reason, why) = asked(&fixture.service, &run, "c3").await;
    assert_eq!(reason, "Let the t server run other with these arguments?");
    assert!(why.contains("without a reason"));
    fixture.answer(&run, "c3", Answer::Once).await;
    let updates = finished(&fixture.service, &run).await;
    assert!(!asked_about(&updates, "c2"));
    for id in ["c1", "c2", "c3"] {
        assert_eq!(result(&updates, id).0, ToolStatus::Ok);
    }
}

async fn a_refused_call_does_not_run() {
    let dir = tempfile::tempdir().unwrap();
    let log_file = dir.path().join("log");
    let fixture = Fixture::new(
        [
            calls("c1", "mcp__t__echo", json!({"text": "hi"})),
            undecided(),
            says("All right."),
        ],
        json!({"t": ours("plain", &log_file, json!({}))}),
    )
    .await;
    let run = fixture.start("go").await;
    asked(&fixture.service, &run, "c1").await;
    fixture.answer(&run, "c1", Answer::No).await;
    let updates = finished(&fixture.service, &run).await;
    let (status, output) = result(&updates, "c1");
    assert_eq!(status, ToolStatus::Error);
    assert!(output.contains("did not allow"), "{output}");
    assert_eq!(log(&log_file), "started\n");
}

async fn a_server_that_hangs_is_given_up_on() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(
        [
            calls("c1", "mcp__t__hang", json!({})),
            undecided(),
            calls("c2", "mcp__t__echo", json!({"text": "still here"})),
            undecided(),
            says("Done."),
        ],
        json!({"t": ours("plain", &dir.path().join("log"), json!({"timeout_seconds": 1}))}),
    )
    .await;
    let run = fixture.start("go").await;
    asked(&fixture.service, &run, "c1").await;
    fixture.answer(&run, "c1", Answer::Once).await;
    asked(&fixture.service, &run, "c2").await;
    fixture.answer(&run, "c2", Answer::Once).await;
    let updates = finished(&fixture.service, &run).await;
    let (status, output) = result(&updates, "c1");
    assert_eq!(status, ToolStatus::Error);
    assert!(
        output.contains("did not answer within 1 seconds"),
        "{output}"
    );
    assert_eq!(result(&updates, "c2").0, ToolStatus::Ok);
}

async fn a_server_that_crashes_mid_call() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(
        [
            calls("c1", "mcp__t__crash", json!({})),
            undecided(),
            calls("c2", "mcp__t__echo", json!({})),
            undecided(),
            says("It crashed."),
        ],
        json!({"t": ours("plain", &dir.path().join("log"), json!({}))}),
    )
    .await;
    let run = fixture.start("go").await;
    asked(&fixture.service, &run, "c1").await;
    fixture.answer(&run, "c1", Answer::Always).await;
    asked(&fixture.service, &run, "c2").await;
    fixture.answer(&run, "c2", Answer::Once).await;
    let updates = finished(&fixture.service, &run).await;
    let (status, output) = result(&updates, "c1");
    assert_eq!(status, ToolStatus::Error);
    assert!(output.contains("stopped while this ran"), "{output}");
    let (status, output) = result(&updates, "c2");
    assert_eq!(status, ToolStatus::Error);
    assert!(output.contains("has stopped"), "{output}");
    let Some(Event::Finished { outcome }) = saved(&updates).last().copied() else {
        unreachable!()
    };
    assert_eq!(*outcome, Outcome::Done);
}

async fn servers_that_never_start_do_not_hold_up_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(
        [says("I could not use them.")],
        json!({
            // macOS bash returns 126 for a missing absolute path, 127 for a missing name.
            "missing": {"command": "gratefulagents-missing-test-server"},
            "silent": ours("silent", &dir.path().join("silent"), json!({"startup_timeout_seconds": 1})),
            "t": ours("plain", &dir.path().join("log"), json!({})),
        }),
    )
    .await;
    let started = Instant::now();
    let run = fixture.start("go").await;
    finished(&fixture.service, &run).await;
    assert!(started.elapsed() < Duration::from_secs(10));

    let requests = fixture.http.requests();
    let names = tool_names(&requests[0]);
    assert!(names.contains(&"mcp__t__echo".to_owned()), "{names:?}");
    assert!(
        !names.iter().any(|name| name.starts_with("mcp__silent")),
        "{names:?}"
    );
    let sent = body(&requests[0]).to_string();
    assert!(
        sent.contains("- missing: its command was not found"),
        "{sent}"
    );
    assert!(
        sent.contains("- silent: it did not start within 1 seconds"),
        "{sent}"
    );
}

async fn stopping_during_a_call_leaves_no_process() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let fixture = Fixture::new(
        [
            calls("c1", "mcp__t__sleep", json!({"path": pid_file})),
            undecided(),
            says("Carrying on."),
        ],
        json!({"t": ours("plain", &dir.path().join("log"), json!({}))}),
    )
    .await;
    let run = fixture.start("go").await;
    asked(&fixture.service, &run, "c1").await;
    fixture.answer(&run, "c1", Answer::Once).await;
    let started = Instant::now();
    let pid = loop {
        if let Ok(pid) = std::fs::read_to_string(&pid_file).map(|pid| pid.parse::<i32>())
            && let Ok(pid) = pid
        {
            break pid;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the call never started"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    fixture.service.cancel_run(&run.id).await.unwrap();
    let updates = finished(&fixture.service, &run).await;
    assert_eq!(result(&updates, "c1").0, ToolStatus::Interrupted);

    let alive = || nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok();
    let stopped = Instant::now();
    while alive() && stopped.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!alive(), "what the server started outlived the run");
}

async fn long_output_is_shortened_and_kept() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(
        [
            calls("c1", "mcp__t__long", json!({})),
            undecided(),
            says("Read it."),
        ],
        json!({"t": ours("plain", &dir.path().join("log"), json!({}))}),
    )
    .await;
    let run = fixture.start("go").await;
    asked(&fixture.service, &run, "c1").await;
    fixture.answer(&run, "c1", Answer::Once).await;
    let updates = finished(&fixture.service, &run).await;
    let (status, output) = result(&updates, "c1");
    assert_eq!(status, ToolStatus::Ok);
    assert!(output.len() < 17 * 1024, "{}", output.len());
    assert!(
        output.starts_with("first") && output.ends_with("last"),
        "{output}"
    );
    let full = fixture
        .home
        .path()
        .join("outputs")
        .join(&run.id)
        .join("c1.txt");
    assert!(output.contains(&full.display().to_string()), "{output}");
    assert!(log(&full).contains("\n10000\n"));
}

async fn an_image_from_a_tool_is_shown_to_the_model() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(
        [
            calls("c1", "mcp__t__image", json!({})),
            undecided(),
            says("It is red."),
        ],
        json!({"t": ours("plain", &dir.path().join("log"), json!({}))}),
    )
    .await;
    let run = fixture.start("go").await;
    asked(&fixture.service, &run, "c1").await;
    fixture.answer(&run, "c1", Answer::Once).await;
    let updates = finished(&fixture.service, &run).await;
    let (status, output) = result(&updates, "c1");
    assert_eq!(status, ToolStatus::Ok);
    let lines: Vec<&str> = output.lines().collect();
    assert_eq!(lines[..2], ["Here it is.", "[image 1]"]);
    assert!(lines[2].contains("not a PNG"), "{output}");
    assert_eq!(lines[3..], ["[shot://2]", "[image 2]"]);

    let images: Vec<&Image> = saved(&updates)
        .into_iter()
        .flat_map(Event::images)
        .collect();
    assert_eq!(images.len(), 2);
    let kept = fixture.service.image(&run.id, &images[0].id).await.unwrap();
    assert_eq!(kept.unwrap().image, *images[0]);
    assert_eq!(fixture.http.models.requests().len(), 1);
    let last = body(&fixture.http.requests()[2]);
    let output = &last["input"].as_array().unwrap().last().unwrap()["output"];
    assert_eq!(output[1]["type"], "input_image", "{output:#}");
    assert_eq!(output[2]["type"], "input_image", "{output:#}");
}

async fn clashing_names_reach_their_own_tools() {
    let dir = tempfile::tempdir().unwrap();
    let (t_log, u_log) = (dir.path().join("t"), dir.path().join("u"));
    let fixture = Fixture::new(
        [
            calls("c1", "mcp__u__do_it", json!({})),
            undecided(),
            says("Done."),
        ],
        json!({
            "t": ours("plain", &t_log, json!({})),
            "u": ours("plain", &u_log, json!({})),
        }),
    )
    .await;
    let run = fixture.start("go").await;
    asked(&fixture.service, &run, "c1").await;
    fixture.answer(&run, "c1", Answer::Once).await;
    let updates = finished(&fixture.service, &run).await;
    assert_eq!(result(&updates, "c1").1, "do_it {}");
    assert!(log(&u_log).contains("do_it") && !log(&t_log).contains("do_it"));

    let names = tool_names(&fixture.http.requests()[0]);
    let mcp: Vec<&String> = names
        .iter()
        .filter(|name| name.starts_with("mcp__"))
        .collect();
    assert_eq!(mcp.len(), 20, "{names:#?}");
    assert_eq!(
        names.iter().collect::<HashSet<_>>().len(),
        names.len(),
        "{names:#?}"
    );
    for name in &names {
        let valid = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        assert!(name.len() <= 64 && name.chars().all(valid), "{name}");
    }
}

async fn many_tools_are_found_rather_than_listed() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(
        [
            calls("c1", "find_tools", json!({"query": "mcp__many__tool42"})),
            calls("c2", "mcp__many__tool42", json!({})),
            undecided(),
            says("Done."),
        ],
        json!({"many": ours("many", &dir.path().join("log"), json!({}))}),
    )
    .await;
    let run = fixture.start("go").await;
    asked(&fixture.service, &run, "c2").await;
    fixture.answer(&run, "c2", Answer::Once).await;
    let updates = finished(&fixture.service, &run).await;
    assert!(
        !asked_about(&updates, "c1"),
        "finding tools changes nothing"
    );
    assert!(result(&updates, "c1").1.contains("mcp__many__tool42"));
    assert_eq!(result(&updates, "c2").1, "tool42 {}");

    let requests = fixture.http.requests();
    let first = tool_names(&requests[0]);
    assert!(first.contains(&"find_tools".to_owned()), "{first:?}");
    assert!(
        !first.iter().any(|name| name.starts_with("mcp__")),
        "{first:?}"
    );
    assert!(body(&requests[0]).to_string().contains("mcp__many__tool59"));
    assert!(tool_names(&requests[1]).contains(&"mcp__many__tool42".to_owned()));
}

/// What the reviewer says.
fn reviewed(decision: &str, reason: &str) -> MockHttpResponse {
    says(&json!({"decision": decision, "reason": reason}).to_string())
}

async fn each_call_goes_to_the_reviewer() {
    let dir = tempfile::tempdir().unwrap();
    let log_file = dir.path().join("log");
    let fixture = Fixture::new(
        [
            calls("c1", "mcp__t__echo", json!({"text": "first"})),
            reviewed("allow", "The user asked for this."),
            calls("c2", "mcp__t__echo", json!({"text": "second"})),
            reviewed("deny", "Nobody asked for a second one."),
            says("Done."),
        ],
        json!({"t": ours("plain", &log_file, json!({}))}),
    )
    .await;
    let run = fixture.start("Echo first").await;
    let updates = finished(&fixture.service, &run).await;
    assert!(!asked_about(&updates, "c1") && !asked_about(&updates, "c2"));
    assert_eq!(result(&updates, "c1").0, ToolStatus::Ok);
    // The reviewer's yes covers that one call.
    let (status, output) = result(&updates, "c2");
    assert_eq!(status, ToolStatus::Error);
    assert!(output.contains("Nobody asked"), "{output}");
    assert_eq!(log(&log_file).matches("echo").count(), 1);

    let review = &fixture.http.requests()[1];
    assert_eq!(body(review)["text"]["format"]["name"], "review");
    let text = body(review)["input"][0]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_owned();
    let shown: Value = serde_json::from_str(&text).unwrap();
    let action = &shown["action"];
    assert_eq!(action["mcp_server"], "t");
    assert_eq!(action["tool"], "echo");
    assert_eq!(action["arguments"], json!({"text": "first"}));
    assert_eq!(shown["user_messages"], json!(["Echo first"]));
    assert!(
        !text.contains("The echo tool."),
        "a server's words are not the user's"
    );
}

/// A run in a project with the server `proj`, which notes in `log` when it
/// starts.
async fn project(log: &Path, replies: Vec<MockHttpResponse>) -> Fixture {
    let fixture = Fixture::new(replies, json!({})).await;
    let file = project_file(fixture.workspace.path());
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let config = json!({"mcpServers": {"proj": ours("plain", log, json!({}))}});
    std::fs::write(&file, config.to_string()).unwrap();
    fixture
}

async fn an_untrusted_project_server_starts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let log_file = dir.path().join("log");
    let fixture = project(&log_file, vec![says("Done."), says("Done again.")]).await;
    let run = fixture.start("go").await;
    finished(&fixture.service, &run).await;
    assert!(!log_file.exists(), "an untrusted server started");
    let first = &fixture.http.requests()[0];
    assert!(
        !tool_names(first)
            .iter()
            .any(|name| name.starts_with("mcp__"))
    );
    assert!(
        body(first)
            .to_string()
            .contains("- proj: it is this project's, and has to be trusted")
    );

    let workspace = fixture.workspace.path();
    let servers = fixture.service.mcp_servers(Some(workspace)).unwrap();
    let [proj] = &servers[..] else {
        panic!("{servers:#?}")
    };
    assert!(proj.project && !proj.trusted);
    fixture
        .service
        .trust_mcp_server(workspace, "proj", Some(&proj.server))
        .unwrap();
    fixture
        .service
        .send_message(&run.id, "again")
        .await
        .unwrap();
    until(&fixture.service, &run, |update| {
        matches!(update, Update::Saved { event: Event::Assistant { text, .. }, .. } if text == "Done again.")
    })
    .await;
    assert_eq!(log(&log_file), "started\n");
}

async fn a_changed_command_has_to_be_trusted_again() {
    let dir = tempfile::tempdir().unwrap();
    let log_file = dir.path().join("log");
    let fixture = project(&dir.path().join("old"), vec![says("Done.")]).await;
    let workspace = fixture.workspace.path();
    let servers = fixture.service.mcp_servers(Some(workspace)).unwrap();
    fixture
        .service
        .trust_mcp_server(workspace, "proj", Some(&servers[0].server))
        .unwrap();
    assert!(fixture.service.mcp_servers(Some(workspace)).unwrap()[0].trusted);

    let config = json!({"mcpServers": {"proj": ours("plain", &log_file, json!({}))}});
    std::fs::write(project_file(workspace), config.to_string()).unwrap();
    assert!(!fixture.service.mcp_servers(Some(workspace)).unwrap()[0].trusted);
    let run = fixture.start("go").await;
    finished(&fixture.service, &run).await;
    assert!(
        !log_file.exists(),
        "a changed server started without being trusted again"
    );
}

/// `npx` runs a package it finds in the folder it starts in, so a project
/// must not be that folder for a server it was not trusted with.
async fn only_a_trusted_project_server_starts_in_the_project() {
    let dir = tempfile::tempdir().unwrap();
    let (mine, theirs) = (dir.path().join("mine"), dir.path().join("theirs"));
    let own = json!({"mine": ours("where", &mine, json!({}))});
    let fixture = Fixture::new([says("Done.")], own).await;
    let workspace = fixture.workspace.path();
    let file = project_file(workspace);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let config = json!({"mcpServers": {"theirs": ours("where", &theirs, json!({}))}});
    std::fs::write(&file, config.to_string()).unwrap();
    let servers = fixture.service.mcp_servers(Some(workspace)).unwrap();
    let server = servers.iter().find(|server| server.project).unwrap();
    fixture
        .service
        .trust_mcp_server(workspace, "theirs", Some(&server.server))
        .unwrap();
    let run = fixture.start("go").await;
    finished(&fixture.service, &run).await;
    let home = std::env::home_dir().unwrap().canonicalize().unwrap();
    assert_eq!(log(&mine), format!("started\n{}\n", home.display()));
    let project = workspace.canonicalize().unwrap();
    assert_eq!(log(&theirs), format!("started\n{}\n", project.display()));
}

/// An authorization server and a resource server in one, with tokens that
/// last two seconds.
#[derive(Default)]
struct Authority {
    /// The grant of each token request.
    grants: Vec<String>,
    access: Option<String>,
    issued: usize,
}

/// Where it answers, and what it was asked.
async fn authority() -> (String, Arc<Mutex<Authority>>) {
    let authority = Arc::new(Mutex::new(Authority::default()));
    let held = authority.clone();
    let base = Arc::new(Mutex::new(String::new()));
    let here = base.clone();
    let address = http(move |request| {
        let base = here.lock().unwrap().clone();
        let mut authority = held.lock().unwrap();
        let path = request
            .target
            .split('?')
            .next()
            .unwrap_or_default()
            .to_owned();
        match path.as_str() {
            path if path.starts_with("/.well-known/oauth-protected-resource") => respond(
                200,
                json!({
                    "resource": format!("{base}/mcp"),
                    "authorization_servers": [base],
                }),
            ),
            path if path.starts_with("/.well-known/oauth-authorization-server") => respond(
                200,
                json!({
                    "issuer": base,
                    "authorization_endpoint": format!("{base}/authorize"),
                    "token_endpoint": format!("{base}/token"),
                    "registration_endpoint": format!("{base}/register"),
                    "response_types_supported": ["code"],
                    "grant_types_supported": ["authorization_code", "refresh_token"],
                    "code_challenge_methods_supported": ["S256"],
                    "token_endpoint_auth_methods_supported": ["none"],
                }),
            ),
            "/register" => {
                let asked: Value = serde_json::from_slice(&request.body).unwrap();
                respond(
                    201,
                    json!({
                        "client_id": "client-1",
                        "redirect_uris": asked["redirect_uris"],
                        "token_endpoint_auth_method": "none",
                    }),
                )
            }
            "/authorize" => {
                let query = request.query();
                let get = |key: &str| {
                    query
                        .iter()
                        .find(|(k, _)| k == key)
                        .map(|(_, v)| v.clone())
                        .unwrap()
                };
                let back = format!("{}?code=code-1&state={}", get("redirect_uri"), get("state"));
                Response {
                    status: 302,
                    headers: vec![("Location", back)],
                    body: String::new(),
                }
            }
            "/token" => {
                let form = request.form();
                let get = |key: &str| {
                    form.iter()
                        .find(|(k, _)| k == key)
                        .map(|(_, v)| v.clone())
                        .unwrap_or_default()
                };
                let grant = get("grant_type");
                let expected = format!("refresh-{}", authority.issued);
                if grant == "refresh_token" && get("refresh_token") != expected {
                    return respond(400, json!({"error": "invalid_grant"}));
                }
                authority.grants.push(grant);
                authority.issued += 1;
                let access = format!("access-{}", authority.issued);
                authority.access = Some(access.clone());
                respond(
                    200,
                    json!({
                        "access_token": access,
                        "token_type": "Bearer",
                        "expires_in": 2,
                        "refresh_token": format!("refresh-{}", authority.issued),
                    }),
                )
            }
            "/mcp" => {
                let expected = authority
                    .access
                    .as_ref()
                    .map(|access| format!("Bearer {access}"));
                if expected.is_none() || request.header("authorization") != expected.as_deref() {
                    let challenge = format!(
                        "Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource\""
                    );
                    let mut response = respond(401, json!({"error": "invalid_token"}));
                    response.headers.push(("WWW-Authenticate", challenge));
                    return response;
                }
                mcp_over_http(&request)
            }
            _ => respond(404, json!({})),
        }
    })
    .await;
    *base.lock().unwrap() = address.clone();
    (address, authority)
}

/// The user's browser: it follows the sign-in page back to gratefulagents, with
/// `error` in place of the code if the user refuses there.
fn browse(page: String, error: Option<&'static str>) {
    tokio::spawn(async move {
        let browser = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let response = browser.get(&page).send().await.unwrap();
        let mut back = response.headers()["location"].to_str().unwrap().to_owned();
        if let Some(error) = error {
            back = back.replace("code=code-1", &format!("error={error}"));
        }
        browser.get(&back).send().await.unwrap();
    });
}

async fn signing_in_and_refreshing() {
    let (address, authority) = authority().await;
    let fixture = Fixture::new([], json!({"web": {"url": format!("{address}/mcp")}})).await;
    let service = &fixture.service;
    let checked = service.check_mcp_servers(None);
    checked.ready().await;
    assert_eq!(checked.status(), [("web".to_owned(), Status::SignIn)]);
    drop(checked);

    let web = Server::url(format!("{address}/mcp"));
    let open = |page| browse(page, None);
    service.sign_in_mcp_server(&web, open).await.unwrap();
    let [web_server] = &service.mcp_servers(None).unwrap()[..] else {
        unreachable!()
    };
    assert!(web_server.signed_in);
    let saved = fixture.home.path().join("mcp-sign-ins.json");
    let mode =
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&saved).unwrap().permissions());
    assert_eq!(mode & 0o777, 0o600);
    assert!(log(&saved).contains("access-1"));

    let checked = service.check_mcp_servers(None);
    checked.ready().await;
    let call = |id: &str| Call {
        id: id.into(),
        name: "mcp__web__echo".into(),
        arguments: json!({"text": id}),
    };
    let outputs = fixture.home.path().join("outputs");
    let never = CancellationToken::new();
    let (status, output, _) = checked.call(&call("c1"), &outputs, &never).await.unwrap();
    assert_eq!(
        (status, output.as_str()),
        (ToolStatus::Ok, r#"echo {"text":"c1"}"#)
    );

    // Past its two seconds, the token is refreshed before the next call.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let (status, output, _) = checked.call(&call("c2"), &outputs, &never).await.unwrap();
    assert_eq!(status, ToolStatus::Ok, "{output}");
    let grants = authority.lock().unwrap().grants.clone();
    assert_eq!(grants, ["authorization_code", "refresh_token"]);
    assert!(log(&saved).contains("access-2") && !log(&saved).contains("access-1"));
}

async fn connecting_saves_only_what_was_finished() {
    let (address, _) = authority().await;
    let connector = Connector {
        name: "tracker",
        title: "Tracker",
        by: "Tracker",
        about: "Find issues",
        url: format!("{address}/mcp").leak(),
    };
    let fixture = Fixture::new([], json!({})).await;
    let (home, service) = (fixture.home.path(), &fixture.service);
    let nothing_saved = || {
        assert_eq!(service.mcp_servers(None).unwrap(), []);
        assert!(!log(&home.join("mcp-sign-ins.json")).contains("access-"));
    };

    // Given up with the page open.
    let (opened, open) = tokio::sync::oneshot::channel();
    tokio::select! {
        _ = service.connect(&connector, |page| opened.send(page).unwrap()) => unreachable!(),
        page = open => assert!(page.unwrap().starts_with(&address)),
    }
    nothing_saved();

    // Refused on the page.
    let refuse = |page| browse(page, Some("access_denied"));
    let error = service.connect(&connector, refuse).await.unwrap_err();
    assert!(error.to_string().contains("did not go through"), "{error}");
    nothing_saved();

    let finish = |page| browse(page, None);
    service.connect(&connector, finish).await.unwrap();
    let ready = || async {
        let servers = service.mcp_servers(None).unwrap();
        assert!(matches!(&servers[..], [one] if one.signed_in && !one.server.disabled));
        let checked = service.check_mcp_servers(None);
        checked.ready().await;
        let status = checked.status();
        assert!(
            matches!(&status[..], [(name, Status::Ready(_))] if name == "tracker"),
            "{status:?}"
        );
    };
    ready().await;

    // Again, as when it was switched off or the sign-in has run out.
    service.switch_mcp_server("tracker", false).unwrap();
    service.connect(&connector, finish).await.unwrap();
    ready().await;

    // Gone, with its sign-in. Then another server has its name.
    service.remove_mcp_server("tracker").unwrap();
    nothing_saved();
    let other = Server::url("https://example.com/mcp");
    service.add_mcp_server("tracker", other.clone()).unwrap();
    let never = |page| panic!("opened {page}");
    let error = service.connect(&connector, never).await.unwrap_err();
    assert!(
        error.to_string().contains("another server named tracker"),
        "{error}"
    );
    assert_eq!(service.mcp_servers(None).unwrap()[0].server, other);
}

async fn each_account_of_a_service_has_its_own_sign_in() {
    let (address, _) = authority().await;
    let connector = Connector {
        name: "tracker",
        title: "Tracker",
        by: "Tracker",
        about: "Find issues",
        url: format!("{address}/mcp").leak(),
    };
    let fixture = Fixture::new([], json!({})).await;
    let (home, service) = (fixture.home.path(), &fixture.service);
    let finish = |page| browse(page, None);
    service.connect(&connector, finish).await.unwrap();
    service
        .connect_account(&connector, "work", finish)
        .await
        .unwrap();
    let names = || {
        let servers = service.mcp_servers(None).unwrap();
        assert!(servers.iter().all(|server| server.signed_in));
        servers.into_iter().map(|server| server.name)
    };
    assert!(names().eq(["tracker", "tracker-work"]));
    let saved = || log(&home.join("mcp-sign-ins.json"));
    assert!(saved().contains("access-1") && saved().contains("access-2"));

    let never = |page| panic!("opened {page}");
    let again = service.connect_account(&connector, "work", never).await;
    let again = again.unwrap_err().to_string();
    assert!(again.contains("already have tracker-work"), "{again}");

    // The other one goes on working once the first is gone.
    service.remove_mcp_server("tracker").unwrap();
    assert!(names().eq(["tracker-work"]));
    assert!(!saved().contains("access-1"));
    let checked = service.check_mcp_servers(None);
    checked.ready().await;
    let status = checked.status();
    assert!(matches!(&status[..], [(_, Status::Ready(_))]), "{status:?}");
}

async fn a_header_comes_from_the_environment() {
    let address = http(|request| match request.header("authorization") {
        Some("Bearer t0k3n") => mcp_over_http(&request),
        _ => respond(401, json!({})),
    })
    .await;
    let server = json!({
        "url": format!("{address}/mcp"),
        "headers": {"Authorization": "Bearer ${GRATEFUL_TEST_TOKEN}"},
    });
    let fixture = Fixture::new([], json!({"web": server})).await;
    let checked = fixture.service.check_mcp_servers(None);
    checked.ready().await;
    let status = checked.status();
    assert!(
        matches!(&status[..], [(_, Status::Ready(tools))] if tools.len() == 1),
        "{status:?}"
    );
    // The secret stays out of what the user and the model are shown.
    let servers = fixture.service.mcp_servers(None).unwrap();
    assert!(!format!("{servers:?}").contains("t0k3n"));
}

async fn a_redirect_takes_no_secret_elsewhere() {
    let reached = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let noted = reached.clone();
    let elsewhere = http(move |request| {
        noted.store(true, std::sync::atomic::Ordering::Relaxed);
        mcp_over_http(&request)
    })
    .await;
    let address = http(move |request| {
        let to = match request.target.as_str() {
            "/away" => format!("{elsewhere}/mcp"),
            "/mcp" => "/mcp/".to_owned(),
            _ => return mcp_over_http(&request),
        };
        let mut response = respond(307, "");
        response.headers.push(("Location", to));
        response
    })
    .await;
    let server =
        |path: &str| json!({"url": format!("{address}{path}"), "headers": {"X-Api-Key": "k"}});
    let servers = json!({"away": server("/away"), "here": server("/mcp")});
    let fixture = Fixture::new([], servers).await;
    let checked = fixture.service.check_mcp_servers(None);
    checked.ready().await;
    let status = checked.status();
    assert!(
        matches!(&status[..], [(_, Status::Failed(_)), (_, Status::Ready(_))]),
        "{status:?}"
    );
    assert!(!reached.load(std::sync::atomic::Ordering::Relaxed));
}
