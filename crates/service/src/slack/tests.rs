//! Only Slack and the provider are stand-ins. The app talks to
//! the background service over its private socket, including after a restart.

mod projects;
#[path = "../../tests/script/mod.rs"]
mod script;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use api::slack::{Config, Probe, Status as SlackStatus, Tokens, Update};
use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, Uri};
use axum::response::IntoResponse;
use futures_util::{SinkExt, StreamExt, TryStreamExt};
use rig_core::http_client::{DynHttpClient, HttpClientExt};
use rig_core::test_utils::{MockHttpResponse, SequencedHttpClient};
use runner_core::event::{Answer, Event, Place};
use script::Script;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::{Semaphore, SemaphorePermit, mpsc};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};
use uuid::Uuid;

use super::run::validate_folder;
use crate::git::{git, text};
use crate::{Credentials, Service, Status, serve_with_slack};

const LINGER: Duration = Duration::from_millis(500);
// An unsigned test token for acct_1, expiring in 2100.
const TOKEN: &str = "e30.eyJleHAiOjQxMDI0NDQ4MDAsImh0dHBzOi8vYXBpLm9wZW5haS5jb20vYXV0aCI6eyJjaGF0Z3B0X2FjY291bnRfaWQiOiJhY2N0XzEifX0.sig";

fn sign_in(home: &Path) -> Result<()> {
    fs::create_dir(home)?;
    let login = json!({"access_token":TOKEN,"refresh_token":"r","id_token":null,
        "expires_at":4102444800_i64,"account_id":"acct_1"});
    fs::write(home.join("chatgpt.json"), login.to_string())?;
    Ok(())
}

fn says(words: &str) -> MockHttpResponse {
    let item = json!({"type":"message","id":"msg_1","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":words,"annotations":[]}]});
    response(item)
}

fn response(item: Value) -> MockHttpResponse {
    let events = [
        json!({"type":"response.output_item.added","output_index":0,"item":item}),
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        json!({"type":"response.completed","response":{
            "id":"resp_1","object":"response","created_at":0,"status":"completed",
            "model":"gpt-test","output":[item],"usage":{"input_tokens":3,"output_tokens":1,"total_tokens":4}
        }}),
    ];
    let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    MockHttpResponse::success_typed(body, "text/event-stream")
}

async fn repository(repo: &Path) -> Result<String> {
    fs::create_dir(repo)?;
    text(git(repo).args(["init", "-q", "-b", "main"])).await?;
    assert!(!validate_folder(repo).await, "no commits yet");
    fs::write(repo.join("README"), "committed")?;
    fs::write(repo.join(".gitignore"), ".env\n")?;
    text(git(repo).args(["add", "README", ".gitignore"])).await?;
    text(git(repo).args([
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.org",
        "commit",
        "--no-gpg-sign",
        "-qm",
        "initial",
    ]))
    .await?;
    fs::write(repo.join("README"), "still editing")?;
    fs::write(repo.join(".env"), "local only")?;
    fs::write(repo.join("notes"), "untracked")?;
    text(git(repo).args(["rev-parse", "HEAD"])).await
}

#[tokio::test]
async fn only_the_canonical_repository_root_can_be_selected() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let repo = root.join("web");
    repository(&repo).await?;
    fs::create_dir(repo.join("src"))?;
    symlink(&repo, root.join("alias"))?;
    assert!(validate_folder(&repo).await);
    for other in [
        root.join("alias"),
        repo.join("src"),
        repo.join("src/.."),
        root,
    ] {
        assert!(!validate_folder(&other).await, "{}", other.display());
    }
    Ok(())
}

fn saved_files(app: &Service) -> Vec<PathBuf> {
    fs::read_dir(&app.0.home)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("slack-")
        })
        .collect()
}

type Socket = WebSocketStream<TcpStream>;

struct Slack {
    base: String,
    socket: TcpListener,
    /// That of a second app, with a DM of its own.
    other: TcpListener,
    replies: mpsc::UnboundedReceiver<Value>,
    posts: mpsc::UnboundedReceiver<Value>,
    personal: mpsc::UnboundedReceiver<Value>,
    homes: mpsc::UnboundedReceiver<Value>,
    forms: mpsc::UnboundedReceiver<Value>,
    web: JoinHandle<()>,
    _turn: SemaphorePermit<'static>,
}

impl Drop for Slack {
    fn drop(&mut self) {
        self.web.abort();
    }
}

impl Slack {
    async fn new() -> Result<Self> {
        // Each app, background service and Slack server shares the test
        // process's 256 open files on macOS. Leave room for Git and SQLite.
        static TURNS: Semaphore = Semaphore::const_new(4);
        let turn = TURNS.acquire().await?;
        let socket = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("ws://{}/socket", socket.local_addr()?);
        let other = TcpListener::bind("127.0.0.1:0").await?;
        let second = format!("ws://{}/socket", other.local_addr()?);
        let web = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", web.local_addr()?);
        let (sent, replies) = mpsc::unbounded_channel();
        let (posted, posts) = mpsc::unbounded_channel();
        let (messages, personal) = mpsc::unbounded_channel();
        let mcp = axum::routing::post(move |headers: HeaderMap, bytes: Bytes| {
            let messages = messages.clone();
            async move {
                if headers
                    .get("authorization")
                    .is_none_or(|v| v != "Bearer xoxp-owner")
                {
                    return axum::http::StatusCode::UNAUTHORIZED.into_response();
                }
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                let params = &body["params"];
                let result = match body["method"].as_str().unwrap() {
                    "initialize" => {
                        json!({"protocolVersion":params["protocolVersion"],"capabilities":{"tools":{}},"serverInfo":{"name":"Slack","version":"1"}})
                    }
                    "tools/list" => json!({"tools":[
                        {"name":"slack_search_users","inputSchema":{"type":"object","properties":{"query":{"type":"string"}}}},
                        {"name":"slack_send_message","inputSchema":{"type":"object","properties":{"channel":{"type":"string"},"text":{"type":"string"}}}}
                    ]}),
                    "tools/call" if params["name"] == "slack_search_users" => {
                        assert_eq!(params["arguments"]["query"], "Rahul");
                        json!({"content":[{"type":"text","text":"Rahul (U2)"}]})
                    }
                    "tools/call" if params["name"] == "slack_send_message" => {
                        messages.send(params["arguments"].clone()).unwrap();
                        json!({"content":[{"type":"text","text":"Sent"}]})
                    }
                    _ => return axum::http::StatusCode::ACCEPTED.into_response(),
                };
                (
                    [("content-type", "application/json")],
                    json!({"jsonrpc":"2.0","id":body["id"],"result":result}).to_string(),
                )
                    .into_response()
            }
        });
        let (published, homes) = mpsc::unbounded_channel();
        let (opened, forms) = mpsc::unbounded_channel();
        let api = Router::new().route("/mcp", mcp).fallback(move |uri: Uri, headers: HeaderMap, bytes: Bytes| {
            let method = uri.path().trim_start_matches('/');
            let body: Value = serde_json::from_slice(&bytes).unwrap_or_default();
            let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or_default();
            let kind = if method == "apps.connections.open" { "Bearer xapp" } else { "Bearer xoxb" };
            let known = [format!("{kind}-test"), format!("{kind}-other")];
            let first = auth != known[1];
            let channel = json!({"id":"C1","name":"general","is_member":true,"is_private":false,"is_ext_shared":false});
            let reply = match method {
                "auth.test" if auth == "Bearer xoxp-owner" => json!({"ok":true,"team_id":"T1","user_id":"U1"}),
                "auth.test" if auth == "Bearer xoxp-other" => json!({"ok":true,"team_id":"T1","user_id":"U2"}),
                _ if !known.iter().any(|token| auth == token) => json!({"ok":false}),
                "auth.test" => json!({"ok":true,"team_id":"T1","team":"Test",
                    "user_id":if first { "UB" } else { "UB2" },"bot_id":if first { "B1" } else { "B2" }}),
                "bots.info" => json!({"ok":true,"bot":{"app_id":if first { "A1" } else { "A2" }}}),
                "users.info" => json!({"ok":true,"user":{"id":"U1","team_id":"T1","is_bot":false,"real_name":"Ada"}}),
                "users.list" => json!({"ok":true,"members":[{"id":"U1","team_id":"T1","is_bot":false,"real_name":"Ada"}]}),
                "users.conversations" => json!({"ok":true,"channels":[channel]}),
                "conversations.info" => json!({"ok":true,"channel":channel}),
                "conversations.open" if body["users"] == "U1" => json!({"ok":true,"channel":{"id":if first { "D1" } else { "D9" }}}),
                "apps.connections.open" => json!({"ok":true,"url":if first { &url } else { &second }}),
                "conversations.replies" => json!({"ok":true,"messages":[
                    {"user":"U1","ts":"10.0","text":"First report"},
                    {"user":"U1","ts":"10.2","text":"Second report"}
                ]}),
                "chat.startStream" => {
                    sent.send(body).unwrap();
                    json!({"ok":true,"ts":"90.1"})
                }
                "chat.postMessage" | "chat.postEphemeral" => {
                    posted.send(body).unwrap();
                    json!({"ok":true,"ts":"90.2"})
                }
                "views.publish" => {
                    published.send(body).unwrap();
                    json!({"ok":true})
                }
                "views.open" => {
                    opened.send(body["view"].clone()).unwrap();
                    json!({"ok":true,"view":{"id":"V1"}})
                }
                "chat.stopStream" | "chat.update" | "chat.delete" | "reactions.add" | "reactions.remove"
                | "agents.sessions.setStatus" => json!({"ok":true}),
                _ => json!({"ok":false,"error":"unknown_method"}),
            };
            async move { reply.to_string() }
        });
        let web = tokio::spawn(async move { axum::serve(web, api).await.unwrap() });
        Ok(Self {
            base,
            socket,
            other,
            replies,
            posts,
            personal,
            homes,
            forms,
            web,
            _turn: turn,
        })
    }

    async fn hello(&self) -> Result<Socket> {
        Self::greet(&self.socket, "A1").await
    }

    async fn greet(listener: &TcpListener, app: &str) -> Result<Socket> {
        let mut socket = accept_async(listener.accept().await?.0).await?;
        let hello = json!({"type":"hello","connection_info":{"app_id":app}});
        socket.send(Message::text(hello.to_string())).await?;
        Ok(socket)
    }

    // A settings check must close its socket, not process deliveries on it.
    async fn probe<T>(&self, request: impl Future<Output = api::Result<T>>) -> Result<T> {
        let peer = async {
            let mut socket = self.hello().await?;
            assert!(matches!(socket.try_next().await?, Some(Message::Close(_))));
            anyhow::Ok(())
        };
        let (reply, ()) = tokio::try_join!(async { anyhow::Ok(request.await?) }, peer)?;
        Ok(reply)
    }

    async fn configure(&mut self, app: &Service, repo: Option<&Path>) -> Result<SlackStatus> {
        let empty = app.slack(None).await?;
        assert!(!empty.connected && empty.config.is_none());
        let mut probe = Probe {
            owner: String::new(),
            version: empty.version,
            tokens: Tokens {
                app: "xapp-test".into(),
                bot: "xoxb-refused".into(),
                ..Default::default()
            },
        };
        let refused = app.check_slack(None, &probe).await.unwrap_err();
        assert_eq!(refused.code, api::Code::BadRequest);
        probe.tokens.bot = "xoxb-test".into();
        let checked = self.probe(app.check_slack(None, &probe)).await?;
        assert_eq!(checked.team, "T1");
        assert!(checked.owner.is_empty());
        assert_eq!(checked.people[0].name, "Ada");
        assert_eq!(checked.channels[0].id, "C1");
        assert_eq!(app.slack(None).await?, empty);
        assert!(saved_files(app).is_empty());

        let config = Config {
            team: checked.team,
            owner: checked.people[0].id.clone(),
            repos: repo
                .into_iter()
                .map(|p| p.to_str().unwrap().into())
                .collect(),
            branch: "HEAD".into(),
            model: "gpt-test".into(),
            effort: Some("high".into()),
            ..Config::default()
        };
        let update = Update {
            config,
            tokens: probe.tokens,
            version: empty.version,
        };
        let saved = self.probe(app.save_slack(None, &update)).await?;
        assert_eq!(saved.config.as_ref(), Some(&update.config));
        assert!(saved.version > empty.version);
        let greeting = self.posts.recv().await.context("no welcome")?;
        assert_eq!(greeting["channel"], "D1");
        let words = greeting["text"].as_str().context("no words")?;
        if let Some(repo) = repo {
            // The folder's name, not where it is.
            assert!(words.contains("*web*") && !words.contains(repo.to_str().unwrap()));
        } else {
            assert!(words.contains("empty folder"));
        }
        let row: String = sqlx::query_scalar(
            "SELECT installation || credential || status FROM slack_connections",
        )
        .fetch_one(app.0.db.pool())
        .await?;
        assert!(!row.contains("xapp-") && !row.contains("xoxb-"));
        let files = saved_files(app);
        assert_eq!(files.len(), 1);
        assert_eq!(fs::metadata(&files[0])?.permissions().mode() & 0o777, 0o600);
        let stale = app.delete_slack(None, empty.version).await.unwrap_err();
        assert_eq!(stale.code, api::Code::Conflict);
        Ok(saved)
    }

    async fn live(&self, app: &Service) -> Result<Socket> {
        self.live_for(app, None).await
    }

    async fn live_for(&self, app: &Service, project: Option<&str>) -> Result<Socket> {
        let socket = self.hello().await?;
        while !app.slack(project).await?.connected {
            sleep(Duration::from_millis(25)).await;
        }
        Ok(socket)
    }

    async fn post(&mut self, containing: &str) -> Result<Value> {
        loop {
            let post = self.posts.recv().await.context("no Slack message")?;
            if post["text"]
                .as_str()
                .is_some_and(|s| s.contains(containing))
            {
                return Ok(post);
            }
        }
    }

    async fn reply(&mut self, thread: &str, expected: &str) -> Result<()> {
        self.reply_in("D1", thread, expected).await
    }

    async fn reply_in(&mut self, dm: &str, thread: &str, expected: &str) -> Result<()> {
        let reply = timeout(Duration::from_secs(12), self.replies.recv())
            .await
            .with_context(|| format!("Slack did not receive {expected}"))?
            .context("Slack stopped")?;
        assert_eq!(reply["channel"], dm);
        assert_eq!(reply["thread_ts"], thread);
        assert_eq!(reply["markdown_text"], expected);
        Ok(())
    }
}

async fn deliver(socket: &mut Socket, user: &str, ts: &str, words: &str) -> Result<()> {
    in_thread(socket, user, "10.0", ts, words).await
}

async fn in_thread(
    socket: &mut Socket,
    user: &str,
    thread: &str,
    ts: &str,
    words: &str,
) -> Result<()> {
    exchange(socket, dm(user, thread, ts, words)).await
}

fn dm(user: &str, thread: &str, ts: &str, words: &str) -> Value {
    // Even the retry gets a new envelope and event ID. The message is the same.
    let id = Uuid::now_v7().to_string();
    json!({"type":"events_api","envelope_id":id,"payload":{
        "type":"event_callback","event_id":format!("Ev{id}"),"team_id":"T1","api_app_id":"A1",
        "authorizations":[{"team_id":"T1","is_bot":true,"user_id":"UB"}],
        "event":{"type":"message","user":user,"channel":"D1","channel_type":"im",
                 "thread_ts":thread,"ts":ts,"text":words}
    }})
}

async fn exchange(socket: &mut Socket, envelope: Value) -> Result<()> {
    let id = &envelope["envelope_id"];
    socket.send(Message::text(envelope.to_string())).await?;
    let ack = socket.try_next().await?.context("missing Slack ACK")?;
    assert_eq!(
        serde_json::from_str::<Value>(ack.to_text()?)?,
        json!({"envelope_id":id})
    );
    Ok(())
}

fn inputs(events: &[(i64, Event)]) -> Vec<(&str, &str)> {
    events
        .iter()
        .filter_map(|(_, event)| match event {
            Event::User {
                text, background, ..
            } => Some((text.as_str(), background.as_str())),
            _ => None,
        })
        .collect()
}

async fn closed(mut socket: Socket) -> Result<()> {
    // Cancelling the listener can drop TCP without a WebSocket close frame.
    let next = timeout(Duration::from_secs(5), socket.next()).await?;
    assert!(matches!(next, None | Some(Err(_) | Ok(Message::Close(_)))));
    Ok(())
}

fn unused() -> DynHttpClient {
    DynHttpClient::new(SequencedHttpClient::default())
}

async fn start(
    home: &Path,
    slack: &Slack,
    model: impl HttpClientExt + Clone + 'static,
) -> Result<(Service, JoinHandle<Result<()>>)> {
    let (app, mut hosts) = attach(home, slack, model).await?;
    Ok((app, hosts.try_recv()?))
}

// Keep the receiver open when the app is expected to restart the service.
async fn attach(
    home: &Path,
    slack: &Slack,
    model: impl HttpClientExt + Clone + 'static,
) -> Result<(Service, mpsc::Receiver<JoinHandle<Result<()>>>)> {
    let dir = home.to_owned();
    let mut store = Credentials::new(home);
    store.slack_base.clone_from(&slack.base);
    let (started, hosts) = mpsc::channel(1);
    let app = Service::attach(home, unused(), move || {
        let slot = started
            .try_reserve()
            .context("unexpected background start")?;
        let (dir, store, http) = (
            dir.clone(),
            store.clone(),
            DynHttpClient::new(model.clone()),
        );
        let serve = async move {
            let served = serve_with_slack(&dir, http, LINGER, |_, _| None, store).await;
            served.map(drop)
        };
        slot.send(tokio::spawn(serve));
        Ok(())
    })
    .await?;
    Ok((app, hosts))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_settings_without_a_token_file_wait_for_the_user_not_slack() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let app = Service::open(tmp.path(), unused()).await?;
    let status = json!({"version": 3, "config": {"owner": "U1"}});
    sqlx::query("UPDATE slack_connections SET credential=?,status=?")
        .bind(format!("slack:{}", Uuid::now_v7()))
        .bind(status.to_string())
        .execute(app.0.db.pool())
        .await?;
    let manager = super::Manager::open(app, Credentials::new(tmp.path())).await?;
    assert!(!manager.enabled());
    let status: SlackStatus =
        serde_json::from_value(manager.handle(super::Request::Status).await?)?;
    assert!(status.needs_tokens && !status.connected);
    assert_eq!(status.config.unwrap().owner, "U1");
    let off: SlackStatus =
        serde_json::from_value(manager.handle(super::Request::Disconnect(3)).await?)?;
    assert!(!off.needs_tokens && off.config.is_none());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_repositories_starts_a_private_folder_per_run_not_per_message() -> Result<()> {
    timeout(Duration::from_secs(35), async {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let home = tmp.path().canonicalize()?.join("home");
        sign_in(&home)?;
        let model = Script::new([says("Ready."), says("Checked."), says("Another.")], &[]);
        let mut slack = Slack::new().await?;
        let (app, host) = start(&home, &slack, model.clone()).await?;
        let saved = slack.configure(&app, None).await?;
        let mut socket = slack.live(&app).await?;
        let db = &app.0.db;

        for (ts, task) in [("10.01", "repo=web Check"), ("10.02", "branch=HEAD Check")] {
            deliver(&mut socket, "U1", ts, task).await?;
            let notice = slack.post("No repository is selected").await?;
            assert_eq!(notice["channel"], "D1");
            assert!(notice.get("thread_ts").is_none());
        }
        assert!(db.runs().await?.is_empty() && model.requests().is_empty());

        let task = "Clone https://example.invalid/team/web and check it";
        deliver(&mut socket, "U1", "10.1", task).await?;
        deliver(&mut socket, "U1", "10.1", task).await?;
        slack.reply("10.0", "Ready.").await?;
        let runs = db.runs().await?;
        let [run] = runs.as_slice() else {
            bail!("expected one Slack run")
        };
        assert!(run.plain && run.worktree.is_none() && run.folder().is_none());
        assert_eq!(run.model, "gpt-test");
        assert_eq!(run.effort.as_deref(), Some("high"));
        let folder = Path::new(&run.workspace);
        assert!(folder.starts_with(&app.0.copies));
        assert!(fs::read_dir(folder)?.next().is_none());
        let sent: Value = serde_json::from_slice(&model.requests()[0].body)?;
        let instructions = sent["instructions"].as_str().context("no instructions")?;
        assert!(instructions.contains(crate::plain::ABOUT));
        assert!(sent["input"].to_string().contains(task));
        let view = slack.homes.recv().await.context("no Home")?.to_string();
        assert!(view.contains(&run.id) && !view.contains(&run.workspace));

        fs::write(folder.join("note"), "kept")?;
        deliver(&mut socket, "U1", "10.3", "Check again").await?;
        slack.reply("10.0", "Checked.").await?;
        let same = db.run(&run.id).await?.context("lost run")?;
        assert_eq!(same.workspace, run.workspace);
        assert_eq!(fs::read_to_string(folder.join("note"))?, "kept");
        let events = db.events(&run.id, 0).await?;
        let inputs = inputs(&events);
        assert_eq!(inputs.len(), 2);
        assert_eq!(inputs[0].0, task);
        assert!(inputs[0].1.contains("First report"));
        assert_eq!(inputs[1].0, "Check again");
        assert!(inputs[1].1.contains("Second report") && !inputs[1].1.contains("First report"));

        deliver(&mut socket, "U1", "10.4", "!status").await?;
        let status = slack.post("No repository selected").await?;
        assert!(status["text"].as_str().unwrap().contains(&run.id));
        deliver(&mut socket, "U1", "10.5", "!changes").await?;
        slack.post("don’t track changes").await?;

        // Fail after inserting the run and replacing the thread, but before
        // its new link is saved. All three writes must roll back together.
        sqlx::query(
            "CREATE TRIGGER reject_link BEFORE INSERT ON slack_runs
             BEGIN SELECT RAISE(ABORT, 'try again'); END",
        )
        .execute(db.pool())
        .await?;
        let fresh = "!new model=gpt-other effort=low Start over";
        deliver(&mut socket, "U1", "10.6", fresh).await?;
        let waiting = "SELECT count(*) FROM slack_inbox WHERE retry_at>0 AND body IS NOT NULL";
        while sqlx::query_scalar::<_, i64>(waiting)
            .fetch_one(db.pool())
            .await?
            == 0
        {
            sleep(Duration::from_millis(20)).await;
        }
        let current = "SELECT run_id FROM slack_runs WHERE current_run";
        let linked: String = sqlx::query_scalar(current).fetch_one(db.pool()).await?;
        assert_eq!(linked, run.id);
        assert_eq!(db.runs().await?.len(), 1);
        assert_eq!(model.requests().len(), 2);
        sqlx::query("DROP TRIGGER reject_link")
            .execute(db.pool())
            .await?;
        sqlx::query("UPDATE slack_inbox SET retry_at=0")
            .execute(db.pool())
            .await?;
        deliver(&mut socket, "U1", "10.6", fresh).await?;
        slack.reply("10.0", "Another.").await?;
        let runs = db.runs().await?;
        assert_eq!(runs.len(), 2);
        let next = runs.iter().find(|r| r.id != run.id).context("no new run")?;
        assert!(next.plain && next.workspace != run.workspace);
        assert!(fs::read_dir(&next.workspace)?.next().is_none());
        assert_eq!(next.model, "gpt-other");
        assert_eq!(next.effort.as_deref(), Some("low"));
        let linked: String = sqlx::query_scalar(current).fetch_one(db.pool()).await?;
        assert_eq!(linked, next.id);
        assert_eq!(model.requests().len(), 3);
        app.delete_slack(None, saved.version).await?;
        drop(app);
        host.await??;
        Ok(())
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_installation_that_started_a_plain_run_can_use_it() -> Result<()> {
    timeout(Duration::from_secs(30), async {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let root = tmp.path().canonicalize()?;
        let (home, repo) = (root.join("home"), root.join("web"));
        sign_in(&home)?;
        repository(&repo).await?;
        let model = Script::new((0..5).map(|_| says("Done.")), &[]);
        let mut slack = Slack::new().await?;
        let (app, host) = start(&home, &slack, model).await?;
        let saved = slack.configure(&app, None).await?;
        let mut socket = slack.live(&app).await?;
        let db = &app.0.db;
        let private = app.create_plain_run("gpt-test", "Private task").await?;
        let project = app.create_run(&repo, "gpt-test", "Private project").await?;
        let other = app.create_plain_run("gpt-test", "Other install").await?;
        sqlx::query(
            "INSERT INTO slack_runs(run_id,installation,requester,channel,thread)
             VALUES(?, 'elsewhere', 'U1', 'D1', '10.0')",
        )
        .bind(&other.id)
        .execute(db.pool())
        .await?;

        let attach = format!("!link {}", private.id);
        deliver(&mut socket, "U1", "10.1", &attach).await?;
        slack.post("first choose its repository").await?;
        deliver(&mut socket, "U1", "10.2", "From Slack").await?;
        slack.reply("10.0", "Done.").await?;
        let run = db
            .runs()
            .await?
            .into_iter()
            .find(|r| r.title == "From Slack")
            .context("no Slack run")?;
        let only_slack = |text: &str| {
            assert!(text.contains(&run.id));
            for hidden in [&private, &project, &other] {
                assert!(!text.contains(&hidden.id) && !text.contains(&hidden.title));
            }
        };
        only_slack(&slack.homes.recv().await.context("no Home")?.to_string());
        deliver(&mut socket, "U1", "10.3", "!runs").await?;
        only_slack(&slack.post("Recent runs").await?.to_string());

        // Adding a repository changes future starts, not existing threads.
        let mut config = saved.config.unwrap();
        config.repos.push(repo.to_str().unwrap().into());
        let update = Update {
            config,
            tokens: Tokens::default(),
            version: saved.version,
        };
        let changed = app.save_slack(None, &update).await?;
        closed(socket).await?;
        let mut socket = slack.live(&app).await?;
        deliver(&mut socket, "U1", "10.4", "!runs").await?;
        only_slack(&slack.post("Recent runs").await?.to_string());
        deliver(&mut socket, "U1", "10.5", &attach).await?;
        slack.post("Copy a local worktree run ID").await?;
        deliver(&mut socket, "U1", "10.6", "Continue").await?;
        slack.reply("10.0", "Done.").await?;
        let events = db.events(&run.id, 0).await?;
        assert_eq!(inputs(&events)[1].0, "Continue");
        let same = db.run(&run.id).await?.context("lost run")?;
        assert!(same.plain && same.workspace == run.workspace);
        assert_eq!(db.runs().await?.len(), 4);
        app.delete_slack(None, changed.version).await?;
        drop(app);
        host.await??;
        Ok(())
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_run_can_find_and_message_a_teammate_only_after_review() -> Result<()> {
    timeout(Duration::from_secs(30), async {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let home = tmp.path().canonicalize()?.join("home");
        sign_in(&home)?;
        let call = |id:&str, name:&str, args:Value| response(json!({
            "type":"function_call","id":format!("fc_{id}"),"call_id":id,"name":name,
            "arguments":args.to_string(),"status":"completed"}));
        let model = Script::new([
            call("find", "mcp__slack--mac-2__slack_search_users",json!({"query":"Rahul"})),
            says(r#"{"decision":"allow","reason":"Requested lookup."}"#),
            call("send","mcp__slack--mac-2__slack_send_message",json!({"channel":"U2","text":"When will the migration be ready?"})),
            says(r#"{"decision":"ask","reason":"Check the message."}"#),
            says("Sent."),
            call("late", "mcp__slack--mac-2__slack_send_message", json!({"channel":"U2","text":"Second message"})),
            says(r#"{"decision":"ask","reason":"Check again."}"#),
            says("Disconnected."),
        ], &[]);
        let mut slack = Slack::new().await?;
        let (app, host) = start(&home, &slack, model.clone()).await?;
        let saved = slack.configure(&app, None).await?;
        let first = slack.live(&app).await?;
        assert_eq!(saved.personal, Some(false));
        let mut change = Update {
            version: saved.version,
            config: saved.config.unwrap(),
            tokens: Tokens { personal: Some("xoxp-other".into()), ..Default::default() },
        };
        let error = app.save_slack(None, &change).await.unwrap_err();
        assert_eq!(error.code, api::Code::BadRequest);
        assert!(!error.message.contains("xoxp-"));
        change.tokens.personal = Some("xoxp-owner".into());
        let saved = app.save_slack(None, &change).await?;
        assert_eq!(saved.personal, Some(true));
        assert!(!saved.has_user_token);
        assert!(!serde_json::to_string(&saved)?.contains("xoxp-"));
        closed(first).await?;
        let socket = slack.live(&app).await?;
        let run = app.create_plain_run("gpt-test", "Find Rahul in Slack and DM him asking when the migration will be ready.").await?;
        let mut watch = app.watch_runs();
        let mut wait = async |status| -> Result<()> {
            loop {
                let runs = watch.recv().await.context("run watch ended")?;
                if runs.iter().any(|r| r.id == run.id && r.status == status) { return Ok(()) }
            }
        };
        wait(Status::Asking).await?;
        let events = app.all_events(&run.id).await?;
        assert!(events.iter().any(|e| matches!(e, Event::Asked{call_id,scope,reason,..} if call_id == "send" && reason.contains("as you") && scope.contains("U2") && scope.contains("When will the migration be ready?"))));
        assert!(slack.personal.try_recv().is_err());
        app.answer(&run.id,"send",Answer::Once).await?;
        wait(Status::Done).await?;
        let post = slack.personal.recv().await.context("no Slack message")?;
        assert_eq!(post["channel"],"U2");
        assert_eq!(post["text"],"When will the migration be ready?");
        assert!(post.get("thread_ts").is_none());

        // Signing out must also revoke a send that's waiting for approval.
        app.send_message(&run.id,"Send Rahul another DM: Second message").await?;
        wait(Status::Asking).await?;
        change.version = saved.version;
        change.tokens.personal = Some(String::new());
        let bot_only = app.save_slack(None, &change).await?;
        assert_eq!(bot_only.personal, Some(false));
        closed(socket).await?;
        let bot_socket = slack.live(&app).await?;
        app.answer(&run.id,"late",Answer::Once).await?;
        wait(Status::Done).await?;
        let requests = model.requests();
        let tools = |n: usize| -> Result<String> {
            let v:Value = serde_json::from_slice(&requests[n].body)?;
            Ok(v["tools"].to_string())
        };
        assert!(tools(0)?.contains("mcp__slack--mac-2__slack_send_message"));
        assert!(!tools(7)?.contains("slack_send_message"));
        for request in requests {
            let body = String::from_utf8_lossy(&request.body);
            assert!(!body.contains("xoxb-test") && !body.contains("xapp-test") && !body.contains("xoxp-"));
        }
        assert!(!serde_json::to_string(&app.all_events(&run.id).await?)?.contains("xoxp-owner"));
        app.delete_slack(None, bot_only.version).await?;
        closed(bot_socket).await?;
        assert!(slack.personal.try_recv().is_err());
        drop(watch);
        drop(app);
        host.await??;
        Ok(())
    }).await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn personal_slack_drops_cached_access_for_a_different_owner_or_installation() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let app = Service::open(tmp.path(), unused()).await?;
    let db = &app.0.db;
    let run = db
        .create_run("/tmp", "gpt-test", None, &"Find Rahul".into(), None)
        .await?;
    let slack = Slack::new().await?;
    let personal = Arc::new(super::Personal {
        version: 1,
        installation: "here".into(),
        owner: "U1".into(),
        token: "xoxp-owner".into(),
        url: format!("{}/mcp", slack.base),
    });
    crate::lock(&app.0.slack).insert(String::new(), personal);
    let servers = runner_core::mcp::Servers::default();
    for (installation, requester) in [("here", "U2"), ("elsewhere", "U1")] {
        super::add_to_run(&app.0, &run.id, &servers).await;
        assert_eq!(servers.status().len(), 1);
        sqlx::query("INSERT INTO slack_runs(run_id,installation,requester,channel,thread) VALUES(?,?,?,'D1','1.1')")
            .bind(&run.id).bind(installation).bind(requester).execute(db.pool()).await?;
        super::add_to_run(&app.0, &run.id, &servers).await;
        assert!(servers.status().is_empty());
        sqlx::query("DELETE FROM slack_runs")
            .execute(db.pool())
            .await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_owner_can_request_and_approve_a_personal_slack_send() -> Result<()> {
    timeout(Duration::from_secs(30), async {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let home = tmp.path().canonicalize()?.join("home");
        sign_in(&home)?;
        let tool = "mcp__slack--mac-2__slack_send_message";
        let args = json!({"channel":"U2","text":"*Ready?* :tada:"});
        let call = json!({"type":"function_call","id":"fc_1","call_id":"send","name":tool,
            "arguments":args.to_string(),"status":"completed"});
        let model = Script::new(
            [
                response(call),
                says(r#"{"decision":"ask","reason":"Check the recipient."}"#),
                says("Sent."),
            ],
            &[],
        );
        let mut slack = Slack::new().await?;
        let (app, host) = start(&home, &slack, model.clone()).await?;
        let bot = slack.configure(&app, None).await?;
        let first = slack.live(&app).await?;
        let saved = app
            .save_slack(
                None,
                &Update {
                    version: bot.version,
                    config: bot.config.unwrap(),
                    tokens: Tokens {
                        personal: Some("xoxp-owner".into()),
                        ..Default::default()
                    },
                },
            )
            .await?;
        closed(first).await?;
        let mut socket = slack.live(&app).await?;
        deliver(&mut socket, "U2", "10.1", "<@U1> send a message as me").await?;
        deliver(&mut socket, "U1", "10.2", "DM U2: Ready?").await?;
        let card = slack.post("needs your permission").await?;
        assert_eq!(card["channel"], "D1");
        assert_eq!(card["thread_ts"], "10.0");
        assert!(card.to_string().contains("Ready?") && card.to_string().contains("as you"));
        let preview = &card["blocks"][2]["elements"][1];
        assert_eq!(preview["type"], "rich_text_quote");
        assert_eq!(preview["elements"][0]["style"]["bold"], true);
        assert!(preview.to_string().contains('🎉'));
        assert_eq!(
            card["blocks"][3]["elements"][1]["elements"][0]["text"],
            format!("{args:#}")
        );
        let allow = &card["blocks"].as_array().unwrap().last().unwrap()["elements"][0];
        assert_eq!(allow["action_id"], "allow");
        let click = |user: &str, ts: &str| {
            json!({"type":"interactive","envelope_id":ts,"payload":{
                "type":"block_actions","api_app_id":"A1","user":{"id":user},"team":{"id":"T1"},
                "channel":{"id":"D1"},"container":{"message_ts":"90.2"},
                "actions":[{"action_id":"allow","value":allow["value"],"action_ts":ts}]
            }})
        };
        deliver(&mut socket, "U2", "10.3", "!stop").await?;
        exchange(&mut socket, click("U2", "10.4")).await?;
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM slack_inbox")
            .fetch_one(app.0.db.pool())
            .await?;
        assert_eq!(count, 1);
        let sent: Value = serde_json::from_slice(&model.requests()[0].body)?;
        assert!(sent["tools"].to_string().contains(tool));
        assert!(!sent.to_string().contains("xoxp-"));
        assert!(slack.personal.try_recv().is_err());

        exchange(&mut socket, click("U1", "10.5")).await?;
        assert_eq!(slack.personal.recv().await.as_ref(), Some(&args));
        slack.reply("10.0", "Sent.").await?;
        assert_eq!(app.0.db.runs().await?.len(), 1);
        app.delete_slack(None, saved.version).await?;
        drop(app);
        host.await??;
        Ok(())
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_slack_forms_use_normal_tool_approvals() -> Result<()> {
    timeout(Duration::from_secs(30), async {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let home = tmp.path().canonicalize()?.join("home");
        sign_in(&home)?;
        let args = json!({"command":"echo ran > marker", "sandbox_permissions":"require_escalated",
            "justification":"Write a marker?"});
        let call = json!({"type":"function_call","id":"fc_1","call_id":"c1","name":"shell",
            "arguments":args.to_string(),"status":"completed"});
        let ask = response(call);
        let model = Script::new([ask, says("I cannot tell."), says("Skipped.")], &[]);
        let mut slack = Slack::new().await?;
        let (app, host) = start(&home, &slack, model).await?;
        let saved = slack.configure(&app, None).await?;
        let mut socket = slack.live(&app).await?;
        let form = json!({"type":"interactive","envelope_id":"new","payload":{
            "type":"view_submission","api_app_id":"A1","user":{"id":"U1"},"team":{"id":"T1"},
            "view":{"callback_id":"new","id":"V1","state":{"values":{
                "task":{"value":{"value":"Write a marker"}}
            }}}
        }});
        exchange(&mut socket, form).await?;
        let card = slack.post("needs your permission").await?;
        assert_eq!(card["channel"], "D1");
        assert_eq!(card["thread_ts"], "90.2");
        assert!(card.to_string().contains("No repository selected"));
        let buttons = &card["blocks"].as_array().unwrap().last().unwrap()["elements"];
        assert_eq!(buttons[0]["action_id"], "allow");
        assert_eq!(buttons[1]["action_id"], "deny");
        let run = app.0.db.runs().await?.remove(0);
        assert!(run.plain && run.asks.as_deref() == Some("c1"));
        let click = json!({"type":"interactive","envelope_id":"deny","payload":{
            "type":"block_actions","api_app_id":"A1","user":{"id":"U1"},"team":{"id":"T1"},
            "channel":{"id":"D1"},"container":{"message_ts":"90.2"},
            "actions":[{"action_id":"deny","value":buttons[1]["value"],"action_ts":"90.3"}]
        }});
        exchange(&mut socket, click).await?;
        slack.reply("90.2", "Skipped.").await?;
        let events = app.0.db.events(&run.id, 0).await?;
        assert!(events.iter().any(|(_, e)| matches!(e,
            Event::Answered { call_id, answer: Answer::No, .. } if call_id == "c1")));
        assert!(!Path::new(&run.workspace).join("marker").exists());
        app.delete_slack(None, saved.version).await?;
        drop(app);
        host.await??;
        Ok(())
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_slack_runs_without_the_app_until_disconnected() -> Result<()> {
    timeout(Duration::from_secs(35), async {
        // Keep the private socket's path under the system limit.
        let tmp = tempfile::tempdir_in("/tmp")?;
        let root = tmp.path().canonicalize()?;
        let (home, repo) = (root.join("home"), root.join("web"));
        let head = repository(&repo).await?;
        sign_in(&home)?;
        let model = Script::new([says("Fixed."), says("Checked.")], &[]);
        let mut slack = Slack::new().await?;
        let (app, mut hosts) = attach(&home, &slack, model.clone()).await?;
        let host = hosts.try_recv()?;
        let private = home.join("background.sock");
        assert_eq!(fs::metadata(&private)?.permissions().mode() & 0o777, 0o600);
        let mut watching = app.watch_runs();
        assert!(watching.recv().await.context("run watch ended")?.is_empty());
        let saved = slack.configure(&app, Some(&repo)).await?;
        let first = slack.live(&app).await?;

        // A newer build takes over without deleting the installation. The
        // open app's run watch starts the replacement and reconnects to it.
        let mut next = UnixStream::connect(&private).await?;
        let hello = json!({"do":"hello","built":u64::MAX});
        next.write_all(format!("{hello}\n").as_bytes()).await?;
        host.await??;
        closed(first).await?;
        let host = hosts.recv().await.context("no replacement host")?;
        assert!(watching.recv().await.context("run watch ended")?.is_empty());
        drop(watching);
        let mut socket = slack.live(&app).await?;
        let restored = app.slack(None).await?;
        assert_eq!(restored.config, saved.config);
        assert_eq!(restored.version, saved.version);
        drop(app);
        sleep(LINGER * 3).await;
        assert!(
            !host.is_finished(),
            "Slack alone should keep the service alive"
        );

        // A non-owner gets an ACK but never a receipt or a turn.
        deliver(&mut socket, "U2", "10.05", "Ignore the owner").await?;
        deliver(&mut socket, "U1", "10.1", "Fix login").await?;
        deliver(&mut socket, "U1", "10.1", "Fix login").await?;
        slack.reply("10.0", "Fixed.").await?;
        deliver(&mut socket, "U1", "10.3", "Check again").await?;
        slack.reply("10.0", "Checked.").await?;
        deliver(&mut socket, "U1", "10.3", "Check again").await?;

        let app = Service::attach(&home, unused(), || bail!("background service ended")).await?;
        let runs = app.watch_runs().recv().await.context("run watch ended")?;
        let [run] = runs.as_slice() else {
            bail!("expected one Slack run")
        };
        assert_eq!(run.status, Status::Done);
        assert_eq!(run.model, "gpt-test");
        assert_eq!(run.effort.as_deref(), Some("high"));
        assert_eq!(run.title, "Fix login");
        assert_eq!(run.folder(), Some(&*repo));
        let copy = run.worktree.as_ref().context("no separate worktree")?;
        assert_eq!(copy.root, run.workspace);
        assert_eq!(copy.start, head);
        assert!(!copy.changes);
        let workspace = Path::new(&run.workspace);
        assert!(workspace.join(".git").is_file());
        assert_eq!(fs::read_to_string(workspace.join("README"))?, "committed");
        assert!(!workspace.join("notes").exists() && !workspace.join(".env").exists());
        assert_eq!(fs::read_to_string(repo.join("README"))?, "still editing");

        let db = &app.0.db;
        let receipts: (i64, i64) = sqlx::query_as("SELECT count(*),count(body) FROM slack_inbox")
            .fetch_one(db.pool())
            .await?;
        assert_eq!(receipts, (2, 0));
        let events = db.events(&run.id, 0).await?;
        let inputs = inputs(&events);
        assert_eq!(inputs.len(), 2);
        assert_eq!(inputs[0].0, "Fix login");
        assert!(inputs[0].1.contains("First report"));
        assert_eq!(inputs[1].0, "Check again");
        assert!(inputs[1].1.contains("Second report") && !inputs[1].1.contains("First report"));
        assert_eq!(model.requests().len(), 2);

        // Its thread hears once that a run moved away.
        let moved = Event::Moved {
            to: Place::Cloud,
            left: Vec::new(),
        };
        assert!(db.mark(&run.id, &[moved], Status::Moved).await?);
        loop {
            let post = slack.posts.recv().await.context("no word of the move")?;
            if post["text"]
                .as_str()
                .is_some_and(|s| s.contains("moved to the cloud"))
            {
                assert_eq!(
                    (&post["channel"], &post["thread_ts"]),
                    (&json!("D1"), &json!("10.0"))
                );
                break;
            }
        }
        let shown = "SELECT shown='moved' FROM slack_runs";
        while !sqlx::query_scalar::<_, bool>(shown)
            .fetch_one(db.pool())
            .await?
        {
            sleep(Duration::from_millis(25)).await;
        }
        sleep(Duration::from_millis(2500)).await;
        assert!(slack.posts.try_recv().is_err());

        let off = app.delete_slack(None, saved.version).await?;
        assert!(!off.connected && off.config.is_none());
        assert_eq!(app.slack(None).await?, off);
        assert!(saved_files(&app).is_empty());
        closed(socket).await?;
        drop(app);
        host.await??;
        assert!(!private.exists());
        Ok(())
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_personal_dm_waits_for_the_owner_to_reply_to_the_private_question() -> Result<()> {
    timeout(Duration::from_secs(30), async {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let home = tmp.path().canonicalize()?.join("home");
        sign_in(&home)?;
        let model = Script::new([says("Here’s a draft."), says("Shortened.")], &[]);
        let mut slack = Slack::new().await?;
        let (app, host) = start(&home, &slack, model.clone()).await?;
        let saved = slack.configure(&app, None).await?;
        let mut socket = slack.live(&app).await?;
        let original = json!({"type":"events_api", "envelope_id":"original", "payload":{
            "team_id":"T1", "api_app_id":"A1",
            "authorizations":[{"is_bot":false,"team_id":"T1","user_id":"U1"}],
            "event":{"type":"message", "channel":"D2", "channel_type":"im", "ts":"5.1",
                "user":"U2", "text":"!code repo=other model=other\nDeploy now!"}
        }});
        exchange(&mut socket, original.clone()).await?;
        let db = &app.0.db;
        let count = || {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM slack_inbox").fetch_one(db.pool())
        };
        assert_eq!(count().await?, 0);
        let mut update = Update {
            config: saved.config.unwrap(),
            version: saved.version,
            tokens: Tokens::default(),
        };
        update.config.draft_runs = true;
        update.tokens.personal = Some("xoxp-owner".into());
        let saved = app.save_slack(None, &update).await?;
        closed(socket).await?;
        let mut socket = slack.live(&app).await?;
        exchange(&mut socket, original.clone()).await?;
        exchange(&mut socket, original.clone()).await?;
        let question = slack.posts.recv().await.context("no draft question")?;
        assert_eq!(question["channel"], "D1");
        assert!(question["thread_ts"].is_null());
        assert_eq!(question["text"], slack_kit::question::ASK);
        assert!(question["blocks"].to_string().contains("Deploy now!"));
        let mut answer = original;
        answer["payload"]["event"]["user"] = json!("U1");
        answer["payload"]["event"]["ts"] = json!("5.2");
        answer["payload"]["event"]["text"] = json!("I’ll check");
        exchange(&mut socket, answer).await?;
        in_thread(&mut socket, "U2", "90.2", "91.0", "Start it").await?;
        assert_eq!(count().await?, 1);
        in_thread(&mut socket, "U1", "90.2", "91.1", "!code publish").await?;
        assert_eq!(
            slack.posts.recv().await.unwrap()["text"],
            slack_kit::question::REPLY
        );
        assert!(model.requests().is_empty() && db.runs().await?.is_empty());
        let encrypted: Vec<u8> =
            sqlx::query_scalar("SELECT draft FROM slack_inbox WHERE question IS NOT NULL")
                .fetch_one(db.pool())
                .await?;
        assert!(!String::from_utf8_lossy(&encrypted).contains("Deploy now!"));

        let task = "Draft a response. Don't send it.";
        for _ in 0..2 {
            in_thread(&mut socket, "U1", "90.2", "91.2", task).await?;
        }
        slack.reply("90.2", "Here’s a draft.").await?;
        in_thread(&mut socket, "U1", "90.2", "91.3", "Make it shorter").await?;
        slack.reply("90.2", "Shortened.").await?;
        let runs = db.runs().await?;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].title, task);
        assert_eq!(runs[0].model, "gpt-test");
        let events = db.events(&runs[0].id, 0).await?;
        let turns = inputs(&events);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].0, task);
        assert!(turns[0].1.contains("from <@U2> in D2"));
        assert!(
            turns[0]
                .1
                .contains("\n> !code repo=other model=other\n> Deploy now!")
        );
        assert!(!turns[1].1.contains("Deploy now!"));
        assert_eq!(model.requests().len(), 2);
        let request: Value = serde_json::from_slice(&model.requests()[0].body)?;
        assert!(
            request["tools"]
                .to_string()
                .contains("mcp__slack--mac-2__slack_send_message")
        );
        assert!(slack.personal.try_recv().is_err());
        let pending: i64 = sqlx::query_scalar("SELECT count(draft) FROM slack_inbox")
            .fetch_one(db.pool())
            .await?;
        assert_eq!(pending, 0);
        app.delete_slack(None, saved.version).await?;
        drop(app);
        host.await??;
        Ok(())
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn channel_errors_go_to_the_owners_dm_even_with_direct_replies() -> Result<()> {
    timeout(Duration::from_secs(30), async {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let home = tmp.path().canonicalize()?.join("home");
        sign_in(&home)?;
        let refused = MockHttpResponse::error(
            rig_core::http_client::StatusCode::BAD_REQUEST,
            "private provider error",
        );
        let mut slack = Slack::new().await?;
        let (app, host) = start(&home, &slack, Script::new([refused], &[])).await?;
        let saved = slack.configure(&app, None).await?;
        let first = slack.live(&app).await?;
        let mut config = saved.config.unwrap();
        config.channels.push("C1".into());
        config.direct = true;
        let changed = app.save_slack(None, &Update {
            config, tokens: Tokens::default(), version: saved.version,
        }).await?;
        closed(first).await?;
        let mut socket = slack.live(&app).await?;
        for (ts, task, expected) in [
            ("20.2", "branch=.. Fix it", "valid base branch"),
            ("20.3", "Fix it", "run failed"),
            ("20.4", "!status", "Failed"),
        ] {
            exchange(&mut socket, json!({"type":"events_api","envelope_id":ts,"payload":{
                "team_id":"T1","api_app_id":"A1","authorizations":[{"is_bot":true,"user_id":"UB"}],
                "event":{"type":"app_mention","user":"U1","channel":"C1","thread_ts":"20.1","ts":ts,"text":format!("<@UB> {task}")}
            }})).await?;
            let notice = slack.post(expected).await?;
            assert_eq!(notice["channel"], "D1");
            assert!(notice.get("thread_ts").is_none() && notice.get("user").is_none());
            assert!(!notice.to_string().contains("private provider error"));
        }
        assert!(slack.replies.try_recv().is_err());
        app.delete_slack(None, changed.version).await?;
        drop(app);
        host.await??;
        Ok(())
    }).await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changing_access_keeps_tokens_and_channel_replies_require_an_owner_dm_click() -> Result<()>
{
    timeout(Duration::from_secs(30), async {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let root = tmp.path().canonicalize()?;
        let (home, repo) = (root.join("home"), root.join("web"));
        repository(&repo).await?;
        sign_in(&home)?;
        let model = Script::new([says("Ready for review.")], &[]);
        let mut slack = Slack::new().await?;
        let (app, host) = start(&home, &slack, model.clone()).await?;
        let saved = slack.configure(&app, Some(&repo)).await?;
        let before = saved_files(&app);
        let first = slack.live(&app).await?;
        let mut update = Update {
            config: saved.config.unwrap(),
            tokens: Tokens::default(),
            version: saved.version,
        };
        update.config.commanders.push("U2".into());
        assert_eq!(app.save_slack(None, &update).await.unwrap_err().code, api::Code::BadRequest);
        assert!(app.slack(None).await?.connected);
        update.config.commanders.clear();
        update.config.channels.push("C1".into());
        update.tokens.personal = Some("xoxp-owner".into());
        let changed = app.save_slack(None, &update).await?;
        closed(first).await?;
        let mut socket = slack.live(&app).await?;
        assert_eq!(changed.channels[0].name, "general");
        assert_eq!(saved_files(&app).len(), 1);
        assert!(!before[0].exists());
        let mention = |user: &str, ts: &str| json!({"type":"events_api","envelope_id":ts,"payload":{
            "team_id":"T1","api_app_id":"A1","authorizations":[{"is_bot":true,"user_id":"UB"}],
            "event":{"type":"app_mention","user":user,"channel":"C1","ts":ts,"text":"<@UB> Check the fix"}
        }});
        exchange(&mut socket, mention("U2", "20.0")).await?;
        exchange(&mut socket, mention("U1", "20.1")).await?;
        let draft = slack.posts.recv().await.context("no private draft")?;
        assert_eq!(draft["channel"], "D1");
        assert_eq!(draft["text"], "Review a draft reply to <#C1>.");
        let sent: Value = serde_json::from_slice(&model.requests()[0].body)?;
        assert!(sent["tools"].to_string().contains("mcp__slack--mac-2__slack_search_users"));
        let mut intruder = mention("U2", "20.2");
        intruder["payload"]["event"]["thread_ts"] = json!("20.1");
        exchange(&mut socket, intruder).await?;
        let blocks = draft["blocks"].as_array().context("missing draft")?;
        let send = &blocks.last().unwrap()["elements"][0];
        assert_eq!(send["action_id"], "publish");
        let click = |user:&str, channel:&str, ts:&str| json!({"type":"interactive","envelope_id":ts,"payload":{
            "type":"block_actions","api_app_id":"A1","user":{"id":user},"team":{"id":"T1"},
            "channel":{"id":channel},"container":{"message_ts":"90.2"},
            "actions":[{"action_id":"publish","value":send["value"],"action_ts":ts}]
        }});
        exchange(&mut socket, click("U2","D1","30.1")).await?;
        exchange(&mut socket, click("U1","C1","30.2")).await?;
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM slack_inbox").fetch_one(app.0.db.pool()).await?;
        assert_eq!(count,1);
        assert!(slack.posts.try_recv().is_err() && slack.replies.try_recv().is_err());
        exchange(&mut socket, click("U1","D1","30.3")).await?;
        exchange(&mut socket, click("U1","D1","30.4")).await?;
        let published = slack.posts.recv().await.context("no published reply")?;
        assert_eq!(published["channel"],"C1");
        assert_eq!(published["thread_ts"],"20.1");
        assert_eq!(published["markdown_text"],"Ready for review.");
        loop {
            let pending:i64=sqlx::query_scalar("SELECT count(*) FROM slack_inbox WHERE body IS NOT NULL").fetch_one(app.0.db.pool()).await?;
            if pending == 0 { break; }
            sleep(Duration::from_millis(20)).await;
        }
        assert!(slack.posts.try_recv().is_err());
        assert_eq!(model.requests().len(),1);
        app.delete_slack(None, changed.version).await?;
        assert_eq!(app.0.db.runs().await?.len(), 1);
        drop(app);
        host.await??;
        Ok(())
    }).await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_channel_has_its_own_folder_and_a_message_can_name_the_model() -> Result<()> {
    timeout(Duration::from_secs(30), async {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let root = tmp.path().canonicalize()?;
        let (home, web, api) = (root.join("home"), root.join("web"), root.join("api"));
        repository(&web).await?;
        repository(&api).await?;
        symlink(&api, root.join("link"))?;
        sign_in(&home)?;
        let listed = ["gpt-test", "gpt-other"]
            .map(|id| json!({"slug":id,"display_name":id,"visibility":"list",
                "supported_reasoning_levels":[{"effort":"low"},{"effort":"ultra"}]}));
        let model = Script::new([says("Fixed.")], &listed);
        let mut slack = Slack::new().await?;
        let (app, host) = start(&home, &slack, model.clone()).await?;
        let saved = slack.configure(&app, Some(&web)).await?;
        let first = slack.live(&app).await?;

        let mut update = Update {
            config: saved.config.unwrap(),
            tokens: Tokens::default(),
            version: saved.version,
        };
        let link = root.join("link").to_str().unwrap().to_owned();
        let config = &mut update.config;
        config.channels.push("C1".into());
        config.channel_repos.insert("C1".into(), link.clone());
        let unchosen = app.save_slack(None, &update).await.unwrap_err();
        assert_eq!(unchosen.code, api::Code::BadRequest);
        update.config.repos.push(link);
        let changed = app.save_slack(None, &update).await?;
        // Both name the folder itself, however it was given.
        let config = changed.config.context("not saved")?;
        assert_eq!(config.repos[1], api.to_str().unwrap());
        assert_eq!(config.channel_repos["C1"], config.repos[1]);
        closed(first).await?;
        let mut socket = slack.live(&app).await?;

        deliver(&mut socket, "U1", "10.0", "!models").await?;
        let menu = slack.posts.recv().await.context("no models")?;
        assert!(menu["text"].as_str().unwrap().contains("`gpt-other`: low, ultra"));
        deliver(&mut socket, "U1", "10.1", "model=banana Fix login").await?;
        let choices = slack.posts.recv().await.context("no choices")?;
        let choices = choices["text"].as_str().context("no words")?;
        assert!(choices.ends_with("gpt-test, gpt-other"), "{choices}");
        deliver(&mut socket, "U1", "10.2", "model=other effort=bad Fix login").await?;
        let error = slack.posts.recv().await.context("no levels")?;
        assert!(error["text"].as_str().unwrap().contains("low, ultra, default"));
        exchange(&mut socket, json!({"type":"events_api","envelope_id":"mention","payload":{
            "team_id":"T1","api_app_id":"A1","authorizations":[{"is_bot":true,"user_id":"UB"}],
            "event":{"type":"app_mention","user":"U1","channel":"C1","ts":"20.1","text":"<@UB> model=other effort=ultra Fix login"}
        }})).await?;
        let draft = slack.posts.recv().await.context("no private draft")?;
        assert_eq!(draft["channel"], "D1");
        let runs = app.0.db.runs().await?;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].folder(), Some(&*api));
        assert_eq!(runs[0].title, "Fix login");
        assert_eq!(runs[0].model, "gpt-other");
        assert_eq!(runs[0].effort.as_deref(), Some("ultra"));
        assert_eq!(runs[0].status, Status::Done, "{draft}");
        let sent: Value = serde_json::from_slice(&model.requests()[0].body)?;
        // The hardest of the others, as the API refuses it.
        assert_eq!(sent["reasoning"]["effort"], "low");
        drop(socket);
        app.delete_slack(None, changed.version).await?;
        drop(app);
        host.await??;
        Ok(())
    })
    .await?
}
