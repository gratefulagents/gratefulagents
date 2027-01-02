//! Open Slack views and process actions through the server inbox.

use std::collections::HashSet;

use anyhow::{Context, Result, ensure};
use api::work::{Work, Worked};
use api::{Run, Server, Status};
use runner_core::changes::Changes;
use serde_json::{Value, json};
use slack_kit::actions::{self, Interaction};
use slack_kit::output::{problem, project_thread};
use uuid::Uuid;

use super::input::{Link, Start};
use super::{Slack, code, context, field, pulls, valid_branch, views};
use crate::runs;

pub(super) use slack_kit::{button, escaped, literal, on_repository};

impl Slack<'_> {
    // Put a button or form in the same FIFO as text sent to its thread.
    async fn lane(&self, action: &str, value: &str) -> Result<String> {
        if action == "project" {
            return Ok(self.lead_lane());
        }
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
            if self.lead().await? == Some(id) {
                return Ok(self.lead_lane());
            }
            self.link(id).await?.map(|l| (l.channel, l.thread))
        } else {
            None
        };
        Ok(thread.map_or_else(|| value.to_owned(), |(c, t)| format!("{c}:{t}")))
    }

    pub(super) async fn interactive(&self, p: &Value, ack: &mut Value) -> Result<bool> {
        let project = self.kit_project().map(|p| p.id);
        match actions::interactive(&self.config, &self.repos, project, &self.im, p, ack) {
            Interaction::Ignore => Ok(false),
            Interaction::Open => Ok(true),
            Interaction::Job { key, body } => {
                let lane = if body["type"] == "dismiss_run" {
                    format!("{}:{}", self.im, field(&body, "message_ts"))
                } else {
                    self.lane(field(&body, "type"), field(&body, "value"))
                        .await?
                };
                self.enqueue(&key, &lane, &body).await?;
                Ok(false)
            }
        }
    }

    pub(super) async fn open(&self, p: Value) -> Result<()> {
        let trigger = field(&p, "trigger_id");
        let a = &p["actions"][0];
        let value = field(a, "value");
        let view = match field(a, "action_id") {
            "edit" => return self.edit(value.parse()?, trigger).await,
            _ if p["type"] == "shortcut" && self.project.is_some() => views::compose(
                self.kit_project().context("No project")?,
                &self.repos,
                &self.branch,
            ),
            "project" => views::conversation(self.kit_project().context("No project")?),
            "resume" | "changes" => {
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
                self.audience(&mut view, &link);
                view
            }
            _ => {
                let repo = self.repo_for(field(&p["channel"], "id"));
                let mut view = views::new_run(&self.repos, repo, &self.branch);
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
        if link.channel != self.im && link.current_run {
            actions::audience(view, &link.channel, self.direct || link.code());
        }
    }

    pub(super) async fn changes(&self, run: &Run) -> Result<Changes> {
        ensure!(
            on_repository(run) && self.permitted(run) && run.status != Status::Moved,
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
            "invalid_code_task" => return self.dm(code::INVALID_TASK).await,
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
                let mut branch = field(job, "branch").to_owned();
                if branch.is_empty() && !self.repos.is_empty() {
                    branch = self.branch_of(repo);
                }
                let available = if self.repos.is_empty() {
                    repo.is_empty() && branch.is_empty()
                } else {
                    self.repos.iter().any(|r| r == repo) && valid_branch(&branch)
                };
                ensure!(available, "Checkout unavailable");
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
                        question: None,
                        channel: &self.im,
                        thread: &thread,
                        requester: &self.owner,
                        ts: None,
                        repo,
                        branch: &branch,
                        choice: None,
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
                    // A private continuation doesn't make a teammate's task the owner's.
                    sqlx::query("UPDATE slack_runs SET current_run=TRUE, channel=$2, thread=$3, last_message=NULL, progress_ts=NULL, shown='' WHERE run_id=$1")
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
                "gratefulagents run",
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
        let branch = self.repos.first().map(|repo| self.branch_of(repo));
        let view = views::home(
            &self.repos,
            &branch.unwrap_or_default(),
            self.kit_project(),
            &runs,
            drafts,
        );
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
            "!archive" => self.dm("This only works in an idle Slack Code channel.").await,
            "!changes" if owner && !on_repository(&run) => {
                self.dm("This run started without a repository. Ask me to show the changes in the folder you cloned.").await
            }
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
            "!changes" => self.dm("Only the owner can open the diff.").await,
            _ => {
                let status = if run.asks.is_some() {
                    "Needs approval".into()
                } else {
                    format!("{:?}", run.status)
                };
                if !owner {
                    if let Some(note) = problem(run.status) {
                        return self.dm(&format!("{} · {note}", escaped(&run.title))).await;
                    }
                    return say(&status).await;
                }
                let prs = pulls::summary(self, link.run_id).await?;
                let target = if run.coordinator {
                    "Project conversation".to_owned()
                } else if run.repo.is_empty() {
                    "No repository attached".to_owned()
                } else {
                    let repo = run.repo.trim_start_matches("https://github.com/");
                    format!("{} · {}", escaped(repo), escaped(&run.branch))
                };
                let text = format!(
                    "*{}* · {status}\n{target} · {}\n`{}`{prs}",
                    escaped(&run.title),
                    escaped(&run.model),
                    run.id
                );
                if link.channel == self.im && problem(run.status).is_none() {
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
        let mut text = String::from("*Recent cloud runs*");
        if !self.repos.is_empty() {
            text.push_str(
                " · Send `!link RUN_ID` in a new DM to connect an unlinked repository run.",
            );
        }
        // No checkout means there is no repository allowlist to match against.
        let linked: HashSet<String> = sqlx::query_scalar(
            "SELECT s.run_id::text FROM slack_runs s JOIN runs r ON r.id=s.run_id
             WHERE s.team=$1 AND s.bot=$2 AND s.owner=$3 AND (r.repo='' OR r.coordinates IS NOT NULL)",
        )
        .bind(&self.team)
        .bind(&self.bot_id)
        .bind(&self.owner)
        .fetch_all(&self.server.0.pool)
        .await?
        .into_iter()
        .collect();
        for run in self
            .server
            .runs()
            .await?
            .iter()
            .filter(|r| on_repository(r) || linked.contains(&r.id))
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
        if self.repos.is_empty() {
            return self
                .dm(match self.project {
                    Some(_) => "To link a cloud run, first add its repository to the project.",
                    None => "To link a cloud run, first choose its repository in Slack settings.",
                })
                .await;
        }
        let Ok(run) = Uuid::parse_str(target.trim_matches('`')) else {
            return self.dm("Copy a run ID from !runs.").await;
        };
        let mut tx = self.claim(id).await?;
        let state = runs::lock(&mut tx, run).await?;
        ensure!(
            on_repository(&state.run)
                && self.permitted(&state.run)
                && state.run.status != Status::Moved,
            "Checkout unavailable"
        );
        // A turn in progress may have private notes in its prompt.
        if state.run.status == Status::Running {
            runs::commit(tx).await?;
            return self
                .dm("Wait for the run to finish or stop it before linking it to Slack.")
                .await;
        }
        let seq = runs::last_seq(&mut tx, run).await?;
        let added=sqlx::query("INSERT INTO slack_runs(run_id,team,bot,owner,requester,channel,thread,seen,project) VALUES($1,$2,$3,$4,$4,$5,$6,$7,$8) ON CONFLICT DO NOTHING")
            .bind(run).bind(&self.team).bind(&self.bot_id).bind(&self.owner).bind(&self.im).bind(thread).bind(seq).bind(self.project_id()).execute(&mut *tx).await?;
        runs::commit(tx).await?;
        if added.rows_affected() == 0 {
            return self
                .dm("The run or that thread is already linked. Open Home to resume it.")
                .await;
        }
        self.private(
            &self.im,
            thread,
            &self.owner,
            "Linked. Reply here to continue this run. Only new replies will appear here.",
        )
        .await
    }
}
