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
use crate::cloud::Account;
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
        let plan = v_flex().gap_1().child(heading(match self.plan.provider {
            Provider::ChatGpt => "ChatGPT plan",
            Provider::Claude => "Claude Code plan",
            Provider::Copilot => "GitHub Copilot plan",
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
    fn near_limit(&self) -> bool {
        self.limits.as_ref().is_some_and(|left| {
            left.limits.reached
                || left.limits.windows.iter().any(|w| w.used_percent >= NEARLY)
                || (self.provider == Provider::Copilot
                    && left.named.iter().any(|(_, w)| w.used_percent >= NEARLY))
        })
    }

    pub(crate) fn render(&self, mut plan: Div, cx: &gpui_kit::App) -> Div {
        let theme = cx.theme();
        match (&self.limits, &self.problem) {
            (Some(left), _) => {
                let limits = &left.limits;
                let reached = left.reached();
                let reached = reached.map(|said| div().text_color(theme.warning).child(said));
                plan = plan.children(reached);
                for (name, window) in left.windows() {
                    plan = plan.child(self.render_window(name, window, cx));
                }
                let credits = left.credits_left();
                if left.windows().next().is_none() && credits.is_none() && !limits.reached {
                    plan = plan.child(theme::note(cx).child("No limit reported."));
                }
                plan = plan.children(credits.map(|credits| theme::note(cx).child(credits)));
                if self.problem.is_some() {
                    plan = plan.child(theme::note(cx).child("Could not refresh usage."));
                }
                let age = sidebar::now() / 1000 - limits.at;
                if limits.at > 0 && (age > OLD || self.problem.is_some()) {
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
    use super::{compact_at, fullness, tokens};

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
