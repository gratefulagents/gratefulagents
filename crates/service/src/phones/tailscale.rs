//! Tailscale leads phones to this Mac, asked through its own command line. The
//! address it gives works from anywhere and over HTTPS, but only for devices
//! in the user's own network there.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use runner_core::tools::visible;
use runner_core::words::quoted;
use serde::Deserialize;
use serde_json::Value;
use tokio::io::AsyncReadExt as _;
use tokio::process::Command;

use super::Problem;

/// Where its program is, by how it was installed.
pub(super) const PROGRAMS: [&str; 3] = [
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    "/usr/local/bin/tailscale",
    "/opt/homebrew/bin/tailscale",
];
/// How long it may take to answer, and to get a certificate.
const PATIENCE: Duration = Duration::from_secs(15);
const CERTIFIED: Duration = Duration::from_secs(120);
/// How long until it has named the page where the user has to allow something
/// first. After that it waits for them.
const NAMED: Duration = Duration::from_secs(5);

const DOWNLOAD: &str = "https://tailscale.com/download/mac";
/// Its website, where some things need the user, and the pages for that.
const SITE: &str = "https://login.tailscale.com/";
const MACHINES: &str = "https://login.tailscale.com/admin/machines";
const DNS: &str = "https://login.tailscale.com/admin/dns";

/// What `tailscale status` says, as far as it matters here.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Status {
    backend_state: String,
    #[serde(rename = "Self")]
    this: Option<Node>,
    /// The names it can get certificates for.
    cert_domains: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct Node {
    #[serde(rename = "DNSName", default)]
    name: String,
}

/// Have it lead the user's devices to `port` of this Mac. Returns the address
/// that does, with the same port. It remembers that by itself, also after a
/// restart.
pub(super) async fn lead(programs: &[PathBuf], port: u16) -> Result<String, Problem> {
    let mut wrong = None;
    for program in programs.iter().filter(|program| program.exists()) {
        match lead_with(program, port).await {
            Ok(address) => return Ok(address),
            Err(problem) => wrong = wrong.or(Some(problem)),
        }
    }
    Err(wrong.unwrap_or_else(|| {
        problem(
            "Install Tailscale on this Mac and sign in to it. Then check again.",
            Some(DOWNLOAD),
        )
    }))
}

/// Have it lead to `port` no more.
pub(super) async fn close(programs: &[PathBuf], port: u16) {
    let ours = format!("--https={port}");
    for program in programs.iter().filter(|program| program.exists()) {
        // It complains if it led nowhere, and nothing listens in any case.
        let _ = ask(program, &["serve", &ours, "off"], PATIENCE).await;
    }
}

async fn lead_with(program: &Path, port: u16) -> Result<String, Problem> {
    let said = ask(program, &["status", "--json", "--peers=false"], PATIENCE).await;
    let status = said.and_then(|said| serde_json::from_str(&said).map_err(|_| said));
    let status: Status = status.map_err(|said| {
        let text = match is_denied(&said) {
            // As it did for a while in 2026.
            true => {
                "This version of Tailscale answers only administrators of this Mac, and you are \
                 not one here. Update it, then check again."
            }
            false => "Tailscale isn’t running on this Mac. Open it, then check again.",
        };
        problem(&with(text, &said), None)
    })?;
    ready(&status.backend_state)?;
    let name = status.this.map(|this| this.name).unwrap_or_default();
    let name = name.trim_end_matches('.').to_owned();
    let certified = status.cert_domains.is_some_and(|all| all.contains(&name));
    // The port is this user's alone, so this takes nothing else's place.
    // Tailscale cannot open it to the public either, as it can a few others.
    let ours = format!("--https={port}");
    let here = format!("http://127.0.0.1:{port}");
    let patience = if certified { PATIENCE } else { NAMED };
    let led = ask(program, &["serve", "--bg", "--yes", &ours, &here], patience).await;
    let said = led.as_ref().unwrap_or_else(|said| said);
    // It can also end well with no more than that page.
    if let Some(page) = said.split_whitespace().find(|word| word.starts_with(SITE)) {
        let text = "Your Tailscale network has yet to allow a secure address for this Mac. Allow \
                    it on Tailscale’s page, then check again.";
        return Err(problem(text, Some(page)));
    }
    if !certified {
        let text = "This Mac needs a secure address. Turn on MagicDNS and HTTPS certificates in \
                    the DNS settings of your Tailscale network, then check again.";
        return Err(problem(text, Some(DNS)));
    }
    if led.is_err() && !is_denied(said) {
        let text = "Tailscale did not make an address for this Mac.";
        return Err(problem(&with(text, said), None));
    }
    // Who may not have it lead anywhere can still see where it does.
    if led.is_err() && !leads(program, &format!("{name}:{port}"), &here).await {
        let text = "Only administrators of this Mac can have Tailscale make an address, and you \
                    are not one here. Have one run this in Terminal, once. Then check again.";
        return Err(Problem {
            command: Some(format!("{} serve --bg {ours} {here}", program.display())),
            ..problem(text, None)
        });
    }
    // It gets the certificate only as the first phone comes, which then waits
    // for it. This has it do that now.
    let (program, of) = (program.to_owned(), name.clone());
    tokio::spawn(async move {
        let _ = ask(&program, &["cert", "--cert-file=-", &of], CERTIFIED).await;
    });
    Ok(format!("https://{name}:{port}"))
}

/// Whether `said` is that it does not take that from this user, for which each
/// version has other words.
fn is_denied(said: &str) -> bool {
    said.to_lowercase().contains("denied")
}

/// Whether it leads from `address` to `here` by now.
async fn leads(program: &Path, address: &str, here: &str) -> bool {
    let said = ask(program, &["serve", "status", "--json"], PATIENCE).await;
    let told: Option<Value> = said.ok().and_then(|said| serde_json::from_str(&said).ok());
    told.is_some_and(|told| told["Web"][address]["Handlers"]["/"]["Proxy"] == here)
}

/// What it needs before it can lead anywhere, by the `state` it is in.
fn ready(state: &str) -> Result<(), Problem> {
    let (text, link) = match state {
        "Running" => return Ok(()),
        "NeedsLogin" => ("Sign in to Tailscale on this Mac, then check again.", None),
        "NeedsMachineAuth" => (
            "Your Tailscale network has yet to approve this Mac. Approve it there, then check \
             again.",
            Some(MACHINES),
        ),
        "NoState" | "Starting" => (
            "Tailscale is still starting. Check again in a moment.",
            None,
        ),
        _ => ("Turn on Tailscale on this Mac, then check again.", None),
    };
    Err(problem(text, link))
}

fn problem(text: &str, link: Option<&str>) -> Problem {
    Problem {
        text: text.into(),
        link: link.map(Into::into),
        command: None,
    }
}

/// `text`, and what Tailscale itself said about it.
fn with(text: &str, said: &str) -> String {
    let said: String = quoted(&visible(said)).chars().take(300).collect();
    match said.as_str() {
        "" => text.into(),
        said => format!("{text} It said: {said}"),
    }
}

/// What `program` prints to `args`, or what it said by when it failed or took
/// too long.
async fn ask(program: &Path, args: &[&str], patience: Duration) -> Result<String, String> {
    let mut command = Command::new(program);
    command
        .args(args)
        // That of the Mac app would open its window instead.
        .env("TAILSCALE_BE_CLI", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    let pipes = child.stdout.take().zip(child.stderr.take());
    let (mut stdout, mut stderr) = pipes.expect("both are pipes");
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let done = async {
        let _ = tokio::join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err));
        child.wait().await.is_ok_and(|status| status.success())
    };
    let done = tokio::time::timeout(patience, done).await;
    let [out, err] = [&out, &err].map(|said| String::from_utf8_lossy(said));
    match done {
        Ok(true) => Ok(out.into_owned()),
        _ => Err(format!("{err} {out}")),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use tempfile::TempDir;

    use super::*;

    const PAGE: &str = "https://login.tailscale.com/f/serve?node=n1";

    /// A stand-in for it that knows the names in `certified`, and does `serve`
    /// to have it lead somewhere.
    fn stand_in(certified: &str, serve: &str) -> (TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("tailscale");
        let script = format!(
            r#"#!/bin/sh
case "$1" in
  status) echo '{{"BackendState":"Running","Self":{{"DNSName":"my-mac.example.ts.net."}},
                 "CertDomains":{certified}}}' ;;
  serve) {serve} ;;
esac"#
        );
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, PermissionsExt::from_mode(0o755)).unwrap();
        (dir, program)
    }

    async fn wrong(certified: &str, serve: &str) -> Problem {
        let (_dir, program) = stand_in(certified, serve);
        lead_with(&program, 1).await.unwrap_err()
    }

    #[tokio::test]
    async fn it_is_said_where_the_user_has_to_allow_an_address() {
        let names = format!("echo 'To enable, visit:'; echo '    {PAGE}'");
        // It waits for them there, or ends as if all were well.
        for serve in [format!("{names}; exec sleep 60"), names] {
            let problem = wrong("null", &serve).await;
            assert_eq!(problem.link.as_deref(), Some(PAGE), "{serve}");
            assert!(problem.text.contains("yet to allow"), "{}", problem.text);
        }
        // One it made with no certificate is of no use to a browser.
        let problem = wrong("[]", "true").await;
        assert_eq!(problem.link.as_deref(), Some(DNS));
    }

    #[tokio::test]
    async fn what_it_says_itself_is_passed_on() {
        let serve = r"printf 'error: port\n in use\033[2J' >&2; exit 1";
        let problem = wrong(r#"["my-mac.example.ts.net"]"#, serve).await;
        let said = "It said: error: port in use\\u{1b}[2J";
        assert!(problem.text.ends_with(said), "{}", problem.text);
        assert_eq!(problem.link, None);
    }

    /// Each user of a Mac may ask it how it is, but only some what to do.
    #[tokio::test]
    async fn an_administrator_can_do_it_for_another_user() {
        let names = r#"["my-mac.example.ts.net"]"#;
        let serve = |led: &str| {
            let web = format!(
                r#"{{"Web":{{"my-mac.example.ts.net:{led}":{{"Handlers":
                    {{"/":{{"Proxy":"http://127.0.0.1:{led}"}}}}}}}}}}"#
            );
            format!(
                "[ \"$2\" = status ] && echo '{web}' && exit
                 echo 'Access denied: serve config denied' >&2; exit 1"
            )
        };
        // It leads to another user so far.
        let (_dir, program) = stand_in(names, &serve("2"));
        let problem = lead_with(&program, 1).await.unwrap_err();
        assert!(problem.text.contains("administrators"), "{}", problem.text);
        let run = "serve --bg --https=1 http://127.0.0.1:1";
        let run = format!("{} {run}", program.display());
        assert_eq!((problem.command, problem.link), (Some(run), None));

        let (_dir, program) = stand_in(names, &serve("1"));
        let address = lead_with(&program, 1).await;
        assert_eq!(address.unwrap(), "https://my-mac.example.ts.net:1");
    }

    #[tokio::test]
    async fn a_version_that_answers_administrators_alone_is_to_be_updated() {
        let (_dir, program) = stand_in("[]", "true");
        let said = "Permission denied: the Tailscale CLI is only available to users in the \
                    \"admin\" group.";
        std::fs::write(&program, format!("#!/bin/sh\necho '{said}' >&2; exit 1")).unwrap();
        let problem = lead_with(&program, 1).await.unwrap_err();
        assert!(problem.text.contains("Update it"), "{}", problem.text);
    }

    #[test]
    fn it_has_to_be_running() {
        assert_eq!(ready("Running"), Ok(()));
        for (state, needs) in [
            ("NeedsLogin", "Sign in to Tailscale"),
            ("NeedsMachineAuth", "Approve it"),
            ("Starting", "in a moment"),
            ("Stopped", "Turn on Tailscale"),
        ] {
            let text = ready(state).unwrap_err().text;
            assert!(text.contains(needs), "{state}: {text}");
        }
    }
}
