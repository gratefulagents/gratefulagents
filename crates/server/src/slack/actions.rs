//! Home, shortcuts and buttons are private controls, not a second way around
//! the message policy. A view may have been open since before a redeploy.

use anyhow::{Context, Result, ensure};
use api::work::{Work, Worked};
use api::{Run, Server, Status};
use runner_core::changes::Changes;
use serde_json::{Value, json};
use uuid::Uuid;

use super::input::{Link, Start};
use super::{Slack, code, context, field, pulls, valid_branch, views};
use crate::runs;

pub(super) fn literal(text: &str) -> Value {
    json!({"type":"plain_text","text":text,"emoji":false})
}

pub(super) fn button(action: &str, label: &str, value: &str) -> Value {
    json!({"type":"button","text":literal(label),"action_id":action,"value":value})
}

pub(super) fn escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn invalid(ack: &mut Value, block: &str, why: &str) -> Result<bool> {
    ack["payload"] = json!({"response_action":"errors","errors":{(block):why}});
    Ok(false)
}

impl Slack<'_> {
    // Put a button or form in the same FIFO as text sent to its thread.
    async fn lane(&self, action: &str, value: &str) -> Result<String> {
        let thread: Option<(String, String)> = if matches!(action, "accept_task" | "reject_task") {
            sqlx::query_as("SELECT channel,thread FROM slack_proposals WHERE team=$1 AND bot=$2 AND owner=$3 AND id=$4")
                .bind(&self.team).bind(&self.bot_id).bind(&self.owner).bind(value.parse::<i64>()?)
                .fetch_optional(&self.server.0.pool).await?
        } else if matches!(action, "publish" | "dismiss" | "edit") {
            sqlx::query_as(
                "SELECT d.channel,d.thread FROM slack_drafts d JOIN slack_runs s USING(run_id)
                WHERE s.team=$1 AND s.bot=$2 AND s.owner=$3 AND d.id=$4",
            )
            .bind(&self.team)
            .bind(&self.bot_id)
            .bind(&self.owner)
            .bind(value.parse::<i64>()?)
            .fetch_optional(&self.server.0.pool)
            .await?
        } else if let Ok(id) = value.split(':').next().unwrap_or_default().parse() {
            self.link(id).await?.map(|l| (l.channel, l.thread))
        } else {
            None
        };
        Ok(thread.map_or_else(|| value.to_owned(), |(c, t)| format!("{c}:{t}")))
    }

    pub(super) async fn interactive(&self, p: &Value, ack: &mut Value) -> Result<bool> {
        if p["team"]["id"] != self.team
            || p["user"]["id"] != self.owner
            || p["user"]["team_id"]
                .as_str()
                .is_some_and(|t| t != self.team)
        {
            return Ok(false);
        }
        match field(p, "type") {
            "shortcut" => Ok(p["callback_id"] == "new"),
            "message_action" => Ok(p["callback_id"] == "from_message"
                && self.can_use(&self.owner, field(&p["channel"], "id"))),
            "view_submission" => {
                let view = &p["view"];
                let values = &view["state"]["values"];
                let task = field(&values["task"]["value"], "value").trim();
                let callback = field(view, "callback_id");
                let meta = field(view, "private_metadata");
                if super::sensitive(task) {
                    return invalid(ack, "task", "Remove any credentials before sending.");
                }
                if task.is_empty() {
                    if callback == "resume" {
                        return Ok(false);
                    }
                    return invalid(ack, "task", "Write a message first.");
                }
                let mut job = json!({"type":callback,"value":meta,"task":task});
                match callback {
                    "new" => {
                        let repo = field(&values["repo"]["value"]["selected_option"], "value");
                        let branch = field(&values["branch"]["value"], "value").trim();
                        if !self.repos.iter().any(|r| r == repo) {
                            return invalid(ack, "repo", "Choose an available repository.");
                        }
                        if !valid_branch(branch) || super::sensitive(branch) {
                            return invalid(
                                ack,
                                "branch",
                                "Enter a base branch like main or release/v2.",
                            );
                        }
                        job["repo"] = json!(repo);
                        job["branch"] = json!(branch);
                        let source = field(&values["source"]["value"], "value").trim();
                        if !source.is_empty() {
                            if !self.can_use(&self.owner, meta) {
                                return invalid(
                                    ack,
                                    "source",
                                    "This channel is no longer connected.",
                                );
                            }
                            if super::sensitive(source) {
                                return invalid(ack, "source", "Remove any credentials first.");
                            }
                            job["source"] = json!(source);
                        }
                    }
                    "resume" if Uuid::parse_str(meta).is_ok() => (),
                    "edit" if meta.parse::<i64>().is_ok() => (),
                    _ => return Ok(false),
                }
                let id = field(view, "id");
                if !id.is_empty() {
                    let lane = self.lane(callback, meta).await?;
                    self.enqueue(&format!("view:{id}"), &lane, &job).await?;
                }
                Ok(false)
            }
            "block_actions" => {
                let a = &p["actions"][0];
                let action = field(a, "action_id");
                let value = field(a, "value");
                let in_dm = p["channel"]["id"] == self.im;
                let home = p["view"]["type"] == "home";
                if !home && !in_dm && action != "feedback" {
                    return Ok(false);
                }
                match action {
                    "new" | "changes" | "resume" | "test" | "pr" => return Ok(true),
                    "edit" => return Ok(in_dm),
                    "allow" | "deny" | "publish" | "dismiss" | "accept_task" | "reject_task"
                        if in_dm => {}
                    "stop" | "status" | "refresh" | "feedback" => (),
                    _ => return Ok(false),
                }
                let ts = field(a, "action_ts");
                if !ts.is_empty() {
                    let job = json!({"type":action,"value":value,"message_ts":p["container"]["message_ts"],"channel":p["channel"]["id"]});
                    let lane = self.lane(action, value).await?;
                    self.enqueue(&format!("action:{action}:{ts}"), &lane, &job)
                        .await?;
                }
                Ok(false)
            }
            _ => Ok(false),
        }
    }

    pub(super) async fn open(&self, p: Value) -> Result<()> {
        let trigger = field(&p, "trigger_id");
        let a = &p["actions"][0];
        let value = field(a, "value");
        let view = match field(a, "action_id") {
            "edit" => return self.edit(value.parse()?, trigger).await,
            "resume" | "changes" | "test" | "pr" => {
                let (link, run) = self.owned(value).await?;
                if a["action_id"] == "changes" {
                    let loading = json!({"type":"modal","title":literal("Review changes"),"close":literal("Close"),
                        "blocks":[{"type":"section","text":literal("Reading the diff from the run’s machine…")}]});
                    let opened = self
                        .web
                        .call("views.open", json!({"trigger_id":trigger,"view":loading}))
                        .await?;
                    let mut view = match self.changes(&run).await {
                        Ok(changes) => views::changes(&run, &changes),
                        Err(_) => {
                            let mut view = loading;
                            view["blocks"][0]["text"] =
                                literal("The runner is unavailable. Resume the run and try again.");
                            view
                        }
                    };
                    self.audience(&mut view, &link);
                    self.web
                        .call(
                            "views.update",
                            json!({"view_id":opened["view"]["id"],"view":view}),
                        )
                        .await?;
                    return Ok(());
                }
                let mut view = views::resume(&run);
                if let Some(text) = match field(a, "action_id") {
                    "test" => Some(code::TESTS),
                    "pr" => Some(code::PR),
                    _ => None,
                } {
                    view["blocks"][2]["element"]["initial_value"] = json!(text);
                }
                self.audience(&mut view, &link);
                view
            }
            _ => {
                let mut view = views::new_run(&self.repos, &self.branch);
                if p["type"] == "message_action" {
                    let channel = field(&p["channel"], "id");
                    if channel != self.im {
                        self.web.internal(channel).await?;
                    }
                    views::source(&mut view, channel, field(&p["message"], "text"));
                }
                view
            }
        };
        self.web
            .call("views.open", json!({"trigger_id":trigger,"view":view}))
            .await?;
        Ok(())
    }

    fn audience(&self, view: &mut Value, link: &Link) {
        if link.channel != self.im
            && link.current_run
            && let Some(blocks) = view["blocks"].as_array_mut()
        {
            let policy = if self.direct || link.code() {
                "Replies go directly to the channel."
            } else {
                "You review replies before posting."
            };
            blocks.insert(0,json!({"type":"section","text":{"type":"mrkdwn","text":format!("This run is in <#{}>. {policy}",link.channel)}}));
        }
    }

    pub(super) async fn changes(&self, run: &Run) -> Result<Changes> {
        ensure!(
            self.permitted(run) && run.status != Status::Moved,
            "Run unavailable"
        );
        let Worked::Changes { changes } = self.server.ask_work(&run.id, Work::Changes).await?
        else {
            anyhow::bail!("Runner unavailable")
        };
        Ok(changes)
    }

    async fn owned(&self, value: &str) -> Result<(Link, Run)> {
        let link = self
            .link(value.parse()?)
            .await?
            .context("Unknown Slack run")?;
        let run = self.server.run(value).await?;
        ensure!(self.permitted(&run), "Repository no longer allowed");
        Ok((link, run))
    }

    pub(super) async fn action(&self, id: i64, job: &Value) -> Result<()> {
        let action = field(job, "type");
        let value = field(job, "value");
        let task = field(job, "task");
        match action {
            "accept_task" | "reject_task" => {
                self.decide_task(
                    id,
                    value.parse()?,
                    action == "accept_task",
                    field(job, "message_ts"),
                )
                .await?;
            }
            "code_task" => {
                let (link, _) = self.owned(value).await?;
                ensure!(
                    link.current_run
                        && link.code()
                        && self.allowed(&link)
                        && job["channel"] == link.channel,
                    "Code channel no longer connected"
                );
                code::check(&self.web, &link.channel).await?;
                self.send(id, &link, task.into(), None).await?;
            }
            "new" => {
                let repo = field(job, "repo");
                let branch = field(job, "branch");
                ensure!(
                    self.repos.iter().any(|r| r == repo) && valid_branch(branch),
                    "Checkout unavailable"
                );
                let mut message = context::Task::from(task);
                let source = field(job, "source");
                if !source.is_empty() {
                    ensure!(
                        self.can_use(&self.owner, value),
                        "Channel no longer connected"
                    );
                    if value != self.im {
                        self.web.internal(value).await?;
                    }
                    message.background = format!(
                        "Selected Slack message:\n> {}",
                        source.replace('\n', "\n> ")
                    );
                }
                let thread = self.root_message(&api::title(task)).await?;
                self.start_run(
                    id,
                    Start {
                        id: Uuid::now_v7(),
                        channel: &self.im,
                        thread: &thread,
                        requester: &self.owner,
                        ts: None,
                        repo,
                        branch,
                        message,
                    },
                )
                .await?;
            }
            "resume" => {
                let (link, run) = self.owned(value).await?;
                if !link.current_run || !self.allowed(&link) {
                    let thread = self.root_message(&run.title).await?;
                    let mut tx = self.claim(id).await?;
                    runs::send_in(&mut tx, link.run_id, task.into(), String::new()).await?;
                    sqlx::query("UPDATE slack_runs SET current_run=TRUE, channel=$2, thread=$3, requester=owner, last_message=NULL, progress_ts=NULL, shown='' WHERE run_id=$1")
                        .bind(link.run_id).bind(&self.im).bind(thread).execute(&mut *tx).await?;
                    runs::commit(tx).await?;
                } else {
                    if link.code() {
                        code::check(&self.web, &link.channel).await?;
                    } else if link.channel != self.im {
                        self.web.internal(&link.channel).await?;
                    }
                    self.send(id, &link, task.into(), None).await?;
                }
            }
            "stop" | "status" => {
                let (link, _) = self.owned(value).await?;
                self.control(
                    &link,
                    &self.owner,
                    if action == "stop" { "!stop" } else { "!status" },
                )
                .await?;
            }
            "allow" | "deny" => {
                self.decide(value, action == "allow", field(job, "message_ts"))
                    .await?
            }
            "publish" | "dismiss" | "edit" => {
                self.resolve(
                    value.parse()?,
                    (action == "edit").then_some(task),
                    action == "dismiss",
                )
                .await?
            }
            "feedback" => {
                let mut fields = value.split(':');
                let (Some(run), Some(seq), Some(vote @ ("yes" | "no")), None) =
                    (fields.next(), fields.next(), fields.next(), fields.next())
                else {
                    return Ok(());
                };
                let (link, _) = self.owned(run).await?;
                ensure!(job["channel"] == link.channel, "Wrong Slack thread");
                sqlx::query("INSERT INTO slack_feedback(run_id,seq,helpful) VALUES($1,$2,$3) ON CONFLICT(run_id,seq) DO UPDATE SET helpful=excluded.helpful")
                    .bind(link.run_id).bind(seq.parse::<i64>()?).bind(vote=="yes").execute(&self.server.0.pool).await?;
                return Ok(());
            }
            "refresh" => (),
            _ => return Ok(()),
        }
        let _ = self.home().await;
        Ok(())
    }

    async fn root_message(&self, title: &str) -> Result<String> {
        let text = format!("{title}\nReply in this thread to steer the run.");
        self.web
            .post(
                &self.im,
                "",
                "Grateful run",
                vec![json!({"type":"section","text":literal(&text)})],
            )
            .await
    }

    pub(super) async fn home(&self) -> Result<()> {
        let links: Vec<Link> = sqlx::query_as(
            "SELECT s.* FROM slack_runs s JOIN runs r ON r.id=s.run_id
             WHERE s.team=$1 AND s.bot=$2 AND s.owner=$3
             ORDER BY (r.status IN ('running','asking')) DESC, r.updated_at DESC LIMIT 10",
        )
        .bind(&self.team)
        .bind(&self.bot_id)
        .bind(&self.owner)
        .fetch_all(&self.server.0.pool)
        .await?;
        let mut runs = Vec::new();
        for link in links {
            if let Ok(run) = self.server.run(&link.run_id.to_string()).await
                && self.permitted(&run)
            {
                let prs = pulls::summary(self, link.run_id).await?;
                runs.push(views::Entry {
                    run,
                    prs,
                    channel: link.channel,
                    thread: link.thread,
                    current: link.current_run,
                });
            }
        }
        let drafts: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM slack_drafts d JOIN slack_runs s USING(run_id)
             WHERE s.team=$1 AND s.bot=$2 AND s.owner=$3 AND d.resolved IS NULL
               AND s.channel=d.channel AND s.thread=d.thread",
        )
        .bind(&self.team)
        .bind(&self.bot_id)
        .bind(&self.owner)
        .fetch_one(&self.server.0.pool)
        .await?;
        let view = views::home(&self.repos, &self.branch, &runs, drafts);
        self.web
            .call("views.publish", json!({"user_id":self.owner,"view":view}))
            .await?;
        Ok(())
    }

    pub(super) async fn private(
        &self,
        channel: &str,
        thread: &str,
        user: &str,
        text: &str,
    ) -> Result<()> {
        if channel == self.im {
            self.web.post(channel, thread, text, vec![]).await?;
        } else {
            let mut body = json!({"channel":channel,"user":user,"text":text});
            if !thread.is_empty() {
                body["thread_ts"] = json!(thread);
            }
            self.web.call("chat.postEphemeral", body).await?;
        }
        Ok(())
    }

    pub(super) async fn control(&self, link: &Link, user: &str, cmd: &str) -> Result<()> {
        let run = self.server.run(&link.run_id.to_string()).await?;
        ensure!(self.permitted(&run), "Repository no longer available");
        let owner = user == self.owner;
        let say = |text| self.private(&link.channel, &link.thread, user, text);
        match cmd {
            "!stop" => {
                self.server.cancel_run(&run.id).await?;
                if owner && link.channel != self.im {
                    return self
                        .dm("I asked the runner to stop. You can resume it from Home.")
                        .await;
                }
                say("I asked the runner to stop. You can resume it with another message.").await
            }
            "!archive"
                if link.code()
                    && owner
                    && !matches!(run.status, Status::Running | Status::Asking) =>
            {
                code::archive(&self.web, &link.channel).await?;
                sqlx::query("UPDATE slack_runs SET current_run=FALSE WHERE run_id=$1")
                    .bind(link.run_id)
                    .execute(&self.server.0.pool)
                    .await?;
                self.dm("Archived the Code channel. You can still resume the run in Home.")
                    .await
            }
            "!archive" => say("This only works in an idle Slack Code channel.").await,
            "!changes" if owner => {
                let thread = if link.channel == self.im {
                    &link.thread
                } else {
                    ""
                };
                let block = json!({"type":"section","text":literal(&run.title),
                    "accessory":button("changes","Review changes",&run.id)});
                self.web
                    .post(&self.im, thread, "Review your changes", vec![block])
                    .await?;
                Ok(())
            }
            "!changes" => say("Only the owner can open the diff.").await,
            _ => {
                let status = if run.asks.is_some() {
                    "Needs approval".into()
                } else {
                    format!("{:?}", run.status)
                };
                if !owner {
                    return say(&status).await;
                }
                let prs = pulls::summary(self, link.run_id).await?;
                let repo = run.repo.trim_start_matches("https://github.com/");
                let text = format!(
                    "*{}* · {status}\n{} · {} · {}\n`{}`{prs}",
                    escaped(&run.title),
                    escaped(repo),
                    escaped(&run.branch),
                    escaped(&run.model),
                    run.id
                );
                if link.channel == self.im {
                    say(&text).await?;
                } else {
                    self.dm(&text).await?;
                }
                if run.asks.is_some() {
                    self.question(&run).await?;
                }
                self.reminders(link.run_id).await
            }
        }
    }

    pub(super) async fn list_runs(&self) -> Result<()> {
        let mut text = String::from(
            "*Recent cloud runs* · Send `!link RUN_ID` in a new DM to connect an unlinked run.",
        );
        for run in self
            .server
            .runs()
            .await?
            .iter()
            .filter(|r| self.permitted(r) && r.status != Status::Moved)
            .take(10)
        {
            text.push_str(&format!(
                "\n• {} · {:?}\n`{}`",
                escaped(&api::title(&run.title)),
                run.status,
                run.id
            ));
        }
        self.dm(&text).await
    }

    pub(super) async fn attach(&self, id: i64, thread: &str, target: &str) -> Result<()> {
        let Ok(run) = Uuid::parse_str(target.trim_matches('`')) else {
            return self.dm("Copy a run ID from !runs.").await;
        };
        let mut tx = self.claim(id).await?;
        let state = runs::lock(&mut tx, run).await?;
        ensure!(
            self.permitted(&state.run) && state.run.status != Status::Moved,
            "Checkout unavailable"
        );
        let seq = runs::last_seq(&mut tx, run).await?;
        let added=sqlx::query("INSERT INTO slack_runs(run_id,team,bot,owner,requester,channel,thread,seen) VALUES($1,$2,$3,$4,$4,$5,$6,$7) ON CONFLICT DO NOTHING")
            .bind(run).bind(&self.team).bind(&self.bot_id).bind(&self.owner).bind(&self.im).bind(thread).bind(seq).execute(&mut *tx).await?;
        runs::commit(tx).await?;
        let note = if added.rows_affected() > 0 {
            "Linked. Reply here to continue this run. Only new replies will appear here."
        } else {
            "The run or this thread is already linked. Open Home to resume it."
        };
        self.private(&self.im, thread, &self.owner, note).await
    }
}
