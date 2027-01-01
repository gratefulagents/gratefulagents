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
use runner_core::words::{Reason, quoted};

use crate::patch::{FilePatch, What};
use crate::setup::Fields;
use crate::theme;
use crate::tool::{Tool, mark, marked};
use crate::transcript::{Answered, Transcript};

/// How far from its edges all in a card is.
const PAD: Pixels = px(14.);
/// The least a part of a card that is scrolled shows of it.
const LEAST: Pixels = px(116.);

pub struct Question {
    pub seq: i64,
    /// Exactly what would be allowed.
    pub scope: SharedString,
    pub reason: SharedString,
    /// Values to type in with the answer, and their fields once shown.
    pub secrets: Vec<String>,
    pub fields: Option<Fields>,
    /// How high what it is about can be drawn, so that the answers under it
    /// stay in sight.
    pub room: Pixels,
}

impl Question {
    /// The room left for what a question is about in a conversation that is
    /// `high`.
    pub fn room(high: Pixels) -> Pixels {
        (high - px(250.)).clamp(LEAST, px(340.))
    }

    /// Exactly what would be allowed by it, which asks about `call`, where
    /// so much is `taken` by what else the card says.
    pub fn exactly(&self, call: &Call, taken: Pixels) -> theme::Whole {
        theme::Whole {
            height: (self.room - taken).max(LEAST),
            ..exactly(call, self.scope.clone())
        }
    }
}

/// The card of a question: what it is about and what is asked, in the one
/// place that is amber, and under that the rest. What is asked ends at its
/// question mark: what that means comes after it.
pub fn card(sign: impl IntoElement, asks: impl Into<SharedString>, cx: &App) -> Div {
    let theme = cx.theme();
    let asks: SharedString = asks.into();
    let (asks, means) = match asks.split_once("? ") {
        Some((asks, means)) => (format!("{asks}?").into(), Some(means.to_owned())),
        None => (asks, None),
    };
    v_flex()
        .w_full()
        .my(px(10.))
        .p(PAD)
        .gap_3()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.warning.opacity(0.5))
        .child(
            h_flex()
                .mx(-PAD)
                .mt(-PAD)
                .px(PAD)
                .py(px(11.))
                .gap(px(8.))
                .rounded_t(theme.radius_lg - px(1.))
                .bg(theme.warning.opacity(0.1))
                .child(div().flex_none().self_start().child(sign))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(15.))
                        .line_height(px(22.))
                        .font_semibold()
                        .child(asks),
                ),
        )
        .children(means.map(said))
}

/// A paragraph of ours in a card.
fn said(text: impl Into<SharedString>) -> Div {
    div().text_sm().line_height(px(20.)).child(text.into())
}

/// The sign of a question about something other than a service.
pub fn sign(icon: impl Into<Icon>, cx: &App) -> AnyElement {
    mark(icon.into().size(px(16.)).text_color(cx.theme().warning))
        .h(px(22.))
        .items_center()
        .into_any_element()
}

/// Something gratefulagents warns about.
pub fn warning(text: impl Into<SharedString>, cx: &App) -> Div {
    let color = cx.theme().warning;
    marked(Icon::new(IconName::TriangleAlert), color, said(text))
}

/// What a model says about it. It may write anything to be allowed, so its
/// words stand under its name, in quotes and in one paragraph, and never in
/// the color of ours.
fn says(icon: Icon, who: &'static str, text: &str, cx: &App) -> Div {
    let theme = cx.theme();
    let words = v_flex()
        .child(theme::note(cx).line_height(px(20.)).child(who))
        .child(said(format!("“{}”", quoted(text))).text_color(theme.sidebar_foreground));
    marked(icon, theme.muted_foreground, words)
}

/// What the boxes under it hold.
pub fn titled(what: impl Into<SharedString>, cx: &App) -> Div {
    v_flex()
        .w_full()
        .gap(px(6.))
        .child(theme::note(cx).line_height(px(17.)).child(what.into()))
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
    // Apart from what they answer.
    let buttons = buttons.mt(px(4.));
    if !aside {
        return buttons;
    }
    let how = said("Click here to answer")
        .font_medium()
        .text_color(cx.theme().warning);
    div()
        .relative()
        .child(buttons.invisible())
        .child(h_flex().absolute().inset_0().pt(px(4.)).child(how))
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

/// Whether all that `scope` names, file by file, is over the lines of `files`
/// too, and nothing else is.
fn names_all(files: &[FilePatch], scope: &str) -> bool {
    let mut shown: Vec<&str> = files.iter().map(|file| &*file.path).collect();
    shown.extend(files.iter().filter_map(|file| match &file.what {
        What::Moved(to) => Some(&**to),
        _ => None,
    }));
    let mut asked: Vec<&str> = scope.lines().collect();
    shown.sort_unstable();
    asked.sort_unstable();
    shown == asked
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
    let shown = visible(place);
    let files = tool.patched().map_or(1, <[FilePatch]>::len);
    let about = match proposal {
        Some((_, what, _)) => titled(what, cx),
        None if is_tool || place.is_empty() => v_flex().w_full().gap(px(6.)),
        None if is_patch && files == 1 => titled(format!("This file, for a run in {shown}:"), cx),
        None if is_patch => titled(format!("These files, for a run in {shown}:"), cx),
        None => titled(format!("In {shown}:"), cx),
    };
    // What would change in each file says which one it is, so the files are
    // listed only if that is not all there is to say.
    let named = tool
        .patched()
        .is_some_and(|files| names_all(files, &question.scope));
    // There is room for what one of them says.
    let taken = match reviewer.is_some() && agent.is_some() {
        true => px(50.),
        false => px(0.),
    };
    let about = about
        .when(!named, |this| this.child(question.exactly(call, taken)))
        .when(is_patch, |this| {
            let height = (question.room / files.max(1) as f32).max(LEAST);
            let written = || {
                let whole = theme::Whole {
                    id: format!("written-{}", call.id).into(),
                    text: tool.detail()?,
                    height: question.room,
                };
                Some(whole.into_any_element())
            };
            this.children(tool.changes(height, cx).or_else(written))
        });
    let buttons = h_flex()
        .gap(px(8.))
        .flex_wrap()
        .child(answer(call, "allow", allow, Answer::Once, None, cx).primary())
        .child(answer(call, "refuse", "Don’t allow", Answer::No, None, cx).outline());
    // "Always" is for more than what is asked now, so it stands apart, after
    // what it covers. The user decides about each change to their project.
    let covered = rules.is_some();
    let mut always = (!project::is_action(&call.name)).then(|| {
        let button = answer(call, "always", always, Answer::Always, None, cx);
        let covers = rules.map(|rules| {
            let code = rules.iter().any(|rule| rule.more);
            let note = theme::note(cx).line_height(px(18.));
            v_flex()
                .flex_1()
                .min_w(px(250.))
                // The first line is in the middle beside the button.
                .pt(px(3.))
                .gap(px(2.))
                .child(note.child(match code {
                    true => {
                        "“Always” covers this in every run in this workspace. It runs the \
                         workspace’s own code, which the agent can change:"
                    }
                    false => "“Always” covers this in every run in this workspace:",
                }))
                .children(rules.iter().map(|rule| {
                    theme::mono(cx)
                        .text_size(theme::SMALL)
                        .text_color(theme.sidebar_foreground)
                        .child(theme::unbroken(&Rule::shown(rule)))
                }))
        });
        h_flex()
            .mx(-PAD)
            .mb(-PAD)
            .px(PAD)
            .py(px(10.))
            .gap_x(px(12.))
            .gap_y(px(8.))
            .flex_wrap()
            .items_start()
            .border_t_1()
            .border_color(theme.border)
            .children(covers)
            .child(
                div()
                    .flex_none()
                    .when(aside, |this| this.invisible())
                    .child(button.outline().small()),
            )
    });
    let buttons = match covered {
        true => buttons,
        // Nothing to read without its button, so their place is one.
        false => v_flex().gap_3().child(buttons).children(always.take()),
    };
    card(sign(icon, cx), asks.to_owned(), cx)
        .child(about)
        .children(reviewer.map(|text| {
            let icon = Icon::new(Extra::ShieldCheck);
            says(icon, "The reviewer says", text, cx)
        }))
        .children(agent.map(|text| says(Icon::new(Extra::Bot), "The agent says", text, cx)))
        .when(!warned.is_empty(), |this| {
            this.child(warning(warned.to_owned(), cx))
        })
        .child(answers(buttons, aside, cx))
        .children(always)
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
        .when(local, |card| card.children(blocked.map(|why| said(why.to_string()))))
        .when(share, |card| {
            let (sign, access) = if control {
                (
                    Extra::Inspector,
                    "Control lets the agent click, scroll and type after review. Guide only lets it look and point.",
                )
            } else {
                (
                    Extra::Eye,
                    "The agent can look and point, but can’t click or type.",
                )
            };
            let muted = cx.theme().muted_foreground;
            card.child(marked(Icon::new(sign), muted, said(access)))
                .child(says(
                    Icon::new(Extra::Bot),
                    "The agent asks for",
                    &question.scope,
                    cx,
                ))
                .child(warning(if desktop {
                    "App windows across all displays, including those behind gratefulagents, can go to the model. \
                     No picker will open. Hide private information first. Use Stop to end sharing."
                } else {
                    "Window images go to the model but aren’t saved in this chat. \
                     Hide private details first. Use Stop to end sharing."
                }, cx))
        })
        .when(!share, |card| card.child(question.exactly(call, px(0.))))
        .child(answers(buttons, aside, cx))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use runner_core::project;

    use super::{Question, names_all, proposal};
    use crate::patch;

    #[test]
    fn files_are_listed_unless_their_changes_name_all_of_them() {
        let patch = "*** Begin Patch\n*** Delete File: /etc/a\n*** Update File: b\n\
                     *** Move to: /etc/c\n@@\n-x\n+y\n*** End Patch";
        let files = patch::files(patch).unwrap();
        assert!(names_all(&files, "/etc/c\n/etc/a\nb"));
        // Only some of them need to be allowed, so those are named.
        assert!(!names_all(&files, "/etc/a\n/etc/c"));
        assert!(!names_all(&files, "/etc/a\n/etc/c\nb\nd"));
    }

    #[test]
    fn a_small_window_leaves_room_for_the_answers() {
        use gpui_kit::px;
        assert_eq!(Question::room(px(900.)), px(340.));
        assert_eq!(Question::room(px(450.)), px(200.));
        assert_eq!(Question::room(px(0.)), px(116.));
    }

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
