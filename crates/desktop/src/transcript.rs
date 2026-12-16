//! One run's conversation.

use std::collections::HashSet;

use gpui_kit::component::bubble::{Bubble, BubbleContent, BubbleVariant};
use gpui_kit::component::message::{Message, MessageAlignment, MessageContent};
use gpui_kit::component::message_scroller::{MessageScroller, MessageScrollerState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::text::{TextView, TextViewState};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::event::{Call, Event, Live, Outcome, ToolStatus};
use service::{Service, Update};

pub struct Transcript {
    pub run: String,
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
    Tool {
        call: Call,
        result: Option<(ToolStatus, SharedString)>,
    },
    /// The model condensed what came before.
    Compacted,
    /// How a turn ended, when it was not simply done.
    Ended(Outcome),
}

impl Transcript {
    pub fn new(service: &Service, run: String, cx: &mut Context<Self>) -> Self {
        let mut updates = service.watch_run(&run, 0);
        let task = cx.spawn(async move |this, cx| {
            while let Some(update) = updates.recv().await {
                if this.update(cx, |this, cx| this.update(update, cx)).is_err() {
                    return;
                }
            }
        });
        Self {
            run,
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
            Update::Saved { event, .. } => self.saved(event, cx),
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
                    self.push(Row::Tool { call, result: None }, cx);
                }
            }
            Event::ToolResult {
                call_id,
                status,
                output,
            } => {
                let found =
                    self.rows
                        .iter_mut()
                        .enumerate()
                        .rev()
                        .find_map(|(at, row)| match row {
                            Row::Tool { call, result } if call.id == call_id => Some((at, result)),
                            _ => None,
                        });
                if let Some((at, result)) = found {
                    *result = Some((status, output.trim().to_owned().into()));
                    self.resized(at, cx);
                }
            }
            Event::Finished { outcome } => {
                self.drop_live(cx);
                if outcome != Outcome::Done {
                    self.push(Row::Ended(outcome), cx);
                }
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

    pub fn scroll_to_end(&self, cx: &mut Context<Self>) {
        self.scroller
            .update(cx, |scroller, cx| scroller.scroll_to_end(cx));
    }

    fn render_row(&mut self, at: usize, cx: &mut Context<Self>) -> AnyElement {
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
            Row::Tool { call, result } => self.render_tool(call, result.as_ref(), cx),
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

    fn render_tool(
        &self,
        call: &Call,
        result: Option<&(ToolStatus, SharedString)>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let open = self.open.contains(&call.id);
        let (verb, subject, detail) = describe(call);
        let state = match result {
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
                            .position(|row| matches!(row, Row::Tool { call, .. } if call.id == id));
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
        v_flex()
            .size_full()
            .child(
                div().flex_1().min_h_0().child(
                    MessageScroller::new("transcript", self.scroller.clone(), move |at, _, cx| {
                        this.update(cx, |this, cx| this.render_row(at, cx))
                            .unwrap_or_else(|_| div().into_any_element())
                    })
                    .with_row_style(StyleRefinement::default().pb_0())
                    .with_list_style(StyleRefinement::default().py_4())
                    .with_bottom_fade(cx.theme().background),
                ),
            )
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
