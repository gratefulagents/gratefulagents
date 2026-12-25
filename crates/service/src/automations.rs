//! The background process owns the clock and all starts, including Run now.
//! Prepare a worktree before taking the write lock, then claim the occurrence
//! in the same transaction as its run. An edit can still win while Git works.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use api::automation::{self, Action, Automation, Change, Occurrence, Spec, Target};
use futures_util::{StreamExt, stream};
use runner_core::setup::{Schedule, Where};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::db::{Db, NewRun, now};
use crate::git::{self, Repo};
use crate::worktree::{Source, head_at_root};
use crate::{Run, Service, Worktree, lock};

fn read(row: SqliteRow) -> Result<Automation> {
    Ok(Automation {
        id: row.try_get("id")?,
        version: row.try_get("version")?,
        spec: serde_json::from_str(row.try_get("spec")?)?,
        next_at: row.try_get("next_at")?,
        last_error: row.try_get("last_error")?,
        recent: Vec::new(),
    })
}

async fn current(db: &mut SqliteConnection, id: &str) -> Result<Option<Automation>> {
    sqlx::query("SELECT * FROM automations WHERE id = ?")
        .bind(id)
        .fetch_optional(db)
        .await?
        .map(read)
        .transpose()
}

/// Do not silently follow a symlink that now points at another project.
fn folder_at(path: &str) -> Result<()> {
    let folder = Path::new(path);
    ensure!(
        folder.is_absolute()
            && folder.is_dir()
            && folder.canonicalize()?.as_os_str() == folder.as_os_str(),
        "The folder is missing or changed. Choose it again."
    );
    Ok(())
}

async fn check_target(spec: &mut Spec) -> Result<()> {
    let folder = match &mut spec.target {
        Target::Empty => return Ok(()),
        Target::Repository { .. } => bail!("Choose a folder on this Mac."),
        Target::Folder { folder } | Target::Worktree { folder, .. } => folder,
    };
    let path = Path::new(folder);
    ensure!(
        path.is_absolute() && path.is_dir(),
        "Choose a folder on this Mac."
    );
    *folder = path
        .canonicalize()?
        .to_str()
        .context("The folder’s name is not valid text.")?
        .into();
    if let Target::Worktree { folder, branch } = &mut spec.target {
        let folder = Path::new(folder);
        let repo = Repo::of(folder)
            .await
            .context("Choose a Git repository or run directly in the folder.")?;
        head_at_root(folder, &repo).await?;
        *branch = branch.trim().to_owned();
        if branch != "HEAD" {
            git::check_name(branch).await?;
            ensure!(
                repo.commit(&format!("refs/heads/{branch}")).await.is_some(),
                "There is no such local branch."
            );
        }
    }
    Ok(())
}

impl Run {
    pub(crate) async fn automation(&self, schedule: &Schedule) -> Result<Spec> {
        // Never schedule work in the temporary folder that goes with this run.
        let target = match (schedule.target, self.folder()) {
            (Where::Empty, _) | (Where::Current, None) => Target::Empty,
            (_, None) => {
                bail!("This run has no project. Start a run in the folder you want to use.")
            }
            (kind, Some(folder)) => {
                let folder = folder
                    .to_str()
                    .context("The folder’s name is not valid text.")?
                    .to_owned();
                if kind == Where::Worktree || (kind == Where::Current && self.worktree.is_some()) {
                    Target::Worktree {
                        folder,
                        branch: "HEAD".into(),
                    }
                } else {
                    Target::Folder { folder }
                }
            }
        };
        let mut spec = Spec::proposed(schedule, target, &self.model, self.effort.clone())?;
        check_target(&mut spec).await?;
        Ok(spec)
    }
}

impl Service {
    pub async fn automations(&self) -> Result<Vec<Automation>> {
        let mut tx = self.0.db.pool().begin().await?;
        let rows = sqlx::query("SELECT * FROM automations ORDER BY id")
            .fetch_all(&mut *tx)
            .await?;
        let mut all = Vec::with_capacity(rows.len());
        for row in rows {
            let mut saved = read(row)?;
            let recent = sqlx::query_as::<_, (String, i64, bool)>(
                "SELECT id, created_at, automation_manual FROM runs WHERE automation_id = ?
                 ORDER BY created_at DESC, id DESC LIMIT 5",
            )
            .bind(&saved.id)
            .fetch_all(&mut *tx)
            .await?;
            saved.recent = recent
                .into_iter()
                .map(|(run, at, manual)| Occurrence { run, at, manual })
                .collect();
            all.push(saved);
        }
        tx.commit().await?;
        Ok(all)
    }

    pub async fn change_automation(&self, change: Change) -> Result<()> {
        if let Some(background) = &self.0.background {
            return background.automation(change).await;
        }
        self.apply_automation(change).await
    }

    pub(crate) async fn apply_automation(&self, change: Change) -> Result<()> {
        let mut change = change.checked()?;
        if let Action::Save { spec } = &mut change.action {
            check_target(spec).await?;
        }
        self.write_automation(change).await
    }

    /// Keep the checked path. Resolving it again after checking the user's
    /// approval could follow a changed symlink to another project.
    pub(crate) async fn write_automation(&self, change: Change) -> Result<()> {
        let mut tx = self.0.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let before = current(&mut tx, &change.id).await?;
        if let Action::Run { run } = &change.action {
            let saved = change.current(before.as_ref())?;
            tx.commit().await?;
            let sent = || {
                sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM runs WHERE id=? AND automation_id=? AND automation_manual)",
                )
                .bind(run)
                .bind(&saved.id)
                .fetch_one(self.0.db.pool())
            };
            if sent().await? {
                return Ok(());
            }
            let result = self
                .start_automation(saved.clone(), Some(run.clone()), now())
                .await;
            // A retry can race the first request while Git prepares its copy.
            if result.is_err() && sent().await? {
                return Ok(());
            }
            return result;
        }
        if let Some(saved) = change.apply(before.as_ref(), now())? {
            sqlx::query(
                "INSERT INTO automations (id,version,spec,next_at,last_error) VALUES (?,?,?,?,?)
                 ON CONFLICT(id) DO UPDATE SET version=excluded.version, spec=excluded.spec,
                    next_at=excluded.next_at, last_error=excluded.last_error",
            )
            .bind(&saved.id)
            .bind(saved.version)
            .bind(serde_json::to_string(&saved.spec)?)
            .bind(saved.next_at)
            .bind(saved.last_error)
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query("DELETE FROM automations WHERE id = ?")
                .bind(change.id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        self.0.schedule_changed.notify_one();
        Ok(())
    }

    pub(crate) async fn next_automation(&self) -> Result<Option<i64>> {
        Ok(
            sqlx::query_scalar("SELECT MIN(next_at) FROM automations WHERE next_at IS NOT NULL")
                .fetch_one(self.0.db.pool())
                .await?,
        )
    }

    pub(crate) async fn schedule(self) {
        // Let the app hand over the server for sign-ins on startup. Recheck
        // wall time after sleep, even if the monotonic timer hasn't advanced.
        let mut wait = Duration::from_secs(2);
        loop {
            tokio::select! {
                () = self.0.closing.cancelled() => return,
                () = self.0.schedule_changed.notified() => (),
                () = tokio::time::sleep(wait) => (),
            }
            wait = match self.next_automation().await {
                Ok(None) => Duration::from_secs(3600),
                Ok(Some(due)) if due <= now() => {
                    if let Err(error) = self.run_due(now()).await {
                        eprintln!("Could not check automations: {error}");
                    }
                    Duration::from_secs(1)
                }
                Ok(Some(due)) => Duration::from_millis((due - now()).clamp(1, 15_000) as u64),
                Err(_) => Duration::from_secs(5),
            };
        }
    }

    async fn run_due(&self, at: i64) -> Result<()> {
        let rows = sqlx::query("SELECT * FROM automations WHERE next_at <= ? ORDER BY next_at, id")
            .bind(at)
            .fetch_all(self.0.db.pool())
            .await?;
        stream::iter(rows)
            .for_each_concurrent(4, |row| async move {
                let Ok(saved) = read(row) else { return };
                if self.0.closing.is_cancelled() {
                    return;
                }
                if let Err(error) = self.start_automation(saved.clone(), None, at).await {
                    // Leave an uncommitted start due for the next sweep.
                    if error.is::<sqlx::Error>() || self.0.closing.is_cancelled() {
                        return;
                    }
                    // No backlog after a missed or busy slot. An edit or a
                    // competing start makes this update a no-op.
                    let message = if error.downcast_ref::<api::Error>() == Some(&automation::busy())
                    {
                        None
                    } else {
                        Some(error.to_string())
                    };
                    let next = saved.spec.next_after(at.max(now())).ok();
                    let _ = sqlx::query(
                        "UPDATE automations SET next_at=?, last_error=?
                    WHERE id=? AND version=? AND next_at=?",
                    )
                    .bind(next)
                    .bind(message)
                    .bind(saved.id)
                    .bind(saved.version)
                    .bind(saved.next_at)
                    .execute(self.0.db.pool())
                    .await;
                }
            })
            .await;
        Ok(())
    }

    async fn start_automation(
        &self,
        saved: Automation,
        manual: Option<String>,
        at: i64,
    ) -> Result<()> {
        // Don't build another copy every minute while a run awaits an answer.
        // Check again under the write lock in case a manual start races us.
        if self
            .automation_busy(&mut *self.0.db.pool().acquire().await?, &saved.id)
            .await?
        {
            return Err(automation::busy().into());
        }
        let target = saved.spec.target.clone();
        let create = move |service: Service, workspace: String, copy: Option<Worktree>| async move {
            let mut tx = service.0.db.pool().begin_with("BEGIN IMMEDIATE").await?;
            let next = if manual.is_some() {
                saved.next_at
            } else {
                Some(saved.spec.next_after(at.max(now()))?)
            };
            let claimed = sqlx::query(
                "UPDATE automations SET next_at=?, last_error=NULL
                WHERE id=? AND version=? AND next_at IS ?",
            )
            .bind(next)
            .bind(&saved.id)
            .bind(saved.version)
            .bind(saved.next_at)
            .execute(&mut *tx)
            .await?;
            ensure!(
                claimed.rows_affected() == 1,
                "This automation changed. Open it again."
            );
            if service.automation_busy(&mut tx, &saved.id).await? {
                return Err(automation::busy().into());
            }
            ensure!(
                !service.0.closing.is_cancelled(),
                "The background process is stopping."
            );
            let spec = saved.spec;
            let new = NewRun {
                id: manual.clone().unwrap_or_else(|| Uuid::now_v7().to_string()),
                workspace: &workspace,
                worktree: copy.as_ref(),
                plain: spec.target == Target::Empty,
                model: &spec.model,
                effort: spec.effort.as_deref(),
                prompt: &spec.prompt.into(),
                background: String::new(),
            };
            let mut run = Db::create_in(&mut tx, new).await?;
            run.title = spec.name;
            sqlx::query("UPDATE runs SET title=?, automation_id=?, automation_manual=? WHERE id=?")
                .bind(&run.title)
                .bind(saved.id)
                .bind(manual.is_some())
                .bind(&run.id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(run)
        };
        match target {
            Target::Empty => {
                self.run_without_folder(|workspace| create(self.clone(), workspace, None))
                    .await?;
            }
            Target::Folder { folder } => {
                folder_at(&folder)?;
                let run = create(self.clone(), folder, None).await?;
                self.launch(&run, CancellationToken::new());
            }
            Target::Worktree { folder, branch } => {
                self.run_in_copy(
                    Path::new(&folder),
                    Source::Committed(branch),
                    |_| {},
                    |service, workspace, copy| create(service, workspace, Some(copy)),
                )
                .await?;
            }
            Target::Repository { .. } => bail!("This repository belongs in the cloud."),
        }
        Ok(())
    }

    async fn automation_busy(&self, db: &mut SqliteConnection, id: &str) -> Result<bool> {
        let busy = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM runs
            WHERE automation_id = ? AND status IN ('running', 'asking'))",
        )
        .bind(id)
        .fetch_one(&mut *db)
        .await?;
        if busy {
            return Ok(true);
        }
        let working: Vec<_> = lock(&self.0.commands)
            .iter()
            .filter(|(_, commands)| !commands.watch().borrow().is_empty())
            .map(|(run, _)| run.clone())
            .collect();
        for run in working {
            if sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM runs WHERE id=? AND automation_id=?)",
            )
            .bind(run)
            .bind(id)
            .fetch_one(&mut *db)
            .await?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use rig_core::http_client::DynHttpClient;
    use rig_core::test_utils::SequencedHttpClient;

    use super::*;

    #[tokio::test]
    async fn busy_slots_are_skipped_and_start_errors_are_visible() -> Result<()> {
        let home = tempfile::tempdir()?;
        let folder = tempfile::tempdir()?;
        let http = DynHttpClient::new(SequencedHttpClient::default());
        let app = Service::open(home.path(), http).await?;
        let path = folder.path().to_str().unwrap();
        let spec = Spec {
            name: "Test".into(),
            prompt: "Check the build.".into(),
            model: "gpt-test".into(),
            effort: None,
            target: Target::Folder {
                folder: path.into(),
            },
            cron: "* * * * *".into(),
            timezone: "UTC".into(),
        };
        app.change_automation(Change::create(spec)).await?;
        let first = app.automations().await?.remove(0);
        let db = &app.0.db;
        let previous = db
            .create_run(path, "gpt-test", None, &"Test".into(), None)
            .await?;
        sqlx::query("UPDATE runs SET automation_id=?, status='asking' WHERE id=?")
            .bind(&first.id)
            .bind(&previous.id)
            .execute(db.pool())
            .await?;
        let error = app.change_automation(first.run_now()).await.unwrap_err();
        assert_eq!(
            error.downcast_ref::<api::Error>(),
            Some(&automation::busy())
        );
        let due = first.next_at.unwrap();
        app.run_due(due).await?;
        let skipped = app.automations().await?.remove(0);
        assert_eq!(skipped.next_at, Some(due + 60_000));
        assert!(skipped.last_error.is_none());
        assert_eq!(skipped.recent.len(), 1);

        // A failed transaction must leave the occurrence due, not lose it.
        sqlx::query("UPDATE runs SET status='done'")
            .execute(db.pool())
            .await?;
        sqlx::query(
            "CREATE TRIGGER fail BEFORE INSERT ON runs BEGIN SELECT RAISE(ABORT, 'fail'); END",
        )
        .execute(db.pool())
        .await?;
        app.run_due(due + 60_000).await?;
        assert_eq!(app.automations().await?[0], skipped);
        sqlx::query("DROP TRIGGER fail").execute(db.pool()).await?;

        folder.close()?;
        app.run_due(due + 60_000).await?;
        let failed = app.automations().await?.remove(0);
        assert_eq!(failed.next_at, Some(due + 120_000));
        assert!(failed.last_error.unwrap().contains("missing"));
        assert_eq!(failed.recent, skipped.recent);
        Ok(())
    }
}
