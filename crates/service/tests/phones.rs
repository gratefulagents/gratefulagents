//! The user's phone, let in by the background process: what it sees of a run and
//! of what goes on beside it, what it has those do, which runs it starts, what
//! it is notified of, and until when. Another user of the same Mac may let it in
//! too. A script stands in for Tailscale, and the phone asks the port that would
//! lead it to.

#![cfg(unix)]

#[path = "../../remote/tests/common/browser.rs"]
mod browser;
mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use api::automation::{Change, Spec, Target};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use browser::Browser;
use common::{Ask, Brain, Who, call, hands, reply, runs, says, sign_in, types};
use reqwest::{Client, Method, Response, StatusCode};
use rig_core::http_client::DynHttpClient;
use rig_core::test_utils::{MockHttpResponse, SequencedHttpClient};
use runner_core::project::{Notes, Organize, Workspace};
use runner_core::setup::Defaults;
use serde_json::{Value, json};
use service::Service;
use service::phones::{AtApp, Door, Status};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{OnceCell, Semaphore, SemaphorePermit};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

const LINGER: Duration = Duration::from_millis(400);
const WAIT: Duration = Duration::from_secs(20);
const NAME: &str = "my-mac.example.ts.net";

/// How many Macs there are at once. Each has dozens of files open, and macOS
/// lets a process have 256.
static TURNS: Semaphore = Semaphore::const_new(6);

/// Notes what it is asked, and says what is in the file beside it.
const TAILSCALE: &str = r#"#!/bin/sh
[ "$TAILSCALE_BE_CLI" = 1 ] || exit 1
echo "$@" >> "$0.log"
[ "$1" != status ] || cat "$0.json"
"#;

/// A port that nothing listens on now.
fn free() -> u16 {
    let free = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    free.local_addr().unwrap().port()
}

/// A Mac with a data folder, Tailscale, and a background process for the runs,
/// which apps start as often as they need, and which may hand over to the
/// next by itself. The user's work is in `web`.
struct Mac {
    _root: TempDir,
    home: PathBuf,
    web: PathBuf,
    brain: Brain,
    door: Door,
    /// Each background process started, in order.
    started: Arc<Mutex<Vec<JoinHandle<anyhow::Result<()>>>>>,
    /// How many handed over.
    handed: Arc<AtomicUsize>,
    turn: OnceCell<SemaphorePermit<'static>>,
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
        let mac = Self {
            _root: root,
            home,
            web,
            brain: Brain::new(move |ask| (Duration::ZERO, answers(ask))),
            door: Door {
                ports: vec![free()],
                tailscale: vec![PathBuf::from("/nonexistent/tailscale"), program],
                push: vec!["http://127.0.0.1:*".into()],
            },
            started: Arc::default(),
            handed: Arc::default(),
            turn: OnceCell::new(),
        };
        mac.tailscale_says(json!({"BackendState": "Running", "CertDomains": [NAME],
                                  "Self": {"DNSName": format!("{NAME}.")}}));
        mac
    }

    /// The same Mac, as another user has it who is signed in as well.
    fn other_user(&self) -> Self {
        let other = Self::new(|_| says("Hello."));
        Self {
            door: self.door.clone(),
            ..other
        }
    }

    /// Where phones find it through Tailscale, by the port it is at.
    fn address(&self, port: usize) -> String {
        format!("https://{NAME}:{}", self.door.ports[port])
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
        let turn = || async { TURNS.acquire().await.unwrap() };
        self.turn.get_or_init(turn).await;
        let (home, brain) = (self.home.clone(), self.brain.clone());
        let (door, started) = (self.door.clone(), self.started.clone());
        let handed = self.handed.clone();
        let start = move || {
            let (home, door) = (home.clone(), door.clone());
            let (brain, handed) = (brain.clone(), handed.clone());
            let serving = async move {
                let http = || DynHttpClient::new(brain.clone());
                while service::serve(&home, http(), LINGER, |_, _| None, door.clone()).await? {
                    handed.fetch_add(1, Ordering::Relaxed);
                }
                Ok(())
            };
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

    /// Have a newer build of the app come by, which is to take over.
    async fn update(&self) {
        let socket = self.home.join("background.sock");
        let mut socket = UnixStream::connect(socket).await.unwrap();
        let hello = format!("{{\"do\":\"hello\",\"built\":{}}}\n", u64::MAX);
        socket.write_all(hello.as_bytes()).await.unwrap();
        let answer = BufReader::new(socket).lines().next_line().await;
        assert_eq!(answer.unwrap().unwrap(), r#"{"Ok":null}"#);
    }

    /// Have that build put in place, as it is once it was opened.
    fn place_newer(&self) {
        let bin = self.home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let program = std::fs::File::create(bin.join("gratefulagents-background")).unwrap();
        let made = SystemTime::now() + Duration::from_secs(3600);
        program.set_modified(made).unwrap();
    }

    /// A phone called `name` that opens `link`, or what it hears instead.
    async fn open(&self, link: &str, name: &str) -> Result<Phone, StatusCode> {
        let at = link.strip_prefix(&format!("https://{NAME}:")).unwrap();
        let (port, code) = at.split_once("/#pair=").unwrap();
        let mut phone = Phone {
            http: Client::new(),
            url: format!("http://127.0.0.1:{port}"),
            cookie: String::new(),
        };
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

    /// Have it notified from now on, through the browser returned.
    async fn notified(&self) -> Browser {
        let mut browser = Browser::open().await;
        let on = json!({"to": browser.subscription(), "first": true});
        let on = self.post("/remote/push", on).await;
        assert_eq!(on.status(), StatusCode::OK);
        assert_eq!(browser.told().await.0, "Notifications are on");
        browser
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

/// The first of a run's `kind`, its subagents or commands, that is `how`.
fn one(kind: &'static str, how: &'static str) -> impl Fn(&Value) -> Option<Value> {
    move |line| {
        let mut all = line[kind].as_array()?.iter();
        all.find(|one| one["how"] == how).cloned()
    }
}

fn names(status: &Status) -> Vec<&str> {
    status.phones.iter().map(|phone| &*phone.name).collect()
}

/// Whether the run started last is at `status`.
fn is(status: &'static str) -> impl Fn(&Value) -> Option<()> {
    move |line| (line["runs"][0]["status"] == status).then_some(())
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
        "id": run.id, "title": "Ship it", "status": "asking", "asks": true, "unread": false,
        "words": "needs your answer", "says": "Wants to remember Use pnpm.", "project": "web",
        "folder": mac.web.to_str(), "model": "gpt-test", "effort": null,
        "updated_at": listed["updated_at"],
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

    // One that comes later sees what that came to, and can look at each step.
    let ended = |line: &Value| rows(line).find(|row| row["is"] == "work");
    let work = phone.follow(&path).await.until(ended).await;
    assert_eq!(
        (&work["did"], &work["refused"]),
        (&json!("Ran 1 command"), &json!(1))
    );
    let turn = format!("{path}/turns/{}", work["id"].as_str().unwrap());
    let turn = read(phone.get(&turn).await).await;
    let step = turn["rows"][1]["id"].as_str().unwrap().to_owned();
    let step = format!("{path}/calls/{step}");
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
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_phone_takes_back_a_message_or_has_it_read_now() {
    let mac = Mac::new(|ask| match ask.knows("See this") {
        false => runs("c1", "sleep 60"),
        true => says("I see it."),
    });
    let app = mac.app().await;
    let phone = mac.paired(&app, "iPhone").await;
    let run = app.create_run(&mac.web, "gpt-test", "Go");
    let path = format!("/remote/runs/{}", run.await.unwrap().id);
    let mut lines = phone.follow(&path).await;
    let sleeps = |row: &Value| row["what"] == "sleep 60" && row["state"] == "now";
    lines.until(|line| rows(line).find(sleeps)).await;
    let send = async |text: &str, images: &[&str]| {
        let message = json!({"text": text, "images": images});
        let sent = phone.post(&format!("{path}/messages"), message).await;
        assert_eq!(sent.status(), StatusCode::OK);
    };
    let waits = |line: &Value| Some(line["waiting"].clone()).filter(|waits| !waits.is_null());
    send("Later", &[]).await;
    assert_eq!(lines.until(waits).await, json!(["Later"]));
    let unsend = async || {
        let back = json!({"at": 0, "text": "Later"});
        let back = phone.post(&format!("{path}/unsend"), back).await;
        (back.status(), read(back).await)
    };
    assert_eq!(unsend().await, (StatusCode::OK, json!({"text": "Later"})));
    assert_eq!(lines.until(waits).await, json!([]));
    assert_eq!(unsend().await.0, StatusCode::CONFLICT);

    // A photo comes with this one, which is sent as the file that it is.
    let photo = include_bytes!("../../remote/src/page/icon-large.png");
    send("See this", &[&STANDARD.encode(photo)]).await;
    assert_eq!(lines.until(waits).await, json!(["See this [1 image]"]));
    let hurried = phone.post(&format!("{path}/hurry"), json!({})).await;
    assert_eq!(hurried.status(), StatusCode::OK);
    let sees = |row: &Value| row["html"] == "<p>I see it.</p>";
    lines.until(|line| rows(line).find(sees)).await;
    let whole = phone.follow(&path).await.next().await.unwrap();
    let said = rows(&whole)
        .filter(|row| row["is"] == "said")
        .nth(1)
        .unwrap();
    let image = said["images"][0]["id"].as_str().unwrap();
    let image = phone.get(&format!("{path}/images/{image}")).await;
    assert_eq!(image.headers()["content-type"], "image/png");
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_phone_follows_a_subagent_and_steers_it() {
    let mac = Mac::new(|ask| match &ask.who {
        Who::Subagent(_) if ask.knows("Look again") => runs("s1", "sleep 60"),
        Who::Subagent(_) => says("It is in `api`."),
        _ if ask.results == 0 => reply(&[hands("c1", "Find it")]),
        _ => says("It was found."),
    });
    let app = mac.app().await;
    let phone = mac.paired(&app, "iPhone").await;
    let run = app.create_run(&mac.web, "gpt-test", "Where is it?");
    let path = format!("/remote/runs/{}", run.await.unwrap().id);
    let mut lines = phone.follow(&path).await;
    let done = lines.until(one("subagents", "done")).await;
    assert_eq!(
        (&done["name"], &done["told"]),
        (&json!("Look into it"), &json!("It is in api."))
    );

    let its = format!("{path}/subagents/{}", done["id"].as_str().unwrap());
    let mut own = phone.follow(&its).await;
    let task = |line: &Value| rows(line).find(|row| row["is"] == "task");
    assert_eq!(own.until(task).await["text"], "Find it");

    // Its work is done, and it goes on with what the user says.
    let send = async |to: &str, what: Value| {
        let sent = phone.post(&format!("{its}/{to}"), what).await;
        sent.status()
    };
    let empty = send("messages", json!({"text": " "})).await;
    assert_eq!(empty, StatusCode::BAD_REQUEST);
    let told = send("messages", json!({"text": "Look again"})).await;
    assert_eq!(told, StatusCode::OK);
    let said = |row: &Value| row["is"] == "said" && row["text"] == "Look again";
    own.until(|line| rows(line).find(said)).await;
    let sleeps = |row: &Value| row["what"] == "sleep 60" && row["state"] == "now";
    own.until(|line| rows(line).find(sleeps)).await;

    let named = send("name", json!({"name": "Scout"})).await;
    assert_eq!(named, StatusCode::OK);
    let scout =
        |line: &Value| one("subagents", "working")(line).filter(|one| one["name"] == "Scout");
    lines.until(scout).await;
    assert_eq!(send("stop", json!({})).await, StatusCode::OK);
    let stopped = lines.until(one("subagents", "ended")).await;
    assert_eq!(stopped["id"], done["id"]);
    let none = phone.get(&format!("{path}/subagents/99.0")).await;
    assert_eq!(none.status(), StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_phone_reads_what_a_command_left_running_prints_and_stops_it() {
    let mac = Mac::new(|ask| match ask.results {
        0 => reply(&[call(
            "c1",
            "shell",
            json!({"command": "echo one; sleep 1; echo two; sleep 60", "yield_time_ms": 250,
                   "description": "Serve the shop"}),
        )]),
        _ => says("It is up."),
    });
    let app = mac.app().await;
    let phone = mac.paired(&app, "iPhone").await;
    let run = app.create_run(&mac.web, "gpt-test", "Serve it");
    let path = format!("/remote/runs/{}", run.await.unwrap().id);
    let mut lines = phone.follow(&path).await;
    let works = lines.until(one("commands", "working")).await;
    assert_eq!(works["name"], "Serve the shop");

    let its = format!("{path}/commands/{}", works["id"].as_str().unwrap());
    let mut prints = phone.follow(&its).await;
    let more = |line: &Value| Some(line["more"].as_str()?.to_owned());
    let mut printed = String::new();
    while !printed.contains("two") {
        printed.push_str(&prints.until(more).await);
    }
    assert_eq!(printed.trim(), "one\ntwo");
    // The run itself is done, so nothing but this one is stopped.
    let stopped = phone.post(&format!("{its}/stop"), json!({})).await;
    assert_eq!(stopped.status(), StatusCode::OK);
    lines.until(one("commands", "ended")).await;
    let none = format!("{path}/commands/0.0/stop");
    let none = phone.post(&none, json!({})).await;
    assert_eq!(none.status(), StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_phone_undoes_its_last_message_and_brings_it_back() {
    let mac = Mac::new(|ask| match ask.knows("Add two") && ask.results == 0 {
        true => runs("c1", "echo two > two.txt"),
        false => says("Done."),
    });
    std::fs::write(mac.web.join("one.txt"), "one\n").unwrap();
    git(&mac.web, "init -q -b main");
    git(&mac.web, "add -A");
    git(&mac.web, "commit -qm one");
    let app = mac.app().await;
    let phone = mac.paired(&app, "iPhone").await;
    let mut list = phone.follow("/remote/runs").await;
    let run = app.create_run(&mac.web, "gpt-test", "Look around");
    let path = format!("/remote/runs/{}", run.await.unwrap().id);
    list.until(is("done")).await;
    let send = async |to: &str, what: Value| {
        let sent = phone.post(&format!("{path}/{to}"), what).await;
        (sent.status(), read(sent).await)
    };
    assert_eq!(
        send("messages", json!({"text": "Add two"})).await.0,
        StatusCode::OK
    );
    list.until(is("running")).await;
    list.until(is("done")).await;
    let two = mac.web.join("two.txt");
    assert!(two.exists());

    let undoing = read(phone.get(&format!("{path}/undo")).await).await;
    assert!(
        undoing["about"].as_str().unwrap().contains("two.txt"),
        "{undoing}"
    );
    // Only just what the user was shown.
    let (from, other) = (json!({"from": undoing["from"]}), json!({"from": 0}));
    assert_eq!(send("undo", other).await.0, StatusCode::CONFLICT);
    assert!(two.exists());
    assert_eq!(
        send("undo", from).await,
        (StatusCode::OK, json!({"text": "Add two"}))
    );
    assert!(!two.exists());
    let mut lines = phone.follow(&path).await;
    let undone = |line: &Value| rows(line).find(|row| row["is"] == "undone");
    lines.until(undone).await;

    assert_eq!(
        send("redo", json!({})).await,
        (StatusCode::OK, json!({"told": null}))
    );
    assert!(two.exists());
    let said = |row: &Value| row["is"] == "said" && row["text"] == "Add two";
    lines.until(|line| rows(line).find(said)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_sees_projects_and_has_automations_run_or_rest() {
    let mac = Mac::new(|_| says("Done."));
    let app = mac.app().await;
    let phone = mac.paired(&app, "iPhone").await;
    let run = app.create_run(&mac.web, "gpt-test", "Look around");
    let run = run.await.unwrap();
    let notes = Notes {
        brief: "A shop for tea.".into(),
        ..Notes::default()
    };
    app.save_project(&run.id, 0, &notes).await.unwrap();
    let all = read(phone.get("/remote/projects").await).await;
    let project = &all["projects"][0];
    assert_eq!(
        (&project["name"], &project["brief"], &project["runs"]),
        (&json!("web"), &json!("A shop for tea."), &json!([run.id]))
    );

    let spec = Spec {
        name: "Morning review".into(),
        prompt: "Review what changed".into(),
        model: "gpt-test".into(),
        effort: None,
        target: Target::Folder {
            folder: mac.web.to_str().unwrap().into(),
        },
        cron: "0 9 * * *".into(),
        timezone: "UTC".into(),
    };
    app.change_automation(Change::create(spec)).await.unwrap();
    let listed = async || {
        let all = read(phone.get("/remote/automations").await).await;
        all["automations"][0].clone()
    };
    let first = listed().await;
    assert_eq!(first["name"], "Morning review");
    assert!(first["next_at"].is_i64(), "{first}");
    let change = async |version: &Value, what: Value| {
        let path = format!("/remote/automations/{}", first["id"].as_str().unwrap());
        let change = json!({"version": version, "what": what});
        phone.post(&path, change).await.status()
    };
    assert_eq!(
        change(&first["version"], json!("pause")).await,
        StatusCode::OK
    );
    let paused = listed().await;
    assert!(paused["next_at"].is_null(), "{paused}");
    // It is another one by now than what this phone was shown.
    let late = change(&first["version"], json!("resume")).await;
    assert_eq!(late, StatusCode::CONFLICT);

    let new = Uuid::now_v7().to_string();
    let mut list = phone.follow("/remote/runs").await;
    assert_eq!(
        change(&paused["version"], json!({"run": new})).await,
        StatusCode::OK
    );
    let done = |line: &Value| {
        let mut all = line["runs"].as_array()?.iter();
        all.find(|run| run["id"] == *new && run["status"] == "done")
            .cloned()
    };
    assert_eq!(list.until(done).await["title"], "Morning review");
    assert_eq!(listed().await["recent"][0]["run"], *new);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_works_on_a_project_without_folders() {
    let mac = Mac::new(|_| says("Done."));
    let app = mac.app().await;
    let phone = mac.paired(&app, "iPhone").await;
    let create = Organize::Create {
        name: "Trip".into(),
        workspace: None,
    };
    let trip = app.organize_project(&create).await.unwrap().id.unwrap();
    let id = || Uuid::now_v7().to_string();
    let start = async |project: &str| {
        let new = json!({"id": id(), "folder": null, "project": project, "copy": false,
                         "model": "gpt-test", "effort": null, "text": "Find a hotel"});
        let started = phone.post("/remote/runs", new.clone()).await;
        (started.status(), new["id"].clone())
    };
    let mut list = phone.follow("/remote/runs").await;
    assert_eq!(start(&id()).await.0, StatusCode::BAD_REQUEST);
    let (status, hotel) = start(&trip).await;
    assert_eq!(status, StatusCode::OK);
    let done = |line: &Value| {
        let run = &line["runs"][0];
        (run["status"] == "done").then(|| run.clone())
    };
    let run = list.until(done).await;
    assert_eq!((&run["id"], &run["project"]), (&hotel, &json!("Trip")));
    let projects = async || read(phone.get("/remote/projects").await).await["projects"].clone();
    let project = &projects().await[0];
    assert_eq!(
        (&project["name"], &project["folders"], &project["runs"]),
        (&json!("Trip"), &json!([]), &json!([hotel]))
    );

    // What an automation writes to the conversation can be the first of it.
    let spec = Spec {
        name: "Morning check-in".into(),
        prompt: "What is left to book?".into(),
        model: "gpt-test".into(),
        effort: None,
        target: Target::Project {
            project: trip.clone(),
        },
        cron: "0 9 * * *".into(),
        timezone: "UTC".into(),
    };
    app.change_automation(Change::create(spec)).await.unwrap();
    let listed = async || {
        let all = read(phone.get("/remote/automations").await).await;
        all["automations"][0].clone()
    };
    let first = listed().await;
    assert_eq!(first["folder"], "The conversation of Trip");
    assert_eq!(first["rests"], false);
    let path = format!("/remote/automations/{}", first["id"].as_str().unwrap());
    let run = json!({"version": first["version"], "what": {"run": id()}});
    assert_eq!(phone.post(&path, run).await.status(), StatusCode::OK);
    let lead = &listed().await["recent"][0]["run"];
    let project = &projects().await[0];
    assert_eq!(&project["coordinator"], lead);
    assert_eq!(project["runs"], json!([hotel]), "it is beside the others");

    let archive = Organize::Archive {
        id: trip,
        archived: true,
    };
    app.organize_project(&archive).await.unwrap();
    assert_eq!(projects().await, json!([]));
    assert_eq!(listed().await["rests"], true);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_phone_reads_commits_and_pushes_what_a_run_changed() {
    let mac = Mac::new(|ask| match ask.results {
        0 => runs("c1", "echo new > new.txt"),
        _ => says("Made it."),
    });
    std::fs::write(mac.web.join("README.md"), "one\n").unwrap();
    let top = mac.web.parent().unwrap();
    git(top, "init -q --bare -b main web.git");
    let remote = format!("remote add origin {}", top.join("web.git").display());
    for args in [
        "init -q -b main",
        "config user.name Someone",
        "config user.email someone@example.com",
        "add -A",
        "commit -qm one",
        &remote,
        "push -q -u origin main",
    ] {
        git(&mac.web, args);
    }
    let app = mac.app().await;
    let phone = mac.paired(&app, "iPhone").await;
    let mut list = phone.follow("/remote/runs").await;
    let run = app.create_run(&mac.web, "gpt-test", "Make a file");
    let path = format!("/remote/runs/{}", run.await.unwrap().id);
    let new = |line: &Value| Some(line["runs"][0].clone()).filter(|run| run["unread"] == true);
    let ended = list.until(new).await;
    assert_eq!(
        (&ended["status"], &ended["says"]),
        (&json!("done"), &json!("Made it."))
    );
    // The user looks at it, and calls it something else.
    phone.post(&format!("{path}/seen"), json!({})).await;
    let seen = |line: &Value| (line["runs"][0]["unread"] == false).then_some(());
    list.until(seen).await;
    let named = phone
        .post(&format!("{path}/name"), json!({"name": " New file "}))
        .await;
    assert_eq!(named.status(), StatusCode::OK);
    let named = |line: &Value| (line["runs"][0]["title"] == "New file").then_some(());
    list.until(named).await;

    let files = read(phone.get(&format!("{path}/changes")).await).await["files"].take();
    assert_eq!(
        (&files[0]["path"], &files[0]["lines"]),
        (&json!("new.txt"), &json!([1, 0]))
    );
    assert!(files[0]["diff"].as_str().unwrap().ends_with("+new\n"));
    let shipping = async || read(phone.get(&format!("{path}/shipping")).await).await;
    let act = async |what: &str, how: Value| {
        let done = phone.post(&format!("{path}/{what}"), how).await;
        (done.status(), read(done).await["message"].take())
    };
    let before = shipping().await;
    assert_eq!(before["told"], "On main, all pushed to origin");
    assert_eq!(before["commit"]["files"], json!(["new.txt"]));
    assert_eq!(
        (&before["commit"]["branch"], &before["push"]),
        (&Value::Null, &Value::Null)
    );
    let commit = |files: &[&str]| json!({"message": "Add it", "branch": null, "files": files});
    // Only what they were shown.
    let (status, why) = act("commit", commit(&["README.md"])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        why.as_str()
            .unwrap()
            .contains("has changed since you looked"),
        "{why}"
    );
    assert_eq!(act("commit", commit(&["new.txt"])).await.0, StatusCode::OK);
    assert_eq!(git(&mac.web, "log -1 --format=%s"), "Add it\n");

    let after = shipping().await;
    assert_eq!(after["told"], "On main, 1 commit not pushed to origin");
    let push = &after["push"];
    let about = push["about"].as_str().unwrap();
    assert!(about.starts_with("Sends 1 commit on main"), "{about}");
    assert_eq!(
        act("push", json!({"shown": "else"})).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        act("push", json!({"shown": push["shown"]})).await.0,
        StatusCode::OK
    );
    assert_eq!(
        git(&top.join("web.git"), "log -1 --format=%s main"),
        "Add it\n"
    );
    let last = shipping().await;
    assert_eq!((&last["push"], &last["pull"]), (&Value::Null, &Value::Null));

    let left = phone.post("/remote/leave", json!({})).await;
    assert_eq!(left.status(), StatusCode::OK);
    while list.next().await.is_some() {}
    assert!(app.phones().await.unwrap().phones.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_can_use_copilot_as_the_only_subscription() {
    let mac = Mac::new(|_| panic!("listing models must not start a turn"));
    std::fs::rename(mac.home.join("chatgpt.json"), mac.home.join("copilot.json")).unwrap();
    let app = mac.app().await;
    let phone = mac.paired(&app, "iPhone").await;
    let offered = read(phone.get("/remote/models").await).await;
    let default = runner_core::Provider::Copilot.default_model();
    assert_eq!(offered["model"], default);
    let models = offered["models"].as_array().unwrap();
    assert!(models.iter().any(|model| model["id"] == default));
    assert!(models.iter().all(|model| model["from"] == "GitHub Copilot"));
    let quota = SequencedHttpClient::new([MockHttpResponse::success(
        r#"{"quota_snapshots":{"premium_interactions":{"percent_remaining":22.5}}}"#,
    )]);
    *mac.brain.models.lock().unwrap() = quota.clone();
    let usage = read(phone.get("/remote/usage").await).await;
    assert_eq!(usage["plans"][0]["name"], "GitHub Copilot");
    assert_eq!(
        usage["plans"][0]["windows"],
        json!([
            {"name":"Premium requests", "used":77.5, "resets_at":null}
        ])
    );
    assert!(usage["plans"][0]["problem"].is_null());
    let requests = quota.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].uri,
        "https://api.github.com/copilot_internal/user"
    );
    assert_eq!(requests[0].headers["authorization"], "token r");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_falls_back_for_new_runs_but_never_reroutes_a_saved_run_or_a_sent_draft() {
    let mac = Mac::new(|_| says("Hello."));
    let app = mac.app().await;
    let phone = mac.paired(&app, "iPhone").await;
    let run = app.create_run(&mac.web, "gpt-test", "Hello").await.unwrap();
    let mut list = phone.follow("/remote/runs").await;
    list.until(is("done")).await;
    let asked = mac.brain.asked.lock().unwrap().len();

    let path = mac.home.join("copilot.json");
    std::fs::copy(mac.home.join("chatgpt.json"), &path).unwrap();
    let chosen = "copilot/claude-test";
    let defaults = Defaults {
        model: Some(chosen.into()),
        ..Defaults::default()
    };
    app.set_defaults(&defaults).unwrap();
    let base = format!("/remote/runs/{}", run.id);
    let changed = phone
        .post(&format!("{base}/model"), json!({"model": chosen}))
        .await;
    assert_eq!(changed.status(), StatusCode::OK);
    list.until(|line| (line["runs"][0]["model"] == chosen).then_some(()))
        .await;

    std::fs::remove_file(path).unwrap();
    let offered = read(phone.get("/remote/models").await).await;
    assert_eq!(
        offered["model"],
        runner_core::Provider::ChatGpt.default_model()
    );
    let draft = json!({"id": Uuid::now_v7().to_string(), "folder": null, "copy": false,
                       "model": chosen, "text": "Start"});
    let again = json!({"text": "Continue"});
    for response in [
        phone.post("/remote/runs", draft).await,
        phone.post(&format!("{base}/messages"), again).await,
    ] {
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let why = read(response).await["message"].clone();
        assert!(why.as_str().unwrap().contains("GitHub Copilot"), "{why}");
    }
    let saved = app.watch_runs().recv().await.unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].model, chosen);
    assert_eq!(app.defaults().unwrap().model(), chosen);
    assert_eq!(mac.brain.asked.lock().unwrap().len(), asked);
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
        ..Defaults::default()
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
    let none = json!({"name": "No folder", "path": null, "copies": false, "copy": false,
                      "busy": false});
    let folders = async || read(phone.get("/remote/folders").await).await["folders"].clone();
    let new = |copy: bool| {
        json!({"id": Uuid::now_v7().to_string(), "folder": mac.web, "copy": copy,
               "model": "gpt-test", "effort": "high", "text": "Make a file"})
    };
    let start = async |new: &Value| {
        let started = phone.post("/remote/runs", new.clone()).await;
        (started.status(), read(started).await)
    };
    assert_eq!(folders().await, json!([none]));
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
        let web = json!({"name": "web", "path": mac.web, "copies": true,
                         "copy": copy, "busy": busy});
        json!([web, none])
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
    assert!(runs.iter().all(|run| run.folder() == Some(&*mac.web)));

    let mut wrong = new(false);
    wrong["id"] = json!("mine");
    assert_eq!(start(&wrong).await.0, StatusCode::BAD_REQUEST);
    std::fs::remove_dir_all(&mac.web).unwrap();
    assert_eq!(folders().await, json!([none]));
    let (_, why) = start(&new(false)).await;
    let why = why["message"].as_str().unwrap();
    assert!(why.ends_with("web is not a folder"), "{why}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_starts_the_first_run_in_a_folder_of_a_project() {
    let mac = Mac::new(|_| says("Done."));
    let app = mac.app().await;
    let phone = mac.paired(&app, "iPhone").await;
    let folders = async || {
        let folders = read(phone.get("/remote/folders").await).await["folders"].clone();
        let paths = folders.as_array().unwrap().iter();
        let paths = paths.map(|folder| folder["path"].as_str().map(str::to_owned));
        paths.collect::<Vec<_>>()
    };
    let start = async || {
        let new = json!({"id": Uuid::now_v7().to_string(), "folder": mac.web, "copy": false,
                         "model": "gpt-test", "effort": null, "text": "Look around"});
        phone.post("/remote/runs", new).await.status()
    };
    let web = Some(mac.web.to_str().unwrap().to_owned());
    assert_eq!(folders().await, [None]);
    assert_eq!(start().await, StatusCode::FORBIDDEN);

    let create = Organize::Create {
        name: "Website".into(),
        workspace: Some(Workspace {
            location: web.clone().unwrap(),
            branch: String::new(),
        }),
    };
    let id = app.organize_project(&create).await.unwrap().id.unwrap();
    assert_eq!(folders().await, [None, web.clone()]);
    let archive = async |archived: bool| {
        let id = id.clone();
        let change = Organize::Archive { id, archived };
        app.organize_project(&change).await.unwrap();
    };
    archive(true).await;
    assert_eq!(folders().await, [None]);
    assert_eq!(start().await, StatusCode::FORBIDDEN);
    archive(false).await;
    assert_eq!(start().await, StatusCode::OK);
    assert_eq!(folders().await, [web, None], "it is once in the list");
    let projects = read(phone.get("/remote/projects").await).await;
    assert_eq!(projects["projects"][0]["runs"].as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "macos"), ignore = "commands ask first here")]
async fn a_phone_starts_the_first_run_without_a_folder() {
    let mac = Mac::new(|ask| match ask.results {
        0 => runs("c1", "ls -A; echo new > new.txt"),
        _ => says("Done."),
    });
    let app = mac.app().await;
    let phone = mac.paired(&app, "iPhone").await;
    let new = json!({"id": Uuid::now_v7().to_string(), "folder": null, "copy": false,
                     "model": "gpt-test", "effort": null, "text": "Make a file"});
    let mut list = phone.follow("/remote/runs").await;
    for _ in 0..2 {
        let started = phone.post("/remote/runs", new.clone()).await;
        assert_eq!(started.status(), StatusCode::OK);
    }
    let done = |line: &Value| {
        let run = &line["runs"][0];
        (run["status"] == "done").then(|| run.clone())
    };
    let done = list.until(done).await;
    assert_eq!((&done["id"], &done["project"]), (&new["id"], &json!("")));
    let made = PathBuf::from(done["folder"].as_str().unwrap());
    assert!(made.join("new.txt").exists(), "{made:?}");
    let runs = app.watch_runs().recv().await.unwrap();
    let [run] = &runs[..] else {
        panic!("{runs:#?}")
    };
    assert_eq!(run.folder(), None);

    // The next one starts the same way, until one worked in a folder since.
    let folders = async || {
        let folders = read(phone.get("/remote/folders").await).await["folders"].clone();
        let names = folders.as_array().unwrap().iter();
        let names = names.map(|folder| folder["name"].as_str().unwrap().to_owned());
        names.collect::<Vec<_>>()
    };
    assert_eq!(folders().await, ["No folder"]);
    let run = app.create_run(&mac.web, "gpt-test", "Look around");
    run.await.unwrap();
    assert_eq!(folders().await, ["web", "No folder"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_lets_one_phone_in_once() {
    let mac = Mac::new(|_| says("Hello."));
    let app = mac.app().await;
    assert!(app.pair_phone().await.is_err(), "none are let in");
    let on = app.switch_phones(true).await.unwrap();
    assert_eq!(on.address, Some(mac.address(0)));
    assert_eq!((on.on, on.problem, on.phones), (true, None, vec![]));
    let port = mac.door.ports[0];
    let lead = format!("serve --bg --yes --https={port} http://127.0.0.1:{port}");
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
    assert!(asked.contains(&format!("serve --https={} off", mac.door.ports[0])));
    drop(app);
    mac.ended().await;

    // The next process keeps it as it was, and lets phones in by itself.
    let app = mac.app().await;
    assert!(!app.phones().await.unwrap().on);
    app.switch_phones(true).await.unwrap();
    let _open = app.watch_runs();
    mac.update().await;
    mac.ended().await;
    let app = mac.app().await;
    let runs = tablet.get("/remote/runs").await;
    assert_eq!(runs.status(), StatusCode::OK);
    let on = app.phones().await.unwrap();
    assert_eq!((on.on, on.address), (true, None), "nobody asked Tailscale");
    let on = app.check_phones().await.unwrap();
    assert_eq!(on.address, Some(mac.address(0)));
}

/// Both have this on at once, and the Mac has one name for both.
#[tokio::test(flavor = "multi_thread")]
async fn one_phone_is_let_in_by_two_users_of_a_mac() {
    let mut mac = Mac::new(|_| says("Hello."));
    mac.door.ports.push(free());
    let other = mac.other_user();
    let (app, other_app) = (mac.app().await, other.app().await);
    let own = mac.paired(&app, "iPhone").await;
    let theirs = other.paired(&other_app, "iPhone").await;
    for (at, app) in [&app, &other_app].into_iter().enumerate() {
        let on = app.phones().await.unwrap();
        assert_eq!((on.address, on.problem), (Some(mac.address(at)), None));
    }

    // Its browser keeps one cookie of a name, and sends each to both.
    let name = |phone: &Phone| phone.cookie.split_once('=').unwrap().0.to_owned();
    assert_ne!(name(&own), name(&theirs));
    let cookie = format!("{}; {}", own.cookie, theirs.cookie);
    let [own, theirs] = [own, theirs].map(|phone| Phone {
        cookie: cookie.clone(),
        ..phone
    });
    let run = app.create_run(&mac.web, "gpt-test", "Water the plants");
    run.await.unwrap();
    let run = other_app.create_run(&other.web, "gpt-test", "Ship the release");
    run.await.unwrap();
    for (phone, title) in [(&own, "Water the plants"), (&theirs, "Ship the release")] {
        let mut list = phone.follow("/remote/runs").await;
        let runs = |line: &Value| {
            line["runs"]
                .as_array()
                .filter(|runs| !runs.is_empty())
                .cloned()
        };
        let runs = list.until(runs).await;
        assert_eq!((runs.len(), &runs[0]["title"]), (1, &json!(title)));
    }

    // What one turns off or disconnects is still there for the other.
    other_app.switch_phones(false).await.unwrap();
    let left = own.post("/remote/leave", json!({})).await;
    assert_eq!(left.status(), StatusCode::OK);
    let off = format!("serve --https={} off", mac.door.ports[1]);
    let asked = mac.asked_tailscale();
    let turned_off = asked.iter().filter(|asked| asked.ends_with(" off"));
    assert_eq!(turned_off.collect::<Vec<_>>(), [&off]);
    assert_eq!(app.phones().await.unwrap().address, Some(mac.address(0)));
    let on = other_app.switch_phones(true).await.unwrap();
    assert_eq!(on.address, Some(mac.address(1)));
    let runs = theirs.get("/remote/runs").await;
    assert_eq!(runs.status(), StatusCode::OK);
}

/// Phones know it by its port, which someone else may have by now: another user
/// who came first, or a program.
#[tokio::test(flavor = "multi_thread")]
async fn a_mac_stays_at_its_port_unless_the_user_turns_it_on_anew() {
    let mut mac = Mac::new(|_| says("Hello."));
    mac.door.ports.push(free());
    let app = mac.app().await;
    mac.paired(&app, "iPhone").await;
    app.switch_phones(false).await.unwrap();
    drop(app);
    mac.ended().await;
    let asked = mac.asked_tailscale();
    let first = mac.door.ports[0];
    let other = std::net::TcpListener::bind(("127.0.0.1", first)).unwrap();
    // As if this had been on when the Mac was turned off.
    let db = format!("sqlite:{}", mac.home.join("grateful.db").display());
    let db = sqlx::SqlitePool::connect(&db).await.unwrap();
    let on = sqlx::query("UPDATE phone_settings SET is_on = 1");
    on.execute(&db).await.unwrap();
    db.close().await;

    let app = mac.app().await;
    let taken = app.check_phones().await.unwrap();
    let problem = taken.problem.unwrap().text;
    assert!(problem.contains(&format!("port {first}")), "{problem}");
    assert_eq!((taken.on, taken.address), (true, None));
    app.switch_phones(false).await.unwrap();
    assert_eq!(mac.asked_tailscale(), asked, "that leads to someone else");
    let phone = mac.paired(&app, "iPhone").await;
    let on = app.phones().await.unwrap();
    assert_eq!((on.address, on.problem), (Some(mac.address(1)), None));

    // The next process is where phones know this one to be.
    drop(other);
    let _open = app.watch_runs();
    mac.update().await;
    mac.ended().await;
    let app = mac.app().await;
    let on = app.check_phones().await.unwrap();
    assert_eq!(on.address, Some(mac.address(1)));
    let runs = phone.get("/remote/runs").await;
    assert_eq!(runs.status(), StatusCode::OK);
}

/// Those that were let in when all users of a Mac had the same port find it
/// there. If none was, the user gets one of their own.
#[tokio::test]
async fn phones_from_before_an_update_find_it_at_the_same_port() {
    for (phones, port) in [(0, None), (1, Some(47319))] {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        // Each connection has a database of its own there.
        let mut db = pool.acquire().await.unwrap();
        let all = sqlx::migrate!();
        let mut before = sqlx::migrate!();
        let migrations = all.migrations.iter().filter(|one| one.version < 23);
        before.migrations = migrations.cloned().collect();
        before.run(&mut *db).await.unwrap();
        for id in 0..phones {
            let phone = sqlx::query("INSERT INTO phones VALUES ($1, 'iPhone', $1, 1, NULL)");
            phone.bind(id.to_string()).execute(&mut *db).await.unwrap();
        }
        all.run(&mut *db).await.unwrap();
        let kept = sqlx::query_scalar("SELECT port FROM phone_settings");
        let kept: Option<u16> = kept.fetch_one(&mut *db).await.unwrap();
        assert_eq!(kept, port);
    }
}

/// What a phone hears once the run `title` is done, which said "All done."
fn done(title: &str) -> (String, String) {
    (title.into(), "Done. All done.".into())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_is_notified_with_no_app_open_and_as_the_app_is_updated() {
    let mac = Mac::new(|_| types("All ", "done."));
    let app = mac.app().await;
    let phone = mac.paired(&app, "iPhone").await;
    let mut browser = phone.notified().await;
    let key = read(phone.get("/remote/push").await).await;
    let run = app.create_run(&mac.web, "gpt-test", "Ship it");
    let path = format!("/remote/runs/{}", run.await.unwrap().id);
    let works = |line: &Value| Some(line["live"]["now"][0].as_str()?.to_owned());
    phone.follow(&path).await.until(works).await;

    // No newer build is in place, and no app is open to start one, so this
    // one stays.
    mac.update().await;
    drop(app);
    mac.brain.goes_on.notify_one();
    assert_eq!(browser.told().await, done("Ship it"));
    sleep(Duration::from_secs(2)).await;
    assert_eq!(read(phone.get("/remote/push").await).await, key);
    assert_eq!(mac.starts(), 1);
    let app = mac.app().await;
    let _open = app.watch_runs();
    mac.ended().await;

    // The next one is the same to the phone, and ends once all was told.
    assert!(app.phones().await.unwrap().on);
    assert_eq!(read(phone.get("/remote/push").await).await, key);
    let again = json!({"text": "Again"});
    phone.post(&format!("{path}/messages"), again).await;
    phone.follow(&path).await.until(works).await;
    mac.update().await;
    mac.brain.goes_on.notify_one();
    assert_eq!(browser.told().await, done("Ship it"));
    mac.ended().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_newer_build_takes_over_for_phones_with_no_app_open() {
    let mac = Mac::new(|_| types("All ", "done."));
    let app = mac.app().await;
    let phone = mac.paired(&app, "iPhone").await;
    let mut browser = phone.notified().await;
    let key = read(phone.get("/remote/push").await).await;
    let run = app.create_run(&mac.web, "gpt-test", "Ship it");
    let path = format!("/remote/runs/{}", run.await.unwrap().id);
    let works = |line: &Value| Some(line["live"]["now"][0].as_str()?.to_owned());
    phone.follow(&path).await.until(works).await;

    // The app is updated, opened and quit while the run is at work.
    mac.place_newer();
    mac.update().await;
    drop(app);
    sleep(Duration::from_secs(2)).await;
    let handed = || mac.handed.load(Ordering::Relaxed);
    assert_eq!(handed(), 0, "the run is not cut off");
    mac.brain.goes_on.notify_one();
    assert_eq!(browser.told().await, done("Ship it"));
    let next = async {
        let get = || phone.ask(Method::GET, "/remote/push", String::new());
        while handed() == 0 || get().await.is_err() {
            sleep(Duration::from_millis(50)).await;
        }
    };
    timeout(WAIT, next).await.expect("the next one is there");
    assert_eq!(mac.starts(), 1, "no app started it");

    // It is the same to the phone, and stays.
    assert_eq!(read(phone.get("/remote/push").await).await, key);
    let again = json!({"text": "Again"});
    phone.post(&format!("{path}/messages"), again).await;
    phone.follow(&path).await.until(works).await;
    mac.brain.goes_on.notify_one();
    assert_eq!(browser.told().await, done("Ship it"));
    sleep(Duration::from_secs(2)).await;
    assert_eq!(handed(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_is_not_notified_of_what_the_user_saw_at_the_app() {
    let mac = Mac::new(|_| types("All ", "done."));
    let app = mac.app().await;
    let phone = mac.paired(&app, "iPhone").await;
    let mut browser = phone.notified().await;
    let run = app.create_run(&mac.web, "gpt-test", "Ship it");
    let path = format!("/remote/runs/{}/messages", run.await.unwrap().id);
    let mut runs = app.watch_runs();
    let mut until = async |status| while runs.recv().await.unwrap()[0].status != status {};
    // Whether the app is in front, and how long ago the Mac was touched.
    let say = |(in_front, ago): (bool, i64)| {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let touched_at = now.as_millis() as i64 - ago;
        app.at_app(AtApp {
            in_front,
            touched_at,
        });
    };
    for (before, after, told) in [
        // They go on there, or turn to something else.
        ((true, 0), Some((true, 0)), false),
        ((true, 1_000), Some((false, 0)), false),
        // They had left it like that, long ago or just now.
        ((true, 90_000), None, true),
        ((true, 59_500), None, true),
        // They had left, and the screen went dark.
        ((true, 30_000), Some((false, 30_000)), true),
        // They are at something else.
        ((false, 0), None, true),
    ] {
        until(service::Status::Running).await;
        say(before);
        sleep(Duration::from_millis(200)).await;
        mac.brain.goes_on.notify_one();
        until(service::Status::Done).await;
        sleep(Duration::from_millis(100)).await;
        after.map(say);
        match told {
            true => assert_eq!(browser.told().await, done("Ship it")),
            false => browser.quiet().await,
        }
        let again = phone.post(&path, json!({"text": "Again"})).await;
        assert_eq!(again.status(), StatusCode::OK);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_is_notified_once_and_no_more_once_its_phone_is_removed() {
    let mac = Mac::new(|_| types("All ", "done."));
    let app = mac.app().await;
    let mut browser = mac.paired(&app, "iPhone").await.notified().await;
    // Its user scanned another code, and wants to hear less by now.
    let phone = mac.paired(&app, "iPhone").await;
    let mut to = browser.subscription();
    to["wants"] = json!({"says": false});
    phone.post("/remote/push", json!({ "to": to })).await;
    let mut list = phone.follow("/remote/runs").await;
    let run = app.create_run(&mac.web, "gpt-test", "Ship it");
    let run = run.await.unwrap();
    mac.brain.goes_on.notify_one();
    let less = ("Ship it".to_owned(), "Done.".to_owned());
    assert_eq!(browser.told().await, less);
    browser.quiet().await;

    list.until(is("done")).await;
    app.send_message(&run.id, "Again").await.unwrap();
    list.until(is("running")).await;
    let phones = app.phones().await.unwrap().phones;
    app.remove_phone(&phones[1].id).await.unwrap();
    let mut runs = app.watch_runs();
    mac.brain.goes_on.notify_one();
    while runs.recv().await.unwrap()[0].status != service::Status::Done {}
    browser.quiet().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn what_keeps_phones_out_is_said() {
    let mac = Mac::new(|_| says("Hello."));
    let port = mac.door.ports[0];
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
    app.check_phones().await.unwrap();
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
