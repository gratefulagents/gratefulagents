//! What the user has to allow before a call runs. It stands out from the rest
//! of the run, and it keeps apart what gratefulagents says and what the agent says:
//! the agent may write anything to be allowed.

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::event::{Answer, Call};
use runner_core::rules::{self, Rule};
use runner_core::tools::visible;
use runner_core::words::Reason;

use crate::setup::Fields;
use crate::theme;
use crate::tool::Tool;
use crate::transcript::{Answered, Transcript};

pub struct Question {
    /// Exactly what would be allowed.
    pub scope: SharedString,
    pub reason: SharedString,
    /// Values to type in with the answer, and their fields once shown.
    pub secrets: Vec<String>,
    pub fields: Option<Fields>,
}

/// The card of a question: what it is about, what is asked, and the rest.
pub fn card(sign: impl IntoElement, asks: impl Into<SharedString>, cx: &App) -> Div {
    let theme = cx.theme();
    v_flex()
        .w_full()
        .my_2()
        .p(px(14.))
        .gap_3()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.warning.opacity(0.5))
        .bg(theme.warning.opacity(0.04))
        .child(
            h_flex()
                .w_full()
                .gap(px(10.))
                .child(div().flex_none().self_start().child(sign))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(theme::READING)
                        .font_medium()
                        .child(asks.into()),
                ),
        )
}

/// The sign of a question about something other than a service.
pub fn sign(icon: impl Into<Icon>, cx: &App) -> AnyElement {
    div()
        .pt(px(4.))
        .child(icon.into().small().text_color(cx.theme().warning))
        .into_any_element()
}

/// Something gratefulagents warns about.
pub fn warning(text: impl Into<SharedString>, cx: &App) -> Div {
    let theme = cx.theme();
    theme::notice(Icon::new(IconName::TriangleAlert), theme.warning, text, cx)
        .text_color(theme.foreground)
}

/// Exactly what would be allowed or saved. What does not fit can be scrolled
/// to, and it says how much there is.
pub fn exactly(call: &Call, text: SharedString) -> theme::Whole {
    theme::Whole {
        id: format!("scope-{}", call.id).into(),
        text,
        height: px(340.),
    }
}

/// A button that gives `answer`, with what is typed in `fields` if it is yes.
pub fn answer(
    call: &Call,
    name: &str,
    label: &'static str,
    answer: Answer,
    fields: Option<&Fields>,
    cx: &Context<Transcript>,
) -> Button {
    let call_id = call.id.clone();
    let fields = fields.cloned();
    Button::new(SharedString::from(format!("{name}-{call_id}")))
        .label(label)
        .on_click(cx.listener(move |_, _, _, cx| {
            let values = match (&fields, answer) {
                (Some(fields), Answer::Once) => fields.values(cx),
                _ => Vec::new(),
            };
            cx.emit(Answered {
                call_id: call_id.clone(),
                answer,
                values,
            });
        }))
}

/// The `buttons` under a question. In a pane the user is not in only their
/// place is kept, as the first click there goes to the pane.
pub fn answers(buttons: Div, aside: bool, cx: &App) -> Div {
    if !aside {
        return buttons;
    }
    div().relative().child(buttons.invisible()).child(
        theme::note(cx)
            .absolute()
            .top_0()
            // As high as the first line of buttons.
            .h(px(30.))
            .flex()
            .items_center()
            .child("Click to answer"),
    )
}

/// A question about anything but the setup, with its answers. `place` is
/// where the run works, `plain` is for one that is in no project, and `aside`
/// for one in a pane the user is not in.
pub fn question(
    tool: &Tool,
    question: &Question,
    place: &SharedString,
    plain: bool,
    aside: bool,
    cx: &Context<Transcript>,
) -> AnyElement {
    let theme = cx.theme();
    let call = &tool.call;
    let is_tool = runner_core::mcp::is_tool(&call.name);
    let is_patch = call.name == "apply_patch";
    let Reason {
        asks,
        agent,
        warning: warned,
    } = Reason::of(call, &question.reason);
    // Exactly what the service saves for "always", which is for a project.
    let rules = rules::always(call).filter(|_| !plain);
    let icon = Icon::new(match is_tool {
        true => Extra::Plug,
        false => Extra::ShieldAlert,
    });
    let always = match &rules {
        _ if runner_core::mcp::parts(&call.name)
            .is_some_and(|(server, _)| runner_core::mcp::slack::personal(server)) =>
        {
            "Always allow these arguments in this run"
        }
        _ if is_tool => "Always allow this tool in this run",
        Some(_) => "Always allow in this project",
        None => "Always allow in this run",
    };
    card(sign(icon, cx), asks.to_owned(), cx)
        .when(!is_tool && !place.is_empty(), |this| {
            let place = visible(place);
            let place = match is_patch {
                true => format!("These files, for a run in {place}:"),
                false => format!("In {place}:"),
            };
            this.child(theme::note(cx).child(place))
        })
        .child(exactly(call, question.scope.clone()))
        // The question names the files; this is what would change in them.
        .when(is_patch, |this| {
            let written = || Some(exactly(call, tool.detail()?).into_any_element());
            this.children(tool.changes(cx).or_else(written))
        })
        .children(agent.map(|agent| {
            v_flex()
                .w_full()
                .gap_1()
                .pl_3()
                .border_l_2()
                .border_color(theme.border)
                .child(theme::note(cx).child("The agent says"))
                .child(div().text_sm().child(agent.to_owned()))
        }))
        .when(!warned.is_empty(), |this| {
            this.child(warning(warned.to_owned(), cx))
        })
        .children(rules.map(|rules| {
            let code = rules.iter().any(|rule| rule.more);
            v_flex()
                .w_full()
                .gap_1()
                .child(theme::note(cx).child(match code {
                    true => {
                        "“Always” covers this in every run in this project. It runs the \
                         project’s own code, which the agent can change:"
                    }
                    false => "“Always” covers this in every run in this project:",
                }))
                .children(
                    rules
                        .iter()
                        .map(|rule| theme::mono(cx).child(Rule::shown(rule))),
                )
        }))
        .child(answers(
            h_flex()
                .gap_2()
                .flex_wrap()
                .child(answer(call, "allow", "Allow", Answer::Once, None, cx).primary())
                .child(answer(call, "always", always, Answer::Always, None, cx).outline())
                .child(answer(call, "refuse", "Don’t allow", Answer::No, None, cx).outline()),
            aside,
            cx,
        ))
        .into_any_element()
}
