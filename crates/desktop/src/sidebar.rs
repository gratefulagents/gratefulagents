//! The left side of the window: where to go, and the runs by folder.

use std::rc::Rc;

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::sidebar::{
    Sidebar, SidebarCollapsible, SidebarItem, SidebarMenu, SidebarMenuItem,
};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Collapsible, Icon, IconName, Sizable as _, StyledExt as _, TitleBar, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use service::Status;

use crate::app::{App, FindRun, NewRun, ToggleSidebar};
use crate::runs::{Listed, Place};
use crate::theme::{self, Spinner};
use crate::{manage, panes, settings};

/// How many runs of a folder are listed at first, and how many more at a time.
const FEW: usize = 6;
const MORE: usize = 20;

/// The runs of one folder, of one repository in the cloud, or those here
/// without a folder.
struct Project<'a> {
    /// What tells it from the others: its folder or repository.
    key: &'a str,
    /// Its short name.
    name: String,
    runs: Vec<&'a Listed>,
}

/// `runs`, newest first, by folder or repository, the latest one used first.
fn projects(runs: &[Listed]) -> Vec<Project<'_>> {
    let mut projects: Vec<Project> = Vec::new();
    for run in runs {
        // A cloud run's source is its repository and branch.
        let key = match run.id.place {
            Place::Here => &*run.source,
            Place::Cloud => run.source.split(" · ").next().unwrap_or(&run.source),
        };
        match projects.iter_mut().find(|project| {
            let first = project.runs[0];
            if let (Some((repo, _)), Some((other, _))) = (&first.repository, &run.repository) {
                api::repository(repo) == api::repository(other)
            } else {
                first.id.place == run.id.place && project.key == key
            }
        }) {
            Some(project) => project.runs.push(run),
            None => projects.push(Project {
                key,
                name: key.rsplit('/').next().unwrap_or(key).to_owned(),
                runs: vec![run],
            }),
        }
    }
    // Two of the same name also say what they are in.
    let names: Vec<String> = projects.iter().map(|one| one.name.clone()).collect();
    for project in &mut projects {
        if names.iter().filter(|name| **name == project.name).count() > 1 {
            let mut parts: Vec<&str> = project.key.rsplit('/').take(2).collect();
            parts.reverse();
            project.name = parts.join("/");
        }
    }
    projects
}

/// How long ago `then` was, in a few letters. Both in milliseconds.
pub fn ago(then: i64, now: i64) -> String {
    let minutes = (now - then).max(0) / 60_000;
    match minutes {
        0 => "now".into(),
        1..60 => format!("{minutes}m"),
        60..1440 => format!("{}h", minutes / 60),
        1440..10080 => format!("{}d", minutes / 1440),
        _ => format!("{}w", minutes / 10080),
    }
}

pub fn now() -> i64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.map_or(0, |since| since.as_millis() as i64)
}

/// How a run is, in words, when it is not simply done.
pub fn status_words(run: &Listed) -> Option<&'static str> {
    api::Status::from(run.status).words(run.asks)
}

/// How a run is, as a small sign, when it is not simply over.
pub fn status_mark(run: &Listed, cx: &gpui_kit::App) -> Option<AnyElement> {
    let theme = cx.theme();
    let mark = match run.status {
        Status::Running if !run.asks => Spinner::new().xsmall().into_any_element(),
        Status::Running | Status::Asking => theme::dot(theme.warning).into_any_element(),
        Status::Failed => Icon::new(IconName::CircleX)
            .xsmall()
            .text_color(theme.danger)
            .into_any_element(),
        Status::Interrupted | Status::Limit => Icon::new(IconName::CircleAlert)
            .xsmall()
            .text_color(theme.warning)
            .into_any_element(),
        // In place of when it was last at work, quietly, as it goes on
        // elsewhere.
        Status::Moved => return Some(theme::note(cx).child("moved").into_any_element()),
        Status::Done | Status::Stopped => return None,
    };
    let mut words = status_words(run).unwrap_or_default().to_owned();
    words[..1].make_ascii_uppercase();
    let words = SharedString::from(words);
    let mark = div()
        .id("status")
        .flex()
        .flex_none()
        .w(px(14.))
        .justify_center()
        .tooltip(move |window, cx| Tooltip::new(words.clone()).build(window, cx))
        .child(mark);
    Some(mark.into_any_element())
}

/// The sign of a run that works in a copy of its folder.
pub fn copy_mark(cx: &gpui_kit::App) -> impl IntoElement + use<> {
    div()
        .id("in-a-copy")
        .tooltip(|window, cx| Tooltip::new("In a separate copy").build(window, cx))
        .child(theme::icon(Extra::GitBranch, cx))
}

/// The signs at the end of a run's row: where it works, and how it is or when
/// it was last at work.
pub fn signs(run: &Listed, now: i64, cx: &gpui_kit::App) -> Div {
    h_flex()
        .flex_none()
        .gap_1p5()
        .when(run.id.place == Place::Cloud, |this| {
            this.child(settings::cloud_mark(cx))
        })
        .when(run.worktree.is_some(), |this| this.child(copy_mark(cx)))
        .child(status_mark(run, cx).unwrap_or_else(|| {
            let ago = ago(run.updated_at, now);
            theme::note(cx).child(ago).into_any_element()
        }))
}

type Draw = Rc<dyn Fn(&mut Window, &mut gpui_kit::App) -> AnyElement>;

/// One folder's runs in the sidebar, under its name.
#[derive(Clone)]
struct Group {
    heading: Draw,
    menu: Option<SidebarMenu>,
}

impl Collapsible for Group {
    fn is_collapsed(&self) -> bool {
        false
    }

    fn collapsed(self, _: bool) -> Self {
        self
    }
}

impl SidebarItem for Group {
    fn render(
        self,
        id: impl Into<ElementId>,
        window: &mut Window,
        cx: &mut gpui_kit::App,
    ) -> impl IntoElement {
        let id = id.into();
        v_flex()
            .id(id.clone())
            .pb(px(14.))
            .child((self.heading)(window, cx))
            .children(self.menu.map(|menu| {
                SidebarItem::render(menu, format!("{id}-runs"), window, cx).into_any_element()
            }))
    }
}

impl App {
    pub(crate) fn render_sidebar(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let shown = self.shown.as_ref().map(|shown| shown.read(cx).run.clone());
        let shown = shown.filter(|_| self.page.is_none());
        let opened = self.open_project(cx);
        let now = now();
        let groups: Vec<Group> = projects(&self.list)
            .into_iter()
            .map(|project| {
                let key = SharedString::from(project.key.to_owned());
                let folded = self.folded.contains(&key);
                let most = self.listed_more.get(&key).copied().unwrap_or(FEW);
                let here = opened
                    .as_ref()
                    .is_some_and(|id| project.runs.iter().any(|run| run.id == *id));
                // One that works, or needs the user, is always listed, as is
                // the project's conversation.
                let listed = |(at, run): &(usize, &Listed)| {
                    *at < most
                        || run.coordinator
                        || matches!(run.status, Status::Running | Status::Asking)
                        || shown.as_ref() == Some(&run.id)
                };
                let mut runs: Vec<&Listed> = project
                    .runs
                    .iter()
                    .copied()
                    .enumerate()
                    .filter(listed)
                    .map(|(_, run)| run)
                    .collect();
                // It stays on top, however long ago it was used.
                runs.sort_by_key(|run| !run.coordinator);
                let left = project.runs.len() - runs.len();
                let mut items: Vec<SidebarMenuItem> = runs
                    .into_iter()
                    .map(|run| self.render_listed(run, shown.as_ref() == Some(&run.id), now, cx))
                    .collect();
                if left > 0 {
                    let key = key.clone();
                    items.push(
                        SidebarMenuItem::new(format!("Show more ({left})"))
                            .id("more")
                            .text_color(cx.theme().muted_foreground)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                *this.listed_more.entry(key.clone()).or_insert(FEW) += MORE;
                                cx.notify();
                            })),
                    );
                }
                Group {
                    heading: self.render_project(&project, key, folded, here, cx),
                    menu: (!folded).then(|| SidebarMenu::new().gap(px(1.)).children(items)),
                }
            })
            .collect();
        let none = groups.is_empty();
        Sidebar::new("runs")
            .collapsible(SidebarCollapsible::Offcanvas)
            .collapsed(self.sidebar_hidden)
            .w(theme::SIDEBAR)
            .header(self.render_places(none, window, cx))
            .children(groups)
            .footer(self.render_account(cx))
    }

    fn render_listed(
        &self,
        run: &Listed,
        active: bool,
        now: i64,
        cx: &mut Context<Self>,
    ) -> SidebarMenuItem {
        let id = run.id.clone();
        let asking = run.asks;
        let how = match status_words(run) {
            Some(words) => format!("{}, {words}", run.title),
            None => run.title.clone(),
        };
        let marked = run.clone();
        // Neither has a checkout that could go elsewhere.
        let fixed = run.plain || run.coordinator;
        let (app, managed) = (cx.entity().downgrade(), run.id.clone());
        let theme = cx.theme();
        let several = self.panes.on;
        // A thin line marks those in a pane.
        let there = self.panes.layout.count() > 1 && self.page.is_none();
        let there = there && self.panes.layout.has(&Some(id.clone()));
        let line = match active {
            true => theme.foreground,
            false => theme.ring.opacity(0.6),
        };
        SidebarMenuItem::new(run.title.clone())
            .id(SharedString::from(run.id.id.clone()))
            .accessibility_label(how)
            .active(active)
            .when(run.coordinator, |this| {
                this.icon(Icon::new(Extra::MessagesSquare).xsmall())
            })
            .when(asking, |this| {
                this.text_color(theme.sidebar_accent_foreground)
            })
            .when(there, |this| {
                this.border_l_2()
                    .border_color(line)
                    .rounded_l_none()
                    // With it, the name is as far in as the others.
                    .pl(px(5.5))
            })
            .on_click(cx.listener(move |this, click: &ClickEvent, window, cx| {
                match several && click.modifiers().platform {
                    true => this.open_beside(id.clone(), window, cx),
                    false => this.show(Some(id.clone()), window, cx),
                }
            }))
            .context_menu(move |menu, _, _| {
                let menu = match several {
                    true => panes::beside_menu(menu, &app, &managed),
                    false => menu,
                };
                manage::run_menu(menu, &app, &managed, fixed)
            })
            .suffix(move |_, cx| signs(&marked, now, cx))
    }

    /// Open a project, fold its runs away or start another one in it. `here`
    /// is whether its page is what the window shows.
    fn render_project(
        &self,
        project: &Project,
        key: SharedString,
        folded: bool,
        here: bool,
        cx: &mut Context<Self>,
    ) -> Draw {
        let name = SharedString::from(project.name.clone());
        let full = SharedString::from(project.key.to_owned());
        // Another one here is for the same folder, or for none as these are.
        let local = project.runs.iter().find(|run| run.id.place == Place::Here);
        let folder = local.map(|run| run.folder.clone());
        let anchor = project.runs[0];
        let open = (!anchor.plain).then(|| anchor.id.clone());
        // What is folded away must not hide that a run waits for the user.
        let waiting = project.runs.iter().filter(|run| run.asks).count();
        let waiting = (folded && waiting > 0).then(|| match waiting {
            1 => SharedString::from("1 run needs you"),
            _ => format!("{waiting} runs need you").into(),
        });
        let (runs, new, hint) = match folder {
            Some(None) => (
                "Runs without a folder".into(),
                "New run without a folder".into(),
                "New run without a folder",
            ),
            _ => (
                format!("Runs in {full}"),
                format!("New run in {name}"),
                "New run in this folder",
            ),
        };
        let (runs, new) = (SharedString::from(runs), SharedString::from(new));
        let app = cx.entity().downgrade();
        Rc::new(move |_, cx| {
            let theme = cx.theme();
            let (fold, start) = (app.clone(), app.clone());
            let (show, open) = (app.clone(), open.clone());
            let (key, folder, full) = (key.clone(), folder.clone(), full.clone());
            let waiting = waiting.clone();
            // A project can be opened, so its name reads as one of the places.
            let color = match (here, open.is_some()) {
                (true, _) => theme.sidebar_accent_foreground,
                (false, true) => theme.sidebar_foreground,
                (false, false) => theme.muted_foreground,
            };
            let opens = open.is_some();
            let fold_key = key.clone();
            let collapse = move |_: &ClickEvent, _: &mut Window, cx: &mut gpui_kit::App| {
                fold.update(cx, |this, cx| {
                    if !this.folded.remove(&fold_key) {
                        this.folded.insert(fold_key.clone());
                    }
                    cx.notify();
                })
                .ok();
            };
            h_flex()
                .group("project")
                .h(px(26.))
                .w_full()
                .pr_2()
                .gap_1()
                .rounded(theme.radius)
                .when(here, |row| row.bg(theme.sidebar_accent))
                .when(opens, |row| {
                    row.child(
                        Button::new(SharedString::from(format!("fold-{full}")))
                            .ghost()
                            .xsmall()
                            .icon(if folded {
                                IconName::ChevronRight
                            } else {
                                IconName::ChevronDown
                            })
                            .accessibility_label(runs.clone())
                            .tooltip(if folded { "Show runs" } else { "Hide runs" })
                            .on_click(collapse.clone()),
                    )
                })
                .child(
                    Button::new(SharedString::from(format!("project-{key}")))
                        .ghost()
                        .xsmall()
                        .accessibility_label(if opens {
                            SharedString::from(format!("Open project: {name}"))
                        } else {
                            runs.clone()
                        })
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .px(px(2.))
                        .tooltip(full.clone())
                        .on_click(move |click, window, cx| {
                            if let Some(run) = &open {
                                show.update(cx, |this, cx| {
                                    this.show_project(run, None, window, cx)
                                })
                                .ok();
                            } else {
                                collapse(click, window, cx);
                            }
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(theme::SMALL)
                                .text_color(color)
                                .when(opens, |this| this.font_medium())
                                .child(name.clone()),
                        )
                        .when(folded && folder == Some(None), |this| {
                            this.child(Icon::new(IconName::ChevronRight).xsmall())
                        }),
                )
                .children(waiting.map(|words| {
                    let label = words.clone();
                    div()
                        .id(SharedString::from(format!("waiting-{key}")))
                        .flex_none()
                        .role(Role::Status)
                        .aria_label(label)
                        .tooltip(move |window, cx| Tooltip::new(words.clone()).build(window, cx))
                        .child(theme::dot(theme.warning))
                }))
                .children(folder.map(|folder| {
                    div()
                        .invisible()
                        .group_hover("project", |this| this.visible())
                        .child(
                            Button::new(SharedString::from(format!("new-in-{name}")))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Plus)
                                .accessibility_label(new.clone())
                                .tooltip(hint)
                                .on_click(move |_, window, cx| {
                                    let folder = folder.clone();
                                    start
                                        .update(cx, |this, cx| {
                                            this.start_in(folder, window, cx);
                                        })
                                        .ok();
                                }),
                        )
                }))
                .into_any_element()
        })
    }

    /// The top of the sidebar: finding a run, and where else to go.
    fn render_places(&self, none: bool, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let page = self.page.as_ref().map(|(page, _)| *page);
        let hint = |action: &dyn Action, window: &Window| {
            let hint = Kbd::binding_for_action(action, None, window);
            hint.map(|hint| {
                div()
                    .text_color(theme.muted_foreground)
                    .child(hint.appearance(false))
            })
        };
        let home = self.shown.is_none() && page.is_none();
        let new_run = Kbd::binding_for_action(&NewRun, None, window);
        let nav = SidebarMenu::new()
            .gap(px(1.))
            .child(
                SidebarMenuItem::new("New run")
                    .id("new-run")
                    .icon(Icon::new(Extra::SquarePen).small())
                    .active(home)
                    .on_click(cx.listener(|this, _, window, cx| this.new_run(window, cx)))
                    .suffix(move |_, cx| {
                        let hint = new_run.clone().map(|hint| hint.appearance(false));
                        theme::note(cx).children(hint)
                    }),
            )
            .child(
                SidebarMenuItem::new("Automations")
                    .id("automations")
                    .icon(Icon::new(Extra::Clock).small())
                    .active(page == Some("Automations"))
                    .on_click(cx.listener(|this, _, window, cx| this.show_automations(window, cx))),
            )
            .child(
                SidebarMenuItem::new("Plugins")
                    .id("plugins")
                    .icon(Icon::new(Extra::Plug).small())
                    .active(page == Some("Plugins"))
                    .on_click(cx.listener(|this, _, window, cx| this.show_plugins(window, cx))),
            )
            .child(
                SidebarMenuItem::new("Cloud")
                    .id("cloud")
                    .icon(settings::cloud_icon().small())
                    .active(page == Some("Cloud"))
                    .on_click(cx.listener(|this, _, window, cx| this.show_cloud(window, cx))),
            );
        let find = h_flex()
            .id("find")
            .role(Role::Button)
            .aria_label("Find a run")
            .tab_index(0)
            .w_full()
            .h(px(28.))
            .px_2()
            .gap_2()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .text_sm()
            .text_color(theme.muted_foreground)
            .cursor_pointer()
            .hover(|this| this.border_color(theme.input))
            .focus_visible(|this| this.border_color(theme.ring))
            .on_click(cx.listener(|this, _, window, cx| this.find_run(window, cx)))
            .child(Icon::new(IconName::Search).xsmall())
            .child(div().flex_1().child("Find a run"))
            .children(hint(&FindRun, window));
        v_flex()
            .w_full()
            .mt(rems(-0.75))
            .child(
                // Beside the window's own buttons.
                TitleBar::new()
                    .window_controls(false)
                    .h(theme::BAR)
                    .mx(rems(-0.75))
                    .border_b_0()
                    .bg(theme.sidebar)
                    .child(
                        h_flex()
                            .w_full()
                            .justify_end()
                            .pr_2()
                            .child(self.render_toggle(cx)),
                    ),
            )
            .child(find)
            .child(
                div()
                    .pt(px(10.))
                    .child(SidebarItem::render(nav, "places", window, cx)),
            )
            .child(
                div()
                    .mt(px(12.))
                    .mx(rems(-0.75))
                    .h_px()
                    .bg(theme.sidebar_border),
            )
            .when(none, |this| {
                this.child(theme::note(cx).pt_3().px_2().child("No runs yet"))
            })
    }

    /// The button that hides the sidebar, or shows it again.
    pub(crate) fn render_toggle(&self, cx: &mut Context<Self>) -> Button {
        let label = match self.sidebar_hidden {
            true => "Show the sidebar",
            false => "Hide the sidebar",
        };
        Button::new("toggle-sidebar")
            .ghost()
            .small()
            .icon(Icon::new(IconName::PanelLeft).text_color(cx.theme().muted_foreground))
            .accessibility_label(label)
            .tooltip_with_action(label, &ToggleSidebar, None)
            .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx)))
    }

    /// The switch for telling the user about runs while they are away.
    fn render_notices(&self, cx: &mut Context<Self>) -> Button {
        let (icon, label) = match self.notices.on {
            true => (
                Icon::new(IconName::Bell),
                "Stop telling me when a run is done or needs me",
            ),
            false => (
                Icon::new(Extra::BellOff),
                "Tell me when a run is done or needs me",
            ),
        };
        Button::new("notices")
            .ghost()
            .small()
            .icon(theme::icon(icon, cx))
            .accessibility_label(label)
            .tooltip(label)
            .on_click(cx.listener(|this, _, _, cx| this.switch_notices(cx)))
    }

    /// The bottom of the sidebar: the server if it is away, settings,
    /// notifications and the look.
    fn render_account(&self, cx: &mut Context<Self>) -> Div {
        let dark = cx.theme().is_dark();
        let look = match dark {
            true => "Use the light look",
            false => "Use the dark look",
        };
        v_flex()
            .w(theme::SIDEBAR)
            .mx(rems(-0.75))
            .mb(rems(-0.75))
            .px(rems(0.75))
            .py(px(8.))
            .gap_2()
            .border_t_1()
            .border_color(cx.theme().sidebar_border)
            .children(settings::reach_line(&self.cloud, cx))
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .child(
                        Button::new("settings")
                            .ghost()
                            .small()
                            .icon(theme::icon(IconName::Settings, cx))
                            .label("Settings")
                            .tooltip("Accounts and subscription usage  ⌘,")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.open_settings(window, cx)),
                            ),
                    )
                    .child(
                        h_flex().child(self.render_notices(cx)).child(
                            Button::new("look")
                                .ghost()
                                .small()
                                .icon(theme::icon(
                                    match dark {
                                        true => IconName::Sun,
                                        false => IconName::Moon,
                                    },
                                    cx,
                                ))
                                .accessibility_label(look)
                                .tooltip(look)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let switched = theme::switch(cx).map_err(anyhow::Error::from);
                                    this.done(switched, cx);
                                })),
                        ),
                    ),
            )
            .font_normal()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use service::Status;

    use super::{ago, projects};
    use crate::folders::NO_FOLDER;
    use crate::runs::{Listed, Place, RunId};

    fn run(id: &str, place: Place, source: &str) -> Listed {
        let folder = PathBuf::from(source);
        Listed {
            id: RunId {
                place,
                id: id.into(),
            },
            title: id.into(),
            source: source.into(),
            plain: source == NO_FOLDER,
            folder: (place == Place::Here && source != NO_FOLDER).then_some(folder),
            repository: None,
            coordinator: false,
            workspace: None,
            worktree: None,
            model: String::new(),
            effort: None,
            status: Status::Done,
            asks: false,
            problem: None,
            commands: Vec::new(),
            subagent_names: Default::default(),
            unread: false,
            updated_at: 0,
        }
    }

    #[test]
    fn runs_are_listed_by_folder_in_the_order_they_were_used() {
        let runs = [
            run("1", Place::Here, "~/code/site"),
            run("2", Place::Here, "~/code/almanac"),
            run("3", Place::Cloud, "github.com/me/almanac · main"),
            run("4", Place::Here, "~/code/site"),
            run("5", Place::Cloud, "github.com/me/almanac · next"),
            run("6", Place::Here, NO_FOLDER),
            run("7", Place::Here, NO_FOLDER),
        ];
        let projects = projects(&runs);
        let seen: Vec<(&str, Vec<&str>)> = projects
            .iter()
            .map(|one| {
                let runs = one.runs.iter().map(|run| &*run.title).collect();
                (&*one.name, runs)
            })
            .collect();
        assert_eq!(
            seen,
            [
                ("site", vec!["1", "4"]),
                ("code/almanac", vec!["2"]),
                ("me/almanac", vec!["3", "5"]),
                ("No folder", vec!["6", "7"]),
            ]
        );
    }

    #[test]
    fn times_are_short() {
        let minute = 60_000;
        for (minutes, wanted) in [
            (-5, "now"),
            (0, "now"),
            (59, "59m"),
            (60, "1h"),
            (60 * 24, "1d"),
            (60 * 24 * 7, "1w"),
            (60 * 24 * 80, "11w"),
        ] {
            assert_eq!(ago(0, minutes * minute), wanted);
        }
    }
}
