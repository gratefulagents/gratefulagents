//! Settings are shared by the replicas. A change waits for the old listener
//! to relinquish its lease before installing the new credentials or policy.
//! Each project can have a connection of its own, beside the one for all other
//! runs, which may be set up by the deployment.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use api::slack::{self as settings, Channel, Check, Config, Move, Probe, Status, Tokens, Update};
use api::{Code, Error, Relay, Result, Runner, reachable};
use runner_core::mcp::slack;
use runner_core::project::{Project, Workspace};
use serde::{Deserialize, Serialize};
use sqlx::PgExecutor;
use tokio::time::{sleep, timeout};
use tracing::warn;
use uuid::Uuid;

use super::project::Own;
use super::{
    Settings, Slack, Web, checkout_url, identifier, probe, repository, sensitive, valid_branch,
};
use crate::runs::Tx;
use crate::seal::{Sealer, TokenKey};
use crate::watch::{self, Signal};
use crate::{PgServer, db, digest, projects, run_id, runs};

pub(super) const MANAGED: i64 = -1;
// Keep the original socket lease across a rolling upgrade. An editor takes
// CHANGE first, so even a just-elected listener knows to release SOCKET.
const SOCKET: i64 = 381922428773;
const CHANGE: i64 = SOCKET + 1;
// One for all connections, as no two may be of the same app.
const EDIT: i64 = SOCKET + 2;

/// CHANGE and SOCKET of the connection of `project`.
fn leases(project: Option<Uuid>) -> [i64; 2] {
    let Some(id) = project else {
        return [CHANGE, SOCKET];
    };
    ["change", "socket"].map(|lease| {
        let key = digest(&format!("slack.{lease}:{id}"));
        i64::from_be_bytes(key[..8].try_into().expect("8 of its 32 bytes"))
    })
}

pub(crate) struct Connection {
    seal: Arc<Sealer>,
    managed: Option<Settings>,
    #[cfg(test)]
    pub(super) base: std::sync::OnceLock<String>,
}

impl Connection {
    pub(crate) fn new(key: &TokenKey, managed: Option<Settings>) -> anyhow::Result<Self> {
        Ok(Self {
            seal: Arc::new(Sealer::new(key)?),
            managed,
            #[cfg(test)]
            base: Default::default(),
        })
    }

    fn web(&self, tokens: &Tokens) -> Result<Web> {
        let web = Web::new(
            tokens.app.clone(),
            tokens.bot.clone(),
            (!tokens.user.is_empty()).then(|| tokens.user.clone()),
        )
        .map_err(|_| {
            invalid(
                "Use an xapp- app token, an xoxb- bot token and, optionally, an xoxp- user token.",
            )
        })?;
        #[cfg(test)]
        let web = {
            let mut web = web;
            web.base = self.base.get().cloned().unwrap_or_default();
            web
        };
        Ok(web)
    }

    /// What the deployment set up, which is for all other runs.
    fn managed(&self, project: Option<Uuid>) -> Option<&Settings> {
        self.managed.as_ref().filter(|_| project.is_none())
    }

    /// Only a connection the app made can be changed there.
    fn editable(&self, project: Option<Uuid>) -> Result<()> {
        match self.managed(project) {
            Some(_) => Err(managed()),
            None => Ok(()),
        }
    }

    fn open(&self, project: Option<Uuid>, version: i64, sealed: &[u8]) -> Result<Saved> {
        let mut saved: Saved = self
            .seal
            .open(&label(project, version), sealed)
            .and_then(|s| serde_json::from_str(&s).ok())
            .ok_or_else(|| {
                Error::new(
                    Code::Internal,
                    "Can't read the Slack settings. Check the server token key.",
                )
            })?;
        // Older versions allowed teammate requests and a personal sign-in together.
        if saved.tokens.personal.is_some() {
            saved.config.commanders.clear();
        }
        Ok(saved)
    }

    fn seal(&self, project: Option<Uuid>, version: i64, saved: &Saved) -> Result<Vec<u8>> {
        let plain = serde_json::to_string(saved);
        let plain = plain.map_err(|_| invalid("Could not save the Slack settings."))?;
        Ok(self.seal.seal(&label(project, version), &plain))
    }
}

/// What sealed settings are bound to, so that none can take another's place.
fn label(project: Option<Uuid>, version: i64) -> String {
    match project {
        Some(id) => format!("slack.settings:{version}:{id}"),
        None => format!("slack.settings:{version}"),
    }
}

#[derive(Serialize, Deserialize)]
struct Saved {
    config: Config,
    tokens: Tokens,
    workspace: String,
    #[serde(default)]
    owner_name: String,
    #[serde(default)]
    channels: Vec<Channel>,
    app_id: String,
    bot_id: String,
}

fn invalid(message: &'static str) -> Error {
    Error::new(Code::BadRequest, message)
}

fn changed() -> Error {
    Error::new(
        Code::Conflict,
        "Slack settings changed. Reload them before trying again.",
    )
}

fn managed() -> Error {
    Error::new(
        Code::Forbidden,
        "Slack is configured by your server deployment. Change it there.",
    )
}

/// Whether `config` can be used, by its `own` project or for all other runs.
fn validate(config: &Config, own: bool) -> Result<()> {
    let unique = |ids: &[String]| {
        ids.iter()
            .enumerate()
            .all(|(i, id)| !ids[..i].iter().any(|s| s.eq_ignore_ascii_case(id)))
    };
    if !identifier(&config.team, "T") || !identifier(&config.owner, "UW") {
        return Err(invalid(
            "Test the connection with your Slack member ID first.",
        ));
    }
    if config.repos.len() > 100
        || !unique(&config.repos)
        || !config.repos.iter().all(|s| repository(s) && !sensitive(s))
    {
        return Err(invalid(
            "Choose up to 100 different GitHub repositories in owner/name format.",
        ));
    }
    // Each repository of a project has its own.
    if !own && (!valid_branch(&config.branch) || sensitive(&config.branch)) {
        return Err(invalid("Enter a valid default branch name."));
    }
    if config.channels.len() > 100
        || !unique(&config.channels)
        || !config.channels.iter().all(|s| identifier(s, "CG"))
    {
        return Err(invalid("Choose up to 100 different Slack channels."));
    }
    if !config.channel_repos_chosen() {
        return Err(invalid(probe::CHANNEL_REPOS));
    }
    if config.commanders.len() > 100
        || !unique(&config.commanders)
        || !config
            .commanders
            .iter()
            .all(|s| identifier(s, "UW") && s != &config.owner)
    {
        return Err(invalid(
            "Use up to 100 different teammate IDs, excluding your own.",
        ));
    }
    if !(1..=525600).contains(&config.idle_minutes) {
        return Err(invalid(
            "Thread timeout must be between 1 and 525600 minutes.",
        ));
    }
    if !slack_kit::input::valid_model(config) {
        return Err(invalid("Check the model name and reasoning effort."));
    }
    Ok(())
}

#[derive(Default, sqlx::FromRow)]
struct Row {
    project: Option<Uuid>,
    revision: i64,
    sealed: Option<Vec<u8>>,
    live: Option<i64>,
    workspace: Option<String>,
    app_id: Option<String>,
    bot_id: Option<String>,
}

/// Every one there is, that of all other runs first.
async fn rows(executor: impl PgExecutor<'_>) -> Result<Vec<Row>> {
    sqlx::query_as(
        "SELECT project,revision,sealed,workspace,app_id,bot_id,
        CASE WHEN live_at > now_ms()-15000 THEN live_revision END AS live FROM slack_connections
        ORDER BY project NULLS FIRST",
    )
    .fetch_all(executor)
    .await
    .map_err(db)
}

/// That of `project` among `rows`. Nothing is saved for one until it gets a
/// connection.
fn take(rows: &mut Vec<Row>, project: Option<Uuid>) -> Row {
    match rows.iter().position(|row| row.project == project) {
        Some(at) => rows.swap_remove(at),
        None => Row {
            project,
            ..Row::default()
        },
    }
}

async fn read(server: &PgServer, project: Option<Uuid>) -> Result<Row> {
    Ok(take(&mut rows(&server.0.pool).await?, project))
}

/// The project a request is about, with its id, if it is about one.
async fn about(
    server: &PgServer,
    project: Option<&str>,
) -> Result<(Option<Uuid>, Option<Project>)> {
    let Some(id) = project else {
        return Ok((None, None));
    };
    let project = projects::get_by_id(&server.0.pool, id).await?;
    Ok((Some(projects::project_id(id)?), Some(project)))
}

/// Have `config` go by the repositories of its project, each with the branch it
/// has there, whatever it says of any.
fn confine(config: &mut Config, workspaces: &[Workspace]) {
    let repos = settings::repositories(workspaces).into_iter();
    config.confine(repos.map(|(repo, _)| repo).collect());
    config.branch.clear();
}

pub(crate) async fn status(server: &PgServer, project: Option<&str>) -> Result<Status> {
    let (id, own) = about(server, project).await?;
    shown(server, read(server, id).await?, own.as_ref())
}

/// Every one that is set up, that of all other runs first.
pub(crate) async fn all(server: &PgServer) -> Result<Vec<settings::Connection>> {
    let mut all = Vec::new();
    for row in rows(&server.0.pool).await? {
        let id = row.project.map(|id| id.to_string());
        let (_, own) = about(server, id.as_deref()).await?;
        let status = shown(server, row, own.as_ref())?;
        if status.config.is_some() {
            all.push(settings::Connection {
                project: id,
                status,
            });
        }
    }
    Ok(all)
}

fn shown(server: &PgServer, row: Row, own: Option<&Project>) -> Result<Status> {
    let connection = &server.0.slack;
    if let Some(settings) = connection.managed(row.project) {
        return Ok(Status {
            version: MANAGED,
            managed: true,
            connected: row.live == Some(MANAGED),
            config: Some(settings.config.clone()),
            has_user_token: settings.web.user.is_some(),
            workspace: row.workspace.unwrap_or_else(|| settings.team.clone()),
            app_id: row.app_id.unwrap_or_default(),
            bot_id: row.bot_id.unwrap_or_default(),
            lists_people: true,
            ..Status::default()
        });
    }
    let version = row.revision;
    let Some(sealed) = row.sealed else {
        return Ok(Status {
            version,
            lists_people: true,
            ..Status::default()
        });
    };
    let mut saved = connection.open(row.project, version, &sealed)?;
    if let Some(own) = own {
        confine(&mut saved.config, &own.workspaces);
    }
    Ok(Status {
        version,
        managed: false,
        connected: row.live == Some(version),
        needs_tokens: false,
        config: Some(saved.config),
        has_user_token: !saved.tokens.user.is_empty(),
        personal: Some(saved.tokens.personal.is_some()),
        workspace: saved.workspace,
        owner_name: saved.owner_name,
        channels: saved.channels,
        app_id: saved.app_id,
        bot_id: saved.bot_id,
        lists_people: true,
    })
}

/// Whether the deployment's Slack is of this app too. That one can't be changed
/// in the app, so any other stands back for it.
pub(super) async fn deployed(server: &PgServer, app_id: &str) -> Result<bool> {
    if server.0.slack.managed(None).is_none() {
        return Ok(false);
    }
    let row = read(server, None).await?;
    Ok(row.app_id.as_deref() == Some(app_id))
}

/// Two listeners for one app would each hear only some of what is said, also
/// of what is said in different workspaces. `others` are the connections but
/// for the one that is to be this.
async fn unused(server: &PgServer, others: &[Row], app_id: &str) -> Result<()> {
    let connection = &server.0.slack;
    for row in others {
        let same = match (connection.managed(row.project), &row.sealed) {
            (Some(_), _) => row.app_id.as_deref() == Some(app_id),
            (None, Some(sealed)) => {
                let saved = connection.open(row.project, row.revision, sealed)?;
                saved.app_id == app_id
            }
            (None, None) => false,
        };
        if !same {
            continue;
        }
        let whose = match row.project {
            None => "all other runs".into(),
            Some(id) => {
                let other = projects::get_by_id(&server.0.pool, &id.to_string()).await?;
                format!("“{}”", other.title())
            }
        };
        return Err(Error::new(
            Code::Conflict,
            format!(
                "This Slack app is already connected for {whose}. Change what it’s used for there, or create another app."
            ),
        ));
    }
    Ok(())
}

// Check the original requester and the connection on every relay. A pod
// can outlive the sign-in it started with.
async fn personal(server: &PgServer, run: &str) -> Result<Option<(String, String)>> {
    let connection = &server.0.slack;
    let id = run_id(run)?;
    let mut tx = runs::begin(&server.0.pool).await?;
    let run = runs::read(&mut *tx, id).await?.run;
    if run.coordinator {
        return Ok(None);
    }
    let project = projects::of(&mut tx, &run).await?;
    let link: Option<(String, String, String, String)> =
        sqlx::query_as("SELECT team, bot, owner, requester FROM slack_runs WHERE run_id = $1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
    let mut rows = rows(&mut *tx).await?;
    runs::commit(tx).await?;
    // That of its project if it has one, or that of all other runs.
    let mut row = take(&mut rows, project);
    if row.sealed.is_none() {
        row = take(&mut rows, None);
    }
    let Some(sealed) = row.sealed else {
        return Ok(None);
    };
    if connection.managed(row.project).is_some() {
        return Ok(None);
    }
    let saved = connection.open(row.project, row.revision, &sealed)?;
    let elsewhere = |(team, bot, owner, requester): &(String, String, String, String)| {
        requester != owner
            || *team != saved.config.team
            || *bot != saved.bot_id
            || *owner != saved.config.owner
    };
    if link.as_ref().is_some_and(elsewhere) {
        return Ok(None);
    }
    Ok(saved
        .tokens
        .personal
        .map(|token| (slack::cloud(row.revision), token)))
}

pub(crate) async fn mcp_name(server: &PgServer, run: &str) -> Option<String> {
    // A missing sign-in must never prevent ordinary runs from starting.
    personal(server, run)
        .await
        .ok()
        .flatten()
        .map(|(name, _)| name)
}

pub(crate) async fn relay(server: &PgServer, runner: &Runner, name: &str) -> Result<Relay> {
    let state = runs::read(&server.0.pool, run_id(&runner.run)?).await?;
    state.leads(runner)?;
    if state.stop {
        return Err(Error::replaced());
    }
    let (_, token) = personal(server, &runner.run)
        .await?
        .filter(|(current, _)| current == name)
        .ok_or_else(|| {
            Error::new(
                Code::Forbidden,
                "Slack is no longer connected for this run.",
            )
        })?;
    #[cfg(not(test))]
    let url = slack::URL.to_owned();
    #[cfg(test)]
    let url = format!(
        "{}/mcp",
        server.0.slack.base.get().cloned().unwrap_or_default()
    );
    Ok(Relay {
        pinned: reachable(name, &url, cfg!(test)).await?,
        url,
        headers: vec![("authorization".into(), format!("Bearer {token}"))],
    })
}

// Don't start a second Socket Mode reader when a working connection already
// attests to this pair of tokens. Slack distributes events between readers.
async fn candidate(
    server: &PgServer,
    row: &Row,
    version: i64,
    owner: &str,
    mut tokens: Tokens,
    discover: bool,
) -> Result<(Tokens, Check, Web)> {
    const SWITCH: &str = "Disconnect Slack before changing the app, workspace or owner.";
    if version != row.revision {
        return Err(changed());
    }
    if tokens.remove_user && !tokens.user.is_empty() {
        return Err(invalid(
            "Either replace or remove the user token, not both.",
        ));
    }
    let mut socket = true;
    let mut identity = None;
    let mut personal = None;
    if let Some(sealed) = &row.sealed {
        let saved = server.0.slack.open(row.project, version, sealed)?;
        if owner != saved.config.owner {
            return Err(invalid(SWITCH));
        }
        identity = Some((saved.config.team, saved.app_id, saved.bot_id));
        let old = saved.tokens;
        personal = old.personal;
        if tokens.app.is_empty() {
            tokens.app.clone_from(&old.app);
        }
        if tokens.bot.is_empty() {
            tokens.bot.clone_from(&old.bot);
        }
        if tokens.user.is_empty() && !tokens.remove_user {
            tokens.user = old.user;
        }
        socket = row.live != Some(version) || tokens.app != old.app || tokens.bot != old.bot;
    }
    tokens.remove_user = false;
    if [&tokens.app, &tokens.bot, &tokens.user]
        .iter()
        .any(|s| s.len() > 4096 || s.chars().any(|c| c.is_control() || c.is_whitespace()))
    {
        return Err(invalid(
            "Check the Slack tokens. Paste each token without spaces.",
        ));
    }
    let web = server.0.slack.web(&tokens)?;
    let checked = probe::check(&web, owner, socket, discover).await?;
    if identity.is_some_and(|(team, app, bot)| {
        team != checked.team || app != checked.app_id || bot != checked.bot_id
    }) {
        return Err(invalid(SWITCH));
    }
    tokens.personal = probe::personal(&web, &checked, tokens.personal, personal).await?;
    Ok((tokens, checked, web))
}

pub(crate) async fn check(
    server: &PgServer,
    project: Option<&str>,
    request: Probe,
) -> Result<Check> {
    let connection = &server.0.slack;
    let (id, _) = about(server, project).await?;
    let mut others = rows(&server.0.pool).await?;
    let row = take(&mut others, id);
    if let Some(settings) = connection.managed(id) {
        if request.version != MANAGED
            || request.owner != settings.owner
            || request.tokens != Tokens::default()
        {
            return Err(managed());
        }
        let socket = row.live != Some(MANAGED);
        let checked = probe::check(&settings.web, &settings.owner, socket, true).await?;
        if checked.team != settings.team {
            return Err(invalid("Check the workspace ID on the server."));
        }
        return Ok(checked);
    }
    let Probe {
        version,
        owner,
        tokens,
    } = request;
    let (_, checked, _) = candidate(server, &row, version, &owner, tokens, true).await?;
    unused(server, &others, &checked.app_id).await?;
    Ok(checked)
}

pub(crate) async fn save(
    server: &PgServer,
    project: Option<&str>,
    update: Update,
) -> Result<Status> {
    let (id, own) = about(server, project).await?;
    server.0.slack.editable(id)?;
    let Update {
        version,
        mut config,
        tokens,
    } = update;
    match &own {
        Some(own) => confine(&mut config, &own.workspaces),
        None => config.conversation = false,
    }
    validate(&config, own.is_some())?;
    if config.model.is_empty() {
        config.model = runner_core::chatgpt::DEFAULT_MODEL.into();
    }
    config.effort = config.effort.filter(|e| !e.is_empty());
    let signing_out = tokens.personal.as_deref() == Some("");
    let row = read(server, id).await?;
    let (tokens, checked, web) =
        candidate(server, &row, version, &config.owner, tokens, false).await?;
    if config.team != checked.team {
        return Err(invalid("The workspace changed. Test the connection again."));
    }
    // Signing out from an older client must not restore its previous list.
    if signing_out || tokens.personal.is_some() {
        config.commanders.clear();
    }
    let channels = probe::channels(&web, &config.channels).await?;
    let saved = Saved {
        config,
        tokens,
        channels,
        workspace: checked.workspace,
        owner_name: checked.owner_name,
        app_id: checked.app_id,
        bot_id: checked.bot_id,
    };
    // The version is checked again when it is replaced, so this cannot greet
    // the owner of a connection that someone else just made.
    let new = row.sealed.is_none();
    replace(server, id, version, Some(&saved)).await?;
    if new {
        let name = own.zip(id).map(|(own, id)| (id.to_string(), own.title()));
        // The connection is saved whether or not this arrives.
        tokio::spawn(async move {
            let config = saved.config;
            let repo = config.repos.first().map_or("", String::as_str);
            let project = name.as_ref().map(|(id, title)| slack_kit::Project {
                id,
                title,
                conversation: config.conversation,
            });
            let owner = &config.owner;
            let _ = slack_kit::output::welcome(&web, owner, "server", repo, project).await;
        });
    }
    status(server, project).await
}

pub(crate) async fn disconnect(
    server: &PgServer,
    project: Option<&str>,
    version: i64,
) -> Result<Status> {
    let (id, _) = about(server, project).await?;
    server.0.slack.editable(id)?;
    replace(server, id, version, None).await?;
    status(server, project).await
}

/// A transaction that alone may change any connection, with each as it is.
async fn edit(server: &PgServer) -> Result<(Tx, Vec<Row>)> {
    let mut tx = runs::begin(&server.0.pool).await?;
    sqlx::query("SET LOCAL lock_timeout = '6s'")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    // Serialize writers before asking the listener to stop. A stale editor
    // must not interrupt an active connection, even briefly.
    hold(&mut tx, EDIT).await?;
    let rows = rows(&mut *tx).await?;
    Ok((tx, rows))
}

async fn hold(tx: &mut Tx, lease: i64) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(lease)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

/// Save the connection of `project` as `version`, once its listener let go.
async fn put(
    tx: &mut Tx,
    project: Option<Uuid>,
    version: i64,
    sealed: Option<Vec<u8>>,
) -> Result<()> {
    if let Some(id) = project.filter(|_| sealed.is_some()) {
        projects::hold(tx, id).await?;
    }
    for lease in leases(project) {
        hold(tx, lease).await?;
    }
    if project.is_some() {
        sqlx::query("INSERT INTO slack_connections (project) VALUES ($1) ON CONFLICT DO NOTHING")
            .bind(project)
            .execute(&mut **tx)
            .await
            .map_err(db)?;
    }
    sqlx::query(
        "UPDATE slack_connections SET revision=$2, sealed=$3, live_revision=NULL, live_at=NULL,
         workspace=NULL, app_id=NULL, bot_id=NULL WHERE project IS NOT DISTINCT FROM $1",
    )
    .bind(project)
    .bind(version)
    .bind(sealed)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

/// One more than any has had, so that no two sign-ins go by the same name.
fn next(rows: &[Row]) -> i64 {
    rows.iter().map(|row| row.revision).max().unwrap_or(0) + 1
}

async fn replace(
    server: &PgServer,
    project: Option<Uuid>,
    version: i64,
    saved: Option<&Saved>,
) -> Result<()> {
    let connection = &server.0.slack;
    let (mut tx, mut rows) = edit(server).await?;
    let next = next(&rows);
    let row = take(&mut rows, project);
    if row.revision != version {
        return Err(changed());
    }
    if let Some(saved) = saved {
        unused(server, &rows, &saved.app_id).await?;
    }
    // It can be disconnected even if nobody can read it any more.
    let before = row.sealed.as_ref();
    let before = before.and_then(|sealed| connection.open(project, version, sealed).ok());
    let sealed = saved.map(|saved| connection.seal(project, next, saved));
    put(&mut tx, project, next, sealed.transpose()?).await?;
    if let Some(saved) = saved {
        // The threads of the same app, from when it was for something else.
        saved.label(&mut tx, project).await?;
        if !saved.config.draft_runs {
            saved.change(&mut tx, "UPDATE slack_inbox SET sealed=NULL, draft=NULL WHERE team=$1 AND bot=$2 AND owner=$3
                AND lane='questions' AND (sealed IS NOT NULL OR draft IS NOT NULL)").await?;
        }
    } else if let Some(before) = before {
        // Reconnecting the same app must not run commands left in the queue.
        for left in [
            "UPDATE slack_inbox SET sealed=NULL, draft=NULL WHERE team=$1 AND bot=$2 AND owner=$3
                AND (sealed IS NOT NULL OR draft IS NOT NULL)",
            "UPDATE slack_proposals SET sealed=NULL WHERE team=$1 AND bot=$2 AND owner=$3 AND sealed IS NOT NULL",
        ] {
            before.change(&mut tx, left).await?;
        }
        before.part(&mut tx).await?;
    }
    told(server, tx).await
}

/// Commit, and have every copy listen as is saved now.
async fn told(server: &PgServer, mut tx: Tx) -> Result<()> {
    sqlx::query("SELECT pg_notify('grateful', 'slack')")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    runs::commit(tx).await?;
    let _ = server.0.signals.send(Signal::Slack);
    Ok(())
}

impl Saved {
    /// Change what is kept by its workspace, app and owner.
    async fn change(&self, tx: &mut Tx, change: &'static str) -> Result<()> {
        sqlx::query(change)
            .bind(&self.config.team)
            .bind(&self.bot_id)
            .bind(&self.config.owner)
            .execute(&mut **tx)
            .await
            .map_err(db)?;
        Ok(())
    }

    /// Its threads are in the Slack of `project` from now on.
    async fn label(&self, tx: &mut Tx, project: Option<Uuid>) -> Result<()> {
        sqlx::query(
            "UPDATE slack_runs SET project=$4 WHERE team=$1 AND bot=$2 AND owner=$3
             AND project IS DISTINCT FROM $4",
        )
        .bind(&self.config.team)
        .bind(&self.bot_id)
        .bind(&self.config.owner)
        .bind(project)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
        Ok(())
    }

    /// A project's conversation is only for its own Slack, and stays behind. Its
    /// threads are still known by the project.
    async fn part(&self, tx: &mut Tx) -> Result<()> {
        self.change(
            tx,
            "DELETE FROM slack_runs WHERE team=$1 AND bot=$2 AND owner=$3
             AND run_id IN (SELECT id FROM runs WHERE coordinates IS NOT NULL)",
        )
        .await
    }
}

/// Use a connection for something else, with its app, threads and sign-in.
pub(crate) async fn hand_over(server: &PgServer, change: Move) -> Result<Status> {
    let connection = &server.0.slack;
    let (from, left) = about(server, change.from.as_deref()).await?;
    let (to, _) = about(server, change.to.as_deref()).await?;
    connection.editable(from)?;
    connection.editable(to)?;
    let (mut tx, mut rows) = edit(server).await?;
    let next = next(&rows);
    let before = take(&mut rows, from);
    if before.revision != change.version {
        return Err(changed());
    }
    let sealed = before.sealed.filter(|_| from != to);
    let sealed = sealed.ok_or_else(|| invalid(settings::NOT_MOVED))?;
    if take(&mut rows, to).sealed.is_some() {
        return Err(Error::new(Code::Conflict, settings::TAKEN));
    }
    let mut saved = connection.open(from, before.revision, &sealed)?;
    // The listener lets go before anything of its runs changes.
    put(&mut tx, from, next, None).await?;
    saved.part(&mut tx).await?;
    saved.label(&mut tx, to).await?;
    // What was sent before was for what it was used for then.
    saved
        .change(
            &mut tx,
            "UPDATE slack_inbox SET sealed=NULL WHERE team=$1 AND bot=$2 AND owner=$3
             AND lane<>'questions' AND sealed IS NOT NULL",
        )
        .await?;
    let config = &mut saved.config;
    if let Some(left) = &left {
        // They were the project's own to say.
        confine(config, &left.workspaces);
        let first = settings::repositories(&left.workspaces).into_iter().next();
        config.branch = first.map_or_else(|| Config::default().branch, |(_, branch)| branch);
        config.conversation = false;
    }
    if let Some(id) = to {
        sqlx::query(
            "UPDATE runs SET project=$4 WHERE repo='' AND project IS NULL AND coordinates IS NULL
             AND id IN (SELECT run_id FROM slack_runs WHERE team=$1 AND bot=$2 AND owner=$3)",
        )
        .bind(&config.team)
        .bind(&saved.bot_id)
        .bind(&config.owner)
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        for repo in std::mem::take(&mut config.repos) {
            let workspace = Workspace {
                location: checkout_url(&repo),
                branch: config.branch.clone(),
            };
            projects::adopt(&mut tx, id, &workspace).await?;
        }
        confine(config, &projects::by_id(&mut tx, id).await?.workspaces);
    }
    let version = next + 1;
    let sealed = connection.seal(to, version, &saved)?;
    put(&mut tx, to, version, Some(sealed)).await?;
    told(server, tx).await?;
    status(server, change.to.as_deref()).await
}

/// Have a listener for each connection there is, until the server stops.
pub(crate) async fn watch(server: PgServer) {
    let mut signals = server.0.signals.subscribe();
    let mut followed = HashMap::new();
    while !server.0.closing.is_cancelled() {
        let again = match rows(&server.0.pool).await {
            Ok(rows) => {
                for Row { project, .. } in rows {
                    let follow = || tokio::spawn(follow(server.clone(), project));
                    followed.entry(project).or_insert_with(follow);
                }
                60
            }
            Err(_) => 5,
        };
        let again = sleep(Duration::from_secs(again));
        watch::changed(&server, &mut signals, again, |s| s == Signal::Slack).await;
    }
}

/// Listen for the connection of `project`, or wait to, as long as it may have
/// one.
async fn follow(server: PgServer, project: Option<Uuid>) {
    let mut signals = server.0.signals.subscribe();
    let closing = &server.0.closing;
    loop {
        let delay = tokio::select! {
            () = closing.cancelled() => return,
            result = lead(&server, project) => match result {
                Ok(Some(delay)) => delay,
                Ok(None) => return,
                Err(_) => {
                    warn!("Slack disconnected. Check the Slack app, credentials and database. Retrying.");
                    10
                }
            }
        };
        let delay = sleep(Duration::from_secs(delay));
        watch::changed(&server, &mut signals, delay, |s| s == Signal::Slack).await;
        if closing.is_cancelled() {
            return;
        }
    }
}

/// Listen until something changes. Returns how many seconds to wait before
/// trying again, or None if the project is gone.
async fn lead(server: &PgServer, project: Option<Uuid>) -> anyhow::Result<Option<u64>> {
    let connection = &server.0.slack;
    let managed = connection.managed(project);
    let own = match project {
        Some(id) => match Own::find(server, id).await? {
            Some(own) => Some(own),
            None => return Ok(None),
        },
        None => None,
    };
    // An archived project's rests.
    let rests = own.as_ref().is_some_and(|own| own.listing.archived);
    let row = read(server, project).await?;
    if rests || (managed.is_none() && row.sealed.is_none()) {
        return Ok(Some(60));
    }
    // A session of its own, as it holds this lock for as long as it listens.
    let mut guard = server.0.pool.acquire().await?.detach();
    let [change, socket] = leases(project);
    if !sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock($1)")
        .bind(socket)
        .fetch_one(&mut guard)
        .await?
    {
        return Ok(Some(5));
    }
    // The previous listener is gone. Clear its heartbeat even if we stand
    // back for the deployment without ever opening a socket ourselves.
    sqlx::query(
        "UPDATE slack_connections SET live_revision=NULL,live_at=NULL
         WHERE project IS NOT DISTINCT FROM $1",
    )
    .bind(project)
    .execute(&mut guard)
    .await?;
    let owned;
    let settings = if let Some(settings) = managed {
        settings
    } else {
        // Again, as it can have changed until the lease was free.
        let row = read(server, project).await?;
        let Some(sealed) = row.sealed else {
            return Ok(Some(60));
        };
        let mut saved = connection.open(project, row.revision, &sealed)?;
        if deployed(server, &saved.app_id).await? {
            return Ok(Some(60));
        }
        if let Some(own) = &own {
            confine(&mut saved.config, &own.listing.workspaces);
        }
        owned = Settings {
            web: connection.web(&saved.tokens)?,
            seal: connection.seal.clone(),
            config: saved.config,
            version: row.revision,
            project: own,
        };
        &owned
    };
    let lease = async {
        let mut ticks = 0;
        loop {
            sleep(Duration::from_secs(1)).await;
            let keep = timeout(
                Duration::from_secs(3),
                sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_xact_lock_shared($1)")
                    .bind(change)
                    .fetch_one(&mut guard),
            )
            .await??;
            if !keep {
                return Ok(Some(2));
            }
            ticks += 1;
            if ticks % 5 == 0 {
                timeout(
                    Duration::from_secs(3),
                    sqlx::query(
                        "UPDATE slack_connections SET live_at=now_ms()
                         WHERE project IS NOT DISTINCT FROM $1 AND live_revision=$2",
                    )
                    .bind(project)
                    .bind(settings.version)
                    .execute(&mut guard),
                )
                .await??;
            }
        }
    };
    let run = async {
        let slack = settings.connect(server).await?;
        let listened = tokio::select! {
            result = slack.listen() => result,
            result = slack.requests() => result,
            result = slack.updates() => result,
            result = slack.maintenance() => result,
            result = slack.outdated() => result,
        };
        let _ = slack.connected(false).await;
        listened
    };
    tokio::select! {
        outcome = lease => outcome,
        // It only ends by itself when its project changed.
        outcome = run => { outcome?; Ok(Some(0)) }
    }
}

impl Slack<'_> {
    pub(super) async fn connected(&self, live: bool) -> anyhow::Result<()> {
        // Desktop-managed metadata is already inside the sealed settings.
        let managed = self.version == MANAGED;
        let known = !managed || deployed(&self.server, &self.app_id).await?;
        sqlx::query("UPDATE slack_connections SET live_revision=$1,live_at=now_ms(),workspace=$2,app_id=$3,bot_id=$4
            WHERE project IS NOT DISTINCT FROM $6 AND (revision=$5 OR $5=-1)")
            .bind(live.then_some(self.version)).bind(managed.then_some(&self.workspace)).bind(managed.then_some(&self.app_id)).bind(managed.then_some(&self.bot_id))
            .bind(self.version).bind(self.project_id()).execute(&self.server.0.pool).await?;
        if !known {
            // Another of the same app is to stand back.
            sqlx::query("SELECT pg_notify('grateful', 'slack')")
                .execute(&self.server.0.pool)
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Config, validate};

    #[test]
    fn only_valid_checkout_and_access_rules_can_be_saved() {
        let start = Config {
            team: "T1".into(),
            owner: "U1".into(),
            repos: vec!["team/api".into()],
            model: runner_core::Provider::Copilot.default_model().into(),
            ..Config::default()
        };
        assert!(validate(&start, false).is_ok());
        assert!(
            validate(
                &Config {
                    repos: vec![],
                    ..start.clone()
                },
                false
            )
            .is_ok()
        );
        let own = Config {
            branch: String::new(),
            ..start.clone()
        };
        assert!(validate(&own, true).is_ok() && validate(&own, false).is_err());
        for invalid in [
            Config {
                repos: vec![String::new()],
                ..start.clone()
            },
            Config {
                repos: vec!["team/api".into(), "TEAM/API".into()],
                ..start.clone()
            },
            Config {
                channels: vec!["D1".into()],
                ..start.clone()
            },
            Config {
                channel_repos: [("C1".into(), "team/api".into())].into(),
                ..start.clone()
            },
            Config {
                channels: vec!["C1".into()],
                channel_repos: [("C1".into(), "team/web".into())].into(),
                ..start.clone()
            },
            Config {
                commanders: vec!["U1".into()],
                ..start.clone()
            },
            Config {
                branch: "../other".into(),
                ..start.clone()
            },
            Config {
                idle_minutes: 0,
                ..start.clone()
            },
            Config {
                model: "copilot/".into(),
                ..start.clone()
            },
            Config {
                effort: Some("copilot/high".into()),
                ..start.clone()
            },
            Config {
                model: "xoxb-fake".into(),
                ..start
            },
        ] {
            assert!(validate(&invalid, false).is_err());
        }
    }
}
