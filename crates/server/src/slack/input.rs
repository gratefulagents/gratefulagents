//! Route Slack deliveries through the server's encrypted inbox.

use anyhow::{Context, Result, ensure};
use api::{NewRun, Server, Status};
use futures_util::{StreamExt, stream::FuturesUnordered};
use runner_core::model::ModelChoice;
use runner_core::{ByProvider, Provider};
use serde_json::{Value, json};
pub(super) use slack_kit::input::root;
use slack_kit::input::{self, Admission, command, options, task};
use slack_kit::question;
use sqlx::FromRow;
use tokio::time::{Duration, sleep};
use tracing::warn;
use uuid::Uuid;

use super::{Slack, code, context, field, read, views};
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
    pub question: Option<i64>,
    pub channel: &'a str,
    pub thread: &'a str,
    pub requester: &'a str,
    pub ts: Option<&'a str>,
    pub repo: &'a str,
    pub branch: &'a str,
    pub choice: Option<input::Choice>,
    pub message: context::Task,
}

impl Slack<'_> {
    fn help(&self) -> String {
        let start = if self.repos.is_empty() {
            "Each new run starts in an empty folder. You can ask me to clone a repository in your message."
        } else {
            "Choose New run in Home to pick a repository and branch. Use `!changes` to review changes or `!link RUN_ID` in a DM to connect a run."
        };
        let mut help = format!(
            "Send a task, then reply in its thread to steer the run. {start}\n\
             • `!status` · `!stop` · `!aside` keeps a note out of the run.\n\
             • `!new model=opus effort=high Fix the flaky test` starts fresh.\n\
             • In a DM: `!models`, `!runs`, `!read #channel` or `!search query`. Use `!code task` to work in a dedicated Slack Code channel if enabled.\n\
             • In Home, steer a run or start another. Permission requests go privately to the owner."
        );
        if let Some(project) = self.kit_project() {
            help.push_str(&format!("\n• {}", project.hint()));
        }
        help
    }

    async fn slash(&self, payload: &Value, ack: &mut Value) -> Result<bool> {
        let channel = field(payload, "channel_id");
        let trigger = field(payload, "trigger_id");
        if !self.code
            || payload["team_id"] != self.team
            || payload["user_id"] != self.owner
            || payload["api_app_id"] != self.app_id
            || trigger.is_empty()
            || !super::identifier(channel, "CG")
        {
            return Ok(false);
        }
        let Some(link) = self
            .conversation(channel, "")
            .await?
            .filter(|l| l.code() && self.allowed(l))
        else {
            return Ok(false);
        };
        let Some(task) = code::task(field(payload, "command")) else {
            return Ok(false);
        };
        let args = field(payload, "text").trim();
        // Neither response_url nor trigger_id should be saved or sent to the model.
        let key = Uuid::from_bytes(crate::digest(trigger)[..16].try_into().unwrap());
        let key = format!("slash:{key}");
        let lane = format!("{channel}:");
        if super::sensitive(args) || args.len() > 3000 {
            self.enqueue(&key, &lane, &json!({"type":"invalid_code_task"}))
                .await?;
            return Ok(false);
        }
        self.enqueue(&key, &lane,
            &json!({"type":"code_task","channel":channel,"value":link.run_id,"task":format!("{task}\n{args}").trim()})).await?;
        ack["payload"] = json!({"response_type":"ephemeral","text":"Sent to gratefulagents."});
        Ok(false)
    }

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

    // A single snapshot covers both sides of the transaction that consumes
    // an initial mention and creates its run. Never collect ambient replies.
    async fn route(&self, channel: String, thread: String, lane: String) -> Result<Option<String>> {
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
        if envelope["type"] != "events_api" {
            return Ok(false);
        }
        let admission = Admission {
            web: &self.web,
            config: &self.config,
            im: &self.im,
            app_id: &self.app_id,
            bot_id: &self.bot_id,
        };
        if let Some(mut delivery) = admission
            .event(payload, |channel, thread, lane| {
                self.route(channel, thread, lane)
            })
            .await?
        {
            if self.for_lead(&delivery.body).await? {
                delivery.lane = self.lead_lane();
            }
            self.enqueue(&delivery.key, &delivery.lane, &delivery.body)
                .await?;
        }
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
            "question" => self.ask(id, &body).await,
            "dismiss_run" => self.dismiss_run(field(&body, "message_ts")).await,
            "home" => self.home().await,
            _ => self.action(id, &body).await,
        };
        if let Err(error) = result {
            if super::web::Failure::passes(&error) {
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

    async fn ask(&self, id: i64, source: &Value) -> Result<()> {
        if !self.draft_runs {
            return Ok(());
        }
        // An immediate reply or click must wait for Slack's timestamp to be saved.
        let _guard = self.asking.lock().await;
        let ts = question::ask(&self.web, &self.im, source).await?;
        let key = question::key(&self.im, &ts);
        let draft = self.seal.seal(&self.aad(&key), &source.to_string());
        sqlx::query(
            "UPDATE slack_inbox SET sealed=NULL, question=$1, draft=$2, received=now_ms()
             WHERE id=$3 AND sealed IS NOT NULL",
        )
        .bind(key)
        .bind(draft)
        .bind(id)
        .execute(&self.server.0.pool)
        .await?;
        Ok(())
    }

    async fn draft_run(&self, thread: &str) -> Result<Option<question::Draft>> {
        let _guard = self.asking.lock().await;
        let key = question::key(&self.im, thread);
        let row: Option<(i64, Option<Vec<u8>>)> = sqlx::query_as(
            "SELECT id, CASE WHEN received>=now_ms()-86400000 THEN draft END FROM slack_inbox
             WHERE team=$1 AND bot=$2 AND owner=$3 AND question=$4",
        )
        .bind(&self.team)
        .bind(&self.bot_id)
        .bind(&self.owner)
        .bind(&key)
        .fetch_optional(&self.server.0.pool)
        .await?;
        Ok(row.map(|(id, draft)| question::Draft {
            id,
            source: draft
                .filter(|_| self.draft_runs)
                .and_then(|data| self.seal.open(&self.aad(&key), &data))
                .and_then(|s| serde_json::from_str(&s).ok()),
        }))
    }

    async fn dismiss_run(&self, thread: &str) -> Result<()> {
        let guard = self.asking.lock().await;
        // Keep the question key so a rate-limited update can be retried.
        let closed = sqlx::query(
            "UPDATE slack_inbox SET draft=NULL WHERE team=$1 AND bot=$2 AND owner=$3 AND question=$4",
        )
        .bind(&self.team)
        .bind(&self.bot_id)
        .bind(&self.owner)
        .bind(question::key(&self.im, thread))
        .execute(&self.server.0.pool)
        .await?;
        drop(guard);
        if closed.rows_affected() == 1 {
            self.web
                .update(&self.im, thread, question::DISMISSED, vec![])
                .await?;
        }
        Ok(())
    }

    /// Show that a message arrived.
    async fn seen(&self, channel: &str, ts: &str) {
        let eyes = json!({"channel":channel,"timestamp":ts,"name":"eyes"});
        let _ = self.web.call("reactions.add", eyes).await;
    }

    async fn incoming(&self, id: i64, event: &Value) -> Result<()> {
        let channel = field(event, "channel");
        let user = field(event, "user");
        let ts = field(event, "ts");
        let thread = root(event);
        let direct = channel == self.im;
        let mut link = self.conversation(channel, thread).await?;
        // A thread with a project's conversation stays one.
        let spoken = match &link {
            None if direct => self.spoken(thread).await?,
            _ => None,
        };
        let with_lead = spoken.is_some() && spoken == self.project_id();
        if with_lead {
            link = self.lead_in(thread).await?;
        }
        let code = link.as_ref().is_some_and(Link::code);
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
        if matches!(cmd, "!aside" | "(aside)") {
            return Ok(());
        }
        let draft = if direct
            && link.is_none()
            && thread != ts
            && let Some(draft) = self.draft_run(thread).await?
        {
            match draft.answer(cmd) {
                Ok(source) => Some(source),
                Err(why) => return reply(why).await,
            }
        } else {
            None
        };
        match cmd {
            "!help" if direct => {
                let text = self.help();
                let blocks = views::guide(&text, self.kit_project());
                self.web.post(channel, dest, &text, blocks).await?;
                return Ok(());
            }
            "!help" => return reply(&self.help()).await,
            "!status" | "!stop" | "!changes" | "!archive" => {
                let Some(link) = link else {
                    return self
                        .dm("No run in that thread. Send a task to start one.")
                        .await;
                };
                return self.control(&link, user, cmd).await;
            }
            "!runs" if direct => return self.list_runs().await,
            "!models" if direct && user == self.owner => {
                let listed = self.list_models(true).await?;
                return match input::menu(&listed) {
                    Ok(menu) => reply(&menu).await,
                    Err(why) => self.dm(why).await,
                };
            }
            "!link" if direct => return self.attach(id, thread, rest).await,
            "!search" if direct => {
                return read::search(
                    &self.web,
                    &self.team,
                    &self.im,
                    &self.owner,
                    field(event, "thread_ts"),
                    &text,
                )
                .await;
            }
            "!code" if !direct || !self.code => {
                return self
                    .dm("Slack Code needs to be enabled. Start it in a DM with gratefulagents.")
                    .await;
            }
            "!new" if code => {
                return self
                    .dm("One run per Code channel. Start another with !code in a DM.")
                    .await;
            }
            "!models" | "!link" | "!runs" | "!read" | "!search" | "!project" if !direct => {
                return self
                    .dm("Use that command in a private DM with gratefulagents.")
                    .await;
            }
            "!project" if self.project.is_none() => {
                return self
                    .dm("This Slack isn’t for one project. Change what it’s used for in Slack settings in the app.")
                    .await;
            }
            _ => (),
        }
        if spoken.is_some() && !with_lead {
            return reply(input::WITH_ANOTHER).await;
        }
        if super::sensitive(&text) {
            return self.dm("That message may contain credentials. Remove them and try again. If they were real, rotate them.").await;
        }
        let fresh = matches!(cmd, "!new" | "!code");
        let has_files = event["files"]
            .as_array()
            .is_some_and(|files| !files.is_empty());
        let lead = match &link {
            Some(link) => self.lead().await? == Some(link.run_id),
            None => with_lead,
        };
        let named = cmd == "!project";
        if fresh && lead {
            return reply(input::WITH_CONVERSATION).await;
        }
        if named && !lead && link.is_some() {
            return reply(input::WITH_RUN).await;
        }
        let open = direct && link.is_none() && draft.is_none() && !fresh;
        if named || lead || (open && self.config.conversation) {
            // It chooses where and how the runs it starts work by itself.
            let task = if named { rest } else { &text };
            if task.is_empty() && !has_files {
                return self.dm(&self.help()).await;
            }
            self.seen(channel, ts).await;
            let since = link
                .as_ref()
                .map(|link| link.last_message.as_deref().unwrap_or(ts));
            let message = match cmd {
                "!read" => match read::request(&self.web, &self.channels, task).await {
                    Ok(message) => message,
                    Err(why) => return self.dm(why).await,
                },
                _ => context::message(&self.web, event, task, since).await,
            };
            return self.tell(id, thread, ts, message).await;
        }
        let params = match options(if fresh { rest } else { &text }) {
            Ok(params) => params,
            Err(why) => return self.dm(why).await,
        };
        if params.task.is_empty() && draft.is_some() {
            return reply(question::REPLY).await;
        }
        if params.task.is_empty() && !has_files {
            return self.dm(&self.help()).await;
        }
        let current = link.as_ref().filter(|_| !fresh);
        if current.is_some()
            && (params.repo.is_some() || params.branch.is_some() || params.overrides())
        {
            return self
                .dm("Use !new to change repository, branch, model or reasoning effort.")
                .await;
        }
        let (repo, branch) = if self.repos.is_empty() {
            if params.repo.is_some() || params.branch.is_some() {
                return self.dm(match self.project {
                    Some(_) => "This project has no GitHub repository. Leave out repo= and branch= or add one to the project.",
                    None => "No repository is attached. Leave out repo= and branch= and ask me to clone the repository in your task.",
                }).await;
            }
            ("", String::new())
        } else {
            let repo = params.repo.or_else(|| self.repo_for(channel));
            let Some(repo) = repo.and_then(|name| self.repo(name)) else {
                return self
                    .dm("I don’t recognize that repository. Use its full owner/name from Home.")
                    .await;
            };
            let named = params.branch.map(str::to_owned);
            (repo, named.unwrap_or_else(|| self.branch_of(repo)))
        };
        if let Some(link) = &link {
            let run = self.server.run(&link.run_id.to_string()).await?;
            if fresh
                && (matches!(run.status, Status::Asking | Status::Running) || run.asks.is_some())
            {
                return self
                    .dm("This run is still working. Stop it first or start a different thread.")
                    .await;
            }
            if !fresh && (run.status == Status::Moved || !self.permitted(&run)) {
                return self
                    .dm("That checkout isn’t available here. Use !new to start another run.")
                    .await;
            }
        }
        if user != self.owner {
            if params.overrides() {
                return self.dm("A teammate tried to choose a model or reasoning effort. Only the owner can do that.").await;
            }
            return self
                .propose(id, event, link.as_ref(), &params.task, repo, &branch, fresh)
                .await;
        }
        let choice = if params.overrides() {
            let listed = self.list_models(false).await?;
            let choice = match params.choice(&self.model, &listed) {
                Ok(choice) => choice,
                Err(why) => return self.dm(&why).await,
            };
            let provider = Provider::for_model(&choice.model);
            if !self.server.login(provider).await?.signed_in {
                return self
                    .dm(&format!(
                        "Sign in to {} on the server to use {}.",
                        provider.name(),
                        choice.model
                    ))
                    .await;
            }
            Some(choice)
        } else {
            None
        };
        self.seen(channel, ts).await;
        let message = if let Some((_, source)) = &draft {
            question::message(&self.web, event, &params.task, source).await
        } else if cmd == "!read" {
            match read::request(&self.web, &self.channels, &params.task).await {
                Ok(message) => message,
                Err(why) => return self.dm(why).await,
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
                    question: draft.as_ref().map(|(id, _)| *id),
                    channel,
                    thread,
                    requester: user,
                    ts: Some(ts),
                    repo,
                    branch: &branch,
                    choice,
                    message,
                },
            )
            .await?;
            if let Some((_, source)) = draft {
                question::started(&self.web, &self.im, thread, &source).await;
            }
            if cmd == "!code" {
                let mut text = format!("I’m working in <#{channel}>.");
                if !repo.is_empty() {
                    text.push_str(" The Code tab will show the changes.");
                }
                reply(&text).await?;
            }
        }
        Ok(())
    }

    async fn list_models(&self, refresh: bool) -> Result<Vec<ModelChoice>> {
        let mut available = ByProvider::default();
        for provider in Provider::ALL {
            available[provider] = self.server.login(provider).await?.signed_in;
        }
        // An explicit ID still works if discovery is down.
        let listed = self
            .models
            .list(&available, refresh, |p, rejected| async move {
                Ok(self.server.access_after(p, rejected).await?.into())
            })
            .await;
        Ok(listed.unwrap_or_default())
    }

    /// Check a run already linked to this installation. Adding a repository
    /// later doesn't change a thread that started without one.
    pub(super) fn permitted(&self, run: &api::Run) -> bool {
        if [&run.title, &run.branch, &run.model]
            .iter()
            .any(|text| super::sensitive(text))
        {
            return false;
        }
        let own = self.project_id().map(|id| id.to_string());
        let ours = run.project == own;
        if run.coordinator {
            // Only its project's own Slack lets the owner speak to it.
            return ours && own.is_some();
        }
        if run.repo.is_empty() {
            // Having been this Slack's while it was for another project is
            // not enough.
            return run.branch.is_empty() && (ours || own.is_none());
        }
        let url = api::repository(&run.repo);
        self.repos
            .iter()
            .any(|repo| super::checkout_url(repo).eq_ignore_ascii_case(&url))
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
            question,
            channel,
            thread,
            requester,
            ts,
            repo,
            branch,
            choice,
            message,
        } = start;
        let (model, effort) = match choice {
            Some(choice) => (choice.model, choice.effort),
            None => (self.model.clone(), self.effort.clone()),
        };
        let mut new = NewRun::new(
            &super::checkout_url(repo),
            branch,
            &message.request.text,
            &model,
        );
        new.id = run.to_string();
        new.effort = effort;
        new.images = message.request.images;
        // Its repository says so otherwise.
        new.project = self
            .project_id()
            .filter(|_| repo.is_empty())
            .map(|id| id.to_string());
        let mut tx = self.claim(id).await?;
        if let Some(question) = question {
            let taken = sqlx::query(
                "UPDATE slack_inbox SET draft=NULL, question=NULL
                WHERE id=$1 AND draft IS NOT NULL",
            )
            .bind(question)
            .execute(&mut *tx)
            .await?;
            ensure!(taken.rows_affected() == 1, "Slack draft closed");
        }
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
        sqlx::query("INSERT INTO slack_runs(run_id,team,bot,owner,channel,thread,requester,last_message,project) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)")
            .bind(run).bind(&self.team).bind(&self.bot_id).bind(&self.owner).bind(channel).bind(thread).bind(requester).bind(ts).bind(self.project_id()).execute(&mut *tx).await?;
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
