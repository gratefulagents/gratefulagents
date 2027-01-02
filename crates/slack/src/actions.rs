//! Home, shortcuts and buttons are private controls, not a second way around
//! the message policy. A view may have been open since before a redeploy.

use api::slack::Config;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{field, input::can_use, sensitive, valid_branch};

#[derive(Debug, PartialEq)]
pub enum Interaction {
    Ignore,
    Open,
    Job { key: String, body: Value },
}

fn invalid(ack: &mut Value, block: &str, why: &str) -> Interaction {
    ack["payload"] = json!({"response_action":"errors","errors":{(block):why}});
    Interaction::Ignore
}

/// Validate selections against the names shown in the modal, which may be
/// aliases rather than the paths in the configuration.
pub fn interactive(
    config: &Config,
    repos: &[String],
    project: Option<&str>,
    im: &str,
    p: &Value,
    ack: &mut Value,
) -> Interaction {
    if p["team"]["id"] != config.team
        || p["user"]["id"] != config.owner
        || p["user"]["team_id"]
            .as_str()
            .is_some_and(|t| t != config.team)
    {
        return Interaction::Ignore;
    }
    match field(p, "type") {
        "shortcut" if p["callback_id"] == "new" => Interaction::Open,
        "message_action"
            if p["callback_id"] == "from_message"
                && can_use(config, im, &config.owner, field(&p["channel"], "id")) =>
        {
            Interaction::Open
        }
        "view_submission" => {
            let view = &p["view"];
            let values = &view["state"]["values"];
            let task = field(&values["task"]["value"], "value").trim();
            let callback = field(view, "callback_id");
            let meta = field(view, "private_metadata");
            if sensitive(task) {
                return invalid(ack, "task", "Remove any credentials before sending.");
            }
            if task.is_empty() {
                if callback == "resume" {
                    return Interaction::Ignore;
                }
                return invalid(ack, "task", "Write a message first.");
            }
            let mut body = json!({"type":callback,"value":meta,"task":task});
            let selected = field(&values["repo"]["value"]["selected_option"], "value");
            let mut branch = field(&values["branch"]["value"], "value").trim();
            match callback {
                "project" | "compose" if project != Some(meta) => {
                    return invalid(
                        ack,
                        "task",
                        "This Slack app is no longer connected to that project. Open Home to choose again.",
                    );
                }
                "project" => (),
                "compose" if selected == "project" => {
                    if !branch.is_empty() {
                        return invalid(
                            ack,
                            "branch",
                            "Clear the branch or choose a new run. The project conversation doesn’t use a branch.",
                        );
                    }
                    body["type"] = json!("project");
                }
                "new" | "compose" => {
                    let repo = if callback == "compose" {
                        let Some(repo) = selected.strip_prefix("run:") else {
                            return invalid(ack, "repo", "Choose where to send your message.");
                        };
                        if !repo.is_empty() && branch.is_empty() {
                            branch = &config.branch;
                        }
                        body["type"] = json!("new");
                        body["value"] = json!("");
                        body["project"] = json!(meta);
                        repo
                    } else {
                        selected
                    };
                    if config.repos.is_empty() {
                        if !repo.is_empty() || !branch.is_empty() {
                            return invalid(
                                ack,
                                "task",
                                "Repositories have changed. Open New run again.",
                            );
                        }
                    } else if !repos.iter().any(|r| r == repo) {
                        return invalid(ack, "repo", "Choose an available repository.");
                    } else if !(branch.is_empty() && config.branch.is_empty())
                        && (!valid_branch(branch) || sensitive(branch))
                    {
                        return invalid(
                            ack,
                            "branch",
                            "Enter a base branch like main or release/v2.",
                        );
                    }
                    body["repo"] = json!(repo);
                    body["branch"] = json!(branch);
                    let source = field(&values["source"]["value"], "value").trim();
                    if !source.is_empty() {
                        if callback != "new" || !can_use(config, im, &config.owner, meta) {
                            return invalid(ack, "source", "This channel is no longer connected.");
                        }
                        if sensitive(source) {
                            return invalid(ack, "source", "Remove any credentials first.");
                        }
                        body["source"] = json!(source);
                    }
                }
                "resume" if Uuid::parse_str(meta).is_ok() => (),
                "edit" if meta.parse::<i64>().is_ok() => (),
                _ => return Interaction::Ignore,
            }
            let id = field(view, "id");
            if id.is_empty() {
                return Interaction::Ignore;
            }
            Interaction::Job {
                key: format!("view:{id}"),
                body,
            }
        }
        "block_actions" => {
            let a = &p["actions"][0];
            let action = field(a, "action_id");
            let value = field(a, "value");
            let in_dm = p["channel"]["id"] == im;
            let home = p["view"]["type"] == "home";
            if !home && !in_dm && action != "feedback" {
                return Interaction::Ignore;
            }
            match action {
                "new" | "changes" | "resume" => return Interaction::Open,
                "project" if project == Some(value) => return Interaction::Open,
                "edit" if in_dm => return Interaction::Open,
                "dismiss_run" if in_dm && !field(&p["container"], "message_ts").is_empty() => (),
                "allow" | "deny" | "publish" | "dismiss" | "accept_task" | "reject_task"
                    if in_dm => {}
                "stop" | "refresh" | "feedback" => (),
                _ => return Interaction::Ignore,
            }
            let ts = field(a, "action_ts");
            if ts.is_empty() {
                return Interaction::Ignore;
            }
            Interaction::Job {
                key: format!("action:{action}:{ts}"),
                body: json!({
                    "type":action, "value":value,
                    "message_ts":p["container"]["message_ts"], "channel":p["channel"]["id"]
                }),
            }
        }
        _ => Interaction::Ignore,
    }
}

pub fn audience(view: &mut Value, channel: &str, direct: bool) {
    if let Some(blocks) = view["blocks"].as_array_mut() {
        let policy = if direct {
            "Replies go directly to the channel."
        } else {
            "You review replies before posting."
        };
        blocks.insert(
            0,
            json!({
                "type":"section",
                "text":{"type":"mrkdwn","text":format!("This run is in <#{channel}>. {policy}")}
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        Config {
            team: "T1".into(),
            owner: "U1".into(),
            ..Config::default()
        }
    }

    #[test]
    fn only_the_owner_can_message_the_project_the_form_was_opened_for() {
        let config = config();
        let send = |project: Option<&str>, p: &Value, ack: &mut Value| {
            interactive(&config, &[], project, "D1", p, ack)
        };
        let mut click = json!({
            "type":"block_actions", "team":{"id":"T1"}, "user":{"id":"U1"},
            "channel":{"id":"C1"}, "actions":[{"action_id":"project", "value":"acme"}]
        });
        let own = Some("acme");
        assert_eq!(send(own, &click, &mut json!({})), Interaction::Ignore);
        click["channel"]["id"] = json!("D1");
        assert_eq!(send(own, &click, &mut json!({})), Interaction::Open);
        assert_eq!(send(None, &click, &mut json!({})), Interaction::Ignore);
        let mut form = json!({
            "type":"view_submission", "team":{"id":"T1"}, "user":{"id":"U1"},
            "view":{"id":"V1", "callback_id":"project", "private_metadata":"acme",
                "state":{"values":{"task":{"value":{"value":" How is it going? "}}}}}
        });
        for project in [None, Some("other")] {
            let mut ack = json!({});
            assert_eq!(send(project, &form, &mut ack), Interaction::Ignore);
            assert!(ack["payload"]["errors"]["task"].is_string());
        }
        assert_eq!(
            send(own, &form, &mut json!({})),
            Interaction::Job {
                key: "view:V1".into(),
                body: json!({"type":"project","value":"acme","task":"How is it going?"}),
            }
        );
        form["user"]["id"] = json!("U2");
        assert_eq!(send(own, &form, &mut json!({})), Interaction::Ignore);
        form["user"]["id"] = json!("U1");
        for bad in [" ", "token=example"] {
            form["view"]["state"]["values"]["task"]["value"]["value"] = json!(bad);
            let mut ack = json!({});
            assert_eq!(send(own, &form, &mut ack), Interaction::Ignore);
            assert!(ack["payload"]["errors"]["task"].is_string());
        }
    }

    #[test]
    fn shortcut_uses_the_selected_destination_not_the_dm_default() {
        let mut config = config();
        config.branch = "HEAD".into();
        config.repos = vec!["/work/web".into(), "/work/project".into()];
        let repos = ["web".into(), "project".into()];
        let choose = |selection: &str, branch: &str, project| {
            let p = json!({
                "type":"view_submission", "team":{"id":"T1"}, "user":{"id":"U1"},
                "view":{"id":"V1", "callback_id":"compose", "private_metadata":"p1",
                    "state":{"values":{
                        "task":{"value":{"value":"Check login"}},
                        "repo":{"value":{"selected_option":{"value":selection}}},
                        "branch":{"value":{"value":branch}}
                    }}
                }
            });
            interactive(&config, &repos, project, "D1", &p, &mut json!({}))
        };
        let own = Some("p1");
        assert_eq!(
            choose("project", "", own),
            Interaction::Job {
                key: "view:V1".into(),
                body: json!({"type":"project", "value":"p1", "task":"Check login"}),
            }
        );
        for (input, branch) in [("", "HEAD"), ("release", "release")] {
            assert_eq!(
                choose("run:project", input, own),
                Interaction::Job {
                    key: "view:V1".into(),
                    body: json!({"type":"new", "value":"", "project":"p1", "task":"Check login",
                    "repo":"project", "branch":branch}),
                }
            );
        }
        assert_eq!(choose("project", "main", own), Interaction::Ignore);
        assert_eq!(choose("run:other", "", own), Interaction::Ignore);
        assert_eq!(choose("run:web", "", Some("p2")), Interaction::Ignore);
        assert_eq!(choose("project", "", None), Interaction::Ignore);
    }

    #[test]
    fn a_task_alone_starts_a_run_only_when_no_repositories_are_configured() {
        let mut config = config();
        let mut p = json!({
            "type":"view_submission", "team":{"id":"T1"}, "user":{"id":"U1"},
            "view":{"id":"V1", "callback_id":"new",
                "state":{"values":{"task":{"value":{"value":"Clone the project"}}}}
            }
        });
        let send = |config: &Config, p: &Value| {
            interactive(config, &config.repos, None, "D1", p, &mut json!({}))
        };
        assert_eq!(
            send(&config, &p),
            Interaction::Job {
                key: "view:V1".into(),
                body: json!({"type":"new", "value":"", "repo":"", "branch":"", "task":"Clone the project"}),
            }
        );
        config.repos.push("team/api".into());
        assert_eq!(send(&config, &p), Interaction::Ignore);
        p["view"]["state"]["values"]["repo"]["value"]["selected_option"]["value"] =
            json!("team/api");
        assert_eq!(send(&config, &p), Interaction::Ignore);
        // Each repository of a project has a branch of its own.
        config.branch.clear();
        let job = json!({"type":"new", "value":"", "repo":"team/api", "branch":"", "task":"Clone the project"});
        assert_eq!(
            send(&config, &p),
            Interaction::Job {
                key: "view:V1".into(),
                body: job
            }
        );
        config.repos.clear();
        p["view"]["state"]["values"]["repo"]["value"]["selected_option"]["value"] =
            json!("other/repo");
        assert_eq!(send(&config, &p), Interaction::Ignore);
    }

    #[test]
    fn new_run_uses_displayed_repos_and_rechecks_the_source_channel() {
        let mut config = config();
        config.repos.push("/work/api".into());
        let repos = ["api".into()];
        let p = json!({
            "type":"view_submission", "team":{"id":"T1"}, "user":{"id":"U1"},
            "view":{"id":"V1", "callback_id":"new", "private_metadata":"C1",
                "state":{"values":{
                    "task":{"value":{"value":" Fix it "}},
                    "repo":{"value":{"selected_option":{"value":"api"}}},
                    "branch":{"value":{"value":" main "}},
                    "source":{"value":{"value":" Report "}}
                }}
            }
        });
        let mut ack = json!({});
        assert_eq!(
            interactive(&config, &repos, None, "D1", &p, &mut ack),
            Interaction::Ignore
        );
        assert_eq!(
            ack["payload"],
            json!({
                "response_action":"errors", "errors":{"source":"This channel is no longer connected."}
            })
        );
        config.channels.push("C1".into());
        assert_eq!(
            interactive(&config, &repos, None, "D1", &p, &mut json!({})),
            Interaction::Job {
                key: "view:V1".into(),
                body: json!({"type":"new", "value":"C1", "repo":"api", "branch":"main",
                         "task":"Fix it", "source":"Report"}),
            }
        );
    }

    #[test]
    fn task_decisions_require_the_owners_dm() {
        let config = config();
        let mut p = json!({
            "type":"block_actions", "team":{"id":"T1"}, "user":{"id":"U1"},
            "channel":{"id":"C1"}, "container":{"message_ts":"1.0"},
            "actions":[{"action_id":"accept_task", "value":"42", "action_ts":"2.0"}]
        });
        let mut ack = json!({});
        assert_eq!(
            interactive(&config, &[], None, "D1", &p, &mut ack),
            Interaction::Ignore
        );
        p["channel"]["id"] = json!("D1");
        assert_eq!(
            interactive(&config, &[], None, "D1", &p, &mut ack),
            Interaction::Job {
                key: "action:accept_task:2.0".into(),
                body: json!({"type":"accept_task", "value":"42", "message_ts":"1.0", "channel":"D1"}),
            }
        );
        p["user"]["id"] = json!("U2");
        assert_eq!(
            interactive(&config, &[], None, "D1", &p, &mut ack),
            Interaction::Ignore
        );
    }
}
