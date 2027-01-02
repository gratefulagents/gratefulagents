//! The left side of the window: where to go, and the runs by project. Its rows
//! are all set alike: a mark in a lane of its own, right under the window's
//! red button, and then the name, so both can be read down at a glance.

use std::rc::Rc;

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants as _};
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
use runner_core::project::Listing;
use service::Status;

use crate::app::{App, FindRun, NewRun, ToggleSidebar, at_work};
use crate::projects::Catalog;
use crate::runs::{Listed, Place};
use crate::theme::{self, Spinner};
use crate::{manage, panes, settings};

/// How many runs of a folder are listed at first, and how many more at a time.
const FEW: usize = 6;
const MORE: usize = 20;

/// The lane of the marks.
const LANE: Pixels = px(16.);
/// From the edge of a row to its mark, from that to the name, and from what is
/// at the end to the other edge.
const GAP: Pixels = px(6.);
/// The column of times at the end, and how wide it is where a word is in it.
const TIME: Pixels = px(27.);
const WORD: Pixels = px(40.);
/// The column before it, of the sign of a run in a copy.
const COPY: Pixels = px(12.);
/// The room between two rows, each as high as the kit makes it: 28 points from
/// one to the next.
const BETWEEN: Pixels = px(1.75);

/// Unsaved folders and repositories still open just like projects.
struct Project<'a> {
    place: Place,
    listing: Option<&'a Listing>,
    key: String,
    source: String,
    name: String,
    runs: Vec<&'a Listed>,
}

/// Newest activity first; also show saved projects with no runs.
fn projects<'a>(runs: &'a [Listed], catalog: &'a Catalog) -> Vec<Project<'a>> {
    let mut projects: Vec<Project> = Vec::new();
    for run in runs {
        let place = run.id.place;
        let listing = catalog.for_run(run);
        let source = match &run.repository {
            Some((repo, _)) => api::repository(repo)
                .trim_start_matches("https://")
                .to_owned(),
            None if place == Place::Cloud => run
                .source
                .split(" · ")
                .next()
                .unwrap_or_default()
                .to_owned(),
            None => run.source.clone(),
        };
        let key = listing.map_or(&source, |p| &p.id);
        match projects
            .iter_mut()
            .find(|p| p.place == place && p.key == *key)
        {
            Some(project) => project.runs.push(run),
            None => projects.push(Project {
                place,
                listing,
                key: key.clone(),
                name: listing.map_or_else(
                    || source.rsplit('/').next().unwrap_or(&source).to_owned(),
                    Listing::title,
                ),
                source,
                runs: vec![run],
            }),
        }
    }
    for place in [Place::Here, Place::Cloud] {
        for saved in catalog.at(place) {
            if projects
                .iter()
                .any(|p| p.place == place && p.key == saved.id)
            {
                continue;
            }
            let source = saved
                .workspaces
                .first()
                .map(|w| w.location.clone())
                .unwrap_or_default();
            projects.push(Project {
                place,
                listing: Some(saved),
                key: saved.id.clone(),
                name: saved.title(),
                source,
                runs: vec![],
            });
        }
    }
    // Two of the same name also say what they are in.
    let names: Vec<String> = projects.iter().map(|one| one.name.clone()).collect();
    for project in &mut projects {
        if names.iter().filter(|name| **name == project.name).count() > 1
            && project.listing.is_none_or(|p| p.name.is_empty())
        {
            let mut parts: Vec<&str> = project.source.rsplit('/').take(2).collect();
            parts.reverse();
            project.name = parts.join("/");
        }
    }
    projects
}

/// Whether it is archived, and none of its runs work or need the user.
fn put_away(project: &Project) -> bool {
    let busy = |run: &&Listed| matches!(run.status, Status::Running | Status::Asking);
    project.listing.is_some_and(|p| p.archived) && !project.runs.iter().any(busy)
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

/// What stands before the name of a run: how it is, or that there is something
/// new to read in it. One that is over and read needs no mark.
pub fn mark(run: &Listed, cx: &gpui_kit::App) -> Option<AnyElement> {
    if run.status != Status::Moved
        && let Some(mark) = status_mark(run, cx)
    {
        return Some(mark);
    }
    if run.unread {
        let words = "Not read yet";
        let mark = h_flex()
            .id("unread")
            .role(Role::Status)
            .aria_label(words)
            .size(px(14.))
            .justify_center()
            .tooltip(move |window, cx| Tooltip::new(words).build(window, cx))
            .child(theme::dot(cx.theme().foreground));
        return Some(mark.into_any_element());
    }
    run.coordinator
        .then(|| theme::icon(Extra::MessagesSquare, cx).into_any_element())
}

/// The lane, with `mark` in it if there is one.
fn lane(mark: Option<AnyElement>) -> Div {
    h_flex().flex_none().w(LANE).justify_center().children(mark)
}

/// How the name in a row is set, beside the lane and with `end` left for what
/// is after it. It has a color of its own: with the kit's, one that was clicked
/// stays as it is under the mouse until something else draws it again.
fn name(bright: bool, end: Pixels, cx: &gpui_kit::App) -> StyleRefinement {
    let theme = cx.theme();
    StyleRefinement::default()
        .pl(LANE + GAP)
        .pr(end)
        .text_color(match bright {
            true => theme.sidebar_accent_foreground,
            false => theme.sidebar_foreground,
        })
}

fn rows(items: impl IntoIterator<Item = SidebarMenuItem>) -> SidebarMenu {
    SidebarMenu::new().gap(BETWEEN).children(items)
}

/// The row that leads to a place, and the keys that do. `here` is whether the
/// window shows it.
fn way(
    to: &'static str,
    icon: Icon,
    here: bool,
    keys: Option<Kbd>,
    cx: &gpui_kit::App,
) -> SidebarMenuItem {
    SidebarMenuItem::new(to)
        .active(here)
        .px(GAP)
        .label_style(name(here, px(0.), cx).font_normal())
        .suffix(move |_, cx| {
            let theme = cx.theme();
            let icon = icon.clone().size(px(14.)).text_color(match here {
                true => theme.sidebar_accent_foreground,
                false => theme.muted_foreground,
            });
            let keys = keys.clone().map(|keys| keys.appearance(false));
            h_flex()
                .absolute()
                .inset_0()
                .justify_between()
                .child(lane(Some(icon.into_any_element())))
                .child(theme::note(cx).children(keys))
        })
}

/// Rows that are scrolled together: one project's runs under its name, or the
/// places over them all.
#[derive(Clone)]
struct Group {
    heading: Option<Draw>,
    menu: Option<SidebarMenu>,
    /// The room over it. The list leaves some over its first that it has no
    /// use for.
    over: Pixels,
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
            .mt(self.over)
            .gap(BETWEEN)
            .children(self.heading.map(|heading| heading(window, cx)))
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
        let (archived, projects): (Vec<_>, Vec<_>) = projects(&self.list, &self.projects)
            .into_iter()
            .partition(put_away);
        let none = projects.is_empty();
        let toggle = (!archived.is_empty()).then(|| self.render_archived(archived.len(), cx));
        let archived = archived.into_iter().filter(|_| self.show_archived);
        // Whether runs are listed right over the next project.
        let mut under_runs = false;
        let projects: Vec<Group> = projects
            .into_iter()
            .chain(archived)
            .map(|project| {
                let key = SharedString::from(self.project_key(project.place, &project.key));
                let folded = self.folded.contains(&key);
                let most = self.listed_more.get(&key).copied().unwrap_or(FEW);
                let here = opened.as_deref() == Some(&*key);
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
                            .px(GAP)
                            .label_style(
                                name(false, px(0.), cx).text_color(cx.theme().muted_foreground),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                *this.listed_more.entry(key.clone()).or_insert(FEW) += MORE;
                                cx.notify();
                            })),
                    );
                }
                let over = match std::mem::replace(&mut under_runs, !folded && !items.is_empty()) {
                    true => px(12.),
                    false => BETWEEN,
                };
                Group {
                    heading: Some(self.render_project(&project, key, folded, here, cx)),
                    menu: under_runs.then(|| rows(items)),
                    over,
                }
            })
            .collect();
        let groups = [
            self.render_places(cx),
            self.render_projects_heading(none, cx),
        ];
        Sidebar::new("runs")
            .collapsible(SidebarCollapsible::Offcanvas)
            .collapsed(self.sidebar_hidden)
            .w(theme::SIDEBAR)
            .border_r_0()
            .header(self.render_top(window, cx))
            .children(groups)
            .children(projects)
            .children(toggle)
            .footer(self.render_account(cx))
    }

    fn render_archived(&self, count: usize, cx: &mut Context<Self>) -> Group {
        let (app, shown) = (cx.entity().downgrade(), self.show_archived);
        let label = match shown {
            true => "Hide archived projects".into(),
            false => format!("Archived projects ({count})"),
        };
        let heading = move |_: &mut Window, cx: &mut gpui_kit::App| {
            let app = app.clone();
            let toggle = Button::new("archived-projects")
                .ghost()
                .small()
                .label(label.clone())
                .text_color(cx.theme().muted_foreground)
                .on_click(move |_, _, cx| {
                    app.update(cx, |this, cx| {
                        this.show_archived = !shown;
                        cx.notify();
                    })
                    .ok();
                });
            h_flex().child(toggle).into_any_element()
        };
        Group {
            heading: Some(Rc::new(heading)),
            menu: None,
            over: px(12.),
        }
    }

    fn render_listed(
        &self,
        run: &Listed,
        active: bool,
        now: i64,
        cx: &mut Context<Self>,
    ) -> SidebarMenuItem {
        let id = run.id.clone();
        let how = match status_words(run) {
            Some(words) => format!("{}, {words}", run.title),
            None => run.title.clone(),
        };
        // Neither has a checkout that could go elsewhere.
        let fixed = run.plain || run.coordinator;
        let (app, managed) = (cx.entity().downgrade(), run.id.clone());
        let several = self.panes.on;
        // Those in the other panes are marked too, more faintly.
        let beside = self.panes.layout.count() > 1 && self.page.is_none();
        let beside = beside && !active && self.panes.layout.has(&Some(id.clone()));
        // One at work has no time: it is now.
        let time = match run.status {
            Status::Moved => Some("moved".into()),
            _ if at_work(run) => None,
            _ => Some(SharedString::from(ago(run.updated_at, now))),
        };
        let column = match run.status {
            Status::Moved => WORD,
            _ => TIME,
        };
        let copied = run.worktree.is_some();
        let end = match (&time, copied) {
            (None, false) => px(0.),
            (_, false) => column + GAP,
            (_, true) => column + GAP + COPY + GAP,
        };
        // What the user has not seen stands out, whether it asks or is done.
        let new = run.asks || run.unread;
        let label = name(active || beside || new, end, cx).font_weight(match new {
            true => FontWeight::MEDIUM,
            false => FontWeight::NORMAL,
        });
        let marked = run.clone();
        SidebarMenuItem::new(run.title.clone())
            .id(SharedString::from(run.id.id.clone()))
            .accessibility_label(how)
            .active(active)
            .px(GAP)
            .label_style(label)
            .when(beside, |this| {
                this.bg(cx.theme().sidebar_accent.opacity(0.5))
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
            // Over the whole row, so that each part has its own column.
            .suffix(move |_, cx| {
                h_flex()
                    .absolute()
                    .inset_0()
                    .gap(GAP)
                    .child(lane(mark(&marked, cx)))
                    .child(div().flex_1())
                    .when(copied, |this| {
                        this.child(div().flex_none().w(COPY).child(copy_mark(cx)))
                    })
                    .child(
                        theme::note(cx)
                            .flex_none()
                            .w(column)
                            .text_right()
                            .whitespace_nowrap()
                            .children(time.clone()),
                    )
            })
    }

    /// A project: its name opens it, the mark before that folds its runs away,
    /// and another one is started at the end. `here` is whether its page is
    /// what the window shows.
    fn render_project(
        &self,
        project: &Project,
        key: SharedString,
        folded: bool,
        here: bool,
        cx: &mut Context<Self>,
    ) -> Draw {
        let name = SharedString::from(project.name.clone());
        let place = project.place;
        let listing = project.listing.cloned();
        let full = SharedString::from(match &listing {
            Some(p) if !p.name.is_empty() => match place {
                Place::Here => format!("{} on this Mac", p.name),
                Place::Cloud => format!("{} in the cloud", p.name),
            },
            _ => project.source.clone(),
        });
        let folder = match &listing {
            Some(p) if place == Place::Here && p.workspaces.len() == 1 => {
                Some(Some(p.workspaces[0].location.clone().into()))
            }
            Some(_) => None,
            None => project
                .runs
                .first()
                .filter(|_| place == Place::Here)
                .map(|run| run.folder.clone()),
        };
        let open = project
            .runs
            .first()
            .filter(|run| !run.plain)
            .map(|run| run.id.clone());
        let opens = open.is_some() || listing.is_some();
        let no_runs = project.runs.is_empty();
        // What is folded away must not hide that a run needs the user, works
        // or has something new to read: the most pressing one is marked here.
        let runs = project.runs.iter().copied().filter(|_| folded);
        let asking = runs.clone().filter(|run| run.asks).count();
        let pressing = runs.filter(|run| at_work(run) || run.unread);
        let pressing = pressing.max_by_key(|run| (run.asks, at_work(run)));
        let pressing = pressing.cloned();
        let waiting = match asking {
            1 => SharedString::from("1 run needs you"),
            _ => format!("{asking} runs need you").into(),
        };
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
            let listing = listing.clone();
            let (key, folder, full) = (key.clone(), folder.clone(), full.clone());
            // Without a folder there is nothing to open.
            let color = match (here, opens) {
                (true, _) => theme.sidebar_accent_foreground,
                (false, true) => theme.sidebar_foreground,
                (false, false) => theme.muted_foreground,
            };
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
            let sign = match (no_runs, place) {
                (true, Place::Cloud) => settings::cloud_icon(),
                (true, Place::Here) => Icon::new(IconName::Folder),
                (false, _) if folded => Icon::new(IconName::ChevronRight),
                (false, _) => Icon::new(IconName::ChevronDown),
            };
            let sign = theme::icon(sign, cx);
            let (sign, fold) = match no_runs || !opens {
                true => (Some(lane(Some(sign.into_any_element()))), None),
                // Wider than the lane, to be easy to hit.
                false => {
                    let fold = Button::new(SharedString::from(format!("fold-{key}")))
                        .custom(ButtonCustomVariant::new(cx).hover(theme.accent))
                        .xsmall()
                        .w(LANE + px(8.))
                        .h(px(22.))
                        .ml(px(-4.))
                        .mr(px(-4.))
                        .icon(sign)
                        .accessibility_label(runs.clone())
                        .aria_expanded(!folded)
                        .tooltip(if folded { "Show runs" } else { "Hide runs" })
                        .on_click(collapse.clone());
                    (None, Some(fold))
                }
            };
            h_flex()
                .h_7()
                .w_full()
                .pl(GAP)
                .rounded(theme.radius)
                .map(|row| match here {
                    true => row.bg(theme.sidebar_accent),
                    false => row.hover(|row| row.bg(theme.list_hover)),
                })
                .children(fold)
                .child(
                    // The row shows that the mouse is over it.
                    Button::new(SharedString::from(format!("project-{key}")))
                        .custom(ButtonCustomVariant::new(cx))
                        .accessibility_label(if opens {
                            SharedString::from(format!("Open project: {name}"))
                        } else {
                            runs.clone()
                        })
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .px_0()
                        .tooltip(full.clone())
                        .on_click(move |click, window, cx| {
                            if let Some(saved) = &listing {
                                show.update(cx, |this, cx| {
                                    this.show_named_project(place, saved, window, cx)
                                })
                                .ok();
                            } else if let Some(run) = &open {
                                show.update(cx, |this, cx| {
                                    this.show_project(run, None, window, cx)
                                })
                                .ok();
                            } else {
                                collapse(click, window, cx);
                            }
                        })
                        .child(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .gap(GAP)
                                .text_size(theme::SMALL)
                                .text_color(color)
                                .font_medium()
                                .map(|this| match sign {
                                    Some(sign) => this.child(sign),
                                    None => this.pl(GAP),
                                })
                                .child(div().min_w_0().truncate().child(name.clone()))
                                .when(place == Place::Cloud && !no_runs, |this| {
                                    this.child(settings::cloud_mark(cx))
                                }),
                        ),
                )
                .children(pressing.as_ref().map(|run| {
                    h_flex()
                        .id(SharedString::from(format!("waiting-{key}")))
                        .flex_none()
                        .pl(GAP)
                        .when(asking > 1, |this| {
                            let many = theme::note(cx).child(asking.to_string());
                            this.child(many.text_color(theme.sidebar_accent_foreground))
                        })
                        .child(lane(mark(run, cx)))
                        .when(asking > 0, |this| {
                            this.role(Role::Status).aria_label(waiting.clone())
                        })
                }))
                // Without the button, the mark stands where it would.
                .when(folder.is_none(), |row| row.pr(px(4.)))
                .children(folder.map(|folder| {
                    Button::new(SharedString::from(format!("new-in-{name}")))
                        .ghost()
                        .small()
                        // Each project has one, so it is quieter than the one
                        // over them all.
                        .icon(
                            Icon::new(IconName::Plus)
                                .text_color(theme.muted_foreground.opacity(0.75)),
                        )
                        .accessibility_label(new.clone())
                        .tooltip(hint)
                        .on_click(move |_, window, cx| {
                            let folder = folder.clone();
                            start
                                .update(cx, |this, cx| {
                                    this.start_in(folder, window, cx);
                                })
                                .ok();
                        })
                }))
                .into_any_element()
        })
    }

    /// What stays at the top of the sidebar: finding a run, beside the
    /// window's own buttons, and starting one.
    fn render_top(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let home = self.shown.is_none() && self.page.is_none();
        let keys = Kbd::binding_for_action(&NewRun, None, window);
        let new = way("New run", Icon::new(Extra::SquarePen), home, keys, cx)
            .id("new-run")
            .on_click(cx.listener(|this, _, window, cx| this.new_run(window, cx)));
        let find = Button::new("find")
            .ghost()
            .small()
            .icon(theme::icon(IconName::Search, cx))
            .accessibility_label("Find a run")
            .tooltip_with_action("Find a run", &FindRun, None)
            .on_click(cx.listener(|this, _, window, cx| this.find_run(window, cx)));
        v_flex()
            .w_full()
            .mt(rems(-0.75))
            .child(
                TitleBar::new()
                    .window_controls(false)
                    .h(theme::TOP + theme::BAR)
                    .pt(theme::TOP)
                    .mx(rems(-0.75))
                    .border_b_0()
                    .bg(cx.theme().sidebar)
                    .child(
                        h_flex()
                            .w_full()
                            .justify_end()
                            .gap(px(4.))
                            .pr(rems(0.75))
                            .child(find)
                            .child(self.render_toggle(cx)),
                    ),
            )
            .child(SidebarItem::render(rows([new]), "new", window, cx))
    }

    /// Where else to go. It is scrolled with the runs, to leave them the room.
    fn render_places(&self, cx: &mut Context<Self>) -> Group {
        let page = self.page.as_ref().map(|(page, _)| *page);
        let places = [
            ("Automations", Icon::new(Extra::Clock)),
            ("Plugins", Icon::new(Extra::Plug)),
            ("Cloud", settings::cloud_icon()),
        ];
        let [automations, plugins, cloud] =
            places.map(|(to, icon)| way(to, icon, page == Some(to), None, cx));
        let places = [
            automations
                .id("automations")
                .on_click(cx.listener(|this, _, window, cx| this.show_automations(window, cx))),
            plugins
                .id("plugins")
                .on_click(cx.listener(|this, _, window, cx| this.show_plugins(window, cx))),
            cloud
                .id("cloud")
                .on_click(cx.listener(|this, _, window, cx| this.show_cloud(window, cx))),
        ];
        Group {
            heading: None,
            menu: Some(rows(places)),
            // Where the kit's list would leave some room.
            over: BETWEEN - px(11.25),
        }
    }

    /// What the runs are listed by, and that there are `none` yet.
    fn render_projects_heading(&self, none: bool, cx: &mut Context<Self>) -> Group {
        let app = cx.weak_entity();
        let heading: Draw = Rc::new(move |_, cx| {
            let app = app.clone();
            let new = Button::new("new-project")
                .ghost()
                .small()
                .icon(theme::icon(IconName::Plus, cx))
                .accessibility_label("New project")
                .tooltip("New project")
                .on_click(move |_, window, cx| {
                    app.update(cx, |this, cx| this.new_project(window, cx)).ok();
                });
            v_flex()
                .pl(GAP)
                .child(
                    h_flex()
                        .h_7()
                        .justify_between()
                        .child(theme::label("Projects", cx))
                        .child(new),
                )
                .when(none, |this| {
                    let words = "Your runs are listed here, by project.";
                    this.child(theme::note(cx).pr(GAP).child(words))
                })
                .into_any_element()
        });
        Group {
            heading: Some(heading),
            menu: None,
            over: px(14.),
        }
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
            .gap_1()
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
                            .h_7()
                            .px(GAP)
                            .accessibility_label("Settings")
                            .tooltip("Accounts and subscription usage  ⌘,")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.open_settings(window, cx)),
                            )
                            .child(
                                h_flex()
                                    .gap(GAP)
                                    .text_color(cx.theme().sidebar_foreground)
                                    .child(lane(Some(
                                        theme::icon(IconName::Settings, cx)
                                            .with_size(px(14.))
                                            .into_any_element(),
                                    )))
                                    .child("Settings"),
                            ),
                    )
                    .child(
                        h_flex().gap(px(4.)).child(self.render_notices(cx)).child(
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

    use runner_core::project::{Listing, Workspace};
    use service::Status;

    use super::{Catalog, ago, projects, put_away};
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
            project: None,
            delegated: false,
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
        let catalog = Catalog::default();
        let projects = projects(&runs, &catalog);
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
    fn a_named_project_includes_all_its_workspaces_even_before_the_first_run() {
        let folder = |path: &str| Workspace {
            location: path.into(),
            branch: String::new(),
        };
        let mut catalog = Catalog::default();
        catalog.replace(
            Place::Here,
            vec![
                Listing {
                    id: "local".into(),
                    name: "Release".into(),
                    workspaces: vec![folder("/code/api"), folder("/code/web")],
                    archived: false,
                },
                Listing {
                    id: "new".into(),
                    name: "Research".into(),
                    ..Listing::default()
                },
            ],
        );
        catalog.replace(
            Place::Cloud,
            vec![Listing {
                id: "server".into(),
                name: "Site".into(),
                workspaces: vec![Workspace {
                    location: "https://example.org/code/web".into(),
                    branch: "main".into(),
                }],
                archived: false,
            }],
        );
        let mut cloud = run("3", Place::Cloud, "example.org/code/web · feature");
        cloud.repository = Some(("https://EXAMPLE.ORG/code/web.git".into(), "feature".into()));
        let runs = [
            run("1", Place::Here, "/code/web/"),
            run("2", Place::Here, "/other/web"),
            cloud,
            run("4", Place::Here, "/code/api"),
        ];
        let groups = projects(&runs, &catalog);
        assert_eq!(groups.len(), 4);
        assert_eq!(groups[0].name, "Release");
        assert_eq!(groups[0].runs, [&runs[0], &runs[3]]);
        assert_eq!(groups[1].runs, [&runs[1]]);
        assert_eq!(groups[2].name, "Site");
        assert_eq!(groups[2].runs, [&runs[2]]);
        assert_eq!(groups[3].name, "Research");
        assert!(groups[3].runs.is_empty());
        catalog.clear_cloud();
        assert!(catalog.for_run(&runs[2]).is_none());
        assert_eq!(catalog.for_run(&runs[0]).unwrap().id, "local");
    }

    #[test]
    fn a_run_without_a_folder_is_in_the_project_it_was_started_for() {
        let mut catalog = Catalog::default();
        let named = |id: &str, archived| Listing {
            id: id.into(),
            name: id.to_uppercase(),
            archived,
            ..Listing::default()
        };
        catalog.replace(Place::Here, vec![named("a", false), named("b", true)]);
        let started = |id: &str, project: &str, status| Listed {
            project: Some(project.into()),
            status,
            ..run(id, Place::Here, NO_FOLDER)
        };
        let mut runs = [
            started("1", "a", Status::Done),
            run("2", Place::Here, NO_FOLDER),
            started("3", "b", Status::Done),
        ];
        let groups = projects(&runs, &catalog);
        let seen: Vec<_> = groups
            .iter()
            .map(|one| (&*one.name, one.runs.len()))
            .collect();
        assert_eq!(seen, [("A", 1), ("No folder", 1), ("B", 1)]);
        let away: Vec<_> = groups.iter().map(put_away).collect();
        assert_eq!(away, [false, false, true]);
        // What needs the user is never out of sight.
        runs[2].status = Status::Asking;
        assert!(!projects(&runs, &catalog).iter().any(put_away));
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
