//! What the Slack app can work on, and where it can answer besides DMs.

use std::collections::HashSet;
use std::ops::Range;
use std::path::Path;

use api::slack::{Check, Config};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::*;
use service::Service;

use crate::github::Repos;
use crate::runs::Place;
use crate::{picker, theme};

const LIMIT: usize = 100;
const ROW: Pixels = px(30.);

pub(super) enum Source {
    Folders(Service),
    GitHub(Entity<Repos>),
}

pub(super) struct Choices {
    github: Option<(Entity<Repos>, Subscription)>,
    repos: Field,
    channels: Field,
    team: String,
    more: bool,
    reset_channel_search: bool,
    folder_error: Option<&'static str>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Repo,
    Folder,
    Channel,
}

struct Field {
    input: Entity<InputState>,
    scroll: UniformListScrollHandle,
    selected: Vec<String>,
    offered: Vec<Item>,
    _typing: Subscription,
}

#[derive(Clone)]
struct Item {
    id: SharedString,
    channel: Option<SharedString>,
    private: bool,
}

impl Item {
    fn plain(id: &str) -> Self {
        Self {
            id: id.to_owned().into(),
            channel: None,
            private: false,
        }
    }

    fn matches(&self, query: &str) -> bool {
        query.is_empty()
            || self.id.to_lowercase().contains(query)
            || self
                .channel
                .as_ref()
                .is_some_and(|name| name.to_lowercase().contains(query))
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
    if repos.is_empty() {
        return Err("Choose at least one repository.");
    }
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

fn channel_id(text: &str) -> bool {
    (2..=32).contains(&text.len())
        && text.starts_with(['C', 'G'])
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
        Kind::Repo => repository(text),
        Kind::Folder => folder(text),
        Kind::Channel => channel_id(text),
    };
    (valid && selected.len() < LIMIT && !contains(selected, text)).then_some(text)
}

/// Keep saved and manually entered choices visible even if discovery is partial.
fn rows(selected: &[String], offered: &[Item], query: &str) -> Vec<Item> {
    let query = query.trim().to_lowercase();
    let mut rows = Vec::new();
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
    for id in selected {
        seen.insert(key(id));
        let item = offered
            .iter()
            .find(|it| same(&it.id, id))
            .cloned()
            .unwrap_or_else(|| Item::plain(id));
        if item.matches(&query) {
            rows.push(item);
        }
    }
    for item in offered {
        if item.matches(&query) && seen.insert(key(&item.id)) {
            rows.push(item.clone());
        }
    }
    rows
}

impl Field {
    fn new(kind: Kind, ids: &[String], window: &mut Window, cx: &mut Context<Choices>) -> Self {
        let placeholder = match kind {
            Kind::Repo => "Search or enter owner/repo",
            Kind::Folder => "Search or enter /path/to/repo",
            Kind::Channel => "Search or enter a channel ID",
        };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let typing = cx.subscribe_in(&input, window, move |this, _, event, window, cx| {
            let field = this.field(kind);
            match event {
                InputEvent::Change => {
                    field.scroll.scroll_to_item(0, ScrollStrategy::Top);
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => field.submit(kind, window, cx),
                _ => {}
            }
        });
        let mut selected = Vec::new();
        for id in ids {
            add(&mut selected, id);
        }
        Self {
            input,
            scroll: UniformListScrollHandle::new(),
            selected,
            offered: Vec::new(),
            _typing: typing,
        }
    }

    fn repositories(&mut self, github: &Repos) {
        self.offered = github
            .list
            .iter()
            .map(|repo| Item {
                private: repo.private,
                ..Item::plain(&repo.name)
            })
            .collect();
    }

    fn submit(&mut self, kind: Kind, window: &mut Window, cx: &mut Context<Choices>) {
        let input = self.input.read(cx).value();
        if let Some(id) = candidate(kind, &self.selected, &input) {
            self.selected.push(id.to_owned());
            self.input
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.scroll
                .scroll_to_item(self.selected.len() - 1, ScrollStrategy::Nearest);
            cx.notify();
        }
    }
}

impl Choices {
    pub(super) fn new(
        source: Source,
        config: &Config,
        check: &Check,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (repos, github) = match source {
            Source::GitHub(repos) => {
                let watching = cx.observe(&repos, |this, repos, cx| {
                    this.repos.repositories(repos.read(cx));
                    cx.notify();
                });
                repos.update(cx, |repos, cx| repos.refresh(cx));
                let mut field = Field::new(Kind::Repo, &config.repos, window, cx);
                field.repositories(repos.read(cx));
                (field, Some((repos, watching)))
            }
            Source::Folders(service) => {
                let recent = tokio::spawn(async move { service.slack_folders().await });
                cx.spawn(async move |this, cx| {
                    let Ok(Ok(folders)) = recent.await else {
                        return;
                    };
                    this.update(cx, |this, cx| {
                        this.repos.offered = folders
                            .iter()
                            .filter(|p| folder(p))
                            .map(|p| Item::plain(p))
                            .collect();
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
                (Field::new(Kind::Folder, &config.repos, window, cx), None)
            }
        };
        let channels = Field::new(Kind::Channel, &config.channels, window, cx);
        let mut this = Self {
            github,
            repos,
            channels,
            team: config.team.clone(),
            more: false,
            reset_channel_search: false,
            folder_error: None,
        };
        this.refresh(check, cx);
        this
    }

    pub(super) fn apply(&self, config: &mut Config, _: &App) {
        config.repos.clone_from(&self.repos.selected);
        config.channels.clone_from(&self.channels.selected);
    }

    pub(super) fn refresh(&mut self, check: &Check, cx: &mut Context<Self>) {
        if self.team != check.team {
            self.team.clone_from(&check.team);
            self.channels.selected.clear();
            self.reset_channel_search = true;
        }
        self.channels.offered = check
            .channels
            .iter()
            .map(|channel| Item {
                id: channel.id.clone().into(),
                channel: Some(format!("#{}", channel.name).into()),
                private: channel.private,
            })
            .collect();
        self.more = check.more;
        self.channels.scroll.scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
    }

    pub(super) fn ready(&self) -> bool {
        validate(self.place(), &self.repos.selected).is_ok()
    }

    fn place(&self) -> Place {
        if self.github.is_some() {
            Place::Cloud
        } else {
            Place::Here
        }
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
                this.folder_error = None;
                match result {
                    Ok(Ok(Some(paths))) => {
                        for path in paths {
                            if let Some(id) = path.to_str().filter(|id| folder(id)) {
                                add(&mut this.repos.selected, id);
                            } else {
                                this.folder_error = Some("Choose a folder with a valid path.");
                            }
                        }
                        this.repos
                            .input
                            .update(cx, |input, cx| input.set_value("", window, cx));
                        this.repos.scroll.scroll_to_item(
                            this.repos.selected.len().saturating_sub(1),
                            ScrollStrategy::Nearest,
                        );
                    }
                    Ok(Ok(None)) => return,
                    _ => {
                        this.folder_error =
                            Some("Couldn’t open the folder picker. Enter the full path instead.")
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn field(&mut self, kind: Kind) -> &mut Field {
        match kind {
            Kind::Repo | Kind::Folder => &mut self.repos,
            Kind::Channel => &mut self.channels,
        }
    }

    fn row(&self, kind: Kind, item: &Item, cx: &Context<Self>) -> Div {
        let selected = match kind {
            Kind::Repo | Kind::Folder => &self.repos.selected,
            Kind::Channel => &self.channels.selected,
        };
        let id = item.id.clone();
        let checked = contains(selected, &id);
        let name = item.channel.as_ref().unwrap_or(&id);
        let action = if checked { "Remove" } else { "Add" };
        let mut label = h_flex().w_full().gap_2();
        if kind == Kind::Repo {
            label = label.child(theme::icon(picker::repo_icon(item.private), cx));
        } else if kind == Kind::Folder {
            label = label.child(theme::icon(IconName::Folder, cx));
        }
        let mut text = div().flex_1().min_w_0().truncate();
        if kind == Kind::Folder {
            text = text.text_ellipsis_start();
        }
        label = label.child(text.child(name.clone()));
        if item.private {
            label = label.child(theme::note(cx).child("Private"));
        }
        if item.channel.is_some() {
            label = label.child(theme::note(cx).truncate().max_w(px(128.)).child(id.clone()));
        }
        let toggle = Checkbox::new(id.clone())
            .small()
            .flex_1()
            .min_w_0()
            .checked(checked)
            .disabled(!checked && selected.len() >= LIMIT)
            .accessibility_label(format!("{action} {name}"))
            .tooltip(format!("{action} {name}"))
            .child(label)
            .on_change(cx.listener({
                let id = id.clone();
                move |this, checked: &bool, _, cx| {
                    let field = this.field(kind);
                    if *checked {
                        add(&mut field.selected, &id);
                    } else {
                        field.selected.retain(|it| !same(it, &id));
                    }
                    cx.notify();
                }
            }));
        let mut row = h_flex()
            .w_full()
            .h(ROW)
            .px(px(10.))
            .gap_2()
            .hover(|row| row.bg(cx.theme().list_hover))
            .child(toggle);
        if checked && kind != Kind::Channel {
            if same(&selected[0], &id) {
                row = row.child(
                    theme::note(cx)
                        .px_2()
                        .rounded(cx.theme().radius)
                        .bg(cx.theme().accent)
                        .child("Default"),
                );
            } else {
                row = row.child(
                    Button::new(SharedString::from(format!("default-{id}")))
                        .ghost()
                        .small()
                        .label("Make default")
                        .accessibility_label(format!("Make {id} default"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            make_default(&mut this.repos.selected, &id);
                            this.repos.scroll.scroll_to_item(0, ScrollStrategy::Top);
                            cx.notify();
                        })),
                );
            }
        }
        row
    }

    fn selector(&self, kind: Kind, cx: &Context<Self>) -> Div {
        let (field, title, find, action, empty) = match kind {
            Kind::Repo => (
                &self.repos,
                "Repositories",
                "Find a repository",
                "Add repository",
                "Choose at least one",
            ),
            Kind::Folder => (
                &self.repos,
                "Local Git repositories",
                "Local repository path",
                "Add folder",
                "Choose at least one",
            ),
            Kind::Channel => (
                &self.channels,
                "Slack channels",
                "Find a Slack channel",
                "Add channel",
                "Private DMs only",
            ),
        };
        let status = match field.selected.len() {
            0 => empty.to_owned(),
            LIMIT => "100 selected · Limit reached".to_owned(),
            n => format!("{n} selected"),
        };
        let query = field.input.read(cx).value();
        let rows = rows(&field.selected, &field.offered, &query);
        let can_add = candidate(kind, &field.selected, &query).is_some();
        let mut section = v_flex()
            .w_full()
            .gap(px(6.))
            .child(
                h_flex()
                    .justify_between()
                    .child(div().text_sm().font_medium().child(title))
                    .child(theme::note(cx).child(status)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&field.input)
                                .small()
                                .aria_label(find)
                                .prefix(theme::icon(IconName::Search, cx))
                                .cleanable(true),
                        ),
                    )
                    .children((kind == Kind::Folder).then(|| {
                        Button::new("choose-slack-folder")
                            .small()
                            .outline()
                            .icon(IconName::FolderOpen)
                            .label("Choose…")
                            .accessibility_label("Choose local Git folders")
                            .disabled(field.selected.len() >= LIMIT)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.choose_folder(window, cx)),
                            )
                    }))
                    .child(
                        Button::new(action)
                            .small()
                            .outline()
                            .w(px(116.))
                            .label(action)
                            .disabled(!can_add)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.field(kind).submit(kind, window, cx);
                            })),
                    ),
            );
        if !rows.is_empty() {
            let height = ROW * rows.len().min(3) as f32;
            let list = uniform_list(
                title,
                rows.len(),
                cx.processor(move |this, range: Range<usize>, _, cx| {
                    range.map(|at| this.row(kind, &rows[at], cx)).collect()
                }),
            )
            .track_scroll(&field.scroll)
            .w_full()
            .h(height);
            section = section.child(
                div()
                    .id(title)
                    .relative()
                    .w_full()
                    .rounded(cx.theme().radius_lg)
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().sidebar)
                    .overflow_hidden()
                    .child(list)
                    .vertical_scrollbar(&field.scroll),
            );
        } else if !query.trim().is_empty() && !can_add && field.selected.len() < LIMIT {
            section = section.child(theme::note(cx).child(match kind {
                Kind::Repo => "No matches. Enter a repository as owner/repo.",
                Kind::Folder => "No matches. Enter an absolute path starting with /.",
                Kind::Channel => "No matches. Enter a Slack channel ID starting with C or G.",
            }));
        }
        if kind != Kind::Channel
            && !field.selected.is_empty()
            && let Err(why) = validate(self.place(), &field.selected)
        {
            section = section.child(theme::note(cx).text_color(cx.theme().danger).child(why));
        }
        section
    }
}

impl Render for Choices {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.reset_channel_search {
            self.channels
                .input
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.reset_channel_search = false;
        }
        let repos = if let Some((github, _)) = &self.github {
            let github = github.read(cx);
            let hint = if github.is_reading() && github.list.is_empty() {
                Some("Reading your repositories…")
            } else if github.problem.is_some() {
                Some("Couldn’t list GitHub repositories. Enter owner/repo instead.")
            } else if github.token == Some(false) {
                Some("Without a GitHub token, enter a public repository as owner/repo.")
            } else if github.cut {
                Some("Only recent repositories are listed. Enter owner/repo for another.")
            } else {
                None
            };
            self.selector(Kind::Repo, cx)
                .children(hint.map(|text| theme::note(cx).child(text)))
        } else {
            self.selector(Kind::Folder, cx)
                .child(theme::note(cx).child("Choose a recent Git folder or add one. Slack uses the folder name, not the full path."))
                .children(self.folder_error.map(|text| theme::note(cx).text_color(cx.theme().danger).child(text)))
        };
        let invite = if self.more {
            "Invite the bot to each channel. For unlisted channels, enter the ID."
        } else {
            "Invite the bot to each channel you add."
        };
        v_flex().w_full().gap(px(18.)).child(repos).child(
            self.selector(Kind::Channel, cx)
                .child(theme::note(cx).child(invite)),
        )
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
    fn local_selections_preserve_paths_and_default_but_require_distinct_names() {
        let mut selected = vec!["/Projects/api".into(), "/Projects/web".into()];
        make_default(&mut selected, "/Projects/web");
        assert_eq!(selected, ["/Projects/web", "/Projects/api"]);
        assert!(validate(Place::Here, &selected).is_ok());
        let offered = [Item::plain("/projects/api"), Item::plain("/Projects/web")];
        let matches = rows(&selected, &offered, "api");
        assert_eq!(matches[0].id, "/Projects/api");
        assert_eq!(matches[1].id, "/projects/api");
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
            channel: Some("#release".into()),
            private: true,
            ..Item::plain("G20")
        };
        let offered = [Item::plain("C30"), private.clone(), private];
        let all = rows(&selected, &offered, "");
        assert_eq!(
            all.iter().map(|item| &*item.id).collect::<Vec<_>>(),
            ["C40", "G20", "C30"]
        );
        assert!(all[1].private);
        for query in ["#RELEASE", " lease ", "g2"] {
            let found = rows(&selected, &offered, query);
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].id, "G20");
        }
        assert_eq!(rows(&selected, &[], "c4")[0].id, "C40");
    }

    #[test]
    fn search_reaches_the_end_of_a_long_list_even_at_the_selection_limit() {
        let offered: Vec<_> = (0..1000).map(|n| Item::plain(&format!("C{n}"))).collect();
        let mut selected = Vec::new();
        for item in &offered {
            add(&mut selected, &item.id);
        }
        assert_eq!(selected.len(), LIMIT);
        assert_eq!(candidate(Kind::Channel, &selected, "C999"), None);
        assert_eq!(rows(&selected, &offered, "C999")[0].id, "C999");
    }
}
