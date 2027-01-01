//! Lists to choose from by typing: who the owner is, what Slack runs can
//! work on, and where the app answers besides DMs.

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use std::path::Path;

use api::slack::{Channel, Person};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::radio::Radio;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::*;
use service::Service;

use crate::github::Repos;
use crate::runs::Place;
use crate::{picker, theme};

const LIMIT: usize = 100;
const ROW: Pixels = px(30.);
/// The room around them in their card, so that what is marked in a row keeps
/// clear of its corners.
const ROOM: Pixels = px(3.);
const SHOWN: usize = 5;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Owner,
    Teammate,
    Repo,
    Folder,
    Channel,
}

/// The user looks for a name. Only the ID is saved.
#[derive(Clone)]
struct Item {
    id: SharedString,
    name: SharedString,
    note: SharedString,
    private: bool,
}

impl Item {
    /// One that was saved or typed, and may not be among those offered.
    fn of(kind: Kind, id: &str) -> Self {
        let mut item = Self {
            id: id.to_owned().into(),
            name: id.to_owned().into(),
            note: SharedString::default(),
            private: false,
        };
        // Slack shows the folder's name alone. The rest tells two apart here.
        if kind == Kind::Folder
            && let path = Path::new(id)
            && let (Some(name), Some(parent)) = (path.file_name(), path.parent())
        {
            item.name = name.to_string_lossy().into_owned().into();
            item.note = parent.to_string_lossy().into_owned().into();
        }
        item
    }

    fn matches(&self, query: &str) -> bool {
        [&self.id, &self.name, &self.note]
            .iter()
            .any(|text| text.to_lowercase().contains(query))
    }
}

fn repository(text: &str) -> bool {
    let Some((owner, repo)) = text.split_once('/') else {
        return false;
    };
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'-';
    (1..=39).contains(&owner.len())
        && owner.bytes().all(plain)
        && (1..=100).contains(&repo.len())
        && !matches!(repo, "." | "..")
        && repo.bytes().all(|b| plain(b) || matches!(b, b'.' | b'_'))
}

fn folder(text: &str) -> bool {
    let path = Path::new(text);
    path.is_absolute() && path.file_name().is_some() && !text.chars().any(char::is_control)
}

/// Check again when building the update. A saved or discovered selection
/// hasn't necessarily gone through the manual entry field.
pub(super) fn validate(place: Place, repos: &[String]) -> Result<(), &'static str> {
    match place {
        Place::Cloud if !repos.iter().all(|id| repository(id)) => {
            Err("Enter each GitHub repository as owner/repo.")
        }
        Place::Here if !repos.iter().all(|id| folder(id)) => {
            Err("Enter the full path to each local Git repository.")
        }
        Place::Here => {
            let mut names = HashSet::new();
            if repos
                .iter()
                .any(|id| !names.insert(Path::new(id).file_name()))
            {
                return Err("Choose folders with different names so Slack can tell them apart.");
            }
            Ok(())
        }
        Place::Cloud => Ok(()),
    }
}

fn slack_id(text: &str, prefixes: [char; 2]) -> bool {
    (2..=32).contains(&text.len())
        && text.starts_with(prefixes)
        && text
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn same(a: &str, b: &str) -> bool {
    a == b || (!a.starts_with('/') && a.eq_ignore_ascii_case(b))
}

fn contains(ids: &[String], id: &str) -> bool {
    ids.iter().any(|it| same(it, id))
}

fn add(ids: &mut Vec<String>, id: &str) {
    if ids.len() < LIMIT && !id.is_empty() && !contains(ids, id) {
        ids.push(id.to_owned());
    }
}

fn make_default(ids: &mut [String], id: &str) {
    if let Some(at) = ids.iter().position(|it| same(it, id)) {
        ids[..=at].rotate_right(1);
    }
}

/// A search is not itself a selection. Only accept a complete address or ID.
fn candidate<'a>(kind: Kind, selected: &[String], input: &'a str) -> Option<&'a str> {
    let text = input.trim();
    let valid = match kind {
        Kind::Owner | Kind::Teammate => slack_id(text, ['U', 'W']),
        Kind::Repo => repository(text),
        Kind::Folder => folder(text),
        Kind::Channel => slack_id(text, ['C', 'G']),
    };
    (valid && selected.len() < LIMIT && !contains(selected, text)).then_some(text)
}

/// Keep saved and manually entered choices visible even if discovery is
/// partial. A choice stays where it was clicked.
fn rows(kind: Kind, selected: &[String], offered: &[Item], query: &str) -> Vec<Item> {
    let query = query.trim().to_lowercase();
    let mut seen = HashSet::new();
    // Never substitute the spelling of a different local path on a
    // case-sensitive volume, even though search is case-insensitive.
    let key = |id: &str| {
        if id.starts_with('/') {
            id.to_owned()
        } else {
            id.to_ascii_lowercase()
        }
    };
    let unlisted = selected
        .iter()
        .filter(|id| !offered.iter().any(|it| same(&it.id, id)))
        .map(|id| Item::of(kind, id));
    unlisted
        .chain(offered.iter().cloned())
        .filter(|item| item.matches(&query) && seen.insert(key(&item.id)))
        .collect()
}

pub(super) struct Chooser {
    kind: Kind,
    input: Entity<InputState>,
    scroll: UniformListScrollHandle,
    pub(super) selected: Vec<String>,
    offered: Vec<Item>,
    github: Option<(Entity<Repos>, Subscription)>,
    /// For channels, the repositories to choose from.
    repos: Option<(Entity<Chooser>, Subscription)>,
    /// By channel, the repository to use there instead of the default one.
    pub(super) channel_repos: BTreeMap<String, String>,
    problem: Option<&'static str>,
    _typing: Subscription,
}

impl Chooser {
    pub(super) fn new(
        kind: Kind,
        ids: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let placeholder = match kind {
            Kind::Owner => "Search for your name",
            Kind::Teammate => "Search for a name",
            Kind::Repo => "Search, or type owner/repo",
            Kind::Folder => "Search recent folders",
            Kind::Channel => "Search channels",
        };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let typing = cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
            InputEvent::Change => {
                this.scroll.scroll_to_item(0, ScrollStrategy::Top);
                cx.notify();
            }
            InputEvent::PressEnter { .. } => this.submit(window, cx),
            _ => {}
        });
        let mut selected = Vec::new();
        for id in ids {
            add(&mut selected, id);
        }
        Self {
            kind,
            input,
            scroll: UniformListScrollHandle::new(),
            selected,
            offered: Vec::new(),
            github: None,
            repos: None,
            channel_repos: BTreeMap::new(),
            problem: None,
            _typing: typing,
        }
    }

    pub(super) fn github(mut self, repos: Entity<Repos>, cx: &mut Context<Self>) -> Self {
        let watching = cx.observe(&repos, |this, repos, cx| {
            this.offer_repos(repos.read(cx));
            cx.notify();
        });
        repos.update(cx, |repos, cx| repos.refresh(cx));
        self.offer_repos(repos.read(cx));
        self.github = Some((repos, watching));
        self
    }

    pub(super) fn recent(self, service: Service, cx: &mut Context<Self>) -> Self {
        let recent = tokio::spawn(async move { service.slack_folders(None).await });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(folders)) = recent.await else {
                return;
            };
            this.update(cx, |this, cx| {
                let folders = folders.iter().filter(|path| folder(path));
                this.offer(folders.map(|path| Item::of(Kind::Folder, path)).collect());
                cx.notify();
            })
            .ok();
        })
        .detach();
        self
    }

    /// The folders of a project, which are added and removed there.
    pub(super) fn of_project(self, service: Service, id: String, cx: &mut Context<Self>) -> Self {
        let own = tokio::spawn(async move { service.slack_folders(Some(&id)).await });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(folders)) = own.await else {
                return;
            };
            this.update(cx, |this, cx| {
                this.selected = folders;
                cx.notify();
            })
            .ok();
        })
        .detach();
        self
    }

    /// One channel is often about one project.
    pub(super) fn choose_repos(
        &mut self,
        repos: Entity<Chooser>,
        chosen: BTreeMap<String, String>,
        cx: &mut Context<Self>,
    ) {
        let watching = cx.observe(&repos, |_, _, cx| cx.notify());
        self.repos = Some((repos, watching));
        self.channel_repos = chosen;
    }

    // What was chosen before comes first, and then stays put.
    fn offer(&mut self, mut items: Vec<Item>) {
        items.sort_by_key(|item| !contains(&self.selected, &item.id));
        self.offered = items;
    }

    fn offer_repos(&mut self, github: &Repos) {
        let item = |repo: &runner_core::github::Repo| Item {
            private: repo.private,
            ..Item::of(Kind::Repo, &repo.name)
        };
        self.offer(github.list.iter().map(item).collect());
    }

    pub(super) fn offer_people(&mut self, people: &[Person], cx: &mut Context<Self>) {
        let item = |person: &Person| Item {
            id: person.id.clone().into(),
            name: person.name.clone().into(),
            note: person.handle.clone().into(),
            private: false,
        };
        self.offer(people.iter().map(item).collect());
        cx.notify();
    }

    pub(super) fn offer_channels(&mut self, channels: &[Channel], cx: &mut Context<Self>) {
        let item = |channel: &Channel| Item {
            id: channel.id.clone().into(),
            name: format!("#{}", channel.name).into(),
            note: SharedString::default(),
            private: channel.private,
        };
        self.offer(channels.iter().map(item).collect());
        cx.notify();
    }

    /// Another workspace has other people and channels.
    pub(super) fn clear(&mut self, cx: &mut Context<Self>) {
        self.selected.clear();
        self.channel_repos.clear();
        cx.notify();
    }

    pub(super) fn select(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.kind == Kind::Owner {
            self.selected.clear();
        }
        add(&mut self.selected, id);
        cx.notify();
    }

    /// What the user knows this one by, or its ID.
    pub(super) fn name(&self, id: &str) -> SharedString {
        let listed = self.offered.iter().find(|it| same(&it.id, id));
        listed.map_or_else(|| Item::of(self.kind, id).name, |it| it.name.clone())
    }

    pub(super) fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.input.read(cx).value();
        let Some(id) = candidate(self.kind, &self.selected, &input).map(str::to_owned) else {
            return;
        };
        self.select(&id, cx);
        self.input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
    }

    fn choose_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: Some("Add Git Repositories".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = chosen.await;
            this.update_in(cx, |this, window, cx| {
                this.problem = None;
                match result {
                    Ok(Ok(Some(paths))) => {
                        for path in paths {
                            if let Some(id) = path.to_str().filter(|id| folder(id)) {
                                add(&mut this.selected, id);
                            } else {
                                this.problem = Some("Choose a folder with a valid path.");
                            }
                        }
                        this.input
                            .update(cx, |input, cx| input.set_value("", window, cx));
                        this.scroll.scroll_to_item(0, ScrollStrategy::Top);
                    }
                    Ok(Ok(None)) => return,
                    _ => {
                        this.problem =
                            Some("Couldn’t open the folder picker. Type the full path instead.")
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// With one repository there is nothing to choose.
    fn repo_menu(&self, channel: &Item, cx: &Context<Self>) -> Option<impl IntoElement> {
        let repos = self.repos.as_ref()?.0.read(cx);
        if repos.selected.len() < 2 {
            return None;
        }
        let own = self.channel_repos.get(&*channel.id);
        let own = own.filter(|repo| repos.selected.contains(repo));
        let now = own.unwrap_or(&repos.selected[0]).clone();
        let shown = repos.name(&now);
        let choices: Vec<_> = repos
            .selected
            .iter()
            .map(|id| (id.clone(), repos.name(id)))
            .collect();
        let (this, id) = (cx.entity().downgrade(), channel.id.to_string());
        let button = Button::new(SharedString::from(format!("repo-{id}")))
            .ghost()
            .xsmall()
            // So that it ends where quiet words in other rows do.
            .mr(px(-4.))
            .text_color(cx.theme().muted_foreground)
            .label(shown.clone())
            .accessibility_label(format!("{} uses {shown}", channel.name))
            .dropdown_caret(true);
        let menu = button.dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
            let mut menu = menu.scrollable(true);
            for (at, (repo, name)) in choices.iter().enumerate() {
                let (this, id, repo) = (this.clone(), id.clone(), repo.clone());
                let label = match at {
                    0 => format!("{name} (used by default)").into(),
                    _ => name.clone(),
                };
                let item = PopupMenuItem::new(label).checked(repo == now);
                menu = menu.item(item.on_click(move |_, _, cx| {
                    this.update(cx, |this, cx| {
                        // The default one goes along when that changes.
                        match at {
                            0 => this.channel_repos.remove(&id),
                            _ => this.channel_repos.insert(id.clone(), repo.clone()),
                        };
                        cx.notify();
                    })
                    .ok();
                }));
            }
            menu
        });
        Some(menu)
    }

    fn row(&self, item: &Item, cx: &Context<Self>) -> Div {
        let id = item.id.clone();
        let checked = contains(&self.selected, &id);
        let icon = match self.kind {
            Kind::Repo => Some(picker::repo_icon(item.private)),
            Kind::Folder => Some(Icon::new(IconName::Folder)),
            _ => None,
        };
        let mut label = h_flex()
            .w_full()
            .gap(px(8.))
            .children(icon.map(|icon| theme::icon(icon, cx)))
            .child(
                div()
                    .flex_none()
                    .max_w_full()
                    .truncate()
                    .child(item.name.clone()),
            );
        if !item.note.is_empty() {
            let mut note = theme::note(cx).flex_1().min_w_0().truncate();
            if self.kind == Kind::Folder {
                note = note.text_ellipsis_start();
            }
            label = label.child(note.child(item.note.clone()));
        }
        let choose = cx.listener({
            let id = id.clone();
            move |this, checked: &bool, _, cx| {
                if *checked {
                    this.select(&id, cx);
                } else {
                    this.selected.retain(|it| !same(it, &id));
                    cx.notify();
                }
            }
        });
        let control = if self.kind == Kind::Owner {
            Radio::new(id.clone())
                .small()
                .flex_1()
                .min_w_0()
                .checked(checked)
                .accessibility_label(format!("Choose {}", item.name))
                .child(label)
                .on_change(choose)
                .into_any_element()
        } else {
            let action = if checked { "Remove" } else { "Add" };
            Checkbox::new(id.clone())
                .small()
                .flex_1()
                .min_w_0()
                .checked(checked)
                .disabled(!checked && self.selected.len() >= LIMIT)
                .accessibility_label(format!("{action} {}", item.name))
                .child(label)
                .on_change(choose)
                .into_any_element()
        };
        let mut row = h_flex()
            .w_full()
            .h(ROW)
            .px(px(9.))
            .gap(px(8.))
            .rounded(cx.theme().radius)
            .text_sm()
            .hover(|row| row.bg(cx.theme().list_hover))
            .child(control);
        if item.private && self.kind == Kind::Channel {
            row = row.child(theme::note(cx).child("Private"));
        }
        if checked {
            row = row.children(self.repo_menu(item, cx));
        }
        // With one repository there is nothing to tell apart.
        if checked && matches!(self.kind, Kind::Repo | Kind::Folder) && self.selected.len() > 1 {
            row = if same(&self.selected[0], &id) {
                row.child(theme::note(cx).child("Used by default"))
            } else {
                row.child(
                    Button::new(SharedString::from(format!("default-{id}")))
                        .ghost()
                        .xsmall()
                        .mr(px(-4.))
                        .text_color(cx.theme().muted_foreground)
                        .label("Use by default")
                        .accessibility_label(format!("Use {} by default", item.name))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            make_default(&mut this.selected, &id);
                            cx.notify();
                        })),
                )
            };
        }
        row
    }

    fn hint(&self, nothing: bool, query: &str, cx: &App) -> Option<&'static str> {
        if !query.trim().is_empty() && nothing {
            return Some(match self.kind {
                Kind::Owner | Kind::Teammate => "Nobody by that name. Type a member ID instead.",
                Kind::Repo => "Nothing found. Type the whole name, as owner/repo.",
                Kind::Folder => "Nothing found. Choose the folder, or type its full path.",
                Kind::Channel => {
                    "Nothing found. Invite the bot there first, or type the channel’s ID."
                }
            });
        }
        match (self.kind, &self.github) {
            (Kind::Repo, Some((github, _))) => {
                let github = github.read(cx);
                if github.is_reading() && github.list.is_empty() {
                    Some("Reading your repositories…")
                } else if github.problem.is_some() {
                    Some("Couldn’t list your GitHub repositories. Type owner/repo instead.")
                } else if github.token == Some(false) && !self.selected.is_empty() {
                    Some(
                        "Type a public repository as owner/repo. To list yours, add a GitHub token under Cloud.",
                    )
                } else if github.cut {
                    Some("These are your most recent. Type owner/repo for another.")
                } else {
                    None
                }
            }
            (Kind::Owner, _) => Some(
                "Not listed? In Slack, open your profile, choose More, then Copy member ID, and paste it here.",
            ),
            (Kind::Channel, _) if nothing => {
                Some("The bot isn’t in a channel yet. Invite it to one in Slack, then refresh.")
            }
            (Kind::Channel, _) if !self.selected.is_empty() => {
                let (repos, _) = self.repos.as_ref()?;
                let repos = repos.read(cx);
                (repos.selected.len() > 1).then_some(match repos.kind {
                    Kind::Folder => {
                        "Runs from a channel work in the folder beside it, unless a message names another."
                    }
                    _ => {
                        "Runs from a channel work in the repository beside it, unless a message names another."
                    }
                })
            }
            _ => None,
        }
    }
}

impl Render for Chooser {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.input.read(cx).value();
        let rows = rows(self.kind, &self.selected, &self.offered, &query);
        // One that is listed is chosen there, not added a second time.
        let typed = candidate(self.kind, &self.selected, &query)
            .filter(|id| !rows.iter().any(|row| same(&row.id, id)))
            .map(|id| Item::of(self.kind, id).name);
        let find = match self.kind {
            Kind::Owner => "Find yourself",
            Kind::Teammate => "Find a teammate",
            Kind::Repo => "Find a repository",
            Kind::Folder => "Find a folder",
            Kind::Channel => "Find a Slack channel",
        };
        let folders = self.kind == Kind::Folder;
        // A search over nothing is only in the way of the button.
        let search = !folders || !rows.is_empty() || !query.is_empty();
        let bar = h_flex()
            .gap(px(8.))
            .children(search.then(|| {
                div().flex_1().min_w_0().child(
                    Input::new(&self.input)
                        .small()
                        .aria_label(find)
                        .prefix(theme::icon(IconName::Search, cx))
                        .cleanable(true),
                )
            }))
            .children(folders.then(|| {
                Button::new("choose-slack-folder")
                    .small()
                    .outline()
                    .icon(theme::icon(IconName::FolderOpen, cx))
                    .label("Choose a folder…")
                    .disabled(self.selected.len() >= LIMIT)
                    .on_click(cx.listener(|this, _, window, cx| this.choose_folder(window, cx)))
            }));
        let hint = self.hint(rows.is_empty() && typed.is_none(), &query, cx);
        let problem = self.problem.or_else(|| {
            let place = match self.kind {
                Kind::Repo => Place::Cloud,
                Kind::Folder => Place::Here,
                _ => return None,
            };
            (!self.selected.is_empty())
                .then(|| validate(place, &self.selected).err())
                .flatten()
        });
        let add = typed.map(|name| {
            h_flex().w_full().h(ROW).child(
                Button::new("add-typed")
                    .ghost()
                    .small()
                    .w_full()
                    .h_full()
                    .justify_start()
                    .icon(theme::icon(IconName::Plus, cx))
                    .label(match self.kind {
                        Kind::Owner => format!("I’m {name}"),
                        _ => format!("Add {name}"),
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
            )
        });
        let list = (!rows.is_empty()).then(|| {
            let height = ROW * rows.len().min(SHOWN) as f32;
            div()
                .relative()
                .w_full()
                .child(
                    uniform_list(
                        "choices",
                        rows.len(),
                        cx.processor(move |this, range: Range<usize>, _, cx| {
                            range.map(|at| this.row(&rows[at], cx)).collect()
                        }),
                    )
                    .track_scroll(&self.scroll)
                    .w_full()
                    .h(height),
                )
                .vertical_scrollbar(&self.scroll)
        });
        let listed = (add.is_some() || list.is_some()).then(|| {
            theme::card(cx)
                .p(ROOM)
                .overflow_hidden()
                .children(add)
                .children(list)
        });
        let note = |text: &'static str| theme::note(cx).line_height(px(17.)).child(text);
        v_flex()
            .id(find)
            .w_full()
            .gap(px(8.))
            .child(bar)
            .children(listed)
            .children(problem.map(|text| note(text).text_color(cx.theme().danger)))
            .children(hint.map(note))
    }
}

#[cfg(test)]
mod tests {
    use super::{Item, Kind, LIMIT, Place, add, candidate, make_default, rows, validate};

    #[test]
    fn paths_and_github_names_never_cross_destinations() {
        let path = "/Users/me/My Projects/api";
        assert_eq!(candidate(Kind::Folder, &[], path), Some(path));
        assert_eq!(candidate(Kind::Repo, &[], path), None);
        for invalid in [
            "",
            "/",
            "~/api",
            "org/api",
            "../api",
            "https://github.com/org/api",
        ] {
            assert_eq!(candidate(Kind::Folder, &[], invalid), None);
        }
        let mixed = ["org/api".into(), path.into()];
        assert!(validate(Place::Here, &mixed).is_err());
        assert!(validate(Place::Cloud, &mixed).is_err());
        assert!(validate(Place::Here, &mixed[1..]).is_ok());
        assert!(validate(Place::Cloud, &mixed[..1]).is_ok());
    }

    #[test]
    fn a_connection_can_start_without_a_checkout() {
        for place in [Place::Here, Place::Cloud] {
            assert!(validate(place, &[]).is_ok());
            assert!(validate(place, &[String::new()]).is_err());
        }
    }

    #[test]
    fn local_selections_preserve_paths_and_default_but_require_distinct_names() {
        let mut selected = vec!["/Projects/api".into(), "/Projects/web".into()];
        make_default(&mut selected, "/Projects/web");
        assert_eq!(selected, ["/Projects/web", "/Projects/api"]);
        assert!(validate(Place::Here, &selected).is_ok());
        let offered = [
            Item::of(Kind::Folder, "/projects/api"),
            Item::of(Kind::Folder, "/Projects/web"),
        ];
        let matches = rows(Kind::Folder, &selected, &offered, "api");
        assert_eq!(matches[0].id, "/Projects/api");
        assert_eq!(matches[1].id, "/projects/api");
        assert_eq!(matches[0].name, "api");
        assert_eq!(matches[0].note, "/Projects");
        add(&mut selected, "/projects/api");
        assert!(validate(Place::Here, &selected).is_err());
    }

    #[test]
    fn a_search_is_not_a_manual_add() {
        let repo = |input| candidate(Kind::Repo, &[], input);
        assert_eq!(repo("  my-org/first_app.rs "), Some("my-org/first_app.rs"));
        for text in ["app", "/app", "org/", "org/..", "org/app/main", "a b/app"] {
            assert_eq!(repo(text), None);
        }
        let channel = |input| candidate(Kind::Channel, &[], input);
        assert_eq!(channel(" C123ABC "), Some("C123ABC"));
        assert_eq!(channel("G1"), Some("G1"));
        for text in ["", "G", "C-1", "D1", "U1", "general", "#general"] {
            assert_eq!(channel(text), None);
        }
        let person = |input| candidate(Kind::Owner, &[], input);
        assert_eq!(person(" U123ABC "), Some("U123ABC"));
        for text in ["", "U", "C123ABC", "u123abc", "Ada", "@ada"] {
            assert_eq!(person(text), None);
        }
    }

    #[test]
    fn changing_the_default_preserves_the_other_repositories_in_order() {
        let mut selected = Vec::new();
        for id in ["org/api", "org/web", "org/app", "ORG/API"] {
            add(&mut selected, id);
        }
        assert_eq!(candidate(Kind::Repo, &selected, "Org/App"), None);
        make_default(&mut selected, "Org/App");
        assert_eq!(selected, ["org/app", "org/api", "org/web"]);
    }

    #[test]
    fn search_includes_unlisted_selections_and_matches_channel_names_and_ids() {
        let selected = ["C40".into(), "G20".into()];
        let private = Item {
            name: "#release".into(),
            private: true,
            ..Item::of(Kind::Channel, "G20")
        };
        let offered = [Item::of(Kind::Channel, "C30"), private.clone(), private];
        // One that was chosen in the list stays where it is.
        let all = rows(Kind::Channel, &selected, &offered, "");
        assert_eq!(
            all.iter().map(|item| &*item.id).collect::<Vec<_>>(),
            ["C40", "C30", "G20"]
        );
        assert!(all[2].private);
        for query in ["#RELEASE", " lease ", "g2"] {
            let found = rows(Kind::Channel, &selected, &offered, query);
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].id, "G20");
        }
        assert_eq!(rows(Kind::Channel, &selected, &[], "c4")[0].id, "C40");
    }

    #[test]
    fn search_reaches_the_end_of_a_long_list_even_at_the_selection_limit() {
        let offered: Vec<_> = (0..1000)
            .map(|n| Item::of(Kind::Channel, &format!("C{n}")))
            .collect();
        let mut selected = Vec::new();
        for item in &offered {
            add(&mut selected, &item.id);
        }
        assert_eq!(selected.len(), LIMIT);
        assert_eq!(candidate(Kind::Channel, &selected, "C999"), None);
        assert_eq!(
            rows(Kind::Channel, &selected, &offered, "C999")[0].id,
            "C999"
        );
    }
}
