//! What can be done with a project as a whole: start a run that needs none of
//! its files, put it away, and delete it.

use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _, h_flex,
};
use gpui_kit::*;
use runner_core::project::{Listing, Organize, Project};

use super::{Main, Page};
use crate::runs::Place;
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
    pub(super) fn slack(&self, id: &str, cx: &Context<Self>) -> Div {
        let (place, id) = (self.store.place, id.to_owned());
        let open = Button::new("project-slack")
            .small()
            .outline()
            .label("Slack settings…")
            .accessibility_label(format!("Slack settings of {}", self.name))
            .on_click(cx.listener(move |this, _, window, cx| {
                let id = id.clone();
                this.main
                    .update(cx, |main, cx| main.slack_settings(place, id, window, cx))
                    .ok();
            }));
        settings::section(
            "Slack",
            "The project can have a Slack app of its own, also in another workspace. DMs and \
             mentions there start runs in the project or reach its conversation.",
            Some(open),
            cx,
        )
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
        let delete = Button::new("delete-project")
            .small()
            .ghost()
            .label("Delete…")
            .text_color(cx.theme().danger)
            .accessibility_label(format!("Delete {}", self.name))
            .tooltip(match runs {
                0 => "Delete the project and its conversation",
                _ => "Only a project without runs can be deleted",
            })
            .disabled(self.busy || runs > 0)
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
