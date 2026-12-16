//! Managing runs: what each is called, the model it uses, and deleting it.

use std::cell::Cell;

use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, WindowExt as _, h_flex};
use gpui_kit::*;
use runner_core::chatgpt::ModelChoice;
use runner_core::setup::Defaults;
use service::Status;

use crate::app::{App, SignIn};
use crate::runs::{Listed, Place, RunId};
use crate::theme;

gpui_kit::actions!([RenameRun, DeleteRun]);

/// The models the user can choose from, as last read.
#[derive(Default)]
pub struct Models {
    list: Vec<ModelChoice>,
    /// Why they could not be read, if that failed last time.
    problem: Option<SharedString>,
    reading: Option<Task<()>>,
}

impl Models {
    /// What the user knows `model` by.
    fn name(&self, model: &str) -> SharedString {
        let known = self.list.iter().find(|choice| choice.id == model);
        known.map_or(model, |choice| &choice.name).to_owned().into()
    }
}

/// What can be done with a run, as the menus on it offer it.
pub fn run_menu(menu: PopupMenu, app: &WeakEntity<App>, run: &RunId) -> PopupMenu {
    let ask = |ask: fn(&mut App, RunId, &mut Window, &mut Context<App>)| {
        let (app, run) = (app.clone(), run.clone());
        move |_: &ClickEvent, window: &mut Window, cx: &mut gpui_kit::App| {
            app.update(cx, |this, cx| ask(this, run.clone(), window, cx))
                .ok();
        }
    };
    menu.item(PopupMenuItem::new("Rename…").on_click(ask(App::ask_name)))
        .item(
            PopupMenuItem::new("Delete…")
                .danger()
                .on_click(ask(App::ask_delete)),
        )
}

/// What is lost with `run`, and what is not.
fn what_goes(run: &Listed) -> String {
    let mut words = match run.id.place {
        Place::Here => format!(
            "“{}” and its conversation will be deleted for good. The files in {} stay as they are.",
            run.title, run.source
        ),
        Place::Cloud => format!(
            "“{}”, its conversation and its copy of the repository will be deleted for good. Work \
             that was not pushed is lost.",
            run.title
        ),
    };
    if run.status == Status::Running {
        words.push_str(" It is still at work, and will be stopped.");
    }
    words
}

impl App {
    /// Read which models there are to choose from.
    pub(crate) fn read_models(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.sign_in, SignIn::In) {
            return;
        }
        let service = self.runs.service().clone();
        let read = tokio::spawn(async move { service.models().await });
        self.models.reading = Some(cx.spawn(async move |this, cx| {
            let read = read.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                match read {
                    Ok(list) => {
                        this.models.list = list;
                        this.models.problem = None;
                    }
                    Err(error) => {
                        let problem = format!("The list is not here: {error:#}.");
                        this.models.problem = Some(problem.into());
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// The name of the model in use, if it is known not to see images.
    pub(crate) fn blind_model(&self, cx: &gpui_kit::App) -> Option<SharedString> {
        let now = match self.shown_run(cx) {
            Some(run) => &run.model,
            None => &*self.model,
        };
        let mut known = self.models.list.iter();
        let model = known.find(|choice| choice.id == *now && !choice.images)?;
        Some(model.name.clone().into())
    }

    /// The model in use, and the others to choose from: for the run that is
    /// shown, or for new ones.
    pub(crate) fn render_model(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let run = self.shown_run(cx);
        let now = match run {
            Some(run) => run.model.clone(),
            None if self.shown.is_none() => self.model.to_string(),
            // It is not listed yet.
            None => return None,
        };
        let about = match run.map(|run| run.status) {
            None => "For new runs",
            Some(Status::Running) => "For this run, after what it does now",
            Some(Status::Asking) => "For this run, once you answer",
            Some(_) => "For this run, from your next message",
        };
        let tooltip = match run {
            Some(_) => "The model this run uses",
            None => "The model new runs use",
        };
        let run = run.map(|run| run.id.clone());
        let name = self.models.name(&now);
        let app = cx.entity().downgrade();
        let mut choices = self.models.list.clone();
        if !choices.iter().any(|choice| choice.id == now) {
            let unlisted = ModelChoice {
                id: now.clone(),
                name: now.clone(),
                about: String::new(),
                images: true,
            };
            choices.insert(0, unlisted);
        }
        let problem = self.models.problem.clone();
        let button = Button::new("model")
            .ghost()
            .small()
            .text_color(cx.theme().muted_foreground)
            .label(name.clone())
            .accessibility_label(format!("Model: {name}"))
            .dropdown_caret(true)
            .tooltip(tooltip)
            .dropdown_menu_with_anchor(Anchor::BottomRight, move |menu, _, _| {
                let menu = menu
                    .accessibility_label("Model")
                    .min_w(px(280.))
                    .max_w(px(560.))
                    .scrollable(true)
                    .label(about);
                let menu = choices.iter().fold(menu, |menu, choice| {
                    let (app, run, id) = (app.clone(), run.clone(), choice.id.clone());
                    menu.item(model_item(choice).checked(choice.id == now).on_click(
                        move |_, _, cx| {
                            app.update(cx, |this, cx| {
                                this.choose_model(run.clone(), id.clone(), cx);
                            })
                            .ok();
                        },
                    ))
                });
                let Some(problem) = problem.clone() else {
                    return menu;
                };
                let app = app.clone();
                menu.separator()
                    .item(
                        PopupMenuItem::element(move |_, cx| {
                            theme::note(cx)
                                .max_w(px(300.))
                                .whitespace_normal()
                                .child(problem.clone())
                        })
                        .disabled(true),
                    )
                    .item(PopupMenuItem::new("Try again").on_click(move |_, _, cx| {
                        app.update(cx, |this, cx| this.read_models(cx)).ok();
                    }))
            });
        Some(div().flex_none().child(button).into_any_element())
    }

    /// Have the run, or new runs if there is none, use `model`.
    fn choose_model(&mut self, run: Option<RunId>, model: String, cx: &mut Context<Self>) {
        let runs = self.runs.clone();
        match run {
            Some(run) => self.start(async move { runs.set_model(&run, &model).await }, cx),
            None => {
                let chosen = Defaults { model: Some(model) };
                let saved = runs.service().set_defaults(&chosen);
                if self.done(saved, cx).is_some() {
                    self.read_model();
                }
            }
        }
    }

    /// Ask what the run should be called.
    pub(crate) fn ask_name(&mut self, run: RunId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(title) = self.title(&run) else {
            return;
        };
        let input = cx.new(|cx| InputState::new(window, cx).default_value(title));
        let app = cx.entity().downgrade();
        let first = Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if first.replace(false) {
                input.update(cx, |input, cx| {
                    input.focus(window, cx);
                    input.select_all(window, cx);
                });
            }
            let (app, run, typed) = (app.clone(), run.clone(), input.clone());
            dialog
                .title("Rename this run")
                .w(px(420.))
                .child(Input::new(&input).aria_label("Name"))
                .footer(
                    // Each as wide as its words, as when asking to delete.
                    DialogFooter::new()
                        .child(div().flex_none().child(
                            DialogClose::new().trigger(|button| button.outline().label("Cancel")),
                        ))
                        .child(
                            div().flex_none().child(
                                DialogAction::new()
                                    .child(Button::new("rename").primary().label("Rename")),
                            ),
                        ),
                )
                .on_ok(move |_, _, cx| {
                    let name = typed.read(cx).value().trim().to_owned();
                    if name.is_empty() {
                        return false;
                    }
                    let run = run.clone();
                    app.update(cx, |this, cx| {
                        let runs = this.runs.clone();
                        this.start(async move { runs.rename(&run, &name).await }, cx);
                    })
                    .ok();
                    true
                })
        });
    }

    /// Delete the run once the user confirms it.
    pub(crate) fn ask_delete(&mut self, run: RunId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(listed) = self.list.iter().find(|listed| listed.id == run) else {
            return;
        };
        let words = SharedString::from(what_goes(listed));
        let app = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let (app, run) = (app.clone(), run.clone());
            dialog
                .title("Delete this run?")
                .description(words.clone())
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .on_ok(move |_, _, cx| {
                    let run = run.clone();
                    app.update(cx, |this, cx| {
                        let runs = this.runs.clone();
                        this.start(async move { runs.delete(&run).await }, cx);
                    })
                    .ok();
                    true
                })
        });
    }

    fn title(&self, run: &RunId) -> Option<String> {
        let listed = self.list.iter().find(|listed| listed.id == *run);
        listed.map(|listed| listed.title.clone())
    }

    /// The menu beside the name of the run that is shown.
    pub(crate) fn render_run_menu(&self, run: &RunId, cx: &mut Context<Self>) -> AnyElement {
        let (app, run) = (cx.entity().downgrade(), run.clone());
        let button = Button::new("run-menu")
            .ghost()
            .small()
            .icon(theme::icon(IconName::Ellipsis, cx))
            .accessibility_label("Rename or delete this run")
            .tooltip("Rename or delete")
            .dropdown_menu(move |menu, _, _| run_menu(menu, &app, &run));
        div().flex_none().child(button).into_any_element()
    }
}

/// A model in the menu: its name, and what it is for.
fn model_item(choice: &ModelChoice) -> PopupMenuItem {
    let name = SharedString::from(choice.name.clone());
    let about = SharedString::from(choice.about.clone());
    let said = match about.is_empty() {
        true => name.clone(),
        false => format!("{name}. {about}").into(),
    };
    PopupMenuItem::element(move |_, cx| {
        // On one line, so that all of them are seen at once.
        h_flex()
            .w_full()
            .gap_4()
            .justify_between()
            .child(div().flex_none().child(name.clone()))
            .child(theme::note(cx).min_w_0().truncate().child(about.clone()))
    })
    .accessibility_label(said)
}

#[cfg(test)]
mod tests {
    use super::{Listed, Place, RunId, Status, what_goes};

    #[test]
    fn a_question_before_deleting_says_what_is_lost() {
        let mut run = Listed {
            id: RunId {
                place: Place::Here,
                id: "1".into(),
            },
            title: "Fix it".into(),
            source: "~/web".into(),
            folder: None,
            model: "gpt-test".into(),
            status: Status::Done,
            problem: None,
            updated_at: 0,
        };
        let here = what_goes(&run);
        assert!(here.contains("“Fix it”"), "{here}");
        assert!(here.contains("files in ~/web stay"), "{here}");
        assert!(!here.contains("still at work"), "{here}");
        run.id.place = Place::Cloud;
        run.status = Status::Running;
        let cloud = what_goes(&run);
        assert!(cloud.contains("not pushed is lost"), "{cloud}");
        assert!(cloud.contains("still at work"), "{cloud}");
    }
}
