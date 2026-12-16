//! The directory: services the user connects with one click. Each is an MCP
//! server its own company runs, which lets Grateful sign the user in through
//! their browser with nothing to register or type first. A service that wants
//! a key or an app of ours is not here; the user can still add it as a server.

use crate::mcp::Server;

#[derive(Debug, PartialEq, Eq)]
pub struct Connector {
    /// What its server is called in the settings, and its tools after.
    pub name: &'static str,
    pub title: &'static str,
    /// The company that runs it.
    pub by: &'static str,
    /// What the agent can do with it, in a few words.
    pub about: &'static str,
    pub url: &'static str,
}

impl Connector {
    pub fn server(&self) -> Server {
        Server::url(self.url)
    }

    /// Whether `server` is this one, whatever the user calls it.
    pub fn is(&self, server: &Server) -> bool {
        server.url.as_deref() == Some(self.url)
    }
}

pub const ALL: &[Connector] = &[
    Connector {
        name: "notion",
        title: "Notion",
        by: "Notion",
        about: "Search, read and write pages and databases",
        url: "https://mcp.notion.com/mcp",
    },
    Connector {
        name: "linear",
        title: "Linear",
        by: "Linear",
        about: "Find, create and update issues and projects",
        url: "https://mcp.linear.app/mcp",
    },
    Connector {
        name: "atlassian",
        title: "Atlassian",
        by: "Atlassian",
        about: "Work with Jira issues and Confluence pages",
        url: "https://mcp.atlassian.com/v1/mcp/authv2",
    },
    Connector {
        name: "clickup",
        title: "ClickUp",
        by: "ClickUp",
        about: "Find, create and update tasks and docs",
        url: "https://mcp.clickup.com/mcp",
    },
    Connector {
        name: "cloudflare",
        title: "Cloudflare",
        by: "Cloudflare",
        about: "Manage Workers, DNS, storage and the rest of your account",
        url: "https://mcp.cloudflare.com/mcp",
    },
    Connector {
        name: "sentry",
        title: "Sentry",
        by: "Sentry",
        about: "Look into errors, traces and releases",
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
}
