//! Where the server's install token is kept, and a GitHub token while there is
//! no server to keep it: the system's keychain, never a file or a log.

use anyhow::{Context, Result};

pub trait Keychain: Send + Sync + 'static {
    /// The install token kept for `server`, or the access kept for
    /// [`GITHUB`], if there is one.
    fn get(&self, server: &str) -> Result<Option<String>>;
    fn set(&self, server: &str, token: &str) -> Result<()>;
    /// Forget it; forgetting one that is not there succeeds.
    fn delete(&self, server: &str) -> Result<()>;
}

/// Older installs saved tokens under this service prefix.
const OLD_NAME: &str = "Grateful";
/// What stands for GitHub in place of a server's address.
pub const GITHUB: &str = "github.com";

pub struct Slack(pub std::sync::Arc<dyn Keychain>);

impl service::SlackStore for Slack {
    fn get(&self, key: &str) -> Result<Option<String>> {
        self.0.get(key)
    }

    fn set(&self, key: &str, value: &str) -> Result<()> {
        self.0.set(key, value)
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.0.delete(key)
    }
}

/// Keychain Services on macOS, and the system's own store elsewhere.
pub struct System;

fn entry(app: &str, server: &str) -> Result<keyring::Entry> {
    let item = if server == GITHUB {
        "GitHub token"
    } else if server.starts_with("slack:") {
        "Slack connection"
    } else {
        "server install token"
    };
    keyring::Entry::new(&format!("{app} {item}"), server).context("could not use the keychain")
}

fn remove(app: &str, server: &str) -> Result<()> {
    match entry(app, server)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(error) => Err(error).context("could not remove the token from the keychain"),
    }
}

impl Keychain for System {
    fn get(&self, server: &str) -> Result<Option<String>> {
        for app in [crate::APP_NAME, OLD_NAME] {
            match entry(app, server)?.get_password() {
                Ok(token) => return Ok(Some(token)),
                Err(keyring::Error::NoEntry) => continue,
                Err(error) => {
                    return Err(error).context("could not read the token from the keychain");
                }
            }
        }
        Ok(None)
    }

    fn set(&self, server: &str, token: &str) -> Result<()> {
        entry(crate::APP_NAME, server)?
            .set_password(token)
            .context("could not keep the token in the keychain")?;
        remove(OLD_NAME, server)
    }

    fn delete(&self, server: &str) -> Result<()> {
        // Don't let a failed sign-out bring an old token back into use.
        remove(OLD_NAME, server)?;
        remove(crate::APP_NAME, server)
    }
}

/// For tests, and for the app driven by a script: never the user's keychain,
/// so nothing is left in it and nothing asks them. Kept in `file` if given,
/// so the app remembers between starts.
#[cfg(any(test, all(feature = "driver", debug_assertions)))]
#[derive(Default)]
pub struct Fake {
    items: std::sync::Mutex<std::collections::HashMap<String, String>>,
    file: Option<std::path::PathBuf>,
}

#[cfg(all(feature = "driver", debug_assertions))]
impl Fake {
    pub fn in_file(file: std::path::PathBuf) -> Self {
        let items = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            items: std::sync::Mutex::new(items),
            file: Some(file),
        }
    }
}

#[cfg(any(test, all(feature = "driver", debug_assertions)))]
impl Fake {
    fn change(
        &self,
        change: impl FnOnce(&mut std::collections::HashMap<String, String>),
    ) -> Result<()> {
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        change(&mut items);
        if let Some(file) = &self.file {
            std::fs::write(file, serde_json::to_vec(&*items)?)?;
        }
        Ok(())
    }
}

#[cfg(any(test, all(feature = "driver", debug_assertions)))]
impl Keychain for Fake {
    fn get(&self, server: &str) -> Result<Option<String>> {
        let items = self
            .items
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        Ok(items.get(server).cloned())
    }

    fn set(&self, server: &str, token: &str) -> Result<()> {
        self.change(|items| {
            items.insert(server.into(), token.into());
        })
    }

    fn delete(&self, server: &str) -> Result<()> {
        self.change(|items| {
            items.remove(server);
        })
    }
}
