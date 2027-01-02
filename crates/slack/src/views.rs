//! The owner's Home tab and modals. Keep names and code in literal text elements:
//! even a patch containing Slack mentions or code fences should read as written.

use api::{Run, Status};
use runner_core::changes::{Changed, Changes};
use runner_core::tools::visible;
use serde_json::{Value, json};

use crate::{Project, on_repository};

fn plain(text: &str) -> Value {
    json!({"type": "plain_text", "text": text, "emoji": false})
}

fn bold(text: &str) -> Value {
    json!({"type": "text", "text": text, "style": {"bold": true}})
}

fn section(text: &str) -> Value {
    json!({"type": "section", "text": plain(text)})
}

fn context(text: &str) -> Value {
    json!({"type": "context", "elements": [plain(text)]})
}

fn button(action: &str, label: &str, value: &str) -> Value {
    json!({"type": "button", "action_id": action, "text": plain(label), "value": value})
}

// Keep both the owner and the distinguishing end of a long name.
fn name(text: &str, max: usize) -> String {
    let shown = visible(&text.replace(['\n', '\t'], " "));
    let len = shown.chars().count();
    if len <= max {
        return shown;
    }
    let tail = (max - 1) / 2;
    let mut short: String = shown.chars().take(max - tail - 1).collect();
    short.push('…');
    short.extend(shown.chars().skip(len - tail));
    short
}

fn target(repo: &str, branch: &str) -> String {
    if repo.is_empty() {
        return "No repository attached".into();
    }
    // Run.repo is a clone URL. Never show its authority or query string.
    let repo = repo.split(['?', '#']).next().unwrap_or_default();
    let path = match repo.split_once("://") {
        Some((_, rest)) => rest.split_once('/').map_or("Repository", |(_, path)| path),
        None => repo,
    };
    let path = path.trim_end_matches('/');
    let repo = name(path.strip_suffix(".git").unwrap_or(path), 75);
    if branch.is_empty() {
        repo
    } else {
        format!("{repo} on {}", name(branch, 60))
    }
}

fn place(run: &Run) -> String {
    match run.coordinator {
        true => "Project conversation".into(),
        false => target(&run.repo, &run.branch),
    }
}

fn title(run: &Run) -> String {
    let title = api::title(&run.title);
    if title.is_empty() {
        "Untitled run".into()
    } else {
        name(&title, 80)
    }
}

fn active(run: &Run) -> bool {
    matches!(run.status, Status::Running | Status::Asking)
}

fn asking(run: &Run) -> bool {
    run.status == Status::Asking || run.status == Status::Running && run.asks.is_some()
}

fn summary(run: &Run) -> [Value; 2] {
    let status = match run.status {
        Status::Running if !asking(run) => "🟢 Running",
        Status::Running | Status::Asking => "🟡 Needs approval",
        Status::Done => "✓ Done",
        Status::Stopped => "Stopped",
        Status::Limit => "Stopped after repeating a step",
        Status::Failed => "🔴 Failed",
        Status::Interrupted => "Interrupted",
        Status::Moved => "Moved to your Mac",
    };
    let mut heading = vec![bold(&title(run))];
    if run.updated_at > 0 {
        heading.push(json!({
            "type": "date", "timestamp": run.updated_at / 1000, "format": "  ·  updated {ago}"
        }));
    }
    [
        json!({"type": "rich_text", "elements": [{"type": "rich_text_section", "elements": heading}]}),
        context(&format!("{status}  ·  {}", place(run))),
    ]
}

fn controls(run: &Run) -> Value {
    let title = title(run);
    let control = |action: &str, label: &str| {
        let mut button = button(action, label, &run.id);
        button["accessibility_label"] = json!(name(&format!("{label}: {title}"), 75));
        button
    };
    let status = if asking(run) {
        "DM me the request"
    } else {
        "DM me an update"
    };
    let mut buttons = vec![control("status", status)];
    if run.status != Status::Moved {
        let label = if active(run) { "Steer" } else { "Resume" };
        buttons.push(control("resume", label));
        if on_repository(run) {
            buttons.push(control("changes", "Review changes"));
        }
    }
    if active(run) {
        let mut stop = control("stop", "Stop");
        stop["style"] = json!("danger");
        stop["confirm"] = json!({
            "title": plain("Stop this run?"),
            "text": plain(&format!("gratefulagents will stop working on “{title}”. You can resume it later.")),
            "confirm": plain("Stop run"), "deny": plain("Cancel"), "style": "danger"
        });
        buttons.push(stop);
    } else if run.status != Status::Moved && on_repository(run) {
        buttons.push(control("test", "Run tests"));
        buttons.push(control("pr", "Draft PR"));
    }
    json!({"type": "actions", "elements": buttons})
}

const NO_REPOS: &str =
    "Each run starts in an empty folder. To work on a repository, ask me to clone it in your task.";

pub struct Entry {
    pub run: Run,
    pub channel: String,
    pub thread: String,
    pub current: bool,
    pub prs: String,
}

pub fn home(
    repos: &[String],
    branch: &str,
    project: Option<Project<'_>>,
    runs: &[Entry],
    drafts: i64,
) -> Value {
    let heading = match project {
        Some(project) => format!("{}  ·  Slack runs", name(project.title, 100)),
        None => "Your Slack runs".into(),
    };
    let mut blocks = vec![json!({"type": "header", "text": plain(&heading)})];
    let mut new = button("new", "New run", "new");
    new["style"] = json!("primary");
    if let Some(repo) = repos.first() {
        let mut defaults = format!("Default: {}", target(repo, branch));
        if repos.len() > 1 {
            defaults.push_str(&format!("  ·  {} repositories available", repos.len()));
        }
        blocks.push(context(&defaults));
    } else {
        blocks.push(context(NO_REPOS));
    }
    if let Some(project) = project {
        blocks.push(context(&project.hint().replace('`', "")));
    }
    let buttons = [new, button("refresh", "Refresh", "refresh")];
    blocks.push(json!({"type": "actions", "elements": buttons}));
    if drafts > 0 {
        let noun = if drafts == 1 { "reply" } else { "replies" };
        blocks.push(section(&format!(
            "Review {drafts} draft {noun} in your DMs with gratefulagents."
        )));
    }
    if runs.is_empty() {
        blocks.push(json!({"type": "divider"}));
        blocks.push(section(
            "No runs yet. Choose New run to describe a task. gratefulagents will send updates by DM.",
        ));
    }
    for entry in runs.iter().take(10) {
        blocks.push(json!({"type": "divider"}));
        let [mut heading, state] = summary(&entry.run);
        if entry.current {
            let source = if entry.thread.is_empty() {
                json!({"type":"channel","channel_id":entry.channel})
            } else {
                json!({"type":"message_mention","text":"Open thread","channel_id":entry.channel,"message_ts":entry.thread})
            };
            heading["elements"][0]["elements"]
                .as_array_mut()
                .unwrap()
                .extend([json!({"type":"text","text":"  ·  "}), source]);
        }
        blocks.extend([heading, state]);
        if !entry.prs.is_empty() {
            blocks.push(json!({"type":"section","text":{"type":"mrkdwn","text":entry.prs.trim(),"verbatim":true}}));
        }
        blocks.push(controls(&entry.run));
    }
    json!({"type": "home", "blocks": blocks})
}

fn task(label: &str, example: &str, optional: bool) -> Value {
    json!({
        "type": "input", "block_id": "task", "label": plain(label), "optional": optional,
        "element": {
            "type": "plain_text_input", "action_id": "value", "multiline": true,
            "max_length": 3000, "focus_on_load": !optional, "placeholder": plain(example)
        }
    })
}

/// Starts on `repo`, or else on the first one. Without a default `branch`, each
/// has its own.
pub fn new_run(repos: &[String], repo: Option<&str>, branch: &str) -> Value {
    let mut view = json!({
        "type": "modal", "callback_id": "new", "title": plain("New run"), "close": plain("Cancel"),
        "submit": plain("Start run")
    });
    let options: Vec<_> = repos
        .iter()
        .take(100)
        .map(|repo| json!({"text": plain(&name(repo, 75)), "value": repo}))
        .collect();
    let own = options
        .iter()
        .find(|option| option["value"].as_str() == repo);
    let Some(first) = own.or(options.first()) else {
        view["blocks"] = json!([
            context(NO_REPOS),
            task(
                "Task",
                "Clone https://github.com/owner/repo and explain how to run its tests.",
                false
            )
        ]);
        return view;
    };
    let mut base = json!({
        "type": "plain_text_input", "action_id": "value", "max_length": 255,
        "placeholder": plain("main")
    });
    // Never silently check out a different branch by shortening its name.
    if !branch.is_empty() && branch.chars().count() <= 255 {
        base["initial_value"] = json!(branch);
    }
    let mut base = json!({
        "type": "input", "block_id": "branch", "label": plain("Base branch"), "element": base
    });
    if branch.is_empty() {
        base["optional"] = json!(true);
        base["hint"] = plain("Leave this empty for the branch set in the project.");
    }
    view["blocks"] = json!([
        {
            "type": "input", "block_id": "repo", "label": plain("Repository"),
            "element": {
                "type": "static_select", "action_id": "value", "options": options,
                "initial_option": first, "show_search_input": options.len() > 8,
                "placeholder": plain("Choose a repository")
            }
        },
        base,
        task("Task", "Fix the sign-in timeout, add a regression test and open a draft PR.", false)
    ]);
    view
}

// An editable quote is not permission. Put it in its own input, not the task.
pub fn source(view: &mut Value, channel: &str, text: &str) {
    view["private_metadata"] = json!(channel);
    let blocks = view["blocks"].as_array_mut().expect("new run form");
    if text.trim().is_empty() || super::sensitive(text) {
        blocks.push(section(
            "No safe message text to include. Describe the task above without credentials.",
        ));
        return;
    }
    blocks.last_mut().expect("new run task")["element"]["initial_value"] =
        json!("Investigate the selected Slack message. Don't make changes yet.");
    let text = visible(text);
    let label = if text.chars().count() > 3000 {
        "Slack message · shortened · background only"
    } else {
        "Slack message · background only"
    };
    let mut quote = task(label, "Remove anything the agent shouldn't see.", true);
    quote["block_id"] = json!("source");
    quote["element"]["initial_value"] = json!(text.chars().take(3000).collect::<String>());
    blocks.push(quote);
}

pub fn resume(run: &Run) -> Value {
    let (title, submit) = if active(run) {
        ("Steer run", "Send")
    } else {
        ("Resume run", "Resume")
    };
    let mut blocks = Vec::from(summary(run));
    blocks.push(task(
        if asking(run) {
            "What should gratefulagents do instead?"
        } else {
            "What should gratefulagents do next?"
        },
        "Cover the expired link case and run the sign-in tests.",
        false,
    ));
    json!({
        "type": "modal", "callback_id": "resume", "private_metadata": run.id,
        "title": plain(title), "submit": plain(submit), "close": plain("Cancel"), "blocks": blocks
    })
}

// Skip Git's paths, object IDs and modes. Bound individual lines too, so one
// generated line doesn't crowd the actual edits out of the preview.
fn preview(patch: &str) -> (String, bool) {
    let mut lines = patch.lines().skip_while(|line| !line.starts_with("@@ "));
    let mut text = String::new();
    let mut shortened = false;
    for line in lines.by_ref().take(24) {
        let end = line.floor_char_boundary(240);
        text.push_str(&line[..end]);
        if end < line.len() {
            text.push('…');
            shortened = true;
        }
        text.push('\n');
    }
    let text = visible(text.trim_end_matches('\n'));
    let end = text.floor_char_boundary(2000);
    if end < text.len() || lines.next().is_some() {
        return (format!("{}\n…", &text[..end]), true);
    }
    (text, shortened)
}

fn file_block(file: &Changed) -> Value {
    let mut details = Vec::new();
    if !file.was {
        details.push("Added".to_owned());
    } else if !file.is {
        details.push("Deleted".to_owned());
    }
    if let Some((added, removed)) = file.lines {
        details.push(format!("+{added} −{removed}"));
    }
    let mut code = String::new();
    match (file.lines, &file.patch) {
        (_, Some(patch)) if super::sensitive(patch) => {
            details.push("Hidden: possible credentials".into())
        }
        (None, _) => details.push("Binary file".into()),
        (Some((0, 0)), _) => details.push("No line changes".into()),
        (_, None) => details.push("Diff too large to show".into()),
        (_, Some(patch)) => {
            let (text, shortened) = preview(patch);
            code = text;
            if code.is_empty() {
                details.push("No preview available".into());
            } else if shortened {
                details.push("Diff shortened for Slack".into());
            }
        }
    }
    if file.others {
        details.push("Also changed by others".into());
    }
    let mut elements = vec![json!({
        "type": "rich_text_section", "elements": [
            bold(&name(&file.path, 110)), {"type": "text", "text": format!("  ·  {}", details.join("  ·  "))}
        ]
    })];
    if !code.is_empty() {
        elements.push(json!({
            "type": "rich_text_preformatted", "language": "diff",
            "elements": [{"type": "text", "text": code}]
        }));
    }
    json!({"type": "rich_text", "elements": elements})
}

pub fn changes(run: &Run, changes: &Changes) -> Value {
    const FILES: usize = 8;
    let mut blocks = Vec::from(summary(run));
    if changes.is_empty() {
        blocks.push(section("No files have changed since this run started."));
    } else {
        let total = changes.files.len();
        let (added, removed) = changes.lines();
        let count = |n, noun: &str| {
            let suffix = if n == 1 { "" } else { "s" };
            format!("{n} {noun}{suffix}")
        };
        let stats = format!(
            "{} changed  ·  {}  ·  {}",
            count(total, "file"),
            count(added, "insertion"),
            count(removed, "deletion")
        );
        blocks.push(json!({"type": "header", "text": plain(&stats)}));
        if total > FILES {
            blocks.push(context(&format!(
                "Showing the first {FILES} of {total} files. See all changes in gratefulagents."
            )));
        }
        blocks.extend(changes.files.iter().take(FILES).map(file_block));
    }
    blocks.push(json!({"type": "divider"}));
    blocks.push(task(
        "Follow-up for gratefulagents",
        "Add a test for this case, then open a pull request.",
        true,
    ));
    json!({
        "type": "modal", "callback_id": "resume", "private_metadata": run.id,
        "title": plain("Review changes"), "submit": plain("Send request"), "close": plain("Close"),
        "blocks": blocks
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PR: &str = "• <https://github.com/acme/site/pull/123|acme/site#123> — checks passed";

    fn run(status: Status) -> Run {
        Run {
            id: "run-1".into(),
            title: "Fix <@U123> sign-in".into(),
            coordinator: false,
            project: None,
            delegated: false,
            repo: "https://hidden-auth@github.com/acme/site.git?hidden-query".into(),
            branch: "main".into(),
            model: "hidden-model".into(),
            effort: None,
            status,
            asks: (status == Status::Asking).then(|| "hidden-call".into()),
            problem: Some("hidden-error".into()),
            commands: vec!["hidden-command".into()],
            subagent_names: Default::default(),
            updated_at: 1_750_000_000_123,
        }
    }

    fn blocks(view: &Value) -> &[Value] {
        let blocks = view["blocks"].as_array().unwrap();
        assert!((1..=100).contains(&blocks.len()));
        let data = view.to_string();
        assert!(!data.contains("hidden-"));
        // Only server-built PR links use markup. Titles, paths and patches
        // can contain Slack mentions and must render as literal text.
        for block in blocks.iter().filter(|b| b.to_string().contains("mrkdwn")) {
            assert_eq!(view["type"], "home");
            assert_eq!(
                block,
                &json!({"type":"section","text":{"type":"mrkdwn","text":PR,"verbatim":true}})
            );
        }
        blocks
    }

    fn check_task(view: &Value, optional: bool) {
        assert_eq!(view["type"], "modal");
        for key in ["title", "submit", "close"] {
            assert_eq!(view[key]["type"], "plain_text");
            assert!(view[key]["text"].as_str().unwrap().chars().count() <= 24);
        }
        let input = blocks(view).last().unwrap();
        assert_eq!(input["type"], "input");
        assert_eq!(input["block_id"], "task");
        assert_eq!(input["optional"], optional);
        let field = &input["element"];
        assert_eq!(field["type"], "plain_text_input");
        assert_eq!(field["action_id"], "value");
        assert_eq!(field["multiline"], true);
        assert_eq!(field["focus_on_load"], !optional);
        assert_eq!(field["max_length"], 3000);
        let example = field["placeholder"]["text"].as_str().unwrap();
        assert!(example.chars().count() <= 150);
    }

    #[test]
    fn home_has_defaults_and_an_empty_state() {
        let view = home(&["acme/site".into()], "main", None, &[], 1);
        assert_eq!(view["type"], "home");
        let actions = &blocks(&view)[2]["elements"];
        assert_eq!(actions[0]["action_id"], "new");
        assert_eq!(actions[0]["style"], "primary");
        assert_eq!(actions[1]["action_id"], "refresh");
        let text = view.to_string();
        assert!(text.contains("acme/site on main"));
        assert!(text.contains("1 draft reply"));
        assert!(text.contains("No runs yet"));

        let empty = home(&[], "", None, &[], 0);
        assert!(empty.to_string().contains("empty folder"));
        assert_eq!(blocks(&empty)[2]["elements"][0]["action_id"], "new");
        let mut view = new_run(&[], None, "main");
        check_task(&view, false);
        assert_eq!(blocks(&view).len(), 2);
        source(&mut view, "C1", "Quoted message");
        let fields = blocks(&view);
        assert_eq!(fields[1]["block_id"], "task");
        assert!(
            fields[1]["element"]["initial_value"]
                .as_str()
                .unwrap()
                .contains("Investigate")
        );
        assert_eq!(fields[2]["block_id"], "source");
    }

    #[test]
    fn home_keeps_the_first_ten_runs_in_order_with_their_own_actions() {
        use Status::*;
        let states = [
            Running,
            Asking,
            Done,
            Stopped,
            Limit,
            Failed,
            Interrupted,
            Moved,
        ];
        let mut runs: Vec<_> = states.into_iter().map(run).collect();
        runs.resize(11, run(Done));
        for (i, run) in runs.iter_mut().enumerate() {
            run.id = format!("run-{i}");
        }
        let entries: Vec<_> = runs
            .iter()
            .map(|run| Entry {
                run: run.clone(),
                channel: "D1".into(),
                thread: "10.1".into(),
                current: true,
                prs: PR.into(),
            })
            .collect();
        let view = home(&["acme/site".into()], "main", None, &entries, 2);
        let text = view.to_string();
        assert!(text.contains("message_mention") && text.contains("checks passed"));
        assert!(text.contains("2 draft replies"));
        assert!(text.contains("Needs approval"));
        assert!(!text.contains("run-10"));
        let rows: Vec<_> = blocks(&view)
            .iter()
            .filter(|b| b["type"] == "actions")
            .collect();
        assert_eq!(rows.len(), 11);
        for (i, row) in rows[1..].iter().enumerate() {
            let buttons = row["elements"].as_array().unwrap();
            let find = |id: &str| buttons.iter().find(|b| b["action_id"] == id);
            for button in buttons {
                assert_eq!(button["value"], runs[i].id);
                let label = button["accessibility_label"].as_str().unwrap();
                assert!(label.chars().count() <= 75);
            }
            assert!(find("status").is_some());
            assert_eq!(find("changes").is_some(), runs[i].status != Moved);
            assert_eq!(find("resume").is_some(), runs[i].status != Moved);
            if i < 2 {
                assert_eq!(find("resume").unwrap()["text"]["text"], "Steer");
                let stop = find("stop").unwrap();
                assert_eq!(stop["confirm"]["style"], "danger");
                assert_eq!(stop["confirm"]["text"]["type"], "plain_text");
            } else {
                assert!(find("stop").is_none());
            }
        }
    }

    #[test]
    fn the_home_of_a_project_says_how_to_reach_its_conversation() {
        let lead = Entry {
            run: Run {
                coordinator: true,
                ..run(Status::Done)
            },
            channel: "D1".into(),
            thread: "10.1".into(),
            current: true,
            prs: String::new(),
        };
        let project = |conversation| Project {
            title: "Acme",
            conversation,
        };
        for (conversation, says) in [(false, "Send !project"), (true, "Send !new")] {
            let view = home(&[], "", Some(project(conversation)), &[], 0);
            assert_eq!(blocks(&view)[0]["text"]["text"], "Acme  ·  Slack runs");
            assert!(view.to_string().contains(says));
        }
        let view = home(&[], "", Some(project(true)), &[lead], 0);
        let text = view.to_string();
        assert!(text.contains("Project conversation") && !text.contains("acme/site"));
        assert!(text.contains("resume") && !text.contains("Review changes"));
    }

    #[test]
    fn new_run_shortens_labels_but_not_the_selected_values() {
        let repos: Vec<_> = (0..101)
            .map(|i| format!("org/{}-{i:03}", "界".repeat(132)))
            .collect();
        let view = new_run(&repos, None, "release/next");
        check_task(&view, false);
        assert_eq!(view["callback_id"], "new");
        let fields = blocks(&view);
        assert_eq!(fields[0]["block_id"], "repo");
        let menu = &fields[0]["element"];
        assert_eq!(menu["type"], "static_select");
        assert_eq!(menu["action_id"], "value");
        let options = menu["options"].as_array().unwrap();
        assert_eq!(options.len(), 100);
        assert_eq!(menu["initial_option"], options[0]);
        for (option, repo) in options.iter().zip(repos) {
            assert_eq!(option["value"], repo);
            assert_eq!(option["text"]["text"].as_str().unwrap().chars().count(), 75);
        }
        assert_ne!(options[0]["text"], options[1]["text"]);
        assert_eq!(fields[1]["block_id"], "branch");
        let branch = &fields[1]["element"];
        assert_eq!(branch["type"], "plain_text_input");
        assert_eq!(branch["action_id"], "value");
        assert_eq!(branch["initial_value"], "release/next");

        assert!(fields[1]["optional"].is_null());

        let repos = ["api".into(), "web".into()];
        let view = new_run(&repos, Some("web"), "");
        assert_eq!(
            view["blocks"][0]["element"]["initial_option"]["value"],
            "web"
        );
        // Each repository of a project has a branch of its own.
        let branch = &view["blocks"][1];
        assert_eq!(branch["optional"], true);
        assert!(branch["element"]["initial_value"].is_null());
    }

    #[test]
    fn steering_and_resuming_require_instructions_for_the_same_run() {
        for status in [Status::Running, Status::Done] {
            let mut run = run(status);
            if status == Status::Running {
                run.asks = Some("hidden-call".into());
            }
            let view = resume(&run);
            check_task(&view, false);
            assert_eq!(view["callback_id"], "resume");
            assert_eq!(view["private_metadata"], run.id);
            assert_eq!(
                view.to_string().contains("Needs approval"),
                status == Status::Running
            );
            let date = &blocks(&view)[0]["elements"][0]["elements"][1];
            assert_eq!(date["timestamp"], 1_750_000_000);
        }
    }

    fn file(patch: &str) -> Changed {
        Changed {
            path: "src/main.rs".into(),
            lines: Some((2, 1)),
            was: true,
            is: true,
            now: "hidden-hash".into(),
            others: false,
            patch: Some(patch.into()),
        }
    }

    #[test]
    fn review_shows_literal_hunks_and_counts_even_files_without_a_preview() {
        let hunk = "@@ -1 +1,2 @@\n-old\n+```<!here> <@U123> &\n+new";
        let change = file(&format!(
            "diff --git a/f b/f\nindex hidden-index\n--- a/f\n+++ b/f\n{hunk}\n"
        ));
        let large = Changed {
            path: "large".into(),
            patch: None,
            ..change.clone()
        };
        let binary = Changed {
            path: "img.png".into(),
            lines: None,
            is: false,
            ..large.clone()
        };
        let view = changes(
            &run(Status::Done),
            &Changes {
                files: vec![change, large, binary],
            },
        );
        check_task(&view, true);
        assert_eq!(view["callback_id"], "resume");
        assert_eq!(view["private_metadata"], "run-1");
        let text = view.to_string();
        for part in [
            "3 files changed",
            "4 insertions",
            "2 deletions",
            "Binary file",
            "Diff too large",
        ] {
            assert!(text.contains(part));
        }
        let code = &blocks(&view)[3]["elements"][1];
        assert_eq!(code["type"], "rich_text_preformatted");
        assert_eq!(code["elements"], json!([{"type": "text", "text": hunk}]));
    }

    #[test]
    fn review_explains_its_limits_and_still_offers_a_follow_up() {
        let run = run(Status::Running);
        let empty = changes(&run, &Changes::default());
        check_task(&empty, true);
        assert!(empty.to_string().contains("No files"));

        let line = format!("+{}\n", "🦀".repeat(200));
        let patch = format!("@@ -1 +1 @@\n{}", line.repeat(60));
        let files = vec![file(&patch); 100];
        let view = changes(&run, &Changes { files });
        check_task(&view, true);
        let text = view.to_string();
        assert!(text.contains("200 insertions"));
        assert!(text.contains("8 of 100 files"));
        assert!(text.contains("Diff shortened"));
        assert_eq!(text.matches("rich_text_preformatted").count(), 8);
        let code = &blocks(&view)[4]["elements"][1]["elements"][0]["text"];
        let code = code.as_str().unwrap();
        assert!(code.len() < 2100 && code.ends_with('…'));
    }
}
