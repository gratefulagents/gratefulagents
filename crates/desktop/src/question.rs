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
use runner_core::computer;
use runner_core::event::{Answer, Call};
use runner_core::project;
use runner_core::rules::{self, Rule};
use runner_core::tools::visible;
use runner_core::words::Reason;

use crate::setup::Fields;
use crate::theme;
use crate::tool::Tool;
use crate::transcript::{Answered, Transcript};

pub struct Question {
    pub seq: i64,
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
                window: None,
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

/// How a change to the user's project is asked: its sign, what the text to be
/// allowed is, and what the button that allows it does.
fn proposal(name: &str) -> Option<(Extra, &'static str, &'static str)> {
    Some(match name {
        project::START => (Extra::GitBranchPlus, "The new run’s task:", "Start run"),
        project::MESSAGE => (
            Extra::MessageSquare,
            "The run, and your message to it:",
            "Send message",
        ),
        project::STOP => (Extra::CircleStop, "The run to stop:", "Stop run"),
        project::REMEMBER => (
            Extra::BookmarkPlus,
            "The decision, as every run here would read it:",
            "Save decision",
        ),
        _ => return None,
    })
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
        reviewer,
        warning: warned,
    } = Reason::of(call, &question.reason);
    let quote = |who: &'static str, text: &str| {
        v_flex()
            .w_full()
            .gap_1()
            .pl_3()
            .border_l_2()
            .border_color(theme.border)
            .child(theme::note(cx).child(who))
            .child(div().text_sm().child(text.to_owned()))
    };
    // Command rules stay with the folder or repository, not the whole project.
    let rules = rules::always(call).filter(|_| !plain);
    let proposal = proposal(&call.name);
    let icon = Icon::new(match (proposal, is_tool) {
        (Some((icon, ..)), _) => icon,
        (None, true) => Extra::Plug,
        (None, false) => Extra::ShieldAlert,
    });
    let allow = proposal.map_or("Allow", |(_, _, does)| does);
    let always = match &rules {
        _ if runner_core::mcp::parts(&call.name)
            .is_some_and(|(server, _)| runner_core::mcp::slack::personal(server)) =>
        {
            "Always allow these arguments in this run"
        }
        _ if is_tool => "Always allow this tool in this run",
        Some(_) => "Always allow in this workspace",
        None => "Always allow in this run",
    };
    card(sign(icon, cx), asks.to_owned(), cx)
        .children(reviewer.map(|text| quote("The reviewer says", text)))
        .children(proposal.map(|(_, what, _)| theme::note(cx).child(what)))
        .when(
            proposal.is_none() && !is_tool && !place.is_empty(),
            |this| {
                let place = visible(place);
                let place = match is_patch {
                    true => format!("These files, for a run in {place}:"),
                    false => format!("In {place}:"),
                };
                this.child(theme::note(cx).child(place))
            },
        )
        .child(exactly(call, question.scope.clone()))
        // The question names the files; this is what would change in them.
        .when(is_patch, |this| {
            let written = || Some(exactly(call, tool.detail()?).into_any_element());
            this.children(tool.changes(cx).or_else(written))
        })
        .children(agent.map(|text| quote("The agent says", text)))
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
                        "“Always” covers this in every run in this workspace. It runs the \
                         workspace’s own code, which the agent can change:"
                    }
                    false => "“Always” covers this in every run in this workspace:",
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
                .child(answer(call, "allow", allow, Answer::Once, None, cx).primary())
                // The user decides about each change to their project.
                .when(!project::is_action(&call.name), |buttons| {
                    buttons
                        .child(answer(call, "always", always, Answer::Always, None, cx).outline())
                })
                .child(answer(call, "refuse", "Don’t allow", Answer::No, None, cx).outline()),
            aside,
            cx,
        ))
        .into_any_element()
}

/// Approve sharing here, never by answering on a phone or in a cloud run.
pub fn window(
    call: &Call,
    question: &Question,
    aside: bool,
    local: bool,
    cx: &Context<Transcript>,
) -> AnyElement {
    let share = computer::asks_to_share(&call.name);
    let desktop = call.name == computer::DESKTOP;
    #[cfg(target_os = "macos")]
    let limit = cx.global::<crate::computer::Limit>().0;
    #[cfg(not(target_os = "macos"))]
    let limit = service::ComputerUse {
        enabled: false,
        control: false,
        desktop: false,
        automatic: false,
    };
    let control = share && limit.control && call.arguments["control"] == true;
    let blocked = limit.check(desktop, call.name == computer::TOOL).err();
    let mut buttons = h_flex().flex_wrap().gap_2();
    if local && blocked.is_none() {
        let allow = |label: &'static str, control: bool| {
            let call = call.clone();
            let seq = question.seq;
            Button::new(SharedString::from(format!("window-{}-{control}", call.id)))
                .label(label)
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(Answered {
                        call_id: call.id.clone(),
                        answer: Answer::Once,
                        values: vec![],
                        window: Some((call.clone(), seq, control)),
                    })
                }))
        };
        buttons = if desktop && control {
            buttons
                .child(allow("Share desktop with control", true).primary())
                .child(allow("Share for guidance only", false).outline())
        } else if desktop {
            buttons.child(allow("Share desktop for guidance", false).primary())
        } else if control {
            buttons
                .child(allow("Choose window to control…", true).primary())
                .child(allow("Guide only…", false).outline())
        } else if share {
            buttons.child(allow("Choose window for guidance…", false).primary())
        } else if call.name == computer::OPEN {
            buttons.child(allow("Open app", false).primary())
        } else {
            buttons.child(allow("Allow once", false).primary())
        };
    }
    let buttons =
        buttons.child(answer(call, "refuse", "Don’t allow", Answer::No, None, cx).outline());
    let icon = sign(
        Icon::new(if desktop {
            Extra::Monitor
        } else {
            Extra::AppWindow
        }),
        cx,
    );
    card(icon, question.reason.clone(), cx)
        .when(local, |card| card.children(blocked.map(|why| theme::note(cx).child(why.to_string()))))
        .when(share, |card| {
            let access = if control {
                "Control lets the agent click, scroll and type after review. Guide only lets it look and point."
            } else {
                "The agent can look and point, but can’t click or type."
            };
            card.child(theme::note(cx).child("The agent asks for"))
                .child(div().text_sm().child(question.scope.clone()))
                .child(div().text_sm().child(access))
                .child(theme::note(cx).child(if desktop {
                    "App windows across all displays, including those behind gratefulagents, can go to the model. \
                     No picker will open. Hide private information first. Use Stop to end sharing."
                } else {
                    "Window images go to the model but aren’t saved in this chat. \
                     Hide private details first. Use Stop to end sharing."
                }))
        })
        .when(!share, |card| card.child(exactly(call, question.scope.clone())))
        .child(answers(buttons, aside, cx))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use runner_core::project;

    use super::proposal;

    #[test]
    fn each_project_change_says_what_its_button_does() {
        for name in [
            project::START,
            project::MESSAGE,
            project::STOP,
            project::REMEMBER,
        ] {
            assert!(project::is_action(name) && proposal(name).is_some());
        }
        // Looking changes nothing, so it is never asked this way.
        for name in [project::LIST, project::READ, "shell"] {
            assert!(proposal(name).is_none());
        }
    }
}
