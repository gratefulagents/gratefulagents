use anyhow::{Context, Result, ensure};
use api::{Server, Status};
use runner_core::tools::visible;
use serde_json::{Value, json};
use sqlx::FromRow;
use uuid::Uuid;

use super::actions::{button, literal};
use super::input::{Link, Start, root};
use super::{Slack, field, identifier, repository, sensitive, valid_branch, web::Failure};
use crate::runs::{self, Tx};

#[derive(FromRow)]
struct Proposal {
    id: i64,
    channel: String,
    thread: String,
    ts: String,
    requester: String,
    // The expected conversation, even when !new would replace it.
    run_id: Option<Uuid>,
    repo: String,
    branch: String,
    fresh: bool,
    sealed: Option<Vec<u8>>,
}

// Abort the claim without treating a lost race as an outage or retrying it.
#[derive(Debug)]
struct Stale;

impl std::fmt::Display for Stale {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This task is out of date. Nothing was sent to the agent.")
    }
}

impl std::error::Error for Stale {}

fn safe(text: &str) -> bool {
    (1..=3000).contains(&text.len())
        && text.trim() == text
        && visible(text) == text
        // Also refuse blank fillers and invisible variation selectors.
        && !text.chars().any(|c| matches!(c,
            '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}'..='\u{1160}' | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}' | '\u{206a}'..='\u{206f}' | '\u{2800}' | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}' | '\u{ffa0}' | '\u{e0100}'..='\u{e01ef}'))
        && !sensitive(text)
}

fn timestamp(ts: &str) -> bool {
    let (seconds, fraction) = ts.split_once('.').unwrap_or((ts, "0"));
    !seconds.is_empty()
        && ts.len() <= 32
        && (1..=6).contains(&fraction.len())
        && seconds
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
}

impl Proposal {
    fn aad(&self, slack: &Slack<'_>, card: &str) -> String {
        json!([
            "slack-task",
            slack.team,
            slack.bot_id,
            slack.owner,
            self.id,
            card,
            self.channel,
            self.thread,
            self.ts,
            self.requester,
            self.run_id.map(|id| id.to_string()),
            self.repo,
            self.branch,
            self.fresh
        ])
        .to_string()
    }

    fn card(&self, task: &str) -> Vec<Value> {
        let target = match self.run_id {
            Some(run) if self.fresh => format!("Start a new run in place of {run}"),
            Some(run) => format!("Continue run {run}"),
            None => "Start a new run".into(),
        };
        let checkout = if self.repo.is_empty() {
            format!("{target}\nNo repository attached")
        } else {
            format!(
                "{target}\nRepository: {}\nBranch: {}",
                self.repo, self.branch
            )
        };
        let id = self.id.to_string();
        vec![
            json!({"type":"rich_text", "elements":[{"type":"rich_text_section", "elements":[
                {"type":"user", "user_id":self.requester}, {"type":"text", "text":" in "},
                {"type":"channel", "channel_id":self.channel}, {"type":"text", "text":" · "},
                {"type":"message_mention", "channel_id":self.channel, "message_ts":self.ts, "text":"Original request"}
            ]}]}),
            json!({"type":"section", "text":literal(&checkout)}),
            json!({"type":"rich_text", "elements":[
                {"type":"rich_text_section", "elements":[{"type":"text", "text":"Allow this exact task to use your credentials?"}]},
                {"type":"rich_text_preformatted", "elements":[{"type":"text", "text":task}]}
            ]}),
            json!({"type":"actions", "elements":[
                button("accept_task", "Allow once", &id), button("reject_task", "Reject", &id)
            ]}),
        ]
    }
}

impl Slack<'_> {
    fn commander(&self, user: &str, channel: &str) -> bool {
        user != self.owner
            && user != self.bot_id
            && identifier(user, "UW")
            && identifier(channel, "CG")
            && self.can_use(user, channel)
    }

    fn checkout(&self, repo: &str, branch: &str, continuing: bool) -> bool {
        if repo.is_empty() {
            return branch.is_empty() && (continuing || self.repos.is_empty());
        }
        repository(repo)
            && safe(repo)
            && self.repos.iter().any(|r| r.eq_ignore_ascii_case(repo))
            && valid_branch(branch)
            && safe(branch)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn propose(
        &self,
        id: i64,
        event: &Value,
        link: Option<&Link>,
        task: &str,
        repo: &str,
        branch: &str,
        fresh: bool,
    ) -> Result<()> {
        let channel = field(event, "channel");
        let thread = root(event);
        let ts = field(event, "ts");
        let user = field(event, "user");
        if !self.commander(user, channel)
            || !timestamp(thread)
            || !timestamp(ts)
            || link.is_some_and(|l| {
                !l.current_run || l.channel != channel || l.thread != thread || l.requester != user
            })
        {
            return Ok(());
        }
        if event["subtype"] == "file_share"
            || !event["file"].is_null()
            || ["files", "attachments"].iter().any(|&key| {
                !event[key].is_null() && !event[key].as_array().is_some_and(Vec::is_empty)
            })
        {
            return self.dm("A teammate’s task included attachments. Ask them to send just the task as text.")
                .await;
        }

        // For a follow-up the parser's defaults aren't the checkout being used.
        let (repo, branch) = if let Some(link) = link.filter(|_| !fresh) {
            let run = self.server.run(&link.run_id.to_string()).await?;
            ensure!(
                run.status != Status::Moved && self.permitted(&run),
                "Run unavailable"
            );
            let repo = api::repository(&run.repo);
            (
                repo.trim_start_matches("https://github.com/").to_owned(),
                run.branch,
            )
        } else {
            (repo.to_owned(), branch.to_owned())
        };
        if !safe(task) || !self.checkout(&repo, &branch, link.is_some() && !fresh) {
            return self.dm("I can’t show that request safely in full. Ask for a short, plain-text task without credentials or hidden characters.").await;
        }

        // Reserve before posting. An ambiguous Slack response must not result in
        // a second card, and no card works until we've saved its own timestamp.
        let pool = &self.server.0.pool;
        let Some(p) = sqlx::query_as::<_, Proposal>(
            "INSERT INTO slack_proposals(team,bot,owner,channel,thread,ts,requester,run_id,repo,branch,fresh,created)
             SELECT team,bot,owner,$5,$6,$7,$8,$9,$10,$11,$12,received FROM slack_inbox
             WHERE id=$1 AND team=$2 AND bot=$3 AND owner=$4 AND sealed IS NOT NULL
               AND received > now_ms()-86400000
             ON CONFLICT DO NOTHING RETURNING *",
        )
        .bind(id).bind(&self.team).bind(&self.bot_id).bind(&self.owner)
        .bind(channel).bind(thread).bind(ts).bind(user).bind(link.map(|l| l.run_id))
        .bind(repo).bind(branch).bind(fresh).fetch_optional(pool).await? else {
            return Ok(());
        };
        let sent = self
            .web
            .post(&self.im, "", "Review a task before it runs.", p.card(task))
            .await;
        if let Err(error) = &sent
            && Failure::passes(error)
        {
            // Slack did not take this post. The inbox can try again.
            sqlx::query("DELETE FROM slack_proposals WHERE id=$1 AND card_ts IS NULL")
                .bind(p.id)
                .execute(pool)
                .await?;
        }
        let card = sent?;
        let sealed = self.seal.seal(&p.aad(self, &card), task);
        sqlx::query(
            "UPDATE slack_proposals SET card_ts=$2, sealed=$3 WHERE id=$1 AND card_ts IS NULL",
        )
        .bind(p.id)
        .bind(card)
        .bind(sealed)
        .execute(pool)
        .await?;
        let _ = self
            .private(
                channel,
                field(event, "thread_ts"),
                user,
                "I sent your task to the owner for review.",
            )
            .await;
        Ok(())
    }

    pub(super) async fn decide_task(
        &self,
        inbox: i64,
        id: i64,
        allow: bool,
        message_ts: &str,
    ) -> Result<()> {
        if message_ts.is_empty() {
            return Ok(());
        }
        let pool = &self.server.0.pool;
        let Some(p) = sqlx::query_as::<_, Proposal>(
            "SELECT * FROM slack_proposals WHERE id=$1 AND team=$2 AND bot=$3 AND owner=$4
               AND card_ts=$5 AND sealed IS NOT NULL AND created > now_ms()-86400000",
        )
        .bind(id)
        .bind(&self.team)
        .bind(&self.bot_id)
        .bind(&self.owner)
        .bind(message_ts)
        .fetch_optional(pool)
        .await?
        else {
            return Ok(());
        };
        let note = if allow {
            match self.accept_task(inbox, &p, message_ts).await {
                Ok(()) => None,
                Err(e) if e.is::<Stale>() => Some(Stale.to_string()),
                Err(e) => return Err(e),
            }
        } else {
            Some("Rejected. Nothing was sent to the agent.".into())
        };
        if note.is_some() {
            let closed = sqlx::query(
                "UPDATE slack_proposals SET sealed=NULL WHERE id=$1 AND card_ts=$2 AND sealed IS NOT NULL",
            )
            .bind(id).bind(message_ts).execute(pool).await?;
            if closed.rows_affected() == 0 {
                return Ok(());
            }
        }
        let _ = self
            .web
            .update(
                &self.im,
                message_ts,
                note.as_deref().unwrap_or("Allowed once. Task sent."),
                vec![],
            )
            .await;
        Ok(())
    }

    async fn accept_task(&self, inbox: i64, p: &Proposal, message_ts: &str) -> Result<()> {
        let task = p
            .sealed
            .as_deref()
            .and_then(|data| self.seal.open(&p.aad(self, message_ts), data))
            .context("Invalid task proposal")?;
        ensure!(
            safe(&task)
                && self.commander(&p.requester, &p.channel)
                && self.checkout(&p.repo, &p.branch, p.run_id.is_some() && !p.fresh),
            Stale
        );
        self.web.internal(&p.channel).await?;
        let link = self.conversation(&p.channel, &p.thread).await?;
        ensure!(
            link.as_ref().map(|l| l.run_id) == p.run_id
                && link
                    .as_ref()
                    .is_none_or(|l| !l.code() && l.requester == p.requester),
            Stale
        );

        let attached = sqlx::query(
            "UPDATE slack_inbox SET proposal=$2 WHERE id=$1 AND team=$3 AND bot=$4 AND owner=$5
               AND sealed IS NOT NULL AND (proposal IS NULL OR proposal=$2)",
        )
        .bind(inbox)
        .bind(p.id)
        .bind(&self.team)
        .bind(&self.bot_id)
        .bind(&self.owner)
        .execute(&self.server.0.pool)
        .await?;
        ensure!(attached.rows_affected() == 1, "Inactive Slack action");
        if let Some(link) = link.filter(|_| !p.fresh) {
            return self.send(inbox, &link, task.into(), Some(&p.ts)).await;
        }
        self.start_run(
            inbox,
            Start {
                id: Uuid::now_v7(),
                question: None,
                channel: &p.channel,
                thread: &p.thread,
                requester: &p.requester,
                ts: Some(&p.ts),
                repo: &p.repo,
                branch: &p.branch,
                choice: None,
                message: task.into(),
            },
        )
        .await
    }

    // Called by claim, in the transaction that also writes the run and its input.
    pub(super) async fn consume_task(&self, tx: &mut Tx, inbox: i64) -> Result<()> {
        let Some(id) = sqlx::query_scalar::<_, Option<i64>>(
            "SELECT proposal FROM slack_inbox WHERE id=$1 AND team=$2 AND bot=$3 AND owner=$4 AND sealed IS NULL",
        )
        .bind(inbox).bind(&self.team).bind(&self.bot_id).bind(&self.owner)
        .fetch_one(&mut **tx).await?
        else {
            return Ok(());
        };
        let p = sqlx::query_as::<_, Proposal>(
            "UPDATE slack_proposals SET sealed=NULL WHERE id=$1 AND team=$2 AND bot=$3 AND owner=$4
               AND card_ts IS NOT NULL AND sealed IS NOT NULL AND created > now_ms()-86400000 RETURNING *",
        )
        .bind(id).bind(&self.team).bind(&self.bot_id).bind(&self.owner)
        .fetch_optional(&mut **tx).await?.context(Stale)?;
        // The lane serializes Slack requests. Lock even an idle run here: it
        // could be resumed outside Slack while we replace it. Never rewind ts.
        let current: Option<(Uuid, bool, bool)> = sqlx::query_as(
            "SELECT r.id, r.updated_at >= now_ms()-$6 OR r.status IN ('running','asking'),
                    s.requester=$7 AND (s.last_message IS NULL OR s.last_message::numeric < $8::text::numeric)
             FROM runs r JOIN slack_runs s ON s.run_id=r.id
             WHERE s.team=$1 AND s.bot=$2 AND s.owner=$3 AND s.channel=$4 AND s.thread=$5 AND s.current_run
             FOR UPDATE OF r,s",
        )
        .bind(&self.team).bind(&self.bot_id).bind(&self.owner).bind(&p.channel).bind(&p.thread)
        .bind(self.idle()).bind(&p.requester).bind(&p.ts).fetch_optional(&mut **tx).await?;
        let Some((run_id, true, can_send)) = current else {
            ensure!(p.run_id.is_none(), Stale);
            return Ok(());
        };
        ensure!(can_send && p.run_id == Some(run_id), Stale);
        let run = runs::lock(tx, run_id).await?.run;
        if p.fresh {
            ensure!(
                !matches!(run.status, Status::Running | Status::Asking) && run.asks.is_none(),
                Stale
            );
        } else {
            ensure!(
                run.status != Status::Moved
                    && self.permitted(&run)
                    && run.branch == p.branch
                    && api::repository(&run.repo) == super::checkout_url(&p.repo),
                Stale
            );
        }
        Ok(())
    }
}

#[cfg(all(test, test_database, feature = "testing"))]
mod tests {
    use super::super::tests::{Fixture, accept, drain, owner_dm};
    use super::*;
    use api::{Change, Runner, Save};

    async fn click(slack: &Slack<'_>, id: i64, card: &str, action: &str) -> Result<i64> {
        let key = Uuid::now_v7().to_string();
        let job = json!({"type":action,"channel":"D1","message_ts":card,"value":id.to_string()});
        slack.enqueue(&key, "C1:10.1", &job).await?;
        Ok(
            sqlx::query_scalar("SELECT id FROM slack_inbox WHERE delivery=$1")
                .bind(key)
                .fetch_one(&slack.server.0.pool)
                .await?,
        )
    }

    #[tokio::test]
    async fn starting_without_a_repository_still_requires_approval() -> Result<()> {
        let mut test = Fixture::new().await?;
        test.settings.config.repos.clear();
        let slack = test.connect().await?;
        let event = json!({"type":"app_mention", "user":"U2", "channel":"C1", "ts":"10.1",
            "text":"<@UB> Clone the project and review the docs"});
        accept(&slack, event).await?;
        drain(&slack).await?;
        assert!(test.server.runs().await?.is_empty());
        let card = test.calls("chat.postMessage")[0]["blocks"].to_string();
        assert!(card.contains("No repository attached"));
        let (id, ts): (i64, String) = sqlx::query_as("SELECT id,card_ts FROM slack_proposals")
            .fetch_one(&test.server.0.pool)
            .await?;
        click(&slack, id, &ts, "accept_task").await?;
        drain(&slack).await?;
        let run = test.server.runs().await?.remove(0);
        assert!(run.repo.is_empty() && run.branch.is_empty());
        assert_eq!(run.title, "Clone the project and review the docs");
        Ok(())
    }

    #[tokio::test]
    async fn only_the_reviewed_text_reaches_the_reviewed_checkout_once() -> Result<()> {
        let test = Fixture::new().await?;
        let slack = test.connect().await?;
        let pool = &test.server.0.pool;
        let event = json!({"type":"app_mention","user":"U2","channel":"C1","ts":"10.2","thread_ts":"10.1",
            "text":"<@UB> !new repo=web branch=release/2 Fix A &amp; B",
            "app_context":{"entities":[{"type":"slack#/types/channel_id","value":"C9"}]}});
        accept(&slack, event.clone()).await?;
        slack.enqueue("retry", "C1:10.1", &event).await?;
        drain(&slack).await?;
        assert!(test.server.runs().await?.is_empty());
        let (id, card, sealed): (i64, String, Vec<u8>) =
            sqlx::query_as("SELECT id,card_ts,sealed FROM slack_proposals WHERE ts='10.2'")
                .fetch_one(pool)
                .await?;
        assert!(!String::from_utf8_lossy(&sealed).contains("Fix A & B"));
        let posts = test.calls("chat.postMessage");
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0]["channel"], "D1");
        let blocks = &posts[0]["blocks"];
        assert_eq!(blocks[2]["elements"][1]["elements"][0]["text"], "Fix A & B");
        for (i, action) in ["accept_task", "reject_task"].iter().enumerate() {
            assert_eq!(blocks[3]["elements"][i]["action_id"], *action);
            assert_eq!(blocks[3]["elements"][i]["value"], id.to_string());
        }

        click(&slack, id, "90.0", "accept_task").await?;
        drain(&slack).await?;
        assert!(test.server.runs().await?.is_empty());
        let a = click(&slack, id, &card, "accept_task").await?;
        let b = click(&slack, id, &card, "accept_task").await?;
        tokio::try_join!(
            slack.decide_task(a, id, true, &card),
            slack.decide_task(b, id, true, &card)
        )?;
        drain(&slack).await?;
        let runs = test.server.runs().await?;
        assert_eq!(runs.len(), 1);
        let run = &runs[0];
        assert_eq!(run.repo, "https://github.com/team/web");
        assert_eq!(run.branch, "release/2");

        let task = "Check the result\n``` <@U1>";
        accept(&slack, json!({"type":"message","channel":"C1","thread_ts":"10.1","ts":"10.3","user":"U2","text":task})).await?;
        drain(&slack).await?;
        let preview = test.calls("chat.postMessage")[1]["blocks"].to_string();
        assert!(
            preview.contains(&run.id)
                && preview.contains("team/web")
                && preview.contains("release/2")
        );
        let (next, card): (i64, String) =
            sqlx::query_as("SELECT id,card_ts FROM slack_proposals WHERE ts='10.3'")
                .fetch_one(pool)
                .await?;
        click(&slack, next, &card, "accept_task").await?;
        click(&slack, next, &card, "accept_task").await?;
        drain(&slack).await?;
        let runner = Runner {
            run: run.id.clone(),
            attempt: 1,
        };
        let taken = test
            .server
            .save(
                &runner,
                Save {
                    after: 0,
                    change: Change::TAKE_INPUTS,
                },
            )
            .await?;
        assert_eq!(
            taken.inputs,
            ["Fix A & B", task].map(|s| api::Message::from(s).event())
        );
        assert!(test.calls("conversations.replies").is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_teammate_cannot_get_a_failure_through_status_or_controls() -> Result<()> {
        let mut test = Fixture::new().await?;
        test.settings.config.direct = true;
        let slack = test.connect().await?;
        accept(
            &slack,
            json!({"type":"app_mention","channel":"C1","user":"U2","ts":"10.1","text":"Fix login"}),
        )
        .await?;
        drain(&slack).await?;
        let (proposal, ts): (i64, String) =
            sqlx::query_as("SELECT id,card_ts FROM slack_proposals")
                .fetch_one(&test.server.0.pool)
                .await?;
        click(&slack, proposal, &ts, "accept_task").await?;
        drain(&slack).await?;
        let run = test.server.runs().await?.remove(0).id;
        let id = run.parse()?;
        let runner = Runner { run, attempt: 1 };
        let outcome = runner_core::event::Outcome::Failed {
            error: "provider detail".into(),
        };
        test.server
            .save(
                &runner,
                Save {
                    after: 0,
                    change: Change::Finish { outcome },
                },
            )
            .await?;
        slack.show(id).await?;
        for (ts, cmd) in [("10.2", "!status"), ("10.3", "!changes")] {
            accept(&slack, json!({"type":"message","channel":"C1","user":"U2","ts":ts,"thread_ts":"10.1","text":cmd})).await?;
        }
        drain(&slack).await?;
        let replies = test.calls("chat.postEphemeral");
        assert_eq!(replies.len(), 1);
        assert_eq!(
            replies[0]["text"],
            "I sent your task to the owner for review."
        );
        let posts = test.calls("chat.postMessage");
        assert_eq!(posts.len(), 4);
        for post in &posts {
            owner_dm(post);
        }
        assert!(test.calls("chat.startStream").is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn unsafe_and_rejected_requests_never_run() -> Result<()> {
        let test = Fixture::new().await?;
        let slack = test.connect().await?;
        let event =
            |ts, text| json!({"type":"app_mention","channel":"C1","user":"U2","ts":ts,"text":text});
        let mut file = event("10.0", "Review the attachment");
        file["files"] = json!([{"id":"F1","file_access":"check_file_info"}]);
        accept(&slack, file).await?;
        accept(&slack, event("10.2", "Check \u{202e}this")).await?;
        accept(&slack, event("10.3", "branch=m\u{200b}ain Build it")).await?;
        drain(&slack).await?;
        let messages = test.calls("chat.postMessage");
        assert_eq!(messages.len(), 3);
        for message in &messages {
            owner_dm(message);
        }
        assert!(test.calls("files.info").is_empty());
        assert!(test.calls("chat.postEphemeral").is_empty());
        accept(&slack, event("10.1", "Run tests")).await?;
        drain(&slack).await?;
        let (id, card): (i64, String) = sqlx::query_as("SELECT id,card_ts FROM slack_proposals")
            .fetch_one(&test.server.0.pool)
            .await?;
        click(&slack, id, &card, "reject_task").await?;
        click(&slack, id, &card, "accept_task").await?;
        drain(&slack).await?;
        assert!(test.server.runs().await?.is_empty());
        Ok(())
    }
}
