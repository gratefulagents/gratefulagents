//! Cloud watches use the run's repository and the current Slack allowlist.

use anyhow::Result;
use api::Server;
pub(super) use slack_kit::pulls::numbers;
use slack_kit::pulls::{PER_POLL, PER_RUN, Poll, link, repository};
use uuid::Uuid;

use super::Slack;

pub(super) async fn remember(slack: &Slack<'_>, run: &api::Run, text: &str) -> Result<()> {
    let Some(repo) = repository(&slack.repos, &run.repo) else {
        return Ok(());
    };
    let numbers = numbers(repo, text);
    if numbers.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO slack_pulls (run_id, number)
         SELECT s.run_id, n FROM slack_runs s JOIN runs r ON r.id = s.run_id
         CROSS JOIN unnest($6::int[]) AS links(n)
         WHERE s.team = $1 AND s.bot = $2 AND s.owner = $3 AND s.run_id = $4 AND r.repo = $5
           AND NOT EXISTS (SELECT 1 FROM slack_pulls WHERE run_id = $4 AND number = n)
         LIMIT (SELECT greatest(0, $7 - count(*)) FROM slack_pulls WHERE run_id = $4)
         ON CONFLICT DO NOTHING",
    )
    .bind(&slack.team)
    .bind(&slack.bot_id)
    .bind(&slack.owner)
    .bind(Uuid::parse_str(&run.id)?)
    .bind(&run.repo)
    .bind(numbers)
    .bind(PER_RUN as i64)
    .execute(&slack.server.0.pool)
    .await?;
    Ok(())
}

pub(super) async fn summary(slack: &Slack<'_>, run: Uuid) -> Result<String> {
    let rows: Vec<(String, i32, String)> = sqlx::query_as(
        "SELECT r.repo, p.number,
                CASE WHEN p.polled_at IS NULL THEN 'not checked yet'
                     WHEN p.summary IN ('closed', 'merged') OR p.polled_at > now() - INTERVAL '5 minutes'
                     THEN p.summary ELSE 'status unavailable' END
         FROM slack_pulls p JOIN slack_runs s USING (run_id) JOIN runs r ON r.id = p.run_id
         WHERE s.team = $1 AND s.bot = $2 AND s.owner = $3 AND p.run_id = $4
           AND p.expires_at > now() ORDER BY p.number",
    )
    .bind(&slack.team)
    .bind(&slack.bot_id)
    .bind(&slack.owner)
    .bind(run)
    .fetch_all(&slack.server.0.pool)
    .await?;
    let mut text = String::new();
    for (url, number, status) in rows {
        if let Some(repo) = repository(&slack.repos, &url) {
            text.push_str(&format!("\n• {} — {status}", link(repo, number)));
        }
    }
    Ok(text)
}

#[derive(sqlx::FromRow)]
struct Watch {
    run_id: Uuid,
    repo: String,
    number: i32,
    sent_state: Option<String>,
    sent_checks: Option<String>,
}

pub(super) async fn poll(slack: &Slack<'_>) -> Result<()> {
    let pool = &slack.server.0.pool;
    sqlx::query(
        "DELETE FROM slack_pulls p USING slack_runs s WHERE s.run_id = p.run_id
         AND s.team = $1 AND s.bot = $2 AND s.owner = $3 AND p.expires_at <= now()",
    )
    .bind(&slack.team)
    .bind(&slack.bot_id)
    .bind(&slack.owner)
    .execute(pool)
    .await?;

    // Oldest observation first, including failed attempts. A closed PR may
    // reopen; a merged one won't. Keep most of the token's budget for runs.
    let watches: Vec<Watch> = sqlx::query_as(
        "SELECT p.run_id, r.repo, p.number, p.sent_state, p.sent_checks
         FROM slack_pulls p JOIN slack_runs s USING (run_id) JOIN runs r ON r.id = p.run_id
         WHERE s.team = $1 AND s.bot = $2 AND s.owner = $3 AND p.expires_at > now()
           AND p.sent_state IS DISTINCT FROM 'merged'
           AND (p.sent_state IS DISTINCT FROM 'closed' OR p.polled_at < now() - INTERVAL '15 minutes')
         ORDER BY p.polled_at NULLS FIRST, p.expires_at LIMIT $4",
    )
    .bind(&slack.team)
    .bind(&slack.bot_id)
    .bind(&slack.owner)
    .bind(PER_POLL)
    .fetch_all(pool)
    .await?;
    if watches.is_empty() {
        return Ok(());
    }
    let Some(github) = slack.server.github_token().await? else {
        return Ok(());
    };
    let Some(mut poll) = Poll::start(&slack.web, &github)? else {
        return Ok(());
    };
    for watch in watches {
        if poll.done() {
            break;
        }
        let update = poll
            .observe(
                repository(&slack.repos, &watch.repo),
                watch.number,
                watch.sent_state.as_deref(),
                watch.sent_checks.as_deref(),
                async |text| slack.dm(text).await,
            )
            .await;
        sqlx::query(
            "UPDATE slack_pulls p SET polled_at = now(), summary = $6,
                    sent_state = coalesce($7, p.sent_state), sent_checks = coalesce($8, p.sent_checks)
             FROM slack_runs s WHERE s.run_id = p.run_id AND s.team = $1 AND s.bot = $2
               AND s.owner = $3 AND p.run_id = $4 AND p.number = $5",
        )
        .bind(&slack.team)
        .bind(&slack.bot_id)
        .bind(&slack.owner)
        .bind(watch.run_id)
        .bind(watch.number)
        .bind(update.summary)
        .bind(update.sent_state)
        .bind(update.sent_checks)
        .execute(pool)
        .await?;
    }
    if poll.changed {
        let _ = slack.home().await;
    }
    poll.finish()
}
