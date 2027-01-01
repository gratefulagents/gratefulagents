//! A question about a change to gratefulagents' setup: our words for what it does,
//! what matters most of it, exactly what would be saved, and a hidden field for
//! each value it needs. What is typed there goes to the service with the answer,
//! never to the run.

use std::collections::BTreeMap;

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, h_flex, v_flex};
use gpui_kit::*;
use runner_core::connectors;
use runner_core::event::{Answer, Call};
use runner_core::mcp::Server;
use runner_core::setup::{CHANGE, Change};
use runner_core::tools::visible;

use crate::plugins::logo_tile;
use crate::question::{self, Question, titled};
use crate::theme;
use crate::tool::marked;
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

/// How the server in `scope` is reached: that is in several lines of it.
fn server(scope: &str) -> Option<(&'static str, String)> {
    let servers: BTreeMap<String, Server> = serde_json::from_str(scope).ok()?;
    let server = servers.into_values().next()?;
    let what = match server.command {
        Some(_) => "Its command:",
        None => "Its address:",
    };
    Some((what, server.describe()))
}

/// The settings of the automation in `scope`, each with what it is called,
/// and what it asks of the agent.
fn automation(scope: &str) -> Option<(Vec<(&str, &str)>, &str)> {
    let (settings, prompt) = scope.split_once("\n\nPrompt:\n")?;
    let settings = settings.lines().map(|line| line.split_once(": "));
    Some((settings.collect::<Option<_>>()?, prompt))
}

/// Settings under each other, with what they are called in a column of its
/// own.
fn listed(settings: Vec<(&str, &str)>, cx: &App) -> Div {
    let rows = settings.into_iter().map(|(name, value)| {
        h_flex()
            .items_start()
            .gap(px(12.))
            .child(
                theme::note(cx)
                    .flex_none()
                    .w(px(60.))
                    .line_height(px(18.))
                    .child(name.to_owned()),
            )
            .child(
                theme::mono(cx)
                    .flex_1()
                    .min_w_0()
                    .child(theme::unbroken(value)),
            )
    });
    let rows = v_flex().px(px(12.)).py(px(8.)).gap(px(2.)).children(rows);
    theme::framed(cx).child(rows)
}

/// The question, with its answers, or without if it is `aside`.
pub fn question(
    call: &Call,
    question: &Question,
    aside: bool,
    cx: &Context<Transcript>,
) -> AnyElement {
    let change = serde_json::from_value(call.arguments.clone()).ok();
    let connector = match &change {
        Some(Change::Connect { name }) => connectors::named(name),
        _ => None,
    };
    let automation = match &change {
        Some(Change::CreateAutomation(_)) => automation(&question.scope),
        _ => None,
    };
    let fields = question.fields.as_ref();
    let sign = match connector {
        Some(connector) => logo_tile(connector, cx),
        None => question::sign(IconName::Settings, cx),
    };
    let server = server(&question.scope);
    // What else the card says leaves less room for it.
    let taken = match (&server, &automation) {
        (None, None) => 0.,
        _ => 120.,
    };
    let typed = question.secrets.len() as f32 * 60.;
    let exactly = question.exactly(call, px(taken + typed));
    let about = match (connector, automation) {
        // One of ours, so its address says all there is to save.
        (Some(connector), _) => listed(vec![("Address", connector.url)], cx).into_any_element(),
        (_, Some((settings, prompt))) => {
            let prompt = theme::Whole {
                text: prompt.to_owned().into(),
                ..exactly
            };
            v_flex()
                .w_full()
                .gap(px(12.))
                .child(titled("Saved exactly as shown:", cx).child(listed(settings, cx)))
                .child(titled("Prompt:", cx).child(prompt))
                .into_any_element()
        }
        _ => {
            let what = match change {
                Some(
                    Change::RemoveServer { .. }
                    | Change::RemoveSkill { .. }
                    | Change::Forget { .. }
                    | Change::ForgetCommand { .. },
                ) => "Removed exactly as shown:",
                _ => "Saved exactly as shown:",
            };
            let quiet = server.is_some();
            let first = server.map(|(what, text)| {
                titled(what, cx).child(theme::Whole {
                    id: format!("server-{}", call.id).into(),
                    text: text.into(),
                    height: px(116.),
                })
            });
            let color = match quiet {
                true => cx.theme().sidebar_foreground,
                false => cx.theme().foreground,
            };
            v_flex()
                .w_full()
                .gap(px(12.))
                .children(first)
                .child(titled(what, cx).child(div().text_color(color).child(exactly)))
                .into_any_element()
        }
    };
    let secrets = fields.map(|fields| {
        v_flex()
            .w_full()
            .gap(px(8.))
            .children(fields.0.iter().map(|(name, input)| {
                v_flex()
                    .w_full()
                    .gap(px(4.))
                    .child(theme::mono(cx).child(visible(name)))
                    .child(Input::new(input))
            }))
            .child({
                let kept = "Kept on this computer for you alone. The agent never sees these.";
                let words = theme::note(cx).line_height(px(20.)).child(kept);
                marked(Icon::new(Extra::Lock), cx.theme().muted_foreground, words)
            })
    });
    let answer = |name, label, with| question::answer(call, name, label, with, fields, cx);
    let (yes, no) = match connector {
        Some(_) => ("Connect", "Not now"),
        None => ("Allow", "Don’t allow"),
    };
    question::card(sign, question.reason.clone(), cx)
        .child(about)
        .children(secrets)
        .child(question::answers(
            h_flex()
                .gap(px(8.))
                .flex_wrap()
                .child(answer("allow", yes, Answer::Once).primary())
                .child(answer("refuse", no, Answer::No).outline()),
            aside,
            cx,
        ))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{automation, server};

    #[test]
    fn a_server_is_told_by_its_command_or_address() {
        let command = r#"{"metrics": {"command": "npx", "args": ["-y", "a b"]}}"#;
        assert_eq!(
            server(command),
            Some(("Its command:", "npx -y \"a b\"".into()))
        );
        let address = r#"{"docs": {"url": "https://docs.example/mcp"}}"#;
        assert_eq!(
            server(address),
            Some(("Its address:", "https://docs.example/mcp".into()))
        );
        assert_eq!(server("Indent with tabs."), None);
    }

    #[test]
    fn an_automation_keeps_every_word_of_what_is_saved() {
        let scope = "Name: New issues\nSchedule: 0 8 * * 1-5 (UTC)\n\nPrompt:\nLook: now.\n\nDo.";
        let settings = vec![("Name", "New issues"), ("Schedule", "0 8 * * 1-5 (UTC)")];
        assert_eq!(automation(scope), Some((settings, "Look: now.\n\nDo.")));
        // A line that is no setting is shown as it is, with all the others.
        assert_eq!(automation("Name: a\nb\n\nPrompt:\nc"), None);
    }
}
