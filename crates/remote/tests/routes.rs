//! What a phone's browser gets from a place over HTTP, and what it does not.

mod common;

use std::time::Duration;

use api::Status;
use common::browser::{Browser, PAGE};
use common::{Did, Memory, call, model, reply, run, shell};
use remote::{Folder, Models, NewRun, Run};
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode};
use runner_core::event::{Event, Outcome, ToolStatus};
use serde_json::{Value, json};

/// All that a phone needs a sign-in for.
const ROUTES: [(&str, &str); 14] = [
    ("GET", "/remote/runs"),
    ("GET", "/remote/runs/a"),
    ("GET", "/remote/runs/a/calls/1.0"),
    ("GET", "/remote/runs/a/pages/1.0"),
    ("GET", "/remote/runs/a/images/x"),
    ("GET", "/remote/models"),
    ("GET", "/remote/folders"),
    ("GET", "/remote/push"),
    ("POST", "/remote/push"),
    ("POST", "/remote/runs"),
    ("POST", "/remote/runs/a/model"),
    ("POST", "/remote/runs/a/messages"),
    ("POST", "/remote/runs/a/answer"),
    ("POST", "/remote/runs/a/stop"),
];

fn asked(id: &str, scope: &str) -> Event {
    Event::Asked {
        call_id: id.into(),
        tool: "shell".into(),
        scope: scope.into(),
        reason: "Run this command with your full permissions?".into(),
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
    async fn until(&mut self, is: impl Fn(&Value) -> bool) -> Value {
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
}

#[tokio::test]
async fn a_phone_sees_the_runs_as_they_change() {
    let (memory, _did) = Memory::new();
    memory.add(run("a"), vec![]);
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let mut runs = phone.follow("/remote/runs").await;
    let first = runs.next().await.unwrap();
    assert_eq!(first["place"], "Sample Mac");
    assert_eq!(
        first["runs"][0],
        json!({"id": "a", "title": "Run a", "project": "calculator", "folder": "~/calculator",
               "status": "running", "asks": false, "words": "working",
               "model": "gpt-test", "effort": "medium",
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

    // Nothing in a title may hide or reorder what is around it.
    memory.add(
        Run {
            title: "x\u{202e}y".into(),
            ..run("b")
        },
        vec![],
    );
    let next = runs.next().await.unwrap();
    assert_eq!(next["runs"][1]["title"], "x\\u{202e}y");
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
        json!({"at": 0, "now": [{"is": "said", "text": "Ship it", "images": []}]})
    );
    assert_eq!(first["waiting"], json!([]));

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

    memory.wait("a", &["Then tell me"]);
    let waits = lines.until(|line| !line["waiting"].is_null()).await;
    assert_eq!(waits["waiting"], json!(["Then tell me"]));
    memory.delete("a");
    while lines.next().await.is_some() {}
    let gone = phone.get("/remote/runs/a").await;
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);
}

/// Let runs start in one folder, with one of two models.
fn offer(memory: &Memory) {
    let models = Models {
        list: vec![
            model("gpt-test", "GPT Test", &["medium", "xhigh"], "medium"),
            model("claude-test", "Claude Test", &["high"], "high"),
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
    assert_eq!(
        read(phone.get("/remote/models").await).await,
        json!({"models": [gpt, claude], "model": "gpt-test", "effort": "xhigh"})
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
    let new = |id: &str, folder: Option<&str>| NewRun {
        id: id.into(),
        folder: folder.map(Into::into),
        copy: folder.is_some(),
        model: "claude-test".into(),
        effort: None,
        text: "Ship it".into(),
    };
    let one = new("a", Some("~/calculator"));
    let locked = Duration::from_millis(100);
    let heard = tokio::time::timeout(locked, phone.post("/remote/runs", json!(one)));
    assert!(heard.await.is_err(), "it was locked before that");
    let limit = Duration::from_secs(5);
    let started = tokio::time::timeout(limit, did.recv()).await.unwrap();
    assert_eq!(started, Some(("a".into(), Did::Start(one.clone()))));

    let again = phone.post("/remote/runs", json!(one)).await;
    assert_eq!(again.status(), StatusCode::OK);
    let elsewhere = json!(new("b", Some("/")));
    let elsewhere = phone.post("/remote/runs", elsewhere).await;
    assert_eq!(elsewhere.status(), StatusCode::FORBIDDEN);
    assert!(did.try_recv().is_err());

    let plain = new("c", None);
    let started = phone.post("/remote/runs", json!(plain)).await;
    assert_eq!(started.status(), StatusCode::OK);
    assert_eq!(did.recv().await, Some(("c".into(), Did::Start(plain))));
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
    memory.set("a", |run| run.status = Status::Failed);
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
    assert_eq!(browser.told().await.0, "Notifications are on");
    assert_eq!(memory.notified(), ["iPhone"]);

    memory.set("a", |run| run.asks = true);
    let (headers, message) = browser.next().await;
    let expected = json!({
        "web_push": 8030,
        "notification": {"title": "Run a", "body": "It needs your answer.",
                         "navigate": format!("{PAGE}/#/a"), "tag": "a"},
        "mutable": true,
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
    memory.set("a", |run| run.status = Status::Done);
    let done = ("Run a".to_owned(), "It is done.".to_owned());
    assert_eq!(browser.told().await, done);

    // Nor what they saw themselves.
    memory.see(true);
    memory.set("c-d", |run| run.asks = true);
    browser.quiet().await;
    memory.see(false);
    memory.set("c-d", |run| run.asks = false);
    seen().await;
    memory.set("c-d", |run| run.status = Status::Limit);
    let (headers, _) = browser.next().await;
    assert_eq!(headers["topic"], "cd", "it takes no more than 32 letters");

    let off = phone.post("/remote/push", json!({"to": null})).await;
    assert_eq!(off.status(), StatusCode::OK);
    memory.set("b", |run| run.status = Status::Running);
    seen().await;
    memory.set("b", |run| run.status = Status::Done);
    browser.quiet().await;
}

#[tokio::test]
async fn a_phone_is_told_once_that_is_possible_if_it_is_still_true() {
    let (memory, _did) = Memory::new();
    memory.add(run("a"), vec![]);
    let url = memory.serve(0).await;
    let phone = Phone::paired(&memory, &url, "iPhone").await;
    let mut browser = Browser::open().await;
    let on = json!({"to": browser.subscription()});
    phone.post("/remote/push", on).await;
    seen().await;

    browser.answers(503);
    memory.set("a", |run| run.asks = true);
    let asks = ("Run a".to_owned(), "It needs your answer.".to_owned());
    assert_eq!(browser.told().await, asks);
    browser.answers(429);
    assert_eq!(browser.told().await, asks);
    // It was answered, so that is over.
    memory.set("a", |run| run.asks = false);
    browser.answers(201);
    tokio::time::sleep(Duration::from_secs(4)).await;
    browser.quiet().await;

    // The user forbade it, which only the push service knows.
    browser.answers(410);
    memory.set("a", |run| run.status = Status::Failed);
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
