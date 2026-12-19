//! The app's Slack settings. Only requests carry tokens.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub team: String,
    pub owner: String,
    pub repos: Vec<String>,
    pub branch: String,
    pub channels: Vec<String>,
    pub commanders: Vec<String>,
    /// Empty lets the server choose its default.
    pub model: String,
    pub effort: Option<String>,
    pub direct: bool,
    pub code: bool,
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
            commanders: Vec::new(),
            model: String::new(),
            effort: None,
            direct: false,
            code: false,
            idle_minutes: 720,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Status {
    /// Pass this back when checking, saving or deleting these settings.
    pub version: i64,
    pub managed: bool,
    pub connected: bool,
    pub config: Option<Config>,
    pub has_user_token: bool,
    pub workspace: String,
    pub owner_name: String,
    /// Names at the last save, for display only. IDs in `config` govern access.
    pub channels: Vec<Channel>,
    pub app_id: String,
    pub bot_id: String,
}

/// An empty token keeps the saved one. Set `remove_user` to forget the user token.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Tokens {
    pub app: String,
    pub bot: String,
    pub user: String,
    pub remove_user: bool,
}

/// Check the tokens and owner without saving them.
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

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub team: String,
    pub workspace: String,
    pub owner: String,
    pub owner_name: String,
    pub app_id: String,
    pub bot_id: String,
    pub channels: Vec<Channel>,
    pub more: bool,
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
        assert!(update.config.model.is_empty());
        assert!(update.tokens == Tokens::default());
        assert!(serde_json::from_str::<Update>(r#"{"config":{},"tokens":{}}"#).is_err());
        assert!(serde_json::from_str::<Probe>(r#"{"owner":"U1","tokens":{}}"#).is_err());
    }
}
