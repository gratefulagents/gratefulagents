//! Where Slack works, how that is going, and what it does there.

use api::slack::{Channel, Config, Status};
use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{Asking, Integrations, OpenCloud, Reply, Snapshot, View};
use crate::cloud::Reach;
use crate::runs::Place;
use crate::{settings, theme};

type Cx<'a> = Context<'a, Integrations>;

impl Integrations {
    fn choose(&mut self, place: Place, window: &mut Window, cx: &mut Cx) {
        if !self.busy && self.selected != Some(place) {
            self.reset();
            self.selected = Some(place);
            self.view = View::Overview;
            self.load(window, cx);
            cx.notify();
        }
    }

    fn back_to_overview(&mut self, window: &mut Window, cx: &mut Cx) {
        if self.busy {
            return;
        }
        self.reset();
        self.view = View::Overview;
        self.load(window, cx);
        cx.notify();
    }

    fn state(&self, place: Place, snapshot: &Snapshot, cx: &App) -> (Hsla, &'static str) {
        let theme = cx.theme();
        let quiet = theme.muted_foreground;
        if place == Place::Cloud {
            match (&self.state.server, &self.state.reach) {
                (None, _) => return (quiet, "Needs a server"),
                (_, Reach::Refused(_)) => return (theme.warning, "Server refused this Mac"),
                (_, Reach::Away(_)) => return (quiet, "Server not answering"),
                _ => {}
            }
        }
        if snapshot.error.is_some() {
            return (quiet, "Status unavailable");
        } else if snapshot.status.is_none() {
            return (quiet, "Checking…");
        }
        let archived = self.archived(place, cx);
        let mut all = snapshot.set_up();
        if all.is_empty() {
            return (quiet, "Not connected");
        }
        all.retain(|(project, _)| project.as_ref().is_none_or(|id| !archived.contains(id)));
        match &all[..] {
            [] => (quiet, "Paused"),
            all if all.iter().any(|(_, s)| s.needs_tokens) => (theme.warning, "Needs tokens"),
            all if all.iter().all(|(_, s)| s.connected) => (theme.success, "Connected"),
            _ => (quiet, "Waiting for Slack…"),
        }
    }

    fn connection_state(
        &self,
        place: Place,
        project: Option<&str>,
        status: &Status,
        cx: &App,
    ) -> (Hsla, &'static str) {
        let theme = cx.theme();
        let archived = project.is_some_and(|id| self.project_named(place, id, cx).archived);
        if archived {
            (theme.muted_foreground, "Paused")
        } else if status.needs_tokens {
            (theme.warning, "Needs tokens")
        } else if status.connected {
            (theme.success, "Connected")
        } else {
            (theme.muted_foreground, "Connecting…")
        }
    }

    /// Segmented destination switcher (This Mac vs Cloud) with live count/status dots.
    fn places(&self, cx: &Cx) -> Div {
        let place = self.place();
        let selected_index = match place {
            Place::Here => 0,
            Place::Cloud => 1,
        };
        let tab = |target: Place, name: &'static str, snapshot: &Snapshot| {
            let (color, state) = self.state(target, snapshot, cx);
            let count = snapshot.set_up().len();
            let label: SharedString = match count {
                0 => name.into(),
                n => format!("{name} ({n})").into(),
            };
            let dot = (!snapshot.set_up().is_empty()
                || (target == Place::Cloud && matches!(self.state.reach, Reach::Refused(_))))
            .then_some(color);
            Tab::new()
                .label(label)
                .aria_label(format!("{name}, {state}"))
                .disabled(self.busy)
                .when_some(dot, |tab, color| tab.prefix(theme::dot(color)))
        };
        let bar = h_flex().child(
            TabBar::new("slack-place")
                .segmented()
                .small()
                .selected_index(selected_index)
                .child(tab(Place::Here, "This Mac", &self.mac))
                .child(tab(Place::Cloud, "Cloud", &self.cloud))
                .on_click(cx.listener(|this, index: &usize, window, cx| {
                    let target = match index {
                        1 => Place::Cloud,
                        _ => Place::Here,
                    };
                    this.choose(target, window, cx);
                })),
        );
        let about = match place {
            Place::Here => {
                "Runs while this Mac is awake. Only you can start runs and answer approvals."
            }
            Place::Cloud => {
                "Runs on your cloud server even while this Mac sleeps. Teammates can request work."
            }
        };
        v_flex()
            .gap(px(8.))
            .child(bar)
            .child(theme::note(cx).line_height(px(17.)).child(about))
    }

    /// What stands between the user and a cloud connection.
    fn no_cloud(&self, cx: &Cx) -> Div {
        let (why, button) = match (&self.state.server, &self.state.reach) {
            (None, _) => (
                "Slack needs a gratefulagents server for this. It keeps working while this Mac sleeps.",
                Some("Connect a server"),
            ),
            (_, Reach::Refused(_)) => (
                "Your server refused this Mac. Check the install token in the Cloud settings.",
                Some("Open Cloud settings"),
            ),
            _ => (
                "Waiting for your server to answer. Your Slack settings there are unchanged.",
                None,
            ),
        };
        let open = button.map(|label| {
            Button::new("open-cloud")
                .small()
                .primary()
                .label(label)
                .on_click(cx.listener(|_, _, _, cx| cx.emit(OpenCloud)))
        });
        v_flex()
            .items_start()
            .gap(px(12.))
            .child(words(why))
            .children(open)
    }

    /// Overview screen: lists every configured Slack connection for the selected destination,
    /// plus projects that don't have their own Slack yet (with quick one-click connect).
    fn overview(&self, said: Option<Div>, cx: &Cx) -> Div {
        let place = self.place();
        let snapshot = self.current();
        let set_up = snapshot.set_up();
        if set_up.is_empty() {
            return self.empty_overview(said, cx);
        }

        // Sort: Default (None) first, then projects alphabetically by title.
        let mut connections: Vec<(Option<String>, &Status, SharedString)> = set_up
            .into_iter()
            .map(|(project, status)| {
                let title = self.scope_title(place, project.as_deref(), cx);
                (project.clone(), status, title)
            })
            .collect();
        connections.sort_by(|a, b| match (&a.0, &b.0) {
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
            _ => a.2.to_lowercase().cmp(&b.2.to_lowercase()),
        });

        let rows: Vec<Div> = connections
            .iter()
            .enumerate()
            .map(|(at, (project, status, title))| {
                self.connection_row(at, project.clone(), status, title.clone(), cx)
            })
            .collect();

        let active_section = settings::section(
            "Connections",
            "Each Slack app handles either one project or all other runs. Click one to view its \
             status, channels, or settings.",
            None,
            cx,
        )
        .child(settings::rows(rows, cx));

        // Unconnected targets (other active projects, and the default Slack if not set up yet).
        let unassigned = self.unassigned_section(cx);

        v_flex()
            .gap(px(28.))
            .children(said)
            .child(active_section)
            .children(unassigned)
    }

    fn empty_overview(&self, said: Option<Div>, cx: &Cx) -> Div {
        let has_projects = self.projects(self.place(), cx).iter().any(|p| !p.archived);
        let intro = match has_projects {
            true => {
                "Connect one Slack app for all runs, or give individual projects their own Slack \
                 app — even in different workspaces. Create an app from a pre-filled link and \
                 paste its two tokens."
            }
            false => {
                "Create a Slack app from a pre-filled link and paste its two tokens here. No \
                 public URL or repository is required."
            }
        };
        let connect = self.add_connection(true, cx);
        let hero = theme::card(cx)
            .p(px(16.))
            .gap(px(12.))
            .items_start()
            .child(
                v_flex()
                    .gap(px(4.))
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .line_height(px(20.))
                            .child("No Slack apps connected yet"),
                    )
                    .child(theme::note(cx).line_height(px(18.)).child(intro)),
            )
            .children(connect);

        let unassigned = has_projects.then(|| self.unassigned_section(cx)).flatten();

        v_flex()
            .gap(px(28.))
            .children(said)
            .child(hero)
            .children(unassigned)
            .child(example(cx))
    }

    fn connection_row(
        &self,
        at: usize,
        project: Option<String>,
        status: &Status,
        title: SharedString,
        cx: &Cx,
    ) -> Div {
        let place = self.place();
        let theme = cx.theme();
        let (dot_color, state_label) = self.connection_state(place, project.as_deref(), status, cx);
        let workspace = if status.workspace.is_empty() {
            status
                .config
                .as_ref()
                .map(|c| c.team.as_str())
                .unwrap_or("")
        } else {
            status.workspace.as_str()
        };
        let subtitle = match &status.config {
            Some(config) => {
                let mut bits = Vec::new();
                if !workspace.is_empty() {
                    bits.push(workspace.to_owned());
                }
                match config.channels.len() {
                    0 => bits.push("DMs only".into()),
                    1 => bits.push(format!(
                        "DMs + {}",
                        channel_name(&config.channels[0], &status.channels)
                    )),
                    n => bits.push(format!("DMs + {n} channels")),
                }
                if config.conversation && project.is_some() {
                    bits.push("Project conversation".into());
                }
                if status.personal == Some(true) {
                    bits.push("Personal sign-in".into());
                }
                bits.join(" · ")
            }
            None => String::new(),
        };
        let kind_badge = match &project {
            Some(_) => "Project",
            None => "Default",
        };
        let pill = div()
            .flex_none()
            .px(px(6.))
            .py(px(1.))
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .text_size(px(11.))
            .line_height(px(15.))
            .text_color(theme.muted_foreground)
            .child(kind_badge);
        let status_chip = h_flex()
            .flex_none()
            .gap(px(6.))
            .child(theme::dot(dot_color))
            .child(theme::note(cx).child(state_label));
        let open_id = SharedString::from(match &project {
            Some(id) => format!("slack-connection-{id}"),
            None => "slack-connection-default".to_owned(),
        });
        let open_target = project.clone();
        let open = Button::new(open_id)
            .small()
            .outline()
            .label("Manage")
            .accessibility_label(format!("Manage Slack for {title}"))
            .disabled(self.busy)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_detail(open_target.clone(), window, cx)
            }));
        let hover = theme.list_hover;
        let click_target = project;
        let whole = div()
            .id(("slack-row", at))
            .absolute()
            .inset(px(3.))
            .rounded(theme.radius)
            .when(!self.busy, |whole| whole.hover(|whole| whole.bg(hover)))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_detail(click_target.clone(), window, cx)
            }));
        let title_line = h_flex()
            .gap(px(8.))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .line_height(px(20.))
                    .font_medium()
                    .child(title),
            )
            .child(pill);
        let words_col = v_flex()
            .flex_1()
            .min_w_0()
            .gap(px(2.))
            .child(title_line)
            .when(!subtitle.is_empty(), |col| {
                col.child(
                    theme::note(cx)
                        .line_height(px(17.))
                        .truncate()
                        .child(subtitle),
                )
            });
        div().relative().w_full().child(whole).child(
            settings::row()
                .items_center()
                .child(words_col)
                .child(status_chip)
                .child(open),
        )
    }

    /// Projects (and optionally the default slot) that don't have a Slack app yet.
    fn unassigned_section(&self, cx: &Cx) -> Option<Div> {
        let current = self.current();
        // Older server/helper only supports a single connection.
        current.all.as_ref()?;
        let mut free: Vec<(Option<String>, SharedString)> = self
            .choices(cx)
            .into_iter()
            .filter_map(|((id, name), taken)| (!taken).then_some((id, name)))
            .collect();
        // When nothing at all is connected, only show projects here (the hero button handles default).
        if current.set_up().is_empty() {
            free.retain(|(id, _)| id.is_some());
        }
        if free.is_empty() {
            return None;
        }
        let has_default = current.set_up().iter().any(|(p, _)| p.is_none());
        let rows: Vec<Div> = free
            .into_iter()
            .map(|(id, name)| {
                let about: SharedString = match (&id, has_default) {
                    (None, _) => {
                        "Handles runs that don’t belong to a project with its own Slack.".into()
                    }
                    (Some(_), true) => {
                        "No dedicated Slack app yet. Connect one to start runs in this project \
                         and DM its conversation."
                            .into()
                    }
                    (Some(_), false) => {
                        "No Slack app connected yet. DMs and mentions will run in this project."
                            .into()
                    }
                };
                let button_id = SharedString::from(match &id {
                    Some(pid) => format!("connect-slack-{pid}"),
                    None => "connect-slack-default".to_owned(),
                });
                let target = id.clone();
                let connect = Button::new(button_id)
                    .small()
                    .outline()
                    .label("Connect…")
                    .accessibility_label(format!("Connect Slack for {name}"))
                    .disabled(self.busy)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.start_connect(target.clone(), View::Overview, window, cx)
                    }));
                let icon = match id {
                    Some(_) => Extra::Folder,
                    None => Extra::MessagesSquare,
                };
                settings::row()
                    .items_center()
                    .child(settings::lane(theme::icon(icon, cx)))
                    .child(settings::words(name, about, cx))
                    .child(connect)
            })
            .collect();
        let (heading, about) = match current.set_up().is_empty() {
            true => (
                "Or connect directly to a project",
                "A project’s own Slack app works on its workspaces and can route your DMs to its project conversation.",
            ),
            false => (
                "Not connected yet",
                "Connect a dedicated Slack app to any project, or add a default Slack for all other runs.",
            ),
        };
        Some(settings::section(heading, about, None, cx).child(settings::rows(rows, cx)))
    }

    /// Detail screen for a single connection (or an empty project/default detail opened directly).
    fn detail(&self, target: &Option<String>, said: Option<Div>, cx: &Cx) -> Div {
        let place = self.place();
        let title = self.scope_title(place, target.as_deref(), cx);
        let place_label = match place {
            Place::Here => "This Mac",
            Place::Cloud => "Cloud",
        };
        let back = Button::new("slack-back")
            .small()
            .ghost()
            .ml(px(-8.))
            .icon(theme::icon(IconName::ChevronLeft, cx))
            .label("All Slack connections")
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| this.back_to_overview(window, cx)));
        let status = self
            .current()
            .status
            .as_ref()
            .filter(|_| self.current().project == *target)
            .or_else(|| self.current().status_for(target));
        let (state_chip, body) = match status {
            None => (
                None,
                v_flex()
                    .gap(px(12.))
                    .children(said)
                    .child(theme::note(cx).child("Checking Slack status…")),
            ),
            Some(status) => match &status.config {
                Some(config) => {
                    let (color, label) =
                        self.connection_state(place, target.as_deref(), status, cx);
                    let chip = h_flex()
                        .flex_none()
                        .gap(px(6.))
                        .child(theme::dot(color))
                        .child(theme::note(cx).child(label));
                    (Some(chip), self.connected(status, config, said, cx))
                }
                None => (None, self.unconnected_detail(target.as_deref(), said, cx)),
            },
        };
        let subtitle = match target {
            Some(_) => format!("Project Slack · {place_label}"),
            None => format!("Default Slack · {place_label}"),
        };
        let open_project = target.as_ref().map(|project_id| {
            let project_id = project_id.clone();
            Button::new("slack-open-project")
                .small()
                .ghost()
                .text_color(cx.theme().muted_foreground)
                .icon(theme::icon(Extra::Folder, cx))
                .label("Open project")
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_project_page(place, &project_id, window, cx);
                }))
        });
        let header = v_flex()
            .gap(px(8.))
            .child(
                h_flex()
                    .justify_between()
                    .gap(px(8.))
                    .child(back)
                    .children(open_project),
            )
            .child(
                v_flex()
                    .gap(px(2.))
                    .child(
                        h_flex()
                            .gap(px(12.))
                            .justify_between()
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(20.))
                                    .line_height(px(28.))
                                    .font_semibold()
                                    .child(title),
                            )
                            .children(state_chip),
                    )
                    .child(theme::note(cx).line_height(px(18.)).child(subtitle)),
            );
        settings::column()
            .pb(px(40.))
            .gap(px(24.))
            .child(header)
            .child(body)
    }

    fn unconnected_detail(&self, project: Option<&str>, said: Option<Div>, cx: &Cx) -> Div {
        let place = self.place();
        let target = project.map(str::to_owned);
        let about: SharedString = match project {
            Some(id) => {
                let name = self.project_named(place, id, cx).title();
                format!(
                    "“{name}” doesn’t have a Slack app of its own yet. Connect one to start runs \
                     in this project from Slack and route your DMs to its project conversation."
                )
                .into()
            }
            None => "Create a Slack app from a pre-filled link and paste its two tokens here. No \
                     public address or repository is required."
                .into(),
        };
        let connect = Button::new("setup-slack")
            .small()
            .primary()
            .label(match project {
                Some(_) => "Connect a new Slack app…",
                None => "Connect Slack…",
            })
            .disabled(self.busy)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.start_connect(target.clone(), View::Detail(target.clone()), window, cx)
            }));

        // If connecting for a project and there are existing connections at this place,
        // let the user reassign an existing one straight from here too.
        let move_existing = project.and_then(|project_id| {
            let existing: Vec<(Option<String>, SharedString, String)> = self
                .current()
                .set_up()
                .into_iter()
                .filter(|(p, s)| p.as_deref() != Some(project_id) && !s.managed)
                .map(|(p, s)| {
                    let label = self.scope_title(place, p.as_deref(), cx);
                    let ws = if s.workspace.is_empty() {
                        s.config
                            .as_ref()
                            .map(|c| c.team.clone())
                            .unwrap_or_default()
                    } else {
                        s.workspace.clone()
                    };
                    ((*p).clone(), label, ws)
                })
                .collect();
            if existing.is_empty() {
                return None;
            }
            let to = project_id.to_owned();
            let rows = existing
                .into_iter()
                .enumerate()
                .map(|(at, (from, name, ws))| {
                    let about = if ws.is_empty() {
                        "Move this existing Slack app to this project instead.".to_owned()
                    } else {
                        format!("Workspace: {ws}. Move this app here instead.")
                    };
                    let to = to.clone();
                    let use_btn = Button::new(("reuse-slack", at))
                        .small()
                        .outline()
                        .label("Move here…")
                        .disabled(self.busy)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.show_project(
                                super::OpenSlack::Move {
                                    place,
                                    from: from.clone(),
                                    to: to.clone(),
                                },
                                window,
                                cx,
                            );
                        }));
                    settings::row()
                        .items_center()
                        .child(settings::words(name, about, cx))
                        .child(use_btn)
                });
            Some(
                settings::section(
                    "Or move an existing Slack app here",
                    "Each Slack app serves one target at a time. You can reassign an existing one \
                     instead of creating a new app in Slack.",
                    None,
                    cx,
                )
                .child(settings::rows(rows, cx)),
            )
        });

        let first = theme::card(cx)
            .p(px(16.))
            .gap(px(12.))
            .items_start()
            .child(words(about))
            .child(connect);
        v_flex()
            .gap(px(28.))
            .children(said)
            .child(first)
            .children(move_existing)
            .child(example(cx))
    }

    fn connected(&self, status: &Status, config: &Config, said: Option<Div>, cx: &Cx) -> Div {
        if let Some(form) = &self.personal {
            return form.render(status, self.place(), said, cx);
        }
        let theme = cx.theme();
        let remark = |color: Hsla, text: SharedString| {
            settings::row()
                .child(settings::lane(theme::dot(color)))
                .child(words(text).flex_1().min_w_0())
        };
        let archived = self.project(cx).filter(|project| project.archived);
        let trouble = if let Some(project) = archived {
            let text = format!(
                "“{}” is archived, so its Slack is paused. Restore the project to use it.",
                project.title()
            );
            Some(remark(theme.muted_foreground, text.into()))
        } else if status.needs_tokens {
            Some(remark(
                theme.warning,
                "This Mac can’t read the saved Slack tokens. Disconnect Slack, then connect it \
                 again. Disconnecting drops waiting requests but keeps your runs."
                    .into(),
            ))
        } else if !status.connected {
            Some(remark(
                theme.muted_foreground,
                "This takes a few seconds. If it goes on, check the connection to see why.".into(),
            ))
        } else {
            None
        };
        let managed = status.managed.then(|| {
            remark(
                theme.muted_foreground,
                "Your server’s deployment manages this connection. Change it there.".into(),
            )
        });
        let facts = self.facts(status, config, cx);
        let rows = trouble.into_iter().chain(managed).chain(facts);
        let actions = match self.confirming.as_ref().filter(|_| !status.managed) {
            Some(Asking::Disconnect) => self.disconnecting(status.version, cx),
            Some(Asking::Move(to)) => self.moving(to, status.version, cx),
            None => self.actions(status, config, cx),
        };
        let personal = !status.managed && !status.needs_tokens;
        v_flex()
            .gap(px(28.))
            .child(
                v_flex()
                    .gap(px(12.))
                    .child(settings::rows(rows, cx))
                    .child(actions)
                    .children(said),
            )
            .children(personal.then(|| self.personal_access(status, cx)))
    }

    fn actions(&self, status: &Status, config: &Config, cx: &Cx) -> Div {
        let slack = (!status.app_id.is_empty()).then(|| {
            let url = format!(
                "https://slack.com/app_redirect?app={}&team={}",
                status.app_id, config.team
            );
            Button::new("open-slack")
                .small()
                .primary()
                .label("Open in Slack")
                .on_click(move |_, _, cx| cx.open_url(&url))
        });
        let edit = (!status.managed && !status.needs_tokens).then(|| {
            Button::new("setup-slack")
                .small()
                .outline()
                .label("Edit settings…")
                .disabled(self.busy)
                .on_click(cx.listener(|this, _, window, cx| this.edit(window, cx)))
        });
        let test = Button::new("test-slack")
            .small()
            .outline()
            .label(if self.busy {
                "Checking…"
            } else {
                "Check connection"
            })
            .disabled(self.busy || status.needs_tokens)
            .on_click(cx.listener(|this, _, window, cx| this.test(window, cx)));
        let disconnect = (!status.managed).then(|| {
            Button::new("ask-disconnect-slack")
                .small()
                .ghost()
                // So that its text ends where the card over it does.
                .mr(px(-8.))
                .text_color(cx.theme().muted_foreground)
                .label("Disconnect…")
                .disabled(self.busy)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.confirming = Some(Asking::Disconnect);
                    this.note = None;
                    cx.notify();
                }))
        });
        let elsewhere = (!status.managed).then(|| self.use_for(cx)).flatten();
        h_flex()
            .flex_wrap()
            .gap(px(8.))
            .children(slack)
            .children(edit)
            .child(test)
            .children(elsewhere)
            .child(div().flex_1())
            .children(disconnect)
    }

    fn disconnecting(&self, version: i64, cx: &Cx) -> Div {
        let yes = Button::new("disconnect-slack")
            .small()
            .danger()
            .label("Disconnect Slack")
            .disabled(self.busy)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.work(window, cx, move |target| async move {
                    target.disconnect(version).await.map(Reply::Changed)
                });
            }));
        let no = Button::new("keep-slack")
            .small()
            .ghost()
            .label("Cancel")
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, _, cx| {
                this.confirming = None;
                cx.notify();
            }));
        theme::card(cx)
            .p(px(14.))
            .gap(px(12.))
            .border_color(cx.theme().danger.opacity(0.4))
            .bg(cx.theme().danger.opacity(0.05))
            .child(words(
                "Disconnect Slack and forget its tokens and waiting requests? Runs go on, and the \
                 app stays in your workspace until you remove it there.",
            ))
            .child(h_flex().gap(px(8.)).child(yes).child(no))
    }

    /// What it is set to, a row for each setting.
    fn facts(&self, status: &Status, config: &Config, cx: &App) -> Vec<Div> {
        let place = self.place();
        let or = |name: &String, id: &String| if name.is_empty() { id } else { name }.clone();
        let plain = |value: String| vec![(value, String::new())];
        let many = config.repos.len() > 1;
        let repos = config.repos.iter().enumerate().map(|(at, repo)| {
            let own = config.channel_repos.iter().filter(|(_, own)| *own == repo);
            let own: Vec<_> = own
                .map(|(id, _)| channel_name(id, &status.channels))
                .collect();
            let about = match at {
                _ if !many => String::new(),
                0 => "Used by default".into(),
                _ if own.is_empty() => String::new(),
                _ => format!("Used in {}", own.join(", ")),
            };
            (repo.clone(), about)
        });
        let repos: Vec<_> = repos.collect();
        let start = match config.branch.as_str() {
            _ if repos.is_empty() => "Start in an empty folder".into(),
            // Each of a project's repositories has its own.
            "" => "Start from the branches chosen in the project".into(),
            "HEAD" if place == Place::Here => "Start from your current commit".into(),
            branch => format!("Start from {branch}"),
        };
        let model = self.model_name(place, &config.model, config.effort.as_deref(), cx);
        let channels = config.channels.iter();
        let channels = channels.map(|id| channel_name(id, &status.channels));
        let answers: Vec<_> = std::iter::once("Your DMs".into()).chain(channels).collect();
        let posted = match (config.channels.is_empty(), config.direct) {
            (true, _) => "",
            (_, true) => "Posted directly in channels",
            (_, false) => "You review answers in channels before they are posted",
        };
        let teammates = match config.commanders.len() {
            0 => None,
            1 => Some("1 person can ask for work".to_owned()),
            n => Some(format!("{n} people can ask for work")),
        };
        let repositories = match place {
            Place::Here => "Folders",
            Place::Cloud => "Repositories",
        };
        let workspace = plain(or(&status.workspace, &config.team));
        let owner = plain(or(&status.owner_name, &config.owner));
        let answers = vec![(answers.join(", "), posted.to_owned())];
        let drafts = plain("It asks you privately about DMs and @mentions".into());
        let room = plain("Go to the project conversation".into());
        [
            Some(("Workspace", workspace)),
            Some(("Owner", owner)),
            (!repos.is_empty()).then_some((repositories, repos)),
            Some(("Answers in", answers)),
            config.conversation.then_some(("Your DMs", room)),
            teammates.map(|who| ("Teammates", plain(who))),
            config.draft_runs.then_some(("Draft runs", drafts)),
            Some(("New runs", plain(format!("{start} with {model}")))),
        ]
        .into_iter()
        .flatten()
        .map(|(name, values)| fact(name, values, cx))
        .collect()
    }

    /// What came of the last thing that was asked for, or what is wrong.
    fn said(&self, cx: &Cx) -> Option<Div> {
        let current = self.current();
        let problem = self.problem.as_ref().or(current.error.as_ref());
        let Some(why) = problem.filter(|_| self.available()) else {
            let note = self.note.clone()?;
            return Some(words(note).text_color(cx.theme().muted_foreground));
        };
        let again = Button::new("refresh-slack")
            .small()
            .outline()
            .label("Refresh")
            .disabled(self.busy || current.reading.is_some() || self.confirming.is_some())
            .on_click(cx.listener(|this, _, window, cx| this.load(window, cx)));
        Some(
            h_flex()
                .gap(px(12.))
                .child(
                    words(why.clone())
                        .flex_1()
                        .min_w_0()
                        .text_color(cx.theme().danger),
                )
                // There is nothing to read again about a form that is open.
                .children(self.personal.is_none().then_some(again)),
        )
    }
}

/// A thread as it looks in Slack, with the labels the app uses there.
fn example(cx: &App) -> Div {
    let theme = cx.theme();
    let person = theme::tile(cx)
        .size(px(26.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary)
        .text_size(theme::SMALL)
        .font_medium()
        .text_color(theme.muted_foreground)
        .child("A");
    let app = div().flex_none().child(theme::logo(px(26.)));
    let message = |picture: Div, name: &'static str, said: Div| {
        h_flex().items_start().gap(px(12.)).child(picture).child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(2.))
                .child(words(name).font_semibold())
                .child(said),
        )
    };
    let step = |what: &'static str| {
        h_flex()
            .gap(px(8.))
            .child(theme::icon(IconName::Check, cx).text_color(theme.success))
            .child(theme::note(cx).line_height(px(17.)).child(what))
    };
    let button = |label: &'static str| {
        div()
            .px(px(8.))
            .py(px(2.))
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.input)
            .text_size(theme::SMALL)
            .line_height(px(17.))
            .child(label)
    };
    let steps = v_flex()
        .gap(px(4.))
        .child(step("Find the failing sign-in test"))
        .child(step("Wait for the session before the redirect"))
        .child(step("Run the tests"));
    let answer = v_flex()
        .gap(px(8.))
        .child(steps)
        .child(words(
            "The redirect ran before the session was saved. It waits now, and all tests pass.",
        ))
        .child(
            h_flex()
                .gap(px(8.))
                .flex_wrap()
                .child(button("Review changes"))
                .child(button("Follow up"))
                .child(button("Run tests"))
                .child(button("Draft PR")),
        );
    let thread = theme::card(cx)
        .p(px(16.))
        .gap(px(16.))
        .child(message(
            person,
            "Alex",
            words("The sign-in test fails now and then. Can you fix it?"),
        ))
        .child(message(app, "gratefulagents", answer));
    v_flex()
        .gap(px(8.))
        .child(theme::label("How it looks in Slack", cx))
        .child(thread)
}

impl Render for Integrations {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(editor) = &self.editor {
            return editor.render(self, cx);
        }
        let mut said = self.said(cx);
        if let View::Detail(target) = &self.view
            && self.selected.is_some()
            && self.available()
        {
            let parts = self.detail(target, said.take(), cx);
            return settings::scroll("integrations-scroll", &self.scroll, parts);
        }
        // Only offer the top-right add button when there are multiple free targets, or
        // when the unassigned list below is unavailable (older server). Otherwise the
        // "Not connected yet" rows below already give a direct Connect… button.
        let free_count = self
            .choices(cx)
            .into_iter()
            .filter(|(_, taken)| !taken)
            .count();
        let add = (!self.current().set_up().is_empty() && free_count > 1)
            .then(|| self.add_connection(false, cx))
            .flatten();
        let details = match &self.current().status {
            // Until the first answer it isn't known which place to show.
            _ if self.selected.is_none() => Some(theme::note(cx).child("Checking Slack…")),
            _ if !self.available() => Some(self.no_cloud(cx)),
            None => Some(theme::note(cx).child("Checking Slack…")),
            Some(_) => Some(self.overview(said.take(), cx)),
        };
        let parts = settings::column()
            .pb(px(40.))
            .gap(px(24.))
            .child(settings::title(
                "Slack",
                "Start and review runs from Slack, or give individual projects their own Slack app.",
                add,
                cx,
            ))
            .child(self.places(cx))
            .children(said)
            .children(details);
        settings::scroll("integrations-scroll", &self.scroll, parts)
    }
}

pub(super) fn words(text: impl Into<SharedString>) -> Div {
    div().text_sm().line_height(px(20.)).child(text.into())
}

/// One setting and what it is, a line for each value and what to know of it.
fn fact(name: &'static str, values: Vec<(String, String)>, cx: &App) -> Div {
    let values = values.into_iter().map(|(value, about)| {
        let about = Some(about).filter(|about| !about.is_empty());
        h_flex()
            .flex_wrap()
            .gap_x(px(8.))
            .child(div().min_w_0().child(value))
            .children(about.map(|about| theme::note(cx).child(about)))
    });
    settings::row()
        .items_start()
        .py(px(8.))
        .text_sm()
        .line_height(px(20.))
        .child(
            div()
                .w(px(96.))
                .flex_none()
                .text_color(cx.theme().muted_foreground)
                .child(name),
        )
        .child(v_flex().flex_1().min_w_0().children(values))
}

/// The names Slack gave last time, or else the IDs.
fn channel_name(id: &str, channels: &[Channel]) -> String {
    let known = channels.iter().find(|channel| channel.id == id);
    known.map_or_else(|| id.into(), |channel| format!("#{}", channel.name))
}
