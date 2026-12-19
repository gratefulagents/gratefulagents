//! Claude Code owns this sign-in, including refresh and secure storage. The
//! marker is only a choice of local profile. There is no credential to export.

use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rig_core::http_client::DynHttpClient;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::time::timeout;

use super::{Group, Local, Program, command, sdk};
use crate::claude;
use crate::model::{Limits, ModelChoice};

#[derive(Clone)]
pub struct Profile {
    dir: PathBuf,
    program: Program,
}

impl Profile {
    pub(crate) fn new(home: &Path) -> Self {
        Self {
            dir: home.join("claude-code"),
            program: Program::Installed,
        }
    }

    #[cfg(test)]
    pub(super) fn with_program(home: &Path, program: Option<PathBuf>) -> Self {
        Self {
            program: Program::Test(program),
            ..Self::new(home)
        }
    }

    fn marker(&self) -> PathBuf {
        self.dir.join("signed-in")
    }

    // The CLI changes cwd between calls and keys its credentials by config
    // path. Use one physical path, even for a relative or aliased app home.
    fn config(&self) -> Result<PathBuf> {
        ensure!(
            self.dir.symlink_metadata()?.is_dir(),
            "Expected a dedicated Claude Code folder."
        );
        Ok(self.dir.canonicalize()?)
    }

    pub(crate) fn active(&self) -> bool {
        !self.dir.is_symlink() && self.marker().symlink_metadata().is_ok_and(|m| m.is_file())
    }

    /// A fresh cache key on every login, without reading any account details.
    pub fn fingerprint(&self) -> Result<crate::RejectedToken> {
        Ok(crate::RejectedToken::of(&std::fs::read_to_string(
            self.marker(),
        )?))
    }

    pub(crate) async fn sign_in(&self) -> Result<()> {
        let program = self.program.path()?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        let config = self.config()?;
        let mut child = command(&program, &config, &config)
            .args(["auth", "login", "--claudeai"])
            .stdout(Stdio::null())
            .spawn()
            .context("Could not start Claude Code sign-in.")?;
        let _group = Group::of(&child);
        // Keep stdin open for the browser callback. Never display CLI output:
        // it can include an authorization URL with a private state parameter.
        let _input = child.stdin.take();
        let status = timeout(claude::TTL, child.wait())
            .await
            .context("Claude Code sign-in timed out. Try again.")??;
        ensure!(
            status.success(),
            "Claude Code did not finish signing in. Try again or use a Claude sign-in code."
        );
        Self::status(&program, &config).await?;
        let stamp =
            getrandom::u64().map_err(|_| anyhow::anyhow!("Could not mark the new sign-in."))?;
        crate::mcp::write_private(&self.marker(), &format!("subscription-{stamp}"))
    }

    async fn status(program: &Path, config: &Path) -> Result<Option<String>> {
        let child = command(program, config, config)
            .args(["auth", "status", "--json"])
            .stdin(Stdio::null())
            .spawn()?;
        let _group = Group::of(&child);
        let output = timeout(Duration::from_secs(15), child.wait_with_output())
            .await
            .context("Claude Code took too long to check the sign-in.")??;
        let status: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
        ensure!(
            output.status.success()
                && status["loggedIn"] == true
                && status["authMethod"] == "claude.ai"
                && status["apiProvider"] == "firstParty"
                && (status["apiKeySource"].is_null() || status["apiKeySource"] == "none"),
            "Sign in with a Claude Code subscription, not an API key or Console account."
        );
        Ok(status["email"]
            .as_str()
            .filter(|s| crate::login::safe_email(s))
            .map(str::to_owned))
    }

    pub(super) async fn check(&self) -> Result<(PathBuf, Option<String>)> {
        ensure!(self.active(), "Sign in to Claude Code first.");
        let config = self.config()?;
        let email = Self::status(&self.program.path()?, &config).await?;
        Ok((config, email))
    }

    /// For display in Accounts only. Never save or log the status reply.
    pub async fn account_label(&self) -> Result<Option<String>> {
        let (_, email) = self.check().await?;
        Ok(email)
    }

    pub(crate) async fn sign_out(&self) -> Result<()> {
        ensure!(self.active(), "Sign in to Claude Code first.");
        let config = self.config()?;
        let mut child = command(&self.program.path()?, &config, &config)
            .args(["auth", "logout"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()?;
        let _group = Group::of(&child);
        let status = timeout(Duration::from_secs(20), child.wait())
            .await
            .context("Claude Code sign-out timed out.")??;
        ensure!(
            status.success(),
            "Claude Code did not finish signing out. Try again."
        );
        std::fs::remove_file(self.marker())?;
        Ok(())
    }

    pub(crate) fn client(&self, http: DynHttpClient) -> DynHttpClient {
        DynHttpClient::new(Local {
            http,
            home: self.dir.clone(),
            program: self.program.clone(),
            profile: Some(self.clone()),
        })
    }

    // Control requests need no user prompt and start no model turn.
    async fn info(&self, usage: bool) -> Result<Value> {
        let (config, _) = self.check().await?;
        let cwd = tempfile::tempdir_in(&config)?;
        let mut child = sdk(&self.program.path()?, cwd.path(), &config)
            .arg("--tools=")
            .spawn()?;
        let _group = Group::of(&child);
        let mut stdin = child.stdin.take().context("Claude Code did not start.")?;
        let mut lines =
            BufReader::new(child.stdout.take().context("Claude Code did not start.")?).lines();
        timeout(Duration::from_secs(15), async {
            for method in ["initialize", "get_usage"] {
                let mut request = json!({"subtype":method});
                if method == "get_usage" {
                    // We only need plan limits, not a scan of local transcripts.
                    request["skip_behaviors"] = true.into();
                }
                let msg = json!({"type":"control_request", "request_id":method, "request":request});
                stdin.write_all(format!("{msg}\n").as_bytes()).await?;
                loop {
                    let line = lines
                        .next_line()
                        .await?
                        .context("Claude Code did not reply.")?;
                    let mut msg: Value = serde_json::from_str(&line)
                        .context("Could not read Claude Code's reply.")?;
                    if msg["type"] != "control_response" || msg["response"]["request_id"] != method
                    {
                        continue;
                    }
                    ensure!(
                        msg["response"]["subtype"] == "success",
                        "Claude Code could not read the subscription."
                    );
                    let data = msg["response"]["response"].take();
                    if method == "initialize" {
                        ensure!(
                            subscription(&data),
                            "Claude Code needs a subscription sign-in."
                        );
                    }
                    if !usage || method == "get_usage" {
                        return Ok(data);
                    }
                    break;
                }
            }
            anyhow::bail!("Claude Code did not reply.")
        })
        .await
        .context("Claude Code took too long to read the subscription.")?
    }

    pub async fn models(&self) -> Result<Vec<ModelChoice>> {
        let info = self.info(false).await?;
        let mut choices = Vec::new();
        for entry in info["models"].as_array().into_iter().flatten() {
            if entry["disabled"] == true {
                continue;
            }
            let Some(id) = entry["resolvedModel"]
                .as_str()
                .filter(|s| claude::valid_id(s))
                .or_else(|| entry["value"].as_str().filter(|s| claude::valid_id(s)))
            else {
                continue;
            };
            if choices.iter().any(|m: &ModelChoice| m.id == id) {
                continue;
            }
            let mut capabilities = json!({"effort":{"supported":entry["supportsEffort"]},
                "thinking":{"types":{"adaptive":{"supported":entry["supportsAdaptiveThinking"]}}}});
            if let Some(levels) = entry["supportedEffortLevels"].as_array() {
                for key in ["low", "medium", "high", "xhigh", "max"] {
                    capabilities["effort"][key] =
                        json!({"supported":levels.iter().any(|v| v == key)});
                }
            }
            let name = entry["description"]
                .as_str()
                .and_then(|s| s.split('·').next())
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= 64)
                .or_else(|| entry["displayName"].as_str())
                .unwrap_or(id);
            let name = if name.starts_with("Claude ") || name == id {
                name.to_owned()
            } else {
                format!("Claude {name}")
            };
            choices.push(claude::choice(id, &name, &capabilities));
        }
        ensure!(!choices.is_empty(), "Claude Code did not list any models.");
        Ok(choices)
    }

    pub async fn limits(&self) -> Result<Limits> {
        let info = self.info(true).await?;
        ensure!(
            info["rate_limits_available"] != false,
            "Claude did not report a usage window."
        );
        claude::usage(&info["rate_limits"])
    }
}

// SDK settings can differ from `auth status`. Reject contradictory account
// metadata before sending a prompt, even if the status check just passed.
pub(super) fn subscription(init: &Value) -> bool {
    let account = &init["account"];
    (account["apiProvider"].is_null() || account["apiProvider"] == "firstParty")
        && (account["apiKeySource"].is_null() || account["apiKeySource"] == "none")
}
