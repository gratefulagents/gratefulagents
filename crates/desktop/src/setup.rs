//! A question about a change to gratefulagents' setup: our words for what it does,
//! exactly what would be saved, and a hidden field for each value it needs.
//! What is typed there goes to the service with the answer, never to the run.

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::connectors::{self, Connector};
use runner_core::event::{Answer, Call};
use runner_core::setup::{CHANGE, Change};
use runner_core::tools::visible;

use crate::plugins::logo_tile;
use crate::question::{self, Question};
use crate::theme;
use crate::transcript::Transcript;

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
#[derive(Clone)]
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

    pub fn values(&self, cx: &App) -> Vec<(String, String)> {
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

/// The question, with its answers, or without if it is `aside`.
pub fn question(
    call: &Call,
    question: &Question,
    aside: bool,
    cx: &Context<Transcript>,
) -> AnyElement {
    let connector = connects(call);
    let fields = question.fields.as_ref();
    // What is asked, and then what that means.
    let reason = &*question.reason;
    let (asks, means) = match reason.split_once("? ") {
        Some((asks, means)) => (format!("{asks}?"), means.to_owned()),
        None => (reason.to_owned(), String::new()),
    };
    let sign = match connector {
        Some(connector) => logo_tile(connector, cx),
        None => question::sign(IconName::Settings, cx),
    };
    let secrets = fields.map(|fields| {
        v_flex()
            .w_full()
            .gap_2()
            .children(fields.0.iter().map(|(name, input)| {
                v_flex()
                    .w_full()
                    .gap_1()
                    .child(theme::mono(cx).child(visible(name)))
                    .child(Input::new(input))
            }))
            .child(theme::notice(
                Icon::new(Extra::Lock),
                cx.theme().muted_foreground,
                "Kept on this computer for you alone. The agent never sees these.",
                cx,
            ))
    });
    let answer = |name, label, with| question::answer(call, name, label, with, fields, cx);
    let (yes, no) = match connector {
        Some(_) => ("Connect", "Not now"),
        None => ("Allow", "Don’t allow"),
    };
    question::card(sign, asks, cx)
        .when(!means.is_empty(), |this| {
            this.child(div().text_sm().child(means))
        })
        .map(|this| match connector {
            // One of ours, so its address says all there is to save.
            Some(connector) => {
                this.child(theme::note(cx).child(format!("Address: {}", connector.url)))
            }
            None => this
                .child(theme::note(cx).child("Saved exactly as shown:"))
                .child(question::exactly(call, question.scope.clone())),
        })
        .children(secrets)
        .child(question::answers(
            h_flex()
                .gap_2()
                .child(answer("allow", yes, Answer::Once).primary())
                .child(answer("refuse", no, Answer::No).outline()),
            aside,
            cx,
        ))
        .into_any_element()
}
