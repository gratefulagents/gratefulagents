//! Only the private background socket accepts tokens. SQLite holds the
//! non-secret settings and a reference to a versioned credential file. A
//! project can have a connection of its own, and there is one for all other
//! runs.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, ensure};
use api::slack::{
    Check, Config, Connection, Move, NOT_MOVED, Probe, Status, TAKEN, Tokens, Update,
};
use api::{Code, Error, Result};
use aws_lc_rs::aead::{AES_256_GCM, RandomizedNonceKey};
use runner_core::project::Project;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use slack_kit::{self as kit, Web, identifier, output, probe, sensitive, valid_branch};
use sqlx::{Sqlite, Transaction};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::project::Own;
use super::{Local, alias, run};
use crate::background::UPDATING;
use crate::{Credentials, Service, project};

#[derive(Serialize, Deserialize)]
pub(crate) enum Request {
    Status,
    Check(Probe),
    Save(Box<Update>),
    Disconnect(i64),
    /// One of the above, about a project's own. A helper from before knows
    /// nothing of these, rather than take them for the only one it has.
    Project(String, Box<Request>),
    All,
    Move(Move),
}

impl Request {
    /// The answer where nothing keeps tokens.
    pub(crate) fn unkept(&self) -> Result<Value> {
        match self {
            Self::Status => reply(Status::default()),
            Self::Project(_, request) => request.unkept(),
            Self::All => reply(Vec::<Connection>::new()),
            _ => Err(unavailable()),
        }
    }
}

fn reply(value: impl Serialize) -> Result<Value> {
    serde_json::to_value(value).map_err(|_| unavailable())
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
fn conflict(message: impl Into<String>) -> Error {
    Error::new(Code::Conflict, message)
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
        let value = background.slack(request).await.map_err(|error| {
            match error.to_string() == UPDATING {
                true => Error::new(Code::Unavailable, UPDATING),
                false => unavailable(),
            }
        })?;
        serde_json::from_value(value).map_err(|_| unavailable())?
    }

    async fn slack_of<T: DeserializeOwned>(
        &self,
        project: Option<&str>,
        request: Request,
    ) -> Result<T> {
        self.slack_request(match project {
            Some(project) => Request::Project(project.into(), Box::new(request)),
            None => request,
        })
        .await
    }

    /// The Slack of `project`, or that of all other runs.
    pub async fn slack(&self, project: Option<&str>) -> Result<Status> {
        self.slack_of(project, Request::Status).await
    }

    /// Every one that is set up, that of all other runs first. None if the
    /// background process is from before there could be several.
    pub async fn slack_connections(&self) -> Result<Option<Vec<Connection>>> {
        match self.slack_request(Request::All).await {
            Err(error) if error.message == UPDATING => Ok(None),
            all => all.map(Some),
        }
    }

    pub async fn check_slack(&self, project: Option<&str>, probe: &Probe) -> Result<Check> {
        self.slack_of(project, Request::Check(probe.clone())).await
    }

    pub async fn save_slack(&self, project: Option<&str>, update: &Update) -> Result<Status> {
        self.slack_of(project, Request::Save(Box::new(update.clone())))
            .await
    }

    pub async fn delete_slack(&self, project: Option<&str>, version: i64) -> Result<Status> {
        self.slack_of(project, Request::Disconnect(version)).await
    }

    pub async fn move_slack(&self, change: &Move) -> Result<Status> {
        self.slack_request(Request::Move(change.clone())).await
    }

    /// The folders runs from Slack can work in: those of `project`, or for all
    /// other runs the ones there are to choose from.
    pub async fn slack_folders(&self, project: Option<&str>) -> anyhow::Result<Vec<String>> {
        if let Some(project) = project {
            return Ok(folders(&self.project_by_id(project).await?).await);
        }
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

/// Those of the project that a run from Slack can work in a copy of. There
/// they go by their names alone.
pub(super) async fn folders(project: &Project) -> Vec<String> {
    let mut names = HashSet::new();
    let mut usable = Vec::new();
    for workspace in &project.workspaces {
        let folder = &workspace.location;
        if run::validate_folder(Path::new(folder)).await
            && alias(folder).is_some_and(|name| named(name, &mut names))
        {
            usable.push(folder.clone());
        }
    }
    usable
}

/// Whether a folder can go by `name` in Slack, beside those in `names`.
fn named(name: &str, names: &mut HashSet<String>) -> bool {
    name.len() <= 100
        && !name.trim().is_empty()
        && !name.chars().any(char::is_control)
        && !sensitive(name)
        && names.insert(name.to_ascii_lowercase())
}

/// Have `config` go by the project's `folders`, whatever it says of any.
pub(super) fn confine(config: &mut Config, folders: Vec<String>) {
    config.confine(folders);
    if config.branch.is_empty() {
        config.branch = "HEAD".into();
    }
}

#[derive(Serialize, Deserialize)]
struct Secret {
    tokens: Tokens,
    inbox: [u8; 32],
}

struct Saved {
    /// Empty for all other runs.
    project: String,
    installation: String,
    credential: String,
    status: Status,
}

type Row = (String, String, String, String);

impl Saved {
    fn of((project, installation, credential, status): Row) -> Result<Self> {
        Ok(Self {
            project,
            installation,
            credential,
            status: serde_json::from_str(&status).map_err(|_| unavailable())?,
        })
    }

    /// Nothing is saved for a project until it gets a connection.
    async fn read(service: &Service, project: &str) -> Result<Self> {
        let row: Option<Row> = sqlx::query_as(
            "SELECT project,installation,credential,status FROM slack_connections WHERE project=?",
        )
        .bind(project)
        .fetch_optional(service.0.db.pool())
        .await
        .map_err(|_| unavailable())?;
        Self::of(row.unwrap_or_else(|| (project.into(), String::new(), String::new(), "{}".into())))
    }

    async fn all(service: &Service) -> Result<Vec<Self>> {
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT project,installation,credential,status FROM slack_connections ORDER BY project",
        )
        .fetch_all(service.0.db.pool())
        .await
        .map_err(|_| unavailable())?;
        rows.into_iter().map(Self::of).collect()
    }

    /// The same connection once it is gone, but for its version: an editor
    /// left open must not bring it back.
    fn gone(&self, version: i64) -> Self {
        Self {
            project: self.project.clone(),
            installation: String::new(),
            credential: String::new(),
            status: Status {
                version,
                lists_people: true,
                ..Default::default()
            },
        }
    }

    fn revision(&self, expected: i64) -> Result<()> {
        if self.status.version != expected {
            return Err(conflict(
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

    async fn put(&self, tx: &mut Transaction<'_, Sqlite>) -> anyhow::Result<()> {
        let put = sqlx::query(
            "INSERT INTO slack_connections (project,installation,credential,status)
             SELECT ?1,?2,?3,?4 WHERE ?1='' OR EXISTS (SELECT 1 FROM projects WHERE id=?1)
             ON CONFLICT (project) DO UPDATE SET installation=excluded.installation,
               credential=excluded.credential, status=excluded.status",
        )
        .bind(&self.project)
        .bind(&self.installation)
        .bind(&self.credential)
        .bind(serde_json::to_string(&self.status)?)
        .execute(&mut **tx)
        .await?;
        ensure!(put.rows_affected() == 1, "The project is gone");
        Ok(())
    }

    /// In place of `before`.
    async fn write(&self, service: &Service, before: &Self) -> anyhow::Result<()> {
        let mut tx = service.0.db.pool().begin().await?;
        self.put(&mut tx).await?;
        if self.status.config.is_none() {
            for of_connection in [
                "DELETE FROM slack_runs WHERE installation=?",
                "DELETE FROM slack_inbox WHERE installation=?",
                "DELETE FROM slack_project_threads WHERE installation=?",
            ] {
                sqlx::query(of_connection)
                    .bind(&before.installation)
                    .execute(&mut *tx)
                    .await?;
            }
        } else if self.status.config.as_ref().is_some_and(|c| !c.draft_runs) {
            sqlx::query("UPDATE slack_inbox SET body=NULL, draft=NULL WHERE installation=? AND lane='questions' AND (body IS NOT NULL OR draft IS NOT NULL)")
                .bind(&self.installation)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// In place of `before`, with its threads. Those with the conversation of
    /// a project are still known, but that is only for its own Slack.
    async fn take_over(&mut self, service: &Service, before: &Self) -> anyhow::Result<()> {
        let mut tx = service.0.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        // Two can't have the same installation.
        before.gone(self.status.version).put(&mut tx).await?;
        if !self.project.is_empty()
            && let Some(config) = &mut self.status.config
        {
            let mut folders = Vec::new();
            for folder in std::mem::take(&mut config.repos) {
                if project::adopt(&mut tx, &self.project, &folder).await? {
                    folders.push(folder);
                }
            }
            confine(config, folders);
            sqlx::query(
                "UPDATE runs SET project=? WHERE plain AND project IS NULL
                 AND id IN (SELECT run_id FROM slack_runs WHERE installation=?)",
            )
            .bind(&self.project)
            .bind(&self.installation)
            .execute(&mut *tx)
            .await?;
        }
        for left in [
            "DELETE FROM slack_runs WHERE installation=?
             AND run_id IN (SELECT id FROM runs WHERE coordinates IS NOT NULL)",
            // What was sent before was for what it was used for then.
            "UPDATE slack_inbox SET body=NULL
             WHERE installation=? AND lane<>'questions' AND body IS NOT NULL",
        ] {
            sqlx::query(left)
                .bind(&self.installation)
                .execute(&mut *tx)
                .await?;
        }
        self.put(&mut tx).await?;
        tx.commit().await?;
        Ok(())
    }
}

/// A connection that listens.
struct Worker {
    task: JoinHandle<()>,
    connected: Arc<AtomicBool>,
}

/// By project, with that of all other runs as none.
type Workers = HashMap<String, Worker>;

pub(crate) struct Manager {
    service: Service,
    store: Credentials,
    workers: Mutex<Workers>,
}

impl Manager {
    pub(crate) async fn open(service: Service, store: Credentials) -> anyhow::Result<Self> {
        let saved = Saved::all(&service).await?;
        let manager = Self {
            service,
            store,
            workers: Mutex::default(),
        };
        let mut workers = manager.workers.lock().await;
        for saved in saved {
            manager.listen(&mut workers, saved).await;
        }
        drop(workers);
        Ok(manager)
    }

    pub(crate) fn enabled(&self) -> bool {
        // Stay alive while a listener is running or being changed.
        match self.workers.try_lock() {
            Ok(workers) => !workers.is_empty(),
            Err(_) => true,
        }
    }

    async fn listen(&self, workers: &mut Workers, saved: Saved) {
        let Some(config) = saved.status.config.clone() else {
            return;
        };
        // Retrying a connection can't recover a missing token or inbox key.
        let Ok(mut secret) = saved.secret(&self.store).await else {
            return;
        };
        let service = self.service.clone();
        let store = self.store.clone();
        let name = saved.project.clone();
        if let Some(token) = secret.tokens.personal.take() {
            let personal = super::Personal {
                version: saved.status.version,
                installation: saved.installation.clone(),
                owner: config.owner.clone(),
                token,
                #[cfg(test)]
                url: format!("{}/mcp", store.slack_base),
            };
            crate::lock(&service.0.slack).insert(name.clone(), Arc::new(personal));
        }
        let connected = Arc::new(AtomicBool::new(false));
        let shown = connected.clone();
        let task = tokio::spawn(async move {
            let mut delay = 1;
            loop {
                let started = tokio::time::Instant::now();
                let attempt = async {
                    let mut config = config.clone();
                    let project = match saved.project.as_str() {
                        "" => None,
                        id => {
                            let (own, folders) = Own::open(&service, id).await?;
                            confine(&mut config, folders);
                            Some(own)
                        }
                    };
                    let web = web(&store, &secret.tokens)?;
                    let identity = web.identity(&config.owner, &config.team).await?;
                    ensure!(
                        identity.app_id == saved.status.app_id
                            && identity.bot_id == saved.status.bot_id
                    );
                    let local = Local {
                        service: service.clone(),
                        store: store.clone(),
                        config,
                        project,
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
                let ended: anyhow::Result<()> = attempt.await;
                connected.store(false, Ordering::Release);
                if ended.is_ok() {
                    // The project changed, not Slack.
                    continue;
                }
                if started.elapsed().as_secs() > 60 {
                    delay = 1;
                }
                tokio::time::sleep(Duration::from_secs(delay)).await;
                delay = (delay * 2).min(60);
            }
        });
        let worker = Worker {
            task,
            connected: shown,
        };
        workers.insert(name, worker);
    }

    async fn halt(&self, workers: &mut Workers, project: &str) {
        let previous = crate::lock(&self.service.0.slack).remove(project);
        if let Some(previous) = previous {
            let name = runner_core::mcp::slack::mac(previous.version);
            drop(previous);
            for (servers, _) in crate::lock(&self.service.0.servers).values() {
                servers.set(&name, None);
            }
        }
        if let Some(worker) = workers.remove(project) {
            worker.task.abort();
            let _ = worker.task.await;
        }
    }

    pub(crate) async fn stop(&self) {
        let mut workers = self.workers.lock().await;
        for project in Vec::from_iter(workers.keys().cloned()) {
            self.halt(&mut workers, &project).await;
        }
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

    /// What is saved, with how it is right now.
    fn now(&self, workers: &Workers, mut status: Status, project: &str) -> Status {
        let worker = workers.get(project);
        status.connected = worker.is_some_and(|w| w.connected.load(Ordering::Acquire));
        status.personal = status
            .config
            .as_ref()
            .map(|_| crate::lock(&self.service.0.slack).contains_key(project));
        status.needs_tokens = status.config.is_some() && worker.is_none();
        status.lists_people = true;
        status
    }

    pub(crate) async fn handle(&self, request: Request) -> Result<Value> {
        // Serialize edits, including probes. An old view must never take down
        // a newer listener, even momentarily.
        let mut workers = self.workers.lock().await;
        match request {
            Request::All => {
                let saved = Saved::all(&self.service).await?;
                let set_up = saved.into_iter().filter(|s| s.status.config.is_some());
                let connection = |saved: Saved| Connection {
                    status: self.now(&workers, saved.status, &saved.project),
                    project: Some(saved.project).filter(|project| !project.is_empty()),
                };
                reply(set_up.map(connection).collect::<Vec<_>>())
            }
            Request::Move(change) => reply(self.hand_over(&mut workers, change).await?),
            Request::Project(id, request) => {
                let project = self.service.project_by_id(&id).await;
                let project = project.map_err(|_| invalid("There is no such project."))?;
                self.change(&mut workers, Some(project), *request).await
            }
            request => self.change(&mut workers, None, request).await,
        }
    }

    /// One more than any has had, so that no two sign-ins go by the same name.
    async fn next_version(&self) -> Result<i64> {
        let saved = Saved::all(&self.service).await?;
        Ok(saved.iter().map(|s| s.status.version).max().unwrap_or(0) + 1)
    }

    /// Two listeners for one app would each hear only some of what is said, also
    /// of what is said in different workspaces.
    async fn unused(&self, project: &str, check: &Check) -> Result<()> {
        let saved = Saved::all(&self.service).await?;
        let other = saved.into_iter().find(|s| {
            s.project != project && s.status.config.is_some() && s.status.app_id == check.app_id
        });
        let Some(other) = other else { return Ok(()) };
        let whose = match other.project.as_str() {
            "" => "all other runs".into(),
            id => match self.service.project_by_id(id).await {
                Ok(project) => format!("“{}”", project.title()),
                Err(_) => "another project".into(),
            },
        };
        Err(conflict(format!(
            "This Slack app is already connected for {whose}. Change what it’s used for there, or create another app."
        )))
    }

    async fn change(
        &self,
        workers: &mut Workers,
        project: Option<Project>,
        request: Request,
    ) -> Result<Value> {
        let id = project.as_ref().and_then(|p| p.id.as_deref());
        let id = id.unwrap_or_default();
        let mut old = Saved::read(&self.service, id).await?;
        old.status = self.now(workers, old.status, id);
        if let (Some(project), Some(config)) = (&project, &mut old.status.config) {
            // They can have changed since it was saved.
            confine(config, folders(project).await);
        }
        let mut greet = None;
        let saved = match request {
            Request::Status => return reply(old.status),
            Request::Check(probe) => {
                old.revision(probe.version)?;
                let (_, check, _) = self
                    .candidate(&old, &probe.owner, probe.tokens, true)
                    .await?;
                self.unused(id, &check).await?;
                return reply(check);
            }
            Request::Disconnect(version) => {
                old.revision(version)?;
                old.gone(self.next_version().await?)
            }
            Request::Save(update) => {
                let Update {
                    version,
                    mut config,
                    tokens,
                } = *update;
                old.revision(version)?;
                match &project {
                    Some(project) => confine(&mut config, folders(project).await),
                    None => config.conversation = false,
                }
                validate(&mut config).await?;
                let (secret, check, web) =
                    self.candidate(&old, &config.owner, tokens, false).await?;
                if check.team != config.team {
                    return Err(invalid("The workspace changed. Test the connection again."));
                }
                self.unused(id, &check).await?;
                let channels = probe::channels(&web, &config.channels).await?;
                let status = Status {
                    version: self.next_version().await?,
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
                    project: id.into(),
                    installation,
                    credential,
                    status,
                }
            }
            Request::Project(..) | Request::All | Request::Move(_) => return Err(unavailable()),
        };
        self.halt(workers, id).await;
        if saved.write(&self.service, &old).await.is_err() {
            self.listen(workers, old).await;
            self.forget(&saved.credential).await?;
            return Err(unavailable());
        }
        let status = saved.status.clone();
        self.listen(workers, saved).await;
        self.sign_in().await;
        self.forget(&old.credential).await?;
        if let (Some(web), Some(config)) = (greet, status.config.clone()) {
            let name = project
                .as_ref()
                .map(|project| (id.to_owned(), project.title()));
            // The connection is saved whether or not this arrives.
            tokio::spawn(async move {
                let repo = config.repos.first().and_then(|p| alias(p));
                let project = name.as_ref().map(|(id, title)| kit::Project {
                    id,
                    title,
                    conversation: config.conversation,
                });
                let repo = repo.unwrap_or_default();
                let _ = output::welcome(&web, &config.owner, "Mac", repo, project).await;
            });
        }
        reply(status)
    }

    async fn hand_over(&self, workers: &mut Workers, change: Move) -> Result<Status> {
        let from = change.from.unwrap_or_default();
        let to = change.to.unwrap_or_default();
        let old = Saved::read(&self.service, &from).await?;
        old.revision(change.version)?;
        let Some(mut config) = old.status.config.clone().filter(|_| from != to) else {
            return Err(invalid(NOT_MOVED));
        };
        if !to.is_empty() {
            let project = self.service.project_by_id(&to).await;
            project.map_err(|_| invalid("There is no such project."))?;
        }
        if Saved::read(&self.service, &to)
            .await?
            .status
            .config
            .is_some()
        {
            return Err(conflict(TAKEN));
        }
        if !from.is_empty() {
            // They were the project's own to say.
            let project = self.service.project_by_id(&from).await;
            confine(
                &mut config,
                folders(&project.map_err(|_| unavailable())?).await,
            );
            config.conversation = false;
        }
        let mut next = Saved {
            project: to,
            installation: old.installation.clone(),
            credential: old.credential.clone(),
            status: Status {
                version: self.next_version().await?,
                config: Some(config),
                ..old.status.clone()
            },
        };
        self.halt(workers, &from).await;
        if let Err(error) = next.take_over(&self.service, &old).await {
            self.listen(workers, old).await;
            return Err(match error.is::<sqlx::Error>() {
                true => unavailable(),
                // Why the project can't have its folders.
                false => conflict(error.to_string()),
            });
        }
        let status = next.status.clone();
        self.listen(workers, next).await;
        self.sign_in().await;
        Ok(status)
    }

    /// Give the runs at work the sign-in of the Slack they belong to now.
    async fn sign_in(&self) {
        let all: Vec<_> = crate::lock(&self.service.0.servers)
            .iter()
            .map(|(run, (servers, _))| (run.clone(), servers.clone()))
            .collect();
        for (run, servers) in all {
            super::add_to_run(&self.service.0, &run, &servers).await;
        }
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
    if !slack_kit::input::valid_model(config) {
        return Err(invalid("Check the model name and reasoning effort."));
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
        if !named(alias(folder).ok_or_else(error)?, &mut names) {
            return Err(invalid(
                "Choose folders with different, non-sensitive names of at most 100 bytes.",
            ));
        }
    }
    Ok(())
}
