//! The pull requests a run opened, which [`runner_core::told`] finds: what
//! GitHub says of them, and how each is shown.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::github::{self, Api, Check, Checks, PullState, SITE};
use runner_core::told::pulls;
pub use runner_core::told::pulls::Created;
use runner_core::tools::visible;
use runner_core::words::quoted;

use crate::app::{Abort, App};
use crate::runs::Place;
use crate::ship::{Pulled, checked, in_short};
use crate::{git, theme};

/// With more checks than this, they are not a cell each.
const CELLS: usize = 24;
/// How many of the checks that failed are named.
const NAMED: usize = 6;

#[derive(Default)]
pub struct Pulls {
    pub told: pulls::Pulls,
    /// What was last read of each, by its address.
    read: HashMap<String, Read>,
    reading: Option<Task<()>>,
}

/// What GitHub said of one last, and when to ask again.
struct Read {
    details: Option<Pulled>,
    again: Instant,
}

/// The page of pull request `number` of the repository `repo`.
fn page(repo: &str, number: u64) -> String {
    format!("{SITE}/{repo}/pull/{number}")
}

/// Pull requests that belong together, each in a row of its own.
pub fn card(rows: impl IntoIterator<Item = AnyElement>, cx: &gpui_kit::App) -> Div {
    let line = cx.theme().border;
    let rows = rows.into_iter().enumerate().map(|(at, row)| {
        let line = (at > 0).then(|| div().my(px(4.)).mx(px(8.)).h_px().bg(line));
        div().children(line).child(row)
    });
    theme::card(cx).p(px(4.)).children(rows)
}

/// One pull request, wherever it is shown: its number and title, whether it
/// is open, and how its checks stand. That opens its page, and under it is
/// each check that failed. Of one GitHub does not tell about, only what the
/// agent called it is known.
pub fn row(
    repo: &str,
    number: u64,
    title: &str,
    details: Option<&Pulled>,
    cx: &gpui_kit::App,
) -> AnyElement {
    let theme = cx.theme();
    let title = match details {
        Some(details) => quoted(&visible(&details.pull.title)),
        None => title.to_owned(),
    };
    let state = details.map(Pulled::state);
    let checks = details.and_then(|details| details.checks.as_ref());
    let mut label = format!("Open {repo} #{number} on GitHub");
    if !title.is_empty() {
        label.push_str(&format!(": {title}"));
    }
    if let Some(state) = state {
        label.push_str(&format!(", {state}"));
    }
    if let Some(checks) = checks {
        label.push_str(&format!(", {}", checked(checks)));
    }
    let label = SharedString::from(label);
    let hash = format!("#{number}");
    let quiet = (0..hash.len(), HighlightStyle::color(theme.muted_foreground));
    let name = StyledText::new(format!("{hash} {title}").trim_end().to_owned());
    let stands = h_flex()
        .h(px(18.))
        .gap(px(8.))
        .text_size(theme::SMALL)
        .text_color(theme.muted_foreground)
        .map(|line| match state {
            // As high, so that nothing moves once more is known.
            None => line.child(div().min_w_0().truncate().child(repo.to_owned())),
            Some(state) => {
                let color = match state {
                    "Open" => theme.foreground,
                    _ => theme.muted_foreground,
                };
                line.child(theme::chip(state, color, cx))
                    .children(checks.map(|checks| cells(checks, cx)))
                    .children(checks.map(|checks| {
                        div()
                            .min_w_0()
                            .truncate()
                            .when(!checks.failed.is_empty(), |this| {
                                this.text_color(theme.danger)
                            })
                            .child(in_short(checks))
                    }))
            }
        });
    let url = page(repo, number);
    let opens = h_flex()
        .id(SharedString::from(format!("pull-{repo}-{number}")))
        .role(Role::Link)
        .aria_label(label.clone())
        .tab_index(0)
        .items_start()
        .gap(px(10.))
        .px(px(7.))
        .py(px(5.))
        .rounded(theme.radius)
        .border_1()
        .border_color(transparent_black())
        .cursor_pointer()
        .hover(|this| this.bg(theme.list_hover))
        .focus_visible(|this| this.border_color(theme.ring))
        .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
        .on_click(move |_, _, cx| cx.open_url(&url))
        .child(sign(Extra::GitPullRequest, cx))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(4.))
                .child(
                    div()
                        .text_sm()
                        .line_height(px(20.))
                        .line_clamp(2)
                        .text_ellipsis()
                        .child(name.with_highlights([quiet])),
                )
                .child(stands),
        )
        .child(sign(IconName::ExternalLink, cx))
        .test_support();
    let failed = checks.map(|checks| &checks.failed[..]).unwrap_or_default();
    let failed = (!failed.is_empty()).then(|| {
        let more = failed.len().saturating_sub(NAMED);
        let each = failed.iter().take(NAMED).enumerate();
        h_flex()
            .flex_wrap()
            .pl(px(26.))
            .pr(px(8.))
            .pb(px(6.))
            .gap_x(px(4.))
            .text_size(theme::SMALL)
            .children(each.map(|(at, check)| failing((repo, number, at), check, cx)))
            .children((more > 0).then(|| {
                let more = format!("and {more} more");
                theme::note(cx).px(px(5.)).line_height(px(22.)).child(more)
            }))
    });
    v_flex().child(opens).children(failed).into_any_element()
}

/// An icon in the middle of the first line beside it.
fn sign(icon: impl Into<Icon>, cx: &gpui_kit::App) -> Div {
    h_flex()
        .flex_none()
        .w(px(14.))
        .h(px(20.))
        .justify_center()
        .child(theme::icon(icon, cx))
}

/// A check that failed, which opens its page.
fn failing(
    (repo, number, at): (&str, u64, usize),
    check: &Check,
    cx: &gpui_kit::App,
) -> Stateful<Div> {
    let theme = cx.theme();
    h_flex()
        .id(SharedString::from(format!("failed-{repo}-{number}-{at}")))
        .min_w_0()
        .max_w_full()
        .h(px(22.))
        .px(px(5.))
        .gap(px(5.))
        .rounded(theme.radius)
        .border_1()
        .border_color(transparent_black())
        .child(theme::icon(IconName::CircleX, cx).text_color(theme.danger))
        .child(div().min_w_0().truncate().child(check.name.clone()))
        .when_some(check.url.clone(), |this, url| {
            this.role(Role::Link)
                .aria_label(format!("Open the failed check {} on GitHub", check.name))
                .tab_index(0)
                .cursor_pointer()
                .hover(|this| this.bg(theme.list_hover))
                .focus_visible(|this| this.border_color(theme.ring))
                .tooltip(|window, cx| Tooltip::new("See why on GitHub").build(window, cx))
                .on_click(move |_, _, cx| cx.open_url(&url))
        })
}

/// The checks as cells in a row, those that failed first: one each, or with
/// so many that they could not be told apart, one for all that stand alike,
/// as long as they are many.
fn cells(checks: &Checks, cx: &gpui_kit::App) -> Div {
    let theme = cx.theme();
    let all = [
        (checks.failed.len(), theme.danger),
        (checks.passed, theme.success),
        (checks.running, theme.muted_foreground.opacity(0.4)),
    ];
    let each = all.iter().map(|(count, _)| count).sum::<usize>() <= CELLS;
    let cells = all.into_iter().flat_map(|(count, color)| {
        let (cells, long) = match each {
            true => (count, 1.),
            false => (count.min(1), count as f32),
        };
        let cell = move |_| {
            let cell = div().flex_1().flex_grow(long).min_w(px(2.));
            cell.h_full().rounded(px(1.)).bg(color)
        };
        (0..cells).map(cell)
    });
    h_flex()
        .flex_1()
        .min_w(px(16.))
        .h(px(4.))
        .gap(px(2.))
        .items_stretch()
        .children(cells)
}

impl Pulls {
    pub fn details(&self, one: &Created) -> Option<&Pulled> {
        self.read.get(&one.url())?.details.as_ref()
    }
}

impl App {
    /// Only while the overview of this run is on screen. A link works even
    /// when there is no checkout, no access to GitHub, or no network.
    pub(crate) fn refresh_pulls(&self, cx: &mut Context<Self>) {
        let (Some(shown), Some(run)) = (&self.shown, self.shown_run(cx)) else {
            return;
        };
        let pulls = &shown.read(cx).pulls;
        if pulls.reading.is_some() {
            return;
        }
        let now = Instant::now();
        let due = pulls.told.shown().find(|one| {
            let read = pulls.read.get(&one.url());
            let merged = |read: &Read| read.details.as_ref().is_some_and(|d| d.pull.merged);
            read.is_none_or(|read| read.again <= now && !merged(read))
        });
        let Some(one) = due else { return };
        let (repo, number, url) = (one.repo.clone(), one.number, one.url());
        let (home, folder) = (self.home.clone(), run.folder.clone());
        let cloud = self.runs.cloud().clone();
        let id = run.id.clone();
        let read = tokio::spawn(async move {
            // Never use a URL from the chat as a request or spend the user's
            // token on a repository other than the one they chose.
            let remote = match id.place {
                Place::Here => git::remote(&folder?, &home).await?,
                Place::Cloud => cloud
                    .runs()
                    .borrow()
                    .iter()
                    .find(|r| r.id == id.id)?
                    .repo
                    .clone(),
            };
            if !git::key(&remote).eq_ignore_ascii_case(&format!("github.com/{repo}")) {
                return None;
            }
            let github = cloud.borrow_github().await.ok().flatten();
            let token = github.as_ref().map_or("", |g| g.token.as_str());
            let api = Api::new(github::API).ok()?;
            let pull = api.pull(token, &repo, number).await.ok()?;
            let details = Pulled::read(&api, token, &repo, pull).await;
            Some((details, !token.is_empty()))
        });
        let stop = Abort(read.abort_handle());
        shown.update(cx, |shown, cx| {
            shown.pulls.reading = Some(cx.spawn(async move |this, cx| {
                let _stop = stop;
                let result = read.await.ok().flatten();
                this.update(cx, |this, cx| {
                    this.pulls.reading = None;
                    let fast =
                        matches!(&result, Some((d, true)) if d.pull.state == PullState::Open);
                    let wait = Duration::from_secs(if fast { 45 } else { 300 });
                    let read = Read {
                        details: result.map(|(details, _)| details),
                        again: Instant::now() + wait,
                    };
                    this.pulls.read.insert(url, read);
                    cx.notify();
                })
                .ok();
            }));
        });
    }
}
