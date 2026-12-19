//! What the Slack app can work on, and where it can answer besides DMs.

use std::collections::HashSet;
use std::ops::Range;

use api::slack::{Check, Config};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::*;

use crate::github::Repos;
use crate::{picker, theme};

const LIMIT: usize = 100;
const ROW: Pixels = px(30.);

pub(super) struct Choices {
    github: Entity<Repos>,
    repos: Field,
    channels: Field,
    team: String,
    more: bool,
    reset_channel_search: bool,
    _watching: Subscription,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Repo,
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

fn channel_id(text: &str) -> bool {
    (2..=32).contains(&text.len())
        && text.starts_with(['C', 'G'])
        && text
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn contains(ids: &[String], id: &str) -> bool {
    ids.iter().any(|it| it.eq_ignore_ascii_case(id))
}

fn add(ids: &mut Vec<String>, id: &str) {
    if ids.len() < LIMIT && !id.is_empty() && !contains(ids, id) {
        ids.push(id.to_owned());
    }
}

fn make_default(ids: &mut [String], id: &str) {
    if let Some(at) = ids.iter().position(|it| it.eq_ignore_ascii_case(id)) {
        ids[..=at].rotate_right(1);
    }
}

/// A search is not itself a selection. Only accept a complete address or ID.
fn candidate<'a>(kind: Kind, selected: &[String], input: &'a str) -> Option<&'a str> {
    let text = input.trim();
    let valid = match kind {
        Kind::Repo => repository(text),
        Kind::Channel => channel_id(text),
    };
    (valid && selected.len() < LIMIT && !contains(selected, text)).then_some(text)
}

/// Keep saved and manually entered choices visible even if discovery is partial.
fn rows(selected: &[String], offered: &[Item], query: &str) -> Vec<Item> {
    let query = query.trim().to_lowercase();
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    for id in selected {
        seen.insert(id.to_ascii_lowercase());
        let item = offered
            .iter()
            .find(|it| it.id.eq_ignore_ascii_case(id))
            .cloned()
            .unwrap_or_else(|| Item::plain(id));
        if item.matches(&query) {
            rows.push(item);
        }
    }
    for item in offered {
        if item.matches(&query) && seen.insert(item.id.to_ascii_lowercase()) {
            rows.push(item.clone());
        }
    }
    rows
}

impl Field {
    fn new(kind: Kind, ids: &[String], window: &mut Window, cx: &mut Context<Choices>) -> Self {
        let placeholder = match kind {
            Kind::Repo => "Search or enter owner/repo",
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
        repos: Entity<Repos>,
        config: &Config,
        check: &Check,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let watching = cx.observe(&repos, |this, repos, cx| {
            this.repos.repositories(repos.read(cx));
            cx.notify();
        });
        repos.update(cx, |repos, cx| repos.refresh(cx));
        let mut repositories = Field::new(Kind::Repo, &config.repos, window, cx);
        repositories.repositories(repos.read(cx));
        let channels = Field::new(Kind::Channel, &config.channels, window, cx);
        let mut this = Self {
            github: repos,
            repos: repositories,
            channels,
            team: config.team.clone(),
            more: false,
            reset_channel_search: false,
            _watching: watching,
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
        !self.repos.selected.is_empty()
    }

    fn field(&mut self, kind: Kind) -> &mut Field {
        match kind {
            Kind::Repo => &mut self.repos,
            Kind::Channel => &mut self.channels,
        }
    }

    fn row(&self, kind: Kind, item: &Item, cx: &Context<Self>) -> Div {
        let selected = match kind {
            Kind::Repo => &self.repos.selected,
            Kind::Channel => &self.channels.selected,
        };
        let id = item.id.clone();
        let checked = contains(selected, &id);
        let name = item.channel.as_ref().unwrap_or(&id);
        let action = if checked { "Remove" } else { "Add" };
        let mut label = h_flex().w_full().gap_2();
        if kind == Kind::Repo {
            label = label.child(theme::icon(picker::repo_icon(item.private), cx));
        }
        label = label.child(div().flex_1().min_w_0().truncate().child(name.clone()));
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
                        field.selected.retain(|it| !it.eq_ignore_ascii_case(&id));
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
        if checked && kind == Kind::Repo {
            if selected[0].eq_ignore_ascii_case(&id) {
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
                Kind::Channel => "No matches. Enter a Slack channel ID starting with C or G.",
            }));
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
        let github = self.github.read(cx);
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
        let invite = if self.more {
            "Invite the bot to each channel. For unlisted channels, enter the ID."
        } else {
            "Invite the bot to each channel you add."
        };
        v_flex()
            .w_full()
            .gap(px(18.))
            .child(
                self.selector(Kind::Repo, cx)
                    .children(hint.map(|text| theme::note(cx).child(text))),
            )
            .child(
                self.selector(Kind::Channel, cx)
                    .child(theme::note(cx).child(invite)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{Item, Kind, LIMIT, add, candidate, make_default, rows};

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
