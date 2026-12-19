//! Slack Code channels started by the owner in a DM. The Code tab shares
//! the actual patch with the channel, unlike a PR tab which shares a URL.

use anyhow::{Context, Result, ensure};
use api::Run;
use reqwest::Url;
use runner_core::changes::Changes;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Slack, Web, field, identifier, repository, sensitive};

// Slack limits `content` in bytes, not the JSON that carries it.
const DIFF_BYTES: usize = 1_000_000;

pub(super) const TESTS: &str = "Run the checks relevant to these changes and report which passed and which failed. Don't push anything.";
pub(super) const PR: &str = "Review the diff, run the relevant checks, and open or update a draft pull request for these changes. Use a feature branch, never push to the base branch, and return the PR URL.";

impl Slack<'_> {
    pub(super) async fn slash(&self, payload: &Value, ack: &mut Value) -> Result<bool> {
        let channel = field(payload, "channel_id");
        let trigger = field(payload, "trigger_id");
        if !self.code
            || payload["team_id"] != self.team
            || payload["user_id"] != self.owner
            || payload["api_app_id"] != self.app_id
            || trigger.is_empty()
            || !identifier(channel, "CG")
        {
            return Ok(false);
        }
        let Some(link) = self
            .conversation(channel, "")
            .await?
            .filter(|l| l.code() && self.allowed(l))
        else {
            return Ok(false);
        };
        let task = match field(payload, "command") {
            "/run-tests" => TESTS,
            "/create-pr" => PR,
            "/summarize" => {
                "Summarize the changes, outstanding decisions and checks so far. Don't make changes."
            }
            _ => return Ok(false),
        };
        let args = field(payload, "text").trim();
        if sensitive(args) || args.len() > 3000 {
            ack["payload"] = json!({"response_type":"ephemeral","text":"Shorten the request and remove any credentials."});
            return Ok(false);
        }
        // Neither response_url nor trigger_id should be saved or sent to the model.
        let key = Uuid::from_bytes(crate::digest(trigger)[..16].try_into().unwrap());
        self.enqueue(&format!("slash:{key}"), &format!("{channel}:"),
            &json!({"type":"code_task","channel":channel,"value":link.run_id,"task":format!("{task}\n{args}").trim()})).await?;
        ack["payload"] = json!({"response_type":"ephemeral","text":"Sent to Grateful."});
        Ok(false)
    }
}

fn request(origin: &str, ts: &str, id: Uuid, title: &str) -> Result<Value> {
    ensure!(
        identifier(origin, "D") && !ts.is_empty(),
        "Start Slack Code from a DM."
    );
    let name = title.trim().lines().next().unwrap_or("Grateful");
    Ok(json!({
        "name": name.chars().take(80).collect::<String>(),
        "session_id": id.to_string(),
        "is_private": true,
        "origin_channel_id": origin,
        "origin_message_ts": ts,
    }))
}

pub(super) async fn create(
    web: &Web,
    origin: &str,
    ts: &str,
    id: Uuid,
    title: &str,
) -> Result<String> {
    let body = request(origin, ts, id, title)?;
    let created = web.call("agents.conversations.create", body).await?;
    let channel = created["channel_id"]
        .as_str()
        .context("Slack did not return a Code channel.")?;

    // A retry with the same session_id returns the existing channel. Its
    // privacy may have changed since it was created.
    check(web, channel).await?;
    let _ = web.call("agents.conversations.setCommands", json!({"channel_id":channel,"commands":[
        {"name":"run-tests","description":"Run checks and report failures","argument_hint":"[test or package]"},
        {"name":"create-pr","description":"Open or update a draft pull request","argument_hint":"[title]"},
        {"name":"summarize","description":"Summarize changes and outstanding decisions"}
    ]})).await;
    Ok(channel.to_owned())
}

pub(super) async fn check(web: &Web, channel: &str) -> Result<()> {
    ensure!(identifier(channel, "CG"), "Expected a Slack Code channel.");
    let info = web
        .bot_read("conversations.info", json!({"channel": channel}))
        .await?;
    ensure!(
        info["channel"]["id"] == channel && private(&info["channel"]),
        "Slack Code needs a private, unshared channel."
    );
    Ok(())
}

fn private(channel: &Value) -> bool {
    channel["is_private"] == true
        && channel["properties"]["record_channel"]["record_type"] == "agent_channel"
        && channel["is_shared"] != true
        && channel["is_ext_shared"] != true
        && channel["is_pending_ext_shared"] != true
        && channel["is_archived"] != true
}

fn items(repo: &str, branch: &str) -> Result<Value> {
    // Never publish credentials or query parameters from a clone URL.
    let url = api::repository(repo);
    let name = url
        .strip_prefix("https://github.com/")
        .filter(|s| repository(s))
        .context("Cannot share this repository address in Slack.")?;
    let mut branch_url = Url::parse(&url)?;
    branch_url
        .path_segments_mut()
        .ok()
        .context("Invalid GitHub URL.")?
        .push("tree")
        .extend(branch.split('/'));
    ensure!(
        !branch.is_empty() && branch_url.as_str().len() <= 2048,
        "Cannot link this branch in Slack."
    );
    let label = |s: &str| s.chars().take(128).collect::<String>();
    Ok(json!([
        {"key": "repo", "icon": "folder", "label": label(name), "url": url},
        {"key": "branch", "icon": "branch", "label": label(branch), "url": branch_url.as_str()}
    ]))
}

pub(super) async fn properties(web: &Web, channel: &str, run: &Run) -> Result<()> {
    let items = items(&run.repo, &run.branch)?;
    web.call(
        "agents.conversations.setProperties",
        json!({
            "channel_id": channel, "code_channel": {"context_bar_items": items}
        }),
    )
    .await?;
    Ok(())
}

// Git already supplied the headers, file boundaries and final newlines.
fn unified(changes: &Changes) -> Result<String> {
    let mut content = String::new();
    for file in &changes.files {
        let patch = file
            .patch
            .as_deref()
            .filter(|s| s.starts_with("diff --git "))
            .context("Slack cannot show a complete diff for binary or oversized files.")?;
        ensure!(
            !super::sensitive(patch),
            "The diff may contain credentials."
        );
        ensure!(
            patch.len() <= DIFF_BYTES - content.len(),
            "The diff exceeds Slack's 1,000,000-byte limit."
        );
        content.push_str(patch);
    }
    Ok(content)
}

pub(super) async fn diff(web: &Web, channel: &str, run: &Run, changes: &Changes) -> Result<()> {
    let patch = unified(changes);
    if let Ok(content) = &patch
        && !content.is_empty()
    {
        // The channel could have gone public since creation. Fail closed
        // before uploading source, even if there is no user token.
        check(web, channel).await?;
        // No view_key: update the built-in Code tab, not a separate tab.
        web.call(
            "agents.conversations.setView",
            json!({
                "channel_id": channel, "type": "diff", "content": content, "base_branch": run.branch
            }),
        )
        .await?;
        return Ok(());
    }

    // Clear a stale diff, but don't remove a PR or a separate keyed diff.
    // Slack rejects removing an absent view, even for a brand new channel.
    let views = web
        .call(
            "agents.conversations.listViews",
            json!({"channel_id":channel}),
        )
        .await?;
    let views = views["session_views"]
        .as_array()
        .context("Slack did not list the Code channel's views.")?;
    if views.iter().any(|v| v["view_id"] == "code") {
        web.call(
            "agents.conversations.removeView",
            json!({"channel_id": channel, "view_id": "code"}),
        )
        .await?;
    }
    patch.map(drop)
}

fn pull_key(url: &str) -> Option<String> {
    let (repo, number) = url
        .strip_prefix("https://github.com/")?
        .rsplit_once("/pull/")?;
    if !repository(repo) || number.starts_with(['0', '+']) || number.parse::<u64>().is_err() {
        return None;
    }
    Some(format!("{}#{number}", repo.to_ascii_lowercase()))
}

pub(super) async fn pull(web: &Web, channel: &str, url: &str) -> Result<()> {
    let key = pull_key(url).context("Expected a GitHub pull request address.")?;
    let reply = web
        .call(
            "agents.conversations.setView",
            json!({
                "channel_id": channel, "type": "pull_request", "view_key": key, "pr_url": url
            }),
        )
        .await?;
    // A saved but unavailable tab isn't a replacement for the diff.
    ensure!(
        reply["warning"] != "github_not_connected"
            && !reply["response_metadata"]["warnings"]
                .as_array()
                .is_some_and(|warnings| warnings.iter().any(|w| w == "github_not_connected")),
        "The Slack Code GitHub App needs approval for this repository."
    );
    Ok(())
}

pub(super) async fn archive(web: &Web, channel: &str) -> Result<()> {
    let result = web
        .call(
            "agents.conversations.archive",
            json!({"channel_id": channel}),
        )
        .await;
    if let Err(why) = result {
        // Repeating a successful archive returns already_archived. The Web
        // client redacts errors, so check the outcome rather than their text.
        let info = web
            .bot_read("conversations.info", json!({"channel":channel}))
            .await?;
        if info["channel"]["is_archived"] != true {
            return Err(why);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use runner_core::changes;

    #[test]
    fn only_a_dm_starts_a_private_channel_and_retries_keep_the_run_id() {
        let id = Uuid::now_v7();
        assert!(request("C1", "1.2", id, "work").is_err());
        let body = request("D1", "1.2", id, "work\nmore").unwrap();
        assert_eq!(
            body,
            json!({
                "origin_channel_id": "D1", "origin_message_ts": "1.2", "session_id": id.to_string(),
                "name": "work", "is_private": true
            })
        );
        assert_eq!(
            request("D1", "1.2", id, "retry").unwrap()["session_id"],
            body["session_id"]
        );
    }

    #[test]
    fn only_an_active_private_code_channel_can_receive_changes() {
        let channel = json!({
            "is_private": true,
            "properties": {"record_channel": {"record_type": "agent_channel"}}
        });
        assert!(private(&channel));
        assert!(!private(&json!({"is_private": true})));
        for flag in [
            "is_private",
            "is_archived",
            "is_shared",
            "is_ext_shared",
            "is_pending_ext_shared",
        ] {
            let mut unsafe_channel = channel.clone();
            unsafe_channel[flag] = json!(flag != "is_private");
            assert!(!private(&unsafe_channel), "{flag}");
        }
    }

    #[test]
    fn context_links_the_repository_without_clone_credentials() {
        let bar = items("https://github.com/Acme/web.git", &"é".repeat(130)).unwrap();
        assert_eq!(bar[0]["label"], "Acme/web");
        assert_eq!(bar[0]["url"], "https://github.com/Acme/web");
        assert_eq!(bar[1]["label"], "é".repeat(128));
        let bar = items("https://github.com/a/b", "fix/issue#1").unwrap();
        assert_eq!(bar[1]["url"], "https://github.com/a/b/tree/fix/issue%231");
        assert!(items("https://user:pass@github.com/a/b", "main").is_err());
        assert!(items("https://github.com/a/b?token=x", "main").is_err());
    }

    #[test]
    fn the_whole_diff_or_none_counting_bytes_across_files() {
        assert_eq!(unified(&Changes::default()).unwrap(), "");
        let listed = b":100644 100644 aaa bbb M\0a\0:100644 100644 ccc ddd M\0b\0\
                       1\t1\ta\x001\t1\tb\x00";
        let mut text =
            "diff --git a/a b/a\n@@ -1 +1 @@\n-a\n+é\ndiff --git a/b b/b\n@@ -1 +1 @@\n-b\n+"
                .to_owned();
        text.push_str(&"x".repeat(DIFF_BYTES - text.len() - 1));
        text.push('\n');
        let mut changes = changes::read(listed, &text).unwrap();
        assert_eq!(unified(&changes).unwrap(), text);
        changes.files[1].patch.as_mut().unwrap().push('\n');
        assert!(unified(&changes).is_err());
        changes.files[1].patch = None;
        assert!(unified(&changes).is_err());
    }

    #[test]
    fn only_canonical_github_pulls_get_a_stable_tab() {
        assert_eq!(
            pull_key("https://github.com/Acme/web.rs/pull/42").as_deref(),
            Some("acme/web.rs#42")
        );
        for url in [
            "https://github.com.evil/a/b/pull/1",
            "https://github.com@evil/a/b/pull/1",
            "https://github.com/a/../pull/1",
            "https://github.com/a/b/issues/1",
            "https://github.com/a/b/pull/0",
            "https://github.com/a/b/pull/1?token=x",
        ] {
            assert!(pull_key(url).is_none(), "{url}");
        }
    }
}
