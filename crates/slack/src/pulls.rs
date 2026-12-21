//! Pull requests the agent linked in its final replies. Only the owner gets
//! notices, never the thread, the run's events or the agent.

use std::time::{Duration, Instant};

use anyhow::Result;
use runner_core::github::{API, GitHub, SITE};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::{Web, sensitive};

pub const PER_RUN: usize = 5;
pub const PER_POLL: i64 = 8;

/// Use the full name from Slack's validated allowlist, never a short name
/// or an address supplied by the agent. The list can change between polls.
pub fn repository<'a>(allowed: &'a [String], url: &str) -> Option<&'a str> {
    let url = api::repository(url);
    let name = url.strip_prefix(SITE)?.strip_prefix('/')?;
    allowed
        .iter()
        .find(|repo| repo.eq_ignore_ascii_case(name))
        .map(String::as_str)
}

pub fn numbers(repo: &str, text: &str) -> Vec<i32> {
    let mut numbers = Vec::new();
    if !crate::repository(repo) || sensitive(repo) {
        return numbers;
    }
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

pub fn link(repo: &str, number: i32) -> String {
    format!("<{SITE}/{repo}/pull/{number}|{repo}#{number}>")
}

/// Persist the observation, but only replace non-null delivery markers.
pub struct Update {
    pub summary: String,
    pub sent_state: Option<&'static str>,
    pub sent_checks: Option<String>,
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

/// One bounded pass over the oldest watches in an installation.
pub struct Poll<'a> {
    http: reqwest::Client,
    base: &'a str,
    token: &'a str,
    start: Instant,
    stop: bool,
    failed: bool,
    pub changed: bool,
}

impl<'a> Poll<'a> {
    pub fn start(_web: &Web, github: &'a GitHub) -> Result<Option<Self>> {
        // A Slack fixture must neither contact GitHub nor receive its token.
        #[cfg(any(test, feature = "testing"))]
        if _web.base != crate::web::API {
            return Ok(None);
        }
        if github.site != SITE || github.token.trim().is_empty() {
            return Ok(None);
        }
        Self::new(&github.token, API).map(Some)
    }

    fn new(token: &'a str, base: &'a str) -> Result<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("gratefulagents")
            .timeout(Duration::from_secs(5))
            .build()?;
        Ok(Self {
            http,
            base,
            token,
            start: Instant::now(),
            stop: false,
            failed: false,
            changed: false,
        })
    }

    pub fn done(&self) -> bool {
        self.stop || self.start.elapsed() >= Duration::from_secs(30)
    }

    /// `repo` must come from the current allowlist or checkout, never the reply.
    /// Record even a failed lookup so it doesn't starve the rest of the queue.
    pub async fn observe(
        &mut self,
        repo: Option<&str>,
        number: i32,
        sent_state: Option<&str>,
        sent_checks: Option<&str>,
        dm: impl AsyncFnOnce(&str) -> Result<()>,
    ) -> Update {
        let seen = match repo {
            Some(name) if crate::repository(name) && !sensitive(name) && number > 0 => {
                self.read(name, number).await.unwrap_or_default()
            }
            _ => Seen::default(),
        };
        // Send before recording. A crash between the two may repeat a DM, but
        // a failed delivery will be tried again.
        let mut delivered = true;
        if let (Some(name), Some(text)) = (repo, seen.notice(sent_state, sent_checks)) {
            self.changed = true;
            delivered = dm(&format!("{} — {text}", link(name, number)))
                .await
                .is_ok();
            self.failed |= !delivered;
        }
        Update {
            summary: seen.summary(),
            sent_state: seen.state.filter(|_| delivered),
            sent_checks: seen.result.filter(|_| delivered),
        }
    }

    pub fn finish(self) -> Result<()> {
        anyhow::ensure!(!self.failed, "Could not send a pull request notification.");
        Ok(())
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

    #[test]
    fn a_fake_listener_cannot_poll_real_github() {
        let mut web = Web::new("xapp-fake".into(), "xoxb-fake".into(), None).unwrap();
        web.base = "http://127.0.0.1:1234".into();
        let github = GitHub {
            token: "made-up".into(),
            login: "tester".into(),
            id: 1,
            site: SITE.into(),
        };
        assert!(Poll::start(&web, &github).unwrap().is_none());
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
        let (sent, calls) = std::sync::mpsc::channel();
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
        let mut api = Poll::new("made-up", &url).unwrap();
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
        let failed = api
            .observe(Some("acme/web"), 2, None, None, async |text| {
                assert_eq!(
                    text,
                    "<https://github.com/acme/web/pull/2|acme/web#2> — open"
                );
                anyhow::bail!("DM unavailable")
            })
            .await;
        assert_eq!(failed.summary, fork.summary());
        assert!(failed.sent_state.is_none() && failed.sent_checks.is_none());
        assert!(api.changed);
        assert!(api.read("acme/web", 3).await.is_none());
        assert!(api.finish().is_err());
        server.abort();
        let paths: Vec<_> = calls.try_iter().collect();
        assert_eq!(
            paths,
            [
                "pulls/1".to_owned(),
                format!("commits/{SHA}/check-runs?filter=latest&per_page=100"),
                format!("commits/{SHA}/status?per_page=100"),
                "pulls/1".into(),
                "pulls/2".into(),
                "pulls/2".into(),
                "pulls/3".into(),
            ]
            .map(|path| format!("/repos/acme/web/{path}"))
        );
    }
}
