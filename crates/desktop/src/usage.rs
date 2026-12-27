//! How much is used: of the conversation, before it is condensed, by the
//! run, in tokens, and of the subscription, in its windows of time. Quiet
//! beside the message box, with the details a click away. The user pays by
//! plan, so no money is shown.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::Provider;
use runner_core::chatgpt::COMPACT_AT;
use runner_core::event::Usage;
use runner_core::model::{Allowance, ModelChoice, Window, when};

use crate::app::{Abort, App};
use crate::runs::Place;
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

/// What a window of `minutes` is called.
pub fn window_name(minutes: Option<i64>) -> String {
    let Some(minutes) = minutes.filter(|minutes| *minutes > 0) else {
        return "Plan".into();
    };
    let count = |n: i64, one: &str| match n {
        1 => format!("1 {one}"),
        _ => format!("{n} {one}s"),
    };
    // ChatGPT's can be a few minutes off, which Codex allows for too.
    let about = |length: i64| (minutes - length).abs() * 20 <= length;
    match minutes {
        _ if about(300) => "5 hours".into(),
        _ if about(1_440) => "Day".into(),
        _ if about(10_080) => "Week".into(),
        _ if about(43_200) => "Month".into(),
        _ if about(525_600) => "Year".into(),
        _ if minutes % 1_440 == 0 => count(minutes / 1_440, "day"),
        _ if minutes % 60 == 0 => count(minutes / 60, "hour"),
        _ => count(minutes, "minute"),
    }
}

/// Each window over which use is counted, with what it is called.
fn windows(left: &Allowance) -> impl Iterator<Item = (String, &Window)> {
    let plan = left.limits.windows.iter();
    let plan = plan.map(|window| (window_name(window.minutes), window));
    let named = left.named.iter().map(|(name, window)| {
        let name = match window.minutes {
            Some(_) => format!("{name} · {}", window_name(window.minutes)),
            None => name.clone(),
        };
        (name, window)
    });
    plan.chain(named)
}

/// What is left of the credits, and whether they are being used now.
fn credits(left: &Allowance) -> Option<String> {
    let credits = left.credits.clone()?;
    let used_up = left.limits.windows.iter().any(|w| w.used_percent >= 100.0);
    Some(match used_up && !left.limits.reached {
        true => format!("{credits} Runs use them until the limit resets."),
        false => credits,
    })
}

/// How full the conversation is, from 0 to 100, compared with where it is
/// condensed.
pub fn fullness(context: u64, at: u32) -> u64 {
    (context.saturating_mul(100) / u64::from(at)).min(100)
}

/// Show a percentage only where the agent actually requests compaction.
fn compact_at(model: &str, listed: Option<&ModelChoice>) -> Option<u32> {
    if let Some(choice) = listed {
        return choice.compact_at.filter(|&at| at > 0);
    }
    match Provider::for_model(model) {
        Provider::ChatGpt => Some(COMPACT_AT),
        Provider::Claude => runner_core::claude::default_compact_at(model),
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

    /// Ask again after a turn, which used some.
    pub(crate) fn limits_changed(&mut self, place: Place) {
        for provider in Provider::ALL {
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
        let plan = self.plans.summary(place, provider);
        let shown = self.shown.as_ref().map(|shown| shown.read(cx));
        let (spent, context) = match shown {
            Some(shown) => (Some(shown.spent), shown.context),
            None => (None, None),
        };
        let tight = plan
            .limits
            .as_ref()
            .is_some_and(|Allowance { limits, .. }| {
                limits.reached || limits.windows.iter().any(|w| w.used_percent >= NEARLY)
            });
        let compact_at = compact_at(model, self.models.read(cx).at(place).choice(model));
        let full = context
            .zip(compact_at)
            .map(|(context, at)| fullness(context, at));
        let label = full.map(|full| format!("{full}%"));
        let said = match (&label, tight) {
            (Some(label), false) => format!("Usage: the conversation is {label} full"),
            (Some(label), true) => {
                format!("Usage: the conversation is {label} full, the plan nearly used up")
            }
            (None, false) => "Usage".into(),
            (None, true) => "Usage: the plan is nearly used up".into(),
        };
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
            provider,
            spent,
            context,
            plan,
        };
        let app = cx.entity().downgrade();
        let popover = Popover::new("usage-details")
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
    provider: Provider,
    spent: Option<Usage>,
    context: Option<u64>,
    plan: Plan,
}

#[derive(Clone)]
pub(crate) struct Plan {
    limits: Option<Allowance>,
    problem: Option<SharedString>,
    pub reading: bool,
}

impl Plans {
    pub(crate) fn summary(&self, place: Place, provider: Provider) -> Plan {
        let known = self.known.get(&(place, provider));
        Plan {
            limits: known.and_then(|known| known.limits.clone()),
            problem: known.and_then(|known| known.problem.clone()),
            reading: known.is_some_and(|known| known.reading.is_some()),
        }
    }
}

impl Details {
    fn render(&self, cx: &gpui_kit::App) -> Div {
        let heading = |text: &'static str| div().font_weight(FontWeight::MEDIUM).child(text);
        let mut parts = Vec::new();
        if let Some(context) = self.context {
            let line = match self.compact_at {
                Some(at) => format!(
                    "{} of {} tokens. Past that, the earlier steps are condensed to make room.",
                    tokens(context),
                    tokens(u64::from(at))
                ),
                None => format!("{} tokens at the last reply.", tokens(context)),
            };
            let gauge = self
                .compact_at
                .map(|at| bar(fullness(context, at) as f64, false, cx));
            parts.push(
                v_flex()
                    .gap_1()
                    .child(heading("Conversation"))
                    .children(gauge)
                    .child(theme::note(cx).child(line)),
            );
        }
        if let Some(spent) = self.spent.filter(|spent| spent.input_tokens > 0) {
            let mut read = format!("Read {} tokens", tokens(spent.input_tokens));
            if spent.cached_input_tokens > 0 {
                let kept = tokens(spent.cached_input_tokens);
                read.push_str(&format!(", {kept} of them kept from before"));
            }
            let mut wrote = format!("Wrote {}", tokens(spent.output_tokens));
            if spent.reasoning_tokens > 0 {
                let thought = tokens(spent.reasoning_tokens);
                wrote.push_str(&format!(", {thought} of them thinking"));
            }
            parts.push(
                v_flex()
                    .gap_1()
                    .child(heading("This run"))
                    .child(theme::note(cx).child(format!("{read}.")))
                    .child(theme::note(cx).child(format!("{wrote}."))),
            );
        }
        let plan = v_flex().gap_1().child(heading(match self.provider {
            Provider::ChatGpt => "ChatGPT plan",
            Provider::Claude => "Claude Code plan",
        }));
        parts.push(self.plan.render(plan, cx));
        v_flex()
            .w(px(300.))
            .p_1()
            .gap_3()
            .text_size(theme::SMALL)
            .children(parts)
    }
}

impl Plan {
    pub(crate) fn render(&self, mut plan: Div, cx: &gpui_kit::App) -> Div {
        let theme = cx.theme();
        match (&self.limits, &self.problem) {
            (Some(left), _) => {
                let limits = &left.limits;
                if limits.reached {
                    let next = limits.windows.iter().filter(|w| w.used_percent >= 100.0);
                    let resets = next.filter_map(|w| w.resets_at).max();
                    let said = match (&left.why, resets.and_then(when)) {
                        (Some(why), _) => why.clone(),
                        (None, Some(at)) => format!("The limit is reached. It resets at {at}."),
                        (None, None) => "The limit is reached.".into(),
                    };
                    plan = plan.child(div().text_color(theme.warning).child(said));
                }
                for (name, window) in windows(left) {
                    plan = plan.child(self.render_window(name, window, cx));
                }
                let credits = credits(left);
                if windows(left).next().is_none() && credits.is_none() && !limits.reached {
                    plan = plan.child(theme::note(cx).child("No limit reported."));
                }
                plan = plan.children(credits.map(|credits| theme::note(cx).child(credits)));
                if self.problem.is_some() {
                    plan = plan.child(theme::note(cx).child("Could not refresh usage."));
                }
                let age = sidebar::now() / 1000 - limits.at;
                if age > OLD || self.problem.is_some() {
                    let ago = sidebar::ago(limits.at * 1000, sidebar::now());
                    plan = plan.child(theme::note(cx).child(format!("Checked {ago} ago.")));
                }
            }
            (None, Some(problem)) => {
                let said = format!("Not known: {problem}");
                plan = plan.child(theme::note(cx).child(said));
            }
            (None, None) => {
                let said = match self.reading {
                    true => "Checking the plan…",
                    false => "Not known yet.",
                };
                plan = plan.child(theme::note(cx).child(said));
            }
        }
        plan
    }

    fn render_window(&self, name: String, window: &Window, cx: &gpui_kit::App) -> Div {
        let used = window.used_percent;
        let resets = window.resets_at.and_then(when);
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .justify_between()
                    .gap_2()
                    .child(div().min_w_0().truncate().child(name))
                    .child(
                        theme::note(cx)
                            .flex_none()
                            .child(format!("{}% used", used.round())),
                    ),
            )
            .child(bar(used, used >= NEARLY, cx))
            .children(resets.map(|at| theme::note(cx).child(format!("Resets at {at}."))))
    }
}

/// A thin bar, `percent` full.
fn bar(percent: f64, warn: bool, cx: &gpui_kit::App) -> Div {
    let theme = cx.theme();
    let fill = match warn {
        true => theme.warning,
        false => theme.muted_foreground,
    };
    div()
        .w_full()
        .h(px(4.))
        .rounded_full()
        .bg(theme.border)
        .child(
            div()
                .h_full()
                .rounded_full()
                .bg(fill)
                .w(relative((percent / 100.0).clamp(0.0, 1.0) as f32)),
        )
}

#[cfg(test)]
mod tests {
    use runner_core::model::Limits;

    use super::{Allowance, Window, compact_at, credits, fullness, tokens, window_name, windows};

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
    }

    #[test]
    fn counts_and_windows_are_short_and_plain() {
        let counts = [812, 4_520, 45_300, 1_234_567].map(tokens);
        assert_eq!(counts, ["812", "4.5k", "45k", "1.2M"]);
        for (minutes, name) in [
            (Some(300), "5 hours"),
            (Some(299), "5 hours"),
            (Some(10_080), "Week"),
            (Some(10_081), "Week"),
            (Some(1_440), "Day"),
            (Some(4_320), "3 days"),
            (Some(43_800), "Month"),
            (Some(525_600), "Year"),
            (Some(120), "2 hours"),
            (Some(90), "90 minutes"),
            (None, "Plan"),
        ] {
            assert_eq!(window_name(minutes), name);
        }
        assert_eq!(
            [0, 120_000, 240_000, 300_000].map(|c| fullness(c, super::COMPACT_AT)),
            [0, 50, 100, 100]
        );
    }

    #[test]
    fn what_is_left_names_each_limit_and_says_when_credits_are_used() {
        let window = |minutes, used_percent| Window {
            minutes,
            used_percent,
            resets_at: None,
        };
        let mut left = Allowance {
            limits: Limits {
                windows: vec![window(Some(300), 40.0)],
                ..Limits::default()
            },
            named: vec![
                ("Fast model".into(), window(Some(10_080), 5.0)),
                ("Monthly credits".into(), window(None, 32.0)),
            ],
            credits: Some("12 credits left.".into()),
            why: None,
        };
        let names: Vec<String> = windows(&left).map(|(name, _)| name).collect();
        assert_eq!(names, ["5 hours", "Fast model · Week", "Monthly credits"]);
        assert_eq!(credits(&left).unwrap(), "12 credits left.");
        left.limits.windows[0].used_percent = 100.0;
        assert_eq!(
            credits(&left).unwrap(),
            "12 credits left. Runs use them until the limit resets."
        );
        // Not if something else holds everything up.
        left.limits.reached = true;
        assert_eq!(credits(&left).unwrap(), "12 credits left.");
    }
}
