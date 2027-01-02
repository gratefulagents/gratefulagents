//! The other runs on this Mac for a run's agent to look back in: those of its
//! own folder or, for the project conversation, all of the project's.

use anyhow::Result;
use async_trait::async_trait;
use runner_core::past::{self, About, Look, Past};
use runner_core::project::{Project, Workspace};

use crate::project::has;
use crate::{Run, Service};

pub(crate) struct Others {
    pub(crate) service: Service,
    /// The run whose agent looks, which has its own conversation at hand.
    pub(crate) run: Run,
}

/// Where `run` works, if that isn't the only place there is in the project.
fn place(project: &Project, run: &Run) -> Option<String> {
    if run.plain {
        return Some("an empty folder".into());
    }
    let mut own = project.workspaces.iter().filter(|w| w.check().is_ok());
    let own = own.find(|w| has(w, run)).map(Workspace::label);
    own.filter(|_| project.workspaces.len() > 1)
}

#[async_trait]
impl Past for Others {
    async fn look(&self, look: &Look) -> Result<String> {
        // The project as of now, not from when the turn began.
        let (project, runs) = self.service.look_back(&self.run).await?;
        let others: Vec<About> = runs
            .into_iter()
            .map(|run| About {
                status: match run.asks {
                    Some(_) => "needs the user’s answer".into(),
                    None => run.status.as_str().into(),
                },
                title: match place(&project, &run).filter(|_| self.run.coordinator) {
                    Some(place) => format!("{} in {place}", run.title),
                    None => run.title,
                },
                id: run.id,
                updated_at: run.updated_at,
            })
            .collect();
        let load = |id: String| async move { self.service.all_events(&id).await };
        past::find(look, &others, load).await
    }
}
