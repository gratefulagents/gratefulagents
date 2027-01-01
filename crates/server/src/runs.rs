//! Runs, their events and what waits for their agents, by the rules in the
//! `api` crate's comment. Every change locks the run's row first.

use api::{
    AnswerTo, Change, ChangeRun, Code, Error, LeftRunning, LiveItem, LiveText, Loaded, Message,
    MessageSubagent, MoveIn, MovedOut, NewRun, Pack, Result, Run, Runner, Save, Saved, Status,
    SubagentName, Unsend, title,
};
use runner_core::Provider;
use runner_core::commands::{stopped_by_user, stopped_one};
use runner_core::event::{
    Answerer, Event, Live, Outcome, Place, asks, goes_on, is_report, last_own, to_subagent, unread,
};
use runner_core::mcp::Allowed;
use runner_core::picture::Picture;
use runner_core::project::Project;
use runner_core::subagents;
use serde::Serialize;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgExecutor, PgPool, Postgres, Row, Transaction};
use std::collections::BTreeMap;
use std::time::Duration;
use tracing::error;
use uuid::Uuid;

use crate::{PgServer, db, plain, projects, run_id};

pub(crate) type Tx = Transaction<'static, Postgres>;

/// The most live text a reply keeps, in bytes. Every watcher reads it again
/// as it grows.
const LIVE_MAX: i32 = 1 << 20;

/// How old a runner may be and still wait for another turn. Its pod may only
/// run for so long, so this leaves every turn at least as much again.
const REUSED_FOR: Duration = Duration::from_secs(api::pod::LIFE.as_secs() / 2);

/// A run as the server holds it.
#[derive(PartialEq, Eq)]
pub(crate) struct State {
    pub(crate) id: Uuid,
    pub(crate) run: Run,
    pub(crate) worker: bool,
    pub(crate) turn_model: Option<String>,
    pub(crate) turn_effort: Option<String>,
    /// The latest runner's.
    pub(crate) attempt: i64,
    /// Whether the user asked the latest runner to stop.
    pub(crate) stop: bool,
    /// The subagents the user stopped alone, and how often those changed or
    /// the user wrote.
    pub(crate) stopped_subagents: Vec<String>,
    pub(crate) changes: i64,
    /// What that was when they last wanted it read now.
    pub(crate) read_now: i64,
    /// Whether the latest runner was started with no turn.
    pub(crate) woken: bool,
}

impl State {
    /// The run with the settings this turn started with, which a worker
    /// inherits, not the ones the user may already have chosen for the next.
    pub(crate) fn this_turn(&self) -> Run {
        let mut run = self.run.clone();
        if let Some(model) = &self.turn_model {
            run.model.clone_from(model);
            run.effort.clone_from(&self.turn_effort);
        }
        run
    }

    /// Whether `runner` may act for the run.
    pub(crate) fn leads(&self, runner: &Runner) -> Result<()> {
        if runner.attempt != self.attempt || self.run.status != Status::Running {
            return Err(Error::replaced());
        }
        Ok(())
    }
}

const STATUSES: [(Status, &str); 8] = [
    (Status::Running, "running"),
    (Status::Asking, "asking"),
    (Status::Done, "done"),
    (Status::Stopped, "stopped"),
    (Status::Limit, "limit"),
    (Status::Failed, "failed"),
    (Status::Interrupted, "interrupted"),
    (Status::Moved, "moved"),
];

pub(crate) fn status_name(status: Status) -> &'static str {
    let found = STATUSES.iter().find(|(known, _)| *known == status);
    found.expect("every status has a name").1
}

fn read_state(row: &PgRow) -> Result<State> {
    let id: Uuid = row.try_get("id").map_err(db)?;
    let get = |column: &str| row.try_get::<String, _>(column).map_err(db);
    let status = get("status")?;
    let status = STATUSES
        .iter()
        .find(|(_, name)| *name == status)
        .map(|(status, _)| *status)
        .ok_or_else(|| corrupt(format!("run {id} has the unknown status {status:?}")))?;
    let coordinates: Option<Uuid> = row.try_get("coordinates").map_err(db)?;
    let project: Option<Uuid> = row.try_get("project").map_err(db)?;
    let stop: Option<i64> = row.try_get("stop_asked_at").map_err(db)?;
    let waits_until: Option<i64> = row.try_get("waits_until").map_err(db)?;
    let commands = match waits_until {
        Some(0) => Vec::new(),
        _ => serde_json::from_str(&get("commands")?)
            .map_err(|error| corrupt(format!("the commands of run {id}: {error}")))?,
    };
    Ok(State {
        id,
        worker: row
            .try_get::<Option<Uuid>, _>("worker_for")
            .map_err(db)?
            .is_some(),
        run: Run {
            id: id.to_string(),
            title: get("title")?,
            coordinator: coordinates.is_some(),
            project: coordinates.or(project).map(|id| id.to_string()),
            delegated: row.try_get("delegated").map_err(db)?,
            repo: get("repo")?,
            branch: get("branch")?,
            model: get("model")?,
            effort: row.try_get("effort").map_err(db)?,
            status,
            asks: row.try_get("asks").map_err(db)?,
            problem: row.try_get("problem").map_err(db)?,
            commands,
            subagent_names: names(id, &get("subagent_names")?)?,
            updated_at: row.try_get("updated_at").map_err(db)?,
        },
        turn_model: row.try_get("turn_model").map_err(db)?,
        turn_effort: row.try_get("turn_effort").map_err(db)?,
        attempt: row.try_get("attempt").map_err(db)?,
        stop: stop.is_some(),
        stopped_subagents: row.try_get("stopped_subagents").map_err(db)?,
        changes: row.try_get("changes").map_err(db)?,
        read_now: row.try_get("read_now").map_err(db)?,
        woken: row.try_get("woken").map_err(db)?,
    })
}

fn names(id: Uuid, names: &str) -> Result<BTreeMap<String, String>> {
    serde_json::from_str(names)
        .map_err(|error| corrupt(format!("the subagents' names of run {id}: {error}")))
}

/// Something in the database that this server could not have written.
fn corrupt(what: String) -> Error {
    error!("{what}");
    Error::new(Code::Internal, "The server failed; its log says why.")
}

pub(crate) async fn begin(pool: &PgPool) -> Result<Tx> {
    pool.begin().await.map_err(db)
}

/// Commit `tx`. If the database stops answering meanwhile, the change may or
/// may not be saved; this says it was not, so only use it for changes that
/// are safe to make again.
pub(crate) async fn commit(tx: Tx) -> Result<()> {
    tx.commit().await.map_err(db)
}

pub(crate) async fn read(executor: impl PgExecutor<'_>, id: Uuid) -> Result<State> {
    let row = sqlx::query("SELECT * FROM runs WHERE id = $1")
        .bind(id)
        .fetch_optional(executor)
        .await
        .map_err(db)?;
    read_state(&row.ok_or_else(|| Error::not_found(&id.to_string()))?)
}

/// The run, locked until `tx` ends: the first step of every change.
pub(crate) async fn lock(tx: &mut Tx, id: Uuid) -> Result<State> {
    let row = sqlx::query("SELECT * FROM runs WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db)?;
    read_state(&row.ok_or_else(|| Error::not_found(&id.to_string()))?)
}

/// The conversation of `project` if it has one, locked as by [`lock`].
pub(crate) async fn lock_lead(tx: &mut Tx, project: Uuid) -> Result<Option<State>> {
    let row = sqlx::query("SELECT * FROM runs WHERE coordinates = $1 FOR UPDATE")
        .bind(project)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db)?;
    row.as_ref().map(read_state).transpose()
}

pub(crate) async fn list(executor: impl PgExecutor<'_>) -> Result<Vec<Run>> {
    sqlx::query("SELECT * FROM runs ORDER BY updated_at DESC, id DESC")
        .fetch_all(executor)
        .await
        .map_err(db)?
        .iter()
        .map(|row| Ok(read_state(row)?.run))
        .collect()
}

/// The project of `id` and the runs it may look back in if that allows it.
pub(crate) async fn for_look_back(pool: &PgPool, id: Uuid) -> Result<(Project, Vec<Run>)> {
    // A repository could be detached and used elsewhere between the two
    // reads. Never pair yesterday's membership with another project's runs.
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ")
        .await
        .map_err(db)?;
    let own = read(&mut *tx, id).await?.run;
    let found = projects::of(&mut tx, &own).await?;
    let project = match found {
        Some(project) => projects::by_id(&mut tx, project).await?,
        None => Project::default(),
    };
    let runs = sqlx::query(
        "SELECT * FROM runs WHERE NOT EXISTS (SELECT FROM slack_runs s \
         WHERE s.run_id IN ($1, runs.id) AND (s.project = $2) IS NOT TRUE) \
         ORDER BY updated_at DESC, id DESC",
    )
    .bind(id)
    .bind(found)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    commit(tx).await?;
    let runs: Result<Vec<Run>> = runs.iter().map(|row| Ok(read_state(row)?.run)).collect();
    Ok((project, runs?))
}

/// Tell every copy that `run` changed: `run`, `live` or `launch`. Postgres
/// sends it once `tx` commits.
pub(crate) async fn notify(connection: &mut PgConnection, kind: &str, run: Uuid) -> Result<()> {
    sqlx::query("SELECT pg_notify('grateful', $1)")
        .bind(format!("{kind} {run}"))
        .execute(connection)
        .await
        .map_err(db)?;
    Ok(())
}

pub(crate) async fn create(server: &PgServer, new: NewRun) -> Result<Run> {
    let mut tx = begin(&server.0.pool).await?;
    let (run, _) = create_in(&mut tx, new, String::new()).await?;
    commit(tx).await?;
    Ok(run)
}

/// A coordinator's task is not the user's permission to carry it out.
pub(crate) enum Origin {
    User { background: String },
    Coordinator,
}

impl Origin {
    fn event(self, message: &Message) -> Event {
        match self {
            Self::User { background } => message.with_background(background),
            Self::Coordinator => message.delegated(),
        }
    }
}

/// The run and whether this transaction made it. An automation must not
/// claim a run that already had the requested id, even in a race.
pub(crate) async fn create_in(tx: &mut Tx, new: NewRun, background: String) -> Result<(Run, bool)> {
    create_from(tx, new, None, Origin::User { background }).await
}

/// As [`create_in`], called `name` if it is given one.
pub(crate) async fn create_from(
    tx: &mut Tx,
    new: NewRun,
    name: Option<&str>,
    origin: Origin,
) -> Result<(Run, bool)> {
    let id = run_id(&new.id)?;
    let project = new.project.as_deref().map(projects::project_id);
    let project = project.transpose()?;
    let prompt = new.message();
    let made = sqlx::query(
        "INSERT INTO runs (id, title, repo, branch, model, status, attempt, created_at, \
         updated_at, launched_at, disk, effort, project, delegated) \
         VALUES ($1, $2, $3, $4, $5, 'running', 1, now_ms(), now_ms(), now_ms(), TRUE, $6, $7, $8) \
         ON CONFLICT (id) DO NOTHING RETURNING *",
    )
    .bind(id)
    .bind(plain(&title(name.unwrap_or(&prompt.title()))))
    .bind(&new.repo)
    .bind(&new.branch)
    .bind(&new.model)
    .bind(new.effort.as_deref().map(plain))
    .bind(project)
    .bind(matches!(origin, Origin::Coordinator))
    .fetch_optional(&mut **tx)
    .await
    .map_err(|error| match error.as_database_error() {
        Some(failure) if failure.is_foreign_key_violation() => api::project::gone(),
        _ => db(error),
    })?;
    let Some(made) = made else {
        let run = read(&mut **tx, id).await?.run;
        if api::repository(&run.repo) != api::repository(&new.repo)
            || run.project != project.map(|id| id.to_string())
        {
            return Err(api::project::id_taken());
        }
        return Ok((run, false));
    };
    // Do this after inserting: the insert may have waited for a deletion.
    let retired: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT FROM retired_runs WHERE id = $1)")
            .bind(id)
            .fetch_one(&mut **tx)
            .await
            .map_err(db)?;
    if retired {
        return Err(api::project::id_taken());
    }
    let state = read_state(&made)?;
    insert_images(tx, id, &prompt.images).await?;
    insert_input(tx, id, &origin.event(&prompt)).await?;
    queue(tx, id, state.attempt, "start").await?;
    reset_reply(tx, id).await?;
    notify(tx, "run", id).await?;
    notify(tx, "launch", id).await?;
    Ok((state.run, true))
}

pub(crate) async fn change(server: &PgServer, id: Uuid, change: ChangeRun) -> Result<Run> {
    let mut tx = begin(&server.0.pool).await?;
    let mut names = lock(&mut tx, id).await?.run.subagent_names;
    if let Some(SubagentName { call_id, name }) = change.subagent {
        subagents::name(&mut names, &plain(&call_id), &plain(&name));
    }
    let changed = sqlx::query(
        "UPDATE runs SET title = COALESCE($2, title), model = COALESCE($3, model), \
         effort = COALESCE($4, effort), subagent_names = $5 WHERE id = $1 RETURNING *",
    )
    .bind(id)
    .bind(change.title.as_deref().map(plain))
    .bind(change.model.as_deref().map(plain))
    .bind(change.effort.as_deref().map(plain))
    .bind(json(&names))
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    notify(&mut tx, "run", id).await?;
    commit(tx).await?;
    Ok(read_state(&changed)?.run)
}

/// Delete the run with its events, inputs and images. Stopping its runner and then
/// deleting its disk are saved in the same step, and outlast it.
pub(crate) async fn delete(server: &PgServer, id: Uuid) -> Result<()> {
    let mut tx = begin(&server.0.pool).await?;
    match lock(&mut tx, id).await {
        Err(error) if error.code == Code::NotFound => return Ok(()),
        state => delete_in(&mut tx, &state?).await?,
    }
    commit(tx).await
}

/// As [`delete`], for a run that is locked.
pub(crate) async fn delete_in(tx: &mut Tx, state: &State) -> Result<()> {
    let id = state.id;
    // Nothing that was still due matters now. A start underway comes before
    // the stop.
    for gone in [
        "INSERT INTO retired_runs (id) VALUES ($1)",
        "DELETE FROM launches WHERE run_id = $1",
        "DELETE FROM replies WHERE run_id = $1",
        "DELETE FROM runs WHERE id = $1",
    ] {
        let gone = sqlx::query(gone).bind(id).execute(&mut **tx);
        gone.await.map_err(db)?;
    }
    queue(tx, id, state.attempt, "stop").await?;
    queue(tx, id, state.attempt, "forget").await?;
    notify(tx, "run", id).await?;
    notify(tx, "launch", id).await
}

pub(crate) async fn send_message(server: &PgServer, id: Uuid, message: Message) -> Result<()> {
    let mut tx = begin(&server.0.pool).await?;
    send_in(&mut tx, id, message, String::new()).await?;
    commit_once(tx).await
}

pub(crate) async fn send_in(
    tx: &mut Tx,
    id: Uuid,
    message: Message,
    background: String,
) -> Result<()> {
    let state = lock(tx, id).await?;
    send_locked(tx, &state, message, Origin::User { background }).await
}

pub(crate) async fn send_locked(
    tx: &mut Tx,
    state: &State,
    message: Message,
    origin: Origin,
) -> Result<()> {
    let id = state.id;
    let events = last_event(tx, id).await?;
    if api::moved_away(events.as_slice(), Place::Cloud) {
        return Err(api::gone_from(Place::Cloud));
    }
    insert_images(tx, id, &message.images).await?;
    sqlx::query("UPDATE runs SET changes = changes + 1 WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    leave(tx, state, &origin.event(&message)).await
}

pub(crate) async fn unsend(
    server: &PgServer,
    id: Uuid,
    Unsend { at, text }: Unsend,
) -> Result<Option<Message>> {
    let mut tx = begin(&server.0.pool).await?;
    let state = lock(&mut tx, id).await?;
    let mut waiting = numbered_inputs(&mut tx, id).await?;
    let Some(found) = unread(waiting.iter().map(|(_, input)| input), at, &text) else {
        return Ok(None);
    };
    let running = state.run.status == Status::Running;
    if running && waiting.len() == 1 && !has_more(&mut tx, id).await? {
        return Ok(None);
    }
    let (order, input) = waiting.remove(found);
    let Event::User { text, images, .. } = input else {
        return Ok(None);
    };
    sqlx::query("DELETE FROM inputs WHERE id = $1")
        .bind(order)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    let delegated = |message: &Event| match message {
        Event::User { delegated, .. } => Some(*delegated),
        _ => None,
    };
    let last = match waiting.iter().rev().find_map(|(_, input)| delegated(input)) {
        Some(last) => Some(last),
        None => {
            let body: Option<String> = sqlx::query_scalar(
                "SELECT body FROM events WHERE run_id = $1 \
                 AND starts_with(body, '{\"type\":\"user\",') ORDER BY seq DESC LIMIT 1",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
            let read = body.map(|body| event(id, &body)).transpose()?;
            read.as_ref().and_then(delegated)
        }
    };
    works_for(&mut tx, id, last.unwrap_or_default()).await?;
    let mut pictures = Vec::new();
    for picture in &images {
        pictures.extend(image(&mut *tx, id, &picture.id).await?);
    }
    for picture in &images {
        sqlx::query(
            "DELETE FROM images WHERE run_id = $1 AND id = $2 \
             AND NOT EXISTS (SELECT 1 FROM events WHERE run_id = $1 AND strpos(body, $2) > 0) \
             AND NOT EXISTS (SELECT 1 FROM inputs WHERE run_id = $1 AND strpos(body, $2) > 0)",
        )
        .bind(id)
        .bind(&picture.id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    }
    // The runner may have told the reviewer and the subagents of it.
    sqlx::query("UPDATE runs SET changes = changes + 1, updated_at = now_ms() WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    notify(&mut tx, "run", id).await?;
    commit_once(tx).await?;
    Ok(Some(Message {
        text,
        images: pictures,
    }))
}

/// Have the run's runner cut short what its agent does, to read what the user
/// wrote.
pub(crate) async fn read_now(server: &PgServer, id: Uuid) -> Result<()> {
    let mut tx = begin(&server.0.pool).await?;
    let state = lock(&mut tx, id).await?;
    let waiting = inputs(&mut tx, id).await?;
    let unread = waiting.iter().any(|input| to_subagent(input).is_none());
    if state.run.status != Status::Running || !unread {
        return Ok(());
    }
    sqlx::query("UPDATE runs SET changes = changes + 1, read_now = changes + 1 WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    notify(&mut tx, "run", id).await?;
    commit(tx).await
}

/// As [`send_message`], for one of the run's subagents, which is then no
/// longer stopped.
pub(crate) async fn message_subagent(
    server: &PgServer,
    id: Uuid,
    message: MessageSubagent,
) -> Result<()> {
    let mut tx = begin(&server.0.pool).await?;
    let state = lock(&mut tx, id).await?;
    let events = events_after(&mut tx, id, 0).await?;
    let events: Vec<Event> = events.into_iter().map(|(_, event)| event).collect();
    if api::moved_away(&events, Place::Cloud) {
        return Err(api::gone_from(Place::Cloud));
    }
    let left = api::message_to(&events, &message)?;
    woken(&mut tx, id, &message.call_id).await?;
    leave(&mut tx, &state, &left).await?;
    commit_once(tx).await
}

/// Somebody wrote to the subagent `call_id`, so it is no longer stopped.
async fn woken(tx: &mut Tx, id: Uuid, call_id: &str) -> Result<()> {
    sqlx::query(
        "UPDATE runs SET stopped_subagents = array_remove(stopped_subagents, $2), \
         changes = changes + 1 WHERE id = $1",
    )
    .bind(id)
    .bind(plain(call_id))
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

/// Who wrote to the run last is whom it works for: its project's conversation
/// if that was `delegated`, or the user.
async fn works_for(tx: &mut Tx, id: Uuid, delegated: bool) -> Result<()> {
    sqlx::query("UPDATE runs SET delegated = $2 WHERE id = $1")
        .bind(id)
        .bind(delegated)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

/// Leave `message` for the agent, setting the run going again if it is idle.
async fn leave(tx: &mut Tx, state: &State, message: &Event) -> Result<()> {
    let id = state.id;
    insert_input(tx, id, message).await?;
    if let Event::User { delegated, .. } = message {
        works_for(tx, id, *delegated).await?;
    }
    touch(tx, id).await?;
    if state.run.status != Status::Running {
        resume(tx, state, false).await?;
    }
    notify(tx, "run", id).await
}

/// Leave `report`, how `run` ended, for the conversation that gave it work,
/// in place of one on that run it has not read yet. It goes on with that if it
/// is to `wake` and rests.
pub(crate) async fn report(
    tx: &mut Tx,
    lead: &State,
    run: &str,
    report: &Event,
    wake: bool,
) -> Result<()> {
    let id = lead.id;
    let waiting = numbered_inputs(tx, id).await?.into_iter();
    let before = waiting.filter(|(_, input)| api::project::reports_on(input, run));
    sqlx::query("DELETE FROM inputs WHERE id = ANY($1)")
        .bind(before.map(|(order, _)| order).collect::<Vec<_>>())
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    insert_input(tx, id, report).await?;
    if wake && lead.run.status == Status::Done {
        resume(tx, lead, false).await?;
    }
    notify(tx, "run", id).await
}

/// As [`commit`], for a change that is not safe to make again: a message, or
/// the taking back of one.
async fn commit_once(tx: Tx) -> Result<()> {
    tx.commit().await.map_err(|error| match db(error) {
        error if error.code == Code::Unavailable => Error::new(
            Code::Internal,
            "The database stopped answering as this was saved, so it may or may not have been.",
        ),
        error => error,
    })
}

/// The image `image` of the run's, if there are such a run and image.
pub(crate) async fn image(
    executor: impl PgExecutor<'_>,
    id: Uuid,
    image: &str,
) -> Result<Option<Picture>> {
    let bytes: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT bytes FROM images WHERE run_id = $1 AND id = $2")
            .bind(id)
            .bind(plain(image))
            .fetch_optional(executor)
            .await
            .map_err(db)?;
    // A damaged one is as good as none: the run can go on without it.
    Ok(bytes.and_then(|bytes| Picture::kept(bytes).ok()))
}

pub(crate) async fn answer(server: &PgServer, id: Uuid, answer: AnswerTo) -> Result<()> {
    let mut tx = begin(&server.0.pool).await?;
    let state = lock(&mut tx, id).await?;
    answer_in(&mut tx, &state, answer).await?;
    commit(tx).await
}

/// Answer under the same run lock as the caller's check of the question.
pub(crate) async fn answer_in(tx: &mut Tx, state: &State, answer: AnswerTo) -> Result<()> {
    if state.run.asks != Some(plain(&answer.call_id)) {
        return Ok(());
    }
    let id = state.id;
    let answered = Event::Answered {
        call_id: answer.call_id,
        answer: answer.answer,
        by: Answerer::User,
        reason: None,
    };
    insert_input(tx, id, &answered).await?;
    if state.run.status != Status::Running {
        resume(tx, state, false).await?;
    }
    sqlx::query("UPDATE runs SET changes = changes + 1, updated_at = now_ms() WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    notify(tx, "run", id).await
}

pub(crate) async fn cancel(server: &PgServer, id: Uuid) -> Result<()> {
    let mut tx = begin(&server.0.pool).await?;
    let state = lock(&mut tx, id).await?;
    cancel_in(&mut tx, &state).await?;
    commit(tx).await
}

pub(crate) async fn cancel_in(tx: &mut Tx, state: &State) -> Result<()> {
    let id = state.id;
    match state.run.status {
        Status::Running if !state.stop => {
            sqlx::query("UPDATE runs SET stop_asked_at = now_ms() WHERE id = $1")
                .bind(id)
                .execute(&mut **tx)
                .await
                .map_err(db)?;
        }
        // Nothing works on a run that is asking, so set a runner going that
        // is told to stop: it records how the run ended.
        Status::Asking => resume(tx, state, true).await?,
        // It asks again what is next, and is told to go.
        _ if !state.run.commands.is_empty() => {
            sqlx::query("UPDATE runs SET waits_until = 0 WHERE id = $1")
                .bind(id)
                .execute(&mut **tx)
                .await
                .map_err(db)?;
            let events = events_after(tx, id, 0).await?;
            let last = events.last().map_or(0, |(seq, _)| *seq);
            let events: Vec<Event> = events.into_iter().map(|(_, event)| event).collect();
            let stopped = stopped_by_user(&events, &state.run.commands);
            insert_events(tx, id, last, &stopped).await?;
            touch(tx, id).await?;
        }
        _ => return Ok(()),
    }
    notify(tx, "run", id).await
}

/// Have the conversation say that the user stopped the command that went on as
/// `session` alone. While the run works or asks, its agent says so as it goes
/// on.
pub(crate) async fn stopped_command(server: &PgServer, id: Uuid, session: u32) -> Result<()> {
    let mut tx = begin(&server.0.pool).await?;
    let state = lock(&mut tx, id).await?;
    if matches!(state.run.status, Status::Running | Status::Asking) {
        return Ok(());
    }
    let events = events_after(&mut tx, id, 0).await?;
    let last = events.last().map_or(0, |(seq, _)| *seq);
    let events: Vec<Event> = events.into_iter().map(|(_, event)| event).collect();
    let stopped = stopped_one(&events, session);
    insert_events(&mut tx, id, last, &stopped).await?;
    touch(&mut tx, id).await?;
    notify(&mut tx, "run", id).await?;
    commit(tx).await
}

/// Have the run's runner stop the subagent that the call `call_id` started.
pub(crate) async fn stop_subagent(server: &PgServer, id: Uuid, call_id: &str) -> Result<()> {
    let mut tx = begin(&server.0.pool).await?;
    let state = lock(&mut tx, id).await?;
    let call_id = plain(call_id);
    if state.run.status != Status::Running || state.stopped_subagents.contains(&call_id) {
        return Ok(());
    }
    sqlx::query(
        "UPDATE runs SET stopped_subagents = array_append(stopped_subagents, $2), \
         changes = changes + 1 WHERE id = $1",
    )
    .bind(id)
    .bind(call_id)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    notify(&mut tx, "run", id).await?;
    commit(tx).await
}

/// Pin the same model for repeated loads and token requests. A change
/// the user makes while the runner works takes effect when it resumes.
async fn turn(tx: &mut Tx, runner: &Runner) -> Result<State> {
    let id = run_id(&runner.run)?;
    let mut state = lock(tx, id).await?;
    state.leads(runner)?;
    // A reload of the same model can pick up a new effort. If another
    // model was chosen, keep the last effort loaded for the active one.
    if let Some(model) = &state.turn_model
        && model != &state.run.model
    {
        state.run.model = model.clone();
        state.run.effort = state.turn_effort.clone();
    } else if state.turn_model.is_none() || state.turn_effort != state.run.effort {
        sqlx::query("UPDATE runs SET turn_model = model, turn_effort = effort WHERE id = $1")
            .bind(id)
            .execute(&mut **tx)
            .await
            .map_err(db)?;
    }
    Ok(state)
}

pub(crate) async fn check_provider(
    pool: &PgPool,
    runner: &Runner,
    provider: Provider,
) -> Result<()> {
    let state = read(pool, run_id(&runner.run)?).await?;
    state.leads(runner)?;
    if let Some(model) = state.turn_model
        && Provider::for_model(&model) == provider
    {
        return Ok(());
    }
    // A token request before the first load must pin the model too.
    let mut tx = begin(pool).await?;
    let state = turn(&mut tx, runner).await?;
    if Provider::for_model(&state.run.model) != provider {
        let events = events_after(&mut tx, state.id, 0).await?;
        let events: Vec<_> = events.into_iter().map(|(_, event)| event).collect();
        if !subagents::uses(&events, provider) {
            return Err(Error::new(
                Code::Forbidden,
                "This run uses a different provider.",
            ));
        }
    }
    commit(tx).await
}

/// What a runner starts from, and which of the user's servers it may use.
pub(crate) async fn load(pool: &PgPool, runner: &Runner) -> Result<(Loaded, Allowed)> {
    let mut tx = begin(pool).await?;
    let state = turn(&mut tx, runner).await?;
    let id = state.id;
    let events = events_after(&mut tx, id, 0).await?;
    let moved = moved(&mut tx, id).await?;
    let project = projects::context(&mut tx, &state).await?;
    let allowed = projects::allowed(&mut tx, &state.run).await?;
    commit(tx).await?;
    let workspaces = project
        .as_ref()
        .map(|p| api::project::choices(p, &state.run));
    let loaded = Loaded {
        run: state.run,
        events: events.into_iter().map(|(_, event)| event).collect(),
        github: None,
        setup: None,
        environment: None,
        project: project.as_ref().and_then(|p| p.id.clone()),
        project_notes: project.map(|p| p.notes),
        project_workspaces: workspaces.unwrap_or_default(),
        moved,
    };
    Ok((loaded, allowed))
}

pub(crate) async fn save(server: &PgServer, runner: &Runner, save: Save) -> Result<Saved> {
    let Save { after, change } = save;
    let id = run_id(&runner.run)?;
    let mut tx = begin(&server.0.pool).await?;
    let state = lock(&mut tx, id).await?;
    if runner.attempt != state.attempt {
        return Err(Error::replaced());
    }
    if state.run.coordinator {
        change.check_coordinator()?;
    }
    let last = last_seq(&mut tx, id).await?;
    let conflict = || {
        let message = "The save does not follow what the run has saved.";
        Error::new(Code::Conflict, message)
    };
    if !(0..=last).contains(&after) {
        return Err(conflict());
    }
    if after < last {
        // Sent before, and its reply lost: answer as then, and save nothing.
        let saved: Vec<Event> = events_after(&mut tx, id, after)
            .await?
            .into_iter()
            .map(|(_, event)| event)
            .collect();
        let inputs = change.repeated(&saved).ok_or_else(conflict)?;
        let waiting = waiting(&mut tx, id, &change).await?;
        return Ok(Saved {
            last,
            inputs,
            waiting,
        });
    }
    if change.made_already(state.run.status) {
        return Ok(Saved {
            last,
            inputs: Vec::new(),
            waiting: Vec::new(),
        });
    }
    state.leads(runner)?;
    let (inputs, now) = apply(&mut tx, id, last, change.clone()).await?;
    let waiting = waiting(&mut tx, id, &change).await?;
    let saved = last_seq(&mut tx, id).await?;
    if saved > last || now != Status::Running {
        changed(&mut tx, id).await?;
    }
    commit(tx).await?;
    Ok(Saved {
        last: saved,
        inputs,
        waiting,
    })
}

/// Only the server can attest to the review, together with its effect.
pub(crate) async fn save_review(tx: &mut Tx, id: Uuid, after: i64, events: &[Event]) -> Result<()> {
    insert_events(tx, id, after, events).await?;
    changed(tx, id).await
}

async fn changed(tx: &mut Tx, id: Uuid) -> Result<()> {
    touch(tx, id).await?;
    reset_reply(tx, id).await?;
    notify(tx, "run", id).await
}

/// What goes on waiting for the agent after `change`, if that asks.
async fn waiting(tx: &mut Tx, id: Uuid, change: &Change) -> Result<Vec<Event>> {
    match change {
        Change::TakeInputs {
            only_for_subagents: true,
        } => inputs(tx, id).await,
        _ => Ok(Vec::new()),
    }
}

/// Make `change` after the event numbered `last`. Returns the inputs it
/// moved into the events, for the agent to read, and the run's status.
async fn apply(tx: &mut Tx, id: Uuid, last: i64, change: Change) -> Result<(Vec<Event>, Status)> {
    Ok(match change {
        Change::TakeInputs { only_for_subagents } => {
            let read = |input: &Event| !only_for_subagents || to_subagent(input).is_some();
            let (taken, _) = move_inputs(tx, id, last, read).await?;
            (taken, Status::Running)
        }
        Change::Append { events, images } => {
            for call_id in events.iter().filter_map(to_subagent) {
                woken(tx, id, call_id).await?;
            }
            insert_images(tx, id, &images).await?;
            insert_events(tx, id, last, &events).await?;
            (Vec::new(), Status::Running)
        }
        Change::Wait { question } => {
            let last = insert_events(tx, id, last, question.as_slice()).await?;
            // How another run ended is no answer, and waits for that.
            let (more, _) = move_inputs(tx, id, last, |input| !is_report(input)).await?;
            if !more.is_empty() {
                return Ok((more, Status::Running));
            }
            set_status(tx, id, Status::Asking).await?;
            (more, Status::Asking)
        }
        Change::Finish { outcome } => {
            let (more, last) = move_inputs(tx, id, last, |_| true).await?;
            if outcome == Outcome::Done && !more.is_empty() {
                return Ok((more, Status::Running));
            }
            let status = Status::from(&outcome);
            set_status(tx, id, status).await?;
            insert_events(tx, id, last, &[Event::Finished { outcome }]).await?;
            owe_report(tx, id).await?;
            (Vec::new(), status)
        }
    })
}

pub(crate) async fn live(server: &PgServer, runner: &Runner, live: LiveText) -> Result<()> {
    let id = run_id(&runner.run)?;
    read(&server.0.pool, id).await?.leads(runner)?;
    let mut restarts = 0_i64;
    let (mut thinking, mut text) = (String::new(), String::new());
    for LiveItem(item) in live.live {
        match item {
            Live::Restart => {
                restarts += 1;
                thinking.clear();
                text.clear();
            }
            Live::Thinking(more) => thinking.push_str(&more),
            Live::Text(more) => text.push_str(&more),
        }
    }
    let (thinking, text) = (thinking.replace('\0', ""), text.replace('\0', ""));
    if restarts == 0 && text.is_empty() && thinking.is_empty() {
        return Ok(());
    }
    let mut tx = begin(&server.0.pool).await?;
    // Only while it is this runner's reply, after the run's last event: the
    // change that ends either rewrites the row. Past `LIVE_MAX`, the rest
    // shows once it is saved.
    let shown = sqlx::query(
        "UPDATE replies SET text = CASE WHEN $4 > 0 THEN $5 ELSE text || $5 END, \
         thinking = CASE WHEN $4 > 0 THEN $7 ELSE thinking || $7 END, \
         restarts = restarts + $4 WHERE run_id = $1 AND attempt = $2 AND follows = $3 \
         AND octet_length(CASE WHEN $4 > 0 THEN '' ELSE text || thinking END) \
         + octet_length($5) + octet_length($7) <= $6 \
         RETURNING run_id",
    )
    .bind(id)
    .bind(runner.attempt)
    .bind(live.after)
    .bind(restarts)
    .bind(text)
    .bind(LIVE_MAX)
    .bind(thinking)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    if shown.is_some() {
        notify(&mut tx, "live", id).await?;
    }
    commit(tx).await
}

pub(crate) async fn left_running(
    server: &PgServer,
    runner: &Runner,
    left: LeftRunning,
) -> Result<()> {
    let id = run_id(&runner.run)?;
    let commands = serde_json::to_string(&left.commands).map_err(Error::internal)?;
    let mut tx = begin(&server.0.pool).await?;
    let state = lock(&mut tx, id).await?;
    if runner.attempt != state.attempt {
        return Err(Error::replaced());
    }
    sqlx::query("UPDATE runs SET commands = $2 WHERE id = $1")
        .bind(id)
        .bind(commands)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    if left.ended && state.run.status == Status::Done {
        // Never with another runner: the command's output is with this one.
        let woken = sqlx::query(
            "UPDATE runs SET status = 'running', turn_model = NULL, turn_effort = NULL, problem = NULL, called_at = now_ms(), \
             stop_asked_at = NULL, updated_at = now_ms() \
             WHERE id = $1 AND waits_until IS DISTINCT FROM 0",
        );
        let woken = woken.bind(id).execute(&mut *tx).await.map_err(db)?;
        if woken.rows_affected() > 0 {
            reset_reply(&mut tx, id).await?;
        }
    }
    notify(&mut tx, "run", id).await?;
    commit(tx).await
}

pub(crate) async fn ended(server: &PgServer, runner: &Runner, why: &str) -> Result<()> {
    let mut tx = begin(&server.0.pool).await?;
    end(&mut tx, runner, why).await?;
    commit(tx).await
}

/// `runner` is gone, so it waits no more. If it was at work, the run is
/// interrupted, and the user's next message starts it again. If it had not
/// taken up its work yet, a new runner does. Nothing is left to do for a
/// deleted run.
pub(crate) async fn end(tx: &mut Tx, runner: &Runner, why: &str) -> Result<()> {
    let id = run_id(&runner.run)?;
    let state = match lock(tx, id).await {
        Err(error) if error.code == Code::NotFound => return Ok(()),
        state => state?,
    };
    if runner.attempt != state.attempt {
        return Ok(());
    }
    let called: Option<i64> =
        sqlx::query_scalar("UPDATE runs SET waits_until = 0 WHERE id = $1 RETURNING called_at")
            .bind(id)
            .fetch_one(&mut **tx)
            .await
            .map_err(db)?;
    if called.is_some() {
        replace(tx, &state).await
    } else if state.run.status == Status::Running {
        interrupt(tx, id, why).await
    } else {
        Ok(())
    }
}

/// What a runner that asks for it is to do next.
pub(crate) enum Next {
    Work,
    /// Nothing yet. It may wait for this long.
    Wait(Duration),
}

/// What `runner` is to do next: the work its run has, which it has then
/// taken up, or wait, for no longer than `idle`. [`Code::Replaced`] if it is
/// to go.
pub(crate) async fn next(server: &PgServer, runner: &Runner, idle: Duration) -> Result<Next> {
    let id = run_id(&runner.run)?;
    let mut tx = begin(&server.0.pool).await?;
    let state = lock(&mut tx, id).await?;
    if runner.attempt != state.attempt {
        return Err(Error::replaced());
    }
    if state.run.status == Status::Running {
        sqlx::query("UPDATE runs SET waits_until = NULL, called_at = NULL WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        commit(tx).await?;
        return Ok(Next::Work);
    }
    let left: i64 = sqlx::query_scalar(
        "UPDATE runs SET waits_until = \
         COALESCE(waits_until, LEAST(now_ms() + $2, launched_at + $3)) \
         WHERE id = $1 RETURNING waits_until - now_ms()",
    )
    .bind(id)
    .bind(idle.as_millis() as i64)
    .bind(REUSED_FOR.as_millis() as i64)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    let left = u64::try_from(left).unwrap_or_default();
    if left == 0 {
        sqlx::query("UPDATE runs SET waits_until = 0 WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
    }
    commit(tx).await?;
    match left {
        0 => Err(Error::replaced()),
        left => Ok(Next::Wait(Duration::from_millis(left))),
    }
}

/// `runner` has no machine to run on: let a waiting one go, unless `runner`
/// is no longer needed.
pub(crate) async fn crowded(server: &PgServer, runner: &Runner) -> Result<()> {
    let mut tx = begin(&server.0.pool).await?;
    let state = match read(&mut *tx, run_id(&runner.run)?).await {
        // It is about to be stopped.
        Err(error) if error.code == Code::NotFound => return Ok(()),
        state => state?,
    };
    if state.leads(runner).is_ok() {
        make_room(&mut tx).await?;
    }
    commit(tx).await
}

/// Let the runner go that has waited longest. Whether there was one. Its
/// run keeps its disk, so its next runner finds the files as they are.
pub(crate) async fn make_room(tx: &mut Tx) -> Result<bool> {
    let freed: Option<Uuid> = sqlx::query_scalar(
        "UPDATE runs SET waits_until = 0 WHERE id = (SELECT id FROM runs \
         WHERE waits_until > now_ms() AND status <> 'running' \
         ORDER BY waits_until LIMIT 1 FOR UPDATE SKIP LOCKED) RETURNING id",
    )
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    if let Some(id) = freed {
        // It asks again, and is told to go.
        notify(tx, "run", id).await?;
    }
    Ok(freed.is_some())
}

/// Mark the run, which is locked, interrupted for the reason `why`.
pub(crate) async fn interrupt(tx: &mut Tx, id: Uuid, why: &str) -> Result<()> {
    sqlx::query(
        "UPDATE runs SET status = 'interrupted', problem = $2, waits_until = 0, called_at = NULL, \
         updated_at = now_ms() WHERE id = $1",
    )
    .bind(id)
    .bind(plain(why))
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    owe_report(tx, id).await?;
    reset_reply(tx, id).await?;
    notify(tx, "run", id).await
}

/// The run ended. If a project's conversation gave it work, that is to hear of
/// it: see [`projects::reports`]. It can't be locked here, after the run.
async fn owe_report(tx: &mut Tx, id: Uuid) -> Result<()> {
    let owed = sqlx::query("UPDATE runs SET report_due = TRUE WHERE id = $1 AND delegated")
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    match owed.rows_affected() {
        0 => Ok(()),
        _ => notify(tx, "report", id).await,
    }
}

/// Mark the run, which is locked, running: with the runner that waits for it,
/// or else a new one. It is told to stop from the start if `stop`.
async fn resume(tx: &mut Tx, state: &State, stop: bool) -> Result<()> {
    let called = sqlx::query(
        "UPDATE runs SET status = 'running', turn_model = NULL, turn_effort = NULL, problem = NULL, called_at = now_ms(), \
         stop_asked_at = CASE WHEN $2 THEN now_ms() END, updated_at = now_ms() \
         WHERE id = $1 AND waits_until > now_ms()",
    )
    .bind(state.id)
    .bind(stop)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    match called.rows_affected() {
        0 => relaunch(tx, state, stop).await,
        _ => reset_reply(tx, state.id).await,
    }
}

/// Give the run, which is locked, a new runner in place of one that has not
/// taken up its work.
pub(crate) async fn replace(tx: &mut Tx, state: &State) -> Result<()> {
    relaunch(tx, state, state.stop).await?;
    notify(tx, "run", state.id).await
}

/// Mark the run, which is locked, running with a new runner, told to stop
/// from the start if `stop`. The one before is stopped first.
async fn relaunch(tx: &mut Tx, state: &State, stop: bool) -> Result<()> {
    let id = state.id;
    sqlx::query(
        "UPDATE runs SET attempt = attempt + 1, status = 'running', turn_model = NULL, turn_effort = NULL, problem = NULL, \
         stop_asked_at = CASE WHEN $2 THEN now_ms() END, updated_at = now_ms(), \
         launched_at = now_ms(), waits_until = NULL, called_at = NULL, disk = TRUE, \
         commands = '[]', woken = FALSE WHERE id = $1",
    )
    .bind(id)
    .bind(stop)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    if state.attempt > 0 {
        queue(tx, id, state.attempt, "stop").await?;
    }
    queue(tx, id, state.attempt + 1, "start").await?;
    reset_reply(tx, id).await?;
    notify(tx, "launch", id).await
}

/// Ask for `attempt` of the run to be started or stopped, or for the run's
/// disk to be deleted, once `tx` commits.
pub(crate) async fn queue(tx: &mut Tx, id: Uuid, attempt: i64, action: &str) -> Result<()> {
    sqlx::query("INSERT INTO launches (run_id, attempt, action) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(attempt)
        .bind(action)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

/// Start a new reply after the run's last event that is not a subagent's, if
/// there is another. Only the run's runner may write it, and only while the
/// run is running.
async fn reset_reply(tx: &mut Tx, id: Uuid) -> Result<()> {
    sqlx::query(
        "INSERT INTO replies (run_id, attempt, follows, restarts, text) \
         SELECT id, CASE WHEN status = 'running' THEN attempt ELSE 0 END, \
         COALESCE((SELECT seq FROM events WHERE run_id = $1 \
         AND NOT starts_with(body, '{\"type\":\"subagent\",') ORDER BY seq DESC LIMIT 1), 0), \
         0, '' FROM runs WHERE id = $1 \
         ON CONFLICT (run_id) DO UPDATE SET attempt = EXCLUDED.attempt, \
         follows = EXCLUDED.follows, restarts = replies.restarts + 1, text = '', thinking = '' \
         WHERE (replies.attempt, replies.follows) <> (EXCLUDED.attempt, EXCLUDED.follows)",
    )
    .bind(id)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

async fn touch(tx: &mut Tx, id: Uuid) -> Result<()> {
    sqlx::query("UPDATE runs SET updated_at = now_ms() WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

async fn set_status(tx: &mut Tx, id: Uuid, status: Status) -> Result<()> {
    sqlx::query("UPDATE runs SET status = $2 WHERE id = $1")
        .bind(id)
        .bind(status_name(status))
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

pub(crate) async fn last_seq(connection: &mut PgConnection, id: Uuid) -> Result<i64> {
    sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM events WHERE run_id = $1")
        .bind(id)
        .fetch_one(connection)
        .await
        .map_err(db)
}

/// The events after the one numbered `after`, each with its number.
pub(crate) async fn events_after(
    connection: &mut PgConnection,
    id: Uuid,
    after: i64,
) -> Result<Vec<(i64, Event)>> {
    let events = timed_events_after(connection, id, after).await?;
    Ok(events
        .into_iter()
        .map(|(seq, event, _)| (seq, event))
        .collect())
}

/// As [`events_after`], each with when it was saved if that is known.
pub(crate) async fn timed_events_after(
    connection: &mut PgConnection,
    id: Uuid,
    after: i64,
) -> Result<Vec<(i64, Event, Option<i64>)>> {
    sqlx::query(
        "SELECT seq, body, saved_at FROM events WHERE run_id = $1 AND seq > $2 ORDER BY seq",
    )
    .bind(id)
    .bind(after)
    .fetch_all(connection)
    .await
    .map_err(db)?
    .iter()
    .map(|row| {
        let seq: i64 = row.try_get("seq").map_err(db)?;
        let event = event(id, row.try_get("body").map_err(db)?)?;
        Ok((seq, event, row.try_get("saved_at").map_err(db)?))
    })
    .collect()
}

/// What waits for the agent, oldest first.
pub(crate) async fn inputs(connection: &mut PgConnection, id: Uuid) -> Result<Vec<Event>> {
    let inputs = numbered_inputs(connection, id).await?;
    Ok(inputs.into_iter().map(|(_, input)| input).collect())
}

/// As [`inputs`], each with its number.
async fn numbered_inputs(connection: &mut PgConnection, id: Uuid) -> Result<Vec<(i64, Event)>> {
    let inputs: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, body FROM inputs WHERE run_id = $1 ORDER BY id")
            .bind(id)
            .fetch_all(connection)
            .await
            .map_err(db)?;
    let inputs = inputs.into_iter();
    inputs
        .map(|(order, body)| Ok((order, event(id, &body)?)))
        .collect()
}

/// Whether the run's agent has more to do than what waits for it: see
/// [`goes_on`].
async fn has_more(connection: &mut PgConnection, id: Uuid) -> Result<bool> {
    let mut before = i64::MAX;
    loop {
        let own: Option<(i64, String)> = sqlx::query_as(
            "SELECT seq, body FROM events WHERE run_id = $1 AND seq < $2 \
             AND NOT starts_with(body, '{\"type\":\"subagent\",') ORDER BY seq DESC LIMIT 1",
        )
        .bind(id)
        .bind(before)
        .fetch_optional(&mut *connection)
        .await
        .map_err(db)?;
        let Some((seq, body)) = own else {
            return Ok(false);
        };
        if let Some(goes_on) = goes_on(&event(id, &body)?) {
            return Ok(goes_on);
        }
        before = seq;
    }
}

fn event(id: Uuid, body: &str) -> Result<Event> {
    serde_json::from_str(body).map_err(|error| corrupt(format!("an event of run {id}: {error}")))
}

fn json(saved: &impl Serialize) -> String {
    serde_json::to_string(saved).expect("what is saved is plain data")
}

/// Keep `images`, those the run already has only once.
async fn insert_images(tx: &mut Tx, id: Uuid, images: &[Picture]) -> Result<()> {
    for picture in images {
        sqlx::query(
            "INSERT INTO images (run_id, id, bytes) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
        )
        .bind(id)
        .bind(&picture.image.id)
        .bind(picture.bytes())
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    }
    Ok(())
}

/// What the run asks the user about from now on.
async fn set_asks(tx: &mut Tx, id: Uuid, call_id: Option<&str>) -> Result<()> {
    sqlx::query("UPDATE runs SET asks = $2 WHERE id = $1 AND asks IS DISTINCT FROM $2")
        .bind(id)
        .bind(call_id.map(plain))
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

async fn insert_input(tx: &mut Tx, id: Uuid, input: &Event) -> Result<()> {
    // An answer, or a message in place of one.
    if to_subagent(input).is_none() && !is_report(input) {
        set_asks(tx, id, None).await?;
    }
    sqlx::query("INSERT INTO inputs (run_id, body) VALUES ($1, $2)")
        .bind(id)
        .bind(json(input))
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

/// Move `which` of what waits into the events after `last`. Returns it, and
/// the number of the last event now.
async fn move_inputs(
    tx: &mut Tx,
    id: Uuid,
    last: i64,
    which: impl Fn(&Event) -> bool,
) -> Result<(Vec<Event>, i64)> {
    let (mut taken, mut inputs) = (Vec::new(), Vec::new());
    for (order, input) in numbered_inputs(tx, id).await? {
        if which(&input) {
            taken.push(order);
            inputs.push(input);
        }
    }
    if !taken.is_empty() {
        sqlx::query("DELETE FROM inputs WHERE id = ANY($1)")
            .bind(taken)
            .execute(&mut **tx)
            .await
            .map_err(db)?;
    }
    let last = insert_events(tx, id, last, &inputs).await?;
    Ok((inputs, last))
}

/// Add `events` after the one numbered `last`. Returns the number of the
/// last event now.
async fn insert_events(tx: &mut Tx, id: Uuid, last: i64, events: &[Event]) -> Result<i64> {
    write_events(tx, id, last, events, true).await
}

/// As [`insert_events`]. They are `new` unless they happened elsewhere, at a
/// time not known here.
async fn write_events(
    tx: &mut Tx,
    id: Uuid,
    mut last: i64,
    events: &[Event],
    new: bool,
) -> Result<i64> {
    for event in events {
        last += 1;
        sqlx::query(
            "INSERT INTO events (run_id, seq, body, saved_at) \
             VALUES ($1, $2, $3, CASE WHEN $4 THEN now_ms() END)",
        )
        .bind(id)
        .bind(last)
        .bind(json(event))
        .bind(new)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    }
    if last_own(events, last).is_some() {
        set_asks(tx, id, asks(events)).await?;
    }
    Ok(last)
}

/// A run of the Mac to go on here, or the one the same move made already.
pub(crate) async fn move_in(server: &PgServer, moved: MoveIn) -> Result<Run> {
    let existing = |id| async move { Ok(read(&server.0.pool, id).await?.run) };
    let found: Option<Uuid> = sqlx::query_scalar("SELECT id FROM runs WHERE moved_from = $1")
        .bind(&moved.from)
        .fetch_optional(&server.0.pool)
        .await
        .map_err(db)?;
    if let Some(id) = found {
        again(server, id, &moved).await?;
        return existing(id).await;
    }
    let id = Uuid::now_v7();
    let mut tx = begin(&server.0.pool).await?;
    let Some(state) = insert_moved(&mut tx, id, &moved).await? else {
        drop(tx);
        let found: Uuid = sqlx::query_scalar("SELECT id FROM runs WHERE moved_from = $1")
            .bind(&moved.from)
            .fetch_one(&server.0.pool)
            .await
            .map_err(db)?;
        return existing(found).await;
    };
    notify(&mut tx, "run", id).await?;
    commit(tx).await?;
    Ok(state.run)
}

/// The run `moved` makes as `id`, unless the same move made one already.
async fn insert_moved(tx: &mut Tx, id: Uuid, moved: &MoveIn) -> Result<Option<State>> {
    let made = sqlx::query(
        "INSERT INTO runs (id, title, repo, branch, model, status, attempt, created_at, \
         updated_at, disk, effort, moved_from, subagent_names) \
         VALUES ($1, $2, $3, $4, $5, 'done', 0, now_ms(), now_ms(), FALSE, $6, $7, $8) \
         ON CONFLICT (moved_from) DO NOTHING RETURNING *",
    )
    .bind(id)
    .bind(plain(&title(&moved.title)))
    .bind(&moved.repo)
    .bind(&moved.branch)
    .bind(&moved.model)
    .bind(moved.effort.as_deref().map(plain))
    .bind(&moved.from)
    .bind(json(&moved.subagent_names))
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    let Some(made) = made else {
        return Ok(None);
    };
    let state = read_state(&made)?;
    insert_images(tx, id, &moved.images).await?;
    // When they were first saved is not known here.
    write_events(tx, id, 0, &moved.events, false).await?;
    sqlx::query("INSERT INTO packs (run_id, pack) VALUES ($1, $2)")
        .bind(id)
        .bind(serde_json::to_string(&moved.pack).map_err(Error::internal)?)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(Some(state))
}

/// The same move asked again: a run it made that never started starts with
/// the files and the move as they are now, made again in its place, as its
/// events are only ever added to. One that started stays as it is.
async fn again(server: &PgServer, id: Uuid, moved: &MoveIn) -> Result<()> {
    let mut tx = begin(&server.0.pool).await?;
    let state = lock(&mut tx, id).await?;
    if state.attempt != 0 {
        return commit(tx).await;
    }
    sqlx::query("DELETE FROM runs WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    insert_moved(&mut tx, id, moved).await?;
    notify(&mut tx, "run", id).await?;
    commit(tx).await
}

/// Forget the run, which moved here, if it never started.
pub(crate) async fn unmove(server: &PgServer, id: Uuid) -> Result<()> {
    let state = read(&server.0.pool, id).await?;
    let moved_in: Option<String> = sqlx::query_scalar("SELECT moved_from FROM runs WHERE id = $1")
        .bind(id)
        .fetch_one(&server.0.pool)
        .await
        .map_err(db)?;
    if moved_in.is_none() || state.attempt != 0 {
        return Err(Error::new(
            Code::Conflict,
            "The run went on in the cloud already, so it stays there.",
        ));
    }
    delete(server, id).await
}

/// The files the run of `runner` moved here with, if it did.
pub(crate) async fn pack(pool: &PgPool, runner: &Runner) -> Result<Option<Pack>> {
    let id = run_id(&runner.run)?;
    read(pool, id).await?.leads(runner)?;
    let pack: Option<String> = sqlx::query_scalar("SELECT pack FROM packs WHERE run_id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(db)?;
    pack.map(|pack| serde_json::from_str(&pack).map_err(|error| corrupt(error.to_string())))
        .transpose()
}

/// Whether the run moved here with files.
pub(crate) async fn moved(connection: &mut PgConnection, id: Uuid) -> Result<bool> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM packs WHERE run_id = $1)")
        .bind(id)
        .fetch_one(connection)
        .await
        .map_err(db)
}

/// The run's last event, if it has one.
async fn last_event(connection: &mut PgConnection, id: Uuid) -> Result<Option<Event>> {
    let body: Option<String> =
        sqlx::query_scalar("SELECT body FROM events WHERE run_id = $1 ORDER BY seq DESC LIMIT 1")
            .bind(id)
            .fetch_optional(connection)
            .await
            .map_err(db)?;
    body.map(|body| event(id, &body)).transpose()
}

/// A runner for the run, unless one is at work or waits, that waits for what
/// the user does next with the run as it is.
pub(crate) async fn wake(server: &PgServer, id: Uuid) -> Result<()> {
    let mut tx = begin(&server.0.pool).await?;
    let state = lock(&mut tx, id).await?;
    let waits: bool = sqlx::query_scalar(
        "SELECT COALESCE(waits_until > now_ms(), FALSE) FROM runs WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    if state.run.status == Status::Running || waits {
        return commit(tx).await;
    }
    sqlx::query(
        "UPDATE runs SET attempt = attempt + 1, stop_asked_at = NULL, launched_at = now_ms(), \
         waits_until = NULL, called_at = NULL, disk = TRUE, commands = '[]', woken = TRUE \
         WHERE id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    if state.attempt > 0 {
        queue(&mut tx, id, state.attempt, "stop").await?;
    }
    queue(&mut tx, id, state.attempt + 1, "start").await?;
    notify(&mut tx, "launch", id).await?;
    commit(tx).await
}

/// End the run, which the Mac has now, if it has `moved.seq` events still and
/// is not at work, and let its runner go.
pub(crate) async fn moved_out(server: &PgServer, id: Uuid, moved: MovedOut) -> Result<()> {
    let mut tx = begin(&server.0.pool).await?;
    let state = lock(&mut tx, id).await?;
    state.run.check_move_out()?;
    let last = last_seq(&mut tx, id).await?;
    let ended = Event::Moved {
        to: Place::Mac,
        left: moved.left,
    };
    let seq = i64::try_from(moved.seq).unwrap_or(i64::MAX);
    if last == seq + 1 && last_event(&mut tx, id).await?.as_ref() == Some(&ended) {
        return commit(tx).await;
    }
    if state.run.status == Status::Asking {
        return Err(Error::new(Code::Conflict, api::ANSWER_FIRST));
    }
    let waiting = inputs(&mut tx, id).await?;
    if last != seq || state.run.status == Status::Running || !waiting.is_empty() {
        return Err(Error::new(
            Code::Conflict,
            "The run went on in the cloud while it moved. Move it again once it is done.",
        ));
    }
    insert_events(&mut tx, id, last, &[ended]).await?;
    sqlx::query("UPDATE runs SET waits_until = 0, status = 'moved' WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    touch(&mut tx, id).await?;
    notify(&mut tx, "run", id).await?;
    commit(tx).await
}
