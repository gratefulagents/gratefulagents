//! The presets are shortcuts for ordinary five-field cron. Keep other
//! expressions intact when someone opens an automation just to edit its task.

use api::automation::{
    self, Action, Automation, Change, DAYS, Repeat, Spec, Target, local_timezone,
};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::model::level_name;
use runner_core::{ByProvider, Provider};

use super::{Main, Page, here};
use crate::manage::effort_menu;
use crate::model_list::{ModelList, Offer};
use crate::runs::Place;
use crate::{accounts, settings, sidebar, theme};

type Field = Entity<InputState>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Where {
    None,
    Copy,
    Folder,
    Repository,
    Conversation,
}

impl Where {
    fn label(self) -> &'static str {
        match self {
            Self::None => "No folder",
            Self::Copy => "Separate copy",
            Self::Folder => "In the folder",
            Self::Repository => "Repository",
            Self::Conversation => "Project conversation",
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
    /// The field for it is there: it is rarely another than that of this Mac.
    zone_open: bool,
    work: Where,
    /// That of the project, if it can be for one.
    conversation: Option<Target>,
    project: Field,
    branch: Field,
    model: String,
    models: Entity<ModelList>,
    effort: Option<String>,
}

fn text(field: &Field, cx: &App) -> String {
    field.read(cx).value().trim().into()
}

/// The folder or repository that `target` works in, and its branch.
fn place(target: &Target) -> (String, String) {
    match target {
        Target::Empty | Target::InProject { .. } | Target::Project { .. } => Default::default(),
        Target::Folder { folder } => (folder.clone(), "HEAD".into()),
        Target::Worktree { folder, branch } => (folder.clone(), branch.clone()),
        Target::Repository { repo, branch } => (repo.clone(), branch.clone()),
    }
}

impl Editor {
    pub(super) fn new(
        saved: Option<&Automation>,
        spec: Spec,
        page: &Page,
        window: &mut Window,
        cx: &mut Context<Page>,
    ) -> Self {
        let (repeat, time, day) = Repeat::from_cron(&spec.cron);
        let base = spec.clone();
        let (id, version) = match saved {
            Some(saved) => (saved.id.clone(), saved.version),
            None => (Change::create(spec.clone()).id, 0),
        };
        let work = match &spec.target {
            Target::Empty | Target::InProject { .. } => Where::None,
            Target::Worktree { .. } => Where::Copy,
            Target::Folder { .. } => Where::Folder,
            Target::Repository { .. } => Where::Repository,
            Target::Project { .. } => Where::Conversation,
        };
        let own = spec.target.project();
        let conversation = own.map(|project| Target::Project {
            project: project.into(),
        });
        let conversation = conversation.or_else(|| page.conversation().cloned());
        let (project, branch) = match own.and(page.members().next()) {
            // Where it would work as a run.
            Some(first) => place(first),
            None => place(&spec.target),
        };
        let models = cx.new(|cx| ModelList::new(window, cx));
        cx.observe(&models, |_, _, cx| cx.notify()).detach();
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
            zone_open: spec.timezone != local_timezone(),
            zone: field(spec.timezone, "America/New_York"),
            work,
            conversation,
            project: field(
                project,
                if page.in_cloud() {
                    "https://github.com/owner/repository"
                } else {
                    "Choose a folder"
                },
            ),
            branch: field(branch, "Branch"),
            model: spec.model,
            models,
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
            Where::None => match self.conversation.as_ref().and_then(Target::project) {
                Some(project) => Target::InProject {
                    project: project.into(),
                },
                None => Target::Empty,
            },
            Where::Copy => Target::Worktree { folder, branch },
            Where::Folder => Target::Folder { folder },
            Where::Repository => Target::Repository {
                repo: folder,
                branch,
            },
            Where::Conversation => self.conversation.clone().unwrap_or(Target::Empty),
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
        let mut row = h_flex().flex_wrap().gap(px(8.)).child(repeats);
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
        row = match self.zone_open {
            true => {
                let zone = Input::new(&self.zone)
                    .aria_label("Time zone")
                    .disabled(page.busy);
                row.child(div().flex_1().min_w(px(170.)).child(zone))
            }
            false => {
                let zone = Button::new("open-zone")
                    .ghost()
                    .text_color(cx.theme().muted_foreground)
                    .label("Time zone…")
                    .disabled(page.busy)
                    .on_click(cx.listener(|page, _, window, cx| {
                        page.update_form(cx, |form, cx| {
                            form.zone_open = true;
                            form.zone.update(cx, |field, cx| field.focus(window, cx));
                        })
                    }));
                row.child(zone)
            }
        };
        let note = theme::note(cx).line_height(px(17.));
        let preview = match self.preview(cx) {
            Ok(said) => note.text_color(cx.theme().foreground).child(said),
            Err(error) => note.text_color(cx.theme().danger).child(error.to_string()),
        };
        settings::field("When it runs")
            .child(row)
            .when(repeat == Repeat::Custom, |part| {
                part.child(theme::note(cx).line_height(px(17.)).child(
                    "Minute, hour, day of the month, month and day of the week. Sunday is 0 or 7.",
                ))
            })
            .child(preview)
    }

    /// The next two times it would run, which tells every day from weekdays.
    fn preview(&self, cx: &App) -> anyhow::Result<String> {
        let (cron, zone) = (self.cron(cx)?, text(&self.zone, cx));
        let after = |at| automation::next_after(&cron, &zone, at);
        let day = |at| here(at).map(|(at, now)| settings::day(&at, &now));
        let first = after(sidebar::now())?;
        let mut said = match self.paused {
            true => "Paused. Once you resume it, it runs ".to_owned(),
            false => "It runs ".to_owned(),
        };
        said.push_str(&day(first).unwrap_or_default());
        if let Some(then) = after(first).ok().and_then(day) {
            said.push_str(&format!(", then {then}"));
        }
        said.push_str(match zone == local_timezone() {
            true => ".",
            false => ", in the time of this Mac.",
        });
        Ok(said)
    }

    fn workspace(&self, page: &Page, cx: &Context<Page>) -> Div {
        // Project schedules can only use a workspace that belongs to it.
        let scoped = page.project.is_some();
        let mut choices = match page.place {
            _ if scoped && page.members().next().is_none() => vec![],
            Place::Here => vec![Where::Copy, Where::Folder],
            Place::Cloud => vec![Where::Repository],
        };
        let saved = self.conversation.is_some();
        if saved || !scoped {
            choices.push(Where::None);
        }
        if saved {
            choices.push(Where::Conversation);
        }
        let several = choices.len() > 1;
        let weak = cx.weak_entity();
        let work = self.work;
        let choose = Button::new("where-automation")
            .outline()
            .label(work.label())
            .accessibility_label(format!("Works in: {}", work.label()))
            .dropdown_caret(true)
            .disabled(page.busy)
            .dropdown_menu(move |mut menu, _, _| {
                for &next in &choices {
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
            .gap(px(8.))
            .when(several, |row| row.child(choose));
        let target = self.target(cx);
        // A draft can outlive its workspace. Keep the picker until the user
        // chooses a replacement, even if only one workspace remains.
        let runs = work != Where::Conversation;
        let choose_workspace = scoped
            && !matches!(work, Where::None | Where::Conversation)
            && (page.members().count() > 1 || !page.includes(&target));
        if choose_workspace {
            let members: Vec<Target> = page.members().cloned().collect();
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
                            let (location, branch) = place(member);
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
        if work != Where::None && runs && !scoped {
            let input = Input::new(&self.project).disabled(page.busy);
            let input = if work == Where::Repository {
                input.aria_label("Repository address")
            } else {
                input.aria_label("Folder").suffix(
                    Button::new("browse")
                        .ghost()
                        .small()
                        .icon(theme::icon(IconName::FolderOpen, cx))
                        .accessibility_label("Choose folder")
                        .tooltip("Choose folder")
                        .disabled(page.busy)
                        .on_click(cx.listener(|page, _, window, cx| page.browse(window, cx))),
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
            Where::None if saved => {
                "Each run starts in an empty folder of its own and gets the project’s notes."
            }
            Where::None => "Each run starts in an empty folder of its own.",
            Where::Copy => {
                "Each run gets a clean copy of its own, without work you haven’t committed. HEAD is your last commit. To start from a branch, enter its name."
            }
            Where::Folder => {
                "The agent can change files in this folder, including work you haven’t committed."
            }
            Where::Repository if scoped => {
                "Each run gets a fresh copy of this branch on the server."
            }
            Where::Repository => {
                "Enter an https address and a branch. Each run gets a fresh copy on the server."
            }
            Where::Conversation => {
                "The prompt goes to the conversation as your message. It can then start runs and message them, as when you write it yourself."
            }
        };
        let title = match page.place {
            _ if !runs => "Where it goes",
            Place::Cloud if scoped && choose_workspace => "Repository and branch",
            Place::Cloud if scoped => "Branch",
            _ => "Where it works",
        };
        settings::field(title)
            .child(row)
            .child(theme::note(cx).line_height(px(17.)).child(about))
    }

    fn models(&self, page: &Page, app: &Main, cx: &Context<Page>) -> Div {
        let place = page.place;
        let name = app.models.read(cx).at(place).name(&self.model);
        let weak = cx.weak_entity();
        let model = Button::new("automation-model")
            .outline()
            .icon(accounts::mark(Provider::for_model(&self.model)))
            .label(name.clone())
            .dropdown_caret(true)
            .accessibility_label(format!("Model: {name}"))
            .disabled(page.busy);
        let offer = Offer {
            button: model,
            anchor: Anchor::BottomLeft,
            place,
            available: ByProvider::new(|plan| app.can_use(place, plan)),
            now: self.model.clone(),
            only_listed: false,
            about: None,
            used: ByProvider::default(),
            sign_in: None,
        };
        let choose = move |id, _: &mut Window, cx: &mut App| {
            weak.update(cx, |page, cx| {
                page.update_form(cx, |form, _| {
                    if form.model != id {
                        form.model = id;
                        form.effort = None;
                    }
                })
            })
            .ok();
        };
        let model = ModelList::render(&self.models, offer, &app.models, choose, cx);
        let models = app.models.clone();
        let current = self.model.clone();
        let chosen = self.effort.clone();
        let name = chosen
            .as_deref()
            .map_or_else(|| "Model default".to_owned(), level_name);
        let weak = cx.weak_entity();
        let effort = Button::new("automation-effort")
            .outline()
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
        settings::field("Model and reasoning effort")
            .child(h_flex().flex_wrap().gap(px(8.)).child(model).child(effort))
            .when(self.work == Where::Conversation, |col| {
                col.child(
                    theme::note(cx).line_height(px(17.)).child(
                        "Only for a new conversation. One that is there already keeps its own.",
                    ),
                )
            })
    }

    pub(super) fn render(&self, page: &Page, app: &Main, cx: &Context<Page>) -> Div {
        let creating = self.version == 0;
        let title = match creating {
            true => "New automation",
            false => "Edit automation",
        };
        let name = Input::new(&self.name)
            .aria_label("Name")
            .disabled(page.busy);
        let prompt = Textarea::new(&self.prompt)
            .aria_label("Prompt")
            .disabled(page.busy);
        let about = match self.work {
            Where::Conversation => {
                "Each time, your message goes to the project’s conversation. While that works or waits for your answer, the next is skipped."
            }
            _ => {
                "Each run is a new conversation. While one works or waits for your answer, the next is skipped."
            }
        };
        let parts = page.pane(title, about, cx).child(
            v_flex()
                .gap(px(20.))
                .child(settings::field("Name").child(name))
                .child(settings::field("What the agent does each time").child(prompt))
                .child(self.schedule(page, cx))
                .child(self.workspace(page, cx))
                .child(self.models(page, app, cx)),
        );
        let asking = page.discarding && self.dirty(cx);
        let said = match &page.error {
            _ if asking => Some(div().text_sm().line_height(px(20.)).child(match creating {
                true => "Discard this automation? It isn’t saved.",
                false => "Discard your changes? The saved automation stays as it is.",
            })),
            Some(error) => Some(theme::notice(
                Icon::new(IconName::CircleAlert),
                cx.theme().danger,
                error.clone(),
                cx,
            )),
            None => None,
        };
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
            .label(match creating {
                true => "Create automation",
                false => "Save changes",
            })
            .loading(page.busy)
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
        let buttons = h_flex().flex_none().gap(px(8.));
        let buttons = match asking {
            true => buttons.child(keep).child(discard),
            false => buttons.child(cancel).child(save),
        };
        let bar = h_flex()
            .w_full()
            .gap(px(16.))
            .child(div().flex_1().min_w_0().children(said))
            .child(buttons);
        let parts = settings::scroll("automation-editor", &page.scroll, parts);
        v_flex()
            .size_full()
            .child(div().flex_1().min_h_0().child(parts))
            .child(settings::footer(bar, cx))
    }
}

impl Page {
    /// Have the user choose the folder that the form is about.
    pub(super) fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(folder) = self.editor.as_ref().map(|form| form.project.clone()) else {
            return;
        };
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose Folder".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = chosen.await
                && let Some(path) = paths.first()
            {
                this.update_in(cx, |_, window, cx| {
                    folder.update(cx, |field, cx| {
                        field.set_value(path.to_string_lossy().into_owned(), window, cx)
                    });
                })
                .ok();
            }
        })
        .detach();
    }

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
