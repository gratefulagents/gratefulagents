//! A question about a change to Grateful's setup: our words for what it does,
//! exactly what would be saved, and a hidden field for each value it needs.
//! What is typed there goes to the service with the answer, never to the run.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::connectors::{self, Connector};
use runner_core::event::{Answer, Call};
use runner_core::setup::{CHANGE, Change};
use runner_core::tools::visible;

use crate::plugins::logo_tile;
use crate::transcript::{Answered, Transcript};

/// What the user is told before a message that looks like it holds a key
/// goes to the model.
pub const SECRET_IN_MESSAGE: &str = "This looks like it holds a key or a token. What you send \
    goes to the model and stays in the run's history. To give a server a key, ask the agent to \
    set the server up: it asks you for the key in a hidden field that the agent never sees. To \
    send this anyway, press Enter again.";

/// Whether `text` looks like it holds a key.
pub fn holds_secret(text: &str) -> bool {
    runner_core::setup::looks_secret(text)
}

/// Whether a call of `tool` changes the setup.
pub fn is_change(tool: &str) -> bool {
    tool == CHANGE
}

/// The hidden fields of a question, one for each name it asks for.
pub struct Fields(Vec<(String, Entity<InputState>)>);

impl Fields {
    pub fn new(names: &[String], window: &mut Window, cx: &mut App) -> Self {
        Self(
            names
                .iter()
                .map(|name| {
                    let input = cx.new(|cx| {
                        InputState::new(window, cx)
                            .masked(true)
                            .placeholder(format!("Value of {}", visible(name)))
                    });
                    (name.clone(), input)
                })
                .collect(),
        )
    }

    fn values(&self, cx: &App) -> Vec<(String, String)> {
        self.0
            .iter()
            .map(|(name, input)| (name.clone(), input.read(cx).value().to_string()))
            .collect()
    }
}

/// The service in the directory that `call` would connect, if it would.
fn connects(call: &Call) -> Option<&'static Connector> {
    match serde_json::from_value(call.arguments.clone()) {
        Ok(Change::Connect { name }) => connectors::named(&name),
        _ => None,
    }
}

/// The question, with its answers.
pub fn question(
    call: &Call,
    reason: SharedString,
    scope: SharedString,
    fields: Option<&Fields>,
    cx: &Context<Transcript>,
) -> AnyElement {
    let theme = cx.theme();
    let call_id = &call.id;
    let connector = connects(call);
    let answer = |name: &str, label: &'static str, answer: Answer| {
        let call_id = call_id.to_owned();
        let fields = fields.map(|fields| fields.0.clone());
        Button::new(SharedString::from(format!("{name}-{call_id}")))
            .small()
            .label(label)
            .on_click(cx.listener(move |_, _, _, cx| {
                let values = match (&fields, answer) {
                    (Some(fields), Answer::Once) => Fields(fields.clone()).values(cx),
                    _ => Vec::new(),
                };
                let call_id = call_id.clone();
                cx.emit(Answered {
                    call_id,
                    answer,
                    values,
                });
            }))
    };
    let secrets = fields.map(|fields| {
        v_flex()
            .gap_2()
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Kept on this computer for you alone. The agent never sees these."),
            )
            .children(fields.0.iter().map(|(name, input)| {
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_none()
                            .w(px(180.))
                            .truncate()
                            .font_family(theme.mono_font_family.clone())
                            .text_xs()
                            .child(visible(name)),
                    )
                    .child(div().flex_1().child(Input::new(input).small()))
            }))
    });
    v_flex()
        .w_full()
        .gap_3()
        .px_3()
        .py_3()
        .border_t_1()
        .border_color(theme.border)
        .child(
            h_flex()
                .gap_2()
                .items_start()
                .child(match connector {
                    Some(connector) => logo_tile(connector, cx),
                    None => Icon::new(IconName::Settings)
                        .small()
                        .text_color(theme.warning)
                        .into_any_element(),
                })
                .child(div().flex_1().min_w_0().text_sm().child(reason)),
        )
        .map(|this| match connector {
            // One of ours, so its address says all there is to save.
            Some(connector) => this.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("Address: {}", connector.url)),
            ),
            None => this
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Saved exactly as shown:"),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("scope-{call_id}")))
                        .w_full()
                        .max_h(px(240.))
                        .overflow_y_scroll()
                        .p_2()
                        .rounded(theme.radius)
                        .bg(theme.muted)
                        .font_family(theme.mono_font_family.clone())
                        .text_xs()
                        .child(scope),
                ),
        })
        .children(secrets)
        .child(
            h_flex()
                .gap_2()
                .child(match connector {
                    Some(_) => answer("allow", "Connect", Answer::Once).primary(),
                    None => answer("allow", "Allow", Answer::Once).primary(),
                })
                .child(match connector {
                    Some(_) => answer("refuse", "Not now", Answer::No),
                    None => answer("refuse", "Don’t allow", Answer::No),
                }),
        )
        .into_any_element()
}
