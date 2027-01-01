//! The run's workspace on its own disk. It starts empty, or with one clone
//! of the repository the user chose.
//!
//! The address comes from the user and the repository from anyone, so the
//! clone takes nothing from either but files: https to a public address only,
//! no redirects, no prompts, no settings but ours, no hooks, filters, LFS or
//! submodules, within a time and a size. Where the user gave the server a
//! GitHub token, it is sent to GitHub alone, and only when GitHub asks.
//!
//! It is a partial clone: every commit and folder of the branch, but only the
//! files of its last commit. That keeps a huge repository within reach. Git
//! fetches older contents when a command needs them (`git log -p`, `git
//! blame`, checking out an old commit), which then takes the network and a
//! moment, and fails without it.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use api::{Pack, Run};
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use runner_core::github::{GitHub, SITE};
use runner_core::public::public;
use runner_core::tools::visible;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::Instant;
use url::{Host, Url};

/// How long a clone may take, all tries together.
const TIME: Duration = Duration::from_secs(10 * 60);
/// How large it may grow.
const SIZE: u64 = 4 << 30;
/// Waits before trying again after a failure that may pass.
const AGAIN: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(10)];

/// Like `cloned-after`, but for a run that started without a repository.
pub const PLAIN: &str = "plain-after";

pub fn plain(run: &Run) -> bool {
    run.repo.is_empty() && run.branch.is_empty()
}

/// The folder the agent works in.
pub struct Workspace {
    pub path: PathBuf,
    /// How many events were saved before this workspace was made.
    pub made_after: usize,
}

/// Where the workspace is in `work`, apart from the runner's own files.
pub fn path(work: &Path) -> PathBuf {
    work.join("repo")
}

/// Whether `work` holds a clone made for the run.
pub fn prepared(work: &Path) -> bool {
    work.join("cloned-after").is_file() && path(work).is_dir()
}

/// The workspace in `work`, made now if there is none yet, when the run has
/// `events` saved, with the files of `pack` if the run moved here with them.
/// A failure says what the user can do about it.
pub async fn prepare(
    run: &Run,
    events: usize,
    work: &Path,
    github: Option<&GitHub>,
    test: Option<&str>,
    pack: Option<&Pack>,
) -> Result<Workspace, String> {
    let path = path(work);
    let plain = plain(run);
    let marker = work.join(if plain { PLAIN } else { "cloned-after" });
    if plain && (path.is_symlink() || marker.is_symlink()) {
        return Err("The run's folder or its record on disk was replaced with a link.".into());
    }
    let made = std::fs::read_to_string(&marker)
        .ok()
        .and_then(|after| after.trim().parse().ok());
    if let Some(made_after) = made.filter(|_| path.is_dir()) {
        return Ok(Workspace { path, made_after });
    }
    if plain {
        // Even without the marker, keep any files or clones the agent made.
        let made_after = if path.is_dir() { 0 } else { events };
        std::fs::write(&marker, made_after.to_string())
            .and_then(|()| std::fs::create_dir_all(&path))
            .map_err(|error| format!("The pod could not prepare the run's folder: {error}"))?;
        return Ok(Workspace { path, made_after });
    }
    let source = Source::new(&run.repo, &run.branch, test)?;
    let partial = work.join("repo.partial");
    let deadline = Instant::now() + TIME;
    let mut waits = AGAIN.iter();
    loop {
        for old in [&partial, &path] {
            if old.exists() {
                let removed = std::fs::remove_dir_all(old);
                removed.map_err(|error| local(&error))?;
            }
        }
        match clone(&source, github, &partial, deadline).await {
            Ok(()) => break,
            Err(Failure::Passing(_)) if let Some(wait) = waits.next() => {
                tokio::time::sleep(*wait).await;
            }
            Err(Failure::Passing(why) | Failure::Lasting(why)) => return Err(why),
        }
    }
    match pack {
        Some(pack) => {
            unpack(&source, github, &partial, pack).await?;
            super::work::note_started(work, pack.start.as_bytes());
        }
        None => super::work::note_start(&partial, work).await,
    }
    let written = std::fs::write(work.join("cloned-after.new"), events.to_string())
        .and_then(|()| std::fs::rename(work.join("cloned-after.new"), &marker))
        .and_then(|()| std::fs::rename(&partial, &path));
    written.map_err(|error| local(&error))?;
    Ok(Workspace {
        path,
        made_after: events,
    })
}

fn local(error: &std::io::Error) -> String {
    format!("The pod could not keep the repository: {error}")
}

/// How a try failed, as the user is told.
enum Failure {
    /// It may pass if tried again.
    Passing(String),
    Lasting(String),
}

/// What to clone, and how.
struct Source {
    /// As the user gave it.
    repo: String,
    url: String,
    host: Host,
    port: u16,
    branch: String,
    /// Settings that let a test clone from this machine.
    test: Vec<String>,
}

impl Source {
    fn new(repo: &str, branch: &str, test: Option<&str>) -> Result<Self, String> {
        let shown = visible(repo);
        let url = Url::parse(repo)
            .ok()
            .filter(|url| {
                url.scheme() == "https"
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
            })
            .ok_or_else(|| format!("{shown} is not the https address of a Git repository."))?;
        let host = url
            .host()
            .map(|host| host.to_owned())
            .ok_or_else(|| format!("{shown} names no host."))?;
        if !branch_ok(branch) {
            return Err(format!(
                "{} is not a branch name Git takes.",
                visible(branch)
            ));
        }
        let source = Self {
            repo: shown,
            url: url.to_string(),
            host,
            port: url.port_or_known_default().unwrap_or(443),
            branch: branch.into(),
            test: Vec::new(),
        };
        #[cfg(debug_assertions)]
        let source = match test {
            Some(base) => Self {
                url: format!("{}{}", base.trim_end_matches('/'), url.path()),
                test: vec!["protocol.http.allow=always".into()],
                ..source
            },
            None => source,
        };
        #[cfg(not(debug_assertions))]
        let _ = test;
        Ok(source)
    }

    /// The setting that has git connect only to where the host is now, once
    /// that is known to be on the public internet: not this pod, its
    /// cluster or its cloud.
    async fn pinned(&self) -> Result<Option<String>, Failure> {
        if !self.test.is_empty() {
            return Ok(None);
        }
        let name = match &self.host {
            Host::Domain(name) => name.clone(),
            Host::Ipv4(ip) => ip.to_string(),
            Host::Ipv6(ip) => ip.to_string(),
        };
        let found: Vec<IpAddr> = match tokio::net::lookup_host((name.as_str(), self.port)).await {
            Ok(found) => found.map(|address| address.ip()).collect(),
            Err(_) => Vec::new(),
        };
        if found.is_empty() {
            let why = format!("Could not find the host {}. Check the address.", self.host);
            return Err(Failure::Passing(why));
        }
        if !found.iter().copied().all(public) {
            let why = format!(
                "{} is not on the public internet, so the cloud cannot clone from it.",
                self.host
            );
            return Err(Failure::Lasting(why));
        }
        let Host::Domain(name) = &self.host else {
            return Ok(None);
        };
        let addresses: Vec<String> = found
            .iter()
            .map(|ip| match ip {
                IpAddr::V4(ip) => ip.to_string(),
                IpAddr::V6(ip) => format!("[{ip}]"),
            })
            .collect();
        let pin = format!(
            "http.curloptResolve={name}:{}:{}",
            self.port,
            addresses.join(",")
        );
        Ok(Some(pin))
    }
}

/// Put the files the run moved here with in `clone`, made from its branch:
/// its commits, and what was not committed, still not.
async fn unpack(
    source: &Source,
    github: Option<&GitHub>,
    clone: &Path,
    pack: &Pack,
) -> Result<(), String> {
    pack.checked()?;
    let pinned = match source.pinned().await {
        Ok(pinned) => pinned,
        Err(Failure::Passing(why) | Failure::Lasting(why)) => return Err(why),
    };
    let git = || {
        let mut git = command(source, github, clone, pinned.clone());
        git.current_dir(clone);
        git
    };
    let failed =
        |why: String| format!("The files the run moved with could not be put in place: {why}");
    runner_core::pack::take_in(&git, pack)
        .await
        .map_err(failed)?;
    for args in [
        ["reset", "-q", "--hard", pack.files.as_str()],
        ["reset", "-q", pack.head.as_str(), "--"],
    ] {
        let done = git().args(args).stdin(Stdio::null()).output().await;
        match done {
            Ok(done) if done.status.success() => {}
            Ok(done) => {
                return Err(failed(
                    String::from_utf8_lossy(&done.stderr).trim().to_owned(),
                ));
            }
            Err(error) => return Err(failed(error.to_string())),
        }
    }
    Ok(())
}

/// Clone `source` into `into`, before `deadline`.
async fn clone(
    source: &Source,
    github: Option<&GitHub>,
    into: &Path,
    deadline: Instant,
) -> Result<(), Failure> {
    let pinned = source.pinned().await?;
    let mut git = command(source, github, into, pinned);
    git.args([
        "clone",
        "--quiet",
        "--filter=blob:none",
        "--single-branch",
        "--no-recurse-submodules",
        "--template=",
    ])
    .arg(format!("--branch={}", source.branch))
    .arg("--")
    .arg(&source.url)
    .arg(into)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped())
    .process_group(0)
    .kill_on_drop(true);
    clone_with(source, github, into, deadline, git).await
}

/// Git as a clone into `into` runs it: what reaches GitHub and nothing else.
fn command(
    source: &Source,
    github: Option<&GitHub>,
    into: &Path,
    pinned: Option<String>,
) -> Command {
    let mut git = Command::new("git");
    git.env_clear();
    for name in [
        "PATH",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
    ] {
        if let Some(value) = std::env::var_os(name) {
            git.env(name, value);
        }
    }
    git.envs([
        ("LC_ALL", "C"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_LFS_SKIP_SMUDGE", "1"),
    ]);
    if let Some(parent) = into.parent() {
        git.env("HOME", parent);
    }
    let no_helper = match github {
        Some(github) => {
            git.envs(github.variables());
            None
        }
        None => Some("credential.helper=".to_owned()),
    };
    let settings = [
        "protocol.allow=never",
        "protocol.https.allow=always",
        "http.followRedirects=false",
        // Give up on a connection that has all but stopped.
        "http.lowSpeedLimit=1000",
        "http.lowSpeedTime=60",
        "core.askPass=",
        "core.hooksPath=/dev/null",
        "core.fsmonitor=false",
        "submodule.recurse=false",
    ];
    let settings = settings
        .into_iter()
        .map(String::from)
        .chain(no_helper)
        .chain(source.test.iter().cloned())
        .chain(pinned);
    for setting in settings {
        git.arg("-c").arg(setting);
    }
    git
}

async fn clone_with(
    source: &Source,
    github: Option<&GitHub>,
    into: &Path,
    deadline: Instant,
    mut git: Command,
) -> Result<(), Failure> {
    let mut child = git
        .spawn()
        .map_err(|error| Failure::Lasting(format!("The pod could not run git: {error}")))?;
    // Stops git and all it started, however this ends.
    let _group = Group(child.id().and_then(|id| i32::try_from(id).ok()));
    let mut stderr = child.stderr.take().expect("it is piped");
    let finished = async {
        let mut said = Vec::new();
        let _ = (&mut stderr).take(64 << 10).read_to_end(&mut said).await;
        // Whatever else it says is let go.
        let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
        (child.wait().await, said)
    };
    let (status, said) = tokio::select! {
        finished = finished => finished,
        () = tokio::time::sleep_until(deadline) => {
            return Err(Failure::Lasting(format!(
                "Cloning {} took longer than {} minutes, so it was given up.",
                source.repo,
                TIME.as_secs() / 60
            )));
        }
        () = too_big(into) => {
            return Err(Failure::Lasting(format!(
                "{} is larger than {} GB, more than a run can hold.",
                source.repo,
                SIZE >> 30
            )));
        }
    };
    match status {
        Ok(status) if status.success() => every_branch(into).await,
        _ => Err(explain(source, github, &String::from_utf8_lossy(&said))),
    }
}

/// Have the clone in `repo` follow every branch from now on, not only the one
/// it has. Without this Git does not know a branch the agent pushes as
/// pushed, and `gh` then opens no pull request from it.
async fn every_branch(repo: &Path) -> Result<(), Failure> {
    let set = Command::new("git")
        .args([
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        ])
        .current_dir(repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await;
    match set {
        Ok(status) if status.success() => Ok(()),
        _ => Err(Failure::Lasting(
            "The pod could not set up the clone.".into(),
        )),
    }
}

/// What git's complaint means for the user.
fn explain(source: &Source, github: Option<&GitHub>, said: &str) -> Failure {
    let repo = &source.repo;
    let site = github.map_or(SITE, |github| &github.site);
    let on_github = source.url.starts_with(&format!("{site}/"));
    let has = |text: &str| said.contains(text);
    if has("Remote branch") && has("not found") {
        let branch = visible(&source.branch);
        return Failure::Lasting(format!("{repo} has no branch named {branch}."));
    }
    let missing = has("returned error: 404") || has("not found");
    let refused = has("terminal prompts disabled")
        || has("could not read Username")
        || has("Authentication failed")
        || has("returned error: 401")
        || has("returned error: 403");
    if missing || refused {
        return Failure::Lasting(match github.filter(|_| on_github) {
            // GitHub says this of a token it does not know at all.
            Some(_) if has("Authentication failed") || has("returned error: 401") => format!(
                "GitHub did not accept your token for {repo}. It may have expired or been revoked: put a new one in the app, under Cloud."
            ),
            // And this of one that may not see the repository.
            Some(github) => format!(
                "The GitHub token, {}'s, does not reach {repo}. Check the address, and that the token was made for this repository.",
                github.login
            ),
            None if on_github => format!(
                "{repo} is private, or there is no such repository. To use a private one, give the server a GitHub token in the app, under Cloud."
            ),
            None => format!(
                "{repo} is private, or there is no such repository. Outside GitHub only public ones can be cloned."
            ),
        });
    }
    if has("returned error: 30") {
        return Failure::Lasting(format!(
            "{repo} sends the clone elsewhere. Use the repository's own address, such as the one it moved to."
        ));
    }
    if has("Could not resolve host") {
        return Failure::Passing(format!(
            "Could not find the host of {repo}. Check the address."
        ));
    }
    // Git's last words, which may come from the server, so shown as text.
    let last = said
        .lines()
        .rev()
        .find(|line| line.starts_with("fatal:") || line.starts_with("error:"))
        .or_else(|| said.lines().rev().find(|line| !line.trim().is_empty()))
        .unwrap_or("git gave no reason");
    let last: String = visible(last.trim()).chars().take(300).collect();
    let why = format!("Could not clone {repo}: {last}");
    let passing = [
        "Failed to connect",
        "Connection timed out",
        "Connection reset",
        "Could not connect",
        "early EOF",
        "RPC failed",
        "returned error: 5",
        "unexpected disconnect",
        "Operation timed out",
        "Operation too slow",
    ];
    if passing.iter().any(|text| has(text)) {
        Failure::Passing(why)
    } else {
        Failure::Lasting(why)
    }
}

/// Return once `dir` holds more than [`SIZE`].
async fn too_big(dir: &Path) {
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let dir = dir.to_path_buf();
        let size = tokio::task::spawn_blocking(move || size(&dir)).await;
        if size.is_ok_and(|size| size > SIZE) {
            return;
        }
    }
}

fn size(path: &Path) -> u64 {
    let Ok(meta) = path.symlink_metadata() else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    let entries = std::fs::read_dir(path).into_iter().flatten().flatten();
    entries.map(|entry| size(&entry.path())).sum()
}

/// A process group, stopped as a whole when this is dropped.
struct Group(Option<i32>);

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(id) = self.0 {
            let _ = killpg(Pid::from_raw(id), Signal::SIGKILL);
        }
    }
}

/// Whether Git takes `branch` as a branch name, by `git check-ref-format`.
fn branch_ok(branch: &str) -> bool {
    let bad_char = |c: char| c.is_control() || c.is_whitespace() || "~^:?*[\\".contains(c);
    !branch.is_empty()
        && branch.len() <= 255
        && branch != "@"
        && !branch.starts_with(['-', '/', '.'])
        && !branch.ends_with(['/', '.'])
        && !branch.ends_with(".lock")
        && !["..", "@{", "//", "/.", ".lock/"]
            .iter()
            .any(|bad| branch.contains(bad))
        && !branch.chars().any(bad_char)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_branch_is_checked_as_git_would() {
        for good in ["main", "feature/x-1", "release-2.0", "ünïcode"] {
            assert!(branch_ok(good), "{good}");
        }
        for bad in [
            "",
            "-x",
            "--upload-pack=x",
            "a..b",
            "a b",
            "a\tb",
            "x.lock",
            "a/.b",
            "a//b",
            "a@{1}",
            "@",
            "x:y",
            "x~1",
            "x^",
            "x?",
            "a\\b",
            "end/",
            "end.",
        ] {
            assert!(!branch_ok(bad), "{bad:?}");
        }
    }

    #[test]
    fn only_a_plain_https_address_is_taken() {
        let ok = |repo: &str| Source::new(repo, "main", None).is_ok();
        assert!(ok("https://github.com/o/r.git"));
        for bad in [
            "http://github.com/o/r",
            "file:///etc",
            "ssh://git@github.com/o/r",
            "ext::sh -c touch% /tmp/x",
            "https://user:pass@github.com/o/r",
            "https://github.com/o/r?x=1",
            "https://github.com/o/r#x",
            "-u https://x",
        ] {
            assert!(!ok(bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn a_host_on_a_private_network_is_refused() {
        for repo in [
            "https://127.0.0.1/r",
            "https://localhost/r",
            "https://[::1]/r",
        ] {
            let source = Source::new(repo, "main", None).unwrap();
            let refused = source.pinned().await;
            assert!(matches!(refused, Err(Failure::Lasting(_))), "{repo}");
        }
    }

    /// The whole way, address rules and all, which the other tests stand in
    /// for.
    #[tokio::test]
    #[ignore = "needs the internet"]
    async fn a_public_repository_is_cloned() {
        let work = tempfile::tempdir().unwrap();
        let run = |repo: &str, branch: &str| Run {
            id: String::new(),
            title: String::new(),
            coordinator: false,
            project: None,
            delegated: false,
            repo: repo.into(),
            branch: branch.into(),
            model: String::new(),
            effort: None,
            status: api::Status::Running,
            asks: None,
            problem: None,
            commands: Vec::new(),
            subagent_names: Default::default(),
            updated_at: 0,
        };
        let public = "https://github.com/octocat/Hello-World";
        let made = prepare(&run(public, "master"), 3, work.path(), None, None, None).await;
        let made = made.unwrap_or_else(|why| panic!("{why}"));
        assert!(made.path.join("README").is_file());
        assert_eq!(made.made_after, 3);

        for (repo, branch, why) in [
            (public, "no-such-branch", "has no branch named"),
            (
                "https://github.com/octocat/no-such-repo",
                "main",
                "is private",
            ),
            ("https://github.com/octocat", "main", "no such repository"),
        ] {
            let work = tempfile::tempdir().unwrap();
            let Err(said) = prepare(&run(repo, branch), 0, work.path(), None, None, None).await
            else {
                panic!("{repo} {branch} was cloned");
            };
            println!("{said}");
            assert!(said.contains(why), "{said}");
        }
    }
}
