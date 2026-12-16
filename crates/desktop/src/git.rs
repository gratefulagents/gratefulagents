//! What the cloud can use of a folder on this Mac: its repository's public
//! address and branch, and whether it has work the cloud cannot see.
//!
//! Git runs under the agent's own limits where the system enforces them, so
//! a folder's own Git settings cannot make it change its history, reach the
//! app's data, or send anything beyond this machine.

use std::path::Path;

use runner_core::sandbox::{self, Sandbox};
use tokio::process::Command;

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
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(std::time::Duration::from_secs(5), command.output());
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
}
