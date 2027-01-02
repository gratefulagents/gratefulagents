//! Which of the user's connectors and MCP servers the runs of a project use.

use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _};
use gpui_kit::*;
use runner_core::connectors;
use runner_core::mcp::Allowed;
use runner_core::project::{Organize, Project};
use runner_core::tools::visible;

use super::Page;
use crate::{settings, theme};

impl Page {
    /// Those of the user's that could start for it. A command runs only on the
    /// Mac.
    pub(super) fn read_servers(&mut self) {
        let cloud = self.in_cloud();
        let mine = self.store.service.mcp_servers(None).map(|mut all| {
            all.retain(|one| !cloud || one.server.url.is_some());
            all
        });
        self.workspaces.servers = mine.map_err(|error| format!("{error:#}").into());
    }

    fn use_servers(&mut self, servers: Allowed, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(project) = &self.project
            && let Some(id) = project.id.clone()
        {
            let was = project.servers.clone();
            self.organize(Organize::Servers { id, servers, was }, window, cx);
        }
    }

    pub(super) fn servers(&self, project: &Project, cx: &Context<Self>) -> Div {
        let section = settings::section(
            "Connectors",
            "Choose which of your connectors and MCP servers the runs in this project can use.",
            None,
            cx,
        );
        let all = match &self.workspaces.servers {
            Ok(all) => all,
            Err(error) => {
                let error = theme::note(cx)
                    .text_color(cx.theme().danger)
                    .child(error.clone());
                return section.child(error);
            }
        };
        let used = &project.servers;
        if all.is_empty() && used.is_all() {
            return section.child(theme::note(cx).child("You can add them under Plugins."));
        }
        let row = |name: SharedString, about: &'static str, end: Switch| {
            settings::row()
                .gap(px(16.))
                .child(settings::words(name, about, cx))
                .child(div().flex_none().child(end.small()))
        };
        let every = Switch::new("project-uses-all")
            .accessibility_label("Use all connectors")
            .checked(used.is_all())
            .disabled(self.busy)
            .on_click(cx.listener(|this, on: &bool, window, cx| {
                let now = this.workspaces.servers.iter().flatten();
                let servers = match on {
                    true => Allowed::default(),
                    false => Allowed::only(now.map(|one| one.name.as_str())),
                };
                this.use_servers(servers, window, cx);
            }));
        let every = row("All of them, also those you add later".into(), "", every);
        let each = all.iter().enumerate().filter(|_| !used.is_all());
        let each = each.map(|(at, one)| {
            let name = one.name.clone();
            let title = connectors::of(&one.server)
                .map_or_else(|| visible(&name), |known| known.title_of(&one.server));
            let about = match one.server.disabled {
                true => "Off in Plugins",
                false => "",
            };
            let used = Switch::new(("project-uses", at))
                .accessibility_label(format!("Use {title}"))
                .checked(used.has(&name))
                .disabled(self.busy)
                .on_click(cx.listener(move |this, on: &bool, window, cx| {
                    let chosen = this.project.as_ref().and_then(|p| p.servers.0.clone());
                    let mut chosen = chosen.unwrap_or_default();
                    match on {
                        true => chosen.insert(name.clone()),
                        false => chosen.remove(&name),
                    };
                    this.use_servers(Allowed(Some(chosen)), window, cx);
                }));
            row(title.into(), about, used)
        });
        section.child(settings::rows(std::iter::once(every).chain(each), cx))
    }
}
