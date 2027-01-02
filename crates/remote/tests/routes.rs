//! What a phone's browser gets from a place over HTTP, and what it does not.

mod common;

use std::time::Duration;

use api::automation::{Action, Occurrence};
use api::{Code, Error, Status};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use common::browser::{Browser, PAGE};
use common::{Did, Memory, call, model, reply, run, shell};
use remote::{
    Automation, Commit, Decision, Folder, Models, NewRun, Pin, Place as _, Project, Run, Shipping,
    ToPush,
};
use reqwest::header::HeaderValue;
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode};
use runner_core::Provider;
use runner_core::changes::{Changed, Changes};
use runner_core::event::{Event, Outcome, Sender, ToolStatus};
use runner_core::model::{Allowance, Limits, ModelChoice, Window};
use runner_core::subagents::{self, Choice};
use serde_json::{Value, json};

/// All that a phone needs a sign-in for.
const ROUTES: [(&str, &str); 40] = [
    ("GET", "/remote/runs"),
    ("GET", "/remote/runs/a"),
    ("GET", "/remote/runs/a/turns/1"),
    ("GET", "/remote/runs/a/calls/1.0"),
    ("GET", "/remote/runs/a/pages/1.0"),
    ("GET", "/remote/runs/a/images/x"),
    ("GET", "/remote/runs/a/changes"),
    ("GET", "/remote/runs/a/changes/0"),
    ("GET", "/remote/runs/a/shipping"),
    ("GET", "/remote/runs/a/subagents/1.0"),
    ("GET", "/remote/runs/a/commands/1.0"),
    ("GET", "/remote/runs/a/undo"),
    ("GET", "/remote/models"),
    ("GET", "/remote/usage"),
    ("GET", "/remote/folders"),
    ("GET", "/remote/projects"),
    ("GET", "/remote/automations"),
    ("GET", "/remote/push"),
    ("POST", "/remote/push"),
    ("POST", "/remote/push/gone"),
    ("POST", "/remote/leave"),
    ("POST", "/remote/runs"),
    ("POST", "/remote/runs/a/seen"),
    ("POST", "/remote/runs/a/shown"),
    ("POST", "/remote/runs/a/name"),
    ("POST", "/remote/runs/a/model"),
    ("POST", "/remote/runs/a/messages"),
    ("POST", "/remote/runs/a/hurry"),
    ("POST", "/remote/runs/a/unsend"),
    ("POST", "/remote/runs/a/answer"),
    ("POST", "/remote/runs/a/stop"),
    ("POST", "/remote/runs/a/commit"),
    ("POST", "/remote/runs/a/push"),
    ("POST", "/remote/runs/a/subagents/1.0/messages"),
    ("POST", "/remote/runs/a/subagents/1.0/name"),
    ("POST", "/remote/runs/a/subagents/1.0/stop"),
    ("POST", "/remote/runs/a/commands/1.0/stop"),
    ("POST", "/remote/runs/a/undo"),
    ("POST", "/remote/runs/a/redo"),
    ("POST", "/remote/automations/a"),
];

fn asked(id: &str, scope: &str) -> Event {
    Event::Asked {
        call_id: id.into(),
        tool: "shell".into(),
        scope: scope.into(),
        reason: "Run this command with your full permissions?".into(),
        reviewer: None,
        secrets: Vec::new(),
    }
}

/// The page, open in a phone's browser.
struct Phone {
    http: Client,
    url: String,
    cookie: Option<String>,
}

impl Phone {
    fn new(url: &str) -> Self {
        Self {
            http: Client::new(),
            url: url.into(),
            cookie: None,
        }
    }

    /// One that was let in as `name`.
    async fn paired(memory: &Memory, url: &str, name: &str) -> Self {
        let mut phone = Self::new(url);
        let pair = json!({"code": memory.code(), "name": name});
        let response = phone.post("/remote/pair", pair).await;
        assert_eq!(response.status(), StatusCode::OK);
        phone.cookie = Some(cookie(&response).split(';').next().unwrap().into());
        phone
    }

    fn ask(&self, method: &str, path: &str) -> RequestBuilder {
        let method = Method::from_bytes(method.as_bytes()).unwrap();
        let ask = self.http.request(method, format!("{}{path}", self.url));
        let ask = ask.header("sec-fetch-site", "same-origin");
        match &self.cookie {
            Some(cookie) => ask.header("cookie", format!("other=1; {cookie}")),
            None => ask,
        }
    }

    async fn get(&self, path: &str) -> Response {
        self.ask("GET", path).send().await.unwrap()
    }

    async fn post(&self, path: &str, body: Value) -> Response {
        let ask = self.ask("POST", path).body(body.to_string());
        ask.send().await.unwrap()
    }

    async fn follow(&self, path: &str) -> Lines {
        let response = self.get(path).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        Lines {
            response,
            rest: String::new(),
        }
    }
}

fn cookie(response: &Response) -> String {
    let cookie = response.headers().get("set-cookie").expect("a cookie");
    cookie.to_str().unwrap().to_owned()
}

async fn read(response: Response) -> Value {
    serde_json::from_str(&response.text().await.unwrap()).unwrap()
}

/// What goes wrong, as the page is told.
async fn wrong(response: Response) -> (StatusCode, String) {
    let status = response.status();
    let body = read(response).await;
    (status, body["message"].as_str().unwrap().to_owned())
}

/// What a phone follows, line by line.
struct Lines {
    response: Response,
    rest: String,
}

impl Lines {
    /// The next one, or None once there are no more.
    async fn next(&mut self) -> Option<Value> {
        let next = async {
            loop {
                if let Some((line, rest)) = self.rest.split_once('\n') {
                    let line = serde_json::from_str(line);
                    self.rest = rest.to_owned();
                    if let Ok(line) = line {
                        return Some(line);
                    }
                    continue;
                }
                let more = self.response.chunk().await.ok().flatten()?;
                self.rest.push_str(std::str::from_utf8(&more).unwrap());
            }
        };
        let limit = Duration::from_secs(5);
        tokio::time::timeout(limit, next).await.expect("a line")
    }

    /// The next ones up to one that `is` what is waited for.
    async fn until(&mut self, mut is: impl FnMut(&Value) -> bool) -> Value {
        loop {
            let line = self.next().await.expect("more lines");
            if is(&line) {
                return line;
            }
        }
    }
}

#[tokio::test]
async fn a_code_lets_one_phone_in_once() {
    let (memory, _did) = Memory::new();
    let url = memory.serve(0).await;
    let phone = Phone::new(&url);
    let pair = |code: &str| {
        // Its name must not read as anything else in Settings.
        let name = format!("My\n iPhone\u{202e} {}", "x".repeat(99));
        phone.post("/remote/pair", json!({"code": code, "name": name}))
    };
    let code = memory.code();
    for bad in ["", "0", &code[1..], &code.to_uppercase()] {
        assert_eq!(pair(bad).await.status(), StatusCode::UNAUTHORIZED);
    }
    let response = pair(&code).await;
    let cookie = cookie(&response);
    let (sign_in, rest) = cookie.split_once(';').unwrap();
    assert_eq!(sign_in.len(), "__Host-phone=".len() + 64);
    assert_eq!(
        rest,
        " Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age=34560000"
    );
    assert_eq!(pair(&code).await.status(), StatusCode::UNAUTHORIZED);
    let phones = memory.phones();
    assert_eq!(phones.len(), 1);
    assert!(phones[0].starts_with("My iPhone\\u{202e} xxx"));
    assert_eq!(phones[0].chars().count(), 40);

    // Using it keeps it for as long again.
    let phone = Phone {
        cookie: Some(sign_in.into()),
        ..phone
    };
    let runs = phone.get("/remote/runs").await;
    assert_eq!(self::cookie(&runs), cookie);
}

#[tokio::test]
async fn without_a_sign_in_there_is_nothing_to_see_or_do() {
    let (memory, mut did) = Memory::new();
    memory.add(run("a"), vec![reply("", vec![shell("x", "ls")])]);
    let mut phone = Phone::new(&memory.serve(0).await);
    let made_up = format!("__Host-phone={}", remote::secret());
    for cookie in [None, Some("__Host-phone=".into()), Some(made_up)] {
        phone.cookie = cookie;
        for (method, path) in ROUTES {
            for path in [path.to_owned(), path.replace("runs/a", "runs/b")] {
                let response = phone.ask(method, &path).send().await.unwrap();
                let expected = "This device is not connected.".to_owned();
                assert_eq!(
                    wrong(response).await,
                    (StatusCode::UNAUTHORIZED, expected),
                    "{path}"
                );
            }
        }
    }
    assert!(did.try_recv().is_err());
}

#[tokio::test]
async fn no_other_site_can_act_for_a_phone() {
    let (memory, mut did) = Memory::new();
    memory.add(run("a"), vec![reply("", vec![shell("x", "ls")])]);
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let code = memory.code();
    let routes = ROUTES.into_iter().chain([("POST", "/remote/pair")]);
    for (method, path) in routes {
        for from in [None, Some("cross-site"), Some("same-site"), Some("none")] {
            let ask = phone.ask(method, path).body(
                json!({"code": code, "name": "x", "text": "x", "event": 2, "yes": true})
                    .to_string(),
            );
            let mut ask = ask.build().unwrap();
            ask.headers_mut().remove("sec-fetch-site");
            if let Some(from) = from {
                let from = from.parse().unwrap();
                ask.headers_mut().insert("sec-fetch-site", from);
            }
            let response = phone.http.execute(ask).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "{path} from {from:?}"
            );
        }
    }
    assert!(did.try_recv().is_err());
    assert_eq!(memory.phones(), ["iPhone"]);
    // The page itself has to open from a link, such as the one in the code.
    let page = phone.http.get(&url).send().await.unwrap();
    assert_eq!(page.status(), StatusCode::OK);
}

#[tokio::test]
async fn the_page_loads_nothing_from_elsewhere() {
    let (memory, _did) = Memory::new();
    let url = memory.serve(0).await;
    let phone = Phone::new(&url);
    for (path, kind, cache) in [
        ("/", "text/html; charset=utf-8", "no-cache"),
        ("/app.css", "text/css", "no-cache"),
        ("/app.js", "text/javascript", "no-cache"),
        ("/paint.js", "text/javascript", "no-cache"),
        ("/worker.js", "text/javascript", "no-cache"),
        ("/app.webmanifest", "application/manifest+json", "no-cache"),
        ("/favicon.ico", "image/x-icon", "no-cache"),
        ("/icon.png", "image/png", "no-cache"),
        ("/icon-192.png", "image/png", "no-cache"),
        ("/icon-large.png", "image/png", "no-cache"),
        ("/remote/runs", "application/json", "no-store"),
    ] {
        let response = phone.get(path).await;
        let header = |name| response.headers()[name].to_str().unwrap();
        assert_eq!(
            (header("content-type"), header("cache-control")),
            (kind, cache),
            "{path}"
        );
        let policy = header("content-security-policy");
        assert!(policy.starts_with("default-src 'none';"), "{path}");
        assert!(!policy.contains("unsafe") && !policy.contains("http"));
        assert!(policy.contains("frame-ancestors 'none'"));
        assert_eq!(header("x-content-type-options"), "nosniff");
        assert_eq!(header("referrer-policy"), "no-referrer");
    }
    // Which would run nothing that is written into it.
    let html = phone.get("/").await.text().await.unwrap();
    for inline in ["<style", "style=", "onclick", "<script>", "{build}"] {
        assert!(!html.contains(inline), "{inline}");
    }
    // All that it is made of is there, and kept for when the place is away.
    let worker = phone.get("/worker.js").await.text().await.unwrap();
    let app = phone.get("/app.js").await.text().await.unwrap();
    let later = app.split("import(`.").skip(1).map(|part| (part, '`'));
    let at_first = html.split("=\"/").skip(1).map(|part| (part, '"'));
    let parts = at_first.chain(later);
    let parts: Vec<String> = parts
        .map(|(part, end)| part.split(end).next().unwrap())
        .map(|part| format!("/{}", part.trim_start_matches('/')))
        .collect();
    assert!(parts.iter().any(|part| part == "/paint.js"), "{parts:?}");
    for part in parts {
        assert_eq!(phone.get(&part).await.status(), StatusCode::OK, "{part}");
        assert!(worker.contains(&format!("`{part}`")), "{part}");
    }
}

#[tokio::test]
async fn the_page_is_loaded_again_only_once_it_changed() {
    let (memory, _did) = Memory::new();
    let url = memory.serve(0).await;
    let phone = Phone::new(&url);
    let ask = |path: &str, tag: &HeaderValue| {
        let ask = phone.ask("GET", path).header("if-none-match", tag);
        ask.header("accept-encoding", "gzip, br").send()
    };
    let whole = phone.get("/app.js").await;
    let tag = whole.headers()["etag"].clone();
    assert!(!whole.headers().contains_key("content-encoding"));
    let whole = whole.bytes().await.unwrap();

    let same = ask("/app.js", &tag).await.unwrap();
    assert_eq!(same.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(same.headers()["cache-control"], "no-cache");
    assert!(same.bytes().await.unwrap().is_empty());

    // That of another file, or of an older one, is not it.
    let small = ask("/app.css", &tag).await.unwrap();
    assert_eq!(small.status(), StatusCode::OK);
    assert_eq!(small.headers()["content-encoding"], "gzip");
    let small = ask("/app.js", &HeaderValue::from_static("W/\"old\""));
    let small = small.await.unwrap().bytes().await.unwrap();
    assert!(small.starts_with(&[0x1f, 0x8b]) && small.len() < whole.len() / 2);
    let image = ask("/icon.png", &tag).await.unwrap();
    assert!(!image.headers().contains_key("content-encoding"));
}

#[tokio::test]
async fn a_phone_sees_the_runs_as_they_change() {
    let (memory, _did) = Memory::new();
    memory.add(run("a"), vec![]);
    memory.is_of("Alex");
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let mut runs = phone.follow("/remote/runs").await;
    let first = runs.next().await.unwrap();
    assert_eq!(first["place"], "Sample Mac");
    assert_eq!(first["user"], "Alex");
    assert_eq!(
        first["runs"][0],
        json!({"id": "a", "title": "Run a", "project": "calculator", "folder": "~/calculator",
               "status": "running", "asks": false, "unread": false, "says": null,
               "words": "working", "model": "gpt-test", "effort": "medium",
               "updated_at": 1_800_000_000_000_i64})
    );
    // The page can tell that there is a newer one of it.
    let html = phone.get("/").await.text().await.unwrap();
    let build = first["page"].as_str().unwrap();
    assert!(html.contains(&format!("<meta name=\"build\" content=\"{build}\" />")));

    // A run at work saves something all the time, which shows by the minute.
    memory.set("a", |run| run.updated_at += 30_000);
    tokio::time::sleep(Duration::from_millis(50)).await;
    memory.set("a", |run| run.asks = true);
    let next = runs.next().await.unwrap();
    assert_eq!(next["runs"][0]["words"], "needs your answer");
    assert_eq!(next["runs"][0]["updated_at"], 1_800_000_000_000_i64);
    let news = json!([{"run": "a", "text": "Needs your answer."}]);
    assert_eq!((&first["news"], &next["news"]), (&json!([]), &news));

    // Nothing in a title may hide or reorder what is around it. Only what is
    // new is sent.
    memory.add(
        Run {
            title: "x\u{202e}y".into(),
            ..run("b")
        },
        vec![],
    );
    let next = runs.next().await.unwrap();
    assert_eq!(next["runs"].as_array().unwrap().len(), 1);
    assert_eq!(next["runs"][0]["title"], "x\\u{202e}y");
    assert_eq!((&next["place"], &next["gone"]), (&Value::Null, &json!([])));
    memory.save("b", reply("", vec![shell("x", "make")]));
    let next = runs.next().await.unwrap();
    assert_eq!(next["runs"][0]["says"], "Running make");
    assert_eq!(next["news"], json!([]));
    memory.delete("a");
    let next = runs.next().await.unwrap();
    assert_eq!((&next["runs"], &next["gone"]), (&json!([]), &json!(["a"])));
}

#[tokio::test]
async fn a_phone_follows_a_run_and_steers_it() {
    let (memory, mut did) = Memory::new();
    memory.add(run("a"), vec![Event::user("Ship it")]);
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let mut lines = phone.follow("/remote/runs/a").await;
    let first = lines.next().await.unwrap();
    assert_eq!(first["run"]["title"], "Run a");
    assert_eq!(
        first["rows"],
        json!({"at": 0, "now": [{"is": "said", "text": "Ship it", "images": [], "at": null}]})
    );
    assert_eq!(first["waiting"], json!([]));
    assert_eq!(first["now"], json!({"since": null, "says": null}));

    memory.live("a", "On *it*");
    let live = lines.next().await.unwrap();
    assert_eq!(
        live,
        json!({"live": {"at": 0, "now": ["<p>On <em>it</em></p>"]}})
    );
    memory.save("a", reply("On *it*", vec![shell("x", "make deploy")]));
    memory.save("a", asked("x", "make deploy"));
    memory.set("a", |run| run.status = Status::Asking);
    let asks = lines
        .until(|line| line["rows"]["now"][1]["is"] == "asked")
        .await;
    assert_eq!(asks["rows"]["now"][1]["scope"], "make deploy");
    assert!(!asks.to_string().contains("for the provider alone"));

    // An answer goes to the question it was given for, and to no other.
    let answer = |event, yes| {
        let answer = json!({"event": event, "yes": yes});
        phone.post("/remote/runs/a/answer", answer)
    };
    assert_eq!(answer(2, true).await.status(), StatusCode::CONFLICT);
    assert_eq!(answer(3, true).await.status(), StatusCode::OK);
    let text = json!({"text": "Then tell me"});
    let sent = phone.post("/remote/runs/a/messages", text).await;
    assert_eq!(sent.status(), StatusCode::OK);
    for chosen in [json!({"model": "gpt-other"}), json!({"effort": "low"})] {
        let chosen = phone.post("/remote/runs/a/model", chosen).await;
        assert_eq!(chosen.status(), StatusCode::OK);
    }
    let stopped = phone.ask("POST", "/remote/runs/a/stop").send().await;
    assert_eq!(stopped.unwrap().status(), StatusCode::OK);
    for expected in [
        Did::Answer(3, true),
        Did::Send("Then tell me".into()),
        Did::Choose(Some("gpt-other".into()), None),
        Did::Choose(None, Some("low".into())),
        Did::Stop,
    ] {
        assert_eq!(did.recv().await.unwrap(), ("a".into(), expected));
    }

    memory.think("a", "**Reading the log**\n\nIt says");
    let thinks = lines.until(|line| !line["now"].is_null()).await;
    assert_eq!(thinks["now"]["says"], "Reading the log");

    memory.wait("a", vec!["Then tell me".into()]);
    let waits = lines.until(|line| !line["waiting"].is_null()).await;
    assert_eq!(waits["waiting"], json!(["Then tell me"]));
    let hurried = phone.post("/remote/runs/a/hurry", json!({})).await;
    assert_eq!(hurried.status(), StatusCode::OK);
    let back = json!({"at": 0, "text": "Then tell me"});
    let unsend = || phone.post("/remote/runs/a/unsend", back.clone());
    assert_eq!(read(unsend().await).await, json!({"text": "Then tell me"}));
    let (status, why) = wrong(unsend().await).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(why, "The agent has read this already.");
    let named = phone.post("/remote/runs/a/name", json!({"name": "Ship"}));
    assert_eq!(named.await.status(), StatusCode::OK);
    let unsent = || Did::Unsend(0, "Then tell me".into());
    for expected in [Did::ReadNow, unsent(), unsent(), Did::Rename("Ship".into())] {
        assert_eq!(did.recv().await.unwrap(), ("a".into(), expected));
    }
    memory.delete("a");
    while lines.next().await.is_some() {}
    let gone = phone.get("/remote/runs/a").await;
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);
}

fn result(id: &str, status: ToolStatus, output: &str) -> Event {
    Event::ToolResult {
        call_id: id.into(),
        status,
        output: output.into(),
        images: Vec::new(),
        subagent: None,
        page: None,
    }
}

fn of_subagent(id: &str, event: Event, from: Sender) -> Event {
    Event::Subagent {
        call_id: id.into(),
        event: Box::new(event),
        from,
    }
}

#[tokio::test]
async fn a_phone_follows_a_subagent_and_steers_it() {
    let (memory, mut did) = Memory::new();
    let arguments = json!({"description": "find the bug", "task": "Look for it."});
    let mut started = result("h", ToolStatus::Running, "Started.");
    if let Event::ToolResult { subagent, .. } = &mut started {
        *subagent = Some(Choice {
            model: "claude-test".into(),
            effort: Some("high".into()),
        });
    }
    let events = vec![
        Event::user("Go"),
        reply("", vec![call("h", subagents::TOOL, arguments)]),
        started,
        of_subagent("h", Event::user("Look for it."), Sender::Itself),
        of_subagent("h", reply("", vec![shell("x", "make")]), Sender::Itself),
    ];
    let timed = (1..)
        .zip(events)
        .map(|(at, event)| (event, Some(at * 1000)));
    memory.add_timed(run("a"), timed.collect());
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    // The run says how each stands, and each has an address of its own.
    let mut whole = phone.follow("/remote/runs/a").await;
    let listed = whole.next().await.unwrap()["subagents"].take();
    assert_eq!(
        listed,
        json!([{"id": "2.0", "name": "Find the bug", "how": "working", "told": "Running",
                "code": "make", "since": 4000, "took": null, "steps": 1, "tokens": 0,
                "model": "claude-test", "effort": "high", "when": "now"}])
    );
    let base = "/remote/runs/a/subagents/2.0";
    let mut lines = phone.follow(base).await;
    let first = lines.next().await.unwrap();
    assert_eq!(first["run"]["title"], "Run a");
    assert_eq!(first["subagents"], listed);
    let task = json!({"is": "task", "text": "Look for it.", "first": true});
    assert_eq!(first["rows"]["now"][0], task);
    assert_eq!(first["rows"]["now"][1]["what"], "make");
    let step = &first["rows"]["now"][1]["id"];
    assert_eq!(step, "5.0");

    let act = async |what: &str, how: Value| {
        let done = phone.post(&format!("{base}/{what}"), how).await;
        assert_eq!(done.status(), StatusCode::OK, "{what}");
    };
    act("messages", json!({"text": "Be quick"})).await;
    let told = of_subagent("h", Event::user("Be quick"), Sender::User);
    memory.save("a", told);
    memory.save(
        "a",
        of_subagent("h", result("x", ToolStatus::Ok, "ok"), Sender::Itself),
    );
    let said = |line: &Value| {
        let rows = line["rows"]["now"].as_array().into_iter().flatten();
        rows.into_iter().any(|row| row["text"] == "Be quick")
    };
    lines.until(said).await;
    let opened = read(phone.get("/remote/runs/a/calls/5.0").await).await;
    assert_eq!(opened["output"], "ok");

    act("name", json!({"name": "Sherlock"})).await;
    let named = |line: &Value| line["subagents"][0]["name"] == "Sherlock";
    lines.until(named).await;
    whole.until(named).await;
    act("stop", json!({})).await;
    for expected in [
        Did::Tell("h".into(), "Be quick".into()),
        Did::RenameSubagent("h".into(), "Sherlock".into()),
        Did::StopSubagent("h".into()),
    ] {
        assert_eq!(did.recv().await.unwrap(), ("a".into(), expected));
    }
    for wrong in ["1", "2.1", "5.0", "h", "2.0/x"] {
        let path = format!("/remote/runs/a/subagents/{wrong}");
        assert_eq!(phone.get(&path).await.status(), StatusCode::NOT_FOUND);
    }
    let nobody = json!({"text": "Hello?"});
    let nobody = phone.post("/remote/runs/a/subagents/5.0/messages", nobody);
    assert_eq!(nobody.await.status(), StatusCode::NOT_FOUND);
    assert!(did.try_recv().is_err());
}

#[tokio::test]
async fn what_a_command_prints_comes_as_it_does() {
    let (memory, mut did) = Memory::new();
    let left = "one\n[still running, session_id 7]";
    let events = vec![
        reply("", vec![shell("x", "npm run dev"), shell("y", "ls")]),
        result("x", ToolStatus::Running, left),
        result("y", ToolStatus::Ok, "a"),
    ];
    memory.add(run("a"), events);
    memory.set("a", |run| run.commands = vec!["npm run dev".into()]);
    memory.prints("a", "x", "\u{1b}[32mone\u{1b}[0m");
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let mut lines = phone.follow("/remote/runs/a/commands/1.0").await;
    let first = lines.next().await.unwrap();
    assert_eq!(
        first["command"],
        json!({"id": "1.0", "name": null, "line": "npm run dev", "command": "npm run dev",
               "how": "working", "told": "Running", "since": null, "took": null, "by": null,
               "when": "now"})
    );
    assert_eq!(
        (&first["more"], &first["seen"]),
        (&json!("one"), &json!(false))
    );
    memory.prints("a", "x", "one\ntwo");
    let next = json!({"drop": 0, "keep": 3, "more": "\ntwo", "seen": false});
    assert_eq!(lines.next().await.unwrap(), next);

    let stopped = phone.post("/remote/runs/a/commands/1.0/stop", json!({}));
    assert_eq!(stopped.await.status(), StatusCode::OK);
    let stopped = ("a".into(), Did::StopCommand(7));
    assert_eq!(did.recv().await.unwrap(), stopped);
    // Its last words come along with how it ended.
    memory.prints("a", "x", "one\ntwo\nbye");
    memory.set("a", |run| run.commands.clear());
    let ended = Event::CommandEnded {
        command: "npm run dev".into(),
        status: ToolStatus::Error,
        how: "stopped by the user".into(),
        text: "It ended:\n[session_id 7 is over: stopped by the user]\nGo on.".into(),
    };
    memory.save("a", ended);
    let mut printed = String::from("one\ntwo");
    let last = lines
        .until(|line| {
            printed.push_str(line["more"].as_str().unwrap());
            line["command"]["how"] == "ended" && line["command"]["told"] != "Ended"
        })
        .await;
    assert_eq!(last["command"]["told"], "Stopped by you");
    assert_eq!(printed, "one\ntwo\nbye");
    for wrong in ["1.1", "1.2", "2", "x"] {
        let path = format!("/remote/runs/a/commands/{wrong}");
        assert_eq!(phone.get(&path).await.status(), StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn a_message_can_be_undone_as_the_user_was_shown_it() {
    let (memory, mut did) = Memory::new();
    let events = vec![
        Event::user("One"),
        reply("1", vec![]),
        Event::user("Two"),
        reply("2", vec![]),
    ];
    memory.add(run("a"), events);
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let mut lines = phone.follow("/remote/runs/a").await;
    let undoing = read(phone.get("/remote/runs/a/undo").await).await;
    assert_eq!(undoing["from"], 3);
    assert!(undoing["about"].as_str().unwrap().contains("comes back"));
    let undo = |from: i64| phone.post("/remote/runs/a/undo", json!({ "from": from }));
    assert_eq!(undo(1).await.status(), StatusCode::CONFLICT);
    assert_eq!(read(undo(3).await).await, json!({"text": "Two"}));
    let last = |line: &Value| Some(line["rows"]["now"].as_array()?.last()?["is"].clone());
    lines
        .until(|line| last(line) == Some(json!("undone")))
        .await;
    let redone = read(phone.post("/remote/runs/a/redo", json!({})).await).await;
    assert!(redone["told"].as_str().unwrap().contains("src/main.rs"));
    lines.until(|line| last(line) == Some(json!("reply"))).await;
    for expected in [Did::Undo(3), Did::Redo] {
        assert_eq!(did.recv().await.unwrap(), ("a".into(), expected));
    }
}

#[tokio::test]
async fn projects_and_automations_are_there_to_look_at_and_to_run() {
    let (memory, mut did) = Memory::new();
    let project = Project {
        id: "p".into(),
        name: "Calculator".into(),
        folders: vec!["~/calculator".into()],
        runs: vec!["a".into()],
        coordinator: Some("c".into()),
        brief: "It adds.".into(),
        decisions: vec![Decision {
            text: "No floats".into(),
            run: Some("a".into()),
        }],
        pins: vec![Pin {
            to: "docs/plan.md".into(),
            name: Some("The plan".into()),
        }],
    };
    let id = "0198c0de-0000-7000-8000-000000000001";
    let automation = Automation {
        id: id.into(),
        version: 2,
        name: "Nightly tests".into(),
        prompt: "Run the tests".into(),
        every: "Weekdays at 09:00".into(),
        folder: Some("~/calculator".into()),
        copy: true,
        model: "gpt-test".into(),
        effort: None,
        next_at: Some(1_800_000_000_000),
        rests: false,
        problem: None,
        recent: vec![Occurrence {
            run: "a".into(),
            at: 1_700_000_000_000,
            manual: false,
        }],
    };
    memory.keep(vec![project], vec![automation]);
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let projects = read(phone.get("/remote/projects").await).await;
    assert_eq!(
        projects["projects"][0],
        json!({"id": "p", "name": "Calculator", "folders": ["~/calculator"], "runs": ["a"],
               "coordinator": "c", "brief": "It adds.",
               "decisions": [{"text": "No floats", "run": "a"}],
               "pins": [{"to": "docs/plan.md", "name": "The plan"}]})
    );
    let automations = read(phone.get("/remote/automations").await).await;
    let shown = &automations["automations"][0];
    assert_eq!(shown["every"], "Weekdays at 09:00");
    assert_eq!(
        shown["recent"][0],
        json!({"run": "a", "at": 1_700_000_000_000_i64, "manual": false})
    );

    let path = format!("/remote/automations/{id}");
    let act =
        |version: i64, what: Value| phone.post(&path, json!({ "version": version, "what": what }));
    let run = "0198c0de-0000-7000-8000-000000000002";
    for what in [json!({ "run": run }), json!("pause"), json!("resume")] {
        assert_eq!(act(2, what).await.status(), StatusCode::OK);
    }
    // Only as they were shown it, and nothing else that can be done to one.
    assert_eq!(act(1, json!("pause")).await.status(), StatusCode::CONFLICT);
    for wrong in [json!("delete"), json!({"run": "x"}), json!({"save": {}})] {
        assert_eq!(act(2, wrong).await.status(), StatusCode::BAD_REQUEST);
    }
    for expected in [
        Action::Run { run: run.into() },
        Action::Pause,
        Action::Resume,
    ] {
        let expected = (id.to_owned(), Did::Automate(expected));
        assert_eq!(did.recv().await.unwrap(), expected);
    }
    assert!(did.try_recv().is_err());
}

/// Let runs start in one folder, with a model from each subscription.
fn offer(memory: &Memory) {
    let models = Models {
        list: vec![
            model("gpt-test", "GPT Test", &["medium", "xhigh"], "medium"),
            model("claude-test", "Claude Test", &["high"], "high"),
            ModelChoice {
                id: "copilot/gpt-test".into(),
                name: "GPT Test (Copilot)".into(),
                ..ModelChoice::default()
            },
        ],
        model: "gpt-test".into(),
        effort: Some("xhigh".into()),
    };
    let folder = Folder {
        name: "calculator".into(),
        path: Some("~/calculator".into()),
        copies: true,
        copy: true,
        busy: false,
    };
    memory.offer(models, vec![folder, Folder::none()]);
}

#[tokio::test]
async fn a_phone_is_told_what_a_run_can_start_with() {
    let (memory, _did) = Memory::new();
    offer(&memory);
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let gpt = json!({
        "id": "gpt-test", "name": "GPT Test", "from": "ChatGPT",
        "levels": [{"id": "medium", "name": "Medium"}, {"id": "xhigh", "name": "Extra high"}],
        "usual": "medium", "own": "medium",
    });
    // What it does by itself is not known, so it is not said.
    let claude = json!({
        "id": "claude-test", "name": "Claude Test", "from": "Claude Code",
        "levels": [{"id": "high", "name": "High"}], "usual": null, "own": "high",
    });
    let copilot = json!({
        "id": "copilot/gpt-test", "name": "GPT Test (Copilot)", "from": "GitHub Copilot",
        "levels": [], "usual": null, "own": null,
    });
    assert_eq!(
        read(phone.get("/remote/models").await).await,
        json!({"models": [gpt, claude, copilot], "model": "gpt-test", "effort": "xhigh"})
    );
    assert_eq!(
        read(phone.get("/remote/folders").await).await,
        json!({"folders": [{"name": "calculator", "path": "~/calculator", "copies": true,
                            "copy": true, "busy": false},
                           {"name": "No folder", "path": null, "copies": false,
                            "copy": false, "busy": false}]})
    );
}

#[tokio::test]
async fn a_run_starts_once_even_if_its_phone_goes_away() {
    let (memory, mut did) = Memory::new();
    offer(&memory);
    memory.copying_takes(Duration::from_millis(400));
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let new = |id: &str, folder: Option<&str>| {
        json!({"id": id, "folder": folder, "copy": folder.is_some(), "model": "claude-test",
               "effort": null, "text": "Ship it"})
    };
    let started = |id: &str, folder: Option<&str>| {
        let new = NewRun {
            id: id.into(),
            folder: folder.map(Into::into),
            project: None,
            copy: folder.is_some(),
            model: "claude-test".into(),
            effort: None,
            prompt: "Ship it".into(),
        };
        Some((id.into(), Did::Start(new)))
    };
    let one = new("a", Some("~/calculator"));
    let locked = Duration::from_millis(100);
    let heard = tokio::time::timeout(locked, phone.post("/remote/runs", one.clone()));
    assert!(heard.await.is_err(), "it was locked before that");
    let limit = Duration::from_secs(5);
    let first = tokio::time::timeout(limit, did.recv()).await.unwrap();
    assert_eq!(first, started("a", Some("~/calculator")));

    let again = phone.post("/remote/runs", one).await;
    assert_eq!(again.status(), StatusCode::OK);
    let elsewhere = new("b", Some("/"));
    let elsewhere = phone.post("/remote/runs", elsewhere).await;
    assert_eq!(elsewhere.status(), StatusCode::FORBIDDEN);
    assert!(did.try_recv().is_err());

    let plain = phone.post("/remote/runs", new("c", None)).await;
    assert_eq!(plain.status(), StatusCode::OK);
    assert_eq!(did.recv().await, started("c", None));

    let mut of_project = new("d", None);
    of_project["project"] = json!("p");
    let of_project = phone.post("/remote/runs", of_project).await;
    assert_eq!(of_project.status(), StatusCode::OK);
    let Some((_, Did::Start(new))) = did.recv().await else {
        panic!("nothing was started");
    };
    assert_eq!((new.folder, new.project), (None, Some("p".into())));
}

#[tokio::test]
async fn images_and_comments_go_with_a_message() {
    let (memory, mut did) = Memory::new();
    memory.add(run("a"), vec![]);
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let send = |what: Value| phone.post("/remote/runs/a/messages", what);
    let icon = include_bytes!("../src/page/icon-large.png");
    let file = STANDARD.encode(icon);
    let comment = json!({"path": "src/lib.rs", "lines": {"from": {"is": 2}, "to": {"is": 3}},
                         "quoted": " a\n b", "text": "Why?"});
    let sent = json!({"text": "See", "images": [file, file], "comments": [comment]});
    let sent = send(sent).await;
    assert_eq!(sent.status(), StatusCode::OK);
    let (_, Did::Send(message)) = did.recv().await.unwrap() else {
        panic!("something else was done");
    };
    assert_eq!(message.images.len(), 2);
    assert_eq!(message.images[0].image.width, 512);
    assert!(
        message.text.contains("1. `src/lib.rs`, lines 2–3:"),
        "{}",
        message.text
    );
    assert!(message.text.ends_with("\n\nSee"), "{}", message.text);

    for (image, why) in [("AAAA", "PNG"), ("no base64!", "An image can’t be sent")] {
        let (status, said) = wrong(send(json!({"text": "x", "images": [image]})).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(said.contains(why), "{said}");
    }
    let long = "x".repeat(33 << 20);
    let too_much = send(json!({"text": long})).await;
    assert_eq!(too_much.status(), StatusCode::BAD_REQUEST);
    assert!(did.try_recv().is_err());
}

#[tokio::test]
async fn a_turn_that_is_over_opens_to_what_was_done_in_it() {
    let (memory, _did) = Memory::new();
    let done = |id: &str| Event::ToolResult {
        call_id: id.into(),
        status: ToolStatus::Ok,
        output: String::new(),
        images: Vec::new(),
        subagent: None,
        page: None,
    };
    let outcome = Outcome::Done;
    let events = [
        Event::user("Go"),
        reply("Let me see.", vec![shell("x", "ls")]),
        done("x"),
        reply("Two files.", vec![]),
        Event::Finished { outcome },
    ];
    let timed = (0..)
        .zip(events)
        .map(|(at, event)| (event, Some(at * 10_000)));
    memory.add_timed(run("a"), timed.collect());
    memory.set("a", |run| (run.status, run.unread) = (Status::Done, true));
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let rows = phone.follow("/remote/runs/a").await.next().await.unwrap()["rows"].take();
    let work = &rows["now"][1];
    assert_eq!(
        *work,
        json!({"is": "work", "id": "4", "took": 30_000, "did": "Ran 1 command", "failed": 0,
               "refused": 0})
    );
    let opened = read(phone.get("/remote/runs/a/turns/4").await).await;
    assert_eq!(opened["rows"][0]["html"], "<p>Let me see.</p>");
    assert_eq!(opened["rows"][1]["what"], "ls");
    assert_eq!(opened["rows"][1]["kind"], "run");
    let missing = phone.get("/remote/runs/a/turns/2").await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    // Looking at it is known at once on every device.
    let mut list = phone.follow("/remote/runs").await;
    assert_eq!(list.next().await.unwrap()["runs"][0]["unread"], true);
    let seen = phone.post("/remote/runs/a/seen", json!({})).await;
    assert_eq!(seen.status(), StatusCode::OK);
    assert_eq!(list.next().await.unwrap()["runs"][0]["unread"], false);
}

#[tokio::test]
async fn what_a_run_changed_can_be_read_and_sent_on() {
    let (memory, mut did) = Memory::new();
    memory.add(run("a"), vec![]);
    let file = |path: &str, patch: Option<String>| Changed {
        path: path.into(),
        lines: patch.as_ref().map(|_| (1, 0)),
        was: true,
        is: true,
        now: "abc".into(),
        others: false,
        patch,
    };
    let long = format!("@@ -1 +1 @@\n+{}\n", "x".repeat(100_000));
    let files = vec![
        file("a.rs", Some("@@ -1 +1 @@\n-a\n+\u{202e}b\n".into())),
        file("Cargo.lock", Some(long.clone())),
        file("icon.png", None),
    ];
    let shipping = Shipping {
        told: "On main, 1 commit not pushed to origin".into(),
        push: Some(ToPush {
            about: "Sends 1 commit on main".into(),
            branch: "main".into(),
            shown: "1a2b".into(),
        }),
        ..Shipping::default()
    };
    memory.worked("a", Changes { files }, shipping);
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let files = read(phone.get("/remote/runs/a/changes").await).await["files"].take();
    assert_eq!(
        files[0],
        json!({"path": "a.rs", "lines": [1, 0], "was": true, "is": true, "others": false,
               "diff": "@@ -1 +1 @@\n-a\n+\\u{202e}b\n", "long": false})
    );
    // What is long comes by itself.
    assert_eq!(
        (&files[1]["diff"], &files[1]["long"]),
        (&Value::Null, &json!(true))
    );
    let whole = read(phone.get("/remote/runs/a/changes/1").await).await;
    assert_eq!(
        (&whole["path"], &whole["diff"]),
        (&json!("Cargo.lock"), &json!(long))
    );
    assert_eq!(
        (&files[2]["lines"], &files[2]["long"]),
        (&Value::Null, &json!(false))
    );
    for none in ["3", "x"] {
        let none = phone.get(&format!("/remote/runs/a/changes/{none}")).await;
        assert_eq!(none.status(), StatusCode::NOT_FOUND);
    }

    let shipping = read(phone.get("/remote/runs/a/shipping").await).await;
    assert_eq!(shipping["told"], "On main, 1 commit not pushed to origin");
    assert_eq!(
        (&shipping["commit"], &shipping["pull"]),
        (&Value::Null, &Value::Null)
    );
    let commit = json!({"message": "Fix it", "branch": null, "files": ["a.rs"]});
    let committed = phone.post("/remote/runs/a/commit", commit).await;
    assert_eq!(committed.status(), StatusCode::OK);
    let shown = json!({"shown": shipping["push"]["shown"]});
    let pushed = phone.post("/remote/runs/a/push", shown).await;
    assert_eq!(pushed.status(), StatusCode::OK);
    let commit = Commit {
        message: "Fix it".into(),
        branch: None,
        files: vec!["a.rs".into()],
    };
    for expected in [Did::Commit(commit), Did::Push("1a2b".into())] {
        assert_eq!(did.recv().await.unwrap(), ("a".into(), expected));
    }
}

#[tokio::test]
async fn a_phone_shows_how_much_of_each_plan_is_used() {
    let (memory, _did) = Memory::new();
    let window = Window {
        minutes: Some(300),
        used_percent: 104.0,
        resets_at: Some(1_800_000_000),
    };
    let limits = Limits {
        windows: vec![window],
        reached: true,
        at: 0,
    };
    let left = Allowance {
        limits,
        why: Some("Your plan ended.".into()),
        ..Allowance::default()
    };
    let unknown = Error::new(Code::BadRequest, "No route to Claude.");
    memory.used(vec![
        (Provider::ChatGpt, Ok(left)),
        (Provider::Claude, Err(unknown)),
    ]);
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let plans = read(phone.get("/remote/usage").await).await["plans"].take();
    assert_eq!(
        plans[0],
        json!({"name": "ChatGPT", "reached": "Your plan ended.", "credits": null, "problem": null,
               "windows": [{"name": "5 hours", "used": 100.0,
                            "resets_at": 1_800_000_000_000_i64}]})
    );
    assert_eq!(plans[1]["problem"], "No route to Claude.");
}

#[tokio::test]
async fn a_phone_can_leave_by_itself() {
    let (memory, _did) = Memory::new();
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let left = phone.post("/remote/leave", json!({})).await;
    assert_eq!(left.status(), StatusCode::OK);
    let cookie = cookie(&left);
    assert!(cookie.starts_with("__Host-phone=; Path=/;"), "{cookie}");
    assert!(cookie.ends_with("Max-Age=0"), "{cookie}");
    assert!(memory.phones().is_empty());
    let runs = phone.get("/remote/runs").await;
    assert_eq!(runs.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_long_run_comes_from_its_end() {
    let (memory, _did) = Memory::new();
    let events = (0..300).map(|at| reply(&at.to_string(), vec![])).collect();
    memory.add(run("a"), events);
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let first = async |path: &str| {
        let rows = phone.follow(path).await.next().await.unwrap()["rows"].take();
        (rows["at"].clone(), rows["now"].as_array().unwrap().len())
    };
    assert_eq!(first("/remote/runs/a").await, (json!(240), 60));
    assert_eq!(first("/remote/runs/a?from=40").await, (json!(40), 260));
    let wrong = phone.get("/remote/runs/a?from=x").await;
    assert_eq!(wrong.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_step_and_an_image_can_be_looked_at() {
    let (memory, _did) = Memory::new();
    let image = memory.image();
    let looked = Event::ToolResult {
        call_id: "x".into(),
        status: ToolStatus::Ok,
        output: "two files".into(),
        images: vec![image.clone()],
        subagent: None,
        page: None,
    };
    memory.add(run("a"), vec![reply("", vec![shell("x", "ls")]), looked]);
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let opened = read(phone.get("/remote/runs/a/calls/1.0").await).await;
    assert_eq!(opened["output"], "two files");

    let path = format!("/remote/runs/a/images/{}", image.id);
    let shown = phone.get(&path).await;
    assert_eq!(shown.headers()["content-type"], "image/png");
    let cached = shown.headers()["cache-control"].to_str().unwrap();
    assert!(cached.starts_with("private"));
    assert_eq!(shown.bytes().await.unwrap().len() as u64, image.bytes);

    for missing in [
        "/remote/runs/a/calls/1.1",
        "/remote/runs/a/pages/1.0",
        "/remote/runs/a/images/x",
        "/remote/runs/b/calls/1.0",
        "/remote/runs/b/pages/1.0",
        "/remote/runs/b",
    ] {
        let (status, message) = wrong(phone.get(missing).await).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
        assert!(!message.is_empty());
    }
}

#[tokio::test]
async fn a_page_an_agent_made_opens_cut_off_from_all_else() {
    let (memory, _did) = Memory::new();
    let arguments = json!({"path": "/tmp/a.html", "title": "Sign-in screen"});
    let show = reply("", vec![call("x", "show_page", arguments)]);
    let page = "<h1>Größe</h1><script>fetch('/remote/runs')</script>";
    let showed = Event::ToolResult {
        call_id: "x".into(),
        status: ToolStatus::Ok,
        output: "The user can see it now.".into(),
        images: Vec::new(),
        subagent: None,
        page: Some(page.into()),
    };
    memory.add(run("a"), vec![show, showed]);
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let rows = phone.follow("/remote/runs/a").await.next().await.unwrap()["rows"].take();
    let row = &rows["now"][0];
    assert_eq!((&row["shows"], &row["id"]), (&json!(true), &json!("1.0")));
    assert!(
        !rows.to_string().contains("<h1>"),
        "it goes out once opened"
    );

    let opened = phone.get("/remote/runs/a/pages/1.0").await;
    assert_eq!(opened.status(), StatusCode::OK);
    let header = |name| opened.headers()[name].to_str().unwrap();
    assert_eq!(header("content-type"), "text/html; charset=utf-8");
    assert_eq!(header("cache-control"), "no-store");
    let policy = header("content-security-policy");
    let parts: Vec<&str> = policy.split("; ").collect();
    // It has no origin of its own, so not ours either, and reaches nothing.
    for part in [
        "default-src 'none'",
        "sandbox allow-scripts allow-forms",
        "form-action 'none'",
        "frame-ancestors 'self'",
    ] {
        assert!(parts.contains(&part), "{part}: {policy}");
    }
    for open in ["http", "'self';", "*", "connect-src", "frame-src"] {
        assert!(!policy.contains(open), "{open}: {policy}");
    }
    let html = opened.text().await.unwrap();
    assert!(html.starts_with("<!doctype html>"), "{html}");
    assert!(html.ends_with(page), "{html}");

    // Nothing else of ours can be shown in a frame, nor a frame show others.
    let ours = phone.get("/").await;
    let policy = ours.headers()["content-security-policy"].to_str().unwrap();
    assert!(policy.contains("frame-src 'self'"), "{policy}");
    assert!(policy.contains("frame-ancestors 'none'"), "{policy}");
}

#[tokio::test]
async fn a_phone_that_was_removed_hears_nothing_more() {
    let (memory, mut did) = Memory::new();
    memory.add(run("a"), vec![Event::user("Go")]);
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let other = Phone::paired(&memory, &url, "iPad").await;
    let mut browser = Browser::open().await;
    let on = json!({"to": browser.subscription()});
    phone.post("/remote/push", on).await;
    let mut open = [
        phone.follow("/remote/runs").await,
        phone.follow("/remote/runs/a").await,
    ];
    let mut others = other.follow("/remote/runs/a").await;
    for lines in open.iter_mut().chain([&mut others]) {
        lines.next().await.unwrap();
    }
    memory.remove("iPhone");
    for lines in &mut open {
        assert_eq!(lines.next().await, None);
    }
    for (method, path) in ROUTES {
        let response = phone.ask(method, path).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
    assert!(did.try_recv().is_err());
    memory.end("a", Status::Failed);
    browser.quiet().await;
    // The other one goes on.
    let outcome = Outcome::Stopped;
    memory.save("a", Event::Finished { outcome });
    let line = others.until(|line| !line["rows"].is_null()).await;
    assert_eq!(line["rows"]["now"][0]["text"], "Stopped");
}

/// Until all that watch the runs saw how they are.
async fn seen() {
    tokio::time::sleep(Duration::from_millis(50)).await;
}

#[tokio::test]
async fn a_phone_that_asks_for_it_is_notified() {
    let (memory, _did) = Memory::new();
    for id in ["a", "b", "c-d"] {
        memory.add(run(id), vec![]);
    }
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let mut browser = Browser::open().await;
    let on = json!({"to": browser.subscription(), "first": true});
    let on = phone.post("/remote/push", on).await;
    assert_eq!(on.status(), StatusCode::OK);
    let (_, hello) = browser.next().await;
    assert_eq!(hello["notification"]["title"], "Notifications are on");
    assert_eq!(hello["app_badge"], Value::Null, "it is about no run");
    assert_eq!(memory.notified(), ["iPhone"]);

    memory.save("a", reply("", vec![shell("x", "make deploy")]));
    memory.save("a", asked("x", "make deploy"));
    memory.set("a", |run| run.asks = true);
    let (headers, message) = browser.next().await;
    let expected = json!({
        "web_push": 8030,
        "notification": {
            "title": "Run a", "body": "Needs your answer. Wants to run make deploy",
            "navigate": format!("{PAGE}/#/a"), "tag": "a", "data": {"news": ["a"]},
            "mutable": true, "app_badge": "1",
        },
        "mutable": true, "app_badge": "1",
    });
    assert_eq!(message, expected);
    let key = read(phone.get("/remote/push").await).await["key"].take();
    let header = |name| headers[name].to_str().unwrap();
    let signed = header("authorization");
    assert!(signed.starts_with("vapid t="), "{signed}");
    assert!(signed.ends_with(&format!(", k={}", key.as_str().unwrap())));
    for (name, value) in [
        ("content-encoding", "aes128gcm"),
        ("topic", "a"),
        ("ttl", "86400"),
        ("urgency", "high"),
    ] {
        assert_eq!(header(name), value);
    }

    // It is not told again as its subagents are done, nor what the user did.
    memory.set("a", |run| run.status = Status::Asking);
    memory.set("b", |run| run.status = Status::Stopped);
    browser.quiet().await;
    memory.set("a", |run| (run.status, run.asks) = (Status::Running, false));
    browser.quiet().await;
    memory.save("a", reply("It is out.", vec![]));
    memory.end("a", Status::Done);
    let done = ("Run a".to_owned(), "Done. It is out.".to_owned());
    assert_eq!(browser.told().await, done);

    // Nor what they saw themselves.
    memory.see(true);
    memory.set("c-d", |run| run.asks = true);
    browser.quiet().await;
    memory.see(false);
    memory.set("c-d", |run| run.asks = false);
    seen().await;
    memory.end("c-d", Status::Limit);
    let (headers, message) = browser.next().await;
    assert_eq!(headers["topic"], "cd", "it takes no more than 32 letters");
    assert_eq!(message["app_badge"], "2");

    let off = phone.post("/remote/push", json!({"to": null})).await;
    assert_eq!(off.status(), StatusCode::OK);
    memory.set("b", |run| run.status = Status::Running);
    seen().await;
    memory.end("b", Status::Done);
    browser.quiet().await;
}

#[tokio::test]
async fn a_phone_is_told_what_its_user_wants_to_hear() {
    let (memory, _did) = Memory::new();
    for id in ["a", "b"] {
        memory.add(run(id), vec![reply("The key is wrong.", vec![])]);
    }
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let mut browser = Browser::open().await;
    let mut to = browser.subscription();
    to["wants"] = json!({"asks": true, "done": false, "failed": true, "says": false});
    let on = phone.post("/remote/push", json!({ "to": to })).await;
    assert_eq!(on.status(), StatusCode::OK);
    seen().await;
    memory.end("a", Status::Done);
    browser.quiet().await;
    memory.end("b", Status::Failed);
    let failed = ("Run b".to_owned(), "Failed.".to_owned());
    assert_eq!(browser.told().await, failed);
}

#[tokio::test]
async fn nobody_is_told_what_they_see_on_a_page() {
    let (memory, _did) = Memory::new();
    for id in ["a", "b", "c", "d"] {
        memory.add(run(id), vec![]);
    }
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let tablet = Phone::paired(&memory, &url, "iPad").await;
    let mut browser = Browser::open().await;
    let on = json!({"to": browser.subscription()});
    phone.post("/remote/push", on).await;
    let mut page = tablet.follow("/remote/runs").await;
    page.next().await.unwrap();

    let shown = async |run: &str, seen: bool| {
        let path = format!("/remote/runs/{run}/shown");
        let shown = tablet.post(&path, json!({ "seen": seen })).await;
        assert_eq!(shown.status(), StatusCode::OK);
    };
    // It is there before the user is.
    memory.end("a", Status::Done);
    assert_eq!(page.next().await.unwrap()["news"][0]["run"], "a");
    shown("a", false).await;
    browser.quiet().await;
    shown("a", true).await;
    // Or they have the run itself open.
    memory.set("b", |run| run.asks = true);
    page.next().await.unwrap();
    let saw = tablet.post("/remote/runs/b/seen", json!({})).await;
    assert_eq!(saw.status(), StatusCode::OK);
    // The next one is out of sight, as the tablet was locked.
    memory.end("c", Status::Done);
    assert_eq!(browser.told().await.0, "Run c", "and nothing of the others");
    drop(page);
    seen().await;
    memory.end("d", Status::Done);
    assert_eq!(browser.told().await.0, "Run d");

    // The browser gets the message before the sender records its receipt.
    tokio::time::timeout(Duration::from_secs(5), async {
        while memory.push().is_telling() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the push service acknowledged delivery");

    // Its notification was tapped or swiped away, unless it is on its way.
    let gone = async |there: Value| {
        let gone = phone.post("/remote/push/gone", json!({ "runs": there }));
        read(gone.await).await
    };
    let nothing = json!({"runs": [], "more": true});
    assert_eq!(gone(json!(["c"])).await, nothing);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let expected = json!({"runs": ["d"], "more": false});
    assert_eq!(gone(json!(["c"])).await, expected);
}

#[tokio::test]
async fn a_phone_is_told_once_that_is_possible_if_it_is_still_true() {
    let (memory, _did) = Memory::new();
    memory.add(run("a"), vec![]);
    memory.add(run("b"), vec![]);
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let mut browser = Browser::open().await;
    let on = json!({"to": browser.subscription()});
    phone.post("/remote/push", on).await;
    seen().await;

    browser.answers(503);
    memory.set("a", |run| run.asks = true);
    let asks = ("Run a".to_owned(), "Needs your answer.".to_owned());
    assert_eq!(browser.told().await, asks);
    browser.answers(429);
    assert_eq!(browser.told().await, asks);
    // It was answered, so that is over.
    memory.set("a", |run| run.asks = false);
    browser.answers(201);
    tokio::time::sleep(Duration::from_secs(4)).await;
    browser.quiet().await;

    // Or was read meanwhile.
    browser.answers(503);
    memory.end("b", Status::Done);
    browser.next().await;
    phone.post("/remote/runs/b/seen", json!({})).await;
    browser.answers(201);
    tokio::time::sleep(Duration::from_secs(3)).await;
    browser.quiet().await;

    // The user forbade it, which only the push service knows.
    browser.answers(410);
    memory.end("a", Status::Failed);
    browser.next().await;
    seen().await;
    assert!(memory.notified().is_empty());
    assert_eq!(memory.phones(), ["iPhone"], "it is still let in");
}

#[tokio::test]
async fn a_phone_hears_at_once_why_it_cannot_be_notified() {
    let (memory, _did) = Memory::new();
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let browser = Browser::open().await;
    let mut elsewhere = browser.subscription();
    elsewhere["endpoint"] = json!("https://example.test/phone");
    let mut broken = browser.subscription();
    broken["keys"]["p256dh"] = json!("AAAA");
    for (to, answers, status, why) in [
        (elsewhere, 201, StatusCode::BAD_REQUEST, "Safari, Chrome"),
        (broken, 201, StatusCode::BAD_REQUEST, "keys"),
        (
            browser.subscription(),
            403,
            StatusCode::INTERNAL_SERVER_ERROR,
            "BecauseISaySo",
        ),
        (
            browser.subscription(),
            500,
            StatusCode::SERVICE_UNAVAILABLE,
            "can’t be reached",
        ),
    ] {
        browser.answers(answers);
        let on = phone.post("/remote/push", json!({"to": to, "first": true}));
        let (said, message) = wrong(on.await).await;
        assert_eq!(said, status);
        assert!(message.contains(why), "{message}");
        assert!(memory.notified().is_empty());
    }
}
