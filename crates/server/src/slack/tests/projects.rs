//! A project with a Slack of its own, and one that is used for something else.

use api::slack::Move;
use runner_core::mcp::slack::cloud;
use runner_core::project::{MAX_WORKSPACES, Notes, Workspace};
use slack_kit::input::WITH_ANOTHER;

use super::super::connection::MANAGED;
use super::super::mcp_name;
use super::super::project::Own;
use super::*;

fn at(location: &str, branch: &str) -> Workspace {
    Workspace {
        location: location.into(),
        branch: branch.into(),
    }
}

async fn project(client: &Client, name: &str, workspaces: &[Workspace]) -> Result<String> {
    let create = Organize::Create {
        name: name.into(),
        workspace: None,
    };
    let id = client.organize_project(&create).await?.id;
    let id = id.context("not saved")?;
    for workspace in workspaces {
        client.organize_project(&attach(&id, workspace)).await?;
    }
    let notes = Notes {
        brief: format!("{name} ships on Fridays."),
        ..Notes::default()
    };
    client.save_project_by_id(&id, 0, &notes).await?;
    Ok(id)
}

fn attach(id: &str, workspace: &Workspace) -> Organize {
    Organize::Attach {
        id: id.into(),
        workspace: workspace.clone(),
    }
}

fn mention(ts: &str, text: &str) -> Value {
    json!({"type":"app_mention", "user":"U1", "channel":"C1", "ts":ts, "text":format!("<@UB> {text}")})
}

/// The run called `title`, once there is one.
async fn named(client: &Client, title: &str) -> Result<api::Run> {
    let found = async || {
        let runs = client.runs().await.unwrap();
        runs.into_iter().find(|run| run.title == title)
    };
    common::eventually(title, || async { found().await.is_some() }).await;
    found().await.context("no such run")
}

async fn begun(client: &Client, run: &str) {
    common::eventually("the message arrives", || async {
        client.run(run).await.unwrap().status == api::Status::Running
    })
    .await;
}

impl Fixture {
    /// Wait for the answer `text` in the DM's `thread`.
    async fn answered(&self, thread: &str, text: &str) {
        let here = |post: &Value| {
            post["channel"] == "D1" && post["thread_ts"] == thread && post["markdown_text"] == text
        };
        common::eventually(text, || async {
            self.calls("chat.startStream").iter().any(here)
        })
        .await;
    }

    /// Wait for the `count`th message with the `text` in the DM's `thread`.
    async fn told(&self, thread: &str, text: &str, count: usize) {
        let here = |post: &&Value| {
            post["channel"] == "D1" && post["thread_ts"] == thread && post["text"] == text
        };
        common::eventually(text, || async {
            self.calls("chat.postMessage").iter().filter(here).count() == count
        })
        .await;
    }

    /// The notes of its project that the agent of `run` reads, in its first
    /// turn.
    async fn notes(&self, run: &str) -> Result<Option<String>> {
        let runner = Runner {
            run: run.into(),
            attempt: 1,
        };
        let notes = self.server.load(&runner).await?.project_notes;
        Ok(notes.map(|notes| notes.brief))
    }
}

#[tokio::test]
async fn a_projects_own_slack_works_in_its_repositories_and_reaches_its_conversation() -> Result<()>
{
    let test = Fixture::new().await?;
    timeout(Duration::from_secs(40), async {
        let client = test.client().await?;
        let workspaces = [
            at("https://github.com/team/api", "develop"),
            at("https://github.com/team/web.git", "release/2"),
            at("https://gitlab.com/team/docs", "main"),
        ];
        let id = project(&client, "Acme", &workspaces).await?;
        let mut update = test.update();
        // Neither is for the user to say here.
        update.config.repos = vec!["some/where".into()];
        update.config.branch = "else".into();
        let gone = Uuid::now_v7().to_string();
        let gone = client.save_slack(Some(&gone), &update).await;
        assert_eq!(code(gone), Code::NotFound);
        let saved = test.probed(client.save_slack(Some(&id), &update)).await?;
        let own = saved.config.context("not saved")?;
        assert_eq!(own.repos, ["team/api", "team/web"]);
        assert_eq!(own.branch, "");
        assert!(client.slack(None).await?.config.is_none());
        let mut socket = test.live_for(&client, Some(&id), "A1").await?;

        // Each has the branch it has there, and the first is the default.
        for (ts, text) in [
            ("10.1", "Fix login"),
            ("10.2", "repo=web Fix menu"),
            ("10.3", "repo=docs Fix typo"),
        ] {
            deliver(&mut socket, mention(ts, text)).await?;
        }
        for (title, repo, branch) in [
            ("Fix login", "team/api", "develop"),
            ("Fix menu", "team/web", "release/2"),
        ] {
            let run = named(&client, title).await?;
            assert_eq!(run.repo, format!("https://github.com/{repo}"));
            assert_eq!(run.branch, branch);
            let brief = test.notes(&run.id).await?;
            assert_eq!(brief.as_deref(), Some("Acme ships on Fridays."));
        }
        let unknown = |post: &Value| post.to_string().contains("don’t recognize that repository");
        common::eventually("only GitHub’s are for Slack", || async {
            test.calls("chat.postMessage").iter().any(unknown)
        })
        .await;

        // The project's conversation is one run, whatever the thread.
        deliver(&mut socket, dm("30.1", "!project How is it going?")).await?;
        let lead = named(&client, "Acme").await?;
        assert!(lead.coordinator && lead.repo.is_empty());
        finish(&test.server, &lead.id, 0, "All quiet.").await?;
        test.answered("30.1", "All quiet.").await;
        update.version = saved.version;
        update.tokens = Tokens::default();
        update.config.conversation = true;
        client.save_slack(Some(&id), &update).await?;
        closed(socket).await?;
        let mut socket = test.live_for(&client, Some(&id), "A1").await?;
        deliver(&mut socket, dm("40.1", "And now?")).await?;
        begun(&client, &lead.id).await;
        finish(&test.server, &lead.id, 3, "Still quiet.").await?;
        test.answered("40.1", "Still quiet.").await;
        deliver(&mut socket, dm("50.1", "!new Look into it")).await?;
        let run = named(&client, "Look into it").await?;
        assert!(!run.coordinator && run.branch == "develop");

        // It listens for the project as it is now.
        let app = at("https://github.com/team/app", "main");
        client.organize_project(&attach(&id, &app)).await?;
        closed(socket).await?;
        let _socket = test.live_for(&client, Some(&id), "A1").await?;
        let now = client.slack(Some(&id)).await?.config.context("not saved")?;
        assert_eq!(now.repos, ["team/api", "team/web", "team/app"]);
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn a_slack_app_is_for_one_thing_at_a_time_and_can_be_moved() -> Result<()> {
    let test = Fixture::new().await?;
    timeout(Duration::from_secs(40), async {
        let client = test.client().await?;
        let mut update = test.update();
        update.config.repos.clear();
        update.tokens.personal = Some("xoxp-fake".into());
        let general = test.probed(client.save_slack(None, &update)).await?;
        let mut socket = test.live(&client).await?;
        let id = project(&client, "Acme", &[]).await?;

        // Two listeners for one app would each hear only half of it.
        let same = test.update();
        let same = async { Ok(client.save_slack(Some(&id), &same).await) };
        let taken = test.probed(same).await?.unwrap_err();
        assert_eq!(taken.code, Code::Conflict);
        assert!(taken.message.contains("all other runs"), "{taken:?}");

        let mut own = test.update();
        own.tokens.app.push_str("-other");
        own.tokens.bot.push_str("-other");
        let own = client.save_slack(Some(&id), &own);
        let own = test.probed_by(OTHER, own).await?;
        let other = test.live_for(&client, Some(&id), OTHER).await?;
        let listed = client.slack_connections().await?;
        let whose: Vec<_> = listed.iter().map(|one| one.project.as_deref()).collect();
        assert_eq!(whose, [None, Some(&*id)]);

        // A run has no other sign-in than that of the Slack it belongs to.
        deliver(&mut socket, dm("10.1", "A question")).await?;
        let asked = named(&client, "A question").await?;
        assert_eq!(asked.project, None);
        let inside = NewRun {
            project: Some(id.clone()),
            ..NewRun::new("", "", "Inside", "gpt-test")
        };
        let inside = client.create_run(&inside).await?;
        let sign_in = async |run: &api::Run| mcp_name(&test.server, &run.id).await;
        assert_eq!(sign_in(&asked).await, Some(cloud(general.version)));
        assert_eq!(sign_in(&inside).await, None);

        // Each has one already.
        let change = |version, from: Option<&str>, to: Option<&str>| Move {
            version,
            from: from.map(Into::into),
            to: to.map(Into::into),
        };
        let both = change(general.version, None, Some(&id));
        assert_eq!(code(client.move_slack(&both).await), Code::Conflict);
        client.delete_slack(Some(&id), own.version).await?;
        closed(other).await?;
        assert_eq!(sign_in(&inside).await, Some(cloud(general.version)));
        let stale = change(general.version - 1, None, Some(&id));
        assert_eq!(code(client.move_slack(&stale).await), Code::Conflict);

        // The other one takes its place, with its threads and repositories.
        update.version = general.version;
        update.config.repos = vec!["team/api".into(), "team/web".into()];
        update.tokens = Tokens::default();
        let general = client.save_slack(None, &update).await?;
        closed(socket).await?;
        let socket = test.live(&client).await?;
        let web = at("https://github.com/team/web", "main");
        project(&client, "Other", &[web]).await?;
        assert_eq!(test.notes(&asked.id).await?, None);
        let there = change(general.version, None, Some(&id));
        let moved = client.move_slack(&there).await?;
        closed(socket).await?;
        let mut socket = test.live_for(&client, Some(&id), "A1").await?;
        assert!(client.slack(None).await?.config.is_none());
        assert_eq!(moved.config.context("not saved")?.repos, ["team/api"]);
        let api = at("https://github.com/team/api", "main");
        assert_eq!(client.project_by_id(&id).await?.workspaces, [api]);
        let asked = client.run(&asked.id).await?;
        assert_eq!(asked.project.as_ref(), Some(&id));
        assert_eq!(sign_in(&asked).await, Some(cloud(moved.version)));
        let brief = test.notes(&asked.id).await?;
        assert_eq!(brief.as_deref(), Some("Acme ships on Fridays."));
        finish(&test.server, &asked.id, 0, "An answer.").await?;
        test.answered("10.1", "An answer.").await;
        deliver(&mut socket, instructions("10.1", "10.2", "And this?")).await?;
        begun(&client, &asked.id).await;

        // And back. The run stays in the project, but no longer reads its notes.
        let back = change(moved.version, Some(&id), None);
        let moved = client.move_slack(&back).await?;
        closed(socket).await?;
        let _socket = test.live(&client).await?;
        let config = moved.config.context("not saved")?;
        assert_eq!(config.repos, ["team/api"]);
        assert_eq!(config.branch, "main");
        let listed = client.slack_connections().await?;
        assert!(matches!(&listed[..], [one] if one.project.is_none()));
        assert_eq!(client.run(&asked.id).await?.project, asked.project);
        let again = Runner {
            run: asked.id,
            attempt: 2,
        };
        assert_eq!(test.server.load(&again).await?.project_notes, None);
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn an_archived_projects_slack_rests_and_goes_before_the_project_does() -> Result<()> {
    let test = Fixture::new().await?;
    timeout(Duration::from_secs(30), async {
        let client = test.client().await?;
        let id = project(&client, "Acme", &[]).await?;
        let archive = |archived| Organize::Archive {
            id: id.clone(),
            archived,
        };
        let update = test.update();
        let saved = test.probed(client.save_slack(Some(&id), &update)).await?;
        let socket = test.live_for(&client, Some(&id), "A1").await?;
        client.organize_project(&archive(true)).await?;
        closed(socket).await?;
        common::eventually("it rests", || async {
            !client.slack(Some(&id)).await.unwrap().connected
        })
        .await;
        client.organize_project(&archive(false)).await?;
        let socket = test.live_for(&client, Some(&id), "A1").await?;

        let delete = Organize::Delete { id: id.clone() };
        let refused = client.organize_project(&delete).await.unwrap_err();
        assert_eq!(refused.code, Code::Conflict);
        assert!(refused.message.contains("Slack"), "{refused:?}");
        client.delete_slack(Some(&id), saved.version).await?;
        closed(socket).await?;
        client.organize_project(&delete).await?;
        assert!(client.slack_connections().await?.is_empty());
        assert_eq!(code(client.slack(Some(&id)).await), Code::NotFound);
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn home_can_start_the_project_conversation_or_pick_a_repository() -> Result<()> {
    let mut test = Fixture::new().await?;
    let workspaces = [
        at("https://github.com/team/api", "develop"),
        at("https://github.com/team/web", "release/2"),
    ];
    let id = project(&test.client().await?, "Acme", &workspaces).await?;
    test.settings.project = Own::find(&test.server, id.parse()?).await?;
    test.settings.config.branch.clear();
    let slack = test.connect().await?;
    slack.home().await?;
    let home = &test.calls("views.publish")[0]["view"];
    let buttons = &home["blocks"][3]["elements"];
    let open = async |button: &Value| -> Result<Value> {
        let click = interaction(json!({"type":"block_actions", "view":home,
            "trigger_id":"open", "actions":[button]}));
        assert!(slack.accept(&click, &mut json!({})).await?);
        slack.open(click["payload"].clone()).await?;
        Ok(test.calls("views.open").pop().unwrap()["view"].take())
    };

    let mut view = open(&buttons[1]).await?;
    assert_eq!(view["callback_id"], "project");
    assert_eq!(view["private_metadata"], id);
    view["id"] = json!("V1");
    view["state"] = json!({"values":{"task":{"value":{"value":"Ready to ship?"}}}});
    let form = interaction(json!({"type":"view_submission", "view":view}));
    for _ in 0..2 {
        slack.accept(&form, &mut json!({})).await?;
    }
    let lane: String = sqlx::query_scalar("SELECT lane FROM slack_inbox WHERE delivery='view:V1'")
        .fetch_one(&test.server.0.pool)
        .await?;
    assert_eq!(lane, slack.lead_lane());
    drain(&slack).await?;
    let lead = slack.lead().await?.context("no conversation")?;
    let link = slack.link(lead).await?.context("no thread")?;
    assert_eq!(link.channel, "D1");
    assert_eq!(slack.spoken(&link.thread).await?, Some(id.parse()?));
    assert_eq!(test.calls("chat.postMessage").len(), 1);

    let view = open(&buttons[0]).await?;
    assert_eq!(
        view["blocks"][0]["element"]["options"][1]["value"],
        "team/web"
    );

    let shortcut =
        interaction(json!({"type":"shortcut", "callback_id":"new", "trigger_id":"compose"}));
    assert!(slack.accept(&shortcut, &mut json!({})).await?);
    slack.open(shortcut["payload"].clone()).await?;
    let mut view = test.calls("views.open").pop().unwrap()["view"].take();
    assert_eq!(view["callback_id"], "compose");
    let repo = &view["blocks"][0]["element"]["options"][2];
    assert_eq!(repo["value"], "run:team/web");
    let values = json!({"repo":{"value":{"selected_option":repo}},
        "branch":{"value":{"value":null}}, "task":{"value":{"value":"Fix menu"}}});
    view["id"] = json!("V2");
    view["state"] = json!({"values":values});
    let form = interaction(json!({"type":"view_submission", "view":view}));
    slack.accept(&form, &mut json!({})).await?;
    drain(&slack).await?;
    let runs = test.server.runs().await?;
    assert_eq!(runs.len(), 2);
    let run = runs.iter().find(|r| !r.coordinator).context("no run")?;
    assert_eq!(run.repo, "https://github.com/team/web");
    assert_eq!(run.branch, "release/2");
    Ok(())
}

#[tokio::test]
async fn all_that_is_for_the_conversation_reaches_it_in_order() -> Result<()> {
    let mut test = Fixture::new().await?;
    let id = project(&test.client().await?, "Acme", &[]).await?;
    test.settings.project = Own::find(&test.server, id.parse()?).await?;
    test.settings.config.repos.clear();
    test.settings.config.conversation = true;
    let slack = test.connect().await?;
    // Nobody knows yet that the first begins the conversation.
    for message in [
        dm("10.1", "How is it going?"),
        dm("10.2", "And the login?"),
        instructions("10.1", "10.3", "Since when?"),
        dm("10.4", "!new Look into it"),
    ] {
        accept(&slack, message).await?;
    }
    let pool = &test.server.0.pool;
    let lanes = async || {
        sqlx::query_scalar::<_, String>("SELECT lane FROM slack_inbox ORDER BY id")
            .fetch_all(pool)
            .await
    };
    assert_eq!(lanes().await?, ["D1:", "D1:", "D1:", "D1:10.4"]);
    drain(&slack).await?;
    let runs = test.server.runs().await?;
    assert_eq!(runs.len(), 2);
    let lead = runs.iter().find(|run| run.coordinator);
    let lead = lead.context("no conversation")?;
    let runner = Runner {
        run: lead.id.clone(),
        attempt: 1,
    };
    let read = Save {
        after: 0,
        change: Change::TAKE_INPUTS,
    };
    let read = test.server.save(&runner, read).await?.inputs;
    let said = read.iter().map(|input| match input {
        Event::User { text, .. } => text.as_str(),
        _ => "",
    });
    assert_eq!(
        said.collect::<Vec<_>>(),
        ["How is it going?", "And the login?", "Since when?"]
    );
    // A button under what it said waits for what was written before.
    let stop = interaction(json!({"type":"block_actions", "channel":{"id":"D1"},
        "actions":[{"action_id":"stop", "action_ts":"10.5", "value":lead.id}]}));
    slack.accept(&stop, &mut json!({})).await?;
    assert_eq!(lanes().await?.last().unwrap(), "D1:");
    Ok(())
}

#[tokio::test]
async fn what_was_for_a_projects_conversation_reaches_nothing_else_after_a_move() -> Result<()> {
    let test = Fixture::new().await?;
    timeout(Duration::from_secs(60), async {
        let client = test.client().await?;
        let acme = project(&client, "Acme", &[]).await?;
        let other = project(&client, "Other", &[]).await?;
        let mut update = test.update();
        update.config.conversation = true;
        let saved = test.probed(client.save_slack(Some(&acme), &update)).await?;
        let mut socket = test.live_for(&client, Some(&acme), "A1").await?;
        deliver(&mut socket, dm("10.1", "How is it going?")).await?;
        let lead = named(&client, "Acme").await?.id;
        finish(&test.server, &lead, 0, "All quiet.").await?;
        test.answered("10.1", "All quiet.").await;

        // Something that waits to be tried again.
        let pool = &test.server.0.pool;
        sqlx::query(
            "INSERT INTO slack_inbox (team, bot, owner, delivery, lane, sealed, retry_at)
             SELECT team, bot, owner, 'msg:D1:10.2', 'D1:', 'x', now_ms() + 3600000
             FROM slack_runs",
        )
        .execute(pool)
        .await?;
        let mut version = saved.version;
        let mut at = Some(acme.clone());
        for (count, to) in [(1, None), (2, Some(other))] {
            let change = Move {
                version,
                from: at,
                to: to.clone(),
            };
            version = client.move_slack(&change).await?.version;
            closed(socket).await?;
            let waiting: i64 = sqlx::query_scalar("SELECT COUNT(sealed) FROM slack_inbox")
                .fetch_one(pool)
                .await?;
            assert_eq!(waiting, 0);
            socket = test.live_for(&client, to.as_deref(), "A1").await?;
            let ts = format!("10.{count}3");
            deliver(&mut socket, instructions("10.1", &ts, "And now?")).await?;
            test.told("10.1", WITH_ANOTHER, count).await;
            assert_eq!(client.runs().await?.len(), 1);
            at = to;
        }

        // It is the same conversation once the Slack is back.
        let back = Move {
            version,
            from: at,
            to: Some(acme.clone()),
        };
        client.move_slack(&back).await?;
        closed(socket).await?;
        let mut socket = test.live_for(&client, Some(&acme), "A1").await?;
        deliver(&mut socket, instructions("10.1", "10.4", "Still?")).await?;
        begun(&client, &lead).await;
        assert_eq!(client.runs().await?.len(), 1);
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn a_slack_stays_where_it_is_if_the_project_has_no_room_for_its_repositories() -> Result<()> {
    let test = Fixture::new().await?;
    let client = test.client().await?;
    let general = test.probed(client.save_slack(None, &test.update())).await?;
    let many = |n| at(&format!("https://example.org/team/{n}"), "main");
    let many: Vec<_> = (0..MAX_WORKSPACES).map(many).collect();
    let id = project(&client, "Acme", &many).await?;
    let change = Move {
        version: general.version,
        from: None,
        to: Some(id.clone()),
    };
    let full = client.move_slack(&change).await.unwrap_err();
    assert_eq!(full.code, Code::Conflict);
    assert!(full.message.contains("up to 32 workspaces"), "{full:?}");
    let now = client.slack(None).await?;
    assert_eq!((now.version, now.config), (general.version, general.config));
    assert!(client.slack(Some(&id)).await?.config.is_none());
    Ok(())
}

#[tokio::test]
async fn a_projects_slack_stands_back_while_the_deployment_has_the_same_app() -> Result<()> {
    let mut test = Fixture::new().await?;
    timeout(Duration::from_secs(60), async {
        let client = test.client().await?;
        let id = project(&client, "Acme", &[]).await?;
        let update = test.update();
        test.probed(client.save_slack(Some(&id), &update)).await?;
        let socket = test.live_for(&client, Some(&id), "A1").await?;

        let managed = |test: &Fixture| -> Result<Settings> {
            let mut web = Web::new(update.tokens.app.clone(), update.tokens.bot.clone(), None)?;
            web.base.clone_from(&test.settings.web.base);
            Ok(Settings {
                web,
                seal: test.settings.seal.clone(),
                config: update.config.clone(),
                version: MANAGED,
                project: None,
            })
        };
        test.restart(Some(managed(&test)?)).await?;
        closed(socket).await?;
        let client = test.client().await?;
        let mut sockets = Vec::new();
        let greet = async {
            while let Ok(socket) = test.hello("A1").await {
                sockets.push(socket);
            }
        };
        let settle = async {
            common::eventually("the deployment’s listens", || async {
                client.slack(None).await.unwrap().connected
            })
            .await;
            // The project's can have begun before it knew.
            sleep(Duration::from_secs(3)).await;
        };
        tokio::select! {
            () = greet => anyhow::bail!("nobody can connect"),
            () = settle => (),
        }
        assert!(client.slack(None).await?.connected);
        assert!(!client.slack(Some(&id)).await?.connected);
        let other = project(&client, "Other", &[]).await?;
        let same = async { Ok(client.save_slack(Some(&other), &update).await) };
        let taken = test.probed(same).await?.unwrap_err();
        assert_eq!(taken.code, Code::Conflict);

        test.restart(None).await?;
        let client = test.client().await?;
        let socket = test.live_for(&client, Some(&id), "A1").await?;

        // This time the deployment's app ID is already known. The project must
        // clear its old heartbeat even though it never opens another socket.
        test.restart(Some(managed(&test)?)).await?;
        closed(socket).await?;
        let client = test.client().await?;
        let _deployment = test.live(&client).await?;
        common::eventually("the project is no longer connected", || async {
            !client.slack(Some(&id)).await.unwrap().connected
        })
        .await;
        Ok(())
    })
    .await?
}
