//! The MCP servers the user added, and the project ones they trust.
//!
//! The user's own servers are in `mcp.json` in the gratefulagents home. A project
//! can list servers in `.grateful/mcp.json`, but starting one runs a command
//! the project chose, so one starts only once the user trusts it exactly as
//! it is written: a changed command has to be trusted again.
//!
//! Only those start in the project's folder. The user's own start in their
//! home folder, or a project could replace what they run: `npx` prefers a
//! package in the folder it starts in, and reads where to get others there.
//!
//! Values the user types in for `${NAME}`s, such as keys, are kept apart in
//! `secrets.json`, for the user alone. Only their own servers get them: a
//! project's could otherwise send them wherever it names.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use runner_core::connectors::Connector;
use runner_core::mcp::{
    self, Allowed, Config, Server, Servers, Start, Status, ToStart, Values, slack,
};

use crate::{Run, Service, lock};

/// A server as the user sees it in their settings.
#[derive(Clone, Debug, PartialEq)]
pub struct McpServer {
    pub name: String,
    pub server: Server,
    /// From the project's file rather than the user's own.
    pub project: bool,
    /// Whether it may start. The user's own may; a project's, once they
    /// trust it as it is now.
    pub trusted: bool,
    /// A project's server with the name of one of the user's own, which
    /// starts instead.
    pub shadowed: bool,
    pub signed_in: bool,
}

/// For each project folder, its servers as they were when the user trusted
/// them.
type Trusted = BTreeMap<String, BTreeMap<String, Server>>;

/// Where a project lists its servers.
pub fn project_file(workspace: &Path) -> PathBuf {
    workspace.join(".grateful").join("mcp.json")
}

impl Service {
    /// Where the user's own servers are listed.
    pub fn mcp_file(&self) -> PathBuf {
        self.0.home.join("mcp.json")
    }

    fn trust_file(&self) -> PathBuf {
        self.0.home.join("mcp-trust.json")
    }

    fn values_file(&self) -> PathBuf {
        self.0.home.join("secrets.json")
    }

    /// The values the user typed in for `${NAME}`s. Their own server gets
    /// them too, to sign in the calls of runs in the cloud.
    pub fn values(&self) -> Result<Values> {
        let file = self.values_file();
        match std::fs::read_to_string(&file) {
            Ok(text) => Ok(Arc::new(
                serde_json::from_str(&text)
                    .with_context(|| format!("could not read {}", file.display()))?,
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Values::default()),
            Err(error) => Err(error).with_context(|| format!("could not read {}", file.display())),
        }
    }

    /// The names of the values the user typed in, never the values.
    pub fn value_names(&self) -> Result<Vec<String>> {
        Ok(self.values()?.keys().cloned().collect())
    }

    /// Keep `values`, replacing any of the same names, or with None, forget
    /// the value of each name.
    pub fn save_values(&self, values: &[(String, Option<String>)]) -> Result<()> {
        static WRITING: Mutex<()> = Mutex::new(());
        let _writing = crate::lock(&WRITING);
        let mut all: BTreeMap<String, String> = (*self.values()?).clone();
        for (name, value) in values {
            match value {
                Some(value) => all.insert(name.clone(), value.clone()),
                None => all.remove(name),
            };
        }
        mcp::write_private(&self.values_file(), &serde_json::to_string_pretty(&all)?)
    }

    fn trusted(&self) -> Result<Trusted> {
        let file = self.trust_file();
        match std::fs::read_to_string(&file) {
            Ok(text) => serde_json::from_str(&text)
                .with_context(|| format!("could not read {}", file.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Trusted::new()),
            Err(error) => Err(error).with_context(|| format!("could not read {}", file.display())),
        }
    }

    /// The user's servers, and those of the project in `workspace`.
    pub fn mcp_servers(&self, workspace: Option<&Path>) -> Result<Vec<McpServer>> {
        self.servers_in(workspace, workspace)
    }

    /// The same for a `workspace` that can be a copy of the user's `folder`,
    /// which is the one they trust servers of.
    pub(crate) fn servers_in(
        &self,
        workspace: Option<&Path>,
        folder: Option<&Path>,
    ) -> Result<Vec<McpServer>> {
        let home = &self.0.home;
        let own = Config::load(&self.mcp_file())?;
        let values = self.values()?;
        let mut servers: Vec<McpServer> = own
            .servers
            .iter()
            .map(|(name, server)| McpServer {
                name: name.clone(),
                server: server.clone(),
                project: false,
                trusted: true,
                shadowed: false,
                signed_in: mcp::signed_in(server, home, &values),
            })
            .collect();
        if let Some(workspace) = workspace {
            let trusted = self.trusted()?.remove(&key(folder.unwrap_or(workspace)));
            let trusted = trusted.unwrap_or_default();
            for (name, server) in Config::load(&project_file(workspace))?.servers {
                servers.push(McpServer {
                    trusted: trusted.get(&name) == Some(&server),
                    shadowed: own.servers.contains_key(&name),
                    project: true,
                    signed_in: mcp::signed_in(&server, home, &Values::default()),
                    name,
                    server,
                });
            }
        }
        Ok(servers)
    }

    pub fn add_mcp_server(&self, name: &str, server: Server) -> Result<()> {
        let config = Config::load(&self.mcp_file())?;
        ensure!(
            !config.servers.contains_key(name),
            "there is already a server named {name}"
        );
        self.set_mcp_server(name, server)
    }

    /// Add one of the user's servers, or replace the one of that name.
    pub fn set_mcp_server(&self, name: &str, server: Server) -> Result<()> {
        mcp::check_name(name)?;
        let mut config = Config::load(&self.mcp_file())?;
        config.servers.insert(name.to_owned(), server);
        config.save(&self.mcp_file())
    }

    /// Remove one of the user's servers, and forget their sign-in to it.
    pub fn remove_mcp_server(&self, name: &str) -> Result<()> {
        let mut config = Config::load(&self.mcp_file())?;
        let server = config
            .servers
            .remove(name)
            .with_context(|| format!("there is no server named {name}"))?;
        config.save(&self.mcp_file())?;
        mcp::sign_out(&server, &self.0.home, &self.values()?)
    }

    /// Switch one of the user's servers on or off.
    pub fn switch_mcp_server(&self, name: &str, on: bool) -> Result<()> {
        let mut config = Config::load(&self.mcp_file())?;
        let server = config
            .servers
            .get_mut(name)
            .with_context(|| format!("there is no server named {name}"))?;
        server.disabled = !on;
        config.save(&self.mcp_file())
    }

    /// Trust the server `name` of the project in `workspace` as `server` has
    /// it, which is what the user was shown, or stop trusting it.
    pub fn trust_mcp_server(
        &self,
        workspace: &Path,
        name: &str,
        server: Option<&Server>,
    ) -> Result<()> {
        let mut trusted = self.trusted()?;
        let project = trusted.entry(key(workspace)).or_default();
        match server {
            Some(server) => project.insert(name.to_owned(), server.clone()),
            None => project.remove(name),
        };
        trusted.retain(|_, servers| !servers.is_empty());
        mcp::write_private(&self.trust_file(), &serde_json::to_string_pretty(&trusted)?)
    }

    /// Sign in to the web server `server`. `open` is given the page to sign
    /// in on. Dropping the future gives up.
    pub async fn sign_in_mcp_server(
        &self,
        server: &Server,
        open: impl FnOnce(String),
    ) -> Result<()> {
        mcp::sign_in(server, &self.0.home, &self.values()?, open).await
    }

    /// Connect `connector`: sign the user in to it, then keep it with their
    /// own servers. Unless they finish, nothing is saved. One they have is
    /// signed in to again, and switched on.
    pub async fn connect(&self, connector: &Connector, open: impl FnOnce(String)) -> Result<()> {
        let Connector { name, title, .. } = connector;
        let server = connector.server();
        let have = match Config::load(&self.mcp_file())?.servers.get(*name) {
            Some(old) if connector.is(old) => true,
            Some(_) => anyhow::bail!(
                "You already have another server named {name}. Remove it to connect {title}."
            ),
            None => false,
        };
        self.sign_in_mcp_server(&server, open).await?;
        match have {
            true => self.switch_mcp_server(name, true),
            false => self.add_signed_in(name, &server),
        }
    }

    /// Connect another account of the user's at `connector`, which they call
    /// `account`, as [`Self::connect`] does the first.
    pub async fn connect_account(
        &self,
        connector: &Connector,
        account: &str,
        open: impl FnOnce(String),
    ) -> Result<()> {
        let (name, server) = connector.account(account)?;
        let all = Config::load(&self.mcp_file())?.servers;
        ensure!(!all.contains_key(&name), "You already have {name}.");
        self.sign_in_mcp_server(&server, open).await?;
        self.add_signed_in(&name, &server)
    }

    fn add_signed_in(&self, name: &str, server: &Server) -> Result<()> {
        let added = self.add_mcp_server(name, server.clone());
        if added.is_err() {
            // No sign-in stays behind that the user cannot see.
            let _ = mcp::sign_out(server, &self.0.home, &self.values()?);
        }
        added
    }

    /// Start the servers that may start for work in `workspace`, to see how
    /// they are. Dropping them stops them, as does shutting down.
    pub fn check_mcp_servers(&self, workspace: Option<&Path>) -> Arc<Servers> {
        let usable = self.usable(workspace, workspace, &Allowed::default());
        let servers = Arc::new(Servers::start(usable, &self.0.home));
        let mut checks = lock(&self.0.checks);
        checks.retain(|check| check.strong_count() > 0);
        checks.push(Arc::downgrade(&servers));
        servers
    }

    /// How each server of `run` is, while it works or asks.
    pub fn run_mcp_status(&self, run: &str) -> Vec<(String, Status)> {
        if let Some(background) = &self.0.background {
            return background.mcp_status(run);
        }
        let servers = lock(&self.0.servers).get(run).cloned();
        servers
            .map(|(servers, _)| servers.status())
            .unwrap_or_default()
    }

    /// The servers of `run`, started if they are not running yet: those of the
    /// user's that are `allowed`, and its folder's own.
    pub(crate) fn run_servers(&self, run: &Run, allowed: &Allowed) -> Arc<Servers> {
        let folder = run.folder();
        let workspace = folder.map(|_| Path::new(&run.workspace));
        let usable = || self.usable(workspace, folder, allowed);
        let mut all = lock(&self.0.servers);
        let Some((servers, before)) = all.get_mut(&run.id) else {
            let servers = Arc::new(Servers::start(usable(), &self.0.home));
            all.insert(run.id.clone(), (servers.clone(), allowed.clone()));
            return servers;
        };
        // It kept them while it asked, and its project may do without some now.
        let names = servers.status().into_iter().map(|(name, _)| name);
        let left_out: Vec<String> = names
            .filter(|name| before.has(name) && !allowed.has(name) && !slack::personal(name))
            .collect();
        if !left_out.is_empty() {
            // The folder can have its own by that name.
            let mut usable: BTreeMap<_, _> = usable().into_iter().collect();
            for name in left_out {
                servers.set(&name, usable.remove(&name));
            }
        }
        *before = allowed.clone();
        servers.clone()
    }

    /// The servers for work in `workspace`, a copy of `folder` if it is not the
    /// same, which may use those of the user's that are `allowed`. With why a
    /// project's server may not start, and a broken settings file in place of
    /// its servers.
    pub(crate) fn usable(
        &self,
        workspace: Option<&Path>,
        folder: Option<&Path>,
        allowed: &Allowed,
    ) -> Vec<ToStart> {
        let own = std::env::home_dir().unwrap_or_else(|| self.0.home.clone());
        let (values, unreadable) = match self.values() {
            Ok(values) => (values, None),
            Err(error) => (Values::default(), Some(format!("{error:#}"))),
        };
        let (servers, broken) = match self.servers_in(workspace, folder) {
            Ok(servers) => (servers, None),
            Err(error) => (
                self.mcp_servers(None).unwrap_or_default(),
                Some(format!("{error:#}")),
            ),
        };
        let used = |server: &McpServer| match server.project {
            true => !(server.shadowed && allowed.has(&server.name)),
            false => allowed.has(&server.name),
        };
        servers
            .into_iter()
            .filter(|server| used(server) && !server.server.disabled)
            .map(|server| {
                let dir = match workspace {
                    Some(workspace) if server.project => workspace.to_owned(),
                    _ => own.clone(),
                };
                let values = match server.project {
                    true => Values::default(),
                    false => values.clone(),
                };
                let start = Start {
                    server: server.server,
                    dir,
                    values,
                    bearer: None,
                };
                match server.trusted {
                    true => (server.name, Ok(start)),
                    false => (server.name, Err(UNTRUSTED.to_owned())),
                }
            })
            .chain(broken.map(|why| ("settings".to_owned(), Err(why))))
            .chain(unreadable.map(|why| ("secrets".to_owned(), Err(why))))
            .collect()
    }
}

const UNTRUSTED: &str =
    "it is this project's, and has to be trusted as it is now, under Plugins in gratefulagents";

fn key(workspace: &Path) -> String {
    workspace.display().to_string()
}
