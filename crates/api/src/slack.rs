//! The app's Slack settings. Only requests carry tokens. A project can have a
//! Slack of its own, beside the one for all other runs.

use std::collections::BTreeMap;

use runner_core::github::repository;
use runner_core::project::Workspace;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub team: String,
    pub owner: String,
    /// Empty starts each run in its own folder without checking anything out.
    /// For a project's own Slack these are always those of the project.
    pub repos: Vec<String>,
    pub branch: String,
    pub channels: Vec<String>,
    /// By channel, the repository to use there instead of the first one.
    pub channel_repos: BTreeMap<String, String>,
    pub commanders: Vec<String>,
    /// Empty lets the server choose its default.
    pub model: String,
    pub effort: Option<String>,
    pub direct: bool,
    /// Ask privately before starting work on the owner's DMs and mentions.
    pub draft_runs: bool,
    pub code: bool,
    /// In a project's own Slack, whether a DM is for its conversation unless
    /// it starts a run with `!new`.
    pub conversation: bool,
    pub idle_minutes: i64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            team: String::new(),
            owner: String::new(),
            repos: Vec::new(),
            branch: "main".into(),
            channels: Vec::new(),
            channel_repos: BTreeMap::new(),
            commanders: Vec::new(),
            model: String::new(),
            effort: None,
            direct: false,
            draft_runs: false,
            code: false,
            conversation: false,
            idle_minutes: 720,
        }
    }
}

impl Config {
    /// Where a run from `channel` works if it names no repository.
    pub fn repo_for(&self, channel: &str) -> Option<&str> {
        let own = self.channel_repos.get(channel);
        own.or(self.repos.first()).map(String::as_str)
    }

    /// Each must be one that is chosen, for a channel that is.
    pub fn channel_repos_chosen(&self) -> bool {
        self.channel_repos
            .iter()
            .all(|(channel, repo)| self.channels.contains(channel) && self.repos.contains(repo))
    }

    /// Go by `repos`, those of the project, whatever this says of any.
    pub fn confine(&mut self, repos: Vec<String>) {
        self.channel_repos.retain(|_, repo| repos.contains(repo));
        self.repos = repos;
    }
}

/// The GitHub repositories among `workspaces`, as `owner/name`, each with its
/// branch. Runs from a project's own Slack work on those.
pub fn repositories(workspaces: &[Workspace]) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = Vec::new();
    for Workspace { location, branch } in workspaces {
        let url = crate::repository(location);
        let name = url.strip_prefix("https://github.com/");
        // To GitHub, and in a message, the case of a name says nothing.
        if let Some(name) = name.filter(|name| repository(name))
            && !found.iter().any(|(one, _)| one.eq_ignore_ascii_case(name))
        {
            found.push((name.to_owned(), branch.clone()));
        }
    }
    found
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Status {
    /// Pass this back when checking, saving or deleting these settings.
    pub version: i64,
    pub managed: bool,
    pub connected: bool,
    /// This Mac has settings but cannot open the corresponding credentials.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub needs_tokens: bool,
    pub config: Option<Config>,
    pub has_user_token: bool,
    /// None on older servers. Separate from the optional !search token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub personal: Option<bool>,
    pub workspace: String,
    pub owner_name: String,
    /// Names at the last save, for display only. IDs in `config` govern access.
    pub channels: Vec<Channel>,
    pub app_id: String,
    pub bot_id: String,
    /// Whether a check needs no owner and lists who it could be, and whether
    /// `channel_repos` is kept. An older server does neither.
    pub lists_people: bool,
}

/// What one of the connections is for, and how it is.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Connection {
    /// None if it is for all runs of no project with a Slack of its own.
    pub project: Option<String>,
    pub status: Status,
}

pub const NOT_MOVED: &str = "There is no Slack here to use for something else.";
pub const TAKEN: &str = "There is a Slack for that already. Disconnect it first.";

/// Use a connection for something else, with its app, threads and sign-in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Move {
    pub version: i64,
    pub from: Option<String>,
    pub to: Option<String>,
}

/// An empty token keeps the saved one. Set `remove_user` to forget the user token.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Tokens {
    pub app: String,
    pub bot: String,
    pub user: String,
    pub remove_user: bool,
    /// None keeps the owner's MCP sign-in; an empty string removes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub personal: Option<String>,
}

/// Check the tokens and owner without saving them. With no owner yet, the
/// check covers the tokens and lists who the owner could be.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Probe {
    pub version: i64,
    pub owner: String,
    pub tokens: Tokens,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    pub id: String,
    pub name: String,
    pub private: bool,
}

/// A full member of the workspace, who could own the connection.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    pub id: String,
    pub name: String,
    /// What Slack calls them in a conversation, if that is not their name.
    pub handle: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub team: String,
    pub workspace: String,
    pub owner: String,
    pub owner_name: String,
    pub app_id: String,
    pub bot_id: String,
    pub channels: Vec<Channel>,
    /// The bot is in more channels than these.
    pub more: bool,
    /// Not everyone, in a large workspace. Anyone can still be named by ID.
    #[serde(default)]
    pub people: Vec<Person>,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Update {
    pub version: i64,
    pub config: Config,
    pub tokens: Tokens,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_and_tokens_have_defaults_but_the_version_is_required() {
        let json = r#"{"version":7,"config":{},"tokens":{}}"#;
        let update: Update = serde_json::from_str(json).unwrap();
        assert_eq!(update.version, 7);
        assert_eq!(update.config.branch, "main");
        assert_eq!(update.config.idle_minutes, 720);
        assert!(!update.config.draft_runs && !update.config.conversation);
        assert!(update.config.model.is_empty());
        assert!(update.tokens == Tokens::default());
        assert!(serde_json::from_str::<Update>(r#"{"config":{},"tokens":{}}"#).is_err());
        assert!(serde_json::from_str::<Probe>(r#"{"owner":"U1","tokens":{}}"#).is_err());
    }

    #[test]
    fn an_older_server_lists_nobody_and_does_not_claim_to() {
        let status: Status = serde_json::from_str(r#"{"version":3}"#).unwrap();
        assert!(!status.lists_people);
        let check = r#"{"team":"T1","workspace":"W","owner":"U1","owner_name":"Ada",
            "app_id":"A1","bot_id":"UB","channels":[],"more":false}"#;
        let check: Check = serde_json::from_str(check).unwrap();
        assert!(check.people.is_empty());
    }

    #[test]
    fn a_channel_can_have_its_own_repository() {
        let mut config: Config =
            serde_json::from_str(r#"{"repos":["a/one","a/two"],"channels":["C1","C2"]}"#).unwrap();
        assert_eq!(config.repo_for("C2"), Some("a/one"));
        config.channel_repos.insert("C2".into(), "a/two".into());
        assert!(config.channel_repos_chosen());
        assert_eq!(config.repo_for("C2"), Some("a/two"));
        assert_eq!(config.repo_for("C1"), Some("a/one"));
        config.repos.pop();
        assert!(!config.channel_repos_chosen());
        config.confine(vec!["a/one".into()]);
        assert!(config.channel_repos_chosen() && config.channel_repos.is_empty());
    }

    #[test]
    fn a_project_lends_its_github_repositories_with_their_branches() {
        let places = [
            ("https://github.com/acme/web", "main"),
            ("https://GitHub.com/acme/api.git", "next"),
            ("https://gitlab.com/acme/site", "main"),
            ("https://github.com/Acme/Web", "other"),
            ("https://github.com/acme/web/tree", "main"),
        ];
        let workspaces = places.map(|(location, branch)| Workspace {
            location: location.into(),
            branch: branch.into(),
        });
        let found = [("acme/web", "main"), ("acme/api", "next")];
        let found = found.map(|(repo, branch)| (repo.to_owned(), branch.to_owned()));
        assert_eq!(repositories(&workspaces), found);
    }
}
