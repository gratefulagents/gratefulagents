//! Present saved events without sending command arguments or tool output to Slack.

use api::{Run, Status};
use runner_core::event::{Event, ToolStatus};
use serde_json::{Value, json};

use crate::{
    Project, Web, button, escaped, field, identifier, literal, on_repository, sensitive, views,
};

/// Open the owner's DM with a new connection, so that there is something to
/// answer. A user ID instead of the DM's own can reach Slackbot's.
pub async fn welcome(
    web: &Web,
    owner: &str,
    place: &str,
    repo: &str,
    project: Option<Project<'_>>,
) -> anyhow::Result<()> {
    let dm = web
        .call("conversations.open", json!({"users":owner}))
        .await?;
    let dm = field(&dm["channel"], "id");
    anyhow::ensure!(identifier(dm, "D"), "Could not open the owner's Slack DM");
    let start = if let Some(project) = project {
        project.hint().to_owned()
    } else if repo.is_empty() {
        "Each run starts in an empty folder. To work on a repository, ask me to clone it and include the URL.".into()
    } else {
        format!(
            "Send a task here to work in *{}*, or choose New run to pick a repository and branch.",
            escaped(repo)
        )
    };
    let whose = project.map_or_else(String::new, |p| format!(" for *{}*", escaped(p.title)));
    let text = format!(
        "gratefulagents is connected to your {place}{whose}. {start}\nReply in the thread to continue. You can also find these buttons in Home."
    );
    web.post(dm, "", &text, views::guide(&text, project))
        .await?;
    Ok(())
}

/// A form, unlike a DM, has no message to reply to yet.
pub async fn project_thread(
    web: &Web,
    im: &str,
    project: Project<'_>,
    task: &str,
) -> anyhow::Result<String> {
    let title = format!("{} · Project conversation", project.title);
    web.post(
        im,
        "",
        &escaped(&format!("{title}\n{task}")),
        vec![
            json!({"type":"context","elements":[literal(&title)]}),
            json!({"type":"section","text":literal(task)}),
        ],
    )
    .await
}

pub fn final_text(events: &[(i64, Event)]) -> Option<(i64, &str)> {
    let mut events = events.iter();
    if matches!(events.clone().next(), Some((_, Event::Finished { .. }))) {
        events.next();
    }
    match events.next()? {
        (
            seq,
            Event::Assistant {
                text,
                calls,
                paused: false,
                ..
            },
        ) if calls.is_empty() && !text.trim().is_empty() => Some((*seq, text)),
        _ => None,
    }
}

/// These notices go to the owner's DM, never to the run's conversation.
pub fn problem(status: Status) -> Option<&'static str> {
    match status {
        Status::Failed => Some("The run failed. Check the run in gratefulagents before retrying."),
        Status::Interrupted => Some("The run was interrupted. Resume it from Home."),
        Status::Limit => Some("Reached the turn limit. Resume the run from Home to continue."),
        _ => None,
    }
}

pub const NO_ANSWER: &str =
    "Finished without a written answer. Resume the run from Home to continue.";

// Don't leave a stale Working card, or edit it to announce a failure.
pub async fn clear_progress(web: &Web, channel: &str, progress: &mut Option<String>) {
    if let Some(ts) = progress.take() {
        let _ = web
            .call("chat.delete", json!({"channel":channel,"ts":ts}))
            .await;
    }
}

pub fn feedback(run: &Run, seq: i64, private: bool) -> Vec<Value> {
    let mut blocks = vec![
        json!({"type":"context_actions","elements":[{"type":"feedback_buttons","action_id":"feedback",
        "positive_button":{"text":literal("Helpful"),"value":format!("{}:{seq}:yes",run.id)},
        "negative_button":{"text":literal("Not helpful"),"value":format!("{}:{seq}:no",run.id)}}]}),
    ];
    if private && on_repository(run) {
        blocks.push(
            json!({"type":"actions","elements":[button("changes","Review changes",&run.id)]}),
        );
    }
    blocks
}

// 12,000 characters is the limit across the entire stream, not per append.
pub fn split(mut text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    while let Some((n, _)) = text.char_indices().nth(12_000) {
        let n = text[..n]
            .rfind('\n')
            .filter(|i| *i > n / 2)
            .map_or(n, |i| i + 1);
        parts.push(&text[..n]);
        text = &text[n..];
    }
    if !text.is_empty() {
        parts.push(text);
    }
    parts
}

pub fn card(
    run: &Run,
    events: &[(i64, Event)],
    private: bool,
    asking: bool,
    status: Status,
) -> (String, Vec<Value>) {
    let label = match status {
        _ if asking => "Waiting for permission",
        Status::Running => "Working",
        Status::Done => "Finished",
        _ => "Stopped",
    };
    let heading = if private && on_repository(run) {
        format!(
            "{label}  ·  {} on {}",
            run.repo.trim_start_matches("https://github.com/"),
            run.branch
        )
    } else {
        format!("gratefulagents  ·  {label}")
    };
    let mut steps = Vec::new();
    for (index, (seq, event)) in events.iter().enumerate() {
        if matches!(event, Event::Finished { .. })
            && (index > 0 || status == Status::Running || asking)
        {
            break;
        }
        let Event::Assistant { calls, .. } = event else {
            continue;
        };
        for (n, call) in calls.iter().enumerate().rev().take(6 - steps.len()) {
            let done = events.iter().find_map(|(_, result)| match result {
                Event::ToolResult {
                    call_id, status, ..
                } if call_id == &call.id => Some(status),
                _ => None,
            });
            let mark = match done {
                Some(ToolStatus::Ok) => "complete",
                Some(ToolStatus::Error | ToolStatus::Interrupted) => continue,
                Some(ToolStatus::Running) => "in_progress",
                None if asking || status == Status::Running => "in_progress",
                None => continue,
            };
            let label = match call.name.as_str() {
                "shell" | "write_stdin" => "Run command",
                "monitor" => "Monitor command",
                "read_file" => "Read file",
                "apply_patch" => "Edit files",
                "subagent" => "Delegate work",
                "update_plan" => "Update plan",
                "view_image" => "Inspect image",
                "show_page" => "Show page",
                "search_runs" | "read_run" => "Look up earlier runs",
                _ => "Use tool",
            };
            let desc = field(&call.arguments, "description");
            let detail = if private && !desc.trim().is_empty() && !sensitive(desc) {
                api::title(desc)
            } else {
                label.into()
            };
            steps.push(json!({"task_id":format!("{seq}-{n}"),"title":detail,"status":mark}));
        }
        if steps.len() == 6 {
            break;
        }
    }
    steps.reverse();
    let mut blocks = vec![if steps.is_empty() {
        json!({"type":"section","text":literal(&heading)})
    } else {
        json!({"type":"plan","title":heading,"tasks":steps})
    }];
    if private && (asking || status == Status::Running) {
        let mut buttons = vec![
            button("stop", "Stop", &run.id),
            button("resume", "Steer", &run.id),
        ];
        if on_repository(run) {
            buttons.push(button("changes", "Review changes", &run.id));
        }
        blocks.push(json!({"type":"actions","elements":buttons}));
    }
    (heading, blocks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_cards_without_a_repository_keep_only_the_run_controls() {
        let run: Run = serde_json::from_value(json!({
            "id":"run", "title":"Clone the project", "repo":"", "branch":"",
            "model":"gpt-test", "status":"running", "updated_at":0
        }))
        .unwrap();
        let (heading, blocks) = card(&run, &[], true, false, run.status);
        assert_eq!(heading, "gratefulagents  ·  Working");
        assert_eq!(
            blocks[1]["elements"],
            json!([
                button("stop", "Stop", "run"),
                button("resume", "Steer", "run")
            ])
        );
        assert_eq!(feedback(&run, 1, true).len(), 1);
    }

    #[test]
    fn private_answers_offer_the_diff_without_suggesting_tasks() {
        let run: Run = serde_json::from_value(json!({
            "id":"run", "title":"Fix login", "repo":"acme/site", "branch":"main",
            "model":"gpt-test", "status":"done", "updated_at":0
        }))
        .unwrap();
        assert_eq!(feedback(&run, 1, false).len(), 1);
        let blocks = feedback(&run, 1, true);
        assert_eq!(blocks.len(), 2);
        assert_eq!(
            blocks[1]["elements"],
            json!([button("changes", "Review changes", "run")])
        );
    }

    #[test]
    fn a_projects_conversation_has_no_changes_to_review_wherever_it_began() {
        let run: Run = serde_json::from_value(json!({
            "id":"run", "title":"Acme", "repo":"https://github.com/acme/web", "branch":"main",
            "model":"gpt-test", "status":"running", "updated_at":0, "coordinator":true
        }))
        .unwrap();
        let (heading, blocks) = card(&run, &[], true, false, run.status);
        assert_eq!(heading, "gratefulagents  ·  Working");
        for blocks in [blocks, feedback(&run, 1, true)] {
            assert!(!json!(blocks).to_string().contains("changes"));
        }
    }

    #[test]
    fn progress_never_marks_a_tool_as_an_error_in_the_thread() {
        let run: Run = serde_json::from_value(json!({
            "id":"run", "title":"Test", "repo":"", "branch":"",
            "model":"gpt-test", "status":"running", "updated_at":0
        }))
        .unwrap();
        let recent = [
            (2, serde_json::from_value(json!({"type":"tool_result","call_id":"a","status":"error","output":"private failure"})).unwrap()),
            (1, serde_json::from_value(json!({"type":"assistant","text":"","calls":[
                {"id":"a","name":"shell","arguments":{}},
                {"id":"b","name":"read_file","arguments":{}}
            ]})).unwrap()),
        ];
        for private in [false, true] {
            let (_, blocks) = card(&run, &recent, private, false, run.status);
            assert_eq!(
                blocks[0]["tasks"],
                json!([{"task_id":"1-1","title":"Read file","status":"in_progress"}])
            );
        }
    }

    #[test]
    fn a_paused_provider_turn_is_not_a_final_answer() {
        let event = serde_json::from_value(json!({
            "type":"assistant", "calls":[], "text":"Still searching", "paused":true
        }))
        .unwrap();
        assert!(final_text(&[(1, event)]).is_none());
    }

    #[test]
    fn slack_limits_apply_to_whole_streams_and_preserve_unicode() {
        let long = format!("{}\n{}", "🐙".repeat(11000), "î".repeat(26000));
        let parts = split(&long);
        assert!(parts.iter().all(|s| s.chars().count() <= 12000));
        assert_eq!(parts.concat(), long);
        assert!(parts[0].ends_with('\n'));
    }
}
