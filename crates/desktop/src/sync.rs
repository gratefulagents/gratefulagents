//! The user's setup in the cloud. The files here stay what counts: the app
//! gives the server a copy whenever they change, and first makes here each
//! change a run in the cloud made there, so neither side's is lost.
//!
//! A server that is a command goes only as its program's name, as it runs
//! here alone and a key can be written into its arguments or variables. The
//! values that web servers' addresses and headers name go too, for the
//! server to sign their calls in; no other does. Sign-ins stay, as each place
//! keeps its own.

use anyhow::{Context, Result};
use api::{Client, PushSetup, Setup, SetupStatus, SkillFiles};
use runner_core::mcp::{Config, Server};
use service::{Service, catalog};

/// The setup as it is here.
pub(crate) fn here(service: &Service) -> Result<PushSetup> {
    let setup = Setup {
        instructions: service.instructions()?,
        reviewer: service.reviewer_instructions()?,
        auto_resume: service.defaults()?.auto_resume,
        skills: service
            .skills()
            .into_iter()
            .map(|skill| {
                Ok(SkillFiles {
                    files: catalog::files(&service.skills_dir().join(&skill.name))
                        .with_context(|| format!("Could not sync the skill {}.", skill.name))?,
                    name: skill.name,
                })
            })
            .collect::<Result<_>>()?,
        servers: Config::load(&service.mcp_file())?.servers,
    };
    let mut setup = setup;
    let mut named = Vec::new();
    for server in setup.servers.values_mut() {
        match &server.command {
            Some(command) => {
                *server = Server {
                    command: Some(api::program(command)),
                    disabled: server.disabled,
                    startup_timeout_seconds: server.startup_timeout_seconds,
                    timeout_seconds: server.timeout_seconds,
                    ..Server::default()
                }
            }
            None => named.extend(runner_core::mcp::names(server)),
        }
    }
    let values = service.values()?;
    let values = values
        .iter()
        .filter(|(name, _)| named.contains(name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    Ok(PushSetup {
        setup: setup.checked()?,
        values,
    })
}

/// Make here what runs in the cloud changed, then give the server the setup
/// here if it is not what it was last given: `given`, which this keeps.
pub(crate) async fn sync(
    service: &Service,
    client: &Client,
    given: &mut Option<Vec<u8>>,
) -> Result<SetupStatus> {
    let changes = client.setup_changes().await?;
    // The service lets go of one that can never be made, as one made already;
    // any other that fails stays with the server, and so do those after it.
    let mut made = None;
    for change in &changes {
        if let Err(error) = service.make_cloud_change(&change.change) {
            if let Some(made) = made {
                client.forget_setup_changes(made).await?;
            }
            return Err(error.context("a change a run in the cloud made could not be made here"));
        }
        made = Some(change.id);
    }
    if let Some(made) = made {
        client.forget_setup_changes(made).await?;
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

#[cfg(test)]
mod tests {
    use std::fs;

    use rig_core::http_client::DynHttpClient;
    use rig_core::test_utils::SequencedHttpClient;
    use service::Service;

    #[tokio::test]
    async fn a_skill_syncs_whole_or_not_at_all() {
        let home = tempfile::tempdir().unwrap();
        let http = DynHttpClient::new(SequencedHttpClient::default());
        let service = Service::open(home.path(), http).await.unwrap();
        let dir = service.skills_dir().join("tidy");
        fs::create_dir_all(dir.join("rules")).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            "---\ndescription: Tidy up.\n---\nRead the rules.",
        )
        .unwrap();
        for number in 0..76 {
            fs::write(dir.join(format!("rules/{number}.md")), "A rule").unwrap();
        }
        let snapshot = || super::here(&service).map(|push| push.setup.skills);
        let files = &snapshot().unwrap()[0].files;
        assert_eq!(files.len(), 77);
        assert!(files.contains_key("SKILL.md"));
        let skill = service::catalog::installed(&service.skills_dir())
            .pop()
            .unwrap();
        service.switch_skill(None, &skill, false).unwrap();
        assert!(snapshot().unwrap().is_empty());
        service.switch_skill(None, &skill, true).unwrap();
        fs::write(dir.join("extra"), [0xff]).unwrap();
        assert!(snapshot().is_err());
    }
}
