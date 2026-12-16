//! What the cloud can use of a folder on this Mac: its repository's public
//! address and branch, and whether it has work the cloud cannot see. And the
//! other way around: a repository's branches, and a clone of it here.
//!
//! In a folder, Git runs under the agent's own limits where the system
//! enforces them, so a folder's own Git settings cannot make it change its
//! history, reach the app's data, or send anything beyond this machine.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use runner_core::github::{GitHub, SITE};
use runner_core::sandbox::{self, Sandbox};
use runner_core::tools::{Group, visible};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

/// How long a repository has to list its branches.
const LIST_TIME: Duration = Duration::from_secs(20);
/// What Git may reach when it is asked for a repository elsewhere. Tests keep
/// theirs in folders.
const REACH: &str = if cfg!(test) { "https:file" } else { "https" };

/// What a folder offers a cloud run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Origin {
    /// Its remote, as a public https address with no credentials in it.
    pub repo: String,
    pub branch: String,
    /// What the cloud will not see, for the user, if anything.
    pub unseen: Option<String>,
}

/// What `folder` offers, if it is a clone of a repository the cloud could
/// reach. `home` is the app's own folder, which Git may not read.
pub async fn origin(folder: &Path, home: &Path) -> Option<Origin> {
    let status = git(folder, home, &["status", "--porcelain=v2", "--branch"]).await?;
    let (mut head, mut ahead, mut dirty) = (None, 0, false);
    for line in status.lines() {
        if let Some(name) = line.strip_prefix("# branch.head ") {
            head = Some(name.to_owned()).filter(|name| name != "(detached)");
        } else if let Some(counts) = line.strip_prefix("# branch.ab +") {
            ahead = counts.split(' ').next()?.parse().ok()?;
        } else if !line.starts_with('#') {
            dirty = true;
        }
    }
    let head = head?;
    let format = "--format=%(upstream:remotename)%00%(upstream:remoteref)";
    let reference = format!("refs/heads/{head}");
    let upstream = git(folder, home, &["for-each-ref", format, &reference]).await?;
    let (remote, branch) = match upstream.trim_end().split_once('\0') {
        Some((remote, branch)) if !remote.is_empty() => (
            remote.to_owned(),
            branch.strip_prefix("refs/heads/").map(str::to_owned),
        ),
        _ => ("origin".to_owned(), None),
    };
    if remote.starts_with('-') {
        return None;
    }
    let url = git(folder, home, &["remote", "get-url", &remote]).await?;
    let repo = public(url.trim())?;
    let unseen = match &branch {
        None => Some(format!(
            "The branch {head} is not pushed, so the cloud cannot see it."
        )),
        Some(_) => unseen(ahead, dirty),
    };
    Some(Origin {
        repo,
        branch: branch.unwrap_or(head),
        unseen,
    })
}

/// The public address of what `folder` is a clone of, if it is the top of one.
pub async fn remote(folder: &Path, home: &Path) -> Option<String> {
    if !folder.join(".git").exists() {
        return None;
    }
    let url = git(folder, home, &["remote", "get-url", "origin"]).await?;
    public(url.trim())
}

/// `repo` without what differs between addresses of the same repository.
pub fn key(repo: &str) -> String {
    let path = repo.trim_start_matches("https://").trim_end_matches('/');
    path.trim_end_matches(".git").to_lowercase()
}

/// A repository's address as the user knows it: without GitHub's own.
pub fn name(repo: &str) -> &str {
    let short = repo
        .strip_prefix(SITE)
        .and_then(|rest| rest.strip_prefix('/'))
        .or_else(|| repo.strip_prefix("https://"))
        .unwrap_or(repo);
    short.trim_end_matches(".git")
}

/// The repository that `typed` names: a whole address, or an owner and a name
/// on GitHub.
pub fn typed(typed: &str) -> Option<String> {
    let typed = typed.trim();
    if typed.contains(':') {
        return public(typed);
    }
    let path = typed
        .trim_start_matches("github.com/")
        .trim_end_matches('/');
    let (owner, name) = path.split_once('/')?;
    let fits = |part: &str| {
        let letters = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
        part.chars().all(letters) && part.contains(|c: char| c.is_ascii_alphanumeric())
    };
    (fits(owner) && fits(name)).then(|| format!("{SITE}/{owner}/{name}"))
}

/// The branches of a repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Branches {
    /// The one it is on when nobody says which.
    pub default: String,
    /// All of them, that one first.
    pub all: Vec<String>,
}

/// Ask `repo` for its branches the way a pod would reach it: with none of the
/// user's own settings or sign-ins, only `github`.
pub async fn branches(repo: &str, github: Option<&GitHub>) -> Result<Branches> {
    let mut git = Command::new("git");
    git.args(["-c", "core.askPass=", "-c", "http.followRedirects=false"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ALLOW_PROTOCOL", REACH);
    let listed = git
        .args(["ls-remote", "--symref", "--", repo, "HEAD", "refs/heads/*"])
        // Nothing around it is a repository whose settings count.
        .current_dir("/");
    signed(listed, github);
    let output = tokio::time::timeout(LIST_TIME, listed.output()).await;
    let name = visible(name(repo));
    let output = output
        .with_context(|| format!("{name} took too long to list its branches."))?
        .context("could not run git")?;
    if !output.status.success() {
        bail!(explain(
            repo,
            github,
            &String::from_utf8_lossy(&output.stderr)
        ));
    }
    let branches = read_branches(&String::from_utf8_lossy(&output.stdout));
    branches.with_context(|| format!("{name} has no branches yet."))
}

fn read_branches(listed: &str) -> Option<Branches> {
    let mut head = None;
    let mut all = Vec::new();
    for (what, name) in listed.lines().filter_map(|line| line.split_once('\t')) {
        if let Some(to) = what.strip_prefix("ref: refs/heads/")
            && name == "HEAD"
        {
            head = Some(to.to_owned());
        } else if let Some(branch) = name.strip_prefix("refs/heads/") {
            all.push(branch.to_owned());
        }
    }
    let head = head.filter(|head| all.contains(head));
    let default = head.or_else(|| all.first().cloned())?;
    all.retain(|branch| *branch != default);
    all.insert(0, default.clone());
    Some(Branches { default, all })
}

/// Clone `repo` into a new folder of its own name in `parent`, telling how
/// many hundredths have arrived. A clone of it that is there already is used
/// as it is. Nothing is left behind if this fails or is dropped.
///
/// The user's own settings and sign-ins count, as if they ran it, but on
/// GitHub `github` is used if there is one.
pub async fn clone(
    repo: &str,
    github: Option<&GitHub>,
    parent: &Path,
    home: &Path,
    arrived: impl Fn(u8) + Send,
) -> Result<PathBuf> {
    let shown = name(repo);
    let own = shown.rsplit('/').next().unwrap_or_default();
    if own.is_empty() || own.starts_with('.') {
        bail!("{} does not end in a name for its folder.", visible(repo));
    }
    let into = parent.join(own);
    if into.exists() {
        if remote(&into, home)
            .await
            .is_some_and(|at| key(&at) == key(repo))
        {
            return Ok(into);
        }
        bail!(
            "{} is there already, and is not a clone of {}. Choose another place.",
            into.display(),
            visible(shown)
        );
    }
    std::fs::create_dir(&into)
        .with_context(|| format!("could not make the folder {}", into.display()))?;
    let mut made = Made(Some(into.clone()));
    let mut git = Command::new("git");
    git.args(["clone", "--progress", "--", repo])
        .arg(&into)
        .current_dir(parent)
        // Over SSH if the user's own settings turn the address into that.
        .env("GIT_ALLOW_PROTOCOL", format!("{REACH}:ssh"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0);
    signed(&mut git, github);
    let mut child = git.spawn().context("could not run git")?;
    // Stops Git and all it started, before the folder goes.
    let group = Group::of(&child);
    let said = match child.stderr.take() {
        Some(stderr) => follow(stderr, arrived).await,
        None => String::new(),
    };
    let status = child.wait().await.context("could not run git")?;
    drop(group);
    if !status.success() {
        bail!(explain(repo, github, &said));
    }
    made.0 = None;
    Ok(into)
}

/// A folder made for a clone, removed if the clone does not get done.
struct Made(Option<PathBuf>);

impl Drop for Made {
    fn drop(&mut self) {
        if let Some(folder) = &self.0 {
            let _ = std::fs::remove_dir_all(folder);
        }
    }
}

/// Sign `git` in with `github`, if there is one, and have it ask nobody.
fn signed(git: &mut Command, github: Option<&GitHub>) {
    git.env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    if let Some(github) = github {
        git.envs(github.variables());
    }
}

/// Read what a clone says until it ends, telling how much has arrived. What it
/// said of anything else is returned, the last of it if that is a lot.
async fn follow(mut stderr: impl AsyncRead + Unpin, arrived: impl Fn(u8)) -> String {
    let (mut said, mut line) = (String::new(), Vec::new());
    let mut buffer = [0; 4096];
    while let Ok(length @ 1..) = stderr.read(&mut buffer).await {
        for byte in &buffer[..length] {
            if !b"\r\n".contains(byte) {
                line.push(*byte);
                continue;
            }
            let whole = String::from_utf8_lossy(&line).into_owned();
            line.clear();
            match whole.trim_start().strip_prefix("Receiving objects:") {
                Some(rest) => {
                    let part = rest
                        .split('%')
                        .next()
                        .and_then(|part| part.trim().parse().ok());
                    part.into_iter().for_each(&arrived);
                }
                None if said.len() < 16 << 10 => {
                    said.push_str(&whole);
                    said.push('\n');
                }
                None => {}
            }
        }
    }
    said.push_str(&String::from_utf8_lossy(&line));
    said
}

/// What Git's complaint about `repo` means for the user.
fn explain(repo: &str, github: Option<&GitHub>, said: &str) -> String {
    let on_github = repo.starts_with(&format!("{SITE}/"));
    let name = visible(name(repo));
    let has = |words: &[&str]| words.iter().any(|words| said.contains(words));
    let unknown = has(&["Authentication failed", "returned error: 401"]);
    let refused = [
        "not found",
        "error: 403",
        "error: 404",
        "could not read Username",
    ];
    if unknown || has(&refused) {
        return match github.filter(|_| on_github) {
            Some(_) if unknown => format!(
                "GitHub did not accept your token for {name}. It may have expired: put a new one \
                 in, under Cloud."
            ),
            Some(github) => format!(
                "The GitHub token, {}’s, does not reach {name}, or there is no such repository.",
                github.login
            ),
            None if on_github => format!(
                "{name} is private, or there is no such repository. For private ones, add a \
                 GitHub token under Cloud."
            ),
            None => format!("{name} is private, or there is no such repository."),
        };
    }
    if has(&["returned error: 30"]) {
        return format!("{name} has moved. Use its new address.");
    }
    if has(&["Could not resolve host"]) {
        return format!("Could not find the host of {name}. Check the address and the network.");
    }
    let fatal = |line: &&str| line.starts_with("fatal:") || line.starts_with("error:");
    let last = said
        .lines()
        .rev()
        .find(fatal)
        .unwrap_or("git gave no reason");
    let last: String = visible(last).chars().take(300).collect();
    let last = github.map_or(last.clone(), |github| github.hide(&last));
    format!("Git could not read {name}: {last}")
}

fn unseen(ahead: u64, dirty: bool) -> Option<String> {
    let commits = match ahead {
        0 => None,
        1 => Some("1 commit here is not pushed".to_owned()),
        many => Some(format!("{many} commits here are not pushed")),
    };
    Some(match (commits, dirty) {
        (Some(commits), true) => {
            format!("{commits}, and some changes are not committed. The cloud cannot see them.")
        }
        (Some(commits), false) => format!("{commits}, so the cloud cannot see it."),
        (None, true) => "Some changes here are not committed, so the cloud cannot see them.".into(),
        (None, false) => return None,
    })
}

/// A remote's address as a public https one, if it can be one: https as it
/// is, SSH as the same host and path, without any name or password.
pub fn public(url: &str) -> Option<String> {
    let (host, path) = if let Some(rest) = url.strip_prefix("https://") {
        rest.split_once('/')?
    } else if let Some(rest) = url.strip_prefix("ssh://") {
        let (host, path) = rest.split_once('/')?;
        (
            host.rsplit_once(':').map_or(host, |(host, _port)| host),
            path,
        )
    } else if !url.contains("://") && !url.starts_with('/') {
        // user@host:path
        url.split_once(':')?
    } else {
        return None;
    };
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    let path = path.trim_start_matches('/').trim_end_matches('/');
    let fits =
        |part: &str| !part.is_empty() && !part.chars().any(|c| c.is_whitespace() || c.is_control());
    if !fits(host) || !fits(path) || host.contains(['/', '?', '#']) {
        return None;
    }
    Some(format!("https://{host}/{path}"))
}

/// What `git args` prints in `folder`, if it succeeds.
async fn git(folder: &Path, home: &Path, args: &[&str]) -> Option<String> {
    let mut command = if sandbox::ENFORCED {
        let limits = Sandbox::new(folder, home, &home.join("cache")).ok()?;
        limits.limit(Path::new("/usr/bin/git"))
    } else {
        let mut command = Command::new("git");
        command.env("GIT_OPTIONAL_LOCKS", "0");
        command
    };
    command
        .args(["-c", "core.fsmonitor=false"])
        .args(args)
        .current_dir(folder)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(5), command.output());
    let output = output.await.ok()?.ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remote_is_offered_only_as_a_public_address() {
        for (url, public_url) in [
            (
                "https://github.com/acme/web.git",
                "https://github.com/acme/web.git",
            ),
            (
                "https://me:secret@github.com/acme/web",
                "https://github.com/acme/web",
            ),
            (
                "git@github.com:acme/web.git",
                "https://github.com/acme/web.git",
            ),
            (
                "ssh://git@gitlab.com:2222/acme/web",
                "https://gitlab.com/acme/web",
            ),
        ] {
            assert_eq!(public(url).as_deref(), Some(public_url), "{url}");
        }
        for url in [
            "/srv/git/web.git",
            "file:///srv/git/web.git",
            "http://github.com/acme/web",
            "https://github.com",
            "git@github.com:",
            "../web",
        ] {
            assert_eq!(public(url), None, "{url}");
        }
    }

    async fn run(folder: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(folder)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .await
            .unwrap();
        assert!(status.status.success(), "{args:?}: {status:?}");
    }

    #[tokio::test]
    async fn a_folder_offers_its_remote_and_says_what_is_not_pushed() {
        let home = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let (remote, folder) = (remote.path(), folder.path());
        run(remote, &["init", "--bare", "-b", "main"]).await;
        run(folder, &["init", "-b", "main"]).await;
        let identity = ["-c", "user.name=T", "-c", "user.email=t@example.com"];
        let commit = |message: &'static str| {
            let mut args = identity.to_vec();
            args.extend(["commit", "--allow-empty", "-m", message]);
            args
        };
        run(folder, &commit("one")).await;
        let url = "https://github.com/acme/web.git";
        run(folder, &["remote", "add", "origin", url]).await;
        // Pushed elsewhere, so the upstream is known without the network.
        let at = remote.to_str().unwrap();
        run(folder, &["push", at, "main"]).await;
        run(folder, &["fetch", at, "main:refs/remotes/origin/main"]).await;
        run(folder, &["branch", "--set-upstream-to=origin/main"]).await;

        let home = home.path();
        let offered = origin(folder, home).await.unwrap();
        assert_eq!(
            (offered.repo.as_str(), offered.branch.as_str()),
            (url, "main")
        );
        assert_eq!(offered.unseen, None);

        run(folder, &commit("two")).await;
        std::fs::write(folder.join("new.txt"), "x").unwrap();
        let unseen = origin(folder, home).await.unwrap().unseen.unwrap();
        assert!(
            unseen.starts_with("1 commit here is not pushed, and some changes"),
            "{unseen}"
        );

        run(folder, &["checkout", "-q", "-b", "feature"]).await;
        let offered = origin(folder, home).await.unwrap();
        assert_eq!(offered.branch, "feature");
        assert!(offered.unseen.unwrap().contains("not pushed"));

        let plain = tempfile::tempdir().unwrap();
        assert_eq!(origin(plain.path(), home).await, None);
    }

    /// A repository `name` in `at` with the branches `trunk`, its own, and
    /// `fix/one`.
    async fn served(at: &Path, name: &str) -> String {
        let work = at.join("work");
        std::fs::create_dir(&work).unwrap();
        run(&work, &["init", "-b", "trunk"]).await;
        let identity = ["-c", "user.name=T", "-c", "user.email=t@example.com"];
        let commit = ["commit", "--allow-empty", "-m", "one"];
        run(&work, &[&identity[..], &commit[..]].concat()).await;
        run(&work, &["branch", "fix/one"]).await;
        let bare = format!("{name}.git");
        run(at, &["clone", "--bare", "work", &bare]).await;
        format!("file://{}", at.join(bare).display())
    }

    #[test]
    fn what_is_typed_may_name_a_repository() {
        for (said, repo) in [
            ("acme/web", "https://github.com/acme/web"),
            (" github.com/acme/web/ ", "https://github.com/acme/web"),
            ("https://gitlab.com/acme/web", "https://gitlab.com/acme/web"),
            (
                "git@github.com:acme/web.git",
                "https://github.com/acme/web.git",
            ),
        ] {
            assert_eq!(typed(said).as_deref(), Some(repo), "{said}");
        }
        for said in [
            "web",
            "acme/",
            "acme/web/tree",
            "../web",
            "a b/c",
            "file:///srv/web",
            "",
        ] {
            assert_eq!(typed(said), None, "{said}");
        }
        assert_eq!(name("https://github.com/acme/web.git"), "acme/web");
        assert_eq!(name("https://gitlab.com/acme/web"), "gitlab.com/acme/web");
        assert_eq!(
            key("https://github.com/Acme/Web.git"),
            key("https://github.com/acme/web")
        );
    }

    #[tokio::test]
    async fn a_repository_lists_its_branches_its_own_first() {
        let at = tempfile::tempdir().unwrap();
        let repo = served(at.path(), "web").await;
        let listed = branches(&repo, None).await.unwrap();
        assert_eq!(listed.default, "trunk");
        assert_eq!(listed.all, ["trunk", "fix/one"]);

        let empty = at.path().join("empty.git");
        run(at.path(), &["init", "--bare", "empty.git"]).await;
        let problem = branches(&format!("file://{}", empty.display()), None).await;
        let problem = problem.unwrap_err().to_string();
        assert!(problem.ends_with("has no branches yet."), "{problem}");
        // Never a command, or a way around the public internet.
        for repo in [
            "ext::sh -c true",
            "--upload-pack=true",
            "http://127.0.0.1/web",
        ] {
            assert!(branches(repo, None).await.is_err(), "{repo}");
        }
    }

    #[tokio::test]
    async fn a_clone_is_made_once_and_not_over_something_else() {
        let at = tempfile::tempdir().unwrap();
        let (home, code) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (home, code) = (home.path(), code.path());
        let repo = served(at.path(), "web").await;
        let into = clone(&repo, None, code, home, |_| {}).await.unwrap();
        assert_eq!(into, code.join("web"));
        assert!(into.join(".git").exists());

        // Its address here is no public one, so it counts as something else.
        let again = clone(&repo, None, code, home, |_| {}).await;
        let again = again.unwrap_err().to_string();
        assert!(again.contains("is there already"), "{again}");
        let public = "https://github.com/acme/web";
        run(
            &into,
            &["remote", "set-url", "origin", "git@github.com:acme/Web.git"],
        )
        .await;
        assert_eq!(clone(public, None, code, home, |_| {}).await.unwrap(), into);

        let missing = format!("file://{}/none.git", at.path().display());
        assert!(clone(&missing, None, code, home, |_| {}).await.is_err());
        assert!(!code.join("none").exists());
    }

    #[tokio::test]
    async fn what_has_arrived_of_a_clone_is_told() {
        let said = "Cloning into 'web'...\nremote: Counting objects: 100% (9/9), done.\r\n\
                    Receiving objects:   7% (1/9)\rReceiving objects:  66% (6/9), 1 MiB\r\
                    Receiving objects: 100% (9/9), done.\nfatal: early EOF";
        let told = std::sync::Mutex::new(Vec::new());
        let rest = follow(said.as_bytes(), |part| told.lock().unwrap().push(part)).await;
        assert_eq!(*told.lock().unwrap(), [7, 66, 100]);
        assert!(
            rest.ends_with("fatal: early EOF") && !rest.contains("Receiving"),
            "{rest}"
        );
    }

    #[test]
    fn a_failure_says_what_to_do() {
        let github = GitHub {
            token: "github_pat_secret".into(),
            login: "octocat".into(),
            id: 1,
            site: SITE.into(),
        };
        let repo = "https://github.com/acme/web";
        let private = "fatal: could not read Username for 'https://github.com': terminal prompts";
        assert!(explain(repo, None, private).contains("add a GitHub token"));
        let missing = "remote: Repository not found.\nfatal: repository not found";
        let why = explain(repo, Some(&github), missing);
        assert!(why.contains("octocat’s, does not reach acme/web"), "{why}");
        let why = explain(repo, Some(&github), "fatal: Authentication failed for 'x'");
        assert!(why.contains("did not accept"), "{why}");
        let odd = "warning: x\nfatal: odd github_pat_secret\n";
        let why = explain(repo, Some(&github), odd);
        assert!(why.contains("odd") && !why.contains("secret"), "{why}");
    }
}
