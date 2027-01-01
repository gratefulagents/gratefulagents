//! What a Slack is for. One is for all runs, until a project gets its own. One
//! that is set up can go from one to the other, with its app and threads.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::{Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::*;
use runner_core::project::Listing;

use super::page::words;
use super::{Asking, Integrations, Reply};
use crate::runs::Place;
use crate::settings;

type Cx<'a> = Context<'a, Integrations>;
/// A project to choose, or none for all other runs, and what it is called.
type Choice = (Option<String>, SharedString);

impl Integrations {
    fn projects(&self, place: Place, cx: &App) -> Vec<Listing> {
        let main = self.main.upgrade();
        main.map_or_else(Vec::new, |main| main.read(cx).projects.at(place).to_vec())
    }

    pub(super) fn archived(&self, place: Place, cx: &App) -> Vec<String> {
        let mut projects = self.projects(place, cx);
        projects.retain(|project| project.archived);
        projects.into_iter().map(|project| project.id).collect()
    }

    /// The project whose own Slack is shown.
    pub(super) fn project(&self, cx: &App) -> Option<Listing> {
        let id = self.current().project.clone()?;
        let mut known = self.projects(self.place(), cx).into_iter();
        let unread = || Listing {
            id: id.clone(),
            ..Listing::default()
        };
        Some(
            known
                .find(|project| project.id == id)
                .unwrap_or_else(unread),
        )
    }

    /// If only projects have one there, show one of those first.
    pub(super) fn choose_set_up(&mut self, place: Place) {
        let snapshot = self.snapshot(place);
        let first = snapshot
            .set_up()
            .first()
            .map(|(p, s)| ((*p).clone(), (*s).clone()));
        if let Some((project, status)) = first
            && snapshot.status.as_ref().is_none_or(|s| s.config.is_none())
        {
            snapshot.project = project;
            snapshot.status = Some(status);
        }
    }

    fn choose_project(&mut self, project: Option<String>, window: &mut Window, cx: &mut Cx) {
        if self.busy || self.current().project == project {
            return;
        }
        self.reset();
        let place = self.place();
        let snapshot = self.snapshot(place);
        let known = snapshot.set_up().into_iter().find(|(p, _)| **p == project);
        snapshot.status = known.map(|(_, status)| status.clone());
        snapshot.project = project;
        snapshot.reading = None;
        self.load(window, cx);
        cx.notify();
    }

    /// From the project's own page. What is half filled in stays open.
    pub(crate) fn show_project(
        &mut self,
        place: Place,
        project: String,
        window: &mut Window,
        cx: &mut Cx,
    ) {
        if !self.busy && self.editor.is_none() && self.personal.is_none() {
            self.selected = Some(place);
            self.choose_project(Some(project), window, cx);
        }
    }

    /// What the connections there can be for, with those they are for now.
    fn choices(&self, cx: &App) -> Vec<(Choice, bool)> {
        let current = self.current();
        let set_up = current.set_up();
        let taken = |id: Option<&str>| set_up.iter().any(|(p, _)| p.as_deref() == id);
        let own = set_up.iter().any(|(project, _)| project.is_some()) || current.project.is_some();
        let all = match own {
            true => "All other runs",
            false => "All runs",
        };
        let projects = self.projects(self.place(), cx).into_iter();
        let projects = projects.filter_map(|project| {
            let taken = taken(Some(&project.id));
            let shown = taken || !project.archived || current.project.as_ref() == Some(&project.id);
            let name = project.title().into();
            shown.then_some(((Some(project.id), name), taken))
        });
        let all = ((None, all.into()), taken(None));
        std::iter::once(all).chain(projects).collect()
    }

    pub(super) fn scope(&self, cx: &Cx) -> Option<Div> {
        let current = self.current();
        let choices = self.choices(cx);
        // An older server or background process has one for all runs.
        if current.all.is_none() || choices.len() < 2 || !self.available() {
            return None;
        }
        let now = current.project.clone();
        let name = choices.iter().find(|((id, _), _)| *id == now);
        let name = name.map_or_else(|| "Project".into(), |((_, name), _)| name.clone());
        let this = cx.weak_entity();
        let button = Button::new("slack-project")
            .small()
            .outline()
            .label(name.clone())
            .accessibility_label(format!("Slack for: {name}"))
            .dropdown_caret(true)
            .disabled(self.busy)
            .dropdown_menu(move |menu, _, _| {
                choices.iter().fold(menu.scrollable(true), |menu, choice| {
                    let ((id, name), taken) = choice.clone();
                    let label = match taken {
                        true => format!("{name} · set up").into(),
                        false => name,
                    };
                    let (this, checked) = (this.clone(), id == now);
                    let item = PopupMenuItem::new(label).checked(checked);
                    menu.item(item.on_click(move |_, window, cx| {
                        let id = id.clone();
                        this.update(cx, |this, cx| this.choose_project(id, window, cx))
                            .ok();
                    }))
                })
            });
        let about = match &current.project {
            Some(_) => {
                "A project can have a Slack app of its own, also in another workspace. Runs from it are in the project."
            }
            None => "Used by every run whose project doesn’t have its own Slack.",
        };
        let row = settings::row()
            .child(settings::words("Use it for", about, cx))
            .child(settings::buttons().child(button));
        Some(settings::rows([row], cx))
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
            .label("Use it for…")
            .dropdown_caret(true)
            .disabled(self.busy)
            .dropdown_menu(menu);
        Some(button)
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
                    "Use this Slack only for “{next}”? {what} it works on join the project, unless they are in another one. Threads about other projects stop here. You can then connect another Slack for all other runs."
                )
            }
            (Some(before), Some(next)) => format!(
                "Use this Slack for “{next}” instead of “{before}”? Threads about “{before}” stop here. Its runs go on in gratefulagents."
            ),
            (before, _) => format!(
                "Use this Slack for all other runs instead? Threads with the conversation of “{}” stop here. It goes on in gratefulagents.",
                before.as_deref().unwrap_or("the project")
            ),
        };
        let label = match next {
            Some(next) => format!("Use it for “{next}”"),
            None => "Use it for all other runs".into(),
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
        v_flex()
            .gap(px(12.))
            .child(words(about))
            .child(h_flex().gap(px(8.)).child(agree).child(cancel))
    }
}
