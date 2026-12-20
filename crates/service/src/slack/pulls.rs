//! Only the selected checkout's origin can authorize a GitHub lookup. A run's
//! copy, its reply and the saved watch are not authorities for a repository.

use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use api::{Run, Status};
use runner_core::github::SITE;
use slack_kit::pulls::{PER_POLL, PER_RUN, Poll, link, numbers};
use slack_kit::{repository, sensitive};
use sqlx::SqlitePool;

use super::Local;
use crate::db::now;
use crate::git::{git, text};

const MINUTE: i64 = 60_000;

fn name(url: &str) -> Option<String> {
    let https = crate::https_of(url)?;
    let repo = https.strip_prefix(SITE)?.strip_prefix('/')?;
    if !repository(repo) || sensitive(repo) {
        return None;
    }
    // https_of strips credentials and SSH ports. Check the original too, so
    // neither those nor an ambiguous path can authorize a request.
    let url = url.strip_suffix('/').unwrap_or(url);
    let url = url.strip_suffix(".git").unwrap_or(url);
    (url.eq_ignore_ascii_case(&https)
        || url.eq_ignore_ascii_case(&format!("git@github.com:{repo}"))
        || url.eq_ignore_ascii_case(&format!("ssh://git@github.com/{repo}")))
    .then(|| repo.to_owned())
}

async fn origin(folder: &Path) -> Option<String> {
    // Don't let Git walk up to a parent checkout if this one went away.
    let root = text(git(folder).args(["rev-parse", "--show-toplevel"]))
        .await
        .ok()?;
    if Path::new(&root) != folder || folder.canonicalize().ok()? != folder {
        return None;
    }
    // Reject multiple URLs and rewrites to a different repository. Never
    // propagate Git's output or errors: either could contain credentials.
    let raw = text(git(folder).args(["config", "--local", "--get-all", "remote.origin.url"]))
        .await
        .ok()?;
    let repo = name(&raw)?;
    let effective = text(git(folder).args(["remote", "get-url", "--all", "origin"]))
        .await
        .ok()?;
    repo.eq_ignore_ascii_case(&name(&effective)?)
        .then_some(repo)
}

async fn save(pool: &SqlitePool, key: &str, id: &str, repo: &str, text: &str) -> Result<()> {
    let numbers = numbers(repo, text);
    if numbers.is_empty() {
        return Ok(());
    }
    let expires = now() + 14 * 24 * 60 * MINUTE;
    let mut tx = pool.begin().await?;
    for number in numbers {
        sqlx::query(
            "INSERT INTO slack_pulls (run_id, repo, number, expires_at)
             SELECT s.run_id, ?, ?, ? FROM slack_runs s
             WHERE s.installation=? AND s.run_id=?
               AND (SELECT count(*) FROM slack_pulls p WHERE p.run_id=s.run_id) < ?
             ON CONFLICT DO NOTHING",
        )
        .bind(repo)
        .bind(number)
        .bind(expires)
        .bind(key)
        .bind(id)
        .bind(PER_RUN as i64)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Watch {
    run_id: String,
    repo: String,
    number: i32,
    sent_state: Option<String>,
    sent_checks: Option<String>,
}

impl Local {
    pub(super) async fn pull_repo(&self, id: &str, alias: Option<&str>) -> Result<Option<String>> {
        let Some(link) = self.link(id).await? else {
            return Ok(None);
        };
        let Ok(run) = self.checked(&link).await else {
            return Ok(None);
        };
        if run.id != id || run.status == Status::Moved || alias.is_some_and(|a| a != run.repo) {
            return Ok(None);
        }
        let Some(folder) = self.folder(&run.repo) else {
            return Ok(None);
        };
        Ok(tokio::time::timeout(Duration::from_secs(5), origin(folder))
            .await
            .ok()
            .flatten())
    }

    pub(super) async fn remember(&self, run: &Run, text: &str) -> Result<()> {
        if let Some(repo) = self.pull_repo(&run.id, Some(&run.repo)).await? {
            save(self.pool(), &self.key, &run.id, &repo, text).await?;
        }
        Ok(())
    }

    pub(super) async fn summary(&self, id: &str) -> Result<String> {
        let at = now();
        let rows: Vec<(String, i32, String)> = sqlx::query_as(
            "SELECT p.repo, p.number,
                    CASE WHEN p.polled_at IS NULL THEN 'not checked yet'
                         WHEN p.summary IN ('closed', 'merged') OR p.polled_at > ?
                         THEN p.summary ELSE 'status unavailable' END
             FROM slack_pulls p JOIN slack_runs s USING (run_id)
             WHERE s.installation=? AND p.run_id=? AND p.expires_at > ? ORDER BY p.number",
        )
        .bind(at - 5 * MINUTE)
        .bind(&self.key)
        .bind(id)
        .bind(at)
        .fetch_all(self.pool())
        .await?;
        let mut text = String::new();
        if !rows.is_empty()
            && let Some(repo) = self.pull_repo(id, None).await?
        {
            for (saved, number, status) in rows {
                if repo.eq_ignore_ascii_case(&saved) {
                    text.push_str(&format!("\n• {} — {status}", link(&repo, number)));
                }
            }
        }
        Ok(text)
    }

    pub(super) async fn poll_pulls(&self) -> Result<()> {
        let at = now();
        sqlx::query(
            "DELETE FROM slack_pulls WHERE expires_at <= ?
             AND run_id IN (SELECT run_id FROM slack_runs WHERE installation=?)",
        )
        .bind(at)
        .bind(&self.key)
        .execute(self.pool())
        .await?;

        let watches: Vec<Watch> = sqlx::query_as(
            "SELECT p.run_id, p.repo, p.number, p.sent_state, p.sent_checks
             FROM slack_pulls p JOIN slack_runs s USING (run_id)
             WHERE s.installation=? AND p.expires_at > ? AND p.sent_state IS NOT 'merged'
               AND (p.sent_state IS NOT 'closed' OR p.polled_at < ?)
             ORDER BY p.polled_at, p.expires_at LIMIT ?",
        )
        .bind(&self.key)
        .bind(at)
        .bind(at - 15 * MINUTE)
        .bind(PER_POLL)
        .fetch_all(self.pool())
        .await?;
        if watches.is_empty() {
            return Ok(());
        }
        // Keep links on Home even when this Mac has no GitHub sign-in.
        let Some(github) = self.github().await else {
            return Ok(());
        };
        let Some(mut poll) = Poll::start(&self.web, &github)? else {
            return Ok(());
        };
        for watch in watches {
            if poll.done() {
                break;
            }
            let repo = self
                .pull_repo(&watch.run_id, None)
                .await?
                .filter(|name| name.eq_ignore_ascii_case(&watch.repo));
            let update = poll
                .observe(
                    repo.as_deref(),
                    watch.number,
                    watch.sent_state.as_deref(),
                    watch.sent_checks.as_deref(),
                    async |text| self.dm(text).await,
                )
                .await;
            sqlx::query(
                "UPDATE slack_pulls SET polled_at=?, summary=?,
                        sent_state=coalesce(?, sent_state), sent_checks=coalesce(?, sent_checks)
                 WHERE run_id=? AND repo=? AND number=?
                   AND run_id IN (SELECT run_id FROM slack_runs WHERE installation=?)",
            )
            .bind(now())
            .bind(update.summary)
            .bind(update.sent_state)
            .bind(update.sent_checks)
            .bind(&watch.run_id)
            .bind(&watch.repo)
            .bind(watch.number)
            .bind(&self.key)
            .execute(self.pool())
            .await?;
        }
        if poll.changed {
            let _ = self.home().await;
        }
        poll.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unambiguous_github_origins_without_credentials() {
        for url in [
            "https://GitHub.com/Team/web.rs.git/",
            "ssh://git@github.com/Team/web.rs",
            "git@github.com:Team/web.rs.git",
        ] {
            assert_eq!(name(url).as_deref(), Some("Team/web.rs"));
        }
        for url in [
            "https://token@github.com/team/web",
            "https://git:password@github.com/team/web",
            "ssh://token@github.com/team/web",
            "ssh://git@github.com:2222/team/web",
            "git@elsewhere:git@github.com:team/web",
            "http://github.com/team/web",
            "https://github.com.example.org/team/web",
            "https://github.com/team/web?token=secret",
            "https://github.com/team/web.git.git",
            "https://github.com/team/../other/web",
            "https://github.com/team/web\nhttps://github.com/other/web",
        ] {
            assert!(name(url).is_none());
        }
    }

    #[tokio::test]
    async fn only_the_selected_root_and_its_single_origin_count() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        text(git(&root).args(["init", "--quiet"])).await?;
        let remote = "https://github.com/acme/web.git";
        text(git(&root).args(["remote", "add", "upstream", remote])).await?;
        assert!(origin(&root).await.is_none());
        text(git(&root).args(["remote", "add", "origin", remote])).await?;
        assert_eq!(origin(&root).await.as_deref(), Some("acme/web"));
        let child = root.join("web");
        std::fs::create_dir(&child)?;
        assert!(origin(&child).await.is_none());
        text(git(&root).args([
            "config",
            "--add",
            "remote.origin.url",
            "git@github.com:other/web",
        ]))
        .await?;
        assert!(origin(&root).await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn links_need_no_token_and_are_scoped_capped_and_idempotent() -> Result<()> {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await?;
        sqlx::raw_sql(concat!(
            "CREATE TABLE slack_runs (run_id TEXT PRIMARY KEY, installation TEXT);",
            "INSERT INTO slack_runs VALUES ('run', 'here');",
            include_str!("../../migrations/0016_slack_pulls.sql")
        ))
        .execute(&pool)
        .await?;
        let first = "https://github.com/acme/web/pull/1 https://github.com/other/web/pull/2";
        save(&pool, "elsewhere", "run", "other/web", first).await?;
        save(&pool, "here", "run", "acme/web", first).await?;
        save(&pool, "here", "run", "Acme/Web", first).await?;
        for n in 3..=7 {
            let next = format!("https://github.com/acme/web/pull/{n}");
            save(&pool, "here", "run", "acme/web", &next).await?;
        }
        let rows: Vec<i32> = sqlx::query_scalar(
            "SELECT number FROM slack_pulls WHERE polled_at IS NULL ORDER BY number",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(rows, [1, 3, 4, 5, 6]);
        Ok(())
    }
}
