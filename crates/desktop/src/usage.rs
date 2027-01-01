//! How much is used: of the conversation, before it is condensed, by the
//! run, in tokens, and of the subscription, in its windows of time. Quiet
//! beside the message box, with the details a click away. The user pays by
//! plan, so no money is shown.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::{Timestamp, ZonedDateTime, tz::TimeZone};
use runner_core::chatgpt::COMPACT_AT;
use runner_core::event::Usage;
use runner_core::model::{Allowance, ModelChoice, Window, when};
use runner_core::{ByProvider, Provider};

use crate::app::{Abort, App};
use crate::cloud::Account;
use crate::runs::Place;
use crate::settings;
use crate::sidebar;
use crate::theme;

/// How long what the provider said of the plan is taken to be all there is.
const FRESH: Duration = Duration::from_secs(60);
/// Older than this, it says when it was found out.
const OLD: i64 = 5 * 60;
/// Used this much of a window, it shows beside the message box.
const NEARLY: f64 = 90.0;

/// What is known of the plan, where runs work.
#[derive(Default)]
pub struct Plans {
    known: HashMap<(Place, Provider), Known>,
}

#[derive(Default)]
struct Known {
    limits: Option<Allowance>,
    /// Why it could not be found out last time.
    problem: Option<SharedString>,
    asked: Option<Instant>,
    reading: Option<Task<()>>,
}

/// A count of tokens, short.
pub fn tokens(count: u64) -> String {
    match count {
        0..1_000 => count.to_string(),
        1_000..10_000 => format!("{:.1}k", count as f64 / 1e3),
        10_000..1_000_000 => format!("{}k", count / 1_000),
        _ => format!("{:.1}M", count as f64 / 1e6),
    }
}

/// How full the conversation is, from 0 to 100, compared with where it is
/// condensed.
pub fn fullness(context: u64, at: u32) -> u64 {
    (context.saturating_mul(100) / u64::from(at)).min(100)
}

/// Show a percentage only where the agent actually requests compaction.
fn compact_at(model: &str, listed: Option<&ModelChoice>) -> Option<u32> {
    match (Provider::for_model(model), listed) {
        (_, Some(choice)) => choice.compact_at.filter(|&at| at > 0),
        (Provider::Copilot, None) => Some(runner_core::copilot::compact_at(model)),
        (Provider::ChatGpt, None) => Some(COMPACT_AT),
        (Provider::Claude, None) => runner_core::claude::default_compact_at(model),
    }
}

/// The server checks a shared Copilot grant for both places. The composer
/// and Accounts must refresh the same reading, even after a local turn.
fn plan_place(place: Place, provider: Provider, account: &Account) -> Place {
    if provider == Provider::Copilot && account.on_server() && !account.kept_here() {
        Place::Cloud
    } else {
        place
    }
}

impl App {
    /// Find out what is left of the plan where runs work, unless that was
    /// just done.
    pub(crate) fn read_limits(&mut self, cx: &mut Context<Self>) {
        let Some((place, model)) = self.selection(cx) else {
            return;
        };
        self.read_plan(place, Provider::for_model(model), false, cx);
    }

    pub(crate) fn read_plan(
        &mut self,
        place: Place,
        provider: Provider,
        refresh: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.can_use(place, provider) {
            return;
        }
        let place = plan_place(place, provider, &self.cloud.accounts[provider]);
        let known = self.plans.known.entry((place, provider)).or_default();
        let fresh = known.asked.is_some_and(|asked| asked.elapsed() < FRESH);
        if (!refresh && fresh) || known.reading.is_some() {
            return;
        }
        known.asked = Some(Instant::now());
        let runs = self.runs.clone();
        let work = tokio::spawn(async move { runs.limits(place, provider).await });
        let stop = Abort(work.abort_handle());
        known.reading = Some(cx.spawn(async move |this, cx| {
            let _stop = stop;
            let read = work.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                let known = this.plans.known.entry((place, provider)).or_default();
                known.reading = None;
                match read {
                    Ok(limits) => {
                        known.limits = Some(limits);
                        known.problem = None;
                    }
                    Err(error) => known.problem = Some(format!("{error:#}").into()),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// See how much of each plan is used, for whoever is about to choose one.
    pub(crate) fn read_plans(&mut self, place: Place, cx: &mut Context<Self>) {
        for provider in Provider::ALL {
            self.read_plan(place, provider, false, cx);
        }
    }

    /// How much of each plan is used, if that is known.
    pub(crate) fn used(&self, place: Place) -> ByProvider<Option<Used>> {
        ByProvider::new(|provider| {
            let place = plan_place(place, provider, &self.cloud.accounts[provider]);
            self.plans.summary(place, provider).used()
        })
    }

    /// Ask again after a turn, which used some.
    pub(crate) fn limits_changed(&mut self, place: Place) {
        for provider in Provider::ALL {
            let place = plan_place(place, provider, &self.cloud.accounts[provider]);
            if let Some(known) = self.plans.known.get_mut(&(place, provider)) {
                known.asked = None;
            }
        }
    }

    /// A quiet gauge beside the model: how full the conversation is, and a
    /// sign when the plan is nearly used up. The details open from it.
    pub(crate) fn render_usage(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (place, model) = self.selection(cx)?;
        let provider = Provider::for_model(model);
        if !self.can_use(place, provider) {
            return None;
        }
        let theme = cx.theme().clone();
        let owner = plan_place(place, provider, &self.cloud.accounts[provider]);
        let plan = self.plans.summary(owner, provider);
        let shown = self.shown.as_ref().map(|shown| shown.read(cx));
        let (spent, context) = match shown {
            Some(shown) => (Some(shown.spent), shown.context),
            None => (None, None),
        };
        let tight = plan.near_limit();
        let compact_at = compact_at(model, self.models.read(cx).at(place).choice(model));
        let full = context
            .zip(compact_at)
            .map(|(context, at)| fullness(context, at));
        let label = full.map(|full| format!("{full}%"));
        let mut said = match &label {
            Some(label) => format!("Usage: the conversation is {label} full"),
            None => "Usage".into(),
        };
        if tight {
            said.push_str(if label.is_some() { ", " } else { ": " });
            said.push_str(if provider == Provider::Copilot {
                "a Copilot allowance is nearly used up"
            } else {
                "the plan is nearly used up"
            });
        }
        let icon = theme::icon(Extra::CircleGauge, cx).small();
        let icon = match tight {
            true => icon.text_color(theme.warning),
            false => icon,
        };
        let button = Button::new("usage")
            .ghost()
            .small()
            .text_color(theme.muted_foreground)
            .icon(icon)
            .when_some(label, |button, label| button.label(label))
            .accessibility_label(said)
            .tooltip("How much is used");
        let details = Details {
            compact_at,
            spent,
            context,
            plan,
        };
        let app = cx.entity().downgrade();
        let popover = theme::over(Popover::new("usage-details"), cx)
            .p(px(12.))
            .anchor(Anchor::BottomRight)
            .trigger(button)
            .on_open_change(move |open, _, cx| {
                if *open {
                    app.update(cx, |this, cx| this.read_limits(cx)).ok();
                }
            })
            .content(move |_, _, cx| details.render(cx));
        Some(div().flex_none().child(popover).into_any_element())
    }
}

/// What the details say.
#[derive(Clone)]
struct Details {
    compact_at: Option<u32>,
    spent: Option<Usage>,
    context: Option<u64>,
    plan: Plan,
}

#[derive(Clone)]
pub(crate) struct Plan {
    provider: Provider,
    limits: Option<Allowance>,
    problem: Option<SharedString>,
    pub reading: bool,
}

/// How much of a plan is used, for a glance.
#[derive(Clone)]
pub(crate) struct Used {
    pub said: SharedString,
    percent: f64,
}

impl Used {
    pub(crate) fn bar(&self, cx: &gpui_kit::App) -> Div {
        let theme = cx.theme();
        let fill = match self.percent >= NEARLY {
            true => theme.warning,
            false => theme.muted_foreground,
        };
        bar(self.percent, px(4.), fill, cx)
    }
}

impl Plans {
    pub(crate) fn summary(&self, place: Place, provider: Provider) -> Plan {
        let known = self.known.get(&(place, provider));
        Plan {
            provider,
            limits: known.and_then(|known| known.limits.clone()),
            problem: known.and_then(|known| known.problem.clone()),
            reading: known.is_some_and(|known| known.reading.is_some()),
        }
    }
}

impl Details {
    fn render(&self, cx: &gpui_kit::App) -> Div {
        let part = |name: &'static str| {
            let name = theme::label(name, cx).line_height(px(17.));
            v_flex().gap(px(8.)).child(name)
        };
        let mut parts = Vec::new();
        if let Some(context) = self.context {
            let said = match self.compact_at {
                Some(at) => {
                    let gauge = Gauge {
                        name: "Filled".into(),
                        percent: fullness(context, at) as f64,
                        unit: "full",
                        nearly: false,
                        passed: None,
                        about: Some(format!(
                            "{} of {} tokens. When full, earlier steps are condensed to make room.",
                            tokens(context),
                            tokens(u64::from(at))
                        )),
                    };
                    gauge.render(false, cx).into_any_element()
                }
                None => theme::note(cx)
                    .child(format!("{} tokens at the last reply", tokens(context)))
                    .into_any_element(),
            };
            parts.push(part("Conversation").child(said));
        }
        if let Some(spent) = self.spent.filter(|spent| spent.input_tokens > 0) {
            // Numbers under each other, so they can be compared.
            let line = |name: &'static str, about: Option<String>, count: u64| {
                h_flex()
                    .gap(px(8.))
                    .line_height(px(17.))
                    .child(div().text_color(cx.theme().foreground).child(name))
                    .child(theme::note(cx).flex_1().min_w_0().children(about))
                    .child(
                        settings::numeral(div())
                            .text_color(cx.theme().foreground)
                            .child(tokens(count)),
                    )
            };
            let of =
                |count: u64, what: &str| (count > 0).then(|| format!("{} {what}", tokens(count)));
            let kept = of(spent.cached_input_tokens, "kept from before");
            let thought = of(spent.reasoning_tokens, "thinking");
            parts.push(
                part("This run, in tokens")
                    .gap(px(4.))
                    .child(line("Read", kept, spent.input_tokens))
                    .child(line("Wrote", thought, spent.output_tokens)),
            );
        }
        parts.push(
            part(match self.plan.provider {
                Provider::ChatGpt => "ChatGPT plan",
                Provider::Claude => "Claude Code plan",
                Provider::Copilot => "GitHub Copilot plan",
            })
            .child(self.plan.render(false, cx)),
        );
        let line = cx.theme().border;
        let parts = parts.into_iter().enumerate();
        v_flex()
            .w(px(304.))
            .gap(px(12.))
            .text_size(theme::SMALL)
            .children(parts.map(|(at, part)| {
                part.when(at > 0, |part| {
                    part.pt(px(12.)).border_t_1().border_color(line)
                })
            }))
    }
}

impl Plan {
    fn near_limit(&self) -> bool {
        self.used().is_some_and(|used| used.percent >= NEARLY)
    }

    /// Whether it says how long its windows are, and so how much of one has
    /// passed.
    pub(crate) fn timed(&self) -> bool {
        let windows = self.limits.iter().flat_map(|left| left.windows());
        windows
            .into_iter()
            .any(|(_, window)| window.minutes.is_some() && window.resets_at.is_some())
    }

    /// How much is used of the window that is nearest to its end, or until
    /// when nothing more can be asked for.
    pub(crate) fn used(&self) -> Option<Used> {
        let left = self.limits.as_ref()?;
        let limits = &left.limits;
        if limits.reached {
            let full = limits.windows.iter().filter(|it| it.used_percent >= 100.0);
            let resets = full.filter_map(|window| window.resets_at).max();
            let said = match resets.and_then(when) {
                Some(at) => format!("Limit reached until {at}").into(),
                None => "Limit reached".into(),
            };
            let percent = 100.0;
            return Some(Used { said, percent });
        }
        // Another plan's with a name are for one model, or not of the plan.
        let named = self.provider == Provider::Copilot;
        let many = if named {
            usize::MAX
        } else {
            limits.windows.len()
        };
        let used = |(_, window): &(String, &Window)| window.used_percent;
        let windows = left.windows().take(many);
        let (name, window) = windows.max_by(|one, other| used(one).total_cmp(&used(other)))?;
        let percent = window.used_percent;
        let shown = percent.round();
        let said = match name.starts_with(|first: char| first.is_ascii_digit()) {
            _ if named => format!("{name}: {shown}% used"),
            true => format!("{shown}% of {name} used"),
            false => format!("{shown}% of the {} used", name.to_lowercase()),
        };
        Some(Used {
            said: said.into(),
            percent,
        })
    }

    /// What is used of each window, one under the other, and whatever else
    /// there is to say. Where there is room, each of them is one `wide` line.
    pub(crate) fn render(&self, wide: bool, cx: &gpui_kit::App) -> Div {
        let theme = cx.theme();
        let note = |text: String| theme::note(cx).line_height(px(17.)).child(text);
        let mut plan = v_flex().gap(px(if wide { 4. } else { 12. }));
        match (&self.limits, &self.problem) {
            (Some(left), _) => {
                let limits = &left.limits;
                let reached = left
                    .reached()
                    .map(|said| note(said).text_color(theme.warning));
                let now = Timestamp::now().to_zoned_datetime(TimeZone::system());
                let gauges = left
                    .windows()
                    .map(|(name, window)| Gauge::of(name, window, &now).render(wide, cx));
                plan = plan.children(reached).children(gauges);
                let credits = left.credits_left();
                if left.windows().next().is_none() && credits.is_none() && !limits.reached {
                    plan = plan.child(note("No limit reported".into()));
                }
                plan = plan.children(credits.map(note));
                let age = sidebar::now() / 1000 - limits.at;
                let old = limits.at > 0 && (age > OLD || self.problem.is_some());
                let old = old.then(|| match sidebar::ago(limits.at * 1000, sidebar::now()) {
                    ago if ago == "now" => "Checked just now.".to_owned(),
                    ago => format!("Checked {ago} ago."),
                });
                let failed = self
                    .problem
                    .is_some()
                    .then(|| "Couldn’t check again.".into());
                let said: Vec<String> = [failed, old].into_iter().flatten().collect();
                if !said.is_empty() {
                    plan = plan.child(note(said.join(" ")));
                }
            }
            (None, Some(problem)) => plan = plan.child(note(format!("Not known: {problem}"))),
            (None, None) => {
                plan = plan.child(note(
                    match self.reading {
                        true => "Checking the plan…",
                        false => "Not known yet",
                    }
                    .into(),
                ));
            }
        }
        plan
    }
}

/// How much is used of something that runs out.
struct Gauge {
    name: SharedString,
    percent: f64,
    /// What the percentage is, after it.
    unit: &'static str,
    nearly: bool,
    /// How much of its time has passed, from 0 to 1, if that is known.
    passed: Option<f32>,
    about: Option<String>,
}

impl Gauge {
    fn of(name: String, window: &Window, now: &ZonedDateTime) -> Self {
        let passed = window.minutes.zip(window.resets_at).map(|(minutes, at)| {
            let left = (at - now.timestamp().as_second()) as f32;
            1. - left / (minutes * 60) as f32
        });
        Self {
            name: name.into(),
            percent: window.used_percent,
            unit: "used",
            nearly: window.used_percent >= NEARLY,
            passed: passed.filter(|passed| (0. ..=1.).contains(passed)),
            about: window.resets_at.and_then(|at| resets(at, now)),
        }
    }

    /// As one line, the name, bar, number and note each have a lane, so that
    /// those of every plan can be compared. Else they stand on each other.
    fn render(self, wide: bool, cx: &gpui_kit::App) -> impl IntoElement {
        let theme = cx.theme();
        let fill = match self.nearly {
            true => theme.warning,
            false => theme.foreground,
        };
        let shown = self.percent.round();
        let said = format!("{}: {shown}% {}", self.name, self.unit);
        let said = match &self.about {
            Some(about) => format!("{said}. {about}"),
            None => said,
        };
        let name = div().text_color(theme.foreground).child(self.name);
        let number = h_flex()
            .flex_none()
            .justify_end()
            .gap(px(4.))
            .child(
                settings::numeral(div())
                    .font_semibold()
                    .text_color(fill)
                    .child(format!("{shown}%")),
            )
            .child(theme::note(cx).child(self.unit));
        let bar = bar(self.percent, px(6.), fill, cx)
            .relative()
            .children(self.passed.map(|passed| {
                // Under the bar, as on a ruler.
                div()
                    .absolute()
                    .top(px(9.))
                    .left(relative(passed))
                    .w(px(1.))
                    .h(px(4.))
                    .bg(theme.muted_foreground)
            }));
        let about = self
            .about
            .map(|about| theme::note(cx).line_height(px(17.)).child(about));
        let gauge = div()
            .id(SharedString::from(format!("gauge-{said}")))
            .role(Role::Meter)
            .aria_label(said)
            .w_full();
        if wide {
            return gauge.child(
                h_flex()
                    .min_h(px(24.))
                    .gap(px(14.))
                    .text_sm()
                    .child(name.flex_none().w(px(112.)))
                    .child(div().flex_1().min_w_0().child(bar))
                    .child(number.w(px(68.)))
                    // As wide as the longest day.
                    .child(div().flex_none().w(px(180.)).children(about)),
            );
        }
        gauge.child(
            v_flex()
                .gap(px(6.))
                .child(
                    h_flex()
                        .gap(px(8.))
                        .justify_between()
                        .text_sm()
                        .line_height(px(20.))
                        .child(name.min_w_0())
                        .child(number),
                )
                .child(bar)
                .children(about),
        )
    }
}

/// When a window starts over, for someone who decides whether to wait for it:
/// in how long, if that is within a day, and else on what day.
fn resets(at: i64, now: &ZonedDateTime) -> Option<String> {
    let zone = now.time_zone().clone();
    let minutes = (at - now.timestamp().as_second()) / 60;
    let at = Timestamp::from_second(at).ok()?.to_zoned_datetime(zone);
    let time = at.strftime("%H:%M");
    Some(match minutes {
        ..1 => "Resets now".into(),
        1..60 => format!("Resets in {minutes}m, at {time}"),
        60..1440 => format!("Resets in {}h {}m, at {time}", minutes / 60, minutes % 60),
        1440..8640 => format!("Resets {}", settings::day(&at, now)),
        _ => format!("Resets {}", at.strftime("on %-d %B")),
    })
}

/// A bar that is `percent` full of `fill`.
fn bar(percent: f64, high: Pixels, fill: Hsla, cx: &gpui_kit::App) -> Div {
    let used = match percent > 0. {
        true => relative((percent / 100.0).clamp(0.01, 1.0) as f32),
        false => relative(0.),
    };
    div()
        .w_full()
        .h(high)
        .rounded_full()
        .bg(cx.theme().border)
        .child(div().h_full().rounded_full().bg(fill).w(used))
}

#[cfg(test)]
mod tests {
    use super::{compact_at, fullness, tokens};

    #[test]
    fn a_window_says_when_it_starts_over_as_shortly_as_it_can() {
        let now = jiff::civil::date(2027, 1, 1).at(9, 45, 0, 0);
        let now = now.in_tz("Asia/Ho_Chi_Minh").unwrap();
        let said =
            |minutes: i64| super::resets(now.timestamp().as_second() + minutes * 60, &now).unwrap();
        assert_eq!(said(0), "Resets now");
        assert_eq!(said(24), "Resets in 24m, at 10:09");
        assert_eq!(said(149), "Resets in 2h 29m, at 12:14");
        assert_eq!(said(4 * 1440 + 29), "Resets on Tuesday at 10:14");
        assert_eq!(said(31 * 1440), "Resets on 1 February");
    }

    #[test]
    fn only_a_shared_copilot_grant_uses_one_reading_in_both_places() {
        use super::{Account, Place, Provider, plan_place};
        use crate::share::Sharing;

        let mut account = Account::default();
        let here = |account: &Account| plan_place(Place::Here, Provider::Copilot, account);
        assert_eq!(here(&account), Place::Here);
        account.login = Some(api::LoginStatus {
            signed_in: true,
            account_id: None,
        });
        assert_eq!(here(&account), Place::Cloud);
        account.sharing = Sharing::Other;
        assert_eq!(here(&account), Place::Here);
        assert_eq!(
            plan_place(Place::Cloud, Provider::Copilot, &account),
            Place::Cloud
        );
    }

    #[test]
    fn named_copilot_allowances_warn_without_blocking_the_whole_plan() {
        let window = super::Window {
            minutes: None,
            used_percent: 94.5,
            resets_at: None,
        };
        let left = super::Allowance {
            named: vec![("AI credits".into(), window)],
            ..Default::default()
        };
        let mut plan = super::Plan {
            provider: super::Provider::Copilot,
            limits: Some(left),
            problem: None,
            reading: false,
        };
        assert!(plan.near_limit());
        // Extra ChatGPT windows belong to individual models or features.
        plan.provider = super::Provider::ChatGpt;
        assert!(!plan.near_limit());
    }

    #[test]
    fn the_gauge_follows_the_model_not_the_other_subscription() {
        use runner_core::{chatgpt, claude};

        assert_eq!(compact_at("gpt-test", None), Some(chatgpt::COMPACT_AT));
        let default = claude::DEFAULT_MODEL;
        assert_eq!(compact_at(default, None), Some(400_000));
        assert_eq!(compact_at("claude-unknown", None), None);

        let mut listed = super::ModelChoice {
            id: default.into(),
            ..super::ModelChoice::default()
        };
        assert_eq!(compact_at(default, Some(&listed)), None);
        listed.compact_at = Some(100_000);
        assert_eq!(compact_at(default, Some(&listed)), Some(100_000));

        let copilot = super::Provider::Copilot.default_model();
        listed.id = copilot.into();
        assert_eq!(
            compact_at(copilot, None),
            Some(runner_core::copilot::compact_at(copilot))
        );
        assert_eq!(compact_at(copilot, Some(&listed)), Some(100_000));
    }

    #[test]
    fn counts_are_short_and_plain() {
        let counts = [812, 4_520, 45_300, 1_234_567].map(tokens);
        assert_eq!(counts, ["812", "4.5k", "45k", "1.2M"]);
        assert_eq!(
            [0, 120_000, 240_000, 300_000].map(|c| fullness(c, super::COMPACT_AT)),
            [0, 50, 100, 100]
        );
    }
}
