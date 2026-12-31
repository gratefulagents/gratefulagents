//! The pod can propose a call, never attest to its review. Spend the user's
//! request first, then drop every lock while asking the provider. Only the
//! request that won the reservation ever holds the answer.

use std::time::Duration;

use api::{Code, Result, Runner, Server, Status, project::Call, repository};
use rig_core::providers::auth::AuthContext;
use runner_core::event::{Answer, Answerer, Event, Place};
use runner_core::model::RunModel;
use runner_core::project::{self, Action, Candidate, Scope, Workspace};
use runner_core::review::{Guidance, Instructions};
use runner_core::{Provider, RejectedToken, Tokens};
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
        project::proposal(before, &call.call_id, &call.action).ok_or_else(api::not_allowed)?;
    Ok(Proposal {
        own,
        project,
        events,
        user_seq,
    })
}

/// The original proposal has already been checked against the exact prefix
/// ending at `after`. Replay only our own committed pair, never a pod's log.
async fn replay(tx: &mut Tx, request: &Proposal, after: i64, call: &Call) -> Result<Vec<Event>> {
    let suffix = &request.events[after as usize..];
    if suffix.len() != 2 {
        return Ok(Vec::new());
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
        suffix.to_vec()
    } else {
        Vec::new()
    })
}

#[derive(PartialEq)]
struct Snapshot {
    scope: Scope,
    // A turn can finish and resume with the same title, status and pod.
    target: Option<(State, i64)>,
    memberships: Vec<(i64, String)>,
    user: Option<String>,
    reviewer: Option<String>,
}

/// Do not let a pod choose which other matches the reviewer can see. As in
/// look-back, use normalized repository membership, not branch or worker_for.
async fn candidates(tx: &mut Tx, members: &[(i64, String)]) -> Result<Vec<Candidate>> {
    let rows: Vec<(Uuid, String, String, String, String)> = sqlx::query_as(
        "SELECT id, title, repo, branch, CASE WHEN asks IS NULL THEN status ELSE 'asking' END \
         FROM runs WHERE coordinates IS NULL AND repo <> '' \
         AND NOT EXISTS (SELECT FROM slack_runs WHERE run_id = runs.id) ORDER BY id",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?;
    let mut runs = Vec::new();
    for (id, title, location, branch, status) in rows {
        let key = repository(&location);
        if !members.iter().any(|(_, repo)| *repo == key) {
            continue;
        }
        runs.push(Candidate {
            id: id.to_string(),
            title,
            workspace: Workspace { location, branch },
            status,
        });
    }
    Ok(runs)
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
        || !runs::inputs(tx, own.id).await?.is_empty()
        || super::previous(tx, own.id, &call.call_id).await?.is_some()
    {
        return Err(api::not_allowed());
    }
    let mut target = None;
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
                || !runs::inputs(tx, state.id).await?.is_empty()
            {
                return Err(api::not_allowed());
            }
            let events = super::history(tx, state.id).await?;
            if api::moved_away(&events, Place::Cloud) {
                return Err(api::not_allowed());
            }
            original_task = Some(project::original_task(&events).ok_or_else(api::not_allowed)?);
            target = Some((state, events.len() as i64));
        }
        Action::Start { .. } => {}
        Action::Remember { .. } => return Err(api::not_allowed()),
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
    let destination = match (&target, &call.action) {
        (Some((state, _)), _) => Workspace {
            location: state.run.repo.clone(),
            branch: state.run.branch.clone(),
        },
        (None, Action::Start { workspace, prompt }) => {
            let new = own.new_worker(&project, workspace.as_deref(), prompt)?;
            Workspace {
                location: new.repo,
                branch: new.branch,
            }
        }
        _ => return Err(api::not_allowed()),
    };
    let runs = candidates(tx, &memberships).await?;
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
) -> Option<Event> {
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
        .ok()?
}

async fn try_review(
    server: &PgServer,
    runner: &Runner,
    after: i64,
    call: Call,
) -> Result<Vec<Event>> {
    let mut tx = runs::begin(&server.0.pool).await?;
    let request = proposal(&mut tx, runner, after, &call).await?;
    if request.events.len() as i64 != after {
        return replay(&mut tx, &request, after, &call).await;
    }
    let id = request.own.id;
    let reserved = sqlx::query(
        "INSERT INTO project_reviews (run_id, user_seq, call_id, attempt, after_seq) \
         VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(request.user_seq)
    .bind(&call.call_id)
    .bind(runner.attempt)
    .bind(after)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    if reserved.rows_affected() != 1 {
        return Ok(Vec::new());
    }
    let before = snapshot(&mut tx, server, &request, &call).await;
    runs::commit(tx).await?;
    let before = before?;
    let Some(answer) = ask(server, &request, &call, &before).await else {
        return Ok(Vec::new());
    };
    let mut tx = runs::begin(&server.0.pool).await?;
    let current = proposal(&mut tx, runner, after, &call).await?;
    if current != request || snapshot(&mut tx, server, &current, &call).await? != before {
        return Ok(Vec::new());
    }
    let Event::Answered {
        by: Answerer::Reviewer,
        call_id,
        answer: decision,
        ..
    } = &answer
    else {
        return Ok(Vec::new());
    };
    if call_id != &call.call_id {
        return Ok(Vec::new());
    }
    let reply = match decision {
        Answer::Once => {
            super::dispatch(&mut tx, &current.own, Some(current.project), call.action).await?
        }
        Answer::No => String::new(),
        Answer::Always => return Ok(Vec::new()),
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
        return Ok(Vec::new());
    }
    let events = project::reviewed(answer, reply);
    runs::save_review(&mut tx, id, after, &events).await?;
    runs::commit(tx).await?;
    Ok(events)
}

pub(crate) async fn review(
    server: &PgServer,
    runner: &Runner,
    after: i64,
    call: Call,
) -> Result<Vec<Event>> {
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
        Err(_) => Ok(Vec::new()),
        result => result,
    }
}
