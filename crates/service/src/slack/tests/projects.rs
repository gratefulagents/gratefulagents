//! A project with a Slack of its own, and one that is used for something else.

use api::slack::{Connection, Move};
use rig_core::http_client::{self, LazyBody, MultipartForm, Request, Response, StreamingResponse};
use runner_core::mcp::Servers;
use runner_core::project::{MAX_WORKSPACES, Notes, Organize, Workspace};

use super::super::{Manager, Request as Ask};
use super::*;

fn here(folder: &Path) -> Workspace {
    Workspace {
        location: folder.to_str().unwrap().into(),
        branch: String::new(),
    }
}

async fn project(app: &Service, name: &str, folder: Option<&Path>) -> Result<String> {
    let create = Organize::Create {
        name: name.into(),
        workspace: folder.map(here),
    };
    let project = app.organize_project(&create).await?;
    let id = project.id.context("not saved")?;
    let notes = Notes {
        brief: format!("{name} ships on Fridays."),
        ..Notes::default()
    };
    app.save_project_by_id(&id, project.version, &notes).await?;
    Ok(id)
}

fn tokens(app: &str) -> Tokens {
    Tokens {
        app: format!("xapp-{app}"),
        bot: format!("xoxb-{app}"),
        ..Tokens::default()
    }
}

fn attach(id: &str, folder: &Path) -> Organize {
    Organize::Attach {
        id: id.into(),
        workspace: here(folder),
    }
}

fn config() -> Config {
    Config {
        team: "T1".into(),
        owner: "U1".into(),
        // Neither is for the user to say here.
        repos: vec!["/somewhere/else".into()],
        branch: String::new(),
        model: "gpt-test".into(),
        ..Config::default()
    }
}

/// A model that replies by what it is asked, as several runs ask at once.
#[derive(Clone)]
struct Replies(fn(&Value) -> MockHttpResponse);

impl HttpClientExt for Replies {
    fn send(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = http_client::Result<Response<LazyBody>>> + Send + 'static {
        let none = SequencedHttpClient::new([MockHttpResponse::success(r#"{"models":[]}"#)]);
        async move { none.send(request).await }
    }

    fn send_multipart(
        &self,
        request: Request<MultipartForm>,
    ) -> impl Future<Output = http_client::Result<Response<LazyBody>>> + Send + 'static {
        let none = SequencedHttpClient::default();
        async move { none.send_multipart(request).await }
    }

    fn send_streaming(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = http_client::Result<StreamingResponse>> + Send {
        let asked = serde_json::from_slice(request.body()).unwrap_or_default();
        let one = SequencedHttpClient::new([(self.0)(&asked)]);
        async move { one.send_streaming(request).await }
    }
}

/// What the model was sent the `n`th time.
fn sent(model: &Script, n: usize) -> Value {
    serde_json::from_slice(&model.requests()[n].body).unwrap()
}

async fn over(host: JoinHandle<Result<()>>, app: Service) -> Result<()> {
    drop(app);
    host.await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_projects_own_slack_works_in_its_folders_and_reaches_its_conversation() -> Result<()> {
    timeout(Duration::from_secs(60), async {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let root = tmp.path().canonicalize()?;
        let (home, web, api) = (root.join("home"), root.join("web"), root.join("api"));
        repository(&web).await?;
        repository(&api).await?;
        sign_in(&home)?;
        let words = [
            "Fixed.",
            "All quiet.",
            "Still quiet.",
            "Nothing.",
            "Checked.",
            "Ready.",
            "Friday.",
        ];
        let model = Script::new(words.map(says), &[]);
        let mut slack = Slack::new().await?;
        let (app, host) = start(&home, &slack, model.clone()).await?;
        let id = project(&app, "Acme", Some(&web)).await?;

        let update = Update {
            version: 0,
            config: config(),
            tokens: tokens("test"),
        };
        let gone = app.save_slack(Some("gone"), &update).await.unwrap_err();
        assert_eq!(gone.code, api::Code::BadRequest);
        let saved = slack.probe(app.save_slack(Some(&id), &update)).await?;
        let own = saved.config.as_ref().context("not saved")?;
        assert_eq!(own.repos, [web.to_str().unwrap()]);
        assert_eq!(own.branch, "HEAD");
        let greeting = slack.posts.recv().await.context("no welcome")?;
        assert!(greeting["text"].as_str().unwrap().contains("*Acme*"));
        let choices = &greeting["blocks"][1]["elements"];
        assert_eq!(choices[0]["action_id"], "new");
        assert_eq!(choices[1]["action_id"], "project");
        let mut socket = slack.live_for(&app, Some(&id)).await?;
        assert!(app.slack(None).await?.config.is_none());
        let connections = app.slack_connections().await?.unwrap();
        assert_eq!(connections.len(), 1);
        assert_eq!(connections[0].project.as_deref(), Some(&*id));
        assert!(connections[0].status.connected);

        // A run of the project, which knows its notes.
        deliver(&mut socket, "U1", "10.1", "Fix login").await?;
        slack.reply("10.0", "Fixed.").await?;
        let db = &app.0.db;
        let run = db.runs().await?.remove(0);
        assert_eq!(run.folder(), Some(&*web));
        assert!(
            sent(&model, 0)
                .to_string()
                .contains("Acme ships on Fridays.")
        );

        // The conversation goes on wherever the owner writes to it.
        in_thread(
            &mut socket,
            "U1",
            "11.0",
            "11.0",
            "!project How is it going?",
        )
        .await?;
        slack.reply("11.0", "All quiet.").await?;
        let lead = app
            .project_by_id(&id)
            .await?
            .coordinator
            .context("no conversation")?;
        let tools = sent(&model, 1)["tools"].to_string();
        assert!(tools.contains("start_run") && !tools.contains("\"shell\""));
        in_thread(&mut socket, "U1", "12.0", "12.0", "!project And now?").await?;
        slack.reply("12.0", "Still quiet.").await?;
        in_thread(&mut socket, "U1", "11.0", "11.3", "Anything else?").await?;
        slack.reply("11.0", "Nothing.").await?;
        let events = db.events(&lead, 0).await?;
        let said: Vec<_> = inputs(&events).into_iter().map(|(text, _)| text).collect();
        assert_eq!(said, ["How is it going?", "And now?", "Anything else?"]);
        assert_eq!(app.project_by_id(&id).await?.coordinator.as_ref(), Some(&lead));

        // Its threads and those of runs stay apart.
        in_thread(&mut socket, "U1", "11.0", "11.4", "!new Fix it").await?;
        slack.post("with the project’s conversation").await?;
        deliver(&mut socket, "U1", "10.5", "!project Is it fixed?").await?;
        slack.post("has a run of its own").await?;
        in_thread(&mut socket, "U1", "12.0", "12.5", "!status").await?;
        let status = slack.post("Project conversation").await?;
        assert_eq!(status["thread_ts"], "12.0");
        assert_eq!(db.runs().await?.len(), 2);

        // Its folders are those of the project, as they are now.
        app.organize_project(&attach(&id, &api)).await?;
        closed(socket).await?;
        let mut socket = slack.live_for(&app, Some(&id)).await?;
        in_thread(&mut socket, "U1", "13.0", "13.0", "repo=api Check it").await?;
        slack.reply("13.0", "Checked.").await?;
        let checked = db.runs().await?.remove(0);
        assert_eq!(checked.folder(), Some(&*api));

        // The welcome button goes to that same conversation, not a new run.
        let click = json!({"type":"interactive","envelope_id":"click","payload":{
            "type":"block_actions","api_app_id":"A1","user":{"id":"U1"},"team":{"id":"T1"},
            "channel":{"id":"D1"},"trigger_id":"open","actions":[choices[1]]
        }});
        exchange(&mut socket, click).await?;
        let mut view = slack.forms.recv().await.context("no project form")?;
        assert_eq!(view["private_metadata"], id);
        view["id"] = json!("V1");
        view["state"] = json!({"values":{"task":{"value":{"value":"Ready to ship?"}}}});
        let send = json!({"type":"interactive","envelope_id":"submit","payload":{
            "type":"view_submission","api_app_id":"A1","user":{"id":"U1"},"team":{"id":"T1"},"view":view
        }});
        exchange(&mut socket, send.clone()).await?;
        exchange(&mut socket, send).await?;
        slack.reply("90.2", "Ready.").await?;
        in_thread(&mut socket, "U1", "90.2", "90.3", "When?").await?;
        slack.reply("90.2", "Friday.").await?;
        let events = db.events(&lead, 0).await?;
        assert_eq!(&inputs(&events)[3..], &[("Ready to ship?", ""), ("When?", "")]);
        assert_eq!(db.runs().await?.len(), 3);

        // It rests with the project.
        let archive = |archived| Organize::Archive {
            id: id.clone(),
            archived,
        };
        app.organize_project(&archive(true)).await?;
        closed(socket).await?;
        assert!(!app.slack(Some(&id)).await?.connected);
        app.organize_project(&archive(false)).await?;
        let socket = slack.live_for(&app, Some(&id)).await?;
        let off = app.delete_slack(Some(&id), saved.version).await?;
        assert!(off.config.is_none() && off.version > saved.version);
        closed(socket).await?;
        assert!(app.slack_connections().await?.unwrap().is_empty());
        assert!(saved_files(&app).is_empty());
        let left: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM slack_runs) + (SELECT count(*) FROM slack_inbox)
                + (SELECT count(*) FROM slack_project_threads)",
        )
        .fetch_one(db.pool())
        .await?;
        assert_eq!(left, 0);
        over(host, app).await
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_slacks_keep_to_their_own_runs_until_one_is_used_for_the_others() -> Result<()> {
    timeout(Duration::from_secs(60), async {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let root = tmp.path().canonicalize()?;
        let (home, web, api) = (root.join("home"), root.join("web"), root.join("api"));
        repository(&web).await?;
        repository(&api).await?;
        sign_in(&home)?;
        let words = ["For all.", "For Acme.", "Again.", "Mine.", "And again."];
        let model = Script::new(words.map(says), &[]);
        let mut slack = Slack::new().await?;
        let (app, host) = start(&home, &slack, model.clone()).await?;
        let general = slack.configure(&app, None).await?;
        let mut socket = slack.live(&app).await?;
        let id = project(&app, "Acme", None).await?;

        // Two listeners for one app would each hear only half of it.
        let probe = Probe {
            version: 0,
            owner: "U1".into(),
            tokens: tokens("test"),
        };
        let peer = async {
            let mut socket = slack.hello().await.unwrap();
            assert!(matches!(
                socket.try_next().await,
                Ok(Some(Message::Close(_)))
            ));
        };
        let (taken, ()) = tokio::join!(app.check_slack(Some(&id), &probe), peer);
        let taken = taken.unwrap_err();
        assert_eq!(taken.code, api::Code::Conflict);
        assert!(taken.message.contains("all other runs"), "{taken:?}");

        let mut update = Update {
            version: 0,
            config: config(),
            tokens: tokens("other"),
        };
        update.tokens.personal = Some("xoxp-owner".into());
        update.config.conversation = true;
        let peer = async {
            let mut socket = Slack::greet(&slack.other, "A2").await?;
            assert!(matches!(socket.try_next().await?, Some(Message::Close(_))));
            Slack::greet(&slack.other, "A2").await
        };
        let save = async { anyhow::Ok(app.save_slack(Some(&id), &update).await?) };
        let (own, mut other) = tokio::try_join!(save, peer)?;
        while !app.slack(Some(&id)).await?.connected {
            sleep(Duration::from_millis(25)).await;
        }
        assert!(own.config.as_ref().unwrap().repos.is_empty());
        let hello = slack.post("*Acme*").await?;
        let choices = &hello["blocks"][1]["elements"];
        assert_eq!(choices[0]["action_id"], "project");
        assert_eq!(choices[1]["action_id"], "new");
        let listed = app.slack_connections().await?.unwrap();
        let whose: Vec<_> = listed.iter().map(|one| one.project.as_deref()).collect();
        assert_eq!(whose, [None, Some(&*id)]);

        // A DM to each. The project's goes on in it, even without a folder.
        deliver(&mut socket, "U1", "10.1", "A question").await?;
        slack.reply("10.0", "For all.").await?;
        let to_other = |thread: &str, ts: &str, words: &str| {
            let mut dm = dm("U1", thread, ts, words);
            dm["payload"]["api_app_id"] = json!("A2");
            dm["payload"]["authorizations"][0]["user_id"] = json!("UB2");
            dm["payload"]["event"]["channel"] = json!("D9");
            dm
        };
        exchange(&mut other, to_other("10.0", "10.1", "!new Look into it")).await?;
        slack.reply_in("D9", "10.0", "For Acme.").await?;
        exchange(&mut other, to_other("20.0", "20.0", "How is it going?")).await?;
        slack.reply_in("D9", "20.0", "Again.").await?;
        let db = &app.0.db;
        let named = async |title: &str| -> Result<crate::Run> {
            let runs = db.runs().await?;
            runs.into_iter()
                .find(|run| run.title == title)
                .context("no such run")
        };
        assert_eq!(named("A question").await?.project, None);
        assert_eq!(named("Look into it").await?.project.as_ref(), Some(&id));
        assert!(named("Acme").await?.coordinator);
        let tool = format!("mcp__slack--mac-{}__slack_send_message", own.version);
        for (n, own) in [(0, false), (1, true), (2, false)] {
            let sent = sent(&model, n);
            assert_eq!(sent["tools"].to_string().contains(&tool), own, "{n}");
        }
        assert!(
            sent(&model, 1)
                .to_string()
                .contains("Acme ships on Fridays.")
        );
        assert!(!sent(&model, 0).to_string().contains("Acme"));

        // Each has one already.
        let change = |version, from: Option<&str>, to: Option<&str>| Move {
            version,
            from: from.map(Into::into),
            to: to.map(Into::into),
        };
        let both = change(general.version, None, Some(&id));
        let refused = app.move_slack(&both).await.unwrap_err();
        assert_eq!(refused.code, api::Code::Conflict);
        app.delete_slack(Some(&id), own.version).await?;
        closed(other).await?;
        let stale = app
            .move_slack(&change(0, None, Some(&id)))
            .await
            .unwrap_err();
        assert_eq!(stale.code, api::Code::Conflict);

        // The other one takes its place, with its threads and folders.
        let mut config = general.config.context("not saved")?;
        config.repos = vec![web.to_str().unwrap().into(), api.to_str().unwrap().into()];
        let changed = Update {
            version: general.version,
            config,
            tokens: Tokens::default(),
        };
        let general = app.save_slack(None, &changed).await?;
        closed(socket).await?;
        let socket = slack.live(&app).await?;
        project(&app, "Other", Some(&api)).await?;
        let moved = app
            .move_slack(&change(general.version, None, Some(&id)))
            .await?;
        closed(socket).await?;
        let mut socket = slack.live_for(&app, Some(&id)).await?;
        assert!(app.slack(None).await?.config.is_none());
        assert_eq!(
            moved.config.context("not saved")?.repos,
            [web.to_str().unwrap()]
        );
        assert_eq!(app.project_by_id(&id).await?.workspaces, [here(&web)]);
        assert_eq!(named("A question").await?.project.as_ref(), Some(&id));
        deliver(&mut socket, "U1", "10.3", "And this?").await?;
        slack.reply("10.0", "Mine.").await?;
        assert!(
            sent(&model, 3)
                .to_string()
                .contains("Acme ships on Fridays.")
        );

        // And back. The run stays in the project, but no longer hears its notes.
        let moved = app
            .move_slack(&change(moved.version, Some(&id), None))
            .await?;
        closed(socket).await?;
        let mut socket = slack.live(&app).await?;
        let listed = app.slack_connections().await?.unwrap();
        assert!(matches!(&listed[..], [Connection { project: None, .. }]));
        deliver(&mut socket, "U1", "10.4", "And now?").await?;
        slack.reply("10.0", "And again.").await?;
        assert_eq!(named("A question").await?.project.as_ref(), Some(&id));
        let instructions = sent(&model, 4)["instructions"].to_string();
        assert!(!instructions.contains("ships on Fridays"));
        app.delete_slack(None, moved.version).await?;
        over(host, app).await
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_has_only_the_sign_in_of_the_slack_it_belongs_to() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let app = Service::open(&tmp.path().join("home"), unused()).await?;
    let web = tmp.path().canonicalize()?.join("web");
    fs::create_dir(&web)?;
    let id = project(&app, "Acme", Some(&web)).await?;
    let db = &app.0.db;
    let mut runs = Vec::new();
    for folder in [web.to_str().unwrap(), "/tmp"] {
        let task = "Look".into();
        let run = db.create_run(folder, "gpt-test", None, &task, None).await?;
        runs.push(run.id);
    }
    let slack = Slack::new().await?;
    let sign_in = |project: &str, version| {
        let personal = super::super::Personal {
            version,
            installation: format!("of {project}"),
            owner: "U1".into(),
            token: "xoxp-owner".into(),
            url: format!("{}/mcp", slack.base),
        };
        crate::lock(&app.0.slack).insert(project.into(), Arc::new(personal));
    };
    let servers = runner_core::mcp::Servers::default();
    let given = async |run: &str| {
        super::super::add_to_run(&app.0, run, &servers).await;
        let status = servers.status();
        status.into_iter().map(|(name, _)| name).collect::<Vec<_>>()
    };
    sign_in("", 1);
    // Nobody signed in to the project's own yet, but it has one.
    assert_eq!(given(&runs[0]).await, ["slack--mac-1"]);
    let set = "INSERT INTO slack_connections(project,installation,credential,status)
        VALUES(?1,'of ' || ?1,'','{}')";
    sqlx::query(set).bind(&id).execute(db.pool()).await?;
    assert!(given(&runs[0]).await.is_empty());
    sign_in(&id, 2);
    assert_eq!(given(&runs[0]).await, ["slack--mac-2"]);
    assert_eq!(given(&runs[1]).await, ["slack--mac-1"]);
    let link = "INSERT INTO slack_runs(run_id,installation,requester,channel,thread)
        VALUES(?,'of ','U1','D1','1.1')";
    sqlx::query(link).bind(&runs[0]).execute(db.pool()).await?;
    assert!(given(&runs[0]).await.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn work_given_out_from_slack_is_allowed_and_told_of_there() -> Result<()> {
    timeout(Duration::from_secs(60), async {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let root = tmp.path().canonicalize()?;
        let (home, web) = (root.join("home"), root.join("web"));
        repository(&web).await?;
        sign_in(&home)?;
        let model = Replies(|asked| {
            let (input, tools) = (asked["input"].to_string(), asked["tools"].to_string());
            let told = asked["instructions"].as_str().unwrap_or_default();
            if told.contains("You review one action") {
                return says(r#"{"decision":"ask","reason":"Check the task first."}"#);
            }
            if !tools.contains("start_run") {
                return says("The link had expired.");
            }
            if input.contains("The link had expired.") {
                return says("The login works again.");
            }
            if input.contains("function_call_output") {
                return says("Looking into it.");
            }
            let task = json!({"title":"Login","prompt":"Find out why the login fails"});
            response(
                json!({"type":"function_call","id":"fc_1","call_id":"go","name":"start_run",
                "arguments":task.to_string(),"status":"completed"}),
            )
        });
        let mut slack = Slack::new().await?;
        let (app, host) = start(&home, &slack, model).await?;
        let id = project(&app, "Acme", Some(&web)).await?;
        let update = Update {
            version: 0,
            config: Config {
                conversation: true,
                ..config()
            },
            tokens: tokens("test"),
        };
        let saved = slack.probe(app.save_slack(Some(&id), &update)).await?;
        let mut socket = slack.live_for(&app, Some(&id)).await?;

        deliver(&mut socket, "U1", "10.0", "Why does the login fail?").await?;
        let card = slack.post("needs your permission").await?;
        assert_eq!(
            (&card["channel"], &card["thread_ts"]),
            (&json!("D1"), &json!("10.0"))
        );
        let blocks = card["blocks"].as_array().context("no card")?;
        let shown = card.to_string();
        assert!(
            shown.contains("Project conversation") && shown.contains("Title: Login"),
            "{shown}"
        );
        let buttons = &blocks.last().context("no buttons")?["elements"];
        assert_eq!(buttons[0]["action_id"], "allow");
        let click = json!({"type":"interactive","envelope_id":"allow","payload":{
            "type":"block_actions","api_app_id":"A1","user":{"id":"U1"},"team":{"id":"T1"},
            "channel":{"id":"D1"},"container":{"message_ts":"90.2"},
            "actions":[{"action_id":"allow","value":buttons[0]["value"],"action_ts":"90.3"}]
        }});
        exchange(&mut socket, click).await?;
        loop {
            let reply = slack.replies.recv().await.context("no word of it")?;
            assert_eq!(reply["thread_ts"], "10.0");
            if reply["markdown_text"] == "The login works again." {
                break;
            }
            assert_eq!(reply["markdown_text"], "Looking into it.");
        }
        let runs = app.0.db.runs().await?;
        let worker = runs
            .iter()
            .find(|run| run.title == "Login")
            .context("no run")?;
        assert!(worker.delegated && worker.folder() == Some(&*web));
        app.delete_slack(Some(&id), saved.version).await?;
        over(host, app).await
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_was_for_a_projects_conversation_reaches_nothing_else_after_a_move() -> Result<()> {
    timeout(Duration::from_secs(60), async {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let home = tmp.path().canonicalize()?.join("home");
        sign_in(&home)?;
        let mut slack = Slack::new().await?;
        let (app, host) = start(&home, &slack, Replies(|_| says("All quiet."))).await?;
        let acme = project(&app, "Acme", None).await?;
        let other = project(&app, "Other", None).await?;
        let update = Update {
            version: 0,
            config: Config {
                conversation: true,
                ..config()
            },
            tokens: tokens("test"),
        };
        let saved = slack.probe(app.save_slack(Some(&acme), &update)).await?;
        let mut socket = slack.live_for(&app, Some(&acme)).await?;
        // Nobody knows yet that the first begins the conversation.
        for (thread, ts, words) in [
            ("10.0", "10.0", "How is it going?"),
            ("20.0", "20.0", "And the login?"),
            ("10.0", "10.1", "Since when?"),
        ] {
            in_thread(&mut socket, "U1", thread, ts, words).await?;
        }
        let db = &app.0.db;
        let heard = async |count: usize| -> Result<Vec<String>> {
            loop {
                let runs = db.runs().await?;
                if let [lead] = &runs[..] {
                    assert!(lead.coordinator);
                    let events = db.events(&lead.id, 0).await?;
                    let said = inputs(&events).into_iter().map(|(text, _)| text.to_owned());
                    let said: Vec<_> = said.collect();
                    if said.len() == count && lead.status == Status::Done {
                        return Ok(said);
                    }
                }
                sleep(Duration::from_millis(25)).await;
            }
        };
        assert_eq!(
            heard(3).await?,
            ["How is it going?", "And the login?", "Since when?"]
        );

        // Something that waits to be tried again.
        sqlx::query(
            "INSERT INTO slack_inbox(installation,delivery,lane,body,received,retry_at)
             SELECT installation,'msg:D1:10.2','D1:',x'00',received,received+3600000
             FROM slack_inbox LIMIT 1",
        )
        .execute(db.pool())
        .await?;
        let mut version = saved.version;
        let mut at = Some(acme.clone());
        for (ts, to) in [("10.3", None), ("10.4", Some(other)), ("10.5", Some(acme))] {
            let back = at.is_some() && to.is_some();
            let change = Move {
                version,
                from: at,
                to: to.clone(),
            };
            version = app.move_slack(&change).await?.version;
            closed(socket).await?;
            let waiting: i64 = sqlx::query_scalar("SELECT COUNT(body) FROM slack_inbox")
                .fetch_one(db.pool())
                .await?;
            assert_eq!(waiting, 0);
            socket = slack.live_for(&app, to.as_deref()).await?;
            in_thread(&mut socket, "U1", "10.0", ts, "And now?").await?;
            if back {
                // It is the same conversation once the Slack is back.
                assert_eq!(heard(4).await?[3], "And now?");
            } else {
                let refused = slack.post("no longer for").await?;
                assert_eq!(refused["thread_ts"], "10.0");
            }
            assert_eq!(db.runs().await?.len(), 1);
            at = to;
        }
        app.delete_slack(at.as_deref(), version).await?;
        over(host, app).await
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runs_at_work_get_the_sign_in_of_the_slack_they_belong_to_now() -> Result<()> {
    let tmp = tempfile::tempdir_in("/tmp")?;
    let root = tmp.path().canonicalize()?;
    let (home, web) = (root.join("home"), root.join("web"));
    fs::create_dir(&web)?;
    let app = Service::open(&home, unused()).await?;
    let id = project(&app, "Acme", Some(&web)).await?;
    let mut given = Vec::new();
    for folder in [web.to_str().unwrap(), "/tmp"] {
        let task = "Look".into();
        let db = &app.0.db;
        let run = db.create_run(folder, "gpt-test", None, &task, None).await?;
        let servers = Arc::new(Servers::default());
        let all = runner_core::mcp::Allowed::default();
        crate::lock(&app.0.servers).insert(run.id, (servers.clone(), all));
        given.push(servers);
    }
    let names = || {
        let names = |servers: &Arc<Servers>| {
            let status = servers.status();
            status.into_iter().map(|(name, _)| name).collect::<Vec<_>>()
        };
        given.iter().map(names).collect::<Vec<_>>()
    };
    let slack = Slack::new().await?;
    let mut store = Credentials::new(&home);
    store.slack_base.clone_from(&slack.base);
    let manager = Manager::open(app.clone(), store).await?;
    let save = |app| {
        let mut update = Update {
            version: 0,
            config: config(),
            tokens: tokens(app),
        };
        update.config.repos.clear();
        update.tokens.personal = Some("xoxp-owner".into());
        Ask::Save(Box::new(update))
    };
    let of_project = |ask| Ask::Project(id.clone(), Box::new(ask));
    let name = |version: i64| vec![runner_core::mcp::slack::mac(version)];
    let status = |value: Value| serde_json::from_value::<SlackStatus>(value);

    let general = slack.probe(manager.handle(save("test"))).await?;
    let general = status(general)?.version;
    assert_eq!(names(), [name(general), name(general)]);
    let peer = async {
        let mut socket = Slack::greet(&slack.other, "A2").await?;
        assert!(matches!(socket.try_next().await?, Some(Message::Close(_))));
        anyhow::Ok(())
    };
    let own = async { anyhow::Ok(manager.handle(of_project(save("other"))).await?) };
    let (own, ()) = tokio::try_join!(own, peer)?;
    let own = status(own)?.version;
    assert_eq!(names(), [name(own), name(general)]);
    manager.handle(of_project(Ask::Disconnect(own))).await?;
    assert_eq!(names(), [name(general), name(general)]);
    let change = Move {
        version: general,
        from: None,
        to: Some(id.clone()),
    };
    let moved = status(manager.handle(Ask::Move(change)).await?)?.version;
    assert_eq!(names(), [name(moved), vec![]]);
    manager.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slack_stays_where_it_is_if_the_project_has_no_room_for_its_folders() -> Result<()> {
    let tmp = tempfile::tempdir_in("/tmp")?;
    let root = tmp.path().canonicalize()?;
    let (home, web) = (root.join("home"), root.join("web"));
    repository(&web).await?;
    let app = Service::open(&home, unused()).await?;
    let id = project(&app, "Acme", None).await?;
    for n in 0..MAX_WORKSPACES {
        let folder = root.join(format!("part-{n}"));
        fs::create_dir(&folder)?;
        app.organize_project(&attach(&id, &folder)).await?;
    }
    let slack = Slack::new().await?;
    let mut store = Credentials::new(&home);
    store.slack_base.clone_from(&slack.base);
    let manager = Manager::open(app, store).await?;
    let mut update = Update {
        version: 0,
        config: config(),
        tokens: tokens("test"),
    };
    update.config.repos = vec![web.to_str().unwrap().into()];
    update.config.branch = "HEAD".into();
    let saved = manager.handle(Ask::Save(Box::new(update)));
    let saved: SlackStatus = serde_json::from_value(slack.probe(saved).await?)?;
    let change = Move {
        version: saved.version,
        from: None,
        to: Some(id),
    };
    let full = manager.handle(Ask::Move(change)).await.unwrap_err();
    assert_eq!(full.code, api::Code::Conflict);
    assert!(full.message.contains("up to 32 workspaces"), "{full:?}");
    let now: SlackStatus = serde_json::from_value(manager.handle(Ask::Status).await?)?;
    assert_eq!((now.version, now.config), (saved.version, saved.config));
    manager.stop().await;
    Ok(())
}
