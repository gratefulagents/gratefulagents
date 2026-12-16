//! The user's setup in the cloud. The files here stay what counts: the app
//! gives the server a copy whenever they change, and first makes here each
//! change a run in the cloud made there, so neither side's is lost. The
//! values servers' `${NAME}`s stand for go too; sign-ins do not, as each
//! place keeps its own.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use api::{Client, PushSetup, Setup, SetupStatus, SkillFiles};
use runner_core::mcp::Config;
use service::Service;

/// The most of a skill's folder that goes: what the agent writes is far less.
const MAX_FILES: usize = 50;
const MAX_FILE: u64 = 256 << 10;

/// The setup as it is here.
pub(crate) fn here(service: &Service) -> Result<PushSetup> {
    let setup = Setup {
        instructions: service.instructions()?,
        skills: service
            .skills()
            .into_iter()
            .map(|skill| SkillFiles {
                files: files(&service.skills_dir().join(&skill.name)),
                name: skill.name,
            })
            .collect(),
        servers: Config::load(&service.mcp_file())?.servers,
    };
    let values = (*service.values()?).clone();
    Ok(PushSetup { setup, values })
}

/// The text files in `folder` and the folders in it, by path.
fn files(folder: &Path) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    let mut folders = vec![folder.to_owned()];
    while let Some(dir) = folders.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                folders.push(path);
            } else if kind.is_file()
                && found.len() < MAX_FILES
                && entry.metadata().is_ok_and(|meta| meta.len() <= MAX_FILE)
                && let (Ok(text), Ok(name)) =
                    (std::fs::read_to_string(&path), path.strip_prefix(folder))
            {
                found.insert(name.to_string_lossy().into_owned(), text);
            }
        }
    }
    found
}

/// Make here what runs in the cloud changed, then give the server the setup
/// here if it is not what it was last given: `given`, which this keeps.
pub(crate) async fn sync(
    service: &Service,
    client: &Client,
    given: &mut Option<Vec<u8>>,
) -> Result<SetupStatus> {
    let changes = client.setup_changes().await?;
    if let Some(last) = changes.last() {
        for made in &changes {
            // One that cannot be made here, as one already made, is let go.
            let _ = service.make_cloud_change(&made.change);
        }
        client.forget_setup_changes(last.id).await?;
    }
    let push = here(service)?;
    let now = serde_json::to_vec(&push)?;
    if given.as_ref() == Some(&now) && changes.is_empty() {
        return Ok(client.setup().await?);
    }
    let status = client.push_setup(&push).await?;
    *given = Some(now);
    Ok(status)
}
