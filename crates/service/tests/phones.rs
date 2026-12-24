//! The user's phone, let in by the background process: what it sees of a run,
//! what it has the run do, which runs it starts, and until when. A script
//! stands in for Tailscale, and the phone asks the port that would lead it to.

#![cfg(unix)]

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Ask, Brain, Who, call, reply, runs, says, sign_in, types};
use reqwest::{Client, Method, Response, StatusCode};
use rig_core::http_client::DynHttpClient;
use rig_core::test_utils::{MockHttpResponse, SequencedHttpClient};
use runner_core::setup::Defaults;
use serde_json::{Value, json};
use service::Service;
use service::phones::{Door, Status};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

const LINGER: Duration = Duration::from_millis(400);
const WAIT: Duration = Duration::from_secs(20);
const NAME: &str = "my-mac.example.ts.net";
const ADDRESS: &str = "https://my-mac.example.ts.net:47319";

/// Notes what it is asked, and says what is in the file beside it.
const TAILSCALE: &str = r#"#!/bin/sh
[ "$TAILSCALE_BE_CLI" = 1 ] || exit 1
echo "$@" >> "$0.log"
[ "$1" != status ] || cat "$0.json"
"#;

/// A Mac with a data folder, Tailscale, and a background process for the runs,
/// which apps start as often as they need. The user's work is in `web`.
struct Mac {
    _root: TempDir,
    home: PathBuf,
    web: PathBuf,
    brain: Brain,
    door: Door,
    /// Each background process started, in order.
    started: Arc<Mutex<Vec<JoinHandle<anyhow::Result<()>>>>>,
}

impl Mac {
    fn new(answers: impl Fn(&Ask) -> MockHttpResponse + Send + Sync + 'static) -> Self {
        let root = tempfile::tempdir().unwrap();
        let [home, web] = ["home", "web"].map(|name| root.path().join(name));
        for folder in [&home, &web] {
            std::fs::create_dir(folder).unwrap();
        }
        sign_in(&home);
        let program = home.join("tailscale");
        std::fs::write(&program, TAILSCALE).unwrap();
        std::fs::set_permissions(&program, PermissionsExt::from_mode(0o755)).unwrap();
        // One that nothing listens on now.
        let free = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mac = Self {
            _root: root,
            home,
            web,
            brain: Brain::new(move |ask| (Duration::ZERO, answers(ask))),
            door: Door {
                port: free.local_addr().unwrap().port(),
                tailscale: vec![PathBuf::from("/nonexistent/tailscale"), program],
            },
            started: Arc::default(),
        };
        mac.tailscale_says(json!({"BackendState": "Running", "CertDomains": [NAME],
                                  "Self": {"DNSName": format!("{NAME}.")}}));
        mac
    }

    fn tailscale_says(&self, status: Value) {
        let file = self.home.join("tailscale.json");
        std::fs::write(file, status.to_string()).unwrap();
    }

    /// What Tailscale was asked, but for how it is.
    fn asked_tailscale(&self) -> Vec<String> {
        let log = std::fs::read_to_string(self.home.join("tailscale.log"));
        let log = log.unwrap_or_default();
        let asked = log.lines().filter(|line| !line.starts_with("status"));
        asked.map(str::to_owned).collect()
    }

    async fn app(&self) -> Service {
        let (home, brain) = (self.home.clone(), self.brain.clone());
        let (door, started) = (self.door.clone(), self.started.clone());
        let start = move || {
            let (home, door) = (home.clone(), door.clone());
            let http = DynHttpClient::new(brain.clone());
            let serving =
                async move { service::serve(&home, http, LINGER, |_, _| None, door).await };
            started.lock().unwrap().push(tokio::spawn(serving));
            Ok(())
        };
        // Its own model is never asked.
        let http = DynHttpClient::new(SequencedHttpClient::default());
        let app = Service::attach(&self.home, http, start);
        app.await.unwrap()
    }

    fn starts(&self) -> usize {
        self.started.lock().unwrap().len()
    }

    /// Wait until the background process started last has ended.
    async fn ended(&self) {
        let last = self.started.lock().unwrap().pop().expect("one started");
        let ended = timeout(WAIT, last).await;
        ended.expect("it ended").unwrap().unwrap();
    }

    /// End the background process, as a newer build of the app does.
    async fn retire(&self) {
        let socket = self.home.join("background.sock");
        let mut socket = UnixStream::connect(socket).await.unwrap();
        let hello = format!("{{\"do\":\"hello\",\"built\":{}}}\n", u64::MAX);
        socket.write_all(hello.as_bytes()).await.unwrap();
        self.ended().await;
    }

    /// A phone called `name` that opens `link`, or what it hears instead.
    async fn open(&self, link: &str, name: &str) -> Result<Phone, StatusCode> {
        let mut phone = Phone {
            http: Client::new(),
            url: format!("http://127.0.0.1:{}", self.door.port),
            cookie: String::new(),
        };
        let code = link.strip_prefix(&format!("{ADDRESS}/#pair=")).unwrap();
        let pair = json!({"code": code, "name": name});
        let let_in = phone.post("/remote/pair", pair).await;
        if let_in.status() != StatusCode::OK {
            return Err(let_in.status());
        }
        let cookie = let_in.headers()["set-cookie"].to_str().unwrap();
        phone.cookie = cookie.split(';').next().unwrap().to_owned();
        Ok(phone)
    }

    /// One that `app` lets in, with phones let in at all.
    async fn paired(&self, app: &Service, name: &str) -> Phone {
        app.switch_phones(true).await.unwrap();
        let link = app.pair_phone().await.unwrap().link;
        self.open(&link, name).await.unwrap()
    }
}

/// The web app, open in a phone's browser.
struct Phone {
    http: Client,
    url: String,
    cookie: String,
}

impl Phone {
    async fn ask(&self, method: Method, path: &str, body: String) -> reqwest::Result<Response> {
        let ask = self.http.request(method, format!("{}{path}", self.url));
        let ask = ask.header("sec-fetch-site", "same-origin");
        ask.header("cookie", &self.cookie).body(body).send().await
    }

    async fn get(&self, path: &str) -> Response {
        self.ask(Method::GET, path, String::new()).await.unwrap()
    }

    async fn post(&self, path: &str, what: Value) -> Response {
        self.ask(Method::POST, path, what.to_string())
            .await
            .unwrap()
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

async fn read(response: Response) -> Value {
    serde_json::from_str(&response.text().await.unwrap()).unwrap()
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
                while let Some((line, rest)) = self.rest.split_once('\n') {
                    let line = serde_json::from_str(line).ok();
                    self.rest = rest.to_owned();
                    if line.is_some() {
                        return line;
                    }
                }
                let more = self.response.chunk().await.ok().flatten()?;
                self.rest.push_str(std::str::from_utf8(&more).unwrap());
            }
        };
        timeout(WAIT, next).await.expect("a line")
    }

    /// What `find` finds first in one of the next ones.
    async fn until<T>(&mut self, find: impl Fn(&Value) -> Option<T>) -> T {
        loop {
            let line = self.next().await.expect("more lines");
            if let Some(found) = find(&line) {
                return found;
            }
        }
    }

    /// The next question.
    async fn asked(&mut self) -> Value {
        self.until(|line| rows(line).find(|row| row["is"] == "asked"))
            .await
    }
}

fn rows(line: &Value) -> impl Iterator<Item = Value> {
    let rows = line["rows"]["now"].as_array().cloned();
    rows.unwrap_or_default().into_iter()
}

fn names(status: &Status) -> Vec<&str> {
    status.phones.iter().map(|phone| &*phone.name).collect()
}

/// What `git` prints in `folder`.
fn git(folder: &Path, args: &str) -> String {
    let who = ["-c", "user.name=Someone", "-c", "user.email=me@example.com"];
    let mut git = Command::new("git");
    git.args(who).args(args.split_whitespace());
    let done = git.current_dir(folder).output().unwrap();
    assert!(done.status.success(), "git {args}: {done:?}");
    String::from_utf8(done.stdout).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_phone_follows_a_run_on_the_mac_and_steers_it() {
    let mac = Mac::new(|ask| match (&ask.who, ask.results) {
        // So the user is asked.
        (Who::Reviewer, _) => says("I cannot tell."),
        (_, 0) => reply(&[call(
            "c1",
            "change_setup",
            json!({"change": "remember", "text": "Use pnpm."}),
        )]),
        (_, 1) => reply(&[call(
            "c2",
            "shell",
            json!({"command": "echo ran | tee -a log", "justification": "May I?",
                   "sandbox_permissions": "require_escalated"}),
        )]),
        _ if ask.knows("Wait") => runs("c3", "sleep 60"),
        _ => types("All ", "done."),
    });
    let app = mac.app().await;
    let phone = mac.paired(&app, "iPhone").await;
    let run = app.create_run(&mac.web, "gpt-test", "Ship it");
    let run = run.await.unwrap();
    let mut list = phone.follow("/remote/runs").await;
    let listed = |line: &Value| Some(line["runs"][0].clone()).filter(|run| run["asks"] == true);
    let listed = list.until(listed).await;
    let expected = json!({
        "id": run.id, "title": "Ship it", "status": "asking", "asks": true,
        "words": "needs your answer", "project": "web", "folder": mac.web.to_str(),
        "model": "gpt-test", "effort": null, "updated_at": listed["updated_at"],
    });
    assert_eq!(listed, expected);

    let path = format!("/remote/runs/{}", run.id);
    let answer = async |question: &Value, yes: bool| {
        let answer = json!({"event": question["event"], "yes": yes});
        let response = phone.post(&format!("{path}/answer"), answer).await;
        (response.status(), read(response).await)
    };
    let mut lines = phone.follow(&path).await;
    // What only the app can allow can still be denied.
    let setup = lines.asked().await;
    let (status, why) = answer(&setup, true).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(why["message"], setup["only"]);
    assert_eq!(answer(&setup, false).await.0, StatusCode::OK);

    let command = lines.asked().await;
    assert_eq!(command["scope"], "echo ran | tee -a log");
    assert_eq!(command["agent"], "May I?");
    let log = mac.web.join("log");
    assert_eq!(answer(&setup, true).await.0, StatusCode::CONFLICT);
    assert!(!log.exists());
    assert_eq!(answer(&command, true).await.0, StatusCode::OK);
    let live = |line: &Value| Some(line["live"]["now"][0].as_str()?.to_owned());
    assert_eq!(lines.until(live).await, "<p>All</p>");
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "ran\n");
    assert_eq!(answer(&command, true).await.0, StatusCode::CONFLICT);
    mac.brain.goes_on.notify_one();
    lines
        .until(|line| rows(line).find(|row| row["html"] == "<p>All done.</p>"))
        .await;

    // One that comes later sees the same, and can look at each step.
    let whole = phone.follow(&path).await.next().await.unwrap();
    let kinds: Vec<Value> = rows(&whole).map(|row| row["is"].clone()).collect();
    assert_eq!(kinds, ["said", "call", "call", "reply"]);
    let step = rows(&whole).nth(2).unwrap()["id"].clone();
    let step = format!("{path}/calls/{}", step.as_str().unwrap());
    let opened = read(phone.get(&step).await).await;
    assert_eq!(opened["output"], "ran\n[exit status: 0]");

    let send = async |text: &str| {
        let text = json!({"text": text});
        phone.post(&format!("{path}/messages"), text).await
    };
    let empty = send(" ").await;
    assert_eq!(empty.status(), StatusCode::BAD_REQUEST);
    assert_eq!(read(empty).await["message"], "The message is empty.");
    assert_eq!(send("Wait").await.status(), StatusCode::OK);
    let sleeps = |row: &Value| row["what"] == "sleep 60" && row["state"] == "now";
    lines.until(|line| rows(line).find(sleeps)).await;
    let stopped = phone.post(&format!("{path}/stop"), json!({})).await;
    assert_eq!(stopped.status(), StatusCode::OK);
    let stopped = |line: &Value| (line["runs"][0]["status"] == "stopped").then_some(());
    list.until(stopped).await;

    let gone = phone.get("/remote/runs/none").await;
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_chooses_what_a_run_thinks_with() {
    let mac = Mac::new(|_| types("Hel", "lo."));
    let level = |effort: &str| json!({"effort": effort, "description": effort});
    let models = json!({"models": [
        {"slug": "gpt-test", "display_name": "Test", "visibility": "list",
         "supported_reasoning_levels": [level("low"), level("xhigh")],
         "default_reasoning_level": "low"},
        {"slug": "gpt-other", "display_name": "Other", "visibility": "list",
         "supported_reasoning_levels": [level("low"), level("medium")],
         "default_reasoning_level": "medium"},
    ]});
    let models = MockHttpResponse::success(models.to_string());
    *mac.brain.models.lock().unwrap() = SequencedHttpClient::new([models]);
    let app = mac.app().await;
    let chosen = Defaults {
        model: Some("gpt-test".into()),
        effort: Some("xhigh".into()),
    };
    app.set_defaults(&chosen).unwrap();
    let phone = mac.paired(&app, "iPhone").await;
    let offered = json!({
        "models": [
            {"id": "gpt-test", "name": "Test", "from": "ChatGPT", "usual": "low", "own": "low",
             "levels": [{"id": "low", "name": "Low"}, {"id": "xhigh", "name": "Extra high"}]},
            {"id": "gpt-other", "name": "Other", "from": "ChatGPT", "usual": "medium",
             "own": "medium",
             "levels": [{"id": "low", "name": "Low"}, {"id": "medium", "name": "Medium"}]},
        ],
        "model": "gpt-test", "effort": "xhigh",
    });
    assert_eq!(read(phone.get("/remote/models").await).await, offered);

    let run = app.create_run(&mac.web, "gpt-test", "Say hello");
    let run = run.await.unwrap();
    let path = format!("/remote/runs/{}", run.id);
    let mut list = phone.follow("/remote/runs").await;
    let is = |status: &'static str| {
        move |line: &Value| (line["runs"][0]["status"] == status).then_some(())
    };
    mac.brain.goes_on.notify_one();
    list.until(is("done")).await;
    // Each choice counts from the next turn on. One that the model does not
    // have gives way to the model's own.
    for (choice, model, effort) in [
        (json!({"model": "gpt-other"}), "gpt-other", "medium"),
        (json!({"effort": "low"}), "gpt-other", "low"),
        (json!({"model": "gpt-test"}), "gpt-test", "low"),
        (
            json!({"model": "gpt-other", "effort": "medium"}),
            "gpt-other",
            "medium",
        ),
    ] {
        let chosen = phone.post(&format!("{path}/model"), choice).await;
        assert_eq!(chosen.status(), StatusCode::OK);
        list.until(|line| {
            let run = &line["runs"][0];
            (run["model"] == model && run["effort"] == effort).then_some(())
        })
        .await;
        let again = json!({"text": "Again"});
        let sent = phone.post(&format!("{path}/messages"), again).await;
        assert_eq!(sent.status(), StatusCode::OK);
        list.until(is("running")).await;
        mac.brain.goes_on.notify_one();
        list.until(is("done")).await;
        let asked = mac.brain.asked.lock().unwrap().last().unwrap().body.clone();
        assert_eq!(asked["model"], model);
        assert_eq!(asked["reasoning"]["effort"], effort);
    }
    let nothing = phone.post(&format!("{path}/model"), json!({})).await;
    assert_eq!(nothing.status(), StatusCode::BAD_REQUEST);

    std::fs::remove_file(mac.home.join("chatgpt.json")).unwrap();
    let signed_out = phone.get("/remote/models").await;
    assert_eq!(signed_out.status(), StatusCode::CONFLICT);
    let why = read(signed_out).await["message"].clone();
    assert!(why.as_str().unwrap().starts_with("Sign in to"), "{why}");
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_phone_starts_runs_where_others_worked_before() {
    let mac = Mac::new(|ask| match ask.results {
        _ if ask.knows("Look around") => types("Look", "ed."),
        0 => runs("c1", "echo new > new.txt"),
        _ => says("Done."),
    });
    let app = mac.app().await;
    let phone = mac.paired(&app, "iPhone").await;
    let folders = async || read(phone.get("/remote/folders").await).await["folders"].clone();
    let new = |copy: bool| {
        json!({"id": Uuid::now_v7().to_string(), "folder": mac.web, "copy": copy,
               "model": "gpt-test", "effort": "high", "text": "Make a file"})
    };
    let start = async |new: &Value| {
        let started = phone.post("/remote/runs", new.clone()).await;
        (started.status(), read(started).await)
    };
    assert_eq!(folders().await, json!([]));
    let (status, why) = start(&new(false)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let why = why["message"].as_str().unwrap();
    assert!(why.starts_with("No run worked in that folder"), "{why}");

    std::fs::write(mac.web.join("README.md"), "one\n").unwrap();
    for args in ["init -q", "add -A", "commit -qm one"] {
        git(&mac.web, args);
    }
    let looks = app.create_run(&mac.web, "gpt-test", "Look around");
    looks.await.unwrap();
    let folder = |copy: bool, busy: bool| {
        json!([{"name": "web", "path": mac.web, "copies": true,
                "copy": copy, "busy": busy}])
    };
    assert_eq!(folders().await, folder(false, true));
    let mut list = phone.follow("/remote/runs").await;
    mac.brain.goes_on.notify_one();
    let over = |line: &Value| {
        let runs = line["runs"].as_array().unwrap();
        runs.iter().all(|run| run["status"] == "done").then_some(())
    };
    list.until(over).await;
    assert_eq!(folders().await, folder(false, false));

    // Sent again, as when the answer was lost, it is the same run.
    let copied = new(true);
    let sent = tokio::join!(start(&copied), start(&copied));
    for (status, said) in [sent.0, sent.1, start(&copied).await] {
        assert_eq!(status, StatusCode::OK, "{said}");
    }
    let listed = async |list: &mut Lines, new: &Value| {
        let find = |line: &Value| {
            let runs = line["runs"].as_array().unwrap();
            let run = runs.iter().find(|run| run["id"] == new["id"]);
            run.filter(|run| run["status"] == "done").cloned()
        };
        list.until(find).await
    };
    let done = listed(&mut list, &copied).await;
    let made = PathBuf::from(done["folder"].as_str().unwrap());
    assert_ne!(made, mac.web);
    assert!(made.join("new.txt").exists());
    assert!(!mac.web.join("new.txt").exists());
    assert_eq!(git(&mac.web, "worktree list").lines().count(), 2);
    assert_eq!(folders().await, folder(true, false));

    let here = new(false);
    assert_eq!(start(&here).await.0, StatusCode::OK);
    let done = listed(&mut list, &here).await;
    assert_eq!(done["folder"], json!(mac.web));
    assert!(mac.web.join("new.txt").exists());
    assert_eq!(
        (&done["model"], &done["effort"]),
        (&here["model"], &here["effort"])
    );
    assert_eq!(folders().await, folder(false, false));
    // The app has them as it has its own.
    let runs = app.watch_runs().recv().await.unwrap();
    assert_eq!(runs.len(), 3);
    assert!(runs.iter().all(|run| run.folder() == mac.web));

    let mut wrong = new(false);
    wrong["id"] = json!("mine");
    assert_eq!(start(&wrong).await.0, StatusCode::BAD_REQUEST);
    std::fs::remove_dir_all(&mac.web).unwrap();
    assert_eq!(folders().await, json!([]));
    let (_, why) = start(&new(false)).await;
    let why = why["message"].as_str().unwrap();
    assert!(why.ends_with("web is not a folder"), "{why}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_lets_one_phone_in_once() {
    let mac = Mac::new(|_| says("Hello."));
    let app = mac.app().await;
    assert!(app.pair_phone().await.is_err(), "none are let in");
    let on = app.switch_phones(true).await.unwrap();
    assert_eq!(on.address.as_deref(), Some(ADDRESS));
    assert_eq!((on.on, on.problem, on.phones), (true, None, vec![]));
    let lead = format!(
        "serve --bg --yes --https=47319 http://127.0.0.1:{}",
        mac.door.port
    );
    assert_eq!(mac.asked_tailscale()[0], lead);

    let old = app.pair_phone().await.unwrap().link;
    let new = app.pair_phone().await.unwrap().link;
    let refused = Err(StatusCode::UNAUTHORIZED);
    for (link, name, expected) in [
        (&old, "A thief", refused),
        (&new, "iPhone", Ok(())),
        (&new, "A thief", refused),
    ] {
        assert_eq!(mac.open(link, name).await.map(drop), expected);
    }
    assert_eq!(names(&app.phones().await.unwrap()), ["iPhone"]);

    let cancelled = app.pair_phone().await.unwrap().link;
    app.cancel_pairing().await.unwrap();
    let late = mac.open(&cancelled, "A thief").await;
    assert_eq!(late.map(drop), refused);
}

#[tokio::test(flavor = "multi_thread")]
async fn phones_are_let_in_until_they_are_removed_or_it_is_off() {
    let mac = Mac::new(|_| says("Hello."));
    let app = mac.app().await;
    let phone = mac.paired(&app, "iPhone").await;
    let tablet = mac.paired(&app, "iPad").await;
    // The background process stays for them with no app open.
    drop(app);
    sleep(LINGER * 3).await;
    let app = mac.app().await;
    assert_eq!(mac.starts(), 1);

    let mut open = phone.follow("/remote/runs").await;
    let mut other = tablet.follow("/remote/runs").await;
    for lines in [&mut open, &mut other] {
        lines.next().await.unwrap();
    }
    let both = app.phones().await.unwrap();
    assert_eq!(names(&both), ["iPhone", "iPad"]);
    let left = app.remove_phone(&both.phones[0].id).await.unwrap();
    assert_eq!(names(&left), ["iPad"]);
    assert_eq!(open.next().await, None);
    let refused = phone.get("/remote/runs").await;
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);

    let off = app.switch_phones(false).await.unwrap();
    assert_eq!(names(&off), ["iPad"], "it stays paired");
    assert_eq!((off.on, off.address, off.problem), (false, None, None));
    assert_eq!(other.next().await, None);
    let page = tablet.ask(Method::GET, "/", String::new()).await;
    assert!(page.is_err(), "nothing listens any more");
    let asked = mac.asked_tailscale();
    assert!(asked.contains(&"serve --https=47319 off".to_owned()));
    drop(app);
    mac.ended().await;

    // The next process keeps it as it was, and lets phones in by itself.
    let app = mac.app().await;
    assert!(!app.phones().await.unwrap().on);
    app.switch_phones(true).await.unwrap();
    mac.retire().await;
    let app = mac.app().await;
    let runs = tablet.get("/remote/runs").await;
    assert_eq!(runs.status(), StatusCode::OK);
    let on = app.phones().await.unwrap();
    assert_eq!((on.on, on.address), (true, None), "nobody asked Tailscale");
    let on = app.check_phones().await.unwrap();
    assert_eq!(on.address.as_deref(), Some(ADDRESS));
}

#[tokio::test(flavor = "multi_thread")]
async fn what_keeps_phones_out_is_said() {
    let mac = Mac::new(|_| says("Hello."));
    let port = mac.door.port;
    let other = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let app = mac.app().await;
    let status = app.switch_phones(true).await.unwrap();
    let problem = status.problem.unwrap().text;
    assert!(problem.contains(&format!("port {port}")), "{problem}");
    assert!(app.pair_phone().await.is_err());
    // It goes on by itself once it can.
    drop(other);
    let free = async {
        while app.phones().await.unwrap().problem.is_some() {
            sleep(Duration::from_millis(50)).await;
        }
    };
    timeout(WAIT, free).await.expect("the port is free");
    assert!(app.pair_phone().await.is_ok());

    mac.tailscale_says(json!({"BackendState": "NeedsLogin", "CertDomains": null}));
    let status = app.check_phones().await.unwrap();
    let problem = status.problem.unwrap().text;
    assert!(problem.starts_with("Sign in to Tailscale"), "{problem}");
    assert_eq!(status.address, None);

    std::fs::remove_file(mac.home.join("tailscale")).unwrap();
    let problem = app.check_phones().await.unwrap().problem.unwrap();
    assert!(problem.text.starts_with("Install Tailscale"));
    let link = problem.link.as_deref();
    assert_eq!(link, Some("https://tailscale.com/download/mac"));
}

/// The app was updated while runs were at work, and their process stays.
#[tokio::test]
async fn an_older_background_process_is_waited_for() {
    let home = tempfile::tempdir().unwrap();
    let old = UnixListener::bind(home.path().join("background.sock")).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = old.accept().await {
            let (read, mut write) = stream.into_split();
            let asked = BufReader::new(read).lines().next_line().await;
            let answer = match asked.unwrap().unwrap().contains("hello") {
                true => json!({"Ok": null}),
                false => json!({"Err": "The gratefulagents background process does not know that \
                                        request."}),
            };
            let answer = format!("{answer}\n");
            write.write_all(answer.as_bytes()).await.unwrap();
        }
    });
    let http = DynHttpClient::new(SequencedHttpClient::default());
    let app = Service::attach(home.path(), http, || Ok(())).await.unwrap();
    let why = app.phones().await.unwrap_err().to_string();
    assert!(why.contains("still at work"), "{why}");
}
