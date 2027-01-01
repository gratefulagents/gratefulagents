//! A button that opens a list to choose from by typing, such as a repository,
//! a branch or a folder. It is set as the [list of models](crate::model_list)
//! is: a lane for marks, the names, and beside them what tells each apart.

use std::ops::Range;
use std::rc::Rc;

use gpui_kit::component::button::Button;
use gpui_kit::component::command::{Command, CommandGroup, CommandItem, CommandState};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, IndexPath, StyledExt as _, h_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::github::Repo;

use crate::fuzzy;
use crate::git;
use crate::sidebar::ago;
use crate::theme;

/// How many of a kind are listed at once.
pub const MOST: usize = 40;

/// How wide a list is, and its names at the least, so that what is beside them
/// starts at the same place.
const WIDE: Pixels = px(480.);
const NAMES: Pixels = px(148.);
/// The lane of the marks.
const MARK: Pixels = px(14.);

/// Something to choose.
#[derive(Clone)]
pub struct Row<T> {
    pub goal: T,
    /// The mark before the name, unless it is the one in use.
    pub icon: Option<Icon>,
    pub name: SharedString,
    /// The letters of the name that were typed.
    pub letters: Vec<Range<usize>>,
    pub note: SharedString,
    /// It is the one in use.
    pub checked: bool,
    /// It does something else than to choose what it names.
    pub acts: bool,
}

/// Rows of a kind, the best fit first.
pub struct Group<T> {
    /// What they are, with its sign.
    pub label: Option<(Icon, &'static str)>,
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
        // A group with a label has that as its first row.
        let at = groups.iter().enumerate().find_map(|(section, group)| {
            let row = group.rows.iter().position(|row| row.checked)?;
            let row = row + usize::from(group.label.is_some());
            Some(IndexPath::new(row).section(section))
        });
        theme::over(Popover::new(id), cx)
            .trigger(button)
            .open(open)
            .track_focus(&focus)
            .w(WIDE)
            .max_w(WIDE)
            .on_open_change(move |open, window, cx| opened(*open, window, cx))
            .content(move |_, window, cx| {
                // Start at the one in use, so that Return changes nothing. It
                // may be read only now, and the list only knows of rows it has
                // drawn.
                let begun = window.use_keyed_state("begun", cx, |_, _| false);
                if at.is_some() && !begun.update(cx, |begun, _| std::mem::replace(begun, true)) {
                    let list = list.clone();
                    window.on_next_frame(move |window, cx| {
                        list.update(cx, |list, cx| {
                            if list.query(cx).is_empty() {
                                list.set_selected_index(at, window, cx);
                            }
                        });
                    });
                }
                let (typed, chosen, closed) = (typed.clone(), chosen.clone(), closed.clone());
                let goals = groups.clone();
                let empty = empty.clone();
                let height = list_height(window.viewport_size().height, foot.is_some());
                let command = Command::new(&list)
                    .bordered(false)
                    .rounded(theme::filling(cx))
                    .filterable(false)
                    .placeholder(placeholder)
                    .max_h(height)
                    .empty(move |_, _, cx| {
                        theme::note(cx).py_6().text_center().child(empty.clone())
                    })
                    .on_query(move |_, _, cx| typed(cx))
                    .on_confirm(move |at, window, cx| {
                        let row = goals.get(at.section).and_then(|group| {
                            let label = usize::from(group.label.is_some());
                            group.rows.get(at.row.checked_sub(label)?)
                        });
                        if let Some(row) = row {
                            chosen(row.goal.clone(), window, cx);
                        }
                    })
                    .on_cancel(move |window, cx| closed(false, window, cx))
                    .when_some(foot.clone(), |this, foot| {
                        this.footer(move |_, window, cx| foot(window, cx))
                    });
                groups.iter().fold(command, |command, group| {
                    let label = group.label.iter().map(|(icon, label)| heading(icon, label));
                    let items = label.chain(group.rows.iter().map(item));
                    command.separator().group(CommandGroup::new().items(items))
                })
            })
    }
}

/// How high a list may be in a window `high`, so that it fits below its
/// button, where it stays while it gets shorter: under the message box of the
/// screen a run starts from.
fn list_height(high: Pixels, foot: bool) -> Pixels {
    let foot = if foot { px(40.) } else { px(0.) };
    (high * 0.6 - px(145.) - foot).clamp(px(104.), px(360.))
}

/// What stands in a row after the lane, which has `icon` if there is one.
fn line(icon: Option<Icon>) -> Div {
    let icon = icon.map(|icon| icon.size(MARK));
    let lane = div().flex_none().size(MARK).children(icon);
    h_flex().w_full().gap_2().child(lane)
}

/// What the rows after it are. It cannot be chosen.
fn heading(icon: &Icon, label: &'static str) -> CommandItem {
    let icon = icon.clone();
    let item = CommandItem::new().label(label).disabled(true);
    item.child(move |_, cx| {
        line(Some(icon.clone()))
            .text_color(cx.theme().foreground)
            .font_medium()
            .child(label)
    })
}

fn item<T>(row: &Row<T>) -> CommandItem {
    let (name, note, letters) = (row.name.clone(), row.note.clone(), row.letters.clone());
    let (acts, checked) = (row.acts, row.checked);
    let icon = match checked {
        true => Some(Icon::new(IconName::Check)),
        false => row.icon.clone(),
    };
    let mut said = name.to_string();
    if checked {
        said.push_str(", in use");
    }
    if !note.is_empty() {
        said.push_str(&format!(", {note}"));
    }
    CommandItem::new().label(said).child(move |_, cx| {
        let theme = cx.theme();
        let quiet = |icon: Icon| match checked {
            true => icon,
            false => icon.text_color(theme.muted_foreground),
        };
        line(icon.clone().map(quiet))
            .when(acts, |this| this.text_color(theme.muted_foreground))
            .child(
                // A long name takes the room of what is beside it.
                div()
                    .min_w(NAMES)
                    .truncate()
                    .child(typed(name.clone(), &letters, cx)),
            )
            .when(!note.is_empty(), |this| {
                this.child(
                    theme::note(cx)
                        .flex_1()
                        .min_w(px(72.))
                        .truncate()
                        .child(note.clone()),
                )
            })
    })
}

/// `text` with those of its `letters` standing out that were typed.
pub fn typed(text: SharedString, letters: &[Range<usize>], cx: &App) -> StyledText {
    let style = HighlightStyle {
        color: Some(cx.theme().foreground),
        font_weight: Some(FontWeight::BOLD),
        ..Default::default()
    };
    let marked = letters.iter().cloned().map(|letters| (letters, style));
    StyledText::new(text).with_highlights(marked)
}

/// Some text, and which of its letters were typed.
pub type Typed = (SharedString, Vec<Range<usize>>);

/// The folder something is in, and its own name at the end of its `path`, each
/// with its share of the typed `letters`.
pub fn parted(path: &str, letters: &[Range<usize>]) -> (Typed, Typed) {
    // A folder ends in a slash of its own.
    let own = path.trim_end_matches('/').rfind('/').map_or(0, |at| at + 1);
    let part = |part: Range<usize>| {
        let inside = letters
            .iter()
            .map(|typed| typed.start.max(part.start)..typed.end.min(part.end))
            .filter(|typed| !typed.is_empty())
            .map(|typed| typed.start - part.start..typed.end - part.start);
        (path[part.clone()].to_owned().into(), inside.collect())
    };
    (part(0..own), part(own..path.len()))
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
        let pushed = pushed.map(|ago| match &*ago {
            "now" => "Pushed just now".to_owned(),
            _ => format!("Pushed {ago} ago"),
        });
        Row {
            goal: goal(repo),
            icon: repo.private.then(|| repo_icon(true)),
            name: repo.name.clone().into(),
            letters: hit.letters,
            note: note(repo).or(pushed).unwrap_or_default().into(),
            checked: git::key(&address(repo)) == chosen,
            acts: false,
        }
    });
    Group {
        label: Some((Icon::new(IconName::Github), "GitHub")),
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
        icon: Some(repo_icon(false)),
        letters: Vec::new(),
        note: SharedString::default(),
        checked: false,
        acts: false,
    };
    Some(Group {
        label: None,
        rows: vec![row],
        score: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::parted;

    #[test]
    fn what_was_typed_is_told_apart_between_a_folder_and_a_name() {
        // "~", "code/w" and "b" of ~/code/web.
        let ((folder, before), (name, after)) = parted("~/code/web", &[0..1, 2..8, 9..10]);
        assert_eq!((&*folder, &*name), ("~/code/", "web"));
        assert_eq!((before, after), (vec![0..1, 2..7], vec![0..1, 2..3]));
        // A folder ends in a slash, which is part of its name.
        let ((folder, _), (name, _)) = parted("src/tool/", &[]);
        assert_eq!((&*folder, &*name), ("src/", "tool/"));
        let ((folder, _), (name, _)) = parted("README.md", &[]);
        assert_eq!((&*folder, &*name), ("", "README.md"));
    }
}
