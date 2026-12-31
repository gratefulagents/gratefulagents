//! Only the private background socket accepts tokens. SQLite holds the
//! non-secret settings and a reference to a versioned credential file.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, ensure};
use api::slack::{Check, Config, Probe, Status, Tokens, Update};
use api::{Code, Error, Result};
use aws_lc_rs::aead::{AES_256_GCM, RandomizedNonceKey};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use slack_kit::{Web, identifier, output, probe, sensitive, valid_branch};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::{Local, alias, run};
use crate::{Credentials, Service};

#[derive(Serialize, Deserialize)]
pub(crate) enum Request {
    Status,
    Check(Probe),
    Save(Box<Update>),
    Disconnect(i64),
}

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Slack settings (private)")
    }
}

pub(crate) fn unavailable() -> Error {
    Error::new(
        Code::Unavailable,
        "Can't reach Slack settings on this Mac. Reopen gratefulagents and try again.",
    )
}

fn invalid(message: &'static str) -> Error {
    Error::new(Code::BadRequest, message)
}
fn credentials() -> Error {
    Error::new(
        Code::Internal,
        "Can't access the Slack credentials in the app’s data folder on this Mac.",
    )
}

// A database reference must never become an arbitrary path.
fn file(credential: &str) -> Option<String> {
    let id = Uuid::try_parse(credential.strip_prefix("slack:")?).ok()?;
    Some(format!("slack-{id}-token"))
}

impl Service {
    async fn slack_request<T: DeserializeOwned>(&self, request: Request) -> Result<T> {
        let background = self.0.background.as_ref().ok_or_else(unavailable)?;
        let value = background.slack(request).await.map_err(|_| unavailable())?;
        serde_json::from_value(value).map_err(|_| unavailable())?
    }

    pub async fn slack(&self) -> Result<Status> {
        self.slack_request(Request::Status).await
    }

    pub async fn check_slack(&self, probe: &Probe) -> Result<Check> {
        self.slack_request(Request::Check(probe.clone())).await
    }

    pub async fn save_slack(&self, update: &Update) -> Result<Status> {
        self.slack_request(Request::Save(Box::new(update.clone())))
            .await
    }

    pub async fn delete_slack(&self, version: i64) -> Result<Status> {
        self.slack_request(Request::Disconnect(version)).await
    }

    pub async fn slack_folders(&self) -> anyhow::Result<Vec<String>> {
        let mut seen = HashSet::new();
        Ok(self
            .0
            .db
            .runs()
            .await?
            .iter()
            .filter_map(|r| r.folder()?.to_str())
            .filter(|p| seen.insert(*p) && Path::new(p).join(".git").exists())
            .take(100)
            .map(str::to_owned)
            .collect())
    }
}

#[derive(Serialize, Deserialize)]
struct Secret {
    tokens: Tokens,
    inbox: [u8; 32],
}

struct Saved {
    installation: String,
    credential: String,
    status: Status,
}

impl Saved {
    async fn read(service: &Service) -> Result<Self> {
        let (installation, credential, status): (String, String, String) =
            sqlx::query_as("SELECT installation,credential,status FROM slack_settings")
                .fetch_one(service.0.db.pool())
                .await
                .map_err(|_| unavailable())?;
        Ok(Self {
            installation,
            credential,
            status: serde_json::from_str(&status).map_err(|_| unavailable())?,
        })
    }

    fn revision(&self, expected: i64) -> Result<()> {
        if self.status.version != expected {
            return Err(Error::new(
                Code::Conflict,
                "Slack settings changed. Reload them before trying again.",
            ));
        }
        Ok(())
    }

    async fn secret(&self, store: &Credentials) -> Result<Secret> {
        let name = file(&self.credential).ok_or_else(credentials)?;
        store.read(&name)
            .await
            .map_err(|_| credentials())?
            .ok_or_else(|| invalid("The Slack tokens are missing on this Mac. Disconnect Slack, then connect it again."))
    }

    async fn write(&self, service: &Service) -> anyhow::Result<()> {
        let mut tx = service.0.db.pool().begin().await?;
        sqlx::query(
            "UPDATE slack_settings SET installation=?,credential=?,status=? WHERE singleton=1",
        )
        .bind(&self.installation)
        .bind(&self.credential)
        .bind(serde_json::to_string(&self.status)?)
        .execute(&mut *tx)
        .await?;
        if self.status.config.is_none() {
            sqlx::query("DELETE FROM slack_runs")
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM slack_inbox")
                .execute(&mut *tx)
                .await?;
        } else if self.status.config.as_ref().is_some_and(|c| !c.draft_runs) {
            sqlx::query("UPDATE slack_inbox SET body=NULL, draft=NULL WHERE lane='questions' AND (body IS NOT NULL OR draft IS NOT NULL)")
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

pub(crate) struct Manager {
    service: Service,
    store: Credentials,
    connected: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Manager {
    pub(crate) async fn open(service: Service, store: Credentials) -> anyhow::Result<Self> {
        let saved = Saved::read(&service).await?;
        let manager = Self {
            service,
            store,
            connected: Arc::default(),
            worker: Mutex::default(),
        };
        *manager.worker.lock().await = manager.listen(saved).await;
        Ok(manager)
    }

    pub(crate) fn enabled(&self) -> bool {
        // Stay alive while a listener is running or being changed.
        match self.worker.try_lock() {
            Ok(worker) => worker.is_some(),
            Err(_) => true,
        }
    }

    async fn listen(&self, saved: Saved) -> Option<JoinHandle<()>> {
        let config = saved.status.config.as_ref()?.clone();
        // Retrying a connection can't recover a missing token or inbox key.
        let mut secret = saved.secret(&self.store).await.ok()?;
        let service = self.service.clone();
        let store = self.store.clone();
        let connected = self.connected.clone();
        *crate::lock(&service.0.slack) = secret.tokens.personal.take().map(|token| {
            Arc::new(super::Personal {
                version: saved.status.version,
                installation: saved.installation.clone(),
                owner: config.owner.clone(),
                token,
                #[cfg(test)]
                url: format!("{}/mcp", store.slack_base),
            })
        });
        Some(tokio::spawn(async move {
            let mut delay = 1;
            loop {
                let started = tokio::time::Instant::now();
                let attempt = async {
                    let web = web(&store, &secret.tokens)?;
                    let identity = web.identity(&config.owner, &config.team).await?;
                    ensure!(
                        identity.app_id == saved.status.app_id
                            && identity.bot_id == saved.status.bot_id
                    );
                    let local = Local {
                        service: service.clone(),
                        store: store.clone(),
                        config: config.clone(),
                        web,
                        im: identity.im,
                        app_id: identity.app_id,
                        bot_id: identity.bot_id,
                        key: saved.installation.clone(),
                        arrived: Default::default(),
                        asking: Default::default(),
                        seal: RandomizedNonceKey::new(&AES_256_GCM, &secret.inbox)
                            .ok()
                            .context("Invalid inbox key")?,
                    };
                    tokio::select! {
                        r = local.listen(&connected) => r,
                        r = local.requests() => r,
                        r = local.updates() => r,
                        r = local.maintenance() => r,
                    }
                };
                // A transport error may contain a credential. Never log it.
                let _: anyhow::Result<()> = attempt.await;
                connected.store(false, Ordering::Release);
                if started.elapsed().as_secs() > 60 {
                    delay = 1;
                }
                tokio::time::sleep(Duration::from_secs(delay)).await;
                delay = (delay * 2).min(60);
            }
        }))
    }

    async fn halt(&self, worker: &mut Option<JoinHandle<()>>) {
        let previous = crate::lock(&self.service.0.slack).take();
        if let Some(previous) = previous {
            let name = runner_core::mcp::slack::mac(previous.version);
            drop(previous);
            for servers in crate::lock(&self.service.0.servers).values() {
                servers.set(&name, None);
            }
        }
        if let Some(task) = worker.take() {
            task.abort();
            let _ = task.await;
        }
        self.connected.store(false, Ordering::Release);
    }

    pub(crate) async fn stop(&self) {
        self.halt(&mut *self.worker.lock().await).await;
    }

    async fn forget(&self, credential: &str) -> Result<()> {
        if let Some(name) = file(credential) {
            self.store
                .write::<Secret>(&name, None)
                .await
                .map_err(|_| credentials())?;
        }
        Ok(())
    }

    pub(crate) async fn handle(&self, request: Request) -> Result<Value> {
        // Serialize edits, including probes. An old view must never take down
        // a newer listener, even momentarily.
        let mut worker = self.worker.lock().await;
        let mut old = Saved::read(&self.service).await?;
        old.status.connected = self.connected.load(Ordering::Acquire);
        old.status.personal = old
            .status
            .config
            .as_ref()
            .map(|_| crate::lock(&self.service.0.slack).is_some());
        old.status.needs_tokens = old.status.config.is_some() && worker.is_none();
        old.status.lists_people = true;
        let next = old.status.version + 1;
        let mut greet = None;
        let saved = match request {
            Request::Status => return serde_json::to_value(old.status).map_err(|_| unavailable()),
            Request::Check(probe) => {
                old.revision(probe.version)?;
                let (_, check, _) = self
                    .candidate(&old, &probe.owner, probe.tokens, true)
                    .await?;
                return serde_json::to_value(check).map_err(|_| unavailable());
            }
            Request::Disconnect(version) => {
                old.revision(version)?;
                Saved {
                    installation: String::new(),
                    credential: String::new(),
                    status: Status {
                        version: next,
                        lists_people: true,
                        ..Default::default()
                    },
                }
            }
            Request::Save(update) => {
                let Update {
                    version,
                    mut config,
                    tokens,
                } = *update;
                old.revision(version)?;
                validate(&mut config).await?;
                let (secret, check, web) =
                    self.candidate(&old, &config.owner, tokens, false).await?;
                if check.team != config.team {
                    return Err(invalid("The workspace changed. Test the connection again."));
                }
                let channels = probe::channels(&web, &config.channels).await?;
                let status = Status {
                    version: next,
                    managed: false,
                    connected: false,
                    needs_tokens: false,
                    config: Some(config),
                    workspace: check.workspace,
                    owner_name: check.owner_name,
                    app_id: check.app_id,
                    bot_id: check.bot_id,
                    has_user_token: !secret.tokens.user.is_empty(),
                    personal: Some(secret.tokens.personal.is_some()),
                    channels,
                    lists_people: true,
                };
                let installation = if old.installation.is_empty() {
                    Uuid::now_v7().to_string()
                } else {
                    old.installation.clone()
                };
                let credential = format!("slack:{}", Uuid::now_v7());
                let name = file(&credential).ok_or_else(credentials)?;
                self.store
                    .write(&name, Some(&secret))
                    .await
                    .map_err(|_| credentials())?;
                if old.status.config.is_none() {
                    greet = Some(web);
                }
                Saved {
                    installation,
                    credential,
                    status,
                }
            }
        };
        self.halt(&mut worker).await;
        if saved.write(&self.service).await.is_err() {
            *worker = self.listen(old).await;
            self.forget(&saved.credential).await?;
            return Err(unavailable());
        }
        let status = saved.status.clone();
        *worker = self.listen(saved).await;
        self.forget(&old.credential).await?;
        if let (Some(web), Some(config)) = (greet, status.config.clone()) {
            // The connection is saved whether or not this arrives.
            tokio::spawn(async move {
                let repo = config.repos.first().and_then(|p| alias(p));
                let _ = output::welcome(&web, &config.owner, "Mac", repo.unwrap_or_default()).await;
            });
        }
        serde_json::to_value(status).map_err(|_| unavailable())
    }

    async fn candidate(
        &self,
        old: &Saved,
        owner: &str,
        mut tokens: Tokens,
        discover: bool,
    ) -> Result<(Secret, Check, Web)> {
        const SWITCH: &str = "Disconnect Slack before changing the app, workspace or owner.";
        if tokens.remove_user && !tokens.user.is_empty() {
            return Err(invalid(
                "Either replace or remove the user token, not both.",
            ));
        }
        let mut socket = true;
        let mut personal = None;
        let mut inbox = [0; 32];
        if let Some(config) = &old.status.config {
            if owner != config.owner {
                return Err(invalid(SWITCH));
            }
            let saved = old.secret(&self.store).await?;
            inbox = saved.inbox;
            let previous = saved.tokens;
            personal = previous.personal;
            if tokens.app.is_empty() {
                tokens.app.clone_from(&previous.app);
            }
            if tokens.bot.is_empty() {
                tokens.bot.clone_from(&previous.bot);
            }
            if tokens.user.is_empty() && !tokens.remove_user {
                tokens.user = previous.user;
            }
            socket =
                !old.status.connected || tokens.app != previous.app || tokens.bot != previous.bot;
        } else {
            aws_lc_rs::rand::fill(&mut inbox).map_err(|_| credentials())?;
        }
        tokens.remove_user = false;
        let web = web(&self.store, &tokens)?;
        let check = probe::check(&web, owner, socket, discover).await?;
        if old.status.config.as_ref().is_some_and(|c| {
            c.team != check.team
                || old.status.app_id != check.app_id
                || old.status.bot_id != check.bot_id
        }) {
            return Err(invalid(SWITCH));
        }
        tokens.personal = probe::personal(&web, &check, tokens.personal, personal).await?;
        Ok((Secret { tokens, inbox }, check, web))
    }
}

fn web(_store: &Credentials, tokens: &Tokens) -> Result<Web> {
    if [&tokens.app, &tokens.bot, &tokens.user]
        .iter()
        .any(|s| s.len() > 4096 || s.chars().any(|c| c.is_control() || c.is_whitespace()))
    {
        return Err(invalid("Paste the Slack tokens without spaces."));
    }
    let web = Web::new(
        tokens.app.clone(),
        tokens.bot.clone(),
        (!tokens.user.is_empty()).then(|| tokens.user.clone()),
    )
    .map_err(|_| {
        invalid("Use an xapp- app token, an xoxb- bot token and, optionally, an xoxp- user token.")
    })?;
    #[cfg(test)]
    let web = {
        let mut web = web;
        web.base.clone_from(&_store.slack_base);
        web
    };
    Ok(web)
}

async fn validate(config: &mut Config) -> Result<()> {
    if !identifier(&config.owner, "UW")
        || !identifier(&config.team, "T")
        || !config.commanders.is_empty()
    {
        return Err(invalid("Only the verified Slack owner can use this Mac."));
    }
    if !(config.repos.is_empty() && config.branch.is_empty())
        && (!valid_branch(&config.branch) || sensitive(&config.branch))
    {
        return Err(invalid("Choose HEAD or a valid local branch."));
    }
    if !(1..=525600).contains(&config.idle_minutes) {
        return Err(invalid(
            "Thread timeout must be between 1 and 525600 minutes.",
        ));
    }
    if config.channels.len() > 100
        || config
            .channels
            .iter()
            .enumerate()
            .any(|(i, c)| !identifier(c, "CG") || config.channels[..i].contains(c))
    {
        return Err(invalid("Choose up to 100 different Slack channels."));
    }
    config.effort = config.effort.take().filter(|e| !e.is_empty());
    for s in std::iter::once(&config.model).chain(&config.effort) {
        if s.len() > 128
            || sensitive(s)
            || !s
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(invalid("Check the model name and reasoning effort."));
        }
    }
    if config.repos.len() > 100 {
        return Err(invalid("Choose up to 100 local Git repositories."));
    }
    if !config.channel_repos_chosen() {
        return Err(invalid(probe::CHANNEL_REPOS));
    }
    let mut names = HashSet::new();
    for folder in &mut config.repos {
        let error =
            || invalid("Choose the top folder of a local Git repository with at least one commit.");
        if !Path::new(folder).is_absolute() {
            return Err(error());
        }
        let path = tokio::fs::canonicalize(&*folder)
            .await
            .map_err(|_| error())?;
        if !run::validate_folder(&path).await {
            return Err(error());
        }
        let real = path.to_str().ok_or_else(error)?;
        for own in config.channel_repos.values_mut().filter(|r| *r == folder) {
            *own = real.into();
        }
        *folder = real.into();
        let name = alias(folder).ok_or_else(error)?;
        if name.len() > 100
            || name.trim().is_empty()
            || name.chars().any(char::is_control)
            || sensitive(name)
            || !names.insert(name.to_ascii_lowercase())
        {
            return Err(invalid(
                "Choose folders with different, non-sensitive names of at most 100 bytes.",
            ));
        }
    }
    Ok(())
}
