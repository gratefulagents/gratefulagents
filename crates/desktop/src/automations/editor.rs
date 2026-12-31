//! The presets are shortcuts for ordinary five-field cron. Keep other
//! expressions intact when someone opens an automation just to edit its task.

use api::automation::{self, Action, Automation, Change, DAYS, Repeat, Spec, Target};
use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::model::level_name;
use runner_core::{ByProvider, Provider};

use super::{Main, Page, when};
use crate::manage::{effort_menu, model_menu};
use crate::runs::Place;
use crate::{settings, sidebar, theme};

type Field = Entity<InputState>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Where {
    None,
    Copy,
    Folder,
    Repository,
}

impl Where {
    fn label(self) -> &'static str {
        match self {
            Self::None => "No folder",
            Self::Copy => "Separate copy",
            Self::Folder => "In the folder",
            Self::Repository => "Repository",
        }
    }
}

pub(super) struct Editor {
    id: String,
    version: i64,
    paused: bool,
    /// What it held at first.
    base: Spec,
    name: Field,
    prompt: Entity<TextareaState>,
    repeat: Repeat,
    time: Field,
    day: usize,
    cron: Field,
    zone: Field,
    work: Where,
    project: Field,
    branch: Field,
    model: String,
    effort: Option<String>,
}

fn text(field: &Field, cx: &App) -> String {
    field.read(cx).value().trim().into()
}

fn label(name: &'static str) -> Div {
    v_flex()
        .min_w_0()
        .gap_1p5()
        .child(div().text_size(px(13.)).font_medium().child(name))
}

impl Editor {
    pub(super) fn new(
        saved: Option<&Automation>,
        spec: Spec,
        place: Place,
        window: &mut Window,
        cx: &mut Context<Page>,
    ) -> Self {
        let (repeat, time, day) = Repeat::from_cron(&spec.cron);
        let base = spec.clone();
        let (id, version) = match saved {
            Some(saved) => (saved.id.clone(), saved.version),
            None => (Change::create(spec.clone()).id, 0),
        };
        let (work, project, branch) = match spec.target {
            Target::Empty => (Where::None, String::new(), String::new()),
            Target::Worktree { folder, branch } => (Where::Copy, folder, branch),
            Target::Folder { folder } => (Where::Folder, folder, "HEAD".into()),
            Target::Repository { repo, branch } => (Where::Repository, repo, branch),
        };
        let prompt = cx.new(|cx| {
            let mut area = TextareaState::new(window, cx)
                .auto_grow(3, 8)
                .placeholder("What should the agent do on each run?");
            area.set_value(spec.prompt, window, cx);
            area
        });
        cx.subscribe(&prompt, |this, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                this.error = None;
                this.discarding = false;
                cx.notify();
            }
        })
        .detach();
        let mut field = |value: String, tip: &'static str| {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(tip)
                    .default_value(value)
            });
            cx.subscribe(&input, |this, _, event, cx| {
                if matches!(event, InputEvent::Change) {
                    this.error = None;
                    this.discarding = false;
                    cx.notify();
                }
            })
            .detach();
            input
        };
        let editor = Self {
            id,
            version,
            paused: saved.is_some_and(|s| s.next_at.is_none()),
            base,
            name: field(spec.name, "Morning change review"),
            prompt,
            repeat,
            time: field(time, "09:00"),
            day,
            cron: field(spec.cron, "0 9 * * 1-5"),
            zone: field(spec.timezone, "America/New_York"),
            work,
            project: field(
                project,
                if place == Place::Cloud {
                    "https://github.com/owner/repository"
                } else {
                    "Choose a folder"
                },
            ),
            branch: field(branch, "Branch"),
            model: spec.model,
            effort: spec.effort,
        };
        editor.name.update(cx, |field, cx| field.focus(window, cx));
        editor
    }

    fn cron(&self, cx: &App) -> anyhow::Result<String> {
        self.repeat
            .cron(&text(&self.time, cx), self.day, &text(&self.cron, cx))
            .ok_or_else(|| anyhow::anyhow!("Use a 24-hour time such as 09:00 or 17:30."))
    }

    fn target(&self, cx: &App) -> Target {
        let folder = self.project.read(cx).value().to_string();
        let branch = text(&self.branch, cx);
        match self.work {
            Where::None => Target::Empty,
            Where::Copy => Target::Worktree { folder, branch },
            Where::Folder => Target::Folder { folder },
            Where::Repository => Target::Repository {
                repo: folder,
                branch,
            },
        }
    }

    fn spec(&self, cx: &App) -> anyhow::Result<Spec> {
        Ok(Spec {
            name: text(&self.name, cx),
            prompt: self.prompt.read(cx).value().to_string(),
            target: self.target(cx),
            model: self.model.clone(),
            effort: self.effort.clone(),
            cron: self.cron(cx)?,
            timezone: text(&self.zone, cx),
        })
    }

    pub(super) fn dirty(&self, cx: &App) -> bool {
        self.spec(cx).map_or(true, |spec| spec != self.base)
    }

    fn save(&self, app: &Main, place: Place, cx: &App) -> anyhow::Result<Change> {
        let provider = Provider::for_model(&self.model);
        anyhow::ensure!(
            app.can_use(place, provider),
            "Sign in to {} before scheduling a run here.",
            provider.name()
        );
        let spec = self.spec(cx)?;
        spec.next_after(sidebar::now())?;
        let change = Change {
            id: self.id.clone(),
            version: self.version,
            action: Action::Save { spec },
        };
        Ok(match place {
            Place::Here => change.checked()?,
            Place::Cloud => change.checked_cloud()?,
        })
    }

    fn schedule(&self, page: &Page, cx: &Context<Page>) -> Div {
        let repeat = self.repeat;
        let weak = cx.weak_entity();
        let selected = Repeat::EACH.iter().find(|(r, _)| *r == repeat).unwrap().1;
        let repeats = Button::new("repeat")
            .outline()
            .label(selected)
            .dropdown_caret(true)
            .accessibility_label(format!("Repeat: {selected}"))
            .disabled(page.busy)
            .dropdown_menu(move |mut menu, _, _| {
                for (next, name) in Repeat::EACH {
                    let weak = weak.clone();
                    menu = menu.item(PopupMenuItem::new(name).checked(next == repeat).on_click(
                        move |_, window, cx| {
                            weak.update(cx, |page, cx| {
                                page.update_form(cx, |form, cx| {
                                    if next == Repeat::Custom
                                        && form.repeat != next
                                        && let Ok(cron) = form.cron(cx)
                                    {
                                        form.cron.update(cx, |field, cx| {
                                            field.set_value(cron, window, cx)
                                        });
                                    }
                                    form.repeat = next;
                                })
                            })
                            .ok();
                        },
                    ));
                }
                menu
            });
        let mut row = h_flex().flex_wrap().gap_2().child(repeats);
        if repeat == Repeat::Weekly {
            let day = self.day;
            let weak = cx.weak_entity();
            row = row.child(
                Button::new("weekday")
                    .outline()
                    .label(DAYS[day])
                    .dropdown_caret(true)
                    .disabled(page.busy)
                    .dropdown_menu(move |mut menu, _, _| {
                        for (index, name) in DAYS.iter().enumerate() {
                            let weak = weak.clone();
                            menu = menu.item(
                                PopupMenuItem::new(*name).checked(day == index).on_click(
                                    move |_, _, cx| {
                                        weak.update(cx, |page, cx| {
                                            page.update_form(cx, |form, _| form.day = index)
                                        })
                                        .ok();
                                    },
                                ),
                            );
                        }
                        menu
                    }),
            );
        }
        match repeat {
            Repeat::Custom => {
                row = row.child(
                    div().w(px(148.)).child(
                        Input::new(&self.cron)
                            .aria_label("Cron expression")
                            .disabled(page.busy),
                    ),
                )
            }
            Repeat::Hourly => {}
            _ => {
                row = row.child(
                    div().w(px(78.)).child(
                        Input::new(&self.time)
                            .aria_label("Time")
                            .disabled(page.busy),
                    ),
                )
            }
        }
        let zone = text(&self.zone, cx);
        let next = self
            .cron(cx)
            .and_then(|cron| Ok(automation::next_after(&cron, &zone, sidebar::now())?));
        let preview = match next {
            Ok(at) => {
                let prefix = if self.paused {
                    "Paused. If resumed, next run"
                } else {
                    "Next run"
                };
                theme::note(cx).child(format!("{prefix}: {}", when(at, &zone)))
            }
            Err(error) => theme::note(cx)
                .text_color(cx.theme().danger)
                .child(error.to_string()),
        };
        label("Schedule")
            .child(
                row.child(
                    div().flex_1().min_w(px(170.)).child(
                        Input::new(&self.zone)
                            .aria_label("Time zone")
                            .disabled(page.busy),
                    ),
                ),
            )
            .when(repeat == Repeat::Custom, |col| {
                col.child(
                    theme::note(cx)
                        .child("Minute, hour, day of month, month, day of week. Sunday is 0 or 7."),
                )
            })
            .child(
                h_flex()
                    .gap_1p5()
                    .child(theme::icon(Extra::Clock, cx))
                    .child(preview),
            )
    }

    fn workspace(&self, page: &Page, cx: &Context<Page>) -> Div {
        // Project schedules can only use a workspace that belongs to it.
        let scoped = page.project.is_some();
        let choices: &[_] = match (page.place, scoped) {
            (Place::Here, true) => &[Where::Copy, Where::Folder],
            (Place::Here, false) => &[Where::Copy, Where::Folder, Where::None],
            (Place::Cloud, true) => &[Where::Repository],
            (Place::Cloud, false) => &[Where::Repository, Where::None],
        };
        let weak = cx.weak_entity();
        let work = self.work;
        let choose = Button::new("where-automation")
            .outline()
            .label(work.label())
            .accessibility_label(format!("Works in: {}", work.label()))
            .dropdown_caret(true)
            .disabled(page.busy)
            .dropdown_menu(move |mut menu, _, _| {
                for &next in choices {
                    let weak = weak.clone();
                    menu = menu.item(
                        PopupMenuItem::new(next.label())
                            .checked(next == work)
                            .on_click(move |_, window, cx| {
                                weak.update(cx, |page, cx| {
                                    page.update_form(cx, |form, cx| {
                                        form.work = next;
                                        if text(&form.branch, cx).is_empty() {
                                            let branch = if next == Where::Repository {
                                                "main"
                                            } else {
                                                "HEAD"
                                            };
                                            form.branch.update(cx, |field, cx| {
                                                field.set_value(branch, window, cx)
                                            });
                                        }
                                    })
                                })
                                .ok();
                            }),
                    );
                }
                menu
            });
        let mut row = h_flex()
            .flex_wrap()
            .gap_2()
            .when(choices.len() > 1, |row| row.child(choose));
        let target = self.target(cx);
        // A draft can outlive its workspace. Keep the picker until the user
        // chooses a replacement, even if only one workspace remains.
        let choose_workspace = page
            .project
            .as_ref()
            .is_some_and(|members| members.len() > 1 || !page.includes(&target));
        if choose_workspace && let Some(members) = &page.project {
            let members = members.clone();
            let selected = text(&self.project, cx);
            let weak = cx.weak_entity();
            let label = crate::app::end_of(selected.trim_start_matches("https://"), 28);
            row = row.child(
                Button::new("automation-workspace")
                    .outline()
                    .label(label)
                    .dropdown_caret(true)
                    .accessibility_label(format!("Workspace: {selected}"))
                    .disabled(page.busy)
                    .dropdown_menu(move |mut menu, _, _| {
                        for member in &members {
                            let checked = crate::projects::same(member, &target);
                            let (location, branch) = match member {
                                Target::Repository { repo, branch } => {
                                    (repo.clone(), branch.clone())
                                }
                                Target::Worktree { folder, branch } => {
                                    (folder.clone(), branch.clone())
                                }
                                _ => continue,
                            };
                            let weak = weak.clone();
                            menu = menu.item(
                                PopupMenuItem::new(crate::projects::source(member))
                                    .checked(checked)
                                    .on_click(move |_, window, cx| {
                                        if checked {
                                            return;
                                        }
                                        weak.update(cx, |page, cx| {
                                            page.update_form(cx, |form, cx| {
                                                form.project.update(cx, |input, cx| {
                                                    input.set_value(location.clone(), window, cx)
                                                });
                                                form.branch.update(cx, |input, cx| {
                                                    input.set_value(branch.clone(), window, cx)
                                                });
                                            })
                                        })
                                        .ok();
                                    }),
                            );
                        }
                        menu
                    }),
            );
        }
        if work != Where::None && !scoped {
            let input = Input::new(&self.project).disabled(page.busy);
            let input = if work == Where::Repository {
                input.aria_label("Repository address")
            } else {
                let folder = self.project.clone();
                input.aria_label("Folder").suffix(
                    Button::new("browse")
                        .ghost()
                        .small()
                        .icon(gpui_kit::component::IconName::FolderOpen)
                        .accessibility_label("Choose folder")
                        .tooltip("Choose folder")
                        .disabled(page.busy)
                        .on_click(cx.listener(move |_, _, window, cx| {
                            let chosen = cx.prompt_for_paths(PathPromptOptions {
                                files: false,
                                directories: true,
                                multiple: false,
                                prompt: Some("Choose Folder".into()),
                            });
                            let folder = folder.clone();
                            cx.spawn_in(window, async move |this, cx| {
                                if let Ok(Ok(Some(paths))) = chosen.await
                                    && let Some(path) = paths.first()
                                {
                                    this.update_in(cx, |_, window, cx| {
                                        folder.update(cx, |field, cx| {
                                            field.set_value(
                                                path.to_string_lossy().into_owned(),
                                                window,
                                                cx,
                                            )
                                        });
                                    })
                                    .ok();
                                }
                            })
                            .detach();
                        })),
                )
            };
            row = row.child(div().flex_1().min_w(px(158.)).child(input));
        }
        if matches!(work, Where::Copy | Where::Repository) {
            row = row.child(
                div().w(px(if scoped { 200. } else { 112. })).child(
                    Input::new(&self.branch)
                        .aria_label("Branch")
                        .disabled(page.busy),
                ),
            );
        }
        let about = match work {
            Where::None => "Each run starts in an empty folder of its own.",
            Where::Copy => {
                "Each run gets a clean Git worktree. Use HEAD for the current commit or enter a local branch."
            }
            Where::Folder => {
                "The agent can change files in this folder, including work you haven’t committed."
            }
            Where::Repository if scoped => {
                "Each run gets a fresh checkout of this branch on the server."
            }
            Where::Repository => {
                "Use an https repository address and branch. Each run gets a fresh checkout on the server."
            }
        };
        let title = match (page.place, scoped) {
            (Place::Cloud, true) if choose_workspace => "Repository and branch",
            (Place::Here, true) => "Where it works",
            (Place::Cloud, true) => "Branch",
            (Place::Here, false) => "On this Mac",
            (Place::Cloud, false) => "In the cloud",
        };
        label(title).child(row).child(theme::note(cx).child(about))
    }

    fn models(&self, page: &Page, app: &Main, cx: &Context<Page>) -> Div {
        let models = app.models.clone();
        let place = page.place;
        let name = models.read(cx).at(place).name(&self.model);
        let current = self.model.clone();
        let weak = cx.weak_entity();
        let available = ByProvider::new(|provider| app.can_use(place, provider));
        let model = Button::new("automation-model")
            .outline()
            .small()
            .label(name.clone())
            .dropdown_caret(true)
            .accessibility_label(format!("Model: {name}"))
            .disabled(page.busy)
            .dropdown_menu_with_anchor(Anchor::BottomLeft, move |menu, _, cx| {
                let weak = weak.clone();
                model_menu(
                    menu,
                    &models,
                    place,
                    &available,
                    &current,
                    cx,
                    move |id, _, cx| {
                        weak.update(cx, |page, cx| {
                            page.update_form(cx, |form, _| {
                                if form.model != id {
                                    form.model = id;
                                    form.effort = None;
                                }
                            })
                        })
                        .ok();
                    },
                )
            });
        let models = app.models.clone();
        let current = self.model.clone();
        let chosen = self.effort.clone();
        let name = chosen
            .as_deref()
            .map_or_else(|| "Model default".to_owned(), level_name);
        let weak = cx.weak_entity();
        let effort = Button::new("automation-effort")
            .outline()
            .small()
            .label(name.clone())
            .dropdown_caret(true)
            .accessibility_label(format!("Reasoning effort: {name}"))
            .disabled(page.busy)
            .dropdown_menu_with_anchor(Anchor::BottomLeft, move |menu, _, cx| {
                let weak = weak.clone();
                let choice = models.read(cx).at(place).choice(&current);
                effort_menu(
                    menu,
                    choice,
                    chosen.as_deref(),
                    true,
                    move |level, _, cx| {
                        weak.update(cx, |page, cx| {
                            page.update_form(cx, |form, _| form.effort = level)
                        })
                        .ok();
                    },
                )
            });
        label("Model and reasoning effort")
            .child(h_flex().flex_wrap().gap_2().child(model).child(effort))
    }

    pub(super) fn render(&self, page: &Page, app: &Main, cx: &Context<Page>) -> Div {
        let creating = self.version == 0;
        let title = if creating {
            "New automation"
        } else {
            "Edit automation"
        };
        let about = if self.paused {
            "This automation will stay paused after you save."
        } else {
            "Each run starts a new conversation. If a run is still working or needs your answer, the next one is skipped."
        };
        let parts = page
            .pane(title, about, None, cx)
            .gap_4()
            .child(
                label("Name").child(
                    Input::new(&self.name)
                        .aria_label("Name")
                        .disabled(page.busy),
                ),
            )
            .child(
                label("Prompt").child(
                    Textarea::new(&self.prompt)
                        .aria_label("Prompt")
                        .disabled(page.busy),
                ),
            )
            .child(self.workspace(page, cx))
            .child(self.schedule(page, cx))
            .child(self.models(page, app, cx));
        let cancel = Button::new("cancel-automation")
            .ghost()
            .small()
            .label("Cancel")
            .disabled(page.busy)
            .on_click(cx.listener(|this, _, window, cx| {
                if this.unsaved(cx) {
                    this.discarding = true;
                    cx.notify();
                } else {
                    this.reset(window, cx);
                }
            }));
        let keep = Button::new("keep-automation")
            .ghost()
            .small()
            .label("Keep editing")
            .on_click(cx.listener(|this, _, _, cx| {
                this.discarding = false;
                cx.notify();
            }));
        let discard = Button::new("discard-automation")
            .danger()
            .small()
            .label("Discard")
            .accessibility_label("Discard unsaved changes")
            .on_click(cx.listener(|this, _, window, cx| this.reset(window, cx)));
        let save = Button::new("save-automation")
            .primary()
            .small()
            .label(if creating {
                "Create automation"
            } else {
                "Save changes"
            })
            .disabled(page.busy)
            .on_click(cx.listener(|this, _, window, cx| {
                let Some(main) = this.main.upgrade() else {
                    return;
                };
                let Some(editor) = &this.editor else { return };
                match editor.save(main.read(cx), this.place, cx) {
                    Ok(change) => this.change(change, window, cx),
                    Err(error) => {
                        this.error = Some(error.to_string().into());
                        cx.notify();
                    }
                }
            }));
        let buttons = h_flex().flex_none().gap_2();
        let row = if page.discarding && self.dirty(cx) {
            h_flex()
                .gap_3()
                .justify_between()
                .child(
                    theme::note(cx)
                        .flex_1()
                        .min_w_0()
                        .text_color(cx.theme().foreground)
                        .child(if creating {
                            "Discard this automation? It isn’t saved."
                        } else {
                            "Discard your changes? The saved automation stays as it is."
                        }),
                )
                .child(buttons.child(keep).child(discard))
        } else {
            h_flex()
                .justify_end()
                .child(buttons.child(cancel).child(save))
        };
        let footer = v_flex()
            .w_full()
            .max_w(theme::COLUMN)
            .mx_auto()
            .px(px(28.))
            .py_3()
            .gap_2()
            .children(page.error.as_ref().map(|error| {
                theme::notice(
                    Icon::new(gpui_kit::component::IconName::CircleAlert),
                    cx.theme().danger,
                    error.clone(),
                    cx,
                )
            }))
            .child(row);
        v_flex()
            .size_full()
            .child(div().flex_1().min_h_0().child(settings::scroll(
                "automation-editor",
                &page.scroll,
                parts,
            )))
            .child(
                div()
                    .flex_none()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(footer),
            )
    }
}

impl Page {
    fn update_form(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Editor, &mut Context<Self>),
    ) {
        if !self.busy
            && let Some(editor) = &mut self.editor
        {
            change(editor, cx);
            self.error = None;
            self.discarding = false;
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Repeat;

    #[test]
    fn editing_keeps_custom_schedules_and_round_trips_presets() {
        for cron in [
            "0 * * * *",
            "30 0 * * *",
            "30 23 * * 1-5",
            "1 2 * * 0",
            "*/15 * * * 1,3,5",
            "0 7 1 * *",
        ] {
            let (repeat, time, day) = Repeat::from_cron(cron);
            assert_eq!(repeat.cron(&time, day, cron).as_deref(), Some(cron));
        }
        assert_eq!(Repeat::describe("0 9 * * 1"), "Mondays at 09:00");
        for bad in ["24:00", "9:5", "-1:10", "3:60", "midnight"] {
            assert!(Repeat::Daily.cron(bad, 1, "").is_none());
        }
    }
}
