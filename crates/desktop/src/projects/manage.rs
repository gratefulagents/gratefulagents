//! What can be done with a project as a whole: start a run that needs none of
//! its files, put it away, and delete it.

use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _, h_flex,
};
use gpui_kit::*;
use runner_core::project::{Listing, Organize, Project};

use super::{Main, Page};
use crate::runs::Place;
use crate::slack::OpenSlack;
use crate::{settings, theme};

impl Main {
    /// The project the next run is started for. One in a folder or repository
    /// is in whatever project that belongs to.
    pub(crate) fn next_project(&self, cx: &App) -> Option<&Listing> {
        let (place, id) = self.for_project.as_ref()?;
        let nowhere = match place {
            Place::Here => self.folder.is_none(),
            Place::Cloud => self.repository.read(cx).value().0.is_empty(),
        };
        let project = self.projects.find(*place, id)?;
        (*place == self.place && nowhere).then_some(project)
    }

    /// Says so where the user writes it, and takes the run out of the project.
    pub(crate) fn render_next_project(&self, cx: &mut Context<Self>) -> Option<Button> {
        let name = self.next_project(cx)?.title();
        let button = Button::new("leave-project")
            .ghost()
            .small()
            .icon(theme::icon(IconName::Close, cx))
            .label(format!("In {name}"))
            .text_color(cx.theme().muted_foreground)
            .accessibility_label(format!("In {name}. Start it outside the project instead"))
            .tooltip("Start it outside the project instead")
            .on_click(cx.listener(|this, _, _, cx| {
                this.for_project = None;
                cx.notify();
            }));
        Some(button)
    }
}

impl Page {
    pub(super) fn slack(&self, app: &Main, id: &str, cx: &Context<Self>) -> Div {
        let (place, id) = (self.store.place, id.to_owned());
        let theme = cx.theme();
        let archived = self.project.as_ref().is_some_and(|p| p.archived);
        let connected = self
            .slack
            .status
            .as_ref()
            .and_then(|s| s.config.as_ref().map(|c| (s, c)));

        if let Some((status, config)) = connected {
            let (dot, state_text) = if archived {
                (theme.muted_foreground, "Paused (project archived)")
            } else if status.needs_tokens {
                (theme.warning, "Needs tokens")
            } else if status.connected {
                (theme.success, "Connected")
            } else {
                (theme.muted_foreground, "Connecting…")
            };
            let workspace = if status.workspace.is_empty() {
                config.team.as_str()
            } else {
                status.workspace.as_str()
            };
            let mut details = Vec::new();
            if !workspace.is_empty() {
                details.push(format!("Workspace: {workspace}"));
            }
            match config.channels.len() {
                0 => details.push("Your DMs".into()),
                1 => {
                    let name = status
                        .channels
                        .iter()
                        .find(|c| c.id == config.channels[0])
                        .map_or_else(|| config.channels[0].clone(), |c| format!("#{}", c.name));
                    details.push(format!("DMs + {name}"));
                }
                n => details.push(format!("DMs + {n} channels")),
            }
            if config.conversation {
                details.push("DMs go to project conversation".into());
            }
            let open_in_slack = (!status.app_id.is_empty()).then(|| {
                let url = format!(
                    "https://slack.com/app_redirect?app={}&team={}",
                    status.app_id, config.team
                );
                Button::new("project-open-slack")
                    .small()
                    .ghost()
                    .icon(theme::icon(IconName::ExternalLink, cx))
                    .label("Open in Slack")
                    .on_click(move |_, _, cx| cx.open_url(&url))
            });
            let manage_id = id.clone();
            let manage = Button::new("project-slack")
                .small()
                .outline()
                .label("Manage…")
                .accessibility_label(format!("Manage Slack for {}", self.name))
                .on_click(cx.listener(move |this, _, window, cx| {
                    let action = OpenSlack::Show(place, manage_id.clone());
                    this.main
                        .update(cx, |main, cx| main.slack_settings(action, window, cx))
                        .ok();
                }));
            let row = settings::row()
                .items_center()
                .child(settings::lane(theme::dot(dot)))
                .child(settings::words(state_text, details.join(" · "), cx))
                .child(settings::buttons().children(open_in_slack).child(manage));
            return settings::section(
                "Slack",
                "This project has its own Slack app. DMs and mentions there start runs in this \
                 project.",
                None,
                cx,
            )
            .child(settings::rows([row], cx));
        }

        // Not connected to a dedicated app (or still loading / unavailable).
        let default_ws = self
            .slack
            .all
            .as_ref()
            .and_then(|all| all.iter().find(|c| c.project.is_none()))
            .map(|c| {
                if c.status.workspace.is_empty() {
                    c.status
                        .config
                        .as_ref()
                        .map(|cfg| cfg.team.clone())
                        .unwrap_or_default()
                } else {
                    c.status.workspace.clone()
                }
            });
        let (state_text, state_about): (&str, SharedString) =
            if self.slack.status.is_none() && self.slack.error.is_none() {
                ("Checking Slack…", "".into())
            } else if let Some(ws) = &default_ws {
                let via = if ws.is_empty() {
                    "your default Slack".to_owned()
                } else {
                    format!("your default Slack ({ws})")
                };
                (
                    "No dedicated Slack app",
                    format!("Connect a Slack app for this project, or move {via} here.").into(),
                )
            } else {
                (
                    "Not connected",
                    "Connect a Slack app to start runs here or DM the project conversation.".into(),
                )
            };

        let connect_id = id.clone();
        let connect = Button::new("project-slack")
            .small()
            .primary()
            .label("Connect Slack…")
            .accessibility_label(format!("Connect Slack for {}", self.name))
            .on_click(cx.listener(move |this, _, window, cx| {
                let action = OpenSlack::Connect(place, connect_id.clone());
                this.main
                    .update(cx, |main, cx| main.slack_settings(action, window, cx))
                    .ok();
            }));

        // Offer moving an existing Slack connection at this destination if any exist.
        let movable: Vec<(Option<String>, SharedString)> = self
            .slack
            .all
            .as_ref()
            .map(|all| {
                all.iter()
                    .filter(|c| c.project.as_deref() != Some(id.as_str()) && !c.status.managed)
                    .map(|c| {
                        let label: SharedString = match &c.project {
                            None => "Default Slack".into(),
                            Some(pid) => app
                                .projects
                                .find(place, pid)
                                .map_or_else(|| pid.clone(), Listing::title)
                                .into(),
                        };
                        let ws = &c.status.workspace;
                        let full: SharedString = if ws.is_empty() {
                            label
                        } else {
                            format!("{label} ({ws})").into()
                        };
                        (c.project.clone(), full)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let use_existing = (!movable.is_empty()).then(|| {
            let main = self.main.clone();
            let to = id.clone();
            Button::new("project-move-slack")
                .small()
                .outline()
                .label("Use existing…")
                .accessibility_label(format!("Move an existing Slack app to {}", self.name))
                .dropdown_caret(true)
                .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                    movable
                        .iter()
                        .fold(menu.scrollable(true), |menu, (from, name)| {
                            let (main, from, to) = (main.clone(), from.clone(), to.clone());
                            menu.item(PopupMenuItem::new(name.clone()).on_click(
                                move |_, window, cx| {
                                    let action = OpenSlack::Move {
                                        place,
                                        from: from.clone(),
                                        to: to.clone(),
                                    };
                                    main.update(cx, |main, cx| {
                                        main.slack_settings(action, window, cx)
                                    })
                                    .ok();
                                },
                            ))
                        })
                })
        });

        let row = settings::row()
            .items_center()
            .child(settings::lane(theme::dot(theme.muted_foreground)))
            .child(settings::words(state_text, state_about, cx))
            .child(settings::buttons().children(use_existing).child(connect));

        settings::section(
            "Slack",
            "Give this project a Slack app of its own — even in another workspace. DMs and \
             mentions there start runs in this project or reach its conversation.",
            None,
            cx,
        )
        .child(settings::rows([row], cx))
    }

    pub(super) fn put_away(&self, app: &Main, project: &Project, cx: &Context<Self>) -> Div {
        let Some(id) = project.id.clone() else {
            return div();
        };
        let archived = project.archived;
        let (title, about, label) = match archived {
            true => (
                "Archived",
                "This project is out of the sidebar, and its automations and Slack are paused.",
                "Restore",
            ),
            false => (
                "Archive or delete",
                "Archiving takes the project out of the sidebar and pauses its automations and \
                 Slack. Nothing is deleted.",
                "Archive",
            ),
        };
        let runs = app
            .list
            .iter()
            .filter(|run| self.contains(run) && !run.coordinator)
            .count();
        let change = Organize::Archive {
            id,
            archived: !archived,
        };
        let archive = Button::new("archive-project")
            .small()
            .outline()
            .label(label)
            .accessibility_label(format!("{label} {}", self.name))
            .disabled(self.busy)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.organize(change.clone(), window, cx);
            }));
        let has_slack = self
            .slack
            .status
            .as_ref()
            .is_some_and(|s| s.config.is_some());
        let delete = Button::new("delete-project")
            .small()
            .ghost()
            .label("Delete…")
            .text_color(cx.theme().danger)
            .accessibility_label(format!("Delete {}", self.name))
            .tooltip(if runs > 0 {
                "Only a project without runs can be deleted"
            } else if has_slack {
                "Disconnect or reassign this project’s Slack app before deleting it"
            } else {
                "Delete the project and its conversation"
            })
            .disabled(self.busy || runs > 0 || has_slack)
            .on_click(cx.listener(|this, _, window, cx| this.ask_delete(window, cx)));
        settings::section(title, about, None, cx)
            .child(h_flex().gap(px(8.)).child(archive).child(delete))
    }

    fn ask_delete(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.project.as_ref().and_then(|p| p.id.clone()) else {
            return;
        };
        let title = SharedString::from(format!("Delete “{}”?", self.name));
        let words = if self.in_cloud() {
            "Its brief, decisions, references and conversation are deleted for good, and so are automations that don’t work in one of its repositories. The repositories stay as they are."
        } else {
            "Its brief, decisions, references and conversation are deleted for good, and so are automations that don’t work in one of its folders. Your folders stay as they are."
        };
        let page = cx.weak_entity();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let (page, id) = (page.clone(), id.clone());
            dialog
                .title(title.clone())
                .description(words)
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    let change = Organize::Delete { id: id.clone() };
                    page.update(cx, |page, cx| page.organize(change, window, cx))
                        .ok();
                    true
                })
        });
    }
}
