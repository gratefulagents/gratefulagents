//! Pull requests the agent linked in its final replies. Only the owner gets
//! notices, never the thread, the run's events or the agent.

use std::time::{Duration, Instant};

use anyhow::Result;
use api::Server;
use runner_core::github::SITE;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use uuid::Uuid;

use super::Slack;

const PER_RUN: usize = 5;

/// Use the full name from Slack's validated allowlist, never a short name
/// or an address supplied by the agent. The list can change between polls.
fn repository<'a>(allowed: &'a [String], url: &str) -> Option<&'a str> {
    let url = api::repository(url);
    let name = url.strip_prefix(SITE)?.strip_prefix('/')?;
    allowed
        .iter()
        .find(|repo| repo.eq_ignore_ascii_case(name))
        .map(String::as_str)
}

pub(super) fn numbers(repo: &str, text: &str) -> Vec<i32> {
    let mut numbers = Vec::new();
    let url = format!("{SITE}/{repo}");
    // Accept prose, Markdown destinations and autolinks, not a matching
    // substring of another URL. In particular never keep a query or fragment.
    for word in text.split_whitespace() {
        let word = word.rsplit_once("](").map_or(word, |(_, target)| target);
        let word = word
            .trim_start_matches(['(', '<', '[', '`', '*', '\'', '"'])
            .trim_end_matches(|c| ".,;:!)]>`*'\"".contains(c));
        let Some((base, n)) = word.rsplit_once("/pull/") else {
            continue;
        };
        if base.eq_ignore_ascii_case(&url)
            && matches!(n.as_bytes(), [b'1'..=b'9', ..])
            && let Ok(number) = n.parse::<i32>()
            && !numbers.contains(&number)
        {
            numbers.push(number);
            if numbers.len() == PER_RUN {
                break;
            }
        }
    }
    numbers
}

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

fn link(repo: &str, number: i32) -> String {
    format!("<{SITE}/{repo}/pull/{number}|{repo}#{number}>")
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
         ORDER BY p.polled_at NULLS FIRST, p.expires_at LIMIT 8",
    )
    .bind(&slack.team)
    .bind(&slack.bot_id)
    .bind(&slack.owner)
    .fetch_all(pool)
    .await?;
    if watches.is_empty() {
        return Ok(());
    }
    let Some(github) = slack.server.github_token().await? else {
        return Ok(());
    };
    let mut api = GitHub::new(&github.token)?;
    let start = Instant::now();
    let mut failed = false;
    let mut changed = false;
    for watch in watches {
        if api.stop || start.elapsed() >= Duration::from_secs(30) {
            break;
        }
        let repo = repository(&slack.repos, &watch.repo);
        let seen = match repo {
            Some(name) => api.read(name, watch.number).await.unwrap_or_default(),
            None => Seen::default(),
        };
        let notice = seen.notice(watch.sent_state.as_deref(), watch.sent_checks.as_deref());
        changed |= notice.is_some();
        let delivered = match (repo, notice) {
            (Some(name), Some(text)) => slack
                .dm(&format!("{} — {text}", link(name, watch.number)))
                .await
                .is_ok(),
            _ => true,
        };
        failed |= !delivered;
        // The leader sends before recording. A crash between the two may
        // repeat a DM, but a failed delivery will be tried again.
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
        .bind(seen.summary())
        .bind(seen.state.filter(|_| delivered))
        .bind(seen.result.filter(|_| delivered))
        .execute(pool)
        .await?;
    }
    if changed {
        let _ = slack.home().await;
    }
    anyhow::ensure!(!failed, "Could not send a pull request notification.");
    Ok(())
}

#[derive(Default)]
struct Seen {
    state: Option<&'static str>,
    checks: Option<String>,
    // Only a completed verdict, keyed by the full SHA.
    result: Option<String>,
}

impl Seen {
    fn summary(&self) -> String {
        let state = self.state.unwrap_or("status unavailable");
        match &self.checks {
            Some(checks) => format!("{state}, {checks}"),
            None => state.into(),
        }
    }

    fn notice(&self, state: Option<&str>, result: Option<&str>) -> Option<String> {
        let current = self.state?;
        let finished = self.result.is_some() && self.result.as_deref() != result;
        match (self.state != state, finished) {
            (true, true) => Some(self.summary()),
            (true, false) => Some(current.into()),
            (false, true) => self.checks.clone(),
            (false, false) => None,
        }
    }
}

struct GitHub<'a> {
    http: reqwest::Client,
    base: &'a str,
    token: &'a str,
    stop: bool,
}

impl<'a> GitHub<'a> {
    fn new(token: &'a str) -> Result<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("grateful")
            .timeout(Duration::from_secs(5))
            .build()?;
        Ok(Self {
            http,
            base: crate::GITHUB,
            token,
            stop: false,
        })
    }

    /// Never follow a URL in a response, or relay a body or error to Slack or
    /// logs. One full page or no verdict, even if the first page is green.
    async fn get<T: DeserializeOwned>(&mut self, path: &str) -> Option<T> {
        if self.stop {
            return None;
        }
        let mut response = self
            .http
            .get(format!("{}/repos/{path}", self.base))
            .bearer_auth(self.token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2026-03-10")
            .send()
            .await
            .ok()?;
        let headers = response.headers();
        self.stop = matches!(response.status().as_u16(), 401 | 429)
            || headers.contains_key("retry-after")
            || headers
                .get("x-ratelimit-remaining")
                .is_some_and(|n| n == "0");
        if response.status() != 200 || headers.contains_key("link") {
            return None;
        }
        let mut bytes = Vec::new();
        while let Some(part) = response.chunk().await.ok()? {
            if bytes.len() + part.len() > 4 * 1024 * 1024 {
                return None;
            }
            bytes.extend_from_slice(&part);
        }
        serde_json::from_slice(&bytes).ok()
    }

    async fn read(&mut self, repo: &str, number: i32) -> Option<Seen> {
        let path = format!("{repo}/pulls/{number}");
        let pull: Pull = self.get(&path).await?;
        if !pull
            .html_url
            .eq_ignore_ascii_case(&format!("{SITE}/{repo}/pull/{number}"))
        {
            return None;
        }
        let state = match (pull.state.as_str(), pull.merged, pull.draft) {
            ("closed", true, _) => "merged",
            ("closed", false, _) => "closed",
            ("open", false, true) => "draft",
            ("open", false, false) => "open",
            _ => return None,
        };
        let mut seen = Seen {
            state: Some(state),
            ..Seen::default()
        };
        if pull.state == "closed" {
            return Some(seen);
        }

        // A fork's checks need not be visible in the base repository. Never
        // spend the user's credential on a different repository to find out.
        let sha = &pull.head.sha;
        let same = pull
            .head
            .repo
            .as_ref()
            .is_some_and(|head| head.full_name.eq_ignore_ascii_case(repo));
        let checks = if same && sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            self.checks(repo, sha).await
        } else {
            None
        };
        seen.checks = Some(match checks {
            Some(result @ ("passed" | "failed")) => {
                // Someone may have pushed while the two requests were in flight.
                if self.get::<Pull>(&path).await? != pull {
                    return None;
                }
                seen.result = Some(format!("{sha}:{result}"));
                format!("checks {result} on `{}`", &sha[..8])
            }
            Some("pending") => "checks pending".into(),
            Some("none") => "no checks".into(),
            Some("neutral") => "checks skipped or neutral".into(),
            _ => "checks unavailable".into(),
        });
        Some(seen)
    }

    async fn checks(&mut self, repo: &str, sha: &str) -> Option<&'static str> {
        let path = format!("{repo}/commits/{sha}");
        let runs = self
            .get(&format!("{path}/check-runs?filter=latest&per_page=100"))
            .await?;
        let statuses = self.get(&format!("{path}/status?per_page=100")).await?;
        verdict(sha, runs, statuses)
    }
}

#[derive(Deserialize, PartialEq)]
struct Pull {
    html_url: String,
    state: String,
    merged: bool,
    draft: bool,
    head: Head,
}

#[derive(Deserialize, PartialEq)]
struct Head {
    sha: String,
    repo: Option<Repo>,
}

#[derive(Deserialize, PartialEq)]
struct Repo {
    full_name: String,
}

#[derive(Deserialize)]
struct Runs {
    total_count: usize,
    check_runs: Vec<Check>,
}

#[derive(Deserialize)]
struct Check {
    head_sha: String,
    status: String,
    conclusion: Option<String>,
}

#[derive(Deserialize)]
struct Statuses {
    sha: String,
    total_count: usize,
    state: String,
    statuses: Vec<Status>,
}

#[derive(Deserialize)]
struct Status {
    state: String,
}

fn verdict(sha: &str, runs: Runs, statuses: Statuses) -> Option<&'static str> {
    if statuses.sha != sha
        || runs.check_runs.iter().any(|r| r.head_sha != sha)
        || runs.total_count != runs.check_runs.len()
        || statuses.total_count != statuses.statuses.len()
    {
        return None;
    }
    // GitHub's combined state is pending for zero contexts, and failure can
    // mask an unfinished context. Check every one before announcing either.
    let mut passed = false;
    let mut failed = false;
    for status in statuses.statuses {
        match status.state.as_str() {
            "success" => passed = true,
            "failure" | "error" => failed = true,
            "pending" => return Some("pending"),
            _ => return None,
        }
    }
    let combined = if failed {
        "failure"
    } else if passed {
        "success"
    } else {
        "pending"
    };
    if statuses.state != combined {
        return None;
    }
    for run in runs.check_runs {
        if run.status != "completed" {
            return Some("pending");
        }
        match run.conclusion.as_deref()? {
            "success" => passed = true,
            "failure" | "cancelled" | "timed_out" | "action_required" | "startup_failure"
            | "stale" => failed = true,
            "skipped" | "neutral" => (),
            _ => return None,
        }
    }
    Some(if failed {
        "failed"
    } else if passed {
        "passed"
    } else if runs.total_count == 0 {
        "none"
    } else {
        "neutral"
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::http::{HeaderMap, Uri};
    use axum::response::{IntoResponse, Redirect};
    use axum::routing::get;
    use serde_json::json;

    #[test]
    fn only_exact_links_to_the_runs_repository() {
        let allowed = ["acme/my.repo".into(), "acme/other".into()];
        let repo = repository(&allowed, "https://GitHub.com/Acme/my.repo.git/").unwrap();
        assert!(repository(&allowed, "https://github.com/other/my.repo").is_none());
        let text = "[PR 12](https://github.com/acme/my.repo/pull/12). \
                    <https://github.com/Acme/my.repo/pull/12> https://github.com/acme/my.repo/pull/13!";
        assert_eq!(numbers(repo, text), [12, 13]);
        for other in [
            "https://github.com.evil",
            "http://github.com",
            "https://user@github.com",
            "https://github.com:443",
            "https://github.com/other/..",
            "https://example.com/?https://github.com",
        ] {
            let url = format!("{other}/acme/my.repo");
            assert!(repository(&allowed, &url).is_none());
            assert!(numbers(repo, &format!("{url}/pull/12")).is_empty());
        }
        for path in [
            "other/my.repo/pull/1",
            "acme/other/pull/2",
            "acme/my.repo/issues/1",
        ] {
            assert!(numbers(repo, &format!("{SITE}/{path}")).is_empty());
        }
        let pull = format!("{SITE}/{repo}/pull/");
        for bad in [
            "",
            "0",
            "-1",
            "+1",
            "01",
            "1234567890123",
            "12/files",
            "12?a=b",
            "12#c",
            "12a",
            "12(x)",
        ] {
            assert!(numbers(repo, &format!("{pull}{bad}")).is_empty(), "{bad}");
        }
        let many = format!("{pull}1 {pull}2 {pull}3 {pull}4 {pull}5 {pull}6");
        assert_eq!(numbers(repo, &many).len(), PER_RUN);
    }

    const SHA: &str = "abcdef0123456789abcdef0123456789abcdef01";

    fn runs(conclusions: &[&str]) -> Runs {
        Runs {
            total_count: conclusions.len(),
            check_runs: conclusions
                .iter()
                .map(|&result| Check {
                    head_sha: SHA.into(),
                    status: "completed".into(),
                    conclusion: Some(result.into()),
                })
                .collect(),
        }
    }

    fn statuses(combined: &str, states: &[&str]) -> Statuses {
        Statuses {
            sha: SHA.into(),
            state: combined.into(),
            total_count: states.len(),
            statuses: states
                .iter()
                .map(|&state| Status {
                    state: state.into(),
                })
                .collect(),
        }
    }

    #[test]
    fn wait_for_every_check_and_context_even_when_one_failed() {
        let empty = || statuses("pending", &[]);
        let green = || statuses("success", &["success"]);
        assert_eq!(verdict(SHA, runs(&[]), empty()), Some("none"));
        assert_eq!(
            verdict(SHA, runs(&["neutral", "skipped"]), empty()),
            Some("neutral")
        );
        assert_eq!(
            verdict(SHA, runs(&["success", "skipped"]), empty()),
            Some("passed")
        );
        assert_eq!(verdict(SHA, runs(&[]), green()), Some("passed"));
        assert_eq!(verdict(SHA, runs(&["cancelled"]), green()), Some("failed"));
        let red =
            |contexts: &[&str]| verdict(SHA, runs(&["success"]), statuses("failure", contexts));
        assert_eq!(red(&["error"]), Some("failed"));
        assert_eq!(red(&["failure", "pending"]), Some("pending"));
        let mut running = runs(&["failure", "success"]);
        running.check_runs[1].status = "in_progress".into();
        assert_eq!(verdict(SHA, running, green()), Some("pending"));
    }

    #[test]
    fn stale_missing_truncated_or_inconsistent_answers_have_no_verdict() {
        let checks = || runs(&["success"]);
        let green = || statuses("success", &["success"]);
        let mut stale = checks();
        stale.check_runs[0].head_sha = "old".into();
        assert_eq!(verdict(SHA, stale, green()), None);
        let mut incomplete = checks();
        incomplete.check_runs[0].conclusion = None;
        assert_eq!(verdict(SHA, incomplete, green()), None);
        let mut short = checks();
        short.total_count += 1;
        assert_eq!(verdict(SHA, short, green()), None);
        let mut short = green();
        short.total_count += 1;
        assert_eq!(verdict(SHA, checks(), short), None);
        let mut old = green();
        old.sha = "old".into();
        assert_eq!(verdict(SHA, checks(), old), None);
        assert_eq!(
            verdict(SHA, checks(), statuses("failure", &["success"])),
            None
        );
        assert_eq!(verdict(SHA, runs(&["new_conclusion"]), green()), None);
    }

    #[tokio::test]
    async fn only_the_same_head_gets_a_verdict_and_only_changes_get_a_notice() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (sent, mut calls) = tokio::sync::mpsc::unbounded_channel();
        let fake = Router::new().fallback(get(move |uri: Uri, headers: HeaderMap| {
            sent.send(uri.to_string()).unwrap();
            async move {
                assert!(headers["authorization"] == "Bearer made-up");
                let path = uri.path().strip_prefix("/repos/acme/web/").unwrap();
                let body = match path {
                    "pulls/3" => {
                        return Redirect::temporary("/repos/acme/web/pulls/1").into_response();
                    }
                    "pulls/1" | "pulls/2" => {
                        let head = if path == "pulls/1" {
                            "Acme/Web"
                        } else {
                            "other/web"
                        };
                        let number = path.strip_prefix("pulls/").unwrap();
                        json!({
                            "html_url": format!("{SITE}/Acme/Web/pull/{number}"),
                            "state": "open", "merged": false, "draft": false,
                            "title": "<!here> made-up",
                            "head": {"sha": SHA, "repo": {"full_name": head}}
                        })
                    }
                    _ if path.ends_with("/check-runs") => json!({"total_count": 1, "check_runs": [
                        {"head_sha": SHA, "status": "completed", "conclusion": "success"}]}),
                    _ => json!({"sha": SHA, "state": "pending", "total_count": 0, "statuses": []}),
                };
                body.to_string().into_response()
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, fake).await });
        let mut api = GitHub::new("made-up").unwrap();
        api.base = &url;
        let seen = api.read("acme/web", 1).await.unwrap();
        assert_eq!(seen.summary(), "open, checks passed on `abcdef01`");
        assert_eq!(seen.notice(None, None), Some(seen.summary()));
        let delivered = seen.result.as_deref();
        assert_eq!(seen.notice(Some("open"), delivered), None);
        assert_eq!(
            seen.notice(Some("draft"), delivered).as_deref(),
            Some("open")
        );
        assert_eq!(seen.notice(Some("open"), Some("old:passed")), seen.checks);
        assert_eq!(
            seen.notice(Some("open"), Some(&format!("{SHA}:failed"))),
            seen.checks
        );
        let fork = api.read("acme/web", 2).await.unwrap();
        assert_eq!(fork.summary(), "open, checks unavailable");
        assert_eq!(fork.notice(Some("open"), delivered), None);
        assert!(api.read("acme/web", 3).await.is_none());
        server.abort();
        let paths: Vec<_> = std::iter::from_fn(|| calls.try_recv().ok()).collect();
        assert_eq!(
            paths,
            [
                "pulls/1".to_owned(),
                format!("commits/{SHA}/check-runs?filter=latest&per_page=100"),
                format!("commits/{SHA}/status?per_page=100"),
                "pulls/1".into(),
                "pulls/2".into(),
                "pulls/3".into(),
            ]
            .map(|path| format!("/repos/acme/web/{path}"))
        );
    }
}
