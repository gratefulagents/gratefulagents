//! A button that opens a list to choose from by typing, such as a repository,
//! a branch or a folder.

use std::ops::Range;
use std::rc::Rc;

use gpui_kit::component::button::Button;
use gpui_kit::component::command::{Command, CommandGroup, CommandItem, CommandState};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::github::Repo;

use crate::fuzzy;
use crate::git;
use crate::sidebar::ago;
use crate::theme;

/// How many of a kind are listed at once.
pub const MOST: usize = 40;

/// Something to choose.
#[derive(Clone)]
pub struct Row<T> {
    pub goal: T,
    pub icon: Icon,
    pub name: SharedString,
    /// The letters of the name that were typed.
    pub letters: Vec<Range<usize>>,
    pub note: SharedString,
    /// It is the one in use.
    pub checked: bool,
}

/// Rows of a kind, the best fit first.
pub struct Group<T> {
    pub label: Option<&'static str>,
    pub rows: Vec<Row<T>>,
    /// How well the first fits what was typed.
    pub score: u32,
}

/// What is under a list: more about it, and the user can be offered more.
pub type Foot = Rc<dyn Fn(&mut Window, &mut App) -> AnyElement>;

/// The list a button opens, as its owner shows it now.
pub struct Picker<T> {
    pub id: &'static str,
    pub button: Button,
    pub list: Entity<CommandState>,
    pub open: bool,
    pub placeholder: &'static str,
    pub empty: SharedString,
    pub groups: Vec<Group<T>>,
    pub foot: Option<Foot>,
}

impl<T: Clone + 'static> Picker<T> {
    /// `opened` is told when the list opens or closes, `typed` when the user
    /// types in it, and `chosen` what they choose.
    pub fn render(
        self,
        opened: impl Fn(bool, &mut Window, &mut App) + 'static,
        typed: impl Fn(&mut App) + 'static,
        chosen: impl Fn(T, &mut Window, &mut App) + 'static,
        cx: &App,
    ) -> Popover {
        let Self {
            id,
            button,
            list,
            open,
            placeholder,
            empty,
            groups,
            foot,
        } = self;
        let focus = list.focus_handle(cx);
        let groups: Rc<Vec<Group<T>>> = Rc::new(
            groups
                .into_iter()
                .filter(|it| !it.rows.is_empty())
                .collect(),
        );
        let (opened, typed, chosen) = (Rc::new(opened), Rc::new(typed), Rc::new(chosen));
        let closed = opened.clone();
        Popover::new(id)
            .trigger(button)
            .open(open)
            .track_focus(&focus)
            .p_0()
            .w(px(440.))
            .max_w(px(440.))
            .overflow_hidden()
            .on_open_change(move |open, window, cx| opened(*open, window, cx))
            .content(move |_, window, _| {
                let (typed, chosen, closed) = (typed.clone(), chosen.clone(), closed.clone());
                let goals = groups.clone();
                let empty = empty.clone();
                let height = list_height(window.viewport_size().height, foot.is_some());
                let command = Command::new(&list)
                    .small()
                    .bordered(false)
                    .filterable(false)
                    .placeholder(placeholder)
                    .max_h(height)
                    .empty(move |_, _, cx| {
                        theme::note(cx)
                            .px_3()
                            .py_6()
                            .text_center()
                            .child(empty.clone())
                    })
                    .on_query(move |_, _, cx| typed(cx))
                    .on_confirm(move |at, window, cx| {
                        let group = goals.get(at.section);
                        if let Some(row) = group.and_then(|group| group.rows.get(at.row)) {
                            chosen(row.goal.clone(), window, cx);
                        }
                    })
                    .on_cancel(move |window, cx| closed(false, window, cx))
                    .when_some(foot.clone(), |this, foot| {
                        this.footer(move |_, window, cx| foot(window, cx))
                    });
                groups.iter().fold(command, |command, group| {
                    let items = CommandGroup::new().items(group.rows.iter().map(item));
                    command.group(match group.label {
                        Some(label) => items.label(label),
                        None => items,
                    })
                })
            })
    }
}

/// How high a list may be in a window `high`, so that it fits below its
/// button, where it stays while it gets shorter. The button is a little under
/// the middle of the window.
fn list_height(high: Pixels, foot: bool) -> Pixels {
    let foot = if foot { px(40.) } else { px(0.) };
    (high * 0.5 - px(200.) - foot).clamp(px(150.), px(360.))
}

fn item<T>(row: &Row<T>) -> CommandItem {
    let (icon, name, note) = (row.icon.clone(), row.name.clone(), row.note.clone());
    let (letters, checked) = (row.letters.clone(), row.checked);
    let said = match note.is_empty() {
        true => name.clone(),
        false => format!("{name}, {note}").into(),
    };
    CommandItem::new().label(said).child(move |_, cx| {
        let typed = HighlightStyle {
            color: Some(cx.theme().foreground),
            font_weight: Some(FontWeight::BOLD),
            ..Default::default()
        };
        let marked = letters.iter().cloned().map(|letters| (letters, typed));
        h_flex()
            .w_full()
            .gap_2()
            .child(theme::icon(icon.clone(), cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(StyledText::new(name.clone()).with_highlights(marked)),
            )
            .when(!note.is_empty(), |this| {
                this.child(
                    theme::note(cx)
                        .flex_none()
                        .max_w(px(180.))
                        .truncate()
                        .child(note.clone()),
                )
            })
            .when(checked, |this| this.child(theme::icon(IconName::Check, cx)))
    })
}

/// The `repos` that `query` finds, with a note each, or when they were last
/// pushed to.
pub fn repo_group<T>(
    query: &str,
    repos: &[Repo],
    now: i64,
    goal: impl Fn(&Repo) -> T,
    note: impl Fn(&Repo) -> Option<String>,
    chosen: &str,
) -> Group<T> {
    let hits = fuzzy::search(query, repos.iter().map(|repo| &*repo.name), MOST);
    let chosen = git::key(chosen);
    let score = hits.first().map_or(0, |hit| hit.score);
    let rows = hits.into_iter().map(|hit| {
        let repo = &repos[hit.at];
        let pushed = repo.pushed_at.map(|at| ago(at.as_millisecond(), now));
        Row {
            goal: goal(repo),
            icon: repo_icon(repo.private),
            name: repo.name.clone().into(),
            letters: hit.letters,
            note: note(repo).or(pushed).unwrap_or_default().into(),
            checked: git::key(&address(repo)) == chosen,
        }
    });
    Group {
        label: Some("GitHub"),
        rows: rows.collect(),
        score,
    }
}

pub fn repo_icon(private: bool) -> Icon {
    match private {
        true => Icon::new(gpui_kit::assets::IconName::Lock),
        false => Icon::new(gpui_kit::assets::IconName::FolderGit2),
    }
}

/// Where a repository on GitHub is.
pub fn address(repo: &Repo) -> String {
    format!("{}/{}", runner_core::github::SITE, repo.name)
}

/// The repository that `query` spells out, unless it is among `repos`.
pub fn spelled<T>(
    query: &str,
    repos: &[Repo],
    verb: &str,
    goal: impl Fn(String) -> T,
) -> Option<Group<T>> {
    let address = git::typed(query)?;
    let key = git::key(&address);
    if repos
        .iter()
        .any(|repo| git::key(&self::address(repo)) == key)
    {
        return None;
    }
    let row = Row {
        name: format!("{verb} {}", git::name(&address)).into(),
        goal: goal(address),
        icon: repo_icon(false),
        letters: Vec::new(),
        note: SharedString::default(),
        checked: false,
    };
    Some(Group {
        label: None,
        rows: vec![row],
        score: 0,
    })
}
