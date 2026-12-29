//! The same private, atomically replaced files as the model sign-ins. Separate
//! records let the window and background process write without losing edits.

use std::path::Path;

use anyhow::{Context, Result, anyhow};
use rig_core::providers::auth::{FileTokenStore, TokenStore};
use runner_core::github::GitHub;
use serde::{Serialize, de::DeserializeOwned};

use crate::Server;

#[derive(Clone)]
pub struct Credentials {
    files: FileTokenStore,
    #[cfg(test)]
    pub(crate) slack_base: String,
}

impl Credentials {
    pub fn new(home: &Path) -> Self {
        Self {
            files: FileTokenStore::new(home),
            #[cfg(test)]
            slack_base: String::new(),
        }
    }

    /// Never send a saved token to a different address from cloud.json.
    pub async fn install_token(&self, address: &str) -> Result<Option<String>> {
        Ok(self
            .server()
            .await?
            .filter(|server| server.address == address)
            .map(|server| server.install_token))
    }

    /// The server set up, with the address its token is for.
    pub(crate) async fn server(&self) -> Result<Option<Server>> {
        self.read("cloud-token").await
    }

    pub async fn save_server(&self, server: Option<&Server>) -> Result<()> {
        self.write("cloud-token", server).await
    }

    pub async fn github(&self) -> Result<Option<GitHub>> {
        self.read("github-token").await
    }

    pub async fn save_github(&self, github: Option<&GitHub>) -> Result<()> {
        self.write("github-token", github).await
    }

    pub(crate) async fn read<T: DeserializeOwned>(&self, name: &str) -> Result<Option<T>> {
        let text = self
            .files
            .load(name)
            .await
            .map_err(anyhow::Error::from_boxed)
            .context("Could not read the saved credentials on this Mac.")?;
        // A JSON error can quote part of the credential.
        text.as_deref()
            .map(|text| {
                serde_json::from_str(text)
                    .map_err(|_| anyhow!("The saved credentials are damaged."))
            })
            .transpose()
    }

    pub(crate) async fn write<T: Serialize>(&self, name: &str, value: Option<&T>) -> Result<()> {
        match value {
            Some(value) => self.files.save(name, &serde_json::to_string(value)?).await,
            None => self.files.delete(name).await,
        }
        .map_err(anyhow::Error::from_boxed)
        .context("Could not update the saved credentials on this Mac.")
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    #[tokio::test]
    async fn separate_private_files_are_scoped_to_the_home_and_server() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let home = tmp.path().join("home");
        let files = Credentials::new(&home);
        let server = Server {
            address: "https://cloud.example/path".into(),
            install_token: "test-install".into(),
        };
        let github = GitHub {
            login: "octocat".into(),
            id: 1,
            site: "https://github.example".into(),
            token: "test-github".into(),
        };
        files.save_server(Some(&server)).await?;
        let background = Credentials::new(&home);
        files.save_github(Some(&github)).await?;
        assert_eq!(background.github().await?.as_ref(), Some(&github));
        assert!(
            background
                .install_token("https://other.example")
                .await?
                .is_none()
        );
        assert!(background.install_token(&server.address).await?.is_some());
        let other = Credentials::new(&tmp.path().join("other"));
        assert!(other.github().await?.is_none());
        assert!(other.install_token(&server.address).await?.is_none());
        assert_eq!(home.metadata()?.permissions().mode() & 0o777, 0o700);
        for name in ["cloud-token.json", "github-token.json"] {
            assert_eq!(
                home.join(name).metadata()?.permissions().mode() & 0o777,
                0o600
            );
        }
        files.save_github(None).await?;
        files.save_github(None).await?;
        assert!(background.github().await?.is_none());
        assert!(background.install_token(&server.address).await?.is_some());
        files.save_server(None).await?;
        assert_eq!(fs::read_dir(home)?.count(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn a_damaged_or_linked_file_never_supplies_or_displays_a_token() -> Result<()> {
        let home = tempfile::tempdir()?;
        let files = Credentials::new(home.path());
        let path = home.path().join("github-token.json");
        fs::write(&path, r#"{"id":"private-value"}"#)?;
        let error = files.github().await.unwrap_err();
        assert!(!format!("{error:#}").contains("private-value"));

        fs::write(
            &path,
            r#"{"id":1,"token":"test","login":"octocat","site":"https://github.example"}"#,
        )?;
        assert!(files.github().await?.is_some());
        let target = home.path().join("other");
        fs::rename(&path, &target)?;
        symlink(&target, &path)?;
        assert!(files.github().await.is_err());
        files.save_github(None).await?;
        assert!(target.exists());
        Ok(())
    }
}
