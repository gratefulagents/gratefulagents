//! Managing runs: what each is called, the model it uses, and deleting it.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, WindowExt as _, h_flex};
use gpui_kit::*;
use runner_core::chatgpt::{self, Level, ModelChoice};
use runner_core::setup::Defaults;
use runner_core::subagents::Choice;
use runner_core::tools::visible;
use service::{Status, Unsaved};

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

    /// A subagent's model and level, and how they are read aloud.
    pub(crate) fn subagent(&self, choice: &Choice) -> (SharedString, String, String) {
        let name = self.name(&choice.model);
        let effort = choice.effort.as_deref();
        let level = effort.map_or("Default".into(), level_name);
        let spoken = format!("Model: {name}, thinking: {level}");
        (name, level, spoken)
    }

    /// The level `model` is to think at when `wanted` was the last one chosen.
    pub(crate) fn effort(&self, model: &str, wanted: Option<&str>) -> Option<String> {
        chatgpt::effort_for(&self.list, model, wanted)
    }
}

/// What the user knows a level of thinking by.
pub(crate) fn level_name(effort: &str) -> String {
    match effort {
        "xhigh" => "Extra high".into(),
        _ => {
            let effort = effort.replace(['_', '-'], " ");
            let mut letters = effort.chars();
            let first = letters.next().map(|first| first.to_uppercase());
            first.into_iter().flatten().chain(letters).collect()
        }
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
    let moving = match run.place {
        Place::Here => "Move to the cloud…",
        Place::Cloud => "Move to this Mac…",
    };
    menu.item(PopupMenuItem::new("Rename…").on_click(ask(App::ask_name)))
        .item(PopupMenuItem::new(moving).on_click(ask(App::ask_move)))
        .item(
            PopupMenuItem::new("Delete…")
                .danger()
                .on_click(ask(App::ask_delete)),
        )
}

/// What is lost with `run`, and what is not. For one that works in a copy,
/// `copy` is what is only there, or why nobody can tell, once that is known.
fn what_goes(run: &Listed, copy: Option<&anyhow::Result<Unsaved>>) -> String {
    let mut words = match run.id.place {
        Place::Here if let Some(worktree) = &run.worktree => {
            // What matters most comes first, by itself.
            let found = match copy {
                None => "Looking for work in the copy that would be lost…".into(),
                Some(Err(error)) => format!(
                    "Nobody can tell whether there is work in the copy that would be lost: \
                     {error:#}."
                ),
                Some(Ok(unsaved)) => what_is_lost(unsaved, worktree.branch.as_deref()),
            };
            format!(
                "{found}\n\n“{}”, its conversation and its copy of {} will be deleted for good. \
                 Your own files stay as they are.",
                run.title, run.source
            )
        }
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
    } else if !run.commands.is_empty() {
        words.push_str(" The commands it left running will be stopped.");
    }
    words
}

/// What would be lost with a copy that has `unsaved` in it.
fn what_is_lost(unsaved: &Unsaved, branch: Option<&str>) -> String {
    let some = |names: &[String]| {
        let shown = names.iter().take(3).map(|name| visible(name));
        let shown = shown.collect::<Vec<_>>().join(", ");
        match names.len().saturating_sub(3) {
            0 => shown,
            more => format!("{shown} and {more} more"),
        }
    };
    let count = |many: usize, one: &str| match many {
        1 => format!("1 {one}"),
        _ => format!("{many} {one}s"),
    };
    let mut lost = Vec::new();
    if !unsaved.files.is_empty() {
        let (files, names) = (unsaved.files.len(), some(&unsaved.files));
        lost.push(format!(
            "{} not committed ({names})",
            count(files, "change")
        ));
    }
    if unsaved.commits > 0 {
        lost.push(format!("{} on no branch", count(unsaved.commits, "commit")));
    }
    let mut words = match (lost.is_empty(), branch) {
        (true, Some(branch)) => format!("Its work is on the branch {branch}, which stays."),
        (true, None) => "There is no work in the copy that would be lost.".into(),
        (false, _) => format!(
            "This work would be lost: {}. To keep it, cancel and put it on a branch first.",
            lost.join(", and ")
        ),
    };
    if !unsaved.ignored.is_empty() {
        let names = some(&unsaved.ignored);
        words.push_str(&format!(" What Git ignores goes too: {names}."));
    }
    words
}

/// Ask for a line of text, with `text` to start from, and tell `done` what it
/// is once the user agrees to it with `ok`.
pub fn ask_text(
    title: &'static str,
    about: Option<SharedString>,
    ok: &'static str,
    text: String,
    done: impl Fn(String, &mut gpui_kit::App) + 'static,
    window: &mut Window,
    cx: &mut Context<App>,
) {
    let input = cx.new(|cx| InputState::new(window, cx).default_value(text));
    let first = Cell::new(true);
    let done = Rc::new(done);
    window.open_dialog(cx, move |dialog, window, cx| {
        if first.replace(false) {
            input.update(cx, |input, cx| {
                input.focus(window, cx);
                input.select_all(window, cx);
            });
        }
        let (done, typed) = (done.clone(), input.clone());
        dialog
            .title(title)
            .w(px(420.))
            .children(
                about
                    .clone()
                    .map(|about| theme::note(cx).pb_2().child(about)),
            )
            .child(Input::new(&input).aria_label("Name"))
            .footer(
                // Each as wide as its words, as when asking to delete.
                DialogFooter::new()
                    .child(div().flex_none().child(
                        DialogClose::new().trigger(|button| button.outline().label("Cancel")),
                    ))
                    .child(div().flex_none().child(
                        DialogAction::new().child(Button::new("agree").primary().label(ok)),
                    )),
            )
            .on_ok(move |_, _, cx| {
                let text = typed.read(cx).value().trim().to_owned();
                if text.is_empty() {
                    return false;
                }
                done(text, cx);
                true
            })
    });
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
                images: true,
                ..ModelChoice::default()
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

    /// Have the run, or new runs if there is none, use `model`. A run keeps
    /// its level of thinking if the model has it, and otherwise takes the
    /// model's own. For new runs the level chosen last stays chosen, for the
    /// models that have it.
    fn choose_model(&mut self, run: Option<RunId>, model: String, cx: &mut Context<Self>) {
        let runs = self.runs.clone();
        let listed = run
            .as_ref()
            .and_then(|run| self.list.iter().find(|listed| listed.id == *run));
        match run {
            Some(run) => {
                let now = listed.and_then(|listed| listed.effort.clone());
                let effort = self.models.effort(&model, now.as_deref());
                let effort = effort.filter(|effort| Some(effort) != now.as_ref());
                let set = async move { runs.set_model(&run, &model, effort.as_deref()).await };
                self.start(set, cx);
            }
            None => {
                let chosen = runs.service().defaults().map(|defaults| Defaults {
                    model: Some(model),
                    ..defaults
                });
                let saved = chosen.and_then(|chosen| runs.service().set_defaults(&chosen));
                if self.done(saved, cx).is_some() {
                    self.read_model();
                }
            }
        }
    }

    /// How hard the model thinks, and the other levels it has: for the run
    /// that is shown, or for new ones. Nothing for a model that has no
    /// levels to choose from.
    pub(crate) fn render_effort(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let run = self.shown_run(cx);
        let (model, now) = match run {
            Some(run) => (run.model.clone(), run.effort.clone()),
            None if self.shown.is_none() => {
                let model = self.model.to_string();
                let now = self.models.effort(&model, self.effort.as_deref());
                (model, now)
            }
            None => return None,
        };
        let choice = self.models.list.iter().find(|choice| choice.id == model);
        if choice.is_some_and(|choice| choice.levels.is_empty()) {
            return None;
        }
        let levels: Vec<Level> = choice
            .map(|choice| choice.levels.clone())
            .unwrap_or_default();
        // None is sent as nothing, which is the model's own level.
        let shown = now
            .clone()
            .or_else(|| choice.and_then(|choice| choice.default_level.clone()));
        let label = shown.as_deref().map_or("Default".into(), level_name);
        let about = match run.map(|run| run.status) {
            None => "How hard new runs think",
            Some(Status::Running) => "How hard this run thinks, after what it does now",
            Some(Status::Asking) => "How hard this run thinks, once you answer",
            Some(_) => "How hard this run thinks, from your next message",
        };
        let problem = match choice {
            Some(_) => None,
            None => Some(match &self.models.problem {
                Some(problem) => problem.clone(),
                None => "The levels of this model are not known.".into(),
            }),
        };
        let run = run.map(|run| run.id.clone());
        let app = cx.entity().downgrade();
        let button = Button::new("effort")
            .ghost()
            .small()
            .text_color(cx.theme().muted_foreground)
            .label(label.clone())
            .accessibility_label(format!("Thinking: {label}"))
            .dropdown_caret(true)
            .tooltip("How hard the model thinks")
            .dropdown_menu_with_anchor(Anchor::BottomRight, move |menu, _, _| {
                let menu = menu
                    .accessibility_label("Thinking")
                    .min_w(px(240.))
                    .max_w(px(480.))
                    .scrollable(true)
                    .label(about);
                let menu = levels.iter().fold(menu, |menu, level| {
                    let (app, run) = (app.clone(), run.clone());
                    let effort = level.effort.clone();
                    let checked = shown.as_ref() == Some(&effort);
                    menu.item(
                        level_item(level)
                            .checked(checked)
                            .on_click(move |_, _, cx| {
                                app.update(cx, |this, cx| {
                                    this.choose_effort(run.clone(), effort.clone(), cx);
                                })
                                .ok();
                            }),
                    )
                });
                let Some(problem) = problem.clone() else {
                    return menu;
                };
                let app = app.clone();
                menu.item(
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

    /// Have the run, or new runs if there is none, think as hard as `effort`
    /// says.
    fn choose_effort(&mut self, run: Option<RunId>, effort: String, cx: &mut Context<Self>) {
        let runs = self.runs.clone();
        match run {
            Some(run) => self.start(async move { runs.set_effort(&run, &effort).await }, cx),
            None => {
                let chosen = runs.service().defaults().map(|defaults| Defaults {
                    effort: Some(effort),
                    ..defaults
                });
                let saved = chosen.and_then(|chosen| runs.service().set_defaults(&chosen));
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
        let app = cx.entity().downgrade();
        let rename = move |name: String, cx: &mut gpui_kit::App| {
            let run = run.clone();
            app.update(cx, |this, cx| {
                let runs = this.runs.clone();
                this.start(async move { runs.rename(&run, &name).await }, cx);
            })
            .ok();
        };
        self.focus_again(window, cx);
        ask_text("Rename this run", None, "Rename", title, rename, window, cx);
    }

    /// Delete the run once the user confirms it.
    pub(crate) fn ask_delete(&mut self, run: RunId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(listed) = self.list.iter().find(|listed| listed.id == run) else {
            return;
        };
        // What the user is told, and whether that is that work may be lost. If
        // not, it is looked at again, as the run can have gone on since.
        let told = Rc::new(RefCell::new((what_goes(listed, None), false)));
        if listed.worktree.is_some() {
            let (listed, told) = (listed.clone(), told.clone());
            let (service, id) = (self.runs.service().clone(), run.id.clone());
            let unsaved = tokio::spawn(async move { service.unsaved(&id).await });
            cx.spawn_in(window, async move |_, cx| {
                let unsaved = unsaved.await.map_err(anyhow::Error::from).flatten();
                let none = unsaved.as_ref().is_ok_and(Unsaved::is_empty);
                *told.borrow_mut() = (what_goes(&listed, Some(&unsaved)), !none);
                cx.update(|window, _| window.refresh()).ok();
            })
            .detach();
        }
        let app = cx.entity().downgrade();
        // Where the keys go again after the question.
        self.focus_again(window, cx);
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let (app, run, told) = (app.clone(), run.clone(), told.clone());
            let words = SharedString::from(told.borrow().0.clone());
            dialog
                .title("Delete this run?")
                .description(words)
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .on_ok(move |_, _, cx| {
                    let (run, knows) = (run.clone(), told.borrow().1);
                    app.update(cx, |this, cx| {
                        let runs = this.runs.clone();
                        this.start(async move { runs.delete(&run, knows).await }, cx);
                    })
                    .ok();
                    true
                })
        });
    }

    /// Say what moving `run` to the other place does, and do it if the user
    /// wants to.
    pub(crate) fn ask_move(&mut self, run: RunId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(listed) = self.list.iter().find(|listed| listed.id == run) else {
            return;
        };
        let mut words = match run.place {
            Place::Here => format!(
                "“{}” goes on in the cloud, with its conversation and its files: its commits, \
                 and what is not committed. What Git ignores, such as installed packages and \
                 builds, stays here, and so do files that may hold secrets, such as .env. It \
                 ends here once the cloud has it. {}",
                listed.title,
                match listed.worktree {
                    Some(_) => "Its copy stays until you delete the run.",
                    None => "Your folder stays as it is.",
                }
            ),
            Place::Cloud => format!(
                "“{}” goes on on this Mac, in a copy of your clone of its repository, with its \
                 conversation and its files: its commits, and what is not committed. What Git \
                 ignores and files that may hold secrets stay in the cloud. If its machine there \
                 stopped, it is started to pack the files, which can take a few minutes. It ends \
                 in the cloud once it is here.",
                listed.title
            ),
        };
        words.push_str(
            " Sign-ins and tokens do not move: each place has its own. Messages from before the \
             move cannot be undone after it.",
        );
        if !listed.commands.is_empty() {
            words.push_str(" The commands it left running stop.");
        }
        let (title, ok) = match run.place {
            Place::Here => ("Move this run to the cloud?", "Move to the cloud"),
            Place::Cloud => ("Move this run to this Mac?", "Move here"),
        };
        let words = SharedString::from(words);
        let app = cx.entity().downgrade();
        self.focus_again(window, cx);
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let (app, run) = (app.clone(), run.clone());
            dialog
                .title(title)
                .description(words.clone())
                .ok_text(ok)
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    app.update(cx, |this, cx| this.move_run(run.clone(), window, cx))
                        .ok();
                    true
                })
        });
    }

    fn move_run(&mut self, run: RunId, window: &mut Window, cx: &mut Context<Self>) {
        let runs = self.runs.clone();
        self.note = Some(match run.place {
            Place::Here => "Moving the run to the cloud…".into(),
            Place::Cloud => "Moving the run to this Mac…".into(),
        });
        cx.notify();
        let from = run.clone();
        let moved = tokio::spawn(async move {
            match run.place {
                Place::Here => runs.move_to_cloud(&run).await,
                Place::Cloud => runs.move_to_mac(&run).await,
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let moved = moved.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                this.note = None;
                if let Some(there) = this.done(moved, cx) {
                    this.unsent.follow(Some(from), there.clone());
                    this.show(Some(there), window, cx);
                }
            })
            .ok();
        })
        .detach();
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

/// A level of thinking in the menu: its name, and what it is for.
fn level_item(level: &Level) -> PopupMenuItem {
    let name = SharedString::from(level_name(&level.effort));
    let about = SharedString::from(level.about.clone());
    let said = match about.is_empty() {
        true => name.clone(),
        false => format!("{name}. {about}").into(),
    };
    PopupMenuItem::element(move |_, cx| {
        h_flex()
            .w_full()
            .gap_4()
            .justify_between()
            .child(div().flex_none().child(name.clone()))
            .child(theme::note(cx).min_w_0().truncate().child(about.clone()))
    })
    .accessibility_label(said)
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
    use service::{Unsaved, Worktree};

    use super::{Choice, Listed, ModelChoice, Models, Place, RunId, Status, what_goes};

    #[test]
    fn levels_have_plain_names() {
        let names = ["low", "medium", "xhigh", "none", "deep_think"].map(super::level_name);
        assert_eq!(names, ["Low", "Medium", "Extra high", "None", "Deep think"]);
    }

    #[test]
    fn the_panel_names_the_model_and_level_in_text_and_aloud() {
        let mut choice = Choice {
            model: "kite-1".into(),
            effort: Some("xhigh".into()),
        };
        let mut models = Models::default();
        let (name, level, _) = models.subagent(&choice);
        assert_eq!(name.as_ref(), "kite-1");
        assert_eq!(level, "Extra high");
        let long = "Little Kite with a name far too long to fit in the panel";
        models.list.push(ModelChoice {
            id: choice.model.clone(),
            name: long.into(),
            default_level: Some("low".into()),
            ..ModelChoice::default()
        });
        let (name, level, spoken) = models.subagent(&choice);
        assert_eq!(name.as_ref(), long);
        assert_eq!(level, "Extra high");
        assert_eq!(spoken, format!("Model: {long}, thinking: Extra high"));
        choice.effort = None;
        assert_eq!(models.subagent(&choice).1, "Default");
    }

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
            workspace: None,
            worktree: None,
            model: "gpt-test".into(),
            effort: None,
            status: Status::Done,
            asks: false,
            problem: None,
            commands: Vec::new(),
            subagent_names: Default::default(),
            updated_at: 0,
        };
        let here = what_goes(&run, None);
        assert!(here.contains("“Fix it”"), "{here}");
        assert!(here.contains("files in ~/web stay"), "{here}");
        assert!(!here.contains("still at work"), "{here}");

        run.worktree = Some(Worktree {
            folder: "/code/web".into(),
            root: "/copies/1/web".into(),
            from: "main".into(),
            start: "0".repeat(40),
            changes: false,
            empty: Vec::new(),
            branch: Some("fix".into()),
        });
        let mut unsaved = Unsaved::default();
        let saved = what_goes(&run, Some(&Ok(unsaved.clone())));
        assert!(saved.contains("on the branch fix, which stays"), "{saved}");
        let changed = ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs"];
        unsaved.files = changed.map(String::from).into();
        unsaved.commits = 1;
        unsaved.ignored = vec!["target/".into()];
        let lost = what_goes(&run, Some(&Ok(unsaved)));
        for words in [
            "lost: 5 changes not committed (a.rs, b.rs, c.rs and 2 more), and 1 commit on no",
            "What Git ignores goes too: target/.",
            "Your own files stay",
        ] {
            assert!(lost.contains(words), "{lost}");
        }
        let unknown = what_goes(&run, Some(&Err(anyhow::anyhow!("no such repository"))));
        assert!(unknown.contains("Nobody can tell"), "{unknown}");
        assert!(unknown.contains("no such repository"), "{unknown}");

        run.worktree = None;
        run.commands = vec!["npm run dev".into()];
        let left = what_goes(&run, None);
        assert!(left.contains("commands it left running"), "{left}");
        run.id.place = Place::Cloud;
        run.status = Status::Running;
        let cloud = what_goes(&run, None);
        assert!(cloud.contains("not pushed is lost"), "{cloud}");
        assert!(cloud.contains("still at work"), "{cloud}");
    }
}
