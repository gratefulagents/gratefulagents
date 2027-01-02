//! Socket Mode acknowledges only after the encrypted request is durable.
//! A thread has one FIFO, including clicks and submissions from other views.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use aws_lc_rs::aead::{Aad, NONCE_LEN, Nonce};
use aws_lc_rs::digest::{SHA256, digest};
use futures_util::{SinkExt, StreamExt, stream::FuturesUnordered};
use runner_core::Provider;
use serde_json::{Value, json};
use slack_kit::input::{self, Admission, command, options, root, task};
use slack_kit::web::{Failure, receive};
use slack_kit::{code, context, field, question, read, sensitive, views};
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

use super::{Link, Local, Start, alias};
use crate::db::now;

impl Local {
    fn help(&self) -> String {
        let start = if self.repos.is_empty() {
            "Each new run starts in its own empty folder on your Mac. You can ask me to clone a repository in your message."
        } else {
            "Choose New run in Home to pick a repository and branch. Each run gets a separate worktree on your Mac. Use `!changes` to review it or `!link RUN_ID` in a DM to connect a worktree."
        };
        let mut help = format!(
            "{start} Reply in the thread to steer the run. Use `model=opus` or `effort=high` when starting a run.\n\
             `!new TASK` starts over · `!status` · `!stop` · `!aside` keeps a note out of the run.\n\
             In a DM: `!models` · `!runs` · `!read #channel TASK` · `!search QUERY` · `!code TASK`. Open Home for recent work and approvals."
        );
        if let Some(project) = self.kit_project() {
            help.push_str(&format!("\n{}", project.hint()));
        }
        help
    }

    pub(super) async fn listen(&self, connected: &AtomicBool) -> Result<()> {
        let mut delay = 1;
        loop {
            let start = Instant::now();
            let _ = self.socket(connected).await;
            connected.store(false, Ordering::Release);
            if start.elapsed().as_secs() > 60 {
                delay = 1;
            }
            sleep(Duration::from_secs(delay)).await;
            delay = (delay * 2).min(60);
        }
    }

    async fn socket(&self, connected: &AtomicBool) -> Result<()> {
        let mut socket = self.web.open_socket(&self.app_id).await?;
        connected.store(true, Ordering::Release);
        let mut openings = FuturesUnordered::new();
        loop {
            let next = tokio::select! {
                _ = openings.next(), if !openings.is_empty() => continue,
                result = receive(&mut socket) => result?,
            };
            let Some(envelope) = next else { return Ok(()) };
            if envelope["type"] == "disconnect" {
                return Ok(());
            }
            let Some(id) = envelope["envelope_id"].as_str() else {
                continue;
            };
            let mut ack = json!({"envelope_id":id});
            let open = timeout(Duration::from_secs(2), self.accept(&envelope, &mut ack)).await??;
            timeout(
                Duration::from_secs(2),
                socket.send(Message::text(ack.to_string())),
            )
            .await?
            .ok()
            .context("Could not acknowledge Slack")?;
            if open && openings.len() < 12 {
                openings.push(self.open(envelope["payload"].clone()));
            }
        }
    }

    async fn accept(&self, envelope: &Value, ack: &mut Value) -> Result<bool> {
        let p = &envelope["payload"];
        if p["api_app_id"].as_str().is_some_and(|id| id != self.app_id) {
            return Ok(false);
        }
        match field(envelope, "type") {
            "interactive" => return self.interactive(p, ack).await,
            "slash_commands" => self.slash(p, ack).await?,
            "events_api" if self.draft_runs || p["event"]["user"] == self.owner => {
                let admission = Admission {
                    web: &self.web,
                    config: &self.config,
                    im: &self.im,
                    app_id: &self.app_id,
                    bot_id: &self.bot_id,
                };
                if let Some(mut job) = admission
                    .event(p, |c, t, lane| self.route(c, t, lane))
                    .await?
                {
                    if self.for_lead(&job.body).await? {
                        job.lane = self.lead_lane();
                    }
                    self.enqueue(&job.key, &job.lane, &job.body).await?;
                }
            }
            _ => (),
        }
        Ok(false)
    }

    // An accepted mention can still be creating its checkout. Read both
    // sides of that transition in the same SQLite snapshot.
    async fn route(&self, channel: String, thread: String, lane: String) -> Result<Option<String>> {
        Ok(sqlx::query_scalar(
            "SELECT thread FROM (
               SELECT s.thread, 0 AS priority FROM slack_runs s JOIN runs r ON r.id=s.run_id
               WHERE installation=?1 AND channel=?2 AND (thread=?3 OR thread='') AND current_run
                 AND (thread='' OR r.updated_at>=?4 OR r.status IN ('running','asking'))
               UNION ALL SELECT ?3, 1 FROM slack_inbox WHERE installation=?1
                 AND lane=?5 AND body IS NOT NULL AND ?3<>''
             ) ORDER BY priority,thread DESC LIMIT 1",
        )
        .bind(&self.key)
        .bind(channel)
        .bind(thread)
        .bind(now() - self.idle_minutes * 60_000)
        .bind(lane)
        .fetch_optional(self.pool())
        .await?)
    }

    pub(super) async fn conversation(&self, channel: &str, thread: &str) -> Result<Option<Link>> {
        Ok(sqlx::query_as(
            "SELECT s.* FROM slack_runs s JOIN runs r ON r.id=s.run_id
             WHERE installation=? AND channel=? AND (thread=? OR thread='') AND current_run
               AND (thread='' OR r.updated_at>=? OR r.status IN ('running','asking'))
             ORDER BY thread DESC LIMIT 1",
        )
        .bind(&self.key)
        .bind(channel)
        .bind(thread)
        .bind(now() - self.idle_minutes * 60_000)
        .fetch_optional(self.pool())
        .await?)
    }

    // Code's create method accepts a stable session ID for retries.
    pub(super) fn job_id(&self, value: &str) -> Uuid {
        let hash = digest(&SHA256, format!("{}:{value}", self.key).as_bytes());
        Uuid::from_bytes(hash.as_ref()[..16].try_into().unwrap())
    }

    fn seal(&self, key: &str, body: &Value) -> Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec(body)?;
        let nonce = self
            .seal
            .seal_in_place_append_tag(Aad::from(key), &mut bytes)
            .ok()
            .context("Could not seal delivery")?;
        Ok([nonce.as_ref().as_slice(), &bytes].concat())
    }

    pub(super) async fn enqueue(&self, key: &str, lane: &str, body: &Value) -> Result<()> {
        let sealed = self.seal(key, body)?;
        sqlx::query("INSERT INTO slack_inbox(installation,delivery,lane,body,received) VALUES(?,?,?,?,?) ON CONFLICT DO NOTHING")
            .bind(&self.key).bind(key).bind(lane).bind(sealed).bind(now()).execute(self.pool()).await?;
        self.arrived.notify_one();
        Ok(())
    }

    pub(super) async fn requests(&self) -> Result<()> {
        let mut busy = Vec::<String>::new();
        let mut tasks = FuturesUnordered::new();
        loop {
            if tasks.len() < 6 {
                let next: Option<(i64,String,String,Vec<u8>)> = sqlx::query_as(
                    "SELECT id,lane,delivery,body FROM slack_inbox i
                     WHERE installation=? AND body IS NOT NULL AND retry_at<=?
                       AND lane NOT IN (SELECT value FROM json_each(?))
                       AND NOT EXISTS (SELECT 1 FROM slack_inbox earlier WHERE earlier.installation=i.installation
                           AND earlier.lane=i.lane AND earlier.id<i.id AND earlier.body IS NOT NULL)
                     ORDER BY id LIMIT 1")
                    .bind(&self.key).bind(now()).bind(serde_json::to_string(&busy)?).fetch_optional(self.pool()).await?;
                if let Some((id, lane, key, body)) = next {
                    busy.push(lane.clone());
                    tasks.push(async move { (lane, self.process(id, &key, body).await) });
                    continue;
                }
            }
            tokio::select! {
                Some((lane,result)) = tasks.next(), if !tasks.is_empty() => {busy.retain(|l| *l!=lane); result?;}
                () = self.arrived.notified() => (),
                () = sleep(Duration::from_secs(5)) => (),
            }
        }
    }

    fn unseal(&self, key: &str, bytes: &mut [u8]) -> Option<Value> {
        let (nonce, data) = bytes.split_at_mut_checked(NONCE_LEN)?;
        let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
        let plain = self.seal.open_in_place(nonce, Aad::from(key), data).ok()?;
        serde_json::from_slice(plain).ok()
    }

    async fn process(&self, id: i64, key: &str, mut bytes: Vec<u8>) -> Result<()> {
        let result = if let Some(job) = self.unseal(key, &mut bytes) {
            match field(&job, "type") {
                "message" | "app_mention" | "agent_session_stopped" => {
                    self.incoming(id, &job).await
                }
                "question" => self.ask(id, &job).await,
                "dismiss_run" => self.dismiss_run(field(&job, "message_ts")).await,
                "home" => self.home().await,
                _ => self.action(id, &job).await,
            }
        } else {
            Err(anyhow::anyhow!("Invalid receipt"))
        };
        if let Err(e) = result {
            if Failure::passes(&e) || e.is::<sqlx::Error>() {
                sqlx::query("UPDATE slack_inbox SET retry_at=? WHERE id=? AND body IS NOT NULL")
                    .bind(now() + 15_000)
                    .bind(id)
                    .execute(self.pool())
                    .await?;
                return Ok(());
            }
            let note = if self.repos.is_empty() {
                "I couldn’t complete that request on your Mac. Check the run in Home before trying again."
            } else {
                "I couldn’t complete that request on your Mac. Check the selected repository, local branch and run in Home before trying again."
            };
            let _ = self.dm(note).await;
        }
        sqlx::query("UPDATE slack_inbox SET body=NULL WHERE id=? AND body IS NOT NULL")
            .bind(id)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    pub(super) async fn maintenance(&self) -> Result<()> {
        loop {
            sqlx::query("UPDATE slack_inbox SET draft=NULL WHERE installation=? AND draft IS NOT NULL AND received<?")
                .bind(&self.key).bind(now() - 86_400_000).execute(self.pool()).await?;
            sqlx::query("DELETE FROM slack_inbox WHERE installation=? AND received<?")
                .bind(&self.key)
                .bind(now() - 7 * 86_400_000)
                .execute(self.pool())
                .await?;
            let _ = self.poll_pulls().await;
            sleep(Duration::from_secs(60)).await;
        }
    }

    async fn ask(&self, id: i64, source: &Value) -> Result<()> {
        if !self.draft_runs {
            return Ok(());
        }
        // An immediate reply or click must wait for Slack's timestamp to be saved.
        let _guard = self.asking.lock().await;
        let ts = question::ask(&self.web, &self.im, source).await?;
        let key = question::key(&self.im, &ts);
        let draft = self.seal(&key, source)?;
        sqlx::query(
            "UPDATE slack_inbox SET body=NULL, question=?, draft=?, received=?
             WHERE installation=? AND id=? AND body IS NOT NULL",
        )
        .bind(key)
        .bind(draft)
        .bind(now())
        .bind(&self.key)
        .bind(id)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    async fn draft_run(&self, thread: &str) -> Result<Option<question::Draft>> {
        let _guard = self.asking.lock().await;
        let key = question::key(&self.im, thread);
        let row: Option<(i64, Option<Vec<u8>>)> = sqlx::query_as(
            "SELECT id, CASE WHEN received>=? THEN draft END FROM slack_inbox
             WHERE installation=? AND question=?",
        )
        .bind(now() - 86_400_000)
        .bind(&self.key)
        .bind(&key)
        .fetch_optional(self.pool())
        .await?;
        Ok(row.map(|(id, draft)| question::Draft {
            id,
            source: draft
                .filter(|_| self.draft_runs)
                .and_then(|mut data| self.unseal(&key, &mut data)),
        }))
    }

    async fn dismiss_run(&self, thread: &str) -> Result<()> {
        let guard = self.asking.lock().await;
        // Keep the question key so a rate-limited update can be retried.
        let closed =
            sqlx::query("UPDATE slack_inbox SET draft=NULL WHERE installation=? AND question=?")
                .bind(&self.key)
                .bind(question::key(&self.im, thread))
                .execute(self.pool())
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
        ensure!(event["user"] == self.owner);
        let channel = field(event, "channel");
        let thread = root(event);
        let ts = field(event, "ts");
        let direct = channel == self.im;
        let mut link = self.conversation(channel, thread).await?;
        // A thread with a project's conversation stays one.
        let spoken = match &link {
            None if direct => self.spoken(thread).await?,
            _ => None,
        };
        let with_lead = spoken.is_some() && spoken.as_ref() == self.project_id();
        if with_lead {
            link = self.lead_in(thread).await?;
        }
        let code = link.as_ref().is_some_and(Link::code);
        if !direct
            && link.is_none()
            && event["type"] != "app_mention"
            && !field(event, "text").contains(&format!("<@{}>", self.bot_id))
        {
            return Ok(());
        }
        self.channel(channel, code).await?;
        let text = task(event, &self.bot_id);
        let (mut cmd, rest) = command(&text);
        if event["type"] == "agent_session_stopped" {
            cmd = "!stop";
        }
        let dest = if direct {
            thread
        } else {
            field(event, "thread_ts")
        };
        let reply = |text| self.private(channel, dest, text);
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
                        .dm("There’s no run in that thread. Send a task to start one.")
                        .await;
                };
                return self.control(&link, cmd).await;
            }
            "!runs" if direct => return self.list_runs().await,
            "!models" if direct => {
                let listed = self.service.list_models(true).await.unwrap_or_default();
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
                    .dm("Enable Slack Code on this Mac, then start with !code in a DM.")
                    .await;
            }
            "!new" if code => {
                return self
                    .dm("Start another Code channel with !code in a DM.")
                    .await;
            }
            "!models" | "!runs" | "!link" | "!read" | "!search" | "!project" if !direct => {
                return self.dm("Use that command in a private DM.").await;
            }
            "!project" if self.project.is_none() => {
                return self
                    .dm("This Slack isn’t for one project. Change what it’s used for in Slack settings on your Mac.")
                    .await;
            }
            _ => (),
        }
        if spoken.is_some() && !with_lead {
            return reply(input::WITH_ANOTHER).await;
        }
        if sensitive(&text) {
            return self
                .dm("That message may contain credentials. Remove them and try again.")
                .await;
        }
        let fresh = matches!(cmd, "!new" | "!code");
        let lead = match &link {
            Some(link) => self.lead().await?.as_ref() == Some(&link.run_id),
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
            if task.is_empty() && !event["files"].as_array().is_some_and(|f| !f.is_empty()) {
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
            Ok(p) => p,
            Err(why) => return self.dm(why).await,
        };
        let repo = params
            .repo
            .or_else(|| self.repo_for(channel).and_then(alias))
            .unwrap_or_default();
        let checkout = match self.checkout(repo, params.branch.unwrap_or(self.base())) {
            Ok(checkout) => checkout,
            Err(why) => return self.dm(why).await,
        };
        if params.task.is_empty() && draft.is_some() {
            return reply(question::REPLY).await;
        }
        if params.task.is_empty() && !event["files"].as_array().is_some_and(|f| !f.is_empty()) {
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
        if let Some(link) = &link {
            let Some(run) = self.service.0.db.run(&link.run_id).await? else {
                return Ok(());
            };
            if fresh
                && (matches!(run.status, crate::Status::Running | crate::Status::Asking)
                    || run.asks.is_some())
            {
                return self
                    .dm("Stop this run first or start a different thread.")
                    .await;
            }
            if !fresh && self.available(run, Some(link)).is_err() {
                return self
                    .dm("That local run is unavailable. Use !new for another run.")
                    .await;
            }
        }
        let choice = if params.overrides() {
            let listed = self.service.models().await.unwrap_or_default();
            let mut choice = match params.choice(&self.default_model()?, &listed) {
                Ok(choice) => choice,
                Err(why) => return self.dm(&why).await,
            };
            let provider = Provider::for_model(&choice.model);
            if !self.service.signed_in(provider) {
                return self
                    .dm(&format!(
                        "Sign in to {} on your Mac to use {}.",
                        provider.name(),
                        choice.model
                    ))
                    .await;
            }
            if params.effort.is_none() {
                choice.effort = self.service.effort_for(&choice.model);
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
                Ok(m) => m,
                Err(why) => return self.dm(why).await,
            }
        } else {
            let since = if fresh {
                Some(ts)
            } else {
                current.and_then(|l| l.last_message.as_deref())
            };
            context::message(&self.web, event, &params.task, since).await
        };
        if let Some(link) = current {
            self.send(id, link, message, Some(ts)).await?;
        } else {
            let run = self.job_id(&format!("run:{id}"));
            let created;
            let (channel, thread) = if cmd == "!code" {
                created = code::create(&self.web, channel, ts, run, &params.task).await?;
                (created.as_str(), "")
            } else {
                (channel, thread)
            };
            self.start(
                id,
                Start {
                    run_id: run.to_string(),
                    question: draft.as_ref().map(|(id, _)| *id),
                    channel,
                    thread,
                    ts: Some(ts),
                    checkout,
                    choice,
                    message,
                },
            )
            .await?;
            if let Some((_, source)) = draft {
                question::started(&self.web, &self.im, thread, &source).await;
            }
            if cmd == "!code" {
                self.private(
                    &self.im,
                    dest,
                    &format!("I’m working in <#{channel}> on your Mac."),
                )
                .await?;
            }
        }
        Ok(())
    }
}
