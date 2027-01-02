//! The directory: services the user connects with one click. Each is an MCP
//! server its own company runs, which lets gratefulagents sign the user in through
//! their browser with nothing to register or type first. A service that wants
//! a key or an app of ours is not here; the user can still add it as a server.

use anyhow::Result;

use crate::mcp::{Server, check_name, site};

#[derive(Debug, PartialEq, Eq)]
pub struct Connector {
    /// What its server is called in the settings, and its tools after.
    pub name: &'static str,
    pub title: &'static str,
    /// The company that runs it.
    pub by: &'static str,
    /// What the agent can work with there, in a few words.
    pub about: &'static str,
    pub url: &'static str,
}

impl Connector {
    pub fn server(&self) -> Server {
        Server::url(self.url)
    }

    /// The same for another account of the user's, which they call `account`:
    /// a server of its own, after what that is called in the settings.
    pub fn account(&self, account: &str) -> Result<(String, Server)> {
        let name = format!("{}-{account}", self.name);
        check_name(&name)?;
        Ok((name, Server::url(format!("{}#{account}", self.url))))
    }

    /// Whether `server` is this one, whatever the user calls it and whichever
    /// account it is for.
    pub fn is(&self, server: &Server) -> bool {
        server.url.as_deref().map(site) == Some(self.url)
    }

    /// What the user knows `server`, which is this one, by.
    pub fn title_of(&self, server: &Server) -> String {
        match server.account() {
            Some(account) => format!("{} ({account})", self.title),
            None => self.title.to_owned(),
        }
    }
}

pub const ALL: &[Connector] = &[
    Connector {
        name: "notion",
        title: "Notion",
        by: "Notion",
        about: "Pages and databases",
        url: "https://mcp.notion.com/mcp",
    },
    Connector {
        name: "linear",
        title: "Linear",
        by: "Linear",
        about: "Issues and projects",
        url: "https://mcp.linear.app/mcp",
    },
    Connector {
        name: "atlassian",
        title: "Atlassian",
        by: "Atlassian",
        about: "Jira issues, Confluence pages",
        url: "https://mcp.atlassian.com/v1/mcp/authv2",
    },
    Connector {
        name: "clickup",
        title: "ClickUp",
        by: "ClickUp",
        about: "Tasks and docs",
        url: "https://mcp.clickup.com/mcp",
    },
    Connector {
        name: "cloudflare",
        title: "Cloudflare",
        by: "Cloudflare",
        about: "Workers, DNS, storage and more",
        url: "https://mcp.cloudflare.com/mcp",
    },
    Connector {
        name: "sentry",
        title: "Sentry",
        by: "Sentry",
        about: "Errors, traces and releases",
        url: "https://mcp.sentry.dev/mcp",
    },
];

pub fn named(name: &str) -> Option<&'static Connector> {
    ALL.iter().find(|connector| connector.name == name)
}

/// The one `server` is, if it is in the directory.
pub fn of(server: &Server) -> Option<&'static Connector> {
    ALL.iter().find(|connector| connector.is(server))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp;

    #[test]
    fn each_can_be_saved_as_a_server() {
        for connector in ALL {
            mcp::check_name(connector.name).unwrap();
            connector.server().check().unwrap();
            assert!(connector.url.starts_with("https://"));
            assert_eq!(named(connector.name), Some(connector));
            assert_eq!(of(&connector.server()), Some(connector));
        }
        assert_eq!(of(&Server::url("https://example.com/mcp")), None);
    }

    #[test]
    fn each_account_is_a_server_of_its_own() {
        let linear = named("linear").unwrap();
        let (name, server) = linear.account("acme-2").unwrap();
        assert_eq!(name, "linear-acme-2");
        assert_ne!(server, linear.server());
        assert_eq!(of(&server), Some(linear));
        assert_eq!(linear.title_of(&server), "Linear (acme-2)");
        assert_eq!(linear.title_of(&linear.server()), "Linear");
        assert_eq!(mcp::site(server.url.as_deref().unwrap()), linear.url);
        for bad in ["", "a b", "a#b", "a--b"] {
            assert!(linear.account(bad).is_err(), "{bad}");
        }
    }
}
