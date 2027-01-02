//! The pod can propose a call, never attest to its review. Spend the user's
//! request first, then drop every lock while asking the provider. Only the
//! request that won the reservation ever holds the answer.

use std::time::Duration;

use api::{Code, Result, Runner, Server, Status, project::Call, repository};
use rig_core::providers::auth::AuthContext;
use runner_core::event::{Answer, Answerer, Event, Place, is_report};
use runner_core::model::RunModel;
use runner_core::project::{self, Action, Candidate, MAX_REVIEWED, Reviewed, Scope, Workspace};
use runner_core::review::{Guidance, Instructions, Review, TIMED_OUT};
use runner_core::{Provider, RejectedToken, Tokens};
use sqlx::FromRow;
use uuid::Uuid;

use crate::runs::{self, State, Tx};
use crate::{PgServer, db};

struct Login<'a>(&'a PgServer);

impl Tokens for Login<'_> {
    async fn access_token(
        &self,
        provider: Provider,
        rejected: Option<RejectedToken>,
    ) -> anyhow::Result<AuthContext> {
        Ok(self.0.access_after(provider, rejected).await?.into())
    }
}

#[derive(PartialEq)]
struct Proposal {
    own: State,
    project: Uuid,
    events: Vec<Event>,
    user_seq: i64,
}

async fn proposal(tx: &mut Tx, runner: &Runner, after: i64, call: &Call) -> Result<Proposal> {
    let (own, project) = super::caller(tx, runner).await?;
    let project = project.ok_or_else(api::not_allowed)?;
    if own.run.id != runner.run || !own.run.coordinator || after <= 0 {
        return Err(api::not_allowed());
    }
    let events = super::history(tx, own.id).await?;
    let before = events.get(..after as usize).ok_or_else(api::not_allowed)?;
    let user_seq =
        project::proposal(before, &call.call_id, &call.action).map_err(|_| api::not_allowed())?;
    Ok(Proposal {
        own,
        project,
        events,
        user_seq,
    })
}

/// The original proposal has already been checked against the exact prefix
/// ending at `after`. Replay only our own committed pair, never a pod's log.
async fn replay(tx: &mut Tx, request: &Proposal, after: i64, call: &Call) -> Result<Reviewed> {
    let suffix = &request.events[after as usize..];
    if suffix.len() != 2 {
        return Ok(Reviewed::changed());
    }
    let answered: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM project_reviews WHERE run_id = $1 AND user_seq = $2 \
         AND call_id = $3 AND attempt = $4 AND after_seq = $5 AND answered)",
    )
    .bind(request.own.id)
    .bind(request.user_seq)
    .bind(&call.call_id)
    .bind(request.own.attempt)
    .bind(after)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    Ok(if answered {
        Reviewed::Saved(suffix.to_vec())
    } else {
        Reviewed::changed()
    })
}

#[derive(PartialEq)]
struct Snapshot {
    scope: Scope,
    target: Option<Target>,
    memberships: Vec<(i64, String)>,
    user: Option<String>,
    reviewer: Option<String>,
}

/// How far the run is that it is for. A turn can finish and resume with the
/// same title, status and pod. What the run saves while at work is no change
/// to it, but what anyone writes to it is.
#[derive(PartialEq)]
struct Target {
    attempt: i64,
    stop: bool,
    so_far: usize,
}

impl Target {
    fn of(state: &State, events: &[Event]) -> Self {
        let written = |event: &&Event| matches!(event, Event::User { .. });
        Self {
            attempt: state.attempt,
            stop: state.stop,
            so_far: match state.run.status {
                Status::Running => events.iter().filter(written).count(),
                _ => events.len(),
            },
        }
    }
}

/// Where a run works, or None if in an empty folder.
fn place(location: String, branch: String) -> Option<Workspace> {
    (!location.is_empty()).then_some(Workspace { location, branch })
}

/// Whether anyone wrote to the run. How another one ended changes nothing of
/// what the user asked for.
async fn written_to(tx: &mut Tx, id: Uuid) -> Result<bool> {
    let waiting = runs::inputs(tx, id).await?;
    Ok(waiting.iter().any(|input| !is_report(input)))
}

/// Do not let a pod choose which other matches the reviewer can see. As in
/// look-back, use normalized repository membership, not branch or worker_for.
async fn candidates(
    tx: &mut Tx,
    project: Uuid,
    members: &[(i64, String)],
) -> Result<Vec<Candidate>> {
    #[derive(FromRow)]
    struct Row {
        id: Uuid,
        title: String,
        repo: String,
        branch: String,
        project: Option<Uuid>,
        now: String,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, title, repo, branch, project, \
         CASE WHEN asks IS NULL THEN status ELSE 'asking' END AS now \
         FROM runs WHERE coordinates IS NULL AND NOT EXISTS (SELECT FROM slack_runs s \
         WHERE s.run_id = runs.id AND (s.project = $1) IS NOT TRUE) ORDER BY id",
    )
    .bind(project)
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?;
    let belongs = |row: &Row| match row.project {
        Some(id) => id == project,
        None => {
            let key = repository(&row.repo);
            members.iter().any(|(_, repo)| *repo == key)
        }
    };
    let candidate = |row: Row| Candidate {
        id: row.id.to_string(),
        title: row.title,
        workspace: place(row.repo, row.branch),
        status: row.now,
    };
    Ok(rows.into_iter().filter(belongs).map(candidate).collect())
}

async fn snapshot(
    tx: &mut Tx,
    server: &PgServer,
    request: &Proposal,
    call: &Call,
) -> Result<Snapshot> {
    let own = &request.own;
    let id = request.project;
    if own.run.asks.is_some()
        || written_to(tx, own.id).await?
        || super::previous(tx, own.id, &call.call_id).await?.is_some()
    {
        return Err(api::not_allowed());
    }
    let mut directed = None;
    let mut original_task = None;
    match &call.action {
        Action::Message { run, .. } | Action::Stop { run } => {
            let state = super::target(tx, id, &own.run, run).await?;
            let running = state.run.status == Status::Running;
            // A run moved here but not yet started can still be replaced in place.
            if state.run.id != *run
                || state.attempt == 0
                || (running && state.stop)
                || (!running && matches!(call.action, Action::Stop { .. }))
                || written_to(tx, state.id).await?
            {
                return Err(api::not_allowed());
            }
            let events = super::history(tx, state.id).await?;
            if api::moved_away(&events, Place::Cloud) {
                return Err(api::not_allowed());
            }
            original_task = Some(project::original_task(&events).ok_or_else(api::not_allowed)?);
            let target = Target::of(&state, &events);
            directed = Some((place(state.run.repo, state.run.branch), target));
        }
        Action::Start(_) => {}
        Action::Remember { .. } | Action::Forget { .. } | Action::Brief { .. } => {
            return Err(api::not_allowed());
        }
    }
    // Hold every membership through the candidate read and the dispatch.
    // A repository added while we waited for the project lock isn't locked.
    let memberships: Vec<(i64, String)> = sqlx::query_as(
        "SELECT position, repo FROM project_repositories WHERE project = $1 ORDER BY position FOR SHARE",
    )
    .bind(id)
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?;
    let project = super::lock(tx, id).await?;
    if project.coordinator.as_ref() != Some(&own.run.id)
        || project.workspaces.len() != memberships.len()
        || project
            .workspaces
            .iter()
            .zip(&memberships)
            .any(|(w, (_, key))| repository(&w.location) != *key)
    {
        return Err(api::not_allowed());
    }
    let (destination, target) = match (directed, &call.action) {
        (Some((place, target)), _) => (place, Some(target)),
        (None, Action::Start(start)) => {
            let new = api::project::worker(&own.this_turn(), &project, start)?;
            (place(new.repo, new.branch), None)
        }
        _ => return Err(api::not_allowed()),
    };
    let runs = candidates(tx, id, &memberships).await?;
    let scope = Scope {
        project: id.to_string(),
        coordinator: own.run.id.clone(),
        workspaces: project.workspaces,
        destination,
        runs,
        original_task,
    };
    let (user, reviewer) = server.0.setup.instructions(tx).await?;
    Ok(Snapshot {
        scope,
        target,
        memberships,
        user,
        reviewer,
    })
}

async fn ask(
    server: &PgServer,
    request: &Proposal,
    call: &Call,
    snapshot: &Snapshot,
) -> Option<Review> {
    #[cfg(not(any(test, feature = "testing")))]
    let http = runner_core::model::http().ok()?;
    #[cfg(any(test, feature = "testing"))]
    let http = server.0.review_http.get()?.clone();
    let model = RunModel {
        tokens: Login(server),
        http,
        model: request.own.turn_model.clone()?,
        effort: request.own.turn_effort.clone(),
        run_id: request.own.run.id.clone(),
        log: None,
    };
    let guidance = Guidance::personal(snapshot.reviewer.clone());
    let instructions = Instructions {
        user: snapshot.user.as_deref(),
        reviewer: Some(&guidance),
        ..Default::default()
    };
    let review = project::review(
        &model,
        &request.events,
        &call.call_id,
        &call.action,
        &snapshot.scope,
        instructions,
        &server.0.closing,
    );
    tokio::time::timeout(Duration::from_secs(90), review)
        .await
        .unwrap_or_else(|_| Some(Review::Ask(TIMED_OUT.into())))
}

async fn try_review(
    server: &PgServer,
    runner: &Runner,
    after: i64,
    call: Call,
) -> Result<Reviewed> {
    let mut tx = runs::begin(&server.0.pool).await?;
    let request = proposal(&mut tx, runner, after, &call).await?;
    if request.events.len() as i64 != after {
        return replay(&mut tx, &request, after, &call).await;
    }
    let id = request.own.id;
    let decided = request.events.iter().filter_map(|event| match event {
        Event::Answered {
            by: Answerer::User,
            call_id,
            ..
        } => Some(call_id.as_str()),
        _ => None,
    });
    // One that failed or was interrupted counts too. Until the user decides on
    // it there is no other, or a pod could ask again until it is allowed.
    let reserved = sqlx::query(
        "INSERT INTO project_reviews (run_id, user_seq, call_id, attempt, after_seq) \
         SELECT $1, $2, $3, $4, $5 WHERE \
         (SELECT COUNT(*) FROM project_reviews WHERE run_id = $1 AND user_seq = $2) < $6 \
         AND NOT EXISTS (SELECT FROM project_reviews WHERE run_id = $1 AND user_seq = $2 \
         AND NOT answered AND call_id <> ALL($7)) \
         ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(request.user_seq)
    .bind(&call.call_id)
    .bind(runner.attempt)
    .bind(after)
    .bind(MAX_REVIEWED as i64)
    .bind(decided.collect::<Vec<_>>())
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    if reserved.rows_affected() != 1 {
        return Ok(Reviewed::limit());
    }
    let before = snapshot(&mut tx, server, &request, &call).await;
    runs::commit(tx).await?;
    let before = before?;
    let answer = match ask(server, &request, &call, &before).await {
        Some(Review::Answered(answer)) => answer,
        Some(Review::Ask(why)) => return Ok(Reviewed::ask(why)),
        _ => return Ok(Reviewed::unavailable()),
    };
    let mut tx = runs::begin(&server.0.pool).await?;
    let current = proposal(&mut tx, runner, after, &call).await?;
    if current != request || snapshot(&mut tx, server, &current, &call).await? != before {
        return Ok(Reviewed::changed());
    }
    let Event::Answered {
        by: Answerer::Reviewer,
        call_id,
        answer: decision,
        ..
    } = &answer
    else {
        return Ok(Reviewed::unavailable());
    };
    if call_id != &call.call_id {
        return Ok(Reviewed::unavailable());
    }
    let reply = match decision {
        Answer::Once => {
            let project = super::by_id(&mut tx, current.project).await?;
            let Proposal { own, events, .. } = &current;
            super::dispatch(&mut tx, own, &project, &call.action, events).await?
        }
        Answer::No => String::new(),
        Answer::Always => return Ok(Reviewed::unavailable()),
    };
    super::record(&mut tx, id, call_id, &reply).await?;
    let completed = sqlx::query(
        "UPDATE project_reviews SET answered = TRUE WHERE run_id = $1 AND user_seq = $2 \
         AND call_id = $3 AND attempt = $4 AND after_seq = $5 AND NOT answered",
    )
    .bind(id)
    .bind(current.user_seq)
    .bind(call_id)
    .bind(runner.attempt)
    .bind(after)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    if completed.rows_affected() != 1 {
        return Ok(Reviewed::changed());
    }
    let events = project::reviewed(answer, reply);
    runs::save_review(&mut tx, id, after, &events).await?;
    runs::commit(tx).await?;
    Ok(Reviewed::Saved(events))
}

pub(crate) async fn review(
    server: &PgServer,
    runner: &Runner,
    after: i64,
    call: Call,
) -> Result<Reviewed> {
    match try_review(server, runner, after, call).await {
        // A lost commit reply needs an exact retry, not a second proposal.
        Err(error)
            if matches!(
                error.code,
                Code::Unavailable | Code::Replaced | Code::NotFound
            ) =>
        {
            Err(error)
        }
        Err(_) => Ok(Reviewed::ask(
            "The reviewer couldn’t verify the current project, run and request together.",
        )),
        result => result,
    }
}
