//! Each schedule lives where its runs work. A cloud form is tied to the
//! server the user saw, not whichever server might be connected later.

mod editor;

use std::path::Path;
use std::time::Duration;

use anyhow::Context as _;
use api::automation::{
    Action, Automation, Change, Occurrence, Repeat, Spec, Target, local_timezone,
};
use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};
use runner_core::project::Listing;
use service::Status;

use crate::app::{App as Main, folder_name};
use crate::runs::{Listed, Place, RunId};
use crate::{settings, sidebar, theme};
use editor::Editor;

/// How wide the time of the next run is set, so the names start at one place.
const WHEN: Pixels = px(68.);

struct Example {
    icon: Extra,
    name: &'static str,
    about: &'static str,
    prompt: &'static str,
    cron: &'static str,
    /// For a project's conversation, not for a run of its own.
    conversation: bool,
}

const EXAMPLES: [Example; 4] = [
    Example {
        icon: Extra::MessagesSquare,
        name: "Morning check-in",
        about: "What finished, what is stuck and what to do first",
        prompt: "Look at what this project’s runs did since yesterday. Tell me what finished, what is stuck and what needs my answer, then suggest what comes first. Don’t start anything.",
        cron: "0 9 * * 1-5",
        conversation: true,
    },
    Example {
        icon: Extra::GitCompare,
        name: "Morning change review",
        about: "What changed in the last day, and what that may have broken",
        prompt: "Review the last 24 hours of commits. Summarize what changed, then flag likely regressions with file and line references. Don’t change any files.",
        cron: "0 9 * * 1-5",
        conversation: false,
    },
    Example {
        icon: Extra::FlaskConical,
        name: "Overnight test run",
        about: "Every test that fails, with the likely cause and a small fix",
        prompt: "Run the project’s test suite. For each failure, report the exact command, the likely cause and the smallest fix. Don’t edit the project.",
        cron: "0 2 * * *",
        conversation: false,
    },
    Example {
        icon: Extra::BookOpen,
        name: "Weekly release notes",
        about: "A draft of what is new, from the commits of the week",
        prompt: "Draft release notes from the last seven days of commits. Group user-visible changes by feature, fixes and breaking changes. Cite the relevant commits and leave the draft here for review.",
        cron: "0 16 * * 5",
        conversation: false,
    },
];

pub(crate) struct Page {
    main: WeakEntity<Main>,
    focus: FocusHandle,
    place: Place,
    project: Option<Vec<Target>>,
    list: Option<Vec<Automation>>,
    examples_open: bool,
    editor: Option<Editor>,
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

/// A time in milliseconds as it is on this Mac, and the time now.
fn here(at: i64) -> Option<(ZonedDateTime, ZonedDateTime)> {
    let zone = TimeZone::system();
    let now = Timestamp::now().to_zoned_datetime(zone.clone());
    let at = Timestamp::from_millisecond(at).ok()?;
    Some((at.to_zoned_datetime(zone), now))
}

/// How often it runs. The times of another zone than that of this Mac say so.
fn often(spec: &Spec) -> String {
    let (repeat, ..) = Repeat::from_cron(&spec.cron);
    let often = match repeat {
        Repeat::Custom => format!("Custom schedule {}", spec.cron),
        _ => Repeat::describe(&spec.cron),
    };
    let zone = spec.timezone.trim();
    if repeat == Repeat::Hourly || zone == local_timezone() {
        return often;
    }
    match zone.rsplit_once('/') {
        Some((_, city)) => format!("{often} {} time", city.replace('_', " ")),
        None => format!("{often} {zone}"),
    }
}

/// Where it runs, at the end of a sentence. What a project has only one of
/// need not be named in it, nor the `project` itself on its own page.
fn location(target: &Target, named: bool, project: Option<&Listing>) -> String {
    let name = |folder: &str| folder_name(Path::new(folder));
    match target {
        Target::Project { .. } => match project {
            Some(project) => format!("in the conversation of {}", project.title()),
            None => "in the project conversation".into(),
        },
        Target::InProject { .. } => match project {
            Some(project) => format!("in {} without a folder", project.title()),
            None => "without a folder".into(),
        },
        Target::Empty => "without a folder".into(),
        Target::Folder { folder } if named => format!("in {}", name(folder)),
        Target::Folder { .. } => "in the folder itself".into(),
        Target::Worktree { folder, branch } => {
            let copy = match named {
                true => format!("in a copy of {}", name(folder)),
                false => "in a separate copy".into(),
            };
            match branch.as_str() {
                "HEAD" => copy,
                branch => format!("{copy} from {branch}"),
            }
        }
        Target::Repository { branch, .. } if !named => format!("on {branch}"),
        Target::Repository { branch, .. } => {
            format!("in {} on {branch}", crate::projects::source(target))
        }
    }
}

/// How a run that an automation started went, and how long ago that was. Of a
/// `message` to a conversation, which goes on with other things too, it is when
/// that was sent.
fn went(item: &Occurrence, run: Option<&Listed>, message: bool) -> String {
    let at = run
        .filter(|_| !message)
        .map_or(item.at, |run| run.updated_at);
    let ago = |how: &str| match sidebar::ago(at, sidebar::now()) {
        ago if ago == "now" => format!("{how} just now"),
        ago => format!("{how} {ago} ago"),
    };
    let Some(run) = run else {
        return ago(if message { "Sent" } else { "Ran" });
    };
    match run.status {
        Status::Asking => "Needs your answer".into(),
        Status::Running if run.asks => "Needs your answer".into(),
        Status::Running => "Working".into(),
        _ if message => ago("Sent"),
        Status::Done if !run.commands.is_empty() => "Commands running".into(),
        Status::Done => ago("Done"),
        Status::Failed => ago("Failed"),
        Status::Stopped => ago("Stopped"),
        Status::Interrupted | Status::Limit => ago("Stopped early"),
        Status::Moved => "Moved".into(),
    }
}

/// Whether it writes to a project's conversation rather than start runs.
fn writes(saved: &Automation) -> bool {
    matches!(saved.spec.target, Target::Project { .. })
}

/// What can be done with an automation that is not done every day.
fn menu(
    menu: PopupMenu,
    page: &WeakEntity<Page>,
    saved: &Automation,
    earlier: &[(RunId, String)],
) -> PopupMenu {
    let on = |act: fn(&mut Page, &Automation, &mut Window, &mut Context<Page>)| {
        let (page, saved) = (page.clone(), saved.clone());
        move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
            page.update(cx, |page, cx| act(page, &saved, window, cx))
                .ok();
        }
    };
    let toggle = match saved.next_at {
        Some(_) => "Pause",
        None => "Resume",
    };
    let mut menu = menu
        .item(
            PopupMenuItem::new("Edit…").on_click(on(|page, saved, window, cx| {
                page.edit(Some(saved), None, window, cx)
            })),
        )
        .item(PopupMenuItem::new(toggle).on_click(on(Page::toggle)));
    if !earlier.is_empty() {
        menu = menu.separator().label("Earlier runs");
    }
    for (run, said) in earlier {
        let (page, run) = (page.clone(), run.clone());
        menu = menu.item(PopupMenuItem::new(said.clone()).on_click(move |_, _, cx| {
            page.update(cx, |_, cx| cx.emit(run.clone())).ok();
        }));
    }
    menu.separator().item(
        PopupMenuItem::new("Delete…")
            .danger()
            .on_click(on(Page::ask_delete)),
    )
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
            examples_open: false,
            editor: None,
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

    /// The folders or repositories of this page's project, if it is for one.
    fn members(&self) -> impl Iterator<Item = &Target> {
        let scope = self.project.iter().flatten();
        scope.filter(|target| !matches!(target, Target::Project { .. }))
    }

    /// And its conversation, once it is saved.
    fn conversation(&self) -> Option<&Target> {
        let mut scope = self.project.iter().flatten();
        scope.find(|target| matches!(target, Target::Project { .. }))
    }

    /// Whether the form holds something that isn't saved.
    pub(crate) fn unsaved(&self, cx: &App) -> bool {
        self.editor.as_ref().is_some_and(|editor| editor.dirty(cx))
    }

    /// The column of the form. A project has its own title above, so there
    /// this one is as small as the headings of the other tabs.
    fn pane(&self, title: &'static str, about: &'static str, cx: &App) -> Div {
        if self.project.is_none() {
            return settings::pane(title, about, None, cx);
        }
        settings::column()
            .pt(px(20.))
            .pb(px(40.))
            .gap(px(28.))
            .child(settings::section(title, about, None, cx))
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
                        // What can't start comes first, and what is paused last.
                        list.sort_by_key(|saved| {
                            let next = saved.next_at.unwrap_or(i64::MAX);
                            (saved.last_error.is_none(), next)
                        });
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
                .conversation()
                .filter(|_| example.is_some_and(|e| e.conversation))
                .or_else(|| self.project.as_ref()?.first())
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
        self.editor = Some(Editor::new(saved, spec, self, window, cx));
    }

    fn toggle(&mut self, saved: &Automation, window: &mut Window, cx: &mut Context<Self>) {
        let action = match saved.next_at {
            Some(_) => Action::Pause,
            None => Action::Resume,
        };
        self.change(saved.change(action), window, cx);
    }

    fn ask_delete(&mut self, saved: &Automation, window: &mut Window, cx: &mut Context<Self>) {
        let name = &saved.spec.name;
        let words = SharedString::from(match writes(saved) {
            true => format!("“{name}” will not write again. The conversation stays."),
            false => {
                format!("“{name}” will not start again. The runs it started stay in your list.")
            }
        });
        let (page, change) = (cx.weak_entity(), saved.change(Action::Delete));
        // Where the keys go again after the question.
        self.focus.focus(window, cx);
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let (page, change) = (page.clone(), change.clone());
            dialog
                .title("Delete this automation?")
                .description(words.clone())
                .ok_text("Delete automation")
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    page.update(cx, |page, cx| page.change(change.clone(), window, cx))
                        .ok();
                    true
                })
        });
    }

    fn examples(&self, cx: &Context<Self>) -> Div {
        let works = self.project.is_none() || self.members().next().is_some();
        let fits = |example: &Example| match example.conversation {
            true => self.conversation().is_some(),
            false => works,
        };
        let fitting = EXAMPLES.iter().enumerate().filter(|(_, e)| fits(e));
        let rows = fitting.map(|(at, example)| {
            let row = settings::row()
                .child(settings::lane(theme::icon(example.icon, cx).small()))
                .child(settings::words(example.name, example.about, cx))
                .child(
                    theme::note(cx)
                        .flex_none()
                        .child(Repeat::describe(example.cron)),
                );
            let open = Button::new(("example", at))
                .accessibility_label(example.name)
                .disabled(self.busy)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.edit(None, Some(example), window, cx)
                }));
            settings::opens(row, open)
        });
        settings::section(
            "Start from an example",
            "You can change all of it before you save.",
            None,
            cx,
        )
        .child(settings::rows(rows, cx))
    }

    /// When the next run starts, as in a timetable: the time over the day.
    fn next(&self, next: Option<i64>, cx: &App) -> Div {
        let lane = v_flex().self_start().flex_none().w(WHEN);
        let day = |day: String| theme::note(cx).line_height(px(17.)).child(day);
        let Some((at, now)) = next.and_then(here) else {
            let paused = h_flex().h(px(22.)).child(theme::icon(Extra::Pause, cx));
            return lane.child(paused).child(day("Paused".into()));
        };
        let time = settings::numeral(div())
            .text_size(px(15.))
            .line_height(px(22.))
            .font_semibold()
            .child(at.strftime("%H:%M").to_string());
        lane.child(time)
            .child(day(match (at.date() - now.date()).get_days() {
                0 => "Today".into(),
                1 => "Tomorrow".into(),
                2..=6 => at.strftime("%A").to_string(),
                _ => at.strftime("%-d %b").to_string(),
            }))
    }

    /// How the last run went, which opens it.
    fn last(&self, saved: &Automation, app: &Main, cx: &Context<Self>) -> Option<Div> {
        let item = saved.recent.first()?;
        let (id, run) = self.run(item, app);
        let said = went(item, run, writes(saved));
        let what = match writes(saved) {
            true => "the conversation",
            false => "the last run",
        };
        let mark = match run {
            Some(run) if run.status == Status::Moved => None,
            Some(run) if run.status == Status::Done && run.commands.is_empty() => {
                Some(theme::icon(IconName::Check, cx).into_any_element())
            }
            Some(run) => sidebar::status_mark(run, cx),
            None => None,
        };
        let asks = run.is_some_and(|run| run.asks || run.status == Status::Asking);
        let open = Button::new(SharedString::from(format!("result-{}", item.run)))
            .ghost()
            .small()
            .accessibility_label(format!("Open {what} of {}. {said}", saved.spec.name))
            .tooltip(match writes(saved) {
                true => "Open the conversation",
                false => "Open this run",
            })
            .children(mark)
            .child(
                theme::note(cx)
                    .when(asks, |note| note.text_color(cx.theme().foreground))
                    .child(said),
            )
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(id.clone())));
        // So that its text, not its edge, is level with the text above it.
        Some(settings::buttons().mx(px(-8.)).child(open))
    }

    fn run<'a>(&self, item: &Occurrence, app: &'a Main) -> (RunId, Option<&'a Listed>) {
        let id = RunId {
            id: item.run.clone(),
            place: self.place,
        };
        let run = app.list.iter().find(|run| run.id == id);
        (id, run)
    }

    /// Why it couldn't start, and the way to put that right.
    fn trouble(&self, saved: &Automation, why: &str, cx: &Context<Self>) -> Div {
        const SAID: &str = "Couldn’t start.";
        let theme = cx.theme();
        let head = HighlightStyle {
            color: Some(theme.warning),
            font_weight: Some(FontWeight::MEDIUM),
            ..Default::default()
        };
        let text =
            StyledText::new(format!("{SAID} {why}")).with_highlights([(0..SAID.len(), head)]);
        let folder = why.contains("folder");
        let fix = Button::new(SharedString::from(format!("fix-{}", saved.id)))
            .small()
            .outline()
            .label(if folder {
                "Choose a folder…"
            } else {
                "Edit…"
            })
            .disabled(self.busy || self.load_error.is_some());
        let saved = saved.clone();
        let fix = fix.on_click(cx.listener(move |this, _, window, cx| {
            this.edit(Some(&saved), None, window, cx);
            if folder {
                this.browse(window, cx);
            }
        }));
        v_flex()
            .pl(px(14.) + WHEN + px(10.))
            .pr(px(14.))
            .pb(px(13.))
            .gap(px(8.))
            .child(
                div()
                    .text_size(theme::SMALL)
                    .line_height(px(17.))
                    .child(text),
            )
            .child(h_flex().child(settings::buttons().child(fix)))
    }

    fn row(&self, saved: &Automation, app: &Main, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let spec = &saved.spec;
        let still = self.busy || self.load_error.is_some();
        let running = saved.recent.iter().any(|item| {
            self.run(item, app).1.is_some_and(|run| {
                matches!(run.status, Status::Running | Status::Asking) || !run.commands.is_empty()
            })
        });
        let now = saved.run_now();
        let run = Button::new(SharedString::from(format!("run-{}", saved.id)))
            .small()
            .ghost()
            .icon(theme::icon(Extra::Play, cx))
            .accessibility_label(format!("Run {} now", spec.name))
            .tooltip(match running {
                true => "A run is still working or waiting for you",
                false => "Run now",
            })
            .disabled(running || still)
            .on_click(cx.listener(move |this, _, window, cx| this.change(now.clone(), window, cx)));
        let earlier = saved.recent.iter().skip(1).map(|item| {
            let (id, run) = self.run(item, app);
            (id, went(item, run, writes(saved)))
        });
        let earlier: Vec<_> = earlier.collect();
        let (page, one) = (cx.weak_entity(), saved.clone());
        let more = Button::new(SharedString::from(format!("more-{}", saved.id)))
            .small()
            .ghost()
            .icon(theme::icon(IconName::Ellipsis, cx))
            .accessibility_label(format!("More for {}", spec.name))
            .tooltip("More")
            .disabled(still)
            .dropdown_menu_with_anchor(Anchor::TopRight, move |it, _, _| {
                menu(it, &page, &one, &earlier)
            });
        let mut projects = app.projects.at(self.place).iter();
        let project = projects.find(|project| spec.target.is_in(project));
        let put_away = project.is_some_and(|project| project.archived);
        let next = saved.next_at.filter(|_| !put_away);
        let named = self.project.is_none() || self.members().count() > 1;
        let place = location(
            &spec.target,
            named,
            project.filter(|_| self.project.is_none()),
        );
        let why = match put_away && saved.next_at.is_some() {
            true => ", paused while its project is archived",
            false => "",
        };
        let about = format!("{}, {place}{why}", often(spec));
        let words = settings::words(spec.name.clone(), about, cx)
            .min_w(px(180.))
            .when(next.is_none(), |words| {
                words.text_color(theme.muted_foreground)
            });
        let parts = settings::row()
            .child(self.next(next, cx))
            .child(
                // Where there is no room beside it, how it went is under it.
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .flex_wrap()
                    .gap_x(px(12.))
                    .gap_y(px(2.))
                    .child(words)
                    .children(self.last(saved, app, cx)),
            )
            .child(settings::buttons().gap(px(2.)).child(run).child(more));
        let trouble = saved.last_error.as_ref();
        let trouble = trouble.map(|why| self.trouble(saved, why, cx));
        let one = saved.clone();
        let open = Button::new(SharedString::from(format!("edit-{}", saved.id)))
            .accessibility_label(format!("Edit {}", spec.name))
            .disabled(still)
            .on_click(
                cx.listener(move |this, _, window, cx| this.edit(Some(&one), None, window, cx)),
            );
        settings::opens(v_flex().child(parts).children(trouble), open)
    }

    /// Whether those of this Mac are shown, or those of the server.
    fn places(&self, cx: &Context<Self>) -> Div {
        let tabs = ["This Mac", "Cloud"].map(|name| {
            Tab::new()
                .label(name)
                .aria_label(format!("Automations: {name}"))
        });
        h_flex().child(
            TabBar::new("automation-place")
                .segmented()
                .selected_index(usize::from(self.in_cloud()))
                .children(tabs)
                .on_click(cx.listener(|this, at: &usize, window, cx| {
                    let place = match at {
                        0 => Place::Here,
                        _ => Place::Cloud,
                    };
                    if this.busy || this.place == place {
                        return;
                    }
                    this.reset(window, cx);
                    this.place = place;
                    this.examples_open = false;
                    this.list = None;
                    this.load_error = None;
                    this.reload(cx);
                })),
        )
    }

    fn overview(&self, app: &Main, cx: &Context<Self>) -> Div {
        let about = match (self.place, self.project.is_some()) {
            (Place::Here, true) => {
                "Fresh runs in this project, or messages to its conversation, even with the app closed. After sleep, each one catches up once."
            }
            (Place::Cloud, true) => {
                "Fresh runs in this project, or messages to its conversation, even when this Mac is off."
            }
            (Place::Here, false) => {
                "Fresh runs on this Mac, even with the app closed. After sleep, each one catches up once."
            }
            (Place::Cloud, false) => "Fresh runs on your server, even when this Mac is off.",
        };
        let new = Button::new("new-automation")
            .small()
            .primary()
            .icon(IconName::Plus)
            .label("New automation")
            .disabled(self.busy || self.load_error.is_some())
            .on_click(cx.listener(|this, _, window, cx| this.edit(None, None, window, cx)));
        let parts = match self.project {
            None => settings::pane("Automations", about, Some(new), cx),
            // The name of its tab is right above.
            Some(_) => settings::column()
                .pt(px(20.))
                .pb(px(40.))
                .gap(px(20.))
                .child(
                    h_flex()
                        .items_start()
                        .gap(px(20.))
                        .child(
                            theme::note(cx)
                                .flex_1()
                                .min_w_0()
                                .line_height(px(17.))
                                .child(about),
                        )
                        .child(new),
                ),
        };
        let unread = self.load_error.clone().map(|error| {
            theme::notice(
                Icon::new(IconName::CircleAlert),
                cx.theme().warning,
                error,
                cx,
            )
        });
        let problem = self.error.clone().map(|error| {
            let close = cx.listener(|this, _, _, cx| {
                this.error = None;
                cx.notify();
            });
            theme::problem("automation-error", error, close, cx)
        });
        let both = self.project.is_none() && app.cloud.server.is_some();
        let mut list = v_flex()
            .gap(px(12.))
            .children(both.then(|| self.places(cx)))
            .children(unread)
            .children(problem);
        let known = self.load_error.is_none();
        let Some(saved) = &self.list else {
            let loading = theme::note(cx).child("Loading automations…");
            return parts.child(list.when(known, |list| list.child(loading)));
        };
        if !saved.is_empty() {
            let rows = saved.iter().map(|saved| self.row(saved, app, cx));
            list = list.child(settings::rows(rows, cx));
        }
        let show = (!saved.is_empty() && known).then(|| {
            let (label, icon) = match self.examples_open {
                true => ("Hide examples", IconName::ChevronUp),
                false => ("Show examples", IconName::ChevronDown),
            };
            let show = Button::new("show-examples")
                .small()
                .ghost()
                .text_color(cx.theme().muted_foreground)
                .icon(theme::icon(icon, cx))
                .label(label)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.examples_open = !this.examples_open;
                    cx.notify();
                }));
            h_flex().mx(px(-8.)).child(show)
        });
        parts
            .child(list.children(show))
            .when(known && (saved.is_empty() || self.examples_open), |parts| {
                parts.child(self.examples(cx))
            })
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
