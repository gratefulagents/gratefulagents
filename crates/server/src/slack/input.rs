//! Filter before saving anything. A bot event and a mention can describe
//! the very same message; neither the event ID nor the envelope ID suffices.

use anyhow::{Context, Result, ensure};
use api::{NewRun, Server, Status};
use futures_util::{StreamExt, stream::FuturesUnordered};
use serde_json::{Value, json};
use sqlx::FromRow;
use tokio::time::{Duration, sleep};
use tracing::warn;
use uuid::Uuid;

use super::{Slack, code, context, field, read, valid_branch};
use crate::runs::{self, Tx};

#[derive(FromRow)]
pub(super) struct Link {
    pub run_id: Uuid,
    pub channel: String,
    pub thread: String,
    pub requester: String,
    pub current_run: bool,
    pub last_message: Option<String>,
    pub seen: i64,
    pub answer_seq: i64,
    pub shown: String,
    pub progress_ts: Option<String>,
    pub refreshed: i64,
}

impl Link {
    pub fn code(&self) -> bool {
        self.thread.is_empty()
    }
}

pub(super) struct Start<'a> {
    pub id: Uuid,
    pub channel: &'a str,
    pub thread: &'a str,
    pub requester: &'a str,
    pub ts: Option<&'a str>,
    pub repo: &'a str,
    pub branch: &'a str,
    pub message: context::Task,
}

pub(super) fn root(event: &Value) -> &str {
    event["thread_ts"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| field(event, "ts"))
}

fn task(event: &Value, bot: &str) -> String {
    field(event, "text")
        .replacen(&format!("<@{bot}>"), "", 1)
        .trim()
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn command(task: &str) -> (&str, &str) {
    let (name, rest) = task.split_once(char::is_whitespace).unwrap_or((task, ""));
    (name, rest.trim_start())
}

#[derive(Default, Debug)]
struct Options<'a> {
    repo: Option<&'a str>,
    branch: Option<&'a str>,
    task: String,
}

// Preserve indentation and ignore option-looking words inside code.
fn options(text: &str) -> Result<Options<'_>, &'static str> {
    let mut parsed = Options::default();
    let mut code = false;
    for token in text.split_inclusive(char::is_whitespace) {
        let word = token.trim_end();
        if !code && !word.contains('`') {
            if let Some(name) = word.strip_prefix("repo=") {
                if name.is_empty() || parsed.repo.replace(name).is_some() {
                    return Err("Give one repository, like repo=team/api.");
                }
                continue;
            }
            if let Some(branch) = word.strip_prefix("branch=") {
                if !valid_branch(branch) || parsed.branch.replace(branch).is_some() {
                    return Err("Give one valid base branch, like branch=main.");
                }
                continue;
            }
        }
        if word.matches('`').count() % 2 != 0 {
            code = !code;
        }
        parsed.task.push_str(token);
    }
    parsed.task = parsed.task.trim().into();
    Ok(parsed)
}

impl Slack<'_> {
    pub(super) async fn link(&self, id: Uuid) -> Result<Option<Link>> {
        Ok(sqlx::query_as(
            "SELECT * FROM slack_runs WHERE team=$1 AND bot=$2 AND owner=$3 AND run_id=$4",
        )
        .bind(&self.team)
        .bind(&self.bot_id)
        .bind(&self.owner)
        .bind(id)
        .fetch_optional(&self.server.0.pool)
        .await?)
    }

    pub(super) async fn conversation(&self, channel: &str, thread: &str) -> Result<Option<Link>> {
        Ok(sqlx::query_as("SELECT s.* FROM slack_runs s JOIN runs r ON r.id=s.run_id
            WHERE team=$1 AND bot=$2 AND owner=$3 AND channel=$4 AND (thread=$5 OR thread='') AND current_run
            AND (thread='' OR r.updated_at >= now_ms()-$6 OR r.status IN ('running','asking'))
            ORDER BY thread DESC LIMIT 1")
            .bind(&self.team).bind(&self.bot_id).bind(&self.owner).bind(channel).bind(thread).bind(self.idle())
            .fetch_optional(&self.server.0.pool).await?)
    }

    fn authorized(&self, payload: &Value) -> bool {
        payload["authorizations"].as_array().is_some_and(|items| {
            items.iter().any(|a| {
                a["is_bot"] == true
                    && a["user_id"] == self.bot_id
                    && a["team_id"].as_str().is_none_or(|t| t == self.team)
            })
        })
    }

    // A single snapshot covers both sides of the transaction that consumes
    // an initial mention and creates its run. Never collect ambient replies.
    async fn route(&self, channel: &str, thread: &str, lane: &str) -> Result<Option<String>> {
        Ok(sqlx::query_scalar(
            "SELECT thread FROM (
               SELECT s.thread, 0 AS priority FROM slack_runs s JOIN runs r ON r.id=s.run_id
               WHERE team=$1 AND bot=$2 AND owner=$3 AND channel=$4 AND (thread=$5 OR thread='') AND current_run
                 AND (thread='' OR r.updated_at >= now_ms()-$6 OR r.status IN ('running','asking'))
               UNION ALL
               SELECT $5, 1 FROM slack_inbox WHERE team=$1 AND bot=$2 AND owner=$3
                 AND lane=$7 AND sealed IS NOT NULL AND $5<>''
             ) AS candidates ORDER BY priority,thread DESC LIMIT 1",
        )
        .bind(&self.team)
        .bind(&self.bot_id)
        .bind(&self.owner)
        .bind(channel)
        .bind(thread)
        .bind(self.idle())
        .bind(lane)
        .fetch_optional(&self.server.0.pool)
        .await?)
    }

    // Returns true for a transient UI request to handle right after the ACK.
    pub(super) async fn accept(&self, envelope: &Value, ack: &mut Value) -> Result<bool> {
        let payload = &envelope["payload"];
        if payload["api_app_id"]
            .as_str()
            .is_some_and(|id| id != self.app_id)
        {
            return Ok(false);
        }
        if envelope["type"] == "interactive" {
            return self.interactive(payload, ack).await;
        }
        if envelope["type"] == "slash_commands" {
            return self.slash(payload, ack).await;
        }
        if envelope["type"] != "events_api"
            || payload["team_id"] != self.team
            || payload["is_ext_shared_channel"] == true
        {
            return Ok(false);
        }
        let event = &payload["event"];
        let user = field(event, "user");
        let channel = field(event, "channel");
        let kind = field(event, "type");
        let home = kind == "app_home_opened" && event["tab"] == "home" && user == self.owner;
        if (!home && !matches!(kind, "app_mention" | "message" | "agent_session_stopped"))
            || user.is_empty()
            || user == self.bot_id
            || event["bot_id"].is_string()
            || event["bot_profile"].is_object()
            || event["app_id"].is_string()
            || event["hidden"] == true
            || event["is_bot"] == true
            || event["user_team"].as_str().is_some_and(|t| t != self.team)
            || !matches!(
                field(event, "subtype"),
                "" | "file_share" | "thread_broadcast"
            )
        {
            return Ok(false);
        }
        let stop = kind == "agent_session_stopped";
        let ts = field(event, if stop { "event_ts" } else { "ts" });
        if !home
            && (channel.is_empty()
                || ts.is_empty()
                || (!self.can_use(user, channel)
                    && !(self.code && user == self.owner && super::identifier(channel, "CG"))))
        {
            return Ok(false);
        }
        let direct = channel == self.im;
        let mentioned =
            kind == "app_mention" || field(event, "text").contains(&format!("<@{}>", self.bot_id));
        let mut lane = format!("{channel}:{}", root(event));
        if !home && !direct && (!mentioned || !self.can_use(user, channel) || self.code) {
            match self.route(channel, root(event), &lane).await?.as_deref() {
                Some("") if self.code && user == self.owner => lane = format!("{channel}:"),
                Some("") => return Ok(false),
                Some(_) if self.can_use(user, channel) => (),
                None if mentioned && self.can_use(user, channel) => (),
                _ => return Ok(false),
            }
        }
        // Slack sometimes includes only one user's installation. Resolve
        // ambiguous deliveries only after the cheap routing checks above.
        // An App Home event can name the person opening the tab, without
        // event_context. It only redraws the verified owner's private Home.
        let own_home = home && payload["api_app_id"] == self.app_id && channel == self.im;
        if !own_home && !self.authorized(payload) {
            let context = field(payload, "event_context");
            if context.is_empty() {
                return Ok(false);
            }
            let list = self
                .web
                .call(
                    "apps.event.authorizations.list",
                    json!({"event_context":context,"limit":100}),
                )
                .await?;
            if !self.authorized(&list) {
                return Ok(false);
            }
        }
        if home {
            self.enqueue(
                &format!("home:{}", field(payload, "event_id")),
                "home",
                &json!({"type":"home"}),
            )
            .await?;
            return Ok(false);
        }
        let key = if stop {
            format!("stop:{channel}:{ts}")
        } else {
            format!("msg:{channel}:{ts}")
        };
        // Don't retain action tokens, unfurls, nested messages, or profiles
        // while the request waits for its turn.
        let mut body = json!({});
        for key in [
            "type",
            "user",
            "channel",
            "text",
            "thread_ts",
            "ts",
            "subtype",
            "app_context",
            "files",
        ] {
            if let Some(value) = event.get(key) {
                body[key] = value.clone();
            }
        }
        if event["attachments"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
            || !event["file"].is_null()
        {
            body["attachments"] = json!([true]);
        }
        self.enqueue(&key, &lane, &body).await?;
        Ok(false)
    }

    pub(super) async fn enqueue(&self, delivery: &str, lane: &str, body: &Value) -> Result<()> {
        let sealed = self.seal.seal(&self.aad(delivery), &body.to_string());
        sqlx::query("INSERT INTO slack_inbox(team,bot,owner,delivery,lane,sealed) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING")
            .bind(&self.team).bind(&self.bot_id).bind(&self.owner).bind(delivery).bind(lane).bind(sealed)
            .execute(&self.server.0.pool).await?;
        self.arrived.notify_one();
        Ok(())
    }

    fn aad(&self, delivery: &str) -> String {
        format!(
            "slack:{}:{}:{}:{delivery}",
            self.team, self.bot_id, self.owner
        )
    }

    // Different threads can work in parallel. Keep messages in each in order,
    // including a second message arriving while its screenshot is downloading.
    pub(super) async fn requests(&self) -> Result<()> {
        let mut busy = Vec::<String>::new();
        let mut jobs = FuturesUnordered::new();
        loop {
            if jobs.len() < 8 {
                let next: Option<(i64,String,String,Vec<u8>)> = sqlx::query_as(
                    "SELECT id,lane,delivery,sealed FROM (
                         SELECT DISTINCT ON (lane) id,lane,delivery,sealed,retry_at FROM slack_inbox
                         WHERE team=$1 AND bot=$2 AND owner=$3 AND sealed IS NOT NULL AND NOT lane=ANY($4)
                         ORDER BY lane,id
                     ) AS first WHERE retry_at<=now_ms() ORDER BY id LIMIT 1")
                    .bind(&self.team).bind(&self.bot_id).bind(&self.owner).bind(&busy)
                    .fetch_optional(&self.server.0.pool).await?;
                if let Some((id, lane, key, sealed)) = next {
                    busy.push(lane.clone());
                    jobs.push(async move { (lane, self.process(id, &key, &sealed).await) });
                    continue;
                }
            }
            tokio::select! {
                Some((lane,result)) = jobs.next(), if !jobs.is_empty() => {
                    busy.retain(|l| *l!=lane);
                    result?;
                }
                () = self.arrived.notified() => (),
                () = sleep(Duration::from_secs(5)) => (),
            }
        }
    }

    async fn process(&self, id: i64, key: &str, sealed: &[u8]) -> Result<()> {
        let text = self
            .seal
            .open(&self.aad(key), sealed)
            .context("Slack key changed")?;
        let body: Value = serde_json::from_str(&text)?;
        let result = match field(&body, "type") {
            "message" | "app_mention" | "agent_session_stopped" => self.incoming(id, &body).await,
            "home" => self.home().await,
            _ => self.action(id, &body).await,
        };
        if let Err(error) = result {
            if error.downcast_ref::<super::web::Failure>() == Some(&super::web::Failure::Retry) {
                sqlx::query("UPDATE slack_inbox SET retry_at=now_ms()+15000 WHERE id=$1 AND sealed IS NOT NULL")
                    .bind(id).execute(&self.server.0.pool).await?;
                return Ok(());
            }
            if error.is::<sqlx::Error>()
                || error
                    .downcast_ref::<api::Error>()
                    .is_some_and(|e| e.code == api::Code::Unavailable)
            {
                return Err(error);
            }
            warn!("Could not complete a Slack request");
            let _ = self.dm("I couldn’t complete that Slack request. Check the run in Home before trying again.").await;
        }
        sqlx::query("UPDATE slack_inbox SET sealed=NULL WHERE id=$1 AND sealed IS NOT NULL")
            .bind(id)
            .execute(&self.server.0.pool)
            .await?;
        Ok(())
    }

    async fn incoming(&self, id: i64, event: &Value) -> Result<()> {
        let channel = field(event, "channel");
        let user = field(event, "user");
        let ts = field(event, "ts");
        let thread = root(event);
        let link = self.conversation(channel, thread).await?;
        let code = link.as_ref().is_some_and(Link::code);
        let direct = channel == self.im;
        if code {
            if !self.code || user != self.owner {
                return Ok(());
            }
            code::check(&self.web, channel).await?;
        } else if !self.can_use(user, channel)
            || (!direct
                && link.is_none()
                && event["type"] != "app_mention"
                && !field(event, "text").contains(&format!("<@{}>", self.bot_id)))
        {
            return Ok(());
        }
        if link
            .as_ref()
            .is_some_and(|l| user != self.owner && user != l.requester)
        {
            return Ok(());
        }
        let text = task(event, &self.bot_id);
        let (mut cmd, rest) = command(&text);
        if event["type"] == "agent_session_stopped" {
            cmd = "!stop";
        }
        if !direct && !code && cmd != "!stop" {
            self.web.internal(channel).await?;
        }
        // Slack only renders a threaded ephemeral if the thread already exists.
        let dest = if direct {
            thread
        } else {
            field(event, "thread_ts")
        };
        let reply = |s| self.private(channel, dest, user, s);
        match cmd {
            "!aside" | "(aside)" => return Ok(()),
            "!help" => return reply(HELP).await,
            "!status" | "!stop" | "!changes" | "!archive" => {
                let Some(link) = link else {
                    return reply("No run in this thread. Send a task to start one.").await;
                };
                return self.control(&link, user, cmd).await;
            }
            "!runs" if direct => return self.list_runs().await,
            "!link" if direct => return self.attach(id, thread, rest).await,
            "!search" if direct => return self.search(field(event, "thread_ts"), &text).await,
            "!code" if !direct || !self.code => {
                return reply("Slack Code needs to be enabled. Start it in a DM with Grateful.")
                    .await;
            }
            "!new" if code => {
                return reply("One run per Code channel. Start another with !code in a DM.").await;
            }
            "!link" | "!runs" | "!read" | "!search" if !direct => {
                return reply("Use that command in a private DM with Grateful.").await;
            }
            _ => (),
        }
        if super::sensitive(&text) {
            return reply("That message may contain credentials. Remove them and try again. If they were real, rotate them.").await;
        }
        let fresh = matches!(cmd, "!new" | "!code");
        let params = match options(if fresh { rest } else { &text }) {
            Ok(params) => params,
            Err(why) => return reply(why).await,
        };
        let has_files = event["files"]
            .as_array()
            .is_some_and(|files| !files.is_empty());
        if params.task.is_empty() && !has_files {
            return reply(HELP).await;
        }
        let current = link.as_ref().filter(|_| !fresh);
        if current.is_some() && (params.repo.is_some() || params.branch.is_some()) {
            return reply("That run already has a checkout. Use !new with the repository or branch and your task.").await;
        }
        let Some(repo) = self.repo(params.repo.unwrap_or_default()) else {
            return reply("I don’t recognize that repository. Use its full owner/name from Home.")
                .await;
        };
        if let Some(link) = &link {
            let run = self.server.run(&link.run_id.to_string()).await?;
            if fresh
                && (matches!(run.status, Status::Asking | Status::Running) || run.asks.is_some())
            {
                return reply(
                    "This run is still working. Stop it first or start a different thread.",
                )
                .await;
            }
            if !fresh && (run.status == Status::Moved || !self.permitted(&run)) {
                return reply("That checkout isn’t available here. Use !new to start another run.")
                    .await;
            }
        }
        if user != self.owner {
            return self
                .propose(
                    id,
                    event,
                    link.as_ref(),
                    &params.task,
                    repo,
                    params.branch.unwrap_or(&self.branch),
                    fresh,
                )
                .await;
        }
        let _ = self
            .web
            .call(
                "reactions.add",
                json!({"channel":channel,"timestamp":ts,"name":"eyes"}),
            )
            .await;
        let message = if cmd == "!read" {
            match read::request(&self.web, &self.channels, &params.task).await {
                Ok(message) => message,
                Err(why) => return reply(why).await,
            }
        } else {
            context::message(
                &self.web,
                event,
                &params.task,
                if fresh {
                    Some(ts)
                } else {
                    current.and_then(|l| l.last_message.as_deref())
                },
            )
            .await
        };
        if let Some(link) = current {
            self.send(id, link, message, Some(ts)).await?;
        } else {
            // The same delivery must use the same Slack Code session after a crash.
            let run = Uuid::from_bytes(
                crate::digest(&self.aad(&format!("run:{id}")))[..16]
                    .try_into()
                    .unwrap(),
            );
            let created;
            let (channel, thread) = if cmd == "!code" {
                created = code::create(&self.web, channel, ts, run, &params.task).await?;
                (created.as_str(), "")
            } else {
                (channel, thread)
            };
            self.start_run(
                id,
                Start {
                    id: run,
                    channel,
                    thread,
                    requester: user,
                    ts: Some(ts),
                    repo,
                    branch: params.branch.unwrap_or(&self.branch),
                    message,
                },
            )
            .await?;
            if cmd == "!code" {
                reply(&format!(
                    "I’m working in <#{channel}>. The Code tab will show the changes."
                ))
                .await?;
            }
        }
        Ok(())
    }

    pub(super) fn permitted(&self, run: &api::Run) -> bool {
        ![&run.title, &run.branch, &run.model]
            .iter()
            .any(|text| super::sensitive(text))
            && self.repos.iter().any(|repo| {
                format!("https://github.com/{repo}")
                    .eq_ignore_ascii_case(&api::repository(&run.repo))
            })
    }

    pub(super) async fn claim(&self, id: i64) -> Result<Tx> {
        let mut tx = runs::begin(&self.server.0.pool).await?;
        let taken =
            sqlx::query("UPDATE slack_inbox SET sealed=NULL WHERE id=$1 AND sealed IS NOT NULL")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        ensure!(taken.rows_affected() == 1, "Slack request already consumed");
        self.consume_task(&mut tx, id).await?;
        Ok(tx)
    }

    pub(super) async fn start_run(&self, id: i64, start: Start<'_>) -> Result<()> {
        let Start {
            id: run,
            channel,
            thread,
            requester,
            ts,
            repo,
            branch,
            message,
        } = start;
        let mut new = NewRun::new(
            &format!("https://github.com/{repo}"),
            branch,
            &message.request.text,
            &self.model,
        );
        new.id = run.to_string();
        new.effort = self.effort.clone();
        new.images = message.request.images;
        let mut tx = self.claim(id).await?;
        let previous: Option<Uuid> = sqlx::query_scalar(
            "SELECT run_id FROM slack_runs WHERE team=$1 AND bot=$2 AND owner=$3 AND channel=$4 AND thread=$5 AND current_run",
        ).bind(&self.team).bind(&self.bot_id).bind(&self.owner).bind(channel).bind(thread).fetch_optional(&mut *tx).await?;
        if let Some(previous) = previous {
            // A just-finished turn may not have reached Slack yet. Don't
            // retire its link before the delivery cursor has caught up.
            let old = runs::lock(&mut tx, previous).await?;
            ensure!(
                !matches!(old.run.status, Status::Running | Status::Asking)
                    && old.run.asks.is_none(),
                "The previous run is still busy"
            );
            let pending: bool = sqlx::query_scalar(
                r#"SELECT EXISTS(SELECT FROM slack_runs s JOIN events e USING(run_id)
                   WHERE s.run_id=$1 AND e.seq>s.seen AND starts_with(e.body,'{"type":"finished"'))"#,
            ).bind(previous).fetch_one(&mut *tx).await?;
            ensure!(!pending, super::web::Failure::Retry);
        }
        runs::create_in(&mut tx, new.checked()?, message.background).await?;
        sqlx::query("UPDATE slack_runs SET current_run=FALSE WHERE team=$1 AND bot=$2 AND owner=$3 AND channel=$4 AND thread=$5 AND current_run")
            .bind(&self.team).bind(&self.bot_id).bind(&self.owner).bind(channel).bind(thread).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO slack_runs(run_id,team,bot,owner,channel,thread,requester,last_message) VALUES($1,$2,$3,$4,$5,$6,$7,$8)")
            .bind(run).bind(&self.team).bind(&self.bot_id).bind(&self.owner).bind(channel).bind(thread).bind(requester).bind(ts).execute(&mut *tx).await?;
        runs::commit(tx).await?;
        Ok(())
    }

    pub(super) async fn send(
        &self,
        id: i64,
        link: &Link,
        message: context::Task,
        ts: Option<&str>,
    ) -> Result<()> {
        let mut tx = self.claim(id).await?;
        runs::send_in(
            &mut tx,
            link.run_id,
            message.request.checked()?,
            message.background,
        )
        .await?;
        sqlx::query("UPDATE slack_runs SET last_message=COALESCE($2,last_message) WHERE run_id=$1")
            .bind(link.run_id)
            .bind(ts)
            .execute(&mut *tx)
            .await?;
        runs::commit(tx).await?;
        // The runner reads corrections at the next interruptible point.
        let _ = self.server.read_now(&link.run_id.to_string()).await;
        Ok(())
    }
}

const HELP: &str = "Send a task, then reply in its thread to steer the run. Start a message with `!aside` to leave me out.\n• `!status` · `!changes` · `!stop`\n• `!new repo=team/api branch=main Fix the flaky test` starts fresh.\n• In a DM: `!runs`, `!link RUN_ID`, `!read #channel` or `!search query`. Use `!code task` to work in a dedicated Slack Code channel if enabled.\n• In Home, review changes, steer a run, or start another. Permission requests go privately to the owner.";

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_unquoted_options_change_the_checkout() {
        let value = options(
            "fix repo=team/api this `branch=not-one`\n```\nrepo=secret\n```\nbranch=release/v2",
        )
        .unwrap();
        assert_eq!(value.repo, Some("team/api"));
        assert_eq!(value.branch, Some("release/v2"));
        assert_eq!(
            value.task,
            "fix this `branch=not-one`\n```\nrepo=secret\n```"
        );
        assert!(options("repo=other repo=x").is_err());
        assert!(options("branch=--upload-pack=x").is_err());
    }
}
