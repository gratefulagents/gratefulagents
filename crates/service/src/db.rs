//! The database. SQLite here; the SQL keeps to what Postgres also accepts.
//!
//! Every change starts by updating the run's own row. That makes changes to
//! one run happen one at a time, in both databases.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use runner_core::event::{self, Answer, Answerer, Event, Image, Outcome, is_report};
use runner_core::picture::{Message, Picture};
use runner_core::subagents;
use serde::{Deserialize, Serialize};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqliteRow};
use sqlx::{Row, Sqlite, SqliteConnection, Transaction};
use uuid::Uuid;

use crate::Worktree;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub title: String,
    /// The folder the agent works in.
    pub workspace: String,
    /// The separate copy of the user's folder that is in, if it is in one.
    pub worktree: Option<Worktree>,
    /// Whether the user chose no folder. The one the agent works in was then
    /// made for this run.
    #[serde(default)]
    pub plain: bool,
    #[serde(default)]
    pub coordinator: bool,
    /// The project it was started for, where its folder doesn't say: one
    /// without a folder, or a project's conversation.
    #[serde(default)]
    pub project: Option<String>,
    /// Whether its last task came from the project's conversation, which hears
    /// how it ends.
    #[serde(default)]
    pub delegated: bool,
    pub model: String,
    /// How hard its model thinks, or None for as it does by default.
    pub effort: Option<String>,
    pub status: Status,
    /// The call its agent asks the user about, until they answer. Its
    /// subagents may be at work meanwhile.
    pub asks: Option<String>,
    /// The commands its agent left running, each in a line. They end with the
    /// app, so they are not saved.
    pub commands: Vec<String>,
    /// What the user calls its subagents, by the calls that started them.
    pub subagent_names: BTreeMap<String, String>,
    /// Whether it ended by itself and the user has not looked at it since.
    #[serde(default)]
    pub unread: bool,
    /// Milliseconds since 1970.
    pub updated_at: i64,
}

impl Run {
    /// The folder the user chose, whether or not the agent works in a copy.
    /// None if they chose none.
    pub fn folder(&self) -> Option<&Path> {
        let copied = self.worktree.as_ref().map(|worktree| &worktree.folder);
        (!self.plain).then(|| Path::new(copied.unwrap_or(&self.workspace)))
    }

    /// The folder that was made for this run and goes with it, if one was.
    pub(crate) fn made(&self) -> Option<&Path> {
        let copy = self.worktree.as_ref().map(|worktree| &worktree.root);
        let own = copy.or(self.plain.then_some(&self.workspace));
        own.map(Path::new)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    Running,
    /// Idle until the user answers the question it [`Run::asks`].
    Asking,
    Done,
    Stopped,
    Limit,
    Failed,
    /// The app closed or crashed while it was running.
    Interrupted,
    /// It moved to the cloud, and goes on there.
    Moved,
}

impl Status {
    const ALL: [Self; 8] = [
        Self::Running,
        Self::Asking,
        Self::Done,
        Self::Stopped,
        Self::Limit,
        Self::Failed,
        Self::Interrupted,
        Self::Moved,
    ];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Asking => "asking",
            Self::Done => "done",
            Self::Stopped => "stopped",
            Self::Limit => "limit",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::Moved => "moved",
        }
    }
}

impl From<&Outcome> for Status {
    fn from(outcome: &Outcome) -> Self {
        match outcome {
            Outcome::Done => Self::Done,
            Outcome::Stopped => Self::Stopped,
            Outcome::Limit => Self::Limit,
            Outcome::Failed { .. } => Self::Failed,
        }
    }
}

impl From<Status> for api::Status {
    fn from(status: Status) -> Self {
        match status {
            Status::Running => Self::Running,
            Status::Asking => Self::Asking,
            Status::Done => Self::Done,
            Status::Stopped => Self::Stopped,
            Status::Limit => Self::Limit,
            Status::Failed => Self::Failed,
            Status::Interrupted => Self::Interrupted,
            Status::Moved => Self::Moved,
        }
    }
}

pub struct Db(SqlitePool);

pub(crate) struct NewRun<'a> {
    pub id: String,
    pub workspace: &'a str,
    pub worktree: Option<&'a Worktree>,
    pub plain: bool,
    pub model: &'a str,
    pub effort: Option<&'a str>,
    pub prompt: &'a Message,
    pub background: String,
    /// As in [`Run::project`].
    pub project: Option<&'a str>,
}

impl Db {
    pub(crate) fn pool(&self) -> &SqlitePool {
        &self.0
    }

    pub async fn open(path: &Path) -> Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePool::connect_with(options)
            .await
            .with_context(|| format!("could not open {}", path.display()))?;
        sqlx::migrate!().run(&pool).await?;
        Ok(Self(pool))
    }

    pub async fn interrupt_running(&self) -> Result<()> {
        sqlx::query(
            "UPDATE runs SET status = 'interrupted', unread = TRUE, report_due = delegated
             WHERE status = 'running'",
        )
        .execute(&self.0)
        .await?;
        Ok(())
    }

    /// The runs that ended without their project's conversation being told.
    pub(crate) async fn reports_due(&self) -> Result<Vec<String>> {
        let due = sqlx::query_scalar("SELECT id FROM runs WHERE report_due ORDER BY updated_at");
        Ok(due.fetch_all(&self.0).await?)
    }

    /// Whether `run` ended and its project's conversation is still to be told,
    /// which from now on it is not.
    pub(crate) async fn owed_report(tx: &mut Transaction<'_, Sqlite>, run: &str) -> Result<bool> {
        let owed = sqlx::query(
            "UPDATE runs SET report_due = FALSE
             WHERE id = $1 AND report_due AND status NOT IN ('running', 'asking')",
        )
        .bind(run)
        .execute(&mut **tx)
        .await?;
        Ok(owed.rows_affected() == 1)
    }

    /// Note that the user looked at `run`. Whether that is new.
    pub(crate) async fn saw(&self, run: &str) -> Result<bool> {
        let saw = sqlx::query("UPDATE runs SET unread = FALSE WHERE id = $1 AND unread")
            .bind(run)
            .execute(&self.0)
            .await?;
        Ok(saw.rows_affected() == 1)
    }

    /// `run` again, marked running if it was interrupted meanwhile: an app
    /// marked it running for an agent to start, and the background process
    /// that starts it may have just begun, ending all that ran before it.
    pub async fn resume(&self, run: &str) -> Result<Option<Run>> {
        sqlx::query(
            "UPDATE runs SET status = 'running'
             WHERE id = $1 AND status IN ('running', 'interrupted') RETURNING *",
        )
        .bind(run)
        .fetch_optional(&self.0)
        .await?
        .as_ref()
        .map(read_run)
        .transpose()
    }

    /// `run`, marked running, if its last turn is done and nothing happened
    /// since: the caller must start an agent.
    pub async fn wake(&self, run: &str) -> Result<Option<Run>> {
        sqlx::query(
            "UPDATE runs SET status = 'running', updated_at = $2
             WHERE id = $1 AND status = 'done' RETURNING *",
        )
        .bind(run)
        .bind(now())
        .fetch_optional(&self.0)
        .await?
        .as_ref()
        .map(read_run)
        .transpose()
    }

    /// A new run, already running, with `prompt` waiting for its agent.
    pub async fn create_run(
        &self,
        workspace: &str,
        model: &str,
        effort: Option<&str>,
        prompt: &Message,
        worktree: Option<&Worktree>,
    ) -> Result<Run> {
        let new = NewRun {
            id: Uuid::now_v7().to_string(),
            workspace,
            worktree,
            plain: false,
            model,
            effort,
            prompt,
            background: String::new(),
            project: None,
        };
        self.create(new).await
    }

    /// As [`Db::create_run`], unless there is a run with that id.
    pub(crate) async fn create(&self, new: NewRun<'_>) -> Result<Run> {
        let mut tx = self.0.begin().await?;
        let run = Self::create_in(&mut tx, new).await?;
        tx.commit().await?;
        Ok(run)
    }

    pub(crate) async fn create_in(
        tx: &mut Transaction<'_, Sqlite>,
        new: NewRun<'_>,
    ) -> Result<Run> {
        let input = new.prompt.with_background(new.background.clone());
        Self::create_with_input(tx, new, input).await
    }

    pub(crate) async fn create_with_input(
        tx: &mut Transaction<'_, Sqlite>,
        new: NewRun<'_>,
        input: Event,
    ) -> Result<Run> {
        anyhow::ensure!(runner_core::model::valid_id(new.model), "choose a model");
        let run = Run {
            id: new.id,
            title: title(&new.prompt.title()),
            workspace: new.workspace.to_owned(),
            worktree: new.worktree.cloned(),
            plain: new.plain,
            coordinator: false,
            project: new.project.map(Into::into),
            delegated: is_delegated(&input),
            model: new.model.to_owned(),
            effort: new.effort.map(Into::into),
            status: Status::Running,
            asks: None,
            commands: Vec::new(),
            subagent_names: BTreeMap::new(),
            unread: false,
            updated_at: now(),
        };
        sqlx::query(
            "INSERT INTO runs
                (id, title, workspace, model, status, created_at, updated_at, worktree, effort,
                 plain, project)
             VALUES ($1, $2, $3, $4, $5, $6, $6, $7, $8, $9, $10)",
        )
        .bind(&run.id)
        .bind(&run.title)
        .bind(&run.workspace)
        .bind(&run.model)
        .bind(run.status.as_str())
        .bind(run.updated_at)
        .bind(new.worktree.map(serde_json::to_string).transpose()?)
        .bind(&run.effort)
        .bind(run.plain)
        .bind(&run.project)
        .execute(&mut **tx)
        .await?;
        insert_images(tx, &run.id, &new.prompt.images).await?;
        insert_input(tx, &run.id, &input).await?;
        Ok(run)
    }

    /// Save the message before attaching the window. Reading any later user
    /// message ends the share, including one queued just before launch.
    pub(crate) async fn window_turn(&self, existing: Option<&str>, new: NewRun<'_>) -> Result<Run> {
        let mut tx = self.0.begin_with("BEGIN IMMEDIATE").await?;
        let run = if let Some(id) = existing {
            let row = sqlx::query(
                "SELECT * FROM runs WHERE id = ? AND model = ? AND asks IS NULL
                 AND status NOT IN ('running', 'asking', 'moved') AND automation_id IS NULL
                 AND NOT EXISTS (SELECT 1 FROM slack_runs WHERE run_id = runs.id)
                 AND NOT EXISTS (SELECT 1 FROM inputs WHERE run_id = runs.id)",
            )
            .bind(id)
            .bind(new.model)
            .fetch_optional(&mut *tx)
            .await?
            .context("This run or its model changed, or it can't use Computer Use.")?;
            let run = read_run(&row)?;
            Self::add_input_in(&mut tx, &run.id, &new.prompt.event(), &new.prompt.images)
                .await?
                .context("Wait for the run to finish first.")?
        } else {
            Self::create_in(&mut tx, new).await?
        };
        move_inputs(&mut tx, &run.id, |_| true).await?;
        tx.commit().await?;
        Ok(run)
    }

    /// A run that arrived from the cloud, with all it saved there, done.
    pub async fn create_arrived(
        &self,
        workspace: &str,
        arriving: &crate::Arriving,
        worktree: Option<&Worktree>,
    ) -> Result<Run> {
        let run = Run {
            id: Uuid::now_v7().to_string(),
            title: title(&arriving.title),
            workspace: workspace.to_owned(),
            worktree: worktree.cloned(),
            plain: false,
            coordinator: false,
            project: None,
            delegated: false,
            model: arriving.model.clone(),
            effort: arriving.effort.clone(),
            status: Status::Done,
            asks: None,
            commands: Vec::new(),
            subagent_names: arriving.subagent_names.clone(),
            unread: false,
            updated_at: now(),
        };
        let mut tx = self.0.begin().await?;
        sqlx::query(
            "INSERT INTO runs
                (id, title, workspace, model, status, created_at, updated_at, worktree, effort,
                 subagent_names)
             VALUES ($1, $2, $3, $4, $5, $6, $6, $7, $8, $9)",
        )
        .bind(&run.id)
        .bind(&run.title)
        .bind(&run.workspace)
        .bind(&run.model)
        .bind(run.status.as_str())
        .bind(run.updated_at)
        .bind(worktree.map(serde_json::to_string).transpose()?)
        .bind(&run.effort)
        .bind(serde_json::to_string(&run.subagent_names)?)
        .execute(&mut *tx)
        .await?;
        insert_images(&mut tx, &run.id, &arriving.images).await?;
        // When they were first saved is not known here.
        insert_events(&mut tx, &run.id, &arriving.events, None).await?;
        tx.commit().await?;
        Ok(run)
    }

    pub(crate) async fn imported(&self, session: &str) -> Result<Option<Run>> {
        sqlx::query("SELECT * FROM runs WHERE claude_session = $1")
            .bind(session)
            .fetch_optional(&self.0)
            .await?
            .as_ref()
            .map(read_run)
            .transpose()
    }

    pub(crate) async fn import_claude(
        &self,
        session: &crate::ClaudeSession,
        workspace: &str,
        plain: bool,
        model: &str,
        effort: Option<&str>,
        events: &[(Event, Option<i64>)],
    ) -> Result<Run> {
        let mut tx = self.0.begin().await?;
        let row = sqlx::query(
            "INSERT INTO runs
             (id, title, workspace, model, status, created_at, updated_at, effort, plain, claude_session)
             VALUES ($1, $2, $3, $4, 'done', COALESCE($5, $6), $6, $7, $8, $9)
             ON CONFLICT(claude_session) DO NOTHING RETURNING *",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(&session.title)
        .bind(workspace)
        .bind(model)
        .bind(events.first().and_then(|(_, at)| *at))
        .bind(now())
        .bind(effort)
        .bind(plain)
        .bind(&session.id)
        .fetch_optional(&mut *tx)
        .await?
        .context("This conversation was just imported. Open it in the run list.")?;
        let run = read_run(&row)?;
        for (index, (event, at)) in events.iter().enumerate() {
            insert_event(&mut tx, &run.id, index as i64 + 1, event, *at).await?;
        }
        tx.commit().await?;
        Ok(run)
    }

    /// Call the subagent that the call `call_id` started `name`, or what its
    /// agent called it if that is empty.
    pub async fn name_subagent(&self, run: &str, call_id: &str, name: &str) -> Result<()> {
        let mut tx = self.0.begin().await?;
        let found = sqlx::query("SELECT * FROM runs WHERE id = $1")
            .bind(run)
            .fetch_optional(&mut *tx)
            .await?;
        let mut names = read_run(&found.context("the run is gone")?)?.subagent_names;
        subagents::name(&mut names, call_id, name);
        sqlx::query("UPDATE runs SET subagent_names = $2 WHERE id = $1")
            .bind(run)
            .bind(serde_json::to_string(&names)?)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Give the run another title, model or level of thinking, which does
    /// not count as activity.
    pub async fn change_run(
        &self,
        run: &str,
        title: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE runs SET title = COALESCE($2, title), model = COALESCE($3, model),
                effort = COALESCE($4, effort)
             WHERE id = $1 RETURNING id",
        )
        .bind(run)
        .bind(title)
        .bind(model)
        .bind(effort)
        .fetch_optional(&self.0)
        .await?
        .with_context(|| format!("there is no run {run}"))?;
        Ok(())
    }

    /// Change what is known of the copy the run works in.
    pub async fn set_worktree(&self, run: &str, worktree: &Worktree) -> Result<()> {
        sqlx::query("UPDATE runs SET worktree = $2 WHERE id = $1")
            .bind(run)
            .bind(serde_json::to_string(worktree)?)
            .execute(&self.0)
            .await?;
        Ok(())
    }

    /// Delete the run with its events, inputs and images. Whether there was
    /// one.
    pub async fn delete_run(&self, run: &str) -> Result<bool> {
        let mut tx = self.0.begin().await?;
        for of_run in [
            "DELETE FROM inputs WHERE run_id = $1",
            "DELETE FROM events WHERE run_id = $1",
            "DELETE FROM images WHERE run_id = $1",
            "DELETE FROM snapshots WHERE run_id = $1",
        ] {
            sqlx::query(of_run).bind(run).execute(&mut *tx).await?;
        }
        let deleted = sqlx::query("DELETE FROM runs WHERE id = $1")
            .bind(run)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(deleted.rows_affected() > 0)
    }

    pub async fn run(&self, run: &str) -> Result<Option<Run>> {
        let mut connection = self.0.acquire().await?;
        Self::run_in(&mut connection, run).await
    }

    pub(crate) async fn run_in(
        connection: &mut SqliteConnection,
        run: &str,
    ) -> Result<Option<Run>> {
        let row = sqlx::query("SELECT * FROM runs WHERE id = $1")
            .bind(run)
            .fetch_optional(connection)
            .await?;
        row.as_ref().map(read_run).transpose()
    }

    pub async fn runs(&self) -> Result<Vec<Run>> {
        let mut connection = self.0.acquire().await?;
        Self::runs_in(&mut connection).await
    }

    /// Leave `report`, how a run it gave work ended, for a project's
    /// conversation, in place of one on that run it has not read yet. If it is
    /// to `wake` and rests, marks it running and returns it: the caller must
    /// start an agent.
    pub(crate) async fn report_in(
        tx: &mut Transaction<'_, Sqlite>,
        conversation: &str,
        report: &Event,
        wake: bool,
    ) -> Result<Option<Run>> {
        if let Event::Reported { run: Some(of), .. } = report {
            sqlx::query(
                "DELETE FROM inputs WHERE run_id = $1 AND json_extract(body, '$.run.run') = $2",
            )
            .bind(conversation)
            .bind(&of.run)
            .execute(&mut **tx)
            .await?;
        }
        insert_input(tx, conversation, report).await?;
        if !wake {
            return Ok(None);
        }
        sqlx::query(
            "UPDATE runs SET status = 'running', updated_at = $2
             WHERE id = $1 AND status = 'done' RETURNING *",
        )
        .bind(conversation)
        .bind(now())
        .fetch_optional(&mut **tx)
        .await?
        .as_ref()
        .map(read_run)
        .transpose()
    }

    pub(crate) async fn runs_in(connection: &mut SqliteConnection) -> Result<Vec<Run>> {
        sqlx::query("SELECT * FROM runs ORDER BY updated_at DESC, id DESC")
            .fetch_all(connection)
            .await?
            .iter()
            .map(read_run)
            .collect()
    }

    /// All runs but those that came in through a Slack other than that of
    /// `project`: people outside it may read what they say.
    pub(crate) async fn for_look_back_in(
        connection: &mut SqliteConnection,
        project: Option<&str>,
    ) -> Result<Vec<Run>> {
        sqlx::query(
            "SELECT r.* FROM runs r LEFT JOIN slack_runs s ON s.run_id = r.id
             LEFT JOIN slack_connections c ON c.installation = s.installation
             WHERE s.run_id IS NULL OR c.project = ?
             ORDER BY r.updated_at DESC, r.id DESC",
        )
        .bind(project)
        .fetch_all(connection)
        .await?
        .iter()
        .map(read_run)
        .collect()
    }

    /// The events after `after`, each with its number.
    pub async fn events(&self, run: &str, after: i64) -> Result<Vec<(i64, Event)>> {
        let events = self.timed_events(run, after).await?;
        Ok(events
            .into_iter()
            .map(|(seq, event, _)| (seq, event))
            .collect())
    }

    /// As [`Db::events`], each with when it was saved if that is known.
    pub async fn timed_events(
        &self,
        run: &str,
        after: i64,
    ) -> Result<Vec<(i64, Event, Option<i64>)>> {
        let mut connection = self.0.acquire().await?;
        Self::timed_events_in(&mut connection, run, after).await
    }

    pub(crate) async fn timed_events_in(
        connection: &mut SqliteConnection,
        run: &str,
        after: i64,
    ) -> Result<Vec<(i64, Event, Option<i64>)>> {
        sqlx::query(
            "SELECT seq, body, saved_at FROM events WHERE run_id = $1 AND seq > $2 ORDER BY seq",
        )
        .bind(run)
        .bind(after)
        .fetch_all(connection)
        .await?
        .iter()
        .map(|row| {
            let seq = row.try_get("seq")?;
            let event = serde_json::from_str(row.try_get("body")?)
                .with_context(|| format!("could not read event {seq} of run {run}"))?;
            Ok((seq, event, row.try_get("saved_at")?))
        })
        .collect()
    }

    /// The number of the run's last event up to number `until` that is not a
    /// subagent's, or 0.
    pub async fn last_own(&self, run: &str, until: i64) -> Result<i64> {
        let events = self.events(run, 0).await?;
        let events: Vec<Event> = events
            .into_iter()
            .take_while(|(seq, _)| *seq <= until)
            .map(|(_, event)| event)
            .collect();
        Ok(event::last_own(&events, events.len() as i64).unwrap_or(0))
    }

    /// The run's last event, if it has any.
    pub async fn last_event(&self, run: &str) -> Result<Option<Event>> {
        let mut connection = self.0.acquire().await?;
        Self::last_event_in(&mut connection, run).await
    }

    pub(crate) async fn last_event_in(
        connection: &mut SqliteConnection,
        run: &str,
    ) -> Result<Option<Event>> {
        let body: Option<String> = sqlx::query_scalar(
            "SELECT body FROM events WHERE run_id = $1 ORDER BY seq DESC LIMIT 1",
        )
        .bind(run)
        .fetch_optional(connection)
        .await?;
        body.map(|body| serde_json::from_str(&body).map_err(Into::into))
            .transpose()
    }

    pub async fn inputs(&self, run: &str) -> Result<Vec<Event>> {
        let mut connection = self.0.acquire().await?;
        Self::inputs_in(&mut connection, run).await
    }

    pub(crate) async fn inputs_in(
        connection: &mut SqliteConnection,
        run: &str,
    ) -> Result<Vec<Event>> {
        let inputs = read_inputs(connection, run).await?;
        Ok(inputs.into_iter().map(|(_, event)| event).collect())
    }

    /// The image `id` of the run's, if it has it.
    pub async fn image(&self, run: &str, id: &str) -> Result<Option<Picture>> {
        let mut connection = self.0.acquire().await?;
        read_image(&mut connection, run, id).await
    }

    /// The `images` of `run`, to go with a message to another one.
    pub(crate) async fn pictures_in(
        connection: &mut SqliteConnection,
        run: &str,
        images: &[Image],
    ) -> Result<Vec<Picture>> {
        let mut pictures = Vec::new();
        for image in images {
            let picture = read_image(connection, run, &image.id).await?;
            pictures.push(picture.context("An image can’t be read any more. Leave out images.")?);
        }
        Ok(pictures)
    }

    /// Give the user back their message to the agent that reads `text`, the
    /// one at `at` of those that wait: see [`event::unread`]. None if the agent
    /// has it, or is about to, as that message alone set it to work.
    pub async fn unsend(&self, run: &str, at: usize, text: &str) -> Result<Option<Message>> {
        let mut tx = self.0.begin().await?;
        touch(&mut tx, run).await?;
        let mut inputs = read_inputs(&mut tx, run).await?;
        let Some(found) = event::unread(inputs.iter().map(|(_, input)| input), at, text) else {
            return Ok(None);
        };
        let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = $1")
            .bind(run)
            .fetch_one(&mut *tx)
            .await?;
        let running = status == Status::Running.as_str();
        if running && inputs.len() == 1 && !goes_on(&mut tx, run).await? {
            return Ok(None);
        }
        let (id, input) = inputs.remove(found);
        let Event::User { text, images, .. } = input else {
            return Ok(None);
        };
        sqlx::query("DELETE FROM inputs WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        // Who wrote last now is whom it works for.
        let mut waiting = inputs.iter().rev().map(|(_, input)| input);
        let last = match waiting.find(|input| is_message(input)) {
            Some(message) => is_delegated(message),
            None => {
                let body: Option<String> = sqlx::query_scalar(
                    "SELECT body FROM events WHERE run_id = $1
                     AND json_extract(body, '$.type') = 'user' ORDER BY seq DESC LIMIT 1",
                )
                .bind(run)
                .fetch_optional(&mut *tx)
                .await?;
                let read = body.map(|body| serde_json::from_str(&body)).transpose()?;
                read.is_some_and(|message| is_delegated(&message))
            }
        };
        set_delegated(&mut tx, run, last).await?;
        let mut pictures = Vec::new();
        for image in &images {
            pictures.extend(read_image(&mut tx, run, &image.id).await?);
        }
        for image in &images {
            sqlx::query(
                "DELETE FROM images WHERE run_id = $1 AND id = $2
                 AND NOT EXISTS
                     (SELECT 1 FROM events WHERE run_id = $1 AND body LIKE '%' || $2 || '%')
                 AND NOT EXISTS
                     (SELECT 1 FROM inputs WHERE run_id = $1 AND body LIKE '%' || $2 || '%')",
            )
            .bind(run)
            .bind(&image.id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(Some(Message {
            text,
            images: pictures,
        }))
    }

    /// Leave what the user wrote for the agent, with its `images`. If no agent
    /// is working on the run, marks it running and returns it: the caller must
    /// start one.
    pub async fn add_input(
        &self,
        run: &str,
        message: &Event,
        images: &[Picture],
    ) -> Result<Option<Run>> {
        let mut tx = self.0.begin().await?;
        let started = Self::add_input_in(&mut tx, run, message, images).await?;
        tx.commit().await?;
        Ok(started)
    }

    pub(crate) async fn add_input_in(
        tx: &mut Transaction<'_, Sqlite>,
        run: &str,
        message: &Event,
        images: &[Picture],
    ) -> Result<Option<Run>> {
        let started = start_idle(tx, run).await?;
        if started.is_none() {
            touch(tx, run).await?;
        }
        insert_images(tx, run, images).await?;
        insert_input(tx, run, message).await?;
        Ok(started)
    }

    /// Answer what `run` asks about `call_id`, unless it no longer does. As
    /// with [`Db::add_input`], the caller must start an agent for the run if
    /// it is returned.
    pub async fn answer(&self, run: &str, call_id: &str, answer: Answer) -> Result<Option<Run>> {
        let mut tx = self.0.begin_with("BEGIN IMMEDIATE").await?;
        // Only the picker and the Mac's exact, single-use approval can grant
        // window access. A generic answer carries only a reusable call ID.
        if answer != Answer::No {
            let tool: Option<String> = sqlx::query_scalar(
                "SELECT json_extract(e.body, '$.tool') FROM events e JOIN runs r ON r.id = e.run_id
                 WHERE r.id = ? AND r.asks = ? AND json_extract(e.body, '$.type') = 'asked'
                 ORDER BY e.seq DESC LIMIT 1",
            )
            .bind(run)
            .bind(call_id)
            .fetch_optional(&mut *tx)
            .await?;
            anyhow::ensure!(
                !tool.as_deref().is_some_and(runner_core::computer::is_tool),
                "Review this Computer Use request in the Mac app."
            );
        }
        let started = Self::answer_in(&mut tx, run, call_id, answer).await?;
        tx.commit().await?;
        Ok(started)
    }

    pub(crate) async fn answer_in(
        tx: &mut Transaction<'_, Sqlite>,
        run: &str,
        call_id: &str,
        answer: Answer,
    ) -> Result<Option<Run>> {
        let open =
            sqlx::query("UPDATE runs SET updated_at = $3 WHERE id = $1 AND asks = $2 RETURNING id")
                .bind(run)
                .bind(call_id)
                .bind(now())
                .fetch_optional(&mut **tx)
                .await?;
        if open.is_none() {
            return Ok(None);
        }
        let started = start_idle(tx, run).await?;
        let answered = Event::Answered {
            call_id: call_id.to_owned(),
            answer,
            by: Answerer::User,
            reason: None,
        };
        insert_input(tx, run, &answered).await?;
        Ok(started)
    }

    /// If `run` is idle until the user answers, marks it running and returns
    /// it: the caller must start an agent.
    pub async fn stop_asking(&self, run: &str) -> Result<Option<Run>> {
        sqlx::query(
            "UPDATE runs SET status = 'running', updated_at = $2
             WHERE id = $1 AND status = 'asking' RETURNING *",
        )
        .bind(run)
        .bind(now())
        .fetch_optional(&self.0)
        .await?
        .as_ref()
        .map(read_run)
        .transpose()
    }

    /// See [`runner_core::Store::wait`]. Also returns the number of the last
    /// event.
    pub async fn wait(&self, run: &str, question: Option<Event>) -> Result<(i64, Vec<Event>)> {
        let mut tx = self.0.begin().await?;
        touch(&mut tx, run).await?;
        insert_events(&mut tx, run, question.as_slice(), Some(now())).await?;
        // How another run ended is no answer, and has to wait for that: the
        // question stays the last of its events until then.
        let (last, more) = move_inputs(&mut tx, run, |event| !is_report(event)).await?;
        if more.is_empty() {
            set_status(&mut tx, run, Status::Asking).await?;
        }
        tx.commit().await?;
        Ok((last, more))
    }

    /// Save what waits for the agent, or only what its subagents are to read.
    /// Returns that, and the number of the last event.
    pub async fn take_inputs(
        &self,
        run: &str,
        only_for_subagents: bool,
    ) -> Result<(i64, Vec<Event>)> {
        let mut tx = self.0.begin().await?;
        touch(&mut tx, run).await?;
        let (last, events) = move_inputs(&mut tx, run, |event| {
            !only_for_subagents || event::to_subagent(event).is_some()
        })
        .await?;
        // Nothing to save is the usual case, and should not count as activity.
        if !events.is_empty() {
            tx.commit().await?;
        }
        Ok((last, events))
    }

    /// Returns the number of the last event.
    pub async fn append(&self, run: &str, events: &[Event], images: &[Picture]) -> Result<i64> {
        let mut tx = self.0.begin().await?;
        let last = Self::append_in(&mut tx, run, events).await?;
        insert_images(&mut tx, run, images).await?;
        tx.commit().await?;
        Ok(last)
    }

    pub(crate) async fn append_in(
        tx: &mut Transaction<'_, Sqlite>,
        run: &str,
        events: &[Event],
    ) -> Result<i64> {
        touch(tx, run).await?;
        insert_events(tx, run, events, Some(now())).await
    }

    /// See [`runner_core::Store::finish`]. Also returns the number of the last
    /// event.
    pub async fn finish(&self, run: &str, outcome: Outcome) -> Result<(i64, Vec<Event>)> {
        let mut tx = self.0.begin().await?;
        touch(&mut tx, run).await?;
        let (last, more) = move_inputs(&mut tx, run, |_| true).await?;
        if outcome == Outcome::Done && !more.is_empty() {
            tx.commit().await?;
            return Ok((last, more));
        }
        set_status(&mut tx, run, Status::from(&outcome)).await?;
        // Who stopped it was there.
        sqlx::query("UPDATE runs SET unread = $2, report_due = delegated WHERE id = $1")
            .bind(run)
            .bind(outcome != Outcome::Stopped)
            .execute(&mut *tx)
            .await?;
        let last = insert_events(&mut tx, run, &[Event::Finished { outcome }], Some(now())).await?;
        tx.commit().await?;
        Ok((last, Vec::new()))
    }
}

async fn touch(tx: &mut Transaction<'_, Sqlite>, run: &str) -> Result<()> {
    sqlx::query("UPDATE runs SET updated_at = $2 WHERE id = $1 RETURNING id")
        .bind(run)
        .bind(now())
        .fetch_optional(&mut **tx)
        .await?
        .with_context(|| format!("there is no run {run}"))?;
    Ok(())
}

async fn set_status(tx: &mut Transaction<'_, Sqlite>, run: &str, status: Status) -> Result<()> {
    sqlx::query("UPDATE runs SET status = $2 WHERE id = $1")
        .bind(run)
        .bind(status.as_str())
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Marks `run` running and returns it, unless an agent works on it already.
async fn start_idle(tx: &mut Transaction<'_, Sqlite>, run: &str) -> Result<Option<Run>> {
    sqlx::query(
        "UPDATE runs SET status = 'running', updated_at = $2
         WHERE id = $1 AND status <> 'running' RETURNING *",
    )
    .bind(run)
    .bind(now())
    .fetch_optional(&mut **tx)
    .await?
    .as_ref()
    .map(read_run)
    .transpose()
}

/// Keep `images`, those the run already has only once.
async fn insert_images(
    tx: &mut Transaction<'_, Sqlite>,
    run: &str,
    images: &[Picture],
) -> Result<()> {
    for picture in images {
        sqlx::query(
            "INSERT INTO images (run_id, id, bytes) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
        )
        .bind(run)
        .bind(&picture.image.id)
        .bind(picture.bytes())
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

async fn read_image(
    connection: &mut SqliteConnection,
    run: &str,
    id: &str,
) -> Result<Option<Picture>> {
    let bytes: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT bytes FROM images WHERE run_id = $1 AND id = $2")
            .bind(run)
            .bind(id)
            .fetch_optional(connection)
            .await?;
    // A damaged one is as good as none: the run can go on without it.
    Ok(bytes.and_then(|bytes| Picture::kept(bytes).ok()))
}

/// What the run asks the user about from now on.
async fn set_asks(
    tx: &mut Transaction<'_, Sqlite>,
    run: &str,
    call_id: Option<&str>,
) -> Result<()> {
    sqlx::query("UPDATE runs SET asks = $2 WHERE id = $1 AND asks IS NOT $2")
        .bind(run)
        .bind(call_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

fn is_delegated(event: &Event) -> bool {
    matches!(
        event,
        Event::User {
            delegated: true,
            ..
        }
    )
}

fn is_message(event: &Event) -> bool {
    matches!(event, Event::User { .. })
}

/// Whether the last task of `run` came from its project's conversation.
async fn set_delegated(tx: &mut Transaction<'_, Sqlite>, run: &str, delegated: bool) -> Result<()> {
    sqlx::query("UPDATE runs SET delegated = $2 WHERE id = $1 AND delegated IS NOT $2")
        .bind(run)
        .bind(delegated)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn insert_input(tx: &mut Transaction<'_, Sqlite>, run: &str, input: &Event) -> Result<()> {
    // An answer, or a message in place of one.
    if event::to_subagent(input).is_none() && !is_report(input) {
        set_asks(tx, run, None).await?;
    }
    if is_message(input) {
        set_delegated(tx, run, is_delegated(input)).await?;
    }
    sqlx::query("INSERT INTO inputs (id, run_id, body) VALUES ($1, $2, $3)")
        .bind(Uuid::now_v7().to_string())
        .bind(run)
        .bind(serde_json::to_string(input)?)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// What waits for the agent, each with its id.
async fn read_inputs(connection: &mut SqliteConnection, run: &str) -> Result<Vec<(String, Event)>> {
    let inputs: Vec<(String, String)> =
        sqlx::query_as("SELECT id, body FROM inputs WHERE run_id = $1 ORDER BY id")
            .bind(run)
            .fetch_all(connection)
            .await?;
    inputs
        .into_iter()
        .map(|(id, body)| {
            let event = serde_json::from_str(&body)
                .with_context(|| format!("could not read what is waiting for run {run}"))?;
            Ok((id, event))
        })
        .collect()
}

/// Whether the agent of `run` has more to do than what waits for it: see
/// [`event::goes_on`].
async fn goes_on(connection: &mut SqliteConnection, run: &str) -> Result<bool> {
    let mut before = i64::MAX;
    loop {
        let own: Option<(i64, String)> = sqlx::query_as(
            "SELECT seq, body FROM events WHERE run_id = $1 AND seq < $2
             AND body NOT LIKE '{\"type\":\"subagent\",%' ORDER BY seq DESC LIMIT 1",
        )
        .bind(run)
        .bind(before)
        .fetch_optional(&mut *connection)
        .await?;
        let Some((seq, body)) = own else {
            return Ok(false);
        };
        if let Some(goes_on) = event::goes_on(&serde_json::from_str(&body)?) {
            return Ok(goes_on);
        }
        before = seq;
    }
}

/// Save those that are `wanted` of what waits for the agent. Returns them, and
/// the number of the last event.
async fn move_inputs(
    tx: &mut Transaction<'_, Sqlite>,
    run: &str,
    wanted: impl Fn(&Event) -> bool,
) -> Result<(i64, Vec<Event>)> {
    let mut events = Vec::new();
    for (id, event) in read_inputs(tx, run).await? {
        if !wanted(&event) {
            continue;
        }
        sqlx::query("DELETE FROM inputs WHERE id = $1")
            .bind(id)
            .execute(&mut **tx)
            .await?;
        events.push(event);
    }
    let last = insert_events(tx, run, &events, Some(now())).await?;
    Ok((last, events))
}

/// Returns the number of the last event, whether or not there were any to add.
async fn insert_events(
    tx: &mut Transaction<'_, Sqlite>,
    run: &str,
    events: &[Event],
    at: Option<i64>,
) -> Result<i64> {
    let mut last: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM events WHERE run_id = $1")
            .bind(run)
            .fetch_one(&mut **tx)
            .await?;
    for event in events {
        last += 1;
        insert_event(tx, run, last, event, at).await?;
    }
    if event::last_own(events, last).is_some() {
        set_asks(tx, run, event::asks(events)).await?;
    }
    Ok(last)
}

async fn insert_event(
    tx: &mut Transaction<'_, Sqlite>,
    run: &str,
    seq: i64,
    event: &Event,
    at: Option<i64>,
) -> Result<()> {
    sqlx::query("INSERT INTO events (run_id, seq, body, saved_at) VALUES ($1, $2, $3, $4)")
        .bind(run)
        .bind(seq)
        .bind(serde_json::to_string(event)?)
        .bind(at)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

fn read_run(row: &SqliteRow) -> Result<Run> {
    let status: &str = row.try_get("status")?;
    let worktree: Option<&str> = row.try_get("worktree")?;
    let coordinates: Option<String> = row.try_get("coordinates")?;
    Ok(Run {
        id: row.try_get("id")?,
        title: row.try_get("title")?,
        workspace: row.try_get("workspace")?,
        worktree: worktree
            .map(serde_json::from_str)
            .transpose()
            .context("could not read where a run works")?,
        plain: row.try_get("plain")?,
        coordinator: coordinates.is_some(),
        project: coordinates.or(row.try_get("project")?),
        delegated: row.try_get("delegated")?,
        model: row.try_get("model")?,
        effort: row.try_get("effort")?,
        status: Status::ALL
            .into_iter()
            .find(|known| known.as_str() == status)
            .with_context(|| format!("unknown run status {status:?}"))?,
        asks: row.try_get("asks")?,
        commands: Vec::new(),
        subagent_names: serde_json::from_str(row.try_get("subagent_names")?)
            .context("could not read what its subagents are called")?,
        unread: row.try_get("unread")?,
        updated_at: row.try_get("updated_at")?,
    })
}

/// What the files of a run's folder were at one of its moments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    /// The run's last event then.
    pub seq: i64,
    /// Whether the run had just gone idle, rather than its agent set to work.
    pub ended: bool,
    pub tree: String,
    /// The commit checked out then, if there was one.
    pub head: Option<String>,
    /// When, in milliseconds since 1970, if that is known.
    pub taken: Option<i64>,
}

impl Db {
    pub async fn add_snapshot(&self, run: &str, snapshot: &Snapshot) -> Result<()> {
        sqlx::query(
            "INSERT INTO snapshots (run_id, n, seq, ended, tree, head, taken)
             SELECT $1, COALESCE(MAX(n), 0) + 1, $2, $3, $4, $5, $6 FROM snapshots
             WHERE run_id = $1",
        )
        .bind(run)
        .bind(snapshot.seq)
        .bind(snapshot.ended)
        .bind(&snapshot.tree)
        .bind(&snapshot.head)
        .bind(snapshot.taken.unwrap_or_else(now))
        .execute(&self.0)
        .await?;
        Ok(())
    }

    /// Save `events`, which tell what the user did to the run between turns,
    /// with the run now `status`. Nothing is done, and false returned, if the
    /// run is running.
    pub async fn mark(&self, run: &str, events: &[Event], status: Status) -> Result<bool> {
        let mut tx = self.0.begin().await?;
        let idle = sqlx::query(
            "UPDATE runs SET status = $2, updated_at = $3
             WHERE id = $1 AND status <> 'running' RETURNING id",
        )
        .bind(run)
        .bind(status.as_str())
        .bind(now())
        .fetch_optional(&mut *tx)
        .await?;
        if idle.is_none() {
            return Ok(false);
        }
        insert_events(&mut tx, run, events, Some(now())).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// In the order they were taken.
    pub async fn snapshots(&self, run: &str) -> Result<Vec<Snapshot>> {
        sqlx::query(
            "SELECT seq, ended, tree, head, taken FROM snapshots WHERE run_id = $1 ORDER BY n",
        )
        .bind(run)
        .fetch_all(&self.0)
        .await?
        .iter()
        .map(|row| {
            Ok(Snapshot {
                seq: row.try_get("seq")?,
                ended: row.try_get("ended")?,
                tree: row.try_get("tree")?,
                head: row.try_get("head")?,
                taken: row.try_get("taken")?,
            })
        })
        .collect()
    }
}

/// A run's title: the first line of its prompt, or of the name the user gave
/// it, shortened.
pub fn title(prompt: &str) -> String {
    const MAX: usize = 80;
    let line = prompt.lines().next().unwrap_or_default().trim();
    if line.chars().count() <= MAX {
        return line.to_owned();
    }
    let short: String = line.chars().take(MAX - 1).collect();
    format!("{}…", short.trim_end())
}

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PNGs of one pixel, a red and a clear one.
    const RED: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    const CLEAR: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

    fn picture(base64: &str) -> Picture {
        serde_json::from_value(base64.into()).unwrap()
    }

    #[tokio::test]
    async fn what_ended_by_itself_is_unread_until_the_user_looks() {
        let home = tempfile::tempdir().unwrap();
        let db = Db::open(&home.path().join("data.db")).await.unwrap();
        let prompt = "go".into();
        let run = db.create_run("/", "gpt-test", None, &prompt, None).await;
        let run = run.unwrap().id;
        let unread = async || db.run(&run).await.unwrap().unwrap().unread;
        assert!(!unread().await, "it is at work");
        let failed = Outcome::Failed {
            error: "no route".into(),
        };
        for (outcome, new) in [
            (Outcome::Done, true),
            (failed, true),
            (Outcome::Limit, true),
            (Outcome::Stopped, false),
        ] {
            db.take_inputs(&run, false).await.unwrap();
            db.finish(&run, outcome).await.unwrap();
            assert_eq!(unread().await, new);
            assert_eq!(db.saw(&run).await.unwrap(), new);
            assert!(!unread().await && !db.saw(&run).await.unwrap());
            db.add_input(&run, &Event::user("again"), &[])
                .await
                .unwrap();
        }
        db.interrupt_running().await.unwrap();
        assert!(unread().await);
        assert!(!db.saw("none").await.unwrap());
    }

    #[tokio::test]
    async fn a_message_comes_back_until_the_agent_has_it() {
        let home = tempfile::tempdir().unwrap();
        let db = Db::open(&home.path().join("data.db")).await.unwrap();
        let prompt = "go".into();
        let run = db.create_run("/", "gpt-test", None, &prompt, None).await;
        let run = run.unwrap().id;
        let unsend = async |at, text: &str| db.unsend(&run, at, text).await.unwrap();
        let send = async |message: &Message| {
            let sent = db.add_input(&run, &message.event(), &message.images).await;
            sent.unwrap()
        };
        let kept = async |picture: &Picture| db.image(&run, &picture.image.id).await.unwrap();

        // It alone set the agent to work, which is about to read it.
        assert_eq!(unsend(0, "go").await, None);
        db.take_inputs(&run, false).await.unwrap();
        assert_eq!(unsend(0, "go").await, None, "it was read");

        let (red, clear) = (picture(RED), picture(CLEAR));
        let shown = Message {
            text: "look".into(),
            images: vec![red.clone(), clear.clone(), red.clone()],
        };
        let same = Message {
            text: String::new(),
            images: vec![red.clone()],
        };
        for message in [&shown, &"more".into(), &same] {
            assert!(send(message).await.is_none());
        }
        assert_eq!(unsend(0, "more").await, Some("more".into()));
        assert_eq!(unsend(0, "more").await, None, "once");
        assert_eq!(unsend(0, "look [3 images]").await, Some(shown));
        // An image goes once nothing names it.
        assert_eq!(kept(&clear).await, None);
        assert_eq!(kept(&red).await, Some(red.clone()));
        let (last, taken) = db.take_inputs(&run, false).await.unwrap();
        assert_eq!((last, taken), (2, vec![same.event()]));
        assert!(send(&same).await.is_none());
        assert_eq!(unsend(0, "[1 image]").await, Some(same));
        assert_eq!(kept(&red).await, Some(red));

        // The turn ends without what was taken back, and what wakes the agent
        // stays, unless there is more for it.
        db.finish(&run, Outcome::Done).await.unwrap();
        assert!(send(&"again".into()).await.is_some());
        assert_eq!(unsend(0, "again").await, None);
        assert!(send(&"and this".into()).await.is_none());
        assert_eq!(unsend(0, "again").await, Some("again".into()));
        assert_eq!(unsend(0, "and this").await, None);
        // Once the agent is gone, nobody is about to read it.
        db.interrupt_running().await.unwrap();
        assert_eq!(unsend(0, "and this").await, Some("and this".into()));
        assert!(db.inputs(&run).await.unwrap().is_empty());
        assert!(db.unsend("none", 0, "go").await.is_err());
    }

    #[tokio::test]
    async fn a_run_works_for_who_wrote_last_of_what_was_not_taken_back() {
        let home = tempfile::tempdir().unwrap();
        let db = Db::open(&home.path().join("data.db")).await.unwrap();
        let prompt = "go".into();
        let run = db.create_run("/", "gpt-test", None, &prompt, None).await;
        let run = run.unwrap().id;
        db.take_inputs(&run, false).await.unwrap();
        let delegated = async || db.run(&run).await.unwrap().unwrap().delegated;
        let task = Message::from("fix it").delegated();
        for (message, conversation) in [
            (&task, true),
            (&Event::user("wait"), false),
            (&Event::user("stop there"), false),
        ] {
            db.add_input(&run, message, &[]).await.unwrap();
            assert_eq!(delegated().await, conversation);
        }
        for (at, text, conversation) in [
            (2, "stop there", false),
            (1, "wait", true),
            (0, "fix it", false),
        ] {
            db.unsend(&run, at, text).await.unwrap().unwrap();
            assert_eq!(delegated().await, conversation, "without {text}");
        }
        // Also once the agent has read it.
        db.add_input(&run, &task, &[]).await.unwrap();
        db.take_inputs(&run, false).await.unwrap();
        db.add_input(&run, &Event::user("wait"), &[]).await.unwrap();
        db.add_input(&run, &Event::user("go on"), &[])
            .await
            .unwrap();
        db.unsend(&run, 1, "go on").await.unwrap().unwrap();
        assert!(!delegated().await);
        db.unsend(&run, 0, "wait").await.unwrap().unwrap();
        assert!(delegated().await);
    }
}
