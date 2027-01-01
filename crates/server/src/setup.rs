//! The user's setup, as the app gives it, and the changes runs in the cloud
//! make to it. The values its servers' `${NAME}`s stand for, and the cloud's
//! sign-ins to servers, are kept sealed, and come out only to sign in a
//! pod's call, which passes through here. A sign-in is refreshed under a lock
//! all copies share, as its refresh token is used once.

use std::collections::BTreeMap;

use api::{
    Code, Error, PushSetup, PushSignIn, Relay, Result, Run, Runner, RunnerSetup, Setup,
    SetupChange, SetupStatus, approved, no_server, reachable,
};
use runner_core::mcp::Allowed;
use runner_core::setup::Change;
use sqlx::{PgExecutor, PgPool};
use tracing::error;

use crate::runs::{self, Tx};
use crate::seal::{Sealer, TokenKey};
use crate::{db, projects, run_id};

const VALUES: &str = "setup.values";
const BODY: &str = "setup.body";
const CHANGE: &str = "setup.change";

/// What a sealed sign-in is signed with, so one cannot stand for another.
fn sign_in(url: &str) -> String {
    format!("sign-in {url}")
}

pub(crate) struct Kept {
    sealer: Sealer,
    /// Whether runs may reach servers on private networks or this machine.
    private: bool,
}

impl Kept {
    pub(crate) fn new(key: &TokenKey, private: bool) -> anyhow::Result<Self> {
        Ok(Self {
            sealer: Sealer::new(key)?,
            private,
        })
    }

    /// The setup, if the app gave one, and its values.
    async fn read(
        &self,
        executor: impl PgExecutor<'_>,
        lock: bool,
    ) -> Result<Option<(Setup, BTreeMap<String, String>)>> {
        let query = match lock {
            true => "SELECT sealed_body, sealed_values FROM setup FOR UPDATE",
            false => "SELECT sealed_body, sealed_values FROM setup",
        };
        let row: Option<(Vec<u8>, Vec<u8>)> = sqlx::query_as(query)
            .fetch_optional(executor)
            .await
            .map_err(db)?;
        let Some((body, sealed)) = row else {
            return Ok(None);
        };
        let Some(body) = self.sealer.open(BODY, &body) else {
            error!(
                "the setup cannot be opened: GRATEFUL_TOKEN_KEY is not the key it was sealed with"
            );
            return Ok(None);
        };
        let setup = serde_json::from_str(&body).map_err(|error| broken(&error))?;
        let values = match self.sealer.open(VALUES, &sealed) {
            Some(values) => serde_json::from_str(&values).map_err(|error| broken(&error))?,
            None => {
                error!(
                    "the setup's values cannot be opened: GRATEFUL_TOKEN_KEY is not the key they were sealed with"
                );
                BTreeMap::new()
            }
        };
        Ok(Some((setup, values)))
    }

    async fn write(
        &self,
        tx: &mut Tx,
        setup: &Setup,
        values: &BTreeMap<String, String>,
    ) -> Result<()> {
        let body = serde_json::to_string(setup).expect("plain data");
        let values = serde_json::to_string(values).expect("plain data");
        sqlx::query(
            "INSERT INTO setup (only_one, sealed_body, sealed_values) VALUES (TRUE, $1, $2) \
             ON CONFLICT (only_one) DO UPDATE SET sealed_body = EXCLUDED.sealed_body, \
             sealed_values = EXCLUDED.sealed_values",
        )
        .bind(self.sealer.seal(BODY, &body))
        .bind(self.sealer.seal(VALUES, &values))
        .execute(&mut **tx)
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn status_of(
        &self,
        executor: impl PgExecutor<'_>,
        kept: Option<(Setup, BTreeMap<String, String>)>,
    ) -> Result<SetupStatus> {
        let signed_in: Vec<String> = sqlx::query_scalar("SELECT url FROM sign_ins ORDER BY url")
            .fetch_all(executor)
            .await
            .map_err(db)?;
        let (setup, values) = kept.unwrap_or_default();
        Ok(SetupStatus {
            setup,
            values: values.into_keys().collect(),
            signed_in,
        })
    }

    /// What the runner of `run` gets of `kept`, if that may use the `allowed`
    /// servers.
    async fn runner_of(
        &self,
        executor: impl PgExecutor<'_>,
        kept: Option<(Setup, BTreeMap<String, String>)>,
        run: &Run,
        allowed: &Allowed,
    ) -> Result<RunnerSetup> {
        let status = self.status_of(executor, None).await?;
        let (setup, values) = kept.unwrap_or_default();
        Ok(RunnerSetup::of(&setup, &values, &status.signed_in).for_run(run, allowed))
    }

    pub(crate) async fn status(&self, pool: &PgPool) -> Result<SetupStatus> {
        let kept = self.read(pool, false).await?;
        self.status_of(pool, kept).await
    }

    /// What the runner of `run` starts from, if the app gave a setup.
    pub(crate) async fn loaded(
        &self,
        pool: &PgPool,
        run: &Run,
        allowed: &Allowed,
    ) -> Result<Option<RunnerSetup>> {
        match self.read(pool, false).await? {
            kept @ Some(_) => self.runner_of(pool, kept, run, allowed).await.map(Some),
            None => Ok(None),
        }
    }

    /// Review with only the user's instructions. An unreadable setup is not
    /// the same as no instructions: the reviewer might miss a restriction.
    pub(crate) async fn instructions(
        &self,
        tx: &mut Tx,
    ) -> Result<(Option<String>, Option<String>)> {
        let body: Option<Vec<u8>> = sqlx::query_scalar("SELECT sealed_body FROM setup FOR SHARE")
            .fetch_optional(&mut **tx)
            .await
            .map_err(db)?;
        let Some(body) = body else {
            return Ok((None, None));
        };
        let body = self.sealer.open(BODY, &body).ok_or_else(api::not_allowed)?;
        let setup: Setup = serde_json::from_str(&body).map_err(|error| broken(&error))?;
        Ok((setup.instructions, setup.reviewer))
    }

    pub(crate) async fn push(&self, pool: &PgPool, push: PushSetup) -> Result<SetupStatus> {
        let PushSetup { mut setup, values } = push;
        let mut tx = runs::begin(pool).await?;
        self.read(&mut *tx, true).await?;
        // The app may not have made them yet.
        for made in self.pending(&mut tx).await? {
            let _ = setup.apply(&made.change);
        }
        self.write(&mut tx, &setup, &values).await?;
        let status = self.status_of(&mut *tx, Some((setup, values))).await?;
        runs::commit(tx).await?;
        Ok(status)
    }

    pub(crate) async fn changes(&self, pool: &PgPool) -> Result<Vec<SetupChange>> {
        let mut connection = pool.acquire().await.map_err(db)?;
        self.pending(&mut connection).await
    }

    pub(crate) async fn forget_changes(&self, pool: &PgPool, through: i64) -> Result<()> {
        sqlx::query("DELETE FROM setup_changes WHERE id <= $1")
            .bind(through)
            .execute(pool)
            .await
            .map_err(db)?;
        Ok(())
    }

    pub(crate) async fn push_sign_in(
        &self,
        pool: &PgPool,
        push: PushSignIn,
    ) -> Result<SetupStatus> {
        let PushSignIn { url, sign_in: kept } = push;
        sqlx::query(
            "INSERT INTO sign_ins (url, sealed) VALUES ($1, $2) \
             ON CONFLICT (url) DO UPDATE SET sealed = EXCLUDED.sealed",
        )
        .bind(&url)
        .bind(self.sealer.seal(&sign_in(&url), &kept))
        .execute(pool)
        .await
        .map_err(db)?;
        self.status(pool).await
    }

    pub(crate) async fn forget_sign_in(&self, pool: &PgPool, url: &str) -> Result<SetupStatus> {
        sqlx::query("DELETE FROM sign_ins WHERE url = $1")
            .bind(url)
            .execute(pool)
            .await
            .map_err(db)?;
        self.status(pool).await
    }

    /// Make `change` for `runner`, once for each call that asked for it and
    /// that the user allowed.
    pub(crate) async fn change(
        &self,
        pool: &PgPool,
        runner: &Runner,
        change: Change,
    ) -> Result<RunnerSetup> {
        let id = run_id(&runner.run)?;
        let mut tx = runs::begin(pool).await?;
        let state = runs::lock(&mut tx, id).await?;
        state.leads(runner)?;
        let events = runs::events_after(&mut tx, id, 0).await?;
        let events: Vec<_> = events.into_iter().map(|(_, event)| event).collect();
        let project = projects::of(&mut tx, &state.run).await?;
        let saved = project.map(|id| id.to_string());
        let (calls, automation) = approved(&state.run, saved.as_deref(), &events, &change)?;
        let mut unmade = None;
        for call in calls {
            let made = sqlx::query(
                "INSERT INTO setup_calls (run_id, call_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            )
            .bind(id)
            .bind(&call)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
            if made.rows_affected() == 1 {
                unmade = Some(call);
                break;
            }
        }
        let allowed = match (&unmade, project, change.wants()) {
            (Some(_), Some(id), Some(name)) => projects::allow(&mut tx, id, name).await?,
            _ => projects::allowed(&mut tx, &state.run).await?,
        };
        // An automation leaves it as it is, and has locks of its own to take.
        let kept = self.read(&mut *tx, automation.is_none()).await?;
        // Made already, for each call that asked for it.
        if unmade.is_none() {
            return self.runner_of(&mut *tx, kept, &state.run, &allowed).await;
        }
        if let Some(automation) = automation {
            let runner = self.runner_of(&mut *tx, kept, &state.run, &allowed);
            let runner = runner.await?;
            crate::automations::change_in(tx, automation).await?;
            return Ok(runner);
        }
        let (mut setup, values) = kept.unwrap_or_default();
        setup
            .apply(&change)
            .map_err(|error| Error::new(Code::BadRequest, format!("{error:#}")))?;
        self.write(&mut tx, &setup, &values).await?;
        let change = serde_json::to_string(&change).expect("plain data");
        sqlx::query("INSERT INTO setup_changes (sealed) VALUES ($1)")
            .bind(self.sealer.seal(CHANGE, &change))
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        let kept = Some((setup, values));
        let runner = self.runner_of(&mut *tx, kept, &state.run, &allowed).await?;
        runs::commit(tx).await?;
        Ok(runner)
    }

    /// Where `runner`'s call to the web server `name` goes, signed in.
    pub(crate) async fn relay(&self, pool: &PgPool, runner: &Runner, name: &str) -> Result<Relay> {
        let mut tx = runs::begin(pool).await?;
        let state = runs::read(&mut *tx, run_id(&runner.run)?).await?;
        state.leads(runner)?;
        let allowed = projects::allowed(&mut tx, &state.run).await?;
        runs::commit(tx).await?;
        let (setup, values) = self.read(pool, false).await?.unwrap_or_default();
        // The project conversation is told of none of them.
        let server = setup.servers.get(name).filter(|_| !state.run.coordinator);
        let server = server
            .filter(|server| allowed.has(name) && !server.disabled && server.url.is_some())
            .ok_or_else(|| Error::new(Code::BadRequest, no_server(name)))?;
        let (url, mut headers) = runner_core::mcp::address(server, &values)
            .map_err(|error| Error::new(Code::BadRequest, format!("{error:#}")))?;
        let pinned = reachable(name, &url, self.private).await?;
        if headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        {
            return Ok(Relay {
                url,
                headers,
                pinned,
            });
        }
        // One refresh at a time, on every copy: its refresh token is used once.
        let mut tx = runs::begin(pool).await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 30))")
            .bind(sign_in(&url))
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        let sealed: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT sealed FROM sign_ins WHERE url = $1")
                .bind(&url)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
        let Some(kept) = sealed.and_then(|sealed| self.sealer.open(&sign_in(&url), &sealed)) else {
            return Ok(Relay {
                url,
                headers,
                pinned,
            });
        };
        match runner_core::mcp::refreshed(&url, &kept, self.private).await {
            Ok((token, again)) => {
                if let Some(again) = again {
                    sqlx::query("UPDATE sign_ins SET sealed = $2 WHERE url = $1")
                        .bind(&url)
                        .bind(self.sealer.seal(&sign_in(&url), &again))
                        .execute(&mut *tx)
                        .await
                        .map_err(db)?;
                    runs::commit(tx).await?;
                }
                headers.push(("authorization".into(), format!("Bearer {token}")));
            }
            // The server then asks for one, which the user sees.
            Err(error) if runner_core::mcp::needs_sign_in(&error) => {}
            Err(error) => {
                let message = format!("Could not refresh the sign-in to {name}: {error:#}");
                return Err(Error::new(Code::Unavailable, message));
            }
        }
        Ok(Relay {
            url,
            headers,
            pinned,
        })
    }
}

impl Kept {
    /// The changes the app has not made yet, oldest first.
    async fn pending(&self, connection: &mut sqlx::PgConnection) -> Result<Vec<SetupChange>> {
        let rows: Vec<(i64, Vec<u8>)> =
            sqlx::query_as("SELECT id, sealed FROM setup_changes ORDER BY id")
                .fetch_all(connection)
                .await
                .map_err(db)?;
        rows.into_iter()
            .filter_map(|(id, sealed)| {
                let Some(body) = self.sealer.open(CHANGE, &sealed) else {
                    error!(
                        "a change to the setup cannot be opened: GRATEFUL_TOKEN_KEY is not its key"
                    );
                    return None;
                };
                let change = serde_json::from_str(&body).map_err(|error| broken(&error));
                Some(change.map(|change| SetupChange { id, change }))
            })
            .collect()
    }
}

fn broken(error: &serde_json::Error) -> Error {
    error!("the setup in the database cannot be read: {error}");
    Error::new(Code::Internal, "The server failed; its log says why.")
}
