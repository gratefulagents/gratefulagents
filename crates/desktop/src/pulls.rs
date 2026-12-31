//! Pull requests opened in this conversation, not just the one (if any) on
//! the branch checked out now. Replaying the run finds them on either machine.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use gpui_kit::{Context, Task};
use runner_core::commands::{ended_in, session_of};
use runner_core::event::{Call, Event, Sender, ToolStatus};
use runner_core::github::{self, Api, PullState, SITE, pull_link};
use runner_core::tools::visible;
use serde_json::Value;

use crate::app::{Abort, App};
use crate::commands::plain;
use crate::git;
use crate::runs::Place;
use crate::ship::Pulled;

#[derive(Default)]
pub struct Pulls {
    all: Vec<Created>,
    // The run and a subagent can use the same call id.
    calls: HashMap<(String, String), Opening>,
    sessions: HashMap<u32, Opening>,
    reading: Option<Task<()>>,
}

pub struct Created {
    pub repo: String,
    pub number: u64,
    pub title: String,
    pub details: Option<Pulled>,
    again: Option<Instant>,
    at: usize,
    undone: bool,
}

impl Created {
    pub fn url(&self) -> String {
        format!("{SITE}/{}/pull/{}", self.repo, self.number)
    }

    pub fn state(&self) -> Option<&'static str> {
        let pull = &self.details.as_ref()?.pull;
        Some(match pull.state {
            PullState::Closed if pull.merged => "Merged",
            PullState::Closed => "Closed",
            PullState::Open if pull.draft => "Draft",
            PullState::Open => "Open",
        })
    }
}

impl Pulls {
    pub fn shown(&self) -> impl Iterator<Item = &Created> {
        self.all.iter().rev().filter(|one| !one.undone)
    }

    pub fn undone(&mut self, hidden: &[bool]) {
        for one in &mut self.all {
            one.undone = hidden[one.at];
        }
    }

    pub fn saved(&mut self, event: &Event, at: usize) {
        let (by, event) = match event {
            Event::Subagent {
                call_id,
                event,
                from: Sender::Itself,
            } => (call_id.as_str(), event.as_ref()),
            other => ("", other),
        };
        match event {
            Event::Assistant { text, calls, .. } => {
                // Scripts may capture the URL rather than print it. Don't pick
                // up links the agent is just discussing or reviewing.
                for line in text.lines().filter(|line| line.contains("/pull/")) {
                    if reports_creation(line) {
                        self.links(line, "", at);
                    }
                }
                for call in calls {
                    if let Some(opening) = Opening::of(call, &self.sessions) {
                        self.calls.insert((by.into(), call.id.clone()), opening);
                    }
                }
            }
            Event::ToolResult {
                call_id,
                status,
                output,
                ..
            } if !self.calls.is_empty() => {
                let Some(opening) = self.calls.remove(&(by.into(), call_id.clone())) else {
                    return;
                };
                if matches!(status, ToolStatus::Ok | ToolStatus::Running) {
                    self.output(output, &opening.title, at);
                }
                if *status == ToolStatus::Running
                    && let Some(id) = session_of(output)
                {
                    self.sessions.insert(id, opening);
                } else if let Some((id, _)) = ended_in(output) {
                    self.sessions.remove(&id);
                }
            }
            Event::CommandOutput {
                session, output, ..
            } => {
                if let Some(opening) = self.sessions.get(session).cloned() {
                    self.output(output, &opening.title, at);
                }
            }
            Event::CommandEnded { status, text, .. } => {
                if let Some((id, _)) = ended_in(text)
                    && let Some(opening) = self.sessions.remove(&id)
                    && *status == ToolStatus::Ok
                {
                    let output = text.split_once('\n').map_or("", |(_, body)| body);
                    self.output(output, &opening.title, at);
                }
            }
            _ => {}
        }
    }

    fn output(&mut self, text: &str, title: &str, at: usize) {
        let text = plain(text);
        // GitHub's response can mention other PRs in the body. Read only
        // the returned PR itself, before the shell's exit status.
        if text.trim_start().starts_with('{')
            && let Some(Ok(value)) = serde_json::Deserializer::from_str(&text)
                .into_iter::<Value>()
                .next()
        {
            let pr = value
                .pointer("/data/createPullRequest/pullRequest")
                .unwrap_or(&value);
            let url = pr["html_url"].as_str().or_else(|| pr["url"].as_str());
            if let Some(url) = url {
                self.links(url, pr["title"].as_str().unwrap_or(title), at);
            }
        } else {
            self.links(&text, title, at);
        }
    }

    fn links(&mut self, text: &str, title: &str, at: usize) {
        for word in text.split_whitespace() {
            let word = word.rsplit_once("](").map_or(word, |(_, target)| target);
            let url = word
                .trim_start_matches(['(', '<', '`', '*', '\'', '"'])
                .trim_end_matches(|c| ".,;:!)]>`*'\"".contains(c));
            let Some((repo, number)) = pull_link(url) else {
                continue;
            };
            if self
                .shown()
                .any(|one| one.number == number && one.repo.eq_ignore_ascii_case(repo))
            {
                continue;
            }
            self.all.push(Created {
                repo: repo.into(),
                number,
                title: visible(title.trim()),
                at,
                undone: false,
                details: None,
                again: None,
            });
        }
    }
}

fn reports_creation(line: &str) -> bool {
    let start = line
        .trim_start_matches([' ', '-', '*'])
        .to_ascii_lowercase();
    let start = start.strip_prefix("i ").unwrap_or(&start);
    let Some(what) = start
        .strip_prefix("created")
        .or_else(|| start.strip_prefix("opened"))
    else {
        return start.starts_with("pr created:") || start.starts_with("pull request opened:");
    };
    let what = what.trim_start_matches([' ', '*', ':']);
    let what = what
        .strip_prefix("a ")
        .or_else(|| what.strip_prefix("the "))
        .unwrap_or(what);
    let what = what
        .strip_prefix("draft ")
        .unwrap_or(what)
        .trim_start_matches(['[', '*', '<', '`']);
    what.starts_with("pr ")
        || what.starts_with("pr]")
        || what.starts_with("pr:")
        || what.starts_with("pull request")
        || what.starts_with(SITE)
        || what.starts_with('#')
}

impl App {
    /// Only while the overview of this run is on screen. A link works even
    /// when there is no checkout, no access to GitHub, or no network.
    pub(crate) fn refresh_pulls(&self, cx: &mut Context<Self>) {
        let (Some(shown), Some(run)) = (&self.shown, self.shown_run(cx)) else {
            return;
        };
        let pulls = &shown.read(cx).pulls;
        if pulls.reading.is_some() {
            return;
        }
        let now = Instant::now();
        let due = pulls.all.iter().enumerate().rev().find(|(_, one)| {
            !one.undone
                && one.again.is_none_or(|time| time <= now)
                && !one.details.as_ref().is_some_and(|d| d.pull.merged)
        });
        let Some((index, one)) = due else { return };
        let (repo, number) = (one.repo.clone(), one.number);
        let (home, folder) = (self.home.clone(), run.folder.clone());
        let cloud = self.runs.cloud().clone();
        let id = run.id.clone();
        let read = tokio::spawn(async move {
            // Never use a URL from the chat as a request or spend the user's
            // token on a repository other than the one they chose.
            let remote = match id.place {
                Place::Here => git::remote(&folder?, &home).await?,
                Place::Cloud => cloud
                    .runs()
                    .borrow()
                    .iter()
                    .find(|r| r.id == id.id)?
                    .repo
                    .clone(),
            };
            if !git::key(&remote).eq_ignore_ascii_case(&format!("github.com/{repo}")) {
                return None;
            }
            let github = cloud.borrow_github().await.ok().flatten();
            let token = github.as_ref().map_or("", |g| g.token.as_str());
            let api = Api::new(github::API).ok()?;
            let pull = api.pull(token, &repo, number).await.ok()?;
            let details = Pulled::read(&api, token, &repo, pull).await;
            Some((details, !token.is_empty()))
        });
        let stop = Abort(read.abort_handle());
        shown.update(cx, |shown, cx| {
            shown.pulls.reading = Some(cx.spawn(async move |this, cx| {
                let _stop = stop;
                let result = read.await.ok().flatten();
                this.update(cx, |this, cx| {
                    this.pulls.reading = None;
                    // Entries are only appended or hidden, never reordered.
                    let one = &mut this.pulls.all[index];
                    let fast =
                        matches!(&result, Some((d, true)) if d.pull.state == PullState::Open);
                    one.again =
                        Some(Instant::now() + Duration::from_secs(if fast { 45 } else { 300 }));
                    one.details = result.map(|(details, _)| details);
                    cx.notify();
                })
                .ok();
            }));
        });
    }
}

#[derive(Clone, Default)]
struct Opening {
    title: String,
}

impl Opening {
    fn of(call: &Call, sessions: &HashMap<u32, Self>) -> Option<Self> {
        match call.name.as_str() {
            "shell" | "monitor" => Self::command(call.arguments["command"].as_str()?),
            "write_stdin" => {
                let session = call.arguments["session_id"].as_u64()?.try_into().ok()?;
                sessions.get(&session).cloned()
            }
            name if name.rsplit("__").next() == Some("create_pull_request") => Some(Self {
                title: call.arguments["title"].as_str().unwrap_or_default().into(),
            }),
            _ => None,
        }
    }

    fn command(command: &str) -> Option<Self> {
        if !command.contains("gh") && !command.contains("curl") {
            return None;
        }
        let words = shlex::split(command)?;
        let words: Vec<_> = words.iter().map(String::as_str).collect();
        for (i, word) in words.iter().enumerate() {
            let tool = word
                .rsplit("$(")
                .next()?
                .rsplit('/')
                .next()?
                .trim_start_matches('(');
            let mut args = &words[i + 1..];
            if tool == "gh" {
                args = match args {
                    ["-R" | "--repo", _, rest @ ..] => rest,
                    [arg, rest @ ..] if arg.starts_with("--repo=") => rest,
                    _ => args,
                };
                if let ["pr", "create", flags @ ..] = args {
                    if flags.contains(&"--dry-run") || flags.contains(&"--web") {
                        return None;
                    }
                    let title = flags.iter().enumerate().find_map(|(at, flag)| match *flag {
                        "--title" | "-t" => flags.get(at + 1).copied(),
                        other => other.strip_prefix("--title="),
                    });
                    return Some(Self {
                        title: title.unwrap_or_default().into(),
                    });
                }
            }
            if (tool == "gh" && args.first() == Some(&"api")) || tool == "curl" {
                let pulls = args.iter().any(|arg| arg.ends_with("/pulls"));
                let post = !args.contains(&"GET")
                    && !args.contains(&"-XGET")
                    && args.iter().any(|arg| {
                        matches!(*arg, "POST" | "-XPOST" | "--method=POST")
                            || match tool {
                                "gh" => matches!(
                                    *arg,
                                    "-f" | "-F" | "--field" | "--raw-field" | "--input"
                                ),
                                _ => matches!(*arg, "-d" | "--data" | "--data-raw" | "--json"),
                            }
                    });
                if (pulls && post) || args.iter().any(|arg| arg.contains("createPullRequest")) {
                    return Some(Self::default());
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const URL: &str = "https://github.com/acme/web/pull/7";

    fn assistant(text: &str, calls: Value) -> Event {
        serde_json::from_value(json!({"type":"assistant", "text":text, "calls":calls})).unwrap()
    }

    fn call(name: &str, arguments: Value) -> Event {
        assistant(
            "",
            json!([{"name": name, "arguments": arguments, "id":"one"}]),
        )
    }

    fn shell(command: &str) -> Event {
        call("shell", json!({"command": command}))
    }

    fn result(status: ToolStatus, output: &str) -> Event {
        Event::ToolResult {
            call_id: "one".into(),
            status,
            output: output.into(),
            images: vec![],
            subagent: None,
            page: None,
        }
    }

    fn replay(events: &[Event]) -> Pulls {
        let mut pulls = Pulls::default();
        for (at, event) in events.iter().enumerate() {
            pulls.saved(event, at);
            if matches!(event, Event::Undone { .. } | Event::Redone) {
                pulls.undone(&runner_core::event::hidden(&events[..=at]));
            }
        }
        pulls
    }

    #[test]
    fn every_creation_in_the_chat_once_even_after_switching_branches() {
        let mut events = vec![
            Event::user("First"),
            shell("git push && gh pr create --draft --title 'Fix the clock' --body 'For February'"),
            result(
                ToolStatus::Ok,
                &format!("\x1b[32m{URL}\x1b[0m\n[exit status: 0]"),
            ),
            assistant(
                "Created **[PR #7](https://github.com/Acme/Web/pull/7)**.",
                json!([]),
            ),
            Event::user("Next"),
            shell("git switch other && gh -R acme/docs pr create -t 'Document it'"),
            result(ToolStatus::Ok, "https://github.com/acme/docs/pull/7"),
        ];
        let pulls = replay(&events);
        let titles: Vec<_> = pulls.shown().map(|p| p.title.as_str()).collect();
        assert_eq!(titles, ["Document it", "Fix the clock"]);
        events.push(Event::Undone {
            from: 5,
            files: vec![],
            tree: None,
        });
        let pulls = replay(&events);
        assert_eq!(pulls.shown().map(Created::url).collect::<Vec<_>>(), [URL]);
        events.push(Event::Redone);
        assert_eq!(replay(&events).shown().count(), 2);
    }

    #[test]
    fn subagents_and_commands_that_finish_later() {
        let sub = |event| Event::Subagent {
            call_id: "helper".into(),
            event: Box::new(event),
            from: Sender::Itself,
        };
        let pulls = replay(&[
            sub(shell("gh pr create --title='Fix the clock'")),
            shell("gh pr view 9"),
            result(ToolStatus::Ok, "https://github.com/acme/web/pull/9"),
            sub(result(ToolStatus::Running, "[still running, session_id 3]")),
            sub(call("write_stdin", json!({"session_id":3}))),
            sub(result(
                ToolStatus::Ok,
                &format!("{URL}\n[session_id 3 is over: exit status: 0]"),
            )),
            shell("gh pr create --fill"),
            result(ToolStatus::Running, "[still running, session_id 8]"),
            Event::CommandEnded {
                command: "gh pr create --fill".into(),
                status: ToolStatus::Ok,
                how: "exit status: 0".into(),
                text: "A command ended: gh pr create --fill\nhttps://github.com/acme/web/pull/8\n[session_id 8 is over: exit status: 0]"
                    .into(),
            },
        ]);
        assert_eq!(pulls.shown().map(|p| p.number).collect::<Vec<_>>(), [8, 7]);
        assert_eq!(pulls.all[0].title, "Fix the clock");
    }

    #[test]
    fn api_mcp_and_explicit_creation_reports() {
        let pulls = replay(&[
            shell("gh api --method POST repos/acme/web/pulls --input /tmp/body"),
            result(
                ToolStatus::Ok,
                &format!(
                    "{}\n[exit status: 0]",
                    json!({
                        "html_url":URL, "body":"Related: https://github.com/acme/web/pull/6 "
                    })
                ),
            ),
            call(
                "mcp__github__create_pull_request",
                json!({"title":"Add a test"}),
            ),
            result(
                ToolStatus::Ok,
                r#"{"url":"https://github.com/acme/web/pull/8"}"#,
            ),
            assistant(
                "I opened a draft [PR](https://github.com/acme/web/pull/9).",
                json!([]),
            ),
        ]);
        assert_eq!(
            pulls.shown().map(|p| p.number).collect::<Vec<_>>(),
            [9, 8, 7]
        );
    }

    #[test]
    fn mentions_lookups_and_failures_are_not_creations() {
        let pulls = replay(&[
            Event::user(format!("Created {URL}")),
            assistant(&format!("Created tests for [PR #7]({URL})."), json!([])),
            assistant(&format!("Reviewed [PR #7]({URL})."), json!([])),
            shell("gh pr view 7"),
            result(ToolStatus::Ok, URL),
            shell("gh api -X GET repos/acme/web/pulls -f state=open"),
            result(ToolStatus::Ok, URL),
            shell("curl -f https://api.github.com/repos/acme/web/pulls"),
            result(ToolStatus::Ok, URL),
            shell("gh pr create --dry-run"),
            result(ToolStatus::Ok, URL),
            shell("gh pr create"),
            result(ToolStatus::Error, &format!("Already exists: {URL}")),
            shell("cat README.md"),
            result(ToolStatus::Ok, URL),
        ]);
        assert!(pulls.shown().next().is_none());
        for bad in [
            "https://github.com.evil/acme/web/pull/7",
            "https://user@github.com/acme/web/pull/7",
            "https://github.com/acme/../pull/7",
            "https://github.com/acme/web/issues/7",
            "https://github.com/acme/web/pull/0",
            "https://github.com/acme/web/pull/7?key=abc",
            "https://elsewhere.invalid/?https://github.com/acme/web/pull/7",
        ] {
            let pulls = replay(&[shell("gh pr create"), result(ToolStatus::Ok, bad)]);
            assert!(pulls.shown().next().is_none(), "{bad}");
        }
    }
}
