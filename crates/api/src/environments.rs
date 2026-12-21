//! What a repository's runs in the cloud start with, which the user sets per
//! repository: a setup script that runs before the agent, as Codex's and
//! Claude Code's cloud environments have one, and variables and secrets that
//! its commands get. Secrets go in, sealed, and come out only to the pods of
//! that repository's runs, where no output shows them; commands there can
//! still read them, as they have to use them.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{Code, Error, Result};

/// The longest setup script, and value.
const MAX_SCRIPT: usize = 64 << 10;
const MAX_VALUE: usize = 32 << 10;
/// The most variables and secrets one repository has.
const MAX_NAMES: usize = 100;

/// A repository's environment, as a pod of one of its runs gets it.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Environment {
    pub repo: String,
    /// Run with bash in the clone, before the agent.
    #[serde(default)]
    pub script: String,
    #[serde(default)]
    pub variables: BTreeMap<String, String>,
    #[serde(default)]
    pub secrets: BTreeMap<String, String>,
}

impl std::fmt::Debug for Environment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Environment")
            .field("repo", &self.repo)
            .field("script", &self.script)
            .field("variables", &self.variables)
            .field("secrets", &self.secrets.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// A repository's environment as the app sees it: its secrets by name only.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentStatus {
    pub repo: String,
    #[serde(default)]
    pub script: String,
    #[serde(default)]
    pub variables: BTreeMap<String, String>,
    #[serde(default)]
    pub secrets: Vec<String>,
}

impl From<&Environment> for EnvironmentStatus {
    fn from(environment: &Environment) -> Self {
        Self {
            repo: environment.repo.clone(),
            script: environment.script.clone(),
            variables: environment.variables.clone(),
            secrets: environment.secrets.keys().cloned().collect(),
        }
    }
}

/// A repository's environment as the app gives it, replacing the one it had.
/// A secret given as None keeps the value it had; one left out is gone.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushEnvironment {
    pub repo: String,
    #[serde(default)]
    pub script: String,
    #[serde(default)]
    pub variables: BTreeMap<String, String>,
    #[serde(default)]
    pub secrets: BTreeMap<String, Option<String>>,
}

impl std::fmt::Debug for PushEnvironment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PushEnvironment")
            .field("repo", &self.repo)
            .field("variables", &self.variables)
            .field("secrets", &self.secrets.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

/// Forget the environment of `repo`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgetEnvironment {
    pub repo: String,
}

/// The repository `repo` names, however it is written: what a run's and an
/// environment's are matched by.
pub fn repository(repo: &str) -> String {
    let repo = repo.trim().trim_end_matches('/');
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    match repo.split_once("://") {
        Some((scheme, rest)) => {
            let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
            format!("{}://{}/{path}", scheme.to_lowercase(), host.to_lowercase())
        }
        None => repo.to_owned(),
    }
}

/// The shortest secret: a shorter one would be hidden wherever its letters
/// show, all over what commands print.
const MIN_SECRET: usize = 6;

impl PushEnvironment {
    /// This environment with its repository as runs name it, or what is wrong
    /// with it.
    pub fn checked(self) -> Result<Self> {
        let bad = |message: String| Error::new(Code::BadRequest, message);
        let repo = repository(&self.repo);
        if !repo.starts_with("https://") || repo.len() > 2048 {
            return Err(bad("Give the repository's https:// address.".into()));
        }
        if self.script.len() > MAX_SCRIPT {
            let most = MAX_SCRIPT >> 10;
            return Err(bad(format!("Keep the setup script under {most} KB.")));
        }
        if self.variables.len() + self.secrets.len() > MAX_NAMES {
            return Err(bad(format!(
                "Give at most {MAX_NAMES} variables and secrets."
            )));
        }
        let names = self.variables.keys().chain(self.secrets.keys());
        for name in names {
            if !variable(name) {
                return Err(bad(format!(
                    "{name} cannot name a variable: use letters, digits and _, not starting with a digit."
                )));
            }
            if reserved(name) {
                return Err(bad(format!(
                    "{name} is gratefulagents' own, so it cannot be set."
                )));
            }
            if self.variables.contains_key(name) && self.secrets.contains_key(name) {
                return Err(bad(format!("{name} is both a variable and a secret.")));
            }
        }
        let short = self.secrets.iter().find(|(_, value)| {
            value
                .as_ref()
                .is_some_and(|value| value.chars().count() < MIN_SECRET)
        });
        if let Some((name, _)) = short {
            return Err(bad(format!(
                "{name} is too short to hide wherever it shows: a secret has at least \
                 {MIN_SECRET} characters. Make it a variable instead."
            )));
        }
        let values = self
            .variables
            .values()
            .chain(self.secrets.values().flatten());
        if values.into_iter().any(|value| value.len() > MAX_VALUE) {
            let most = MAX_VALUE >> 10;
            return Err(bad(format!("Keep each value under {most} KB.")));
        }
        Ok(Self { repo, ..self })
    }
}

fn variable(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Names the runner sets itself: the way to GitHub, and what it goes by.
fn reserved(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    name.starts_with("GRATEFUL_")
        || name.starts_with("GIT_CONFIG")
        || name.starts_with("GH_")
        || ["HOME", "PATH", "SHELL"].contains(&name.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repository_is_known_however_it_is_written() {
        let one = repository("https://github.com/Acme/web");
        for same in [
            "https://GitHub.com/Acme/web.git",
            "https://github.com/Acme/web/",
            " https://github.com/Acme/web.git/ ",
        ] {
            assert_eq!(repository(same), one, "{same}");
        }
        assert_ne!(repository("https://github.com/acme/web"), one);
    }

    #[test]
    fn an_environment_is_checked() {
        let good = PushEnvironment {
            repo: "https://github.com/acme/web.git".into(),
            script: "cargo fetch".into(),
            variables: [("RUST_LOG".to_owned(), "debug".to_owned())].into(),
            secrets: [("NPM_TOKEN".to_owned(), Some("npm_x1".to_owned()))].into(),
        };
        assert_eq!(
            good.clone().checked().unwrap().repo,
            "https://github.com/acme/web"
        );
        let with = |name: &str| PushEnvironment {
            variables: [(name.to_owned(), "x".to_owned())].into(),
            ..good.clone()
        };
        for bad in [
            with("1X"),
            with("A-B"),
            with("GH_TOKEN"),
            with("grateful_Server"),
            with("PATH"),
            with("NPM_TOKEN"),
            PushEnvironment {
                repo: "git@github.com:acme/web".into(),
                ..good.clone()
            },
        ] {
            assert_eq!(bad.checked().unwrap_err().code, Code::BadRequest);
        }
        assert!(!format!("{good:?}").contains("npm_x1"));
        // Too short to hide wherever its letters show; kept as it is, it is.
        let short = |value: Option<&str>| PushEnvironment {
            secrets: [("FLAG".to_owned(), value.map(str::to_owned))].into(),
            ..good.clone()
        };
        let said = short(Some("true")).checked().unwrap_err().message;
        assert!(said.contains("Make it a variable"), "{said}");
        assert!(short(None).checked().is_ok());
    }
}
