//! The other runs of the same folder on this Mac, for a run's agent to look
//! back in.

use std::path::PathBuf;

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
}

#[async_trait]
impl Past for Others {
    async fn look(&self, look: &Look) -> Result<String> {
        let runs = self
            .service
            .0
            .db
            .for_look_back(&self.run)
            .await?
            .into_iter();
        let folder = Some(self.folder.as_path());
        let others = runs.filter(|run| run.id != self.run && run.folder() == folder);
        let others: Vec<About> = others
            .map(|run| About {
                id: run.id,
                title: run.title,
                status: if run.asks.is_some() {
                    "needs your answer".into()
                } else {
                    run.status.as_str().into()
                },
                updated_at: run.updated_at,
            })
            .collect();
        let load = |id: String| async move { self.service.all_events(&id).await };
        past::find(look, &others, load).await
    }
}
