//! The other runs on this Mac for a run's agent to look back in: those of its
//! own folder or, for the project conversation, of every folder in the project.

use std::path::{Path, PathBuf};

use anyhow::Result;
use async_trait::async_trait;
use runner_core::past::{self, About, Look, Past};

use crate::Service;

pub(crate) struct Others {
    pub(crate) service: Service,
    /// The run whose agent looks, which has its own conversation at hand.
    pub(crate) run: String,
    /// The user's own folder, also where the run works in a copy of it.
    pub(crate) folder: PathBuf,
    pub(crate) coordinator: bool,
}

#[async_trait]
impl Past for Others {
    async fn look(&self, look: &Look) -> Result<String> {
        // The project's folders as of now, not from when the turn began.
        let (members, runs) = self.service.look_back(&self.run, &self.folder).await?;
        let several = members.len() > 1;
        let others: Vec<About> = runs
            .into_iter()
            .filter_map(|run| {
                let folder = run.folder()?;
                let member = members.iter().find(|w| Path::new(&w.location) == folder);
                let sees = if self.coordinator {
                    folder == self.folder || member.is_some()
                } else {
                    // The conversation can quote reports from other folders,
                    // also from ones that are no longer in the project.
                    folder == self.folder && !run.coordinator
                };
                if !sees || run.id == self.run {
                    return None;
                }
                let place = member.filter(|w| self.coordinator && several && w.check().is_ok());
                Some(About {
                    title: match place {
                        Some(workspace) => format!("{} in {}", run.title, workspace.label()),
                        None => run.title,
                    },
                    id: run.id,
                    status: if run.asks.is_some() {
                        "needs your answer".into()
                    } else {
                        run.status.as_str().into()
                    },
                    updated_at: run.updated_at,
                })
            })
            .collect();
        let load = |id: String| async move { self.service.all_events(&id).await };
        past::find(look, &others, load).await
    }
}
