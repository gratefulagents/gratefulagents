//! Settings are shared by the replicas. A change waits for the old listener
//! to relinquish its lease before installing the new credentials or policy.

use std::sync::Arc;
use std::time::Duration;

use api::slack::{Channel, Check, Config, Probe, Status, Tokens, Update};
use api::{Code, Error, Relay, Result, Runner, reachable};
use runner_core::mcp::slack;
use serde::{Deserialize, Serialize};
use tokio::time::{sleep, timeout};
use tracing::warn;

use super::{Settings, Slack, Web, identifier, probe, repository, sensitive, valid_branch};
use crate::seal::{Sealer, TokenKey};
use crate::watch::{self, Signal};
use crate::{PgServer, db, run_id, runs};

pub(super) const MANAGED: i64 = -1;
// Keep the original socket lease across a rolling upgrade. An editor takes
// CHANGE first, so even a just-elected listener knows to release SOCKET.
const SOCKET: i64 = 381922428773;
const CHANGE: i64 = SOCKET + 1;
const EDIT: i64 = SOCKET + 2;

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

    fn open(&self, version: i64, sealed: &[u8]) -> Result<Saved> {
        let mut saved: Saved = self
            .seal
            .open(&format!("slack.settings:{version}"), sealed)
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

fn conflict() -> Error {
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

fn validate(config: &Config) -> Result<()> {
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
    if !valid_branch(&config.branch) || sensitive(&config.branch) {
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

#[derive(sqlx::FromRow)]
struct Row {
    revision: i64,
    sealed: Option<Vec<u8>>,
    live: Option<i64>,
    workspace: Option<String>,
    app_id: Option<String>,
    bot_id: Option<String>,
}

async fn read(server: &PgServer) -> Result<Row> {
    sqlx::query_as(
        "SELECT revision,sealed,workspace,app_id,bot_id,
        CASE WHEN live_at > now_ms()-15000 THEN live_revision END AS live FROM slack_settings",
    )
    .fetch_one(&server.0.pool)
    .await
    .map_err(db)
}

pub(crate) async fn status(server: &PgServer) -> Result<Status> {
    let row = read(server).await?;
    let connection = &server.0.slack;
    if let Some(settings) = &connection.managed {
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
    let saved = connection.open(version, &sealed)?;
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

// Check the original requester and the connection on every relay. A pod
// can outlive the sign-in it started with.
async fn personal(server: &PgServer, run: &str) -> Result<Option<(String, String)>> {
    let connection = &server.0.slack;
    if connection.managed.is_some() {
        return Ok(None);
    }
    #[derive(sqlx::FromRow)]
    struct Access {
        revision: i64,
        sealed: Vec<u8>,
        team: Option<String>,
        bot: Option<String>,
        owner: Option<String>,
    }
    let row = sqlx::query_as::<_, Access>(
        "SELECT revision, sealed, s.team, s.bot, s.owner FROM slack_settings
         LEFT JOIN slack_runs s ON s.run_id=$1
         WHERE sealed IS NOT NULL AND (s.run_id IS NULL OR s.requester=s.owner)",
    )
    .bind(run_id(run)?)
    .fetch_optional(&server.0.pool)
    .await
    .map_err(db)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let saved = connection.open(row.revision, &row.sealed)?;
    if let Some(team) = row.team
        && (team != saved.config.team
            || row.bot.as_ref() != Some(&saved.bot_id)
            || row.owner.as_ref() != Some(&saved.config.owner))
    {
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
    version: i64,
    owner: &str,
    mut tokens: Tokens,
    discover: bool,
) -> Result<(Tokens, Check, Web)> {
    const SWITCH: &str = "Disconnect Slack before changing the app, workspace or owner.";
    let row = read(server).await?;
    if version != row.revision {
        return Err(conflict());
    }
    if tokens.remove_user && !tokens.user.is_empty() {
        return Err(invalid(
            "Either replace or remove the user token, not both.",
        ));
    }
    let mut socket = true;
    let mut identity = None;
    let mut personal = None;
    if let Some(sealed) = row.sealed {
        let saved = server.0.slack.open(version, &sealed)?;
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

pub(crate) async fn check(server: &PgServer, request: Probe) -> Result<Check> {
    let connection = &server.0.slack;
    if let Some(settings) = &connection.managed {
        if request.version != MANAGED
            || request.owner != settings.owner
            || request.tokens != Tokens::default()
        {
            return Err(managed());
        }
        let socket = read(server).await?.live != Some(MANAGED);
        let checked = probe::check(&settings.web, &settings.owner, socket, true).await?;
        if checked.team != settings.team {
            return Err(invalid("Check the workspace ID on the server."));
        }
        return Ok(checked);
    }
    let (_, checked, _) = candidate(
        server,
        request.version,
        &request.owner,
        request.tokens,
        true,
    )
    .await?;
    Ok(checked)
}

pub(crate) async fn save(server: &PgServer, update: Update) -> Result<Status> {
    let connection = &server.0.slack;
    if connection.managed.is_some() {
        return Err(managed());
    }
    let Update {
        version,
        mut config,
        tokens,
    } = update;
    validate(&config)?;
    if config.model.is_empty() {
        config.model = runner_core::chatgpt::DEFAULT_MODEL.into();
    }
    config.effort = config.effort.filter(|e| !e.is_empty());
    let signing_out = tokens.personal.as_deref() == Some("");
    let (tokens, checked, web) = candidate(server, version, &config.owner, tokens, false).await?;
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
    let plain =
        serde_json::to_string(&saved).map_err(|_| invalid("Could not save the Slack settings."))?;
    let sealed = connection
        .seal
        .seal(&format!("slack.settings:{}", version + 1), &plain);
    // The version is checked again when it is replaced, so this cannot greet
    // the owner of a connection that someone else just made.
    let new = read(server).await?.sealed.is_none();
    let status = replace(server, version, Some(sealed), saved.config.draft_runs).await?;
    if new {
        // The connection is saved whether or not this arrives.
        tokio::spawn(async move {
            let Config { owner, repos, .. } = saved.config;
            let repo = repos.first().map_or("", String::as_str);
            let _ = slack_kit::output::welcome(&web, &owner, "server", repo).await;
        });
    }
    Ok(status)
}

pub(crate) async fn disconnect(server: &PgServer, version: i64) -> Result<Status> {
    if server.0.slack.managed.is_some() {
        return Err(managed());
    }
    replace(server, version, None, false).await
}

async fn replace(
    server: &PgServer,
    version: i64,
    sealed: Option<Vec<u8>>,
    draft_runs: bool,
) -> Result<Status> {
    let mut tx = server.0.pool.begin().await.map_err(db)?;
    sqlx::query("SET LOCAL lock_timeout = '6s'")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    // Serialize writers before asking the listener to stop. A stale editor
    // must not interrupt an active connection, even briefly.
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(EDIT)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    let current: i64 = sqlx::query_scalar("SELECT revision FROM slack_settings")
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
    if current != version {
        return Err(conflict());
    }
    for key in [CHANGE, SOCKET] {
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(key)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
    }
    let changed = sqlx::query("UPDATE slack_settings SET revision=revision+1, sealed=$1,
        live_revision=NULL, live_at=NULL, workspace=NULL, app_id=NULL, bot_id=NULL WHERE revision=$2")
        .bind(&sealed).bind(version).execute(&mut *tx).await.map_err(db)?;
    if changed.rows_affected() != 1 {
        return Err(conflict());
    }
    if !draft_runs {
        sqlx::query("UPDATE slack_inbox SET sealed=NULL, draft=NULL WHERE lane='questions' AND (sealed IS NOT NULL OR draft IS NOT NULL)")
            .execute(&mut *tx)
            .await
            .map_err(db)?;
    }
    if sealed.is_none() {
        // Reconnecting the same app must not run commands left in the queue.
        sqlx::query("UPDATE slack_inbox SET sealed=NULL WHERE sealed IS NOT NULL")
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::query("UPDATE slack_proposals SET sealed=NULL WHERE sealed IS NOT NULL")
            .execute(&mut *tx)
            .await
            .map_err(db)?;
    }
    sqlx::query("SELECT pg_notify('grateful', 'slack')")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    tx.commit().await.map_err(db)?;
    let _ = server.0.signals.send(Signal::Slack);
    status(server).await
}

pub(crate) async fn watch(server: PgServer) {
    let mut signals = server.0.signals.subscribe();
    let closing = &server.0.closing;
    loop {
        let delay = tokio::select! {
            () = closing.cancelled() => return,
            result = lead(&server) => match result {
                Ok(delay) => delay,
                Err(_) => {
                    warn!("Slack disconnected. Check the Slack app, credentials and database. Retrying.");
                    10
                }
            }
        };
        watch::changed(
            &server,
            &mut signals,
            sleep(Duration::from_secs(delay)),
            |s| s == Signal::Slack,
        )
        .await;
        if closing.is_cancelled() {
            return;
        }
    }
}

async fn lead(server: &PgServer) -> anyhow::Result<u64> {
    let connection = &server.0.slack;
    let mut guard = server.0.pool.acquire().await?;
    if connection.managed.is_none()
        && !sqlx::query_scalar::<_, bool>("SELECT sealed IS NOT NULL FROM slack_settings")
            .fetch_one(&mut *guard)
            .await?
    {
        return Ok(60);
    }
    // Never return a session holding this lock to the pool.
    guard.close_on_drop();
    if !sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock($1)")
        .bind(SOCKET)
        .fetch_one(&mut *guard)
        .await?
    {
        return Ok(5);
    }
    let owned;
    let settings = if let Some(settings) = &connection.managed {
        settings
    } else {
        let row = read(server).await?;
        let Some(sealed) = row.sealed else {
            return Ok(60);
        };
        let saved = connection.open(row.revision, &sealed)?;
        owned = Settings {
            web: connection.web(&saved.tokens)?,
            seal: connection.seal.clone(),
            config: saved.config,
            version: row.revision,
        };
        &owned
    };
    sqlx::query("UPDATE slack_settings SET live_revision=NULL,live_at=NULL")
        .execute(&mut *guard)
        .await?;
    let lease = async {
        let mut ticks = 0;
        loop {
            sleep(Duration::from_secs(1)).await;
            let keep = timeout(
                Duration::from_secs(3),
                sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_xact_lock_shared($1)")
                    .bind(CHANGE)
                    .fetch_one(&mut *guard),
            )
            .await??;
            if !keep {
                return Ok(2);
            }
            ticks += 1;
            if ticks % 5 == 0 {
                timeout(
                    Duration::from_secs(3),
                    sqlx::query(
                        "UPDATE slack_settings SET live_at=now_ms() WHERE live_revision=$1",
                    )
                    .bind(settings.version)
                    .execute(&mut *guard),
                )
                .await??;
            }
        }
    };
    let run = async {
        let slack = settings.connect(server).await?;
        tokio::select! {
            result = slack.listen() => result,
            result = slack.requests() => result,
            result = slack.updates() => result,
            result = slack.maintenance() => result,
        }
    };
    tokio::select! {
        outcome = lease => outcome,
        outcome = run => { outcome?; Ok(5) }
    }
}

impl Slack<'_> {
    pub(super) async fn connected(&self, live: bool) -> anyhow::Result<()> {
        // Desktop-managed metadata is already inside the sealed settings.
        let managed = self.version == MANAGED;
        sqlx::query("UPDATE slack_settings SET live_revision=$1,live_at=now_ms(),workspace=$2,app_id=$3,bot_id=$4
            WHERE revision=$5 OR $5=-1")
            .bind(live.then_some(self.version)).bind(managed.then_some(&self.workspace)).bind(managed.then_some(&self.app_id)).bind(managed.then_some(&self.bot_id))
            .bind(self.version).execute(&self.server.0.pool).await?;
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
        assert!(validate(&start).is_ok());
        assert!(
            validate(&Config {
                repos: vec![],
                ..start.clone()
            })
            .is_ok()
        );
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
            assert!(validate(&invalid).is_err());
        }
    }
}
