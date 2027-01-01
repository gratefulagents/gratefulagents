//! The user's access to GitHub, lent to the agent's commands where nothing
//! else signs them in: in a pod. It is a token the user made for this, best
//! one that reaches only the repositories they chose, because what a
//! repository or a web page talks the agent into could send it anywhere.
//!
//! It is given to commands as variables, so it is never written to the disk,
//! and [`GitHub::hide`] keeps it out of what the model and the user read.
//!
//! [`Api`] is what the app and the server ask GitHub with it themselves.

use std::time::Duration;

use http::HeaderMap;
use http::StatusCode;
use http::header::{AUTHORIZATION, LINK};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Where GitHub is.
pub const SITE: &str = "https://github.com";
/// Where GitHub's API is.
pub const API: &str = "https://api.github.com";

/// An owner and repository name, safe to use as two URL path segments.
pub fn repository(name: &str) -> bool {
    let Some((owner, repo)) = name.split_once('/') else {
        return false;
    };
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'-';
    (1..=39).contains(&owner.len())
        && owner.bytes().all(plain)
        && (1..=100).contains(&repo.len())
        && !matches!(repo, "." | "..")
        && repo.bytes().all(|b| plain(b) || matches!(b, b'.' | b'_'))
}

/// Only a pull request's own page, not a URL that happens to contain one.
pub fn pull_link(url: &str) -> Option<(&str, u64)> {
    let (repo, number) = url
        .strip_prefix(SITE)?
        .strip_prefix('/')?
        .rsplit_once("/pull/")?;
    if !repository(repo) || !matches!(number.as_bytes(), [b'1'..=b'9', ..]) {
        return None;
    }
    Some((repo, number.parse().ok()?))
}

/// How long GitHub has to answer.
const TIME: Duration = Duration::from_secs(15);
/// How many repositories are read at a time, the most GitHub gives.
const PAGE: usize = 100;

/// Answers git with the token, from the variable that holds it.
const HELPER: &str =
    r#"!f() { test "$1" = get && echo username=x-access-token && echo "password=$GH_TOKEN"; }; f"#;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHub {
    pub token: String,
    /// The account it is for, such as `octocat`.
    pub login: String,
    /// The account's number, which its private commit address starts with.
    pub id: i64,
    /// [`SITE`], except in tests.
    pub site: String,
}

impl std::fmt::Debug for GitHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitHub")
            .field("login", &self.login)
            .field("site", &self.site)
            .finish_non_exhaustive()
    }
}

impl GitHub {
    /// The variables that sign `git` and `gh` in. Git sends the token only to
    /// [`GitHub::site`], and commits are the account's, under the address
    /// GitHub gives it in place of its own.
    pub fn variables(&self) -> Vec<(String, String)> {
        let Self {
            login, id, site, ..
        } = self;
        let helper = format!("credential.{site}.helper");
        let instead = format!("url.{site}/.insteadOf");
        let settings = [
            // Before ours, none of any other settings file.
            (helper.clone(), String::new()),
            (helper, HELPER.into()),
            (instead.clone(), "git@github.com:".into()),
            (instead, "ssh://git@github.com/".into()),
            ("user.name".into(), login.clone()),
            (
                "user.email".into(),
                format!("{id}+{login}@users.noreply.github.com"),
            ),
        ];
        let mut variables = vec![
            ("GH_TOKEN".into(), self.token.clone()),
            ("GH_PROMPT_DISABLED".into(), "1".into()),
            ("GH_NO_UPDATE_NOTIFIER".into(), "1".into()),
            ("GIT_TERMINAL_PROMPT".into(), "0".into()),
            ("GIT_CONFIG_COUNT".into(), settings.len().to_string()),
        ];
        for (at, (key, value)) in settings.into_iter().enumerate() {
            variables.push((format!("GIT_CONFIG_KEY_{at}"), key));
            variables.push((format!("GIT_CONFIG_VALUE_{at}"), value));
        }
        variables
    }

    /// Whether it is a fine-grained token, which reaches only what the user
    /// chose for it. Any other reaches all that the account does.
    pub fn limited(&self) -> bool {
        self.token.starts_with("github_pat_")
    }

    /// `text` without the token.
    pub fn hide(&self, text: &str) -> String {
        match self.token.is_empty() {
            true => text.into(),
            false => text.replace(&self.token, "[GitHub token]"),
        }
    }

    /// What the agent is told of it, in a pod, where commands reach GitHub
    /// through the runner, which adds the token and checks every change.
    pub fn instructions(&self) -> String {
        format!(include_str!("prompts/github.md"), self.login)
    }
}

/// A repository the user can choose for a run.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Repo {
    /// Its owner and name, such as `octocat/hello-world`.
    #[serde(rename = "full_name")]
    pub name: String,
    pub private: bool,
    pub default_branch: String,
    /// When it was last pushed to, if ever.
    pub pushed_at: Option<jiff::Timestamp>,
}

/// A pull request to open.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NewPull {
    pub title: String,
    pub body: String,
    /// The branch it is from, and the one it goes into.
    pub head: String,
    pub base: String,
}

/// A pull request, as GitHub has it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Pull {
    pub number: u64,
    /// Its page.
    pub html_url: String,
    pub title: String,
    pub state: PullState,
    #[serde(default)]
    pub draft: bool,
    /// Included when read by number, not when listed by branch.
    #[serde(default)]
    pub merged: bool,
    pub head: PullHead,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PullState {
    Open,
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct PullHead {
    /// The commit it is at.
    pub sha: String,
}

/// How the checks of a commit stand: how many passed and how many are not
/// done yet, and each that failed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Checks {
    pub passed: usize,
    pub failed: Vec<Check>,
    pub running: usize,
}

/// A check that failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    /// Its page on GitHub.
    pub url: Option<String>,
}

/// The files of a repository, folders ending in a slash.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Files {
    pub paths: Vec<String>,
    /// Whether there were more than GitHub gives at once.
    pub cut: bool,
}

/// Why GitHub did not give what was asked for, for the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    /// It does not take the token.
    Refused(String),
    /// It could not be asked, or not now.
    Away(String),
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Refused(why) | Self::Away(why)) = self;
        f.write_str(why)
    }
}

impl std::error::Error for Problem {}

/// GitHub's API.
#[derive(Clone)]
pub struct Api {
    http: reqwest::Client,
    url: String,
}

#[derive(Deserialize)]
struct User {
    login: String,
    id: i64,
}

impl Api {
    /// `url` is [`API`], except in tests.
    pub fn new(url: &str) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            // What is sent holds the token, so it goes nowhere else.
            .redirect(reqwest::redirect::Policy::none())
            // GitHub answers nobody who does not say what they are.
            .user_agent("gratefulagents")
            .timeout(TIME)
            .build()?;
        Ok(Self {
            http,
            url: url.trim_end_matches('/').to_owned(),
        })
    }

    /// The access `token` gives, and when that expires, in seconds since
    /// 1970, if it does.
    pub async fn whose(&self, token: &str) -> Result<(GitHub, Option<i64>), Problem> {
        let (user, headers): (User, _) = self.get("/user", token).await?;
        // It goes into git's settings and the agent's instructions.
        let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        if user.login.is_empty() || !user.login.chars().all(plain) {
            return Err(away("its answer names no account."));
        }
        let github = GitHub {
            token: token.into(),
            login: user.login,
            id: user.id,
            site: SITE.into(),
        };
        Ok((github, expiry(&headers)))
    }

    /// One page of the repositories `token` lists, counted from 1, the last
    /// pushed to first, and whether there are more.
    pub async fn repos(&self, token: &str, page: usize) -> Result<(Vec<Repo>, bool), Problem> {
        let path = format!("/user/repos?sort=pushed&direction=desc&per_page={PAGE}&page={page}");
        let (repos, headers) = self.get(&path, token).await?;
        let links = headers.get_all(LINK).iter();
        let more = links
            .filter_map(|links| links.to_str().ok())
            .any(|links| links.contains("rel=\"next\""));
        Ok((repos, more))
    }

    /// The files and folders of the repository `name`, such as
    /// `octocat/hello-world`, on `branch`, and whether GitHub left some out
    /// of so many. Without a token, a public repository's alone.
    pub async fn files(&self, token: &str, name: &str, branch: &str) -> Result<Files, Problem> {
        #[derive(Deserialize)]
        struct Tree {
            tree: Vec<Entry>,
            #[serde(default)]
            truncated: bool,
        }
        #[derive(Deserialize)]
        struct Entry {
            path: String,
            #[serde(rename = "type")]
            kind: String,
        }
        let path = format!("/repos/{name}/git/trees/{branch}?recursive=1");
        let (tree, _): (Tree, _) = self.get(&path, token).await?;
        let paths = tree
            .tree
            .into_iter()
            .filter_map(|entry| match &*entry.kind {
                "blob" => Some(entry.path),
                "tree" => Some(format!("{}/", entry.path)),
                // A submodule, whose files are elsewhere.
                _ => None,
            });
        Ok(Files {
            paths: paths.collect(),
            cut: tree.truncated,
        })
    }

    /// Open a pull request on the repository `name` from its branch `head`
    /// into `base`.
    pub async fn open_pull(&self, token: &str, name: &str, new: &NewPull) -> Result<Pull, Problem> {
        let path = format!("/repos/{name}/pulls");
        let body = serde_json::to_value(new).map_err(|_| away("the request could not be made."))?;
        let (pull, _) = self
            .send(http::Method::POST, &path, token, Some(body))
            .await?;
        Ok(pull)
    }

    /// The open pull request on the repository `name` from the branch `head`
    /// of `owner`, if there is one.
    pub async fn pull_from(
        &self,
        token: &str,
        name: &str,
        owner: &str,
        head: &str,
    ) -> Result<Option<Pull>, Problem> {
        let path = format!("/repos/{name}/pulls?state=open&head={owner}:{head}");
        let (pulls, _): (Vec<Pull>, _) = self.get(&path, token).await?;
        Ok(pulls.into_iter().next())
    }

    /// A particular pull request, even after a merge or branch deletion.
    pub async fn pull(&self, token: &str, name: &str, number: u64) -> Result<Pull, Problem> {
        if !repository(name) || number == 0 {
            return Err(away("not a pull request address."));
        }
        let path = format!("/repos/{name}/pulls/{number}");
        let (pull, _): (Pull, _) = self.get(&path, token).await?;
        if pull.number != number
            || !pull
                .html_url
                .eq_ignore_ascii_case(&format!("{SITE}/{name}/pull/{number}"))
        {
            return Err(away("its answer names another pull request."));
        }
        Ok(pull)
    }

    /// How the checks of the commit `sha` on the repository `name` stand.
    pub async fn checks(&self, token: &str, name: &str, sha: &str) -> Result<Checks, Problem> {
        #[derive(Deserialize)]
        struct Runs {
            check_runs: Vec<Run>,
        }
        #[derive(Deserialize)]
        struct Run {
            #[serde(default)]
            name: String,
            html_url: Option<String>,
            status: String,
            conclusion: Option<String>,
        }
        let path = format!("/repos/{name}/commits/{sha}/check-runs?per_page=100");
        let (runs, _): (Runs, _) = self.get(&path, token).await?;
        let mut checks = Checks::default();
        for run in runs.check_runs {
            match (run.status.as_str(), run.conclusion.as_deref()) {
                ("completed", Some("success" | "neutral" | "skipped")) => checks.passed += 1,
                ("completed", _) => checks.failed.push(Check {
                    name: crate::words::quoted(&crate::tools::visible(&run.name)),
                    // It opens in the user's browser, so never another site.
                    url: run
                        .html_url
                        .filter(|url| url.starts_with(&format!("{SITE}/"))),
                }),
                _ => checks.running += 1,
            }
        }
        Ok(checks)
    }

    async fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        token: &str,
    ) -> Result<(T, HeaderMap), Problem> {
        self.send(http::Method::GET, path, token, None).await
    }

    async fn send<T: DeserializeOwned>(
        &self,
        method: http::Method,
        path: &str,
        token: &str,
        body: Option<serde_json::Value>,
    ) -> Result<(T, HeaderMap), Problem> {
        let mut request = self.http.request(method, format!("{}{path}", self.url));
        if let Some(body) = body {
            request = request
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(body.to_string());
        }
        if !token.is_empty() {
            request = request.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        let reply = request
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .map_err(|error| away(&cause(&error)))?;
        let limited = || {
            let left = reply.headers().get("x-ratelimit-remaining");
            left.is_some_and(|left| left == "0") || reply.headers().contains_key("retry-after")
        };
        match reply.status() {
            status if status.is_success() => {}
            StatusCode::UNAUTHORIZED => {
                return Err(Problem::Refused(
                    "GitHub does not accept this token. Check that all of it was pasted, and \
                     that it has not expired."
                        .into(),
                ));
            }
            StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS if limited() => {
                return Err(away("it was asked too often. Try again in a while."));
            }
            StatusCode::NOT_FOUND => {
                return Err(Problem::Refused(
                    "GitHub has no such repository or branch, or the token does not reach it."
                        .into(),
                ));
            }
            StatusCode::UNPROCESSABLE_ENTITY => {
                #[derive(Deserialize)]
                struct Said {
                    message: String,
                    #[serde(default)]
                    errors: Vec<serde_json::Value>,
                }
                let said = reply.bytes().await.ok();
                let said = said.and_then(|said| serde_json::from_slice::<Said>(&said).ok());
                let why = said.map(|said| {
                    let more = said
                        .errors
                        .iter()
                        .filter_map(|error| error["message"].as_str());
                    let more: Vec<&str> = more.collect();
                    match more.is_empty() {
                        true => said.message,
                        false => more.join(" "),
                    }
                });
                let why = crate::tools::visible(&why.unwrap_or_else(|| "it gave no reason".into()));
                return Err(Problem::Refused(format!("GitHub would not do it: {why}")));
            }
            status if status.is_server_error() => {
                return Err(away(&format!("it answered {status}.")));
            }
            status => {
                let why = format!("GitHub would not say what this token reaches: {status}.");
                return Err(Problem::Refused(why));
            }
        }
        let headers = reply.headers().clone();
        let bytes = reply.bytes().await.map_err(|error| away(&cause(&error)))?;
        let read = serde_json::from_slice(&bytes);
        let read = read.map_err(|_| away("its answer could not be read."))?;
        Ok((read, headers))
    }
}

fn away(why: &str) -> Problem {
    Problem::Away(format!("Could not ask GitHub: {why}"))
}

/// What lies under `error`, which says more than it does itself.
fn cause(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return "it took too long.".into();
    }
    let mut error: &dyn std::error::Error = error;
    while let Some(under) = error.source() {
        error = under;
    }
    format!("{error}.")
}

/// When a token expires, in seconds since 1970, as GitHub says with every
/// answer to one that does: `2026-12-31 09:30:00 UTC`, or with an offset.
fn expiry(headers: &HeaderMap) -> Option<i64> {
    let said = headers
        .get("github-authentication-token-expiration")?
        .to_str()
        .ok()?
        .replace("UTC", "+0000");
    let at = jiff::Timestamp::strptime("%Y-%m-%d %H:%M:%S %z", said).ok()?;
    Some(at.as_second())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn a_tokens_expiry_is_read_in_either_form() {
        let at = |said: &'static str| {
            let mut headers = HeaderMap::new();
            let value = http::HeaderValue::from_static(said);
            headers.insert("github-authentication-token-expiration", value);
            expiry(&headers)
        };
        assert_eq!(at("2026-12-31 09:30:00 UTC"), Some(1_798_709_400));
        assert_eq!(at("2026-12-31 10:30:00 +0100"), Some(1_798_709_400));
        assert_eq!(at("soon"), None);
        assert_eq!(expiry(&HeaderMap::new()), None);
    }

    /// A GitHub that answers one request with `reply`, and what it was asked.
    async fn asked(reply: String) -> (Api, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let asked = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 8192];
            let length = stream.read(&mut request).await.unwrap();
            stream.write_all(reply.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&request[..length]).into_owned()
        });
        (Api::new(&url).unwrap(), asked)
    }

    fn reply(status: &str, headers: &str, body: &str) -> String {
        let length = body.len();
        format!(
            "HTTP/1.1 {status}\r\n{headers}content-length: {length}\r\nconnection: close\r\n\r\n{body}"
        )
    }

    #[tokio::test]
    async fn reading_a_pull_by_number_works_after_the_branch_is_gone() {
        let body = r#"{"number":12,"html_url":"https://github.com/Acme/Web/pull/12",
                       "title":"Fix February","state":"closed","draft":false,"merged":true,
                       "head":{"sha":"abc123","repo":null}}"#;
        let (api, request) = asked(reply("200 OK", "", body)).await;
        let pull = api.pull("", "acme/web", 12).await.unwrap();
        assert_eq!(pull.title, "Fix February");
        assert_eq!(pull.state, PullState::Closed);
        assert!(pull.merged);
        assert!(
            request
                .await
                .unwrap()
                .starts_with("GET /repos/acme/web/pulls/12 ")
        );
        let (api, _) = asked(reply("200 OK", "", body)).await;
        assert!(api.pull("", "acme/other", 12).await.is_err());
    }

    #[tokio::test]
    async fn a_pull_request_is_opened_and_its_checks_told() {
        // As GitHub documents it: https://docs.github.com/en/rest/pulls/pulls
        let body = r#"{"number": 12, "html_url": "https://github.com/acme/web/pull/12",
                       "title": "Fix the leap year", "draft": false,
                       "state": "open", "head": {"ref": "fix", "sha": "abc123"}}"#;
        let (api, request) = asked(reply("201 Created", "", body)).await;
        let new = NewPull {
            title: "Fix the leap year".into(),
            body: "February had 29 days in 1900.".into(),
            head: "fix".into(),
            base: "main".into(),
        };
        let pull = api
            .open_pull("github_pat_secret", "acme/web", &new)
            .await
            .unwrap();
        assert_eq!((pull.number, &*pull.head.sha), (12, "abc123"));
        assert_eq!(pull.html_url, "https://github.com/acme/web/pull/12");
        let request = request.await.unwrap();
        assert!(
            request.starts_with("POST /repos/acme/web/pulls "),
            "{request}"
        );
        assert!(
            request.contains(r#""head":"fix""#) && request.contains(r#""base":"main""#),
            "{request}"
        );

        let runs = r#"{"total_count": 4, "check_runs": [
            {"name": "Build", "status": "completed", "conclusion": "success"},
            {"status": "completed", "conclusion": "skipped"},
            {"name": "Unit\ntests", "status": "completed", "conclusion": "failure",
             "html_url": "https://github.com/acme/web/actions/runs/4/job/7"},
            {"name": "Preview", "status": "completed", "conclusion": "timed_out",
             "html_url": "https://github.com.example.com/acme/web"},
            {"name": "Lint", "status": "in_progress", "conclusion": null}]}"#;
        let (api, request) = asked(reply("200 OK", "", runs)).await;
        let checks = api.checks("t", "acme/web", "abc123").await.unwrap();
        let failed = |name: &str, url: Option<&str>| Check {
            name: name.into(),
            url: url.map(Into::into),
        };
        assert_eq!(
            checks,
            Checks {
                passed: 2,
                failed: vec![
                    failed(
                        "Unit tests",
                        Some("https://github.com/acme/web/actions/runs/4/job/7")
                    ),
                    failed("Preview", None),
                ],
                running: 1
            }
        );
        let request = request.await.unwrap();
        assert!(
            request.contains("/repos/acme/web/commits/abc123/check-runs"),
            "{request}"
        );

        let exists = r#"{"message": "Validation Failed", "errors": [{"resource": "PullRequest",
            "code": "custom", "message": "A pull request already exists for acme:fix."}]}"#;
        let (api, _) = asked(reply("422 Unprocessable Entity", "", exists)).await;
        let refused = api.open_pull("t", "acme/web", &new).await.unwrap_err();
        assert!(refused.to_string().contains("already exists"), "{refused}");
    }

    #[tokio::test]
    async fn repositories_come_a_page_at_a_time() {
        let body = r#"[{"id": 1, "full_name": "acme/web", "private": true, "default_branch": "main",
                        "pushed_at": "2026-12-15T09:30:00Z", "archived": false},
                       {"full_name": "octocat/new", "private": false, "default_branch": "trunk",
                        "pushed_at": null}]"#;
        let next = "link: <https://api.github.com/user/repos?page=3>; rel=\"next\", \
                    <https://api.github.com/user/repos?page=9>; rel=\"last\"\r\n";
        let (api, request) = asked(reply("200 OK", next, body)).await;
        let (repos, more) = api.repos("github_pat_secret", 2).await.unwrap();
        assert!(more);
        assert_eq!((&*repos[0].name, repos[0].private), ("acme/web", true));
        assert_eq!((&*repos[1].name, repos[1].pushed_at), ("octocat/new", None));
        let request = request.await.unwrap();
        assert!(
            request.contains("sort=pushed") && request.contains("page=2 "),
            "{request}"
        );
        assert!(
            request.contains("authorization: Bearer github_pat_secret"),
            "{request}"
        );

        let last = "link: <https://api.github.com/user/repos?page=1>; rel=\"prev\"\r\n";
        let (api, _) = asked(reply("200 OK", last, "[]")).await;
        assert_eq!(api.repos("t", 3).await.unwrap(), (Vec::new(), false));
    }

    #[tokio::test]
    async fn the_files_of_a_branch_come_in_one_answer() {
        // As GitHub documents it: https://docs.github.com/en/rest/git/trees
        let body = r#"{"sha": "9fb037999f264ba9a7fc6274d15fa3ae2ab98312", "truncated": true,
            "tree": [
              {"path": "README.md", "mode": "100644", "type": "blob", "size": 30, "sha": "a"},
              {"path": "src", "mode": "040000", "type": "tree", "sha": "b"},
              {"path": "src/main.rs", "mode": "100644", "type": "blob", "size": 75, "sha": "c"},
              {"path": "vendor/lib", "mode": "160000", "type": "commit", "sha": "d"}
            ]}"#;
        let (api, request) = asked(reply("200 OK", "", body)).await;
        let files = api.files("", "acme/web", "fix/leap-year").await.unwrap();
        assert_eq!(files.paths, ["README.md", "src/", "src/main.rs"]);
        assert!(files.cut);
        let request = request.await.unwrap();
        assert!(
            request.starts_with("GET /repos/acme/web/git/trees/fix/leap-year?recursive=1 "),
            "{request}"
        );
        assert!(!request.contains("authorization"), "{request}");

        let (api, _) = asked(reply("404 Not Found", "", "{}")).await;
        let problem = api.files("t", "acme/gone", "main").await.unwrap_err();
        assert!(
            problem.to_string().contains("no such repository"),
            "{problem}"
        );
    }

    #[tokio::test]
    async fn a_token_github_refuses_is_told_from_one_it_could_not_check() {
        for (status, headers, refused) in [
            ("401 Unauthorized", "", true),
            ("403 Forbidden", "", true),
            ("403 Forbidden", "x-ratelimit-remaining: 0\r\n", false),
            ("429 Too Many Requests", "retry-after: 60\r\n", false),
            ("502 Bad Gateway", "", false),
            ("200 OK", "", false),
        ] {
            let (api, _) = asked(reply(status, headers, "<html>")).await;
            let problem = api.repos("t", 1).await.unwrap_err();
            let said = matches!(problem, Problem::Refused(_));
            assert_eq!(said, refused, "{status} {headers}: {problem}");
            assert!(!problem.to_string().contains("html"), "{problem}");
        }
    }

    fn github() -> GitHub {
        GitHub {
            token: "github_pat_secret".into(),
            login: "octocat".into(),
            id: 583231,
            site: SITE.into(),
        }
    }

    fn git(args: &[&str], input: &str) -> String {
        use std::io::Write;
        let mut git = Command::new("git")
            .args(args)
            .current_dir(std::env::temp_dir())
            .envs(github().variables())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ASKPASS", "true")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = git.stdin.take().unwrap();
        stdin.write_all(input.as_bytes()).unwrap();
        drop(stdin);
        String::from_utf8(git.wait_with_output().unwrap().stdout).unwrap()
    }

    #[test]
    fn git_gives_the_token_to_github_alone() {
        let ask = |host: &str| {
            git(
                &["credential", "fill"],
                &format!("protocol=https\nhost={host}\n\n"),
            )
        };
        let filled = ask("github.com");
        assert!(filled.contains("username=x-access-token"), "{filled}");
        assert!(filled.contains("password=github_pat_secret"), "{filled}");
        for other in ["example.com", "github.com.example.com", "gist.github.com"] {
            let filled = ask(other);
            assert!(!filled.contains("github_pat_secret"), "{other}: {filled}");
        }
    }

    #[test]
    fn commits_are_the_accounts() {
        let who = git(&["var", "GIT_AUTHOR_IDENT"], "");
        assert!(
            who.starts_with("octocat <583231+octocat@users.noreply.github.com>"),
            "{who}"
        );
    }

    #[test]
    fn the_token_is_not_shown() {
        let github = github();
        assert!(!format!("{github:?}").contains("secret"));
        assert!(!github.instructions().contains("secret"));
        assert_eq!(
            github.hide("GH_TOKEN=github_pat_secret\n"),
            "GH_TOKEN=[GitHub token]\n"
        );
    }
}
