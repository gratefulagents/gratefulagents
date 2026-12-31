//! Each schedule lives where its runs work. A cloud form is tied to the
//! server the user saw, not whichever server might be connected later.

mod editor;

use std::path::Path;
use std::time::Duration;

use anyhow::Context as _;
use api::automation::{Action, Automation, Change, Occurrence, Repeat, Spec, Target};
use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::Timestamp;
use service::Status;

use crate::app::{App as Main, folder_name};
use crate::runs::{Place, RunId};
use crate::{settings, sidebar, theme};
use editor::Editor;

struct Example {
    icon: Extra,
    name: &'static str,
    prompt: &'static str,
    cron: &'static str,
}

const EXAMPLES: [Example; 3] = [
    Example {
        icon: Extra::GitCompare,
        name: "Morning change review",
        prompt: "Review the last 24 hours of commits. Summarize what changed, then flag likely regressions with file and line references. Don’t change any files.",
        cron: "0 9 * * 1-5",
    },
    Example {
        icon: Extra::FlaskConical,
        name: "Overnight test run",
        prompt: "Run the project’s test suite. For each failure, report the exact command, the likely cause and the smallest fix. Don’t edit the project.",
        cron: "0 2 * * *",
    },
    Example {
        icon: Extra::BookOpen,
        name: "Weekly release notes",
        prompt: "Draft release notes from the last seven days of commits. Group user-visible changes by feature, fixes and breaking changes. Cite the relevant commits and leave the draft here for review.",
        cron: "0 16 * * 5",
    },
];

pub(crate) struct Page {
    main: WeakEntity<Main>,
    focus: FocusHandle,
    place: Place,
    project: Option<Vec<Target>>,
    list: Option<Vec<Automation>>,
    expanded: Option<String>,
    examples_open: bool,
    editor: Option<Editor>,
    confirming: Option<String>,
    busy: bool,
    /// Whether to drop what was changed in the form.
    discarding: bool,
    error: Option<SharedString>,
    load_error: Option<SharedString>,
    scroll: ScrollHandle,
    reading: Option<Task<()>>,
    _clock: Task<()>,
}

impl EventEmitter<RunId> for Page {}

fn when(at: i64, zone: &str) -> String {
    Timestamp::from_millisecond(at)
        .and_then(|time| time.in_tz(zone))
        .map(|time| time.strftime("%a, %b %-d at %H:%M %Z").to_string())
        .unwrap_or_else(|_| "Check the time zone".into())
}

fn location(target: &Target) -> String {
    match target {
        Target::Empty => "No folder".into(),
        Target::Folder { folder } => folder_name(Path::new(folder)),
        Target::Worktree { folder, branch } => {
            format!("Copy of {} from {branch}", folder_name(Path::new(folder)))
        }
        Target::Repository { repo, branch } => format!(
            "{} on {branch}",
            repo.trim_start_matches("https://").trim_end_matches(".git")
        ),
    }
}

/// The same in a project, whose name is already above.
fn location_in_project(target: &Target) -> String {
    match target {
        Target::Empty => "No folder".into(),
        Target::Folder { .. } => "In the folder".into(),
        Target::Worktree { branch, .. } if branch == "HEAD" => "Separate copy".into(),
        Target::Worktree { branch, .. } => format!("Separate copy from {branch}"),
        Target::Repository { branch, .. } => format!("On {branch}"),
    }
}

impl Page {
    pub fn new(
        main: &Entity<Main>,
        place: Place,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        cx.observe(main, |_, _, cx| cx.notify()).detach();
        let clock = cx.spawn(async move |this, cx| {
            loop {
                let shown = this.update(cx, |this, cx| {
                    if !this.busy && this.reading.is_none() {
                        if this.editor.is_none() {
                            this.reload(cx);
                        } else {
                            cx.notify();
                        }
                    }
                });
                if shown.is_err() {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_secs(10))
                    .await;
            }
        });
        Self {
            main: main.downgrade(),
            focus,
            place,
            project: None,
            list: None,
            expanded: None,
            examples_open: false,
            editor: None,
            confirming: None,
            busy: false,
            discarding: false,
            error: None,
            load_error: None,
            scroll: ScrollHandle::new(),
            reading: None,
            _clock: clock,
        }
    }

    pub(crate) fn in_cloud(&self) -> bool {
        self.place == Place::Cloud
    }

    pub(crate) fn for_project(&mut self, targets: Vec<Target>, cx: &mut Context<Self>) {
        if self.project.as_ref() != Some(&targets) {
            self.project = Some(targets);
            self.list = None;
            if self.editor.is_none() && !self.busy {
                self.reload(cx);
            }
            cx.notify();
        }
    }

    fn includes(&self, target: &Target) -> bool {
        self.project.as_ref().is_none_or(|members| {
            members
                .iter()
                .any(|member| crate::projects::same(member, target))
        })
    }

    /// Whether the form holds something that isn't saved.
    pub(crate) fn unsaved(&self, cx: &App) -> bool {
        self.editor.as_ref().is_some_and(|editor| editor.dirty(cx))
    }

    /// The column of this page. A project has its own title above, so there
    /// this one is as small as those of the other tabs.
    fn pane(
        &self,
        title: &'static str,
        about: &'static str,
        action: Option<Button>,
        cx: &App,
    ) -> Div {
        if self.project.is_none() {
            return settings::pane(title, about, action, cx);
        }
        v_flex()
            .w_full()
            .max_w(theme::COLUMN)
            .mx_auto()
            .px(px(28.))
            .pt_3()
            .pb_8()
            .gap_5()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .min_h(px(28.))
                            .gap_2()
                            .justify_between()
                            .child(div().text_sm().font_semibold().child(title))
                            .children(action),
                    )
                    .child(theme::note(cx).child(about)),
            )
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        let Some(main) = self.main.upgrade() else {
            return;
        };
        let app = main.read(cx);
        let service = app.runs.service().clone();
        let client = app.cloud.client();
        let place = self.place;
        let fetching = tokio::spawn(async move {
            match place {
                Place::Here => service.automations().await,
                Place::Cloud => {
                    let client = client.context("Connect a server under Cloud first.")?;
                    match client.automations().await {
                        Err(error) if error.code == api::Code::NotFound => {
                            anyhow::bail!("Update the server to use cloud automations.")
                        }
                        result => Ok(result?),
                    }
                }
            }
        });
        self.reading = Some(cx.spawn(async move |this, cx| {
            let list = fetching.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                this.reading = None;
                this.busy = false;
                match list {
                    Ok(mut list) => {
                        list.retain(|saved| this.includes(&saved.spec.target));
                        list.sort_by_key(|saved| saved.next_at.unwrap_or(i64::MAX));
                        this.list = Some(list);
                        this.load_error = None;
                    }
                    Err(error) => this.load_error = Some(format!("{error:#}").into()),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        self.confirming = None;
        self.editor = None;
        self.discarding = false;
        self.scroll.set_offset(Point::default());
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn change(&mut self, change: Change, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some(main) = self.main.upgrade() else {
            return;
        };
        let app = main.read(cx);
        let place = self.place;
        let client = app.cloud.client();
        let service = app.runs.service().clone();
        let editing = matches!(change.action, Action::Save { .. });
        if let Action::Save { spec } = &change.action
            && !self.includes(&spec.target)
        {
            self.error = Some("Choose a workspace in this project, or use Automations in the sidebar to schedule work elsewhere.".into());
            cx.notify();
            return;
        }
        let id = change.id.clone();
        self.reading = None;
        self.busy = true;
        self.discarding = false;
        self.error = None;
        cx.notify();
        let saving = tokio::spawn(async move {
            match place {
                Place::Here => service.change_automation(change).await,
                Place::Cloud => Ok(client
                    .context("Connect a server under Cloud first.")?
                    .change_automation(&change)
                    .await?),
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = saving.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(()) => {
                        if editing {
                            this.reset(window, cx);
                            this.examples_open = false;
                        }
                        this.confirming = None;
                        this.expanded = Some(id);
                    }
                    Err(error) => this.error = Some(format!("{error:#}").into()),
                }
                this.reload(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn edit(
        &mut self,
        saved: Option<&Automation>,
        example: Option<&Example>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(main) = self.main.upgrade() else {
            return;
        };
        let app = main.read(cx);
        let spec = saved.map(|s| s.spec.clone()).unwrap_or_else(|| {
            let target = self
                .project
                .as_ref()
                .and_then(|members| members.first())
                .cloned()
                .unwrap_or_else(|| match self.place {
                    Place::Here => app
                        .folder
                        .as_deref()
                        .and_then(Path::to_str)
                        .map(|folder| Target::Worktree {
                            folder: folder.to_owned(),
                            branch: "HEAD".into(),
                        })
                        .unwrap_or(Target::Empty),
                    Place::Cloud => {
                        let (repo, branch) = app.repository.read(cx).value();
                        if repo.is_empty() {
                            Target::Empty
                        } else {
                            Target::Repository { repo, branch }
                        }
                    }
                });
            let model = match self.place {
                Place::Here => app.runs.service().available_model(&app.model),
                Place::Cloud => app.cloud.model_for_cloud(&app.model).unwrap_or(&app.model),
            };
            Spec {
                name: example.map_or("", |e| e.name).into(),
                prompt: example.map_or("", |e| e.prompt).into(),
                cron: example.map_or("0 9 * * 1-5", |e| e.cron).into(),
                timezone: api::automation::local_timezone(),
                model: model.into(),
                effort: app
                    .models
                    .read(cx)
                    .at(self.place)
                    .effort(model, app.effort.as_deref()),
                target,
            }
        });
        self.reset(window, cx);
        self.editor = Some(Editor::new(saved, spec, self.place, window, cx));
    }

    fn examples(&self, cx: &Context<Self>) -> Div {
        let rows = EXAMPLES.iter().enumerate().map(|(index, example)| {
            Button::new(("example", index))
                .ghost()
                .disabled(self.busy)
                .accessibility_label(example.name)
                .h(px(44.))
                .w_full()
                .px_2()
                .child(theme::icon(example.icon, cx).small())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .font_medium()
                        .child(example.name),
                )
                .child(theme::note(cx).child(Repeat::describe(example.cron)))
                .child(theme::icon(IconName::ChevronRight, cx))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.edit(None, Some(example), window, cx)
                }))
        });
        v_flex()
            .gap_1()
            .child(div().text_sm().font_medium().child("Start from an example"))
            .child(theme::note(cx).child(if self.project.is_some() {
                "Choose one to edit the prompt and schedule before saving."
            } else {
                "Choose one to edit the prompt, project and schedule before saving."
            }))
            .child(v_flex().mt_2().children(rows))
    }

    fn result(&self, saved: &Automation, item: &Occurrence, app: &Main, cx: &Context<Self>) -> Div {
        let id = RunId {
            id: item.run.clone(),
            place: self.place,
        };
        let run = app.list.iter().find(|r| r.id == id);
        let state = run.map_or("Open run", |run| {
            if !run.commands.is_empty() && run.status == Status::Done {
                "commands running"
            } else {
                sidebar::status_words(run).unwrap_or("done")
            }
        });
        let trigger = if item.manual {
            "Manual run"
        } else {
            "Scheduled run"
        };
        let time = when(item.at, &saved.spec.timezone);
        h_flex().child(
            Button::new(SharedString::from(format!("result-{}", item.run)))
                .ghost()
                .small()
                .w_full()
                .h(px(28.))
                .accessibility_label(format!(
                    "Open {trigger}: {}, {time}, {state}",
                    saved.spec.name
                ))
                .px_1()
                .child(
                    theme::note(cx)
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(format!("{trigger} · {time}")),
                )
                .children(
                    run.filter(|run| run.status != Status::Moved)
                        .and_then(|run| sidebar::status_mark(run, cx)),
                )
                .child(div().text_size(theme::SMALL).child(state))
                .child(theme::icon(IconName::ChevronRight, cx))
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(id.clone()))),
        )
    }

    fn row(&self, saved: &Automation, app: &Main, cx: &Context<Self>) -> Div {
        let spec = &saved.spec;
        let paused = saved.next_at.is_none();
        let expanded = self.expanded.as_ref() == Some(&saved.id);
        let confirming = self.confirming.as_ref() == Some(&saved.id);
        let running = saved.recent.iter().any(|item| {
            app.list.iter().any(|run| {
                run.id.place == self.place
                    && run.id.id == item.run
                    && (matches!(run.status, Status::Running | Status::Asking)
                        || !run.commands.is_empty())
            })
        });
        let button = |id: &str, label: &'static str| {
            Button::new(SharedString::from(format!("{id}-{}", saved.id)))
                .small()
                .ghost()
                .label(label)
                .disabled(self.busy || self.load_error.is_some())
        };
        let apply = |change: Change| {
            cx.listener(move |this, _, window, cx| this.change(change.clone(), window, cx))
        };
        let edit = saved.clone();
        let toggle = saved.change(if paused {
            Action::Resume
        } else {
            Action::Pause
        });
        let delete = saved.id.clone();
        let actions = h_flex()
            .gap_1()
            .child(
                Button::new(SharedString::from(format!("run-{}", saved.id)))
                    .small()
                    .outline()
                    .label("Run now")
                    .disabled(running || self.busy || self.load_error.is_some())
                    .when(running, |button| {
                        button.tooltip("A run is still working or waiting for you.")
                    })
                    .on_click(apply(saved.run_now())),
            )
            .child(
                button("toggle", if paused { "Resume" } else { "Pause" }).on_click(apply(toggle)),
            )
            .child(button("edit", "Edit").on_click(
                cx.listener(move |this, _, window, cx| this.edit(Some(&edit), None, window, cx)),
            ))
            .child(
                button("delete", "Delete")
                    .text_color(cx.theme().muted_foreground)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.confirming = Some(delete.clone());
                        cx.notify();
                    })),
            );
        let next = saved
            .next_at
            .map(|time| format!("Next: {}", when(time, &spec.timezone)))
            .unwrap_or_else(|| "Paused".into());
        let id = saved.id.clone();
        let history = saved
            .recent
            .iter()
            .take(if expanded { 5 } else { 1 })
            .map(|item| self.result(saved, item, app, cx));
        v_flex()
            .gap_1p5()
            .py_4()
            .border_t_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .justify_between()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(15.))
                            .font_semibold()
                            .child(spec.name.clone()),
                    )
                    .child(
                        theme::note(cx)
                            .when(!paused, |note| note.text_color(cx.theme().foreground))
                            .child(next),
                    ),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        theme::note(cx)
                            .min_w_0()
                            .truncate()
                            .child(Repeat::describe(&spec.cron)),
                    )
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_1p5()
                            .child(theme::icon(IconName::Folder, cx))
                            .child(
                                theme::note(cx).min_w_0().truncate().child(
                                    if self
                                        .project
                                        .as_ref()
                                        .is_some_and(|members| members.len() == 1)
                                    {
                                        location_in_project(&spec.target)
                                    } else {
                                        location(&spec.target)
                                    },
                                ),
                            ),
                    ),
            )
            .children(saved.last_error.as_ref().map(|error| {
                theme::notice(
                    Icon::new(IconName::CircleAlert),
                    cx.theme().warning,
                    format!("Couldn’t start: {error}"),
                    cx,
                )
            }))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_1()
                    .justify_between()
                    .mt_1()
                    .child(actions)
                    .when(saved.recent.len() > 1, |row| {
                        row.child(
                            button(
                                "history",
                                if expanded {
                                    "Show latest only"
                                } else {
                                    "Recent runs"
                                },
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.expanded = (!expanded).then(|| id.clone());
                                    cx.notify();
                                },
                            )),
                        )
                    }),
            )
            .children(history)
            .when(confirming, |row| {
                row.child(
                    h_flex()
                        .flex_wrap()
                        .gap_2()
                        .mt_1()
                        .child(
                            div()
                                .text_sm()
                                .child("Delete this automation? Its runs will stay."),
                        )
                        .child(button("cancel", "Cancel").on_click(cx.listener(
                            |this, _, _, cx| {
                                this.confirming = None;
                                cx.notify();
                            },
                        )))
                        .child(
                            button("confirm", "Delete automation")
                                .danger()
                                .on_click(apply(saved.change(Action::Delete))),
                        ),
                )
            })
    }

    fn overview(&self, app: &Main, cx: &Context<Self>) -> Div {
        let about = match (self.place, self.project.is_some()) {
            (Place::Here, true) => {
                "Each one starts fresh runs in this project on this Mac, even with the app closed. After sleep, each catches up once."
            }
            (Place::Cloud, true) => {
                "Your server starts fresh runs in this project on schedule, even when this Mac is off."
            }
            (Place::Here, false) => {
                "Start a fresh run on this Mac, even with the app closed. After sleep, each automation catches up once."
            }
            (Place::Cloud, false) => {
                "Your server starts a fresh run on schedule, even when this Mac is off."
            }
        };
        let new = Button::new("new-automation")
            .small()
            .primary()
            .icon(IconName::Plus)
            .label("New automation")
            .disabled(self.busy || self.load_error.is_some())
            .on_click(cx.listener(|this, _, window, cx| this.edit(None, None, window, cx)));
        let mut parts = self.pane("Automations", about, Some(new), cx);
        if self.project.is_none() && app.cloud.server.is_some() {
            parts = parts.child(
                h_flex().child(
                    TabBar::new("automation-place")
                        .segmented()
                        .selected_index(usize::from(self.place == Place::Cloud))
                        .children(["This Mac", "Cloud"].map(|name| {
                            Tab::new()
                                .label(name)
                                .aria_label(format!("Automations: {name}"))
                        }))
                        .on_click(cx.listener(|this, index: &usize, window, cx| {
                            let place = if *index == 0 {
                                Place::Here
                            } else {
                                Place::Cloud
                            };
                            if this.busy || this.place == place {
                                return;
                            }
                            this.reset(window, cx);
                            this.place = place;
                            this.examples_open = false;
                            this.expanded = None;
                            this.list = None;
                            this.load_error = None;
                            this.reload(cx);
                        })),
                ),
            );
        }
        if let Some(error) = &self.load_error {
            parts = parts.child(theme::notice(
                Icon::new(IconName::CircleAlert),
                cx.theme().warning,
                error.clone(),
                cx,
            ));
        }
        if let Some(error) = &self.error {
            parts = parts.child(theme::problem(
                "automation-error",
                error.clone(),
                cx.listener(|this, _, _, cx| {
                    this.error = None;
                    cx.notify();
                }),
                cx,
            ));
        }
        match &self.list {
            Some(list) if list.is_empty() && self.load_error.is_none() => {
                parts.child(self.examples(cx))
            }
            Some(list) => parts
                .child(v_flex().children(list.iter().map(|saved| self.row(saved, app, cx))))
                .when(self.load_error.is_none(), |parts| {
                    let show = Button::new("show-examples")
                        .small()
                        .ghost()
                        .label(if self.examples_open {
                            "Hide examples"
                        } else {
                            "Show examples"
                        })
                        .icon(if self.examples_open {
                            IconName::ChevronUp
                        } else {
                            IconName::ChevronDown
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.examples_open = !this.examples_open;
                            cx.notify();
                        }));
                    parts
                        .child(h_flex().child(show))
                        .when(self.examples_open, |parts| parts.child(self.examples(cx)))
                }),
            None if self.load_error.is_none() => {
                parts.child(theme::note(cx).child("Loading automations…"))
            }
            None => parts,
        }
    }
}

impl Render for Page {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(main) = self.main.upgrade() else {
            return div();
        };
        let app = main.read(cx);
        let content = match &self.editor {
            Some(editor) => editor.render(self, app, cx),
            None => settings::scroll("automations-list", &self.scroll, self.overview(app, cx)),
        };
        div().size_full().track_focus(&self.focus).child(content)
    }
}
