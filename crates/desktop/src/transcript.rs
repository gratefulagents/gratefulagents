//! One run's conversation.

use std::collections::HashSet;

use gpui_kit::component::bubble::{Bubble, BubbleContent, BubbleVariant};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::message::{Message, MessageAlignment, MessageContent};
use gpui_kit::component::message_scroller::{MessageScroller, MessageScrollerState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::text::{TextView, TextViewState};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::event::{Answer, Answerer, Call, Event, Live, Outcome, ToolStatus};
use runner_core::mcp::Status;
use service::Update;

use crate::runs::{RunId, Runs};

use crate::setup::{self, Fields};

pub struct Transcript {
    pub run: RunId,
    runs: Runs,
    /// The number of the last event shown.
    after: i64,
    rows: Vec<Row>,
    /// Whether the last row is a reply still being written.
    live: bool,
    waiting: Vec<SharedString>,
    open: HashSet<String>,
    scroller: Entity<MessageScrollerState>,
    _updates: Task<()>,
}

enum Row {
    User(SharedString),
    Reply(Entity<TextViewState>),
    Tool(Tool),
    /// The model condensed what came before.
    Compacted,
    /// How a turn ended, when it was not simply done.
    Ended(Outcome),
}

struct Tool {
    call: Call,
    question: Option<Box<Question>>,
    /// Who allowed it or not, and why.
    answer: Option<(Answerer, Answer, Option<SharedString>)>,
    result: Option<(ToolStatus, SharedString)>,
}

/// What the user has to allow before a call runs.
struct Question {
    scope: SharedString,
    reason: SharedString,
    /// Values to type in with the answer, and their fields once shown.
    secrets: Vec<String>,
    fields: Option<Fields>,
}

/// The user answered a question about a call.
pub struct Answered {
    pub call_id: String,
    pub answer: Answer,
    /// What they typed into the question's hidden fields.
    pub values: Vec<(String, String)>,
}

impl EventEmitter<Answered> for Transcript {}

impl Transcript {
    pub fn new(runs: &Runs, run: RunId, cx: &mut Context<Self>) -> Self {
        let mut updates = runs.watch_run(&run);
        let task = cx.spawn(async move |this, cx| {
            while let Some(update) = updates.recv().await {
                if this.update(cx, |this, cx| this.update(update, cx)).is_err() {
                    return;
                }
            }
        });
        Self {
            run,
            runs: runs.clone(),
            after: 0,
            rows: Vec::new(),
            live: false,
            waiting: Vec::new(),
            open: HashSet::new(),
            scroller: cx.new(|cx| MessageScrollerState::new(0, cx)),
            _updates: task,
        }
    }

    fn update(&mut self, update: Update, cx: &mut Context<Self>) {
        match update {
            Update::Waiting(texts) => {
                self.waiting = texts.into_iter().map(Into::into).collect();
            }
            Update::Live(Live::Text(text)) => match self.rows.last() {
                Some(Row::Reply(reply)) if self.live => {
                    reply.update(cx, |reply, cx| reply.push_str(&text, cx));
                    self.resized(self.rows.len() - 1, cx);
                }
                _ => {
                    self.push_reply(&text, cx);
                    self.live = true;
                }
            },
            Update::Live(Live::Restart) => self.drop_live(cx),
            Update::Saved { seq, event } => {
                self.after = seq;
                self.saved(event, cx);
            }
        }
        cx.notify();
    }

    fn saved(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::User { text } => {
                self.drop_live(cx);
                self.push(Row::User(text.into()), cx);
            }
            Event::Assistant {
                text,
                calls,
                compacted,
                ..
            } => {
                // Keep the row the user is reading, now with its final text.
                match self.rows.last() {
                    Some(Row::Reply(reply)) if self.live && !text.is_empty() => {
                        reply.update(cx, |reply, cx| reply.set_text(&text, cx));
                        self.live = false;
                        self.resized(self.rows.len() - 1, cx);
                    }
                    _ => {
                        self.drop_live(cx);
                        if !text.is_empty() {
                            self.push_reply(&text, cx);
                        }
                    }
                }
                if compacted {
                    self.push(Row::Compacted, cx);
                }
                for call in calls {
                    let row = Row::Tool(Tool {
                        call,
                        question: None,
                        answer: None,
                        result: None,
                    });
                    self.push(row, cx);
                }
            }
            Event::ToolResult {
                call_id,
                status,
                output,
            } => {
                self.change_tool(&call_id, cx, |tool| {
                    tool.question = None;
                    tool.result = Some((status, output.trim().to_owned().into()));
                });
            }
            Event::Asked {
                call_id,
                tool,
                scope,
                reason,
                secrets,
            } => {
                // The question names the files; show what would change in them.
                if tool == "apply_patch" {
                    self.open.insert(call_id.clone());
                }
                self.change_tool(&call_id, cx, |tool| {
                    tool.question = Some(Box::new(Question {
                        scope: scope.into(),
                        reason: reason.into(),
                        secrets,
                        fields: None,
                    }));
                });
            }
            Event::Answered {
                call_id,
                answer,
                by,
                reason,
            } => {
                self.open.remove(&call_id);
                self.change_tool(&call_id, cx, |tool| {
                    tool.question = None;
                    tool.answer = Some((by, answer, reason.map(Into::into)));
                });
            }
            Event::Finished { outcome } => {
                self.drop_live(cx);
                if outcome != Outcome::Done {
                    self.push(Row::Ended(outcome), cx);
                }
            }
        }
    }

    fn change_tool(&mut self, id: &str, cx: &mut Context<Self>, change: impl FnOnce(&mut Tool)) {
        for (at, row) in self.rows.iter_mut().enumerate().rev() {
            if let Row::Tool(tool) = row
                && tool.call.id == id
            {
                change(tool);
                self.resized(at, cx);
                return;
            }
        }
    }

    fn push(&mut self, row: Row, cx: &mut Context<Self>) {
        self.rows.push(row);
        self.scroller.update(cx, |scroller, cx| {
            scroller.append(1, cx);
        });
    }

    fn push_reply(&mut self, text: &str, cx: &mut Context<Self>) {
        let reply = cx.new(|cx| TextViewState::markdown(text, cx));
        self.push(Row::Reply(reply), cx);
    }

    fn drop_live(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.live) {
            self.rows.pop();
            let end = self.rows.len();
            self.scroller.update(cx, |scroller, cx| {
                scroller.splice(end..end + 1, 0, cx);
            });
        }
    }

    fn resized(&self, at: usize, cx: &mut Context<Self>) {
        self.scroller.update(cx, |scroller, cx| {
            scroller.remeasure_items(at..at + 1, cx);
        });
    }

    /// The last event shown, and how many of the messages waiting are `text`.
    pub fn seen(&self, text: &str) -> (i64, usize) {
        let waiting = self
            .waiting
            .iter()
            .filter(|said| said.trim() == text.trim());
        (self.after, waiting.count())
    }

    pub fn scroll_to_end(&self, cx: &mut Context<Self>) {
        self.scroller
            .update(cx, |scroller, cx| scroller.scroll_to_end(cx));
    }

    fn render_row(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if let Row::Tool(Tool {
            question: Some(question),
            ..
        }) = &mut self.rows[at]
            && question.fields.is_none()
            && !question.secrets.is_empty()
        {
            question.fields = Some(Fields::new(&question.secrets, window, cx));
        }
        let row = match &self.rows[at] {
            Row::User(text) => Message::new()
                .alignment(MessageAlignment::End)
                .content(
                    MessageContent::new().bubble(
                        Bubble::new()
                            .with_variant(BubbleVariant::Muted)
                            .content(BubbleContent::new().child(text.clone())),
                    ),
                )
                .into_any_element(),
            Row::Reply(reply) => TextView::new(reply)
                .selectable(true)
                .stream_fade(self.live && at + 1 == self.rows.len())
                .into_any_element(),
            Row::Tool(tool) => self.render_tool(tool, cx),
            Row::Compacted => div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child("Condensed the earlier steps to make room")
                .into_any_element(),
            Row::Ended(outcome) => {
                let (color, text) = match outcome {
                    Outcome::Failed { error } => (cx.theme().danger, error.clone()),
                    Outcome::Limit => (
                        cx.theme().muted_foreground,
                        "Stopped after too many steps. Send a message to continue.".to_owned(),
                    ),
                    Outcome::Stopped | Outcome::Done => {
                        (cx.theme().muted_foreground, "Stopped".to_owned())
                    }
                };
                div()
                    .text_sm()
                    .text_color(color)
                    .child(text)
                    .into_any_element()
            }
        };
        div()
            .w_full()
            .max_w(px(780.))
            .mx_auto()
            .px_6()
            .py_2()
            .child(row)
            .into_any_element()
    }

    fn render_tool(&self, tool: &Tool, cx: &mut Context<Self>) -> AnyElement {
        let Tool {
            call,
            question,
            answer,
            result,
        } = tool;
        let (question, result) = (question.as_deref(), result.as_ref());
        let theme = cx.theme();
        let open = self.open.contains(&call.id);
        let (verb, subject, detail) = describe(call);
        let state = match result {
            None if question.is_some() => Icon::new(IconName::Bell)
                .xsmall()
                .text_color(theme.warning)
                .into_any_element(),
            None => Spinner::new().xsmall().into_any_element(),
            Some((status, _)) => {
                let (icon, color) = match status {
                    ToolStatus::Ok => (IconName::Check, theme.muted_foreground),
                    ToolStatus::Error => (IconName::CircleX, theme.danger),
                    ToolStatus::Interrupted => (IconName::CircleAlert, theme.warning),
                };
                Icon::new(icon)
                    .xsmall()
                    .text_color(color)
                    .into_any_element()
            }
        };
        let block = |text: SharedString| {
            div()
                .font_family(theme.mono_font_family.clone())
                .text_xs()
                .child(text)
        };
        let id = call.id.clone();
        let at_id = SharedString::from(format!("tool-{}", call.id));
        v_flex()
            .w_full()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .id(at_id)
                    .role(Role::Button)
                    .aria_label(format!("{verb} {subject}"))
                    .aria_expanded(open)
                    .tab_index(0)
                    .w_full()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .text_sm()
                    .hover(|row| row.bg(cx.theme().list_hover))
                    .focus_visible(|row| row.bg(cx.theme().list_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.open.remove(&id) {
                            this.open.insert(id.clone());
                        }
                        let at = this
                            .rows
                            .iter()
                            .position(|row| matches!(row, Row::Tool(tool) if tool.call.id == id));
                        if let Some(at) = at {
                            this.resized(at, cx);
                        }
                        cx.notify();
                    }))
                    .child(state)
                    .child(div().flex_none().font_medium().child(verb))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(theme.mono_font_family.clone())
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(subject),
                    )
                    .child(
                        Icon::new(if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .xsmall()
                        .text_color(theme.muted_foreground),
                    ),
            )
            .children(answer.as_ref().map(|(by, answer, reason)| {
                let said = match (by, answer) {
                    (Answerer::User, Answer::Once) => "You allowed this",
                    (Answerer::User, Answer::Always) => "You allowed this for the rest of the run",
                    (Answerer::User, Answer::No) => "You did not allow this",
                    (Answerer::Reviewer, Answer::No) => "Auto-review refused this",
                    (Answerer::Reviewer, _) => "Auto-review allowed this",
                };
                let said = match reason {
                    Some(reason) => format!("{said}: {reason}"),
                    None => said.to_owned(),
                };
                let refused = (*by, *answer) == (Answerer::Reviewer, Answer::No);
                let icon = match by {
                    Answerer::User => IconName::User,
                    Answerer::Reviewer => IconName::Bot,
                };
                h_flex()
                    .w_full()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(
                        Icon::new(icon)
                            .xsmall()
                            .when(refused, |icon| icon.text_color(theme.warning)),
                    )
                    .child(div().flex_1().min_w_0().child(said))
            }))
            .children(
                question
                    .filter(|_| setup::is_change(&call.name))
                    .map(|question| {
                        let (reason, scope) = (question.reason.clone(), question.scope.clone());
                        setup::question(&call.id, reason, scope, question.fields.as_ref(), cx)
                    }),
            )
            .children(
                question
                    .filter(|_| !setup::is_change(&call.name))
                    .map(|question| {
                        let always = match runner_core::mcp::is_tool(&call.name) {
                            true => "Always allow this tool in this run",
                            false => "Always allow in this run",
                        };
                        let answer = |name: &str, label: &'static str, answer: Answer| {
                            let call_id = call.id.clone();
                            Button::new(SharedString::from(format!("{name}-{call_id}")))
                                .small()
                                .label(label)
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    let call_id = call_id.clone();
                                    let values = Vec::new();
                                    cx.emit(Answered {
                                        call_id,
                                        answer,
                                        values,
                                    });
                                }))
                        };
                        v_flex()
                            .w_full()
                            .gap_3()
                            .px_3()
                            .py_3()
                            .border_t_1()
                            .border_color(theme.border)
                            .child(div().text_sm().child(question.reason.clone()))
                            .child(
                                div()
                                    .id(SharedString::from(format!("scope-{}", call.id)))
                                    .w_full()
                                    .max_h(px(240.))
                                    .overflow_y_scroll()
                                    .p_2()
                                    .rounded(theme.radius)
                                    .bg(theme.muted)
                                    .child(block(question.scope.clone())),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(answer("allow", "Allow", Answer::Once).primary())
                                    .child(answer("always", always, Answer::Always))
                                    .child(answer("refuse", "Don’t allow", Answer::No)),
                            )
                    }),
            )
            .when(open, |this| {
                this.child(
                    v_flex()
                        .id(SharedString::from(format!("output-{}", call.id)))
                        .w_full()
                        .max_h(px(360.))
                        .overflow_y_scroll()
                        .gap_3()
                        .px_3()
                        .py_2()
                        .border_t_1()
                        .border_color(theme.border)
                        .children(detail.map(block))
                        .children(result.map(|(_, output)| {
                            block(output.clone()).text_color(theme.muted_foreground)
                        })),
                )
            })
            .into_any_element()
    }
}

/// A call as one line, with more to show when it is opened.
fn describe(call: &Call) -> (SharedString, SharedString, Option<SharedString>) {
    let argument = |name: &str| call.arguments[name].as_str().unwrap_or_default();
    match call.name.as_str() {
        "shell" => {
            let command = argument("command");
            let first = command.lines().next().unwrap_or_default().to_owned();
            let more = command.contains('\n').then(|| command.to_owned().into());
            ("Run".into(), first.into(), more)
        }
        "read_file" => ("Read".into(), argument("path").to_owned().into(), None),
        "apply_patch" => {
            let patch = argument("patch");
            let files: Vec<&str> = patch
                .lines()
                .filter_map(|line| {
                    ["*** Add File: ", "*** Update File: ", "*** Delete File: "]
                        .iter()
                        .find_map(|heading| line.strip_prefix(heading))
                })
                .collect();
            (
                "Edit".into(),
                files.join(", ").into(),
                Some(patch.to_owned().into()),
            )
        }
        "find_tools" => (
            "Find tools".into(),
            argument("query").to_owned().into(),
            None,
        ),
        "setup" => ("Look at setup".into(), "".into(), None),
        "change_setup" => {
            let what = match argument("name") {
                "" => argument("text").lines().next().unwrap_or_default(),
                name => name,
            };
            // The model wrote all of it, so nothing in it may hide or reorder.
            let visible = runner_core::tools::visible;
            let change = argument("change").replace('_', " ");
            (
                "Change setup".into(),
                visible(&format!("{change} {what}")).into(),
                Some(visible(&format!("{:#}", call.arguments)).into()),
            )
        }
        // A server's tool: mcp__<server>__<tool>.
        other if let Some((server, tool)) = runner_core::mcp::parts(other) => (
            "Use".into(),
            format!("{server} · {tool}").into(),
            Some(format!("{:#}", call.arguments).into()),
        ),
        other => (
            other.to_owned().into(),
            "".into(),
            Some(call.arguments.to_string().into()),
        ),
    }
}

impl Render for Transcript {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity().downgrade();
        // MCP servers that are not there while the run works or asks.
        let missing: Vec<String> = self
            .runs
            .mcp_status(&self.run)
            .into_iter()
            .filter_map(|(name, status)| {
                let name = runner_core::tools::visible(&name);
                match status {
                    Status::Ready(_) | Status::Starting => None,
                    Status::SignIn => Some(format!(
                        "To use the MCP server {name}, sign in to it under MCP servers."
                    )),
                    Status::Failed(why) => {
                        Some(format!("The MCP server {name} is not available: {why}"))
                    }
                }
            })
            .collect();
        v_flex()
            .size_full()
            .child(
                div().flex_1().min_h_0().child(
                    MessageScroller::new(
                        "transcript",
                        self.scroller.clone(),
                        move |at, window, cx| {
                            this.update(cx, |this, cx| this.render_row(at, window, cx))
                                .unwrap_or_else(|_| div().into_any_element())
                        },
                    )
                    .with_row_style(StyleRefinement::default().pb_0())
                    .with_list_style(StyleRefinement::default().py_4())
                    .with_bottom_fade(cx.theme().background),
                ),
            )
            .when(!missing.is_empty(), |this| {
                this.child(
                    v_flex()
                        .w_full()
                        .max_w(px(780.))
                        .mx_auto()
                        .px_6()
                        .pt_2()
                        .gap_1()
                        .text_xs()
                        .text_color(cx.theme().warning)
                        .children(missing.into_iter().map(|text| div().child(text))),
                )
            })
            .when(!self.waiting.is_empty(), |this| {
                this.child(
                    v_flex()
                        .w_full()
                        .max_w(px(780.))
                        .mx_auto()
                        .px_6()
                        .pt_2()
                        .gap_1()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .children(
                            self.waiting
                                .iter()
                                .map(|text| div().truncate().child(format!("Up next: {text}"))),
                        ),
                )
            })
    }
}
