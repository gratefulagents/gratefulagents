//! Which project (or default runs) a Slack connection serves, opening one,
//! starting setup for a target, and reassigning an existing connection.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, IconName, Sizable as _, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::project::Listing;

use super::page::words;
use super::{Asking, Integrations, OpenSlack, Reply, View};
use crate::runs::Place;
use crate::theme;

type Cx<'a> = Context<'a, Integrations>;
/// A project to choose, or none for all other runs, and what it is called.
pub(super) type Choice = (Option<String>, SharedString);

impl Integrations {
    pub(super) fn projects(&self, place: Place, cx: &App) -> Vec<Listing> {
        let main = self.main.upgrade();
        main.map_or_else(Vec::new, |main| main.read(cx).projects.at(place).to_vec())
    }

    /// Bring the main window forward and open `project_id`'s page.
    pub(super) fn open_project_page(
        &self,
        place: Place,
        project_id: &str,
        _window: &mut Window,
        cx: &mut Cx,
    ) {
        let Some(main) = self.main.upgrade() else {
            return;
        };
        let listing = self.project_named(place, project_id, cx);
        let home = main.read(cx).settings_home();
        let Some(home) = home else {
            return;
        };
        home.update(cx, |_, window, cx| {
            window.activate_window();
            main.update(cx, |app, cx| {
                app.show_named_project(place, &listing, window, cx);
            });
        })
        .ok();
    }

    pub(super) fn archived(&self, place: Place, cx: &App) -> Vec<String> {
        let mut projects = self.projects(place, cx);
        projects.retain(|project| project.archived);
        projects.into_iter().map(|project| project.id).collect()
    }

    /// The project whose own Slack is shown.
    pub(super) fn project(&self, cx: &App) -> Option<Listing> {
        let id = self.current().project.clone()?;
        Some(self.project_named(self.place(), &id, cx))
    }

    /// Find a project by ID at `place`, falling back to its ID if unread.
    pub(super) fn project_named(&self, place: Place, id: &str, cx: &App) -> Listing {
        let mut known = self.projects(place, cx).into_iter();
        let unread = || Listing {
            id: id.to_owned(),
            ..Listing::default()
        };
        known
            .find(|project| project.id == id)
            .unwrap_or_else(unread)
    }

    /// Label for a connection target (`None` = default Slack, `Some(id)` = project title).
    pub(super) fn scope_title(
        &self,
        place: Place,
        project: Option<&str>,
        cx: &App,
    ) -> SharedString {
        match project {
            Some(id) => self.project_named(place, id, cx).title().into(),
            None => {
                let snapshot = match place {
                    Place::Here => &self.mac,
                    Place::Cloud => &self.cloud,
                };
                let has_project = snapshot.set_up().iter().any(|(p, _)| p.is_some());
                match has_project {
                    true => "All other runs".into(),
                    false => "Default (all runs)".into(),
                }
            }
        }
    }

    /// Open the detail view for `project` (or `None` for the default Slack).
    pub(super) fn open_detail(
        &mut self,
        project: Option<String>,
        window: &mut Window,
        cx: &mut Cx,
    ) {
        if self.busy {
            return;
        }
        self.reset();
        self.view = View::Detail(project.clone());
        let place = self.place();
        let snapshot = self.snapshot(place);
        if snapshot.project != project {
            let known = snapshot.status_for(&project).cloned();
            snapshot.status = known;
            snapshot.project = project;
            snapshot.reading = None;
        }
        self.load(window, cx);
        cx.notify();
    }

    /// Start connecting a new Slack app for `project` (or `None` for default).
    pub(super) fn start_connect(
        &mut self,
        project: Option<String>,
        return_view: View,
        window: &mut Window,
        cx: &mut Cx,
    ) {
        if self.busy || !self.available() {
            return;
        }
        self.reset();
        let place = self.place();
        let known = self.snapshot(place).status_for(&project).cloned();
        let snapshot = self.snapshot(place);
        if snapshot.project != project {
            snapshot.project = project.clone();
            snapshot.status = known.clone();
            snapshot.reading = None;
        }
        self.view = return_view.clone();
        // If we already know it's unconnected (e.g. from the full list), open immediately;
        // otherwise wait for the targeted status read so we carry the latest version.
        let ready = self
            .current()
            .status
            .as_ref()
            .filter(|s| s.config.is_none() && !s.managed)
            .is_some();
        if ready {
            self.open_editor(return_view, window, cx);
        } else {
            self.return_view = Some(return_view);
            self.pending_connect = Some((place, project));
            self.load(window, cx);
            cx.notify();
        }
    }

    /// From the project's own page. What is half filled in stays open.
    pub(crate) fn show_project(&mut self, action: OpenSlack, window: &mut Window, cx: &mut Cx) {
        if self.busy || self.editor.is_some() || self.personal.is_some() {
            return;
        }
        match action {
            OpenSlack::Show(place, project) => {
                self.selected = Some(place);
                self.open_detail(Some(project), window, cx);
            }
            OpenSlack::Connect(place, project) => {
                self.selected = Some(place);
                self.start_connect(
                    Some(project.clone()),
                    View::Detail(Some(project)),
                    window,
                    cx,
                );
            }
            OpenSlack::Move { place, from, to } => {
                self.selected = Some(place);
                self.reset();
                self.view = View::Detail(from.clone());
                let known = self.snapshot(place).status_for(&from).cloned();
                let snapshot = self.snapshot(place);
                if snapshot.project != from {
                    snapshot.project = from.clone();
                    snapshot.status = known;
                    snapshot.reading = None;
                }
                let ready = self
                    .current()
                    .status
                    .as_ref()
                    .is_some_and(|s| s.config.is_some() && !s.managed);
                if ready {
                    self.confirming = Some(Asking::Move(Some(to)));
                    cx.notify();
                } else {
                    self.pending_move = Some((place, from, Some(to)));
                    self.load(window, cx);
                    cx.notify();
                }
            }
        }
    }

    /// What the connections there can be for, with those they are for now.
    pub(super) fn choices(&self, cx: &App) -> Vec<(Choice, bool)> {
        let current = self.current();
        let set_up = current.set_up();
        let taken = |id: Option<&str>| set_up.iter().any(|(p, _)| p.as_deref() == id);
        let all = self.scope_title(self.place(), None, cx);
        let projects = self.projects(self.place(), cx).into_iter();
        let projects = projects.filter_map(|project| {
            let taken = taken(Some(&project.id));
            let shown = taken || !project.archived || current.project.as_ref() == Some(&project.id);
            let name = project.title().into();
            shown.then_some(((Some(project.id), name), taken))
        });
        let all = ((None, all), taken(None));
        std::iter::once(all).chain(projects).collect()
    }

    /// What else the one shown can be used for.
    pub(super) fn use_for(&self, cx: &Cx) -> Option<impl IntoElement + use<>> {
        let current = self.current();
        current.all.as_ref()?;
        let mut free = self.choices(cx);
        free.retain(|((id, _), taken)| !taken && *id != current.project);
        if free.is_empty() {
            return None;
        }
        let this = cx.weak_entity();
        let menu = move |menu: PopupMenu, _: &mut Window, _: &mut Context<PopupMenu>| {
            free.iter().fold(menu.scrollable(true), |menu, choice| {
                let ((id, name), _) = choice.clone();
                let this = this.clone();
                menu.item(PopupMenuItem::new(name).on_click(move |_, _, cx| {
                    let id = id.clone();
                    this.update(cx, |this, cx| {
                        this.confirming = Some(Asking::Move(id));
                        this.note = None;
                        cx.notify();
                    })
                    .ok();
                }))
            })
        };
        let button = Button::new("move-slack")
            .small()
            .outline()
            .label("Reassign…")
            .accessibility_label("Reassign this Slack connection to another project")
            .dropdown_caret(true)
            .disabled(self.busy)
            .dropdown_menu(menu);
        Some(button)
    }

    /// Button on Overview to add a new Slack connection for a project or default runs.
    pub(super) fn add_connection(&self, primary: bool, cx: &Cx) -> Option<AnyElement> {
        if !self.available() {
            return None;
        }
        let current = self.current();
        // Older server/helper with only a single connection.
        let multi = current.all.is_some();
        let mut free = self.choices(cx);
        free.retain(|((_, _), taken)| !taken);
        if !multi {
            if !current.set_up().is_empty() {
                return None;
            }
            let button = Button::new("setup-slack")
                .small()
                .map(|b| if primary { b.primary() } else { b.outline() })
                .label("Connect Slack…")
                .disabled(self.busy)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.start_connect(None, View::Overview, window, cx)
                }));
            return Some(button.into_any_element());
        }
        if free.is_empty() {
            return None;
        }
        if free.len() == 1 {
            let ((id, name), _) = free.remove(0);
            let label: SharedString = match &id {
                Some(_) => format!("Connect for “{name}”…").into(),
                None if current.set_up().is_empty() => "Connect Slack…".into(),
                None => "Connect default Slack…".into(),
            };
            let button = Button::new("setup-slack")
                .small()
                .map(|b| if primary { b.primary() } else { b.outline() })
                .label(label)
                .disabled(self.busy)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.start_connect(id.clone(), View::Overview, window, cx)
                }));
            return Some(button.into_any_element());
        }
        let this = cx.weak_entity();
        let menu = move |menu: PopupMenu, _: &mut Window, _: &mut Context<PopupMenu>| {
            free.iter().fold(menu.scrollable(true), |menu, choice| {
                let ((id, name), _) = choice.clone();
                let this = this.clone();
                menu.item(PopupMenuItem::new(name).on_click(move |_, window, cx| {
                    let id = id.clone();
                    this.update(cx, |this, cx| {
                        this.start_connect(id, View::Overview, window, cx);
                    })
                    .ok();
                }))
            })
        };
        let label = match current.set_up().is_empty() {
            true => "Connect Slack…",
            false => "Add connection",
        };
        let button = Button::new("setup-slack")
            .small()
            .map(|b| if primary { b.primary() } else { b.outline() })
            .icon(theme::icon(IconName::Plus, cx))
            .label(label)
            .dropdown_caret(true)
            .disabled(self.busy)
            .dropdown_menu_with_anchor(Anchor::TopRight, menu);
        Some(button.into_any_element())
    }

    pub(super) fn moving(&self, to: &Option<String>, version: i64, cx: &Cx) -> Div {
        let mut projects = self.projects(self.place(), cx).into_iter();
        let next = to.as_ref().and_then(|id| projects.find(|p| p.id == *id));
        let next = next.map(|project| project.title());
        let before = self.project(cx).map(|project| project.title());
        let about = match (&before, &next) {
            (None, Some(next)) => {
                let what = match self.place() {
                    Place::Here => "Folders",
                    Place::Cloud => "Repositories",
                };
                format!(
                    "Reassign this Slack app to “{next}”? {what} it currently works on will join the project (unless they belong to another project). Threads about other projects will stop here, and you can connect another Slack for all other runs."
                )
            }
            (Some(before), Some(next)) => format!(
                "Reassign this Slack app from “{before}” to “{next}”? Threads about “{before}” will stop here, while its runs stay in gratefulagents."
            ),
            (before, _) => format!(
                "Use this Slack app as the default for all other runs instead? Threads with the project conversation of “{}” will stop here, while the conversation stays in gratefulagents.",
                before.as_deref().unwrap_or("the project")
            ),
        };
        let label = match next {
            Some(next) => format!("Reassign to “{next}”"),
            None => "Use for all other runs".into(),
        };
        let to = to.clone();
        let agree = Button::new("confirm-move-slack")
            .small()
            .primary()
            .label(label)
            .disabled(self.busy)
            .on_click(cx.listener(move |this, _, window, cx| {
                let to = to.clone();
                this.work(window, cx, move |target| async move {
                    let status = target.use_for(to.clone(), version).await?;
                    Ok(Reply::Moved(to, status))
                });
            }));
        let cancel = Button::new("keep-slack-here")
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
            .border_color(cx.theme().warning.opacity(0.4))
            .bg(cx.theme().warning.opacity(0.05))
            .child(words(about))
            .child(h_flex().gap(px(8.)).child(agree).child(cancel))
    }
}
