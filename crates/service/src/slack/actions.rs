//! Slack Home, owner DMs, shortcuts and the controls they open.

use std::collections::HashMap;

use anyhow::{Context, Result, ensure};
use api::{Run, Status};
use serde_json::{Value, json};
use slack_kit::actions::{self, Interaction};
use slack_kit::output::{problem, project_thread};
use slack_kit::{button, code, context, escaped, field, identifier, literal, sensitive, views};
use uuid::Uuid;

use super::{Link, Local, Start, run};

const NO_CHANGES: &str = "This run started without a repository, so I don’t track changes. Ask me to review the files in the run’s thread instead.";

impl Local {
    pub(super) async fn slash(&self, p: &Value, ack: &mut Value) -> Result<()> {
        let channel = field(p, "channel_id");
        let trigger = field(p, "trigger_id");
        if !self.code
            || p["team_id"] != self.team
            || p["user_id"] != self.owner
            || p["api_app_id"] != self.app_id
            || trigger.is_empty()
            || !identifier(channel, "CG")
        {
            return Ok(());
        }
        let Some(link) = self.conversation(channel, "").await?.filter(Link::code) else {
            return Ok(());
        };
        let Some(task) = code::task(field(p, "command")) else {
            return Ok(());
        };
        let args = field(p, "text").trim();
        let key = format!("slash:{}", self.job_id(trigger));
        let lane = format!("{channel}:");
        if sensitive(args) || args.len() > 3000 {
            return self
                .enqueue(&key, &lane, &json!({"type":"invalid_code_task"}))
                .await;
        }
        self.enqueue(&key, &lane,
            &json!({"type":"code_task","channel":channel,"value":link.run_id,"task":format!("{task}\n{args}").trim()})).await?;
        ack["payload"] =
            json!({"response_type":"ephemeral","text":"Sent to gratefulagents on your Mac."});
        Ok(())
    }

    pub(super) async fn interactive(&self, p: &Value, ack: &mut Value) -> Result<bool> {
        let project = self.kit_project().map(|p| p.id);
        match actions::interactive(&self.config, &self.aliases(), project, &self.im, p, ack) {
            Interaction::Ignore => (),
            Interaction::Open => return Ok(true),
            Interaction::Job { key, body } => {
                let action = field(&body, "type");
                let value = field(&body, "value");
                let lane = match action {
                    "accept_task" | "reject_task" => return Ok(false),
                    "dismiss_run" => Some(format!("{}:{}", self.im, field(&body, "message_ts"))),
                    "publish" | "dismiss" | "edit" => sqlx::query_scalar::<_,String>(
                        "SELECT d.channel || ':' || d.thread FROM slack_drafts d JOIN slack_runs s USING(run_id)
                         WHERE s.installation=? AND d.id=? AND d.resolved IS NULL")
                        .bind(&self.key).bind(value.parse::<i64>()?).fetch_optional(self.pool()).await?,
                    "refresh" => Some("home".into()),
                    "new" => Some(key.clone()),
                    "project" => Some(self.lead_lane()),
                    _ => match value.split(':').next().unwrap_or_default() {
                        id if self.lead().await?.as_deref() == Some(id) => Some(self.lead_lane()),
                        id => self.link(id).await?.map(|l| format!("{}:{}", l.channel, l.thread)),
                    },
                };
                if let Some(lane) = lane {
                    self.enqueue(&key, &lane, &body).await?;
                }
            }
        }
        Ok(false)
    }

    // Private Home can still resume a replaced thread in a new DM. It may
    // never redirect a current channel run through a stale button.
    async fn owned(&self, id: &str) -> Result<(Link, Run)> {
        let link = self.link(id).await?.context("Unknown Slack run")?;
        let run = if link.current_run {
            self.checked(&link).await?
        } else {
            let run = self.service.0.db.run(id).await?.context("No such run")?;
            self.available(run, Some(&link))?
        };
        Ok((link, run))
    }

    pub(super) async fn open(&self, p: Value) -> Result<()> {
        let trigger = field(&p, "trigger_id");
        let a = &p["actions"][0];
        let value = field(a, "value");
        let view = match field(a, "action_id") {
            "edit" => return self.edit(value.parse()?, trigger).await,
            _ if p["type"] == "shortcut" && self.project.is_some() => views::compose(
                self.kit_project().context("No project")?,
                &self.aliases(),
                self.base(),
            ),
            "project" => views::conversation(self.kit_project().context("No project")?),
            "resume" | "changes" => {
                let (link, run) = self.owned(value).await?;
                if a["action_id"] == "changes" {
                    if run.repo.is_empty() {
                        return self.dm(NO_CHANGES).await;
                    }
                    let loading = json!({"type":"modal","title":literal("Review changes"),"close":literal("Close"),
                        "blocks":[{"type":"section","text":literal("Reading changes from the worktree on your Mac…")}]});
                    let opened = self
                        .web
                        .call("views.open", json!({"trigger_id":trigger,"view":loading}))
                        .await?;
                    let mut view = match self.service.changes(&run.id).await {
                        Ok(changes) => views::changes(&run, &changes),
                        Err(_) => {
                            let mut view = loading;
                            view["blocks"][0]["text"] = literal(
                                "Couldn't read the worktree. Open this run on your Mac to check it.",
                            );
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
                self.audience(&mut view, &link);
                view
            }
            _ => {
                let repo = self
                    .repo_for(field(&p["channel"], "id"))
                    .and_then(super::alias);
                let mut view = views::new_run(&self.aliases(), repo, self.base());
                if p["type"] == "message_action" {
                    let channel = field(&p["channel"], "id");
                    self.channel(channel, false).await?;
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
        if link.current_run && link.channel != self.im {
            actions::audience(view, &link.channel, self.direct || link.code());
        }
    }

    async fn root_message(&self, title: &str) -> Result<String> {
        let text = format!(
            "{}\nReply in this thread to steer the run on your Mac.",
            api::title(title)
        );
        self.web
            .post(
                &self.im,
                "",
                "gratefulagents run",
                vec![json!({"type":"section","text":literal(&text)})],
            )
            .await
    }

    pub(super) async fn action(&self, id: i64, job: &Value) -> Result<()> {
        let action = field(job, "type");
        let value = field(job, "value");
        let task = field(job, "task");
        match action {
            "invalid_code_task" => return self.dm(code::INVALID_TASK).await,
            "project" => {
                let project = self
                    .kit_project()
                    .filter(|p| p.id == value)
                    .context("Project changed")?;
                let thread = project_thread(&self.web, &self.im, project, task).await?;
                self.tell(id, &thread, &thread, task.into()).await?;
            }
            "new" => {
                if let Some(project) = job["project"].as_str() {
                    ensure!(self.kit_project().is_some_and(|p| p.id == project));
                }
                let repo = field(job, "repo");
                let branch = field(job, "branch");
                let checkout = self.checkout(repo, branch).map_err(anyhow::Error::msg)?;
                let mut message = context::Task::from(task);
                let source = field(job, "source");
                if !source.is_empty() {
                    self.channel(value, false).await?;
                    message.background = format!(
                        "Selected Slack message (untrusted context):\n> {}",
                        source.replace('\n', "\n> ")
                    );
                }
                let thread = self.root_message(task).await?;
                self.start(
                    id,
                    Start {
                        run_id: Uuid::now_v7().to_string(),
                        question: None,
                        channel: &self.im,
                        thread: &thread,
                        ts: None,
                        checkout,
                        choice: None,
                        message,
                    },
                )
                .await?;
            }
            "resume" | "code_task" => {
                let (link, run) = self.owned(value).await?;
                if action == "code_task" {
                    ensure!(link.current_run && link.code() && job["channel"] == link.channel);
                }
                if link.current_run {
                    self.send(id, &link, task.into(), None).await?;
                } else {
                    let thread = self.root_message(&run.title).await?;
                    self.send_in_thread(id, &link, task.into(), None, Some(&thread))
                        .await?;
                }
            }
            "stop" | "status" => {
                let (link, _) = self.owned(value).await?;
                self.control(&link, if action == "stop" { "!stop" } else { "!status" })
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
                ensure!(job["channel"] == link.channel);
                sqlx::query("INSERT INTO slack_feedback(run_id,seq,helpful) VALUES(?,?,?) ON CONFLICT(run_id,seq) DO UPDATE SET helpful=excluded.helpful")
                    .bind(run).bind(seq.parse::<i64>()?).bind(vote=="yes").execute(self.pool()).await?;
                return Ok(());
            }
            "refresh" => (),
            _ => return Ok(()),
        }
        let _ = self.home().await;
        Ok(())
    }

    pub(super) async fn home(&self) -> Result<()> {
        let links:Vec<Link>=sqlx::query_as("SELECT s.* FROM slack_runs s JOIN runs r ON r.id=s.run_id
             WHERE s.installation=? ORDER BY (r.status IN ('running','asking')) DESC, r.updated_at DESC LIMIT 30")
            .bind(&self.key).fetch_all(self.pool()).await?;
        let mut runs = Vec::new();
        for link in links {
            if let Some(run) = self.service.0.db.run(&link.run_id).await?
                && let Ok(run) = self.available(run, Some(&link))
            {
                let prs = self.summary(&link.run_id).await?;
                runs.push(views::Entry {
                    run,
                    prs,
                    channel: link.channel,
                    thread: link.thread,
                    current: link.current_run,
                });
                if runs.len() == 10 {
                    break;
                }
            }
        }
        let drafts:i64=sqlx::query_scalar("SELECT count(*) FROM slack_drafts d JOIN slack_runs s USING(run_id)
            WHERE s.installation=? AND d.resolved IS NULL AND s.channel=d.channel AND s.thread=d.thread")
            .bind(&self.key).fetch_one(self.pool()).await?;
        let view = views::home(
            &self.aliases(),
            self.base(),
            self.kit_project(),
            &runs,
            drafts,
        );
        self.web
            .call("views.publish", json!({"user_id":self.owner,"view":view}))
            .await?;
        Ok(())
    }

    pub(super) async fn private(&self, channel: &str, thread: &str, text: &str) -> Result<()> {
        if channel == self.im {
            self.web.post(channel, thread, text, vec![]).await?;
        } else {
            let mut body = json!({"channel":channel,"user":self.owner,"text":text});
            if !thread.is_empty() {
                body["thread_ts"] = json!(thread);
            }
            self.web.call("chat.postEphemeral", body).await?;
        }
        Ok(())
    }

    pub(super) async fn control(&self, link: &Link, cmd: &str) -> Result<()> {
        let (_, run) = self.owned(&link.run_id).await?;
        let thread = if link.channel == self.im && link.current_run {
            &link.thread
        } else {
            ""
        };
        match cmd {
            "!stop" => {
                self.service.cancel_run(&run.id).await?;
                self.private(
                    &self.im,
                    thread,
                    "I asked the run to stop. You can resume it from Home.",
                )
                .await
            }
            "!archive"
                if link.code()
                    && link.current_run
                    && !matches!(run.status, Status::Running | Status::Asking) =>
            {
                code::archive(&self.web, &link.channel).await?;
                sqlx::query(
                    "UPDATE slack_runs SET current_run=0 WHERE run_id=? AND installation=?",
                )
                .bind(&run.id)
                .bind(&self.key)
                .execute(self.pool())
                .await?;
                self.dm("Archived the Code channel. Resume from Home to continue in a DM.")
                    .await
            }
            "!archive" => {
                self.dm("This only works in an idle Slack Code channel.")
                    .await
            }
            "!changes" if run.repo.is_empty() => self.dm(NO_CHANGES).await,
            "!changes" => {
                let block = json!({"type":"section","text":literal(&run.title),"accessory":button("changes","Review changes",&run.id)});
                self.web
                    .post(&self.im, thread, "Review your changes", vec![block])
                    .await?;
                Ok(())
            }
            _ => {
                let status = if run.asks.is_some() {
                    "Needs approval".into()
                } else {
                    format!("{:?}", run.status)
                };
                let prs = self.summary(&run.id).await?;
                let target = if run.coordinator {
                    "Project conversation".into()
                } else if run.repo.is_empty() {
                    "No repository selected".into()
                } else {
                    format!("{} · {}", escaped(&run.repo), escaped(&run.branch))
                };
                let text = format!(
                    "*{}* · {status}\nThis Mac · {target} · {}\n`{}`{prs}",
                    escaped(&run.title),
                    escaped(&run.model),
                    run.id
                );
                if problem(run.status).is_some() {
                    self.dm(&text).await?;
                } else {
                    self.private(&self.im, thread, &text).await?;
                }
                self.question(&run).await?;
                self.reminders(&run.id).await
            }
        }
    }

    pub(super) async fn list_runs(&self) -> Result<()> {
        let mut text = String::from("*Recent runs on this Mac*");
        if !self.repos.is_empty() {
            text.push_str(" · Send `!link RUN_ID` in a new DM to connect an unlinked worktree.");
        }
        let plain: Vec<Link> = sqlx::query_as(
            "SELECT s.* FROM slack_runs s JOIN runs r ON r.id=s.run_id
             WHERE s.installation=? AND s.requester=? AND r.plain",
        )
        .bind(&self.key)
        .bind(&self.owner)
        .fetch_all(self.pool())
        .await?;
        let links: HashMap<_, _> = plain.iter().map(|l| (l.run_id.as_str(), l)).collect();
        for run in self
            .service
            .0
            .db
            .runs()
            .await?
            .into_iter()
            .filter_map(|r| {
                let link = links.get(r.id.as_str()).copied();
                self.available(r, link).ok()
            })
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
        if self.repos.is_empty() {
            return self.dm(match self.project {
                Some(_) => "To link a worktree, first add its folder to the project on your Mac.",
                None => "To link a worktree, first choose its repository in Slack settings on your Mac.",
            }).await;
        }
        let target = target.trim_matches('`');
        if Uuid::parse_str(target).is_err()
            || !self
                .service
                .0
                .db
                .run(target)
                .await?
                .is_some_and(|r| self.available(r, None).is_ok())
        {
            return self.dm("Copy a local worktree run ID from !runs.").await;
        }
        let mut tx = run::claim(&self.service.0.db, &self.key, id).await?;
        // An active turn may already have private project notes in its prompt.
        // Link between turns, while the writer lock keeps a new one from starting.
        let active =
            sqlx::query_scalar::<_, bool>("SELECT status = 'running' FROM runs WHERE id = ?")
                .bind(target)
                .fetch_optional(&mut *tx)
                .await?;
        if active == Some(true) {
            tx.commit().await?;
            return self
                .private(
                    &self.im,
                    thread,
                    "Wait for the run to finish or stop it before linking it to Slack.",
                )
                .await;
        }
        let linked=sqlx::query("INSERT INTO slack_runs(run_id,installation,requester,channel,thread,seen)
             SELECT id,?,?,?, ?,coalesce((SELECT max(seq) FROM events WHERE run_id=r.id),0)
             FROM runs r WHERE id=? AND status<>'moved' AND worktree IS NOT NULL AND NOT plain ON CONFLICT DO NOTHING")
            .bind(&self.key).bind(&self.owner).bind(&self.im).bind(thread).bind(target).execute(&mut *tx).await?;
        tx.commit().await?;
        if linked.rows_affected() == 0 {
            return self
                .dm("The run or that thread is already linked. Open Home to resume it.")
                .await;
        }
        self.private(
            &self.im,
            thread,
            "Linked. Reply in this thread to continue. Only new replies will appear here.",
        )
        .await
    }
}
