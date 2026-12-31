//! Where Slack works, how that is going, and what it does there.

use api::slack::{Channel, Config, Status};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::radio::Radio;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _, h_flex,
    v_flex,
};
use gpui_kit::*;

use super::{Integrations, OpenCloud, Reply, Snapshot, Target};
use crate::cloud::Reach;
use crate::runs::Place;
use crate::{settings, theme};

type Cx<'a> = Context<'a, Integrations>;

impl Integrations {
    fn choose(&mut self, place: Place, window: &mut Window, cx: &mut Cx) {
        if !self.busy && self.selected != Some(place) {
            self.reset();
            self.selected = Some(place);
            self.load(window, cx);
            cx.notify();
        }
    }

    fn state(&self, place: Place, snapshot: &Snapshot, cx: &App) -> (Hsla, &'static str) {
        let quiet = cx.theme().muted_foreground;
        if place == Place::Cloud {
            match (&self.state.server, &self.state.reach) {
                (None, _) => return (quiet, "Needs a server"),
                (_, Reach::Refused(_)) => return (quiet, "Server refused this Mac"),
                (_, Reach::Away(_)) => return (quiet, "Server not answering"),
                _ => {}
            }
        }
        match &snapshot.status {
            _ if snapshot.error.is_some() => (quiet, "Status unavailable"),
            None => (quiet, "Checking…"),
            Some(status) if status.config.is_none() => (quiet, "Not connected"),
            Some(status) if status.needs_tokens => (cx.theme().warning, "Needs tokens"),
            Some(status) if status.connected => (cx.theme().success, "Connected"),
            Some(_) => (cx.theme().warning, "Waiting for Slack…"),
        }
    }

    fn places(&self, cx: &Cx) -> Div {
        let row = |place, id: &'static str, name: &'static str, about: &'static str| {
            let snapshot = match place {
                Place::Here => &self.mac,
                Place::Cloud => &self.cloud,
            };
            let (color, state) = self.state(place, snapshot, cx);
            // Long text does not shrink inside the radio itself.
            h_flex()
                .id(name)
                .items_start()
                .gap(px(10.))
                .px(px(14.))
                .py(px(11.))
                .on_click(cx.listener(move |this, _, window, cx| this.choose(place, window, cx)))
                .child(
                    Radio::new(id)
                        .mt(px(3.))
                        .accessibility_label(format!("{name}, {state}"))
                        .checked(self.selected == Some(place))
                        .disabled(self.busy)
                        .on_change(
                            cx.listener(move |this, _, window, cx| this.choose(place, window, cx)),
                        ),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(px(3.))
                        .child(
                            h_flex()
                                .gap(px(7.))
                                .child(div().flex_1().text_sm().font_medium().child(name))
                                .child(theme::dot(color))
                                .child(theme::note(cx).child(state)),
                        )
                        .child(theme::note(cx).line_height(px(17.)).child(about)),
                )
        };
        v_flex()
            .w_full()
            .rounded(px(10.))
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().sidebar)
            .child(row(
                Place::Here,
                "slack-mac",
                "This Mac",
                "Works while this Mac is awake. Only you can use it.",
            ))
            .child(div().h_px().bg(cx.theme().border))
            .child(row(
                Place::Cloud,
                "slack-cloud",
                "Cloud",
                "Works even while this Mac sleeps. Teammates can ask, and you approve.",
            ))
    }

    /// What stands between the user and a cloud connection.
    fn no_cloud(&self, cx: &Cx) -> Div {
        let (why, button) = match (&self.state.server, &self.state.reach) {
            (None, _) => (
                "Slack needs a gratefulagents server for this. It keeps working while this Mac sleeps.",
                Some("Connect a server"),
            ),
            (_, Reach::Refused(_)) => (
                "Your server refused this Mac. Check the install token in the Cloud settings.",
                Some("Open Cloud settings"),
            ),
            _ => (
                "Waiting for your server to answer. Your Slack settings there are unchanged.",
                None,
            ),
        };
        v_flex()
            .gap_3()
            .child(words(why))
            .children(button.map(|label| {
                h_flex().child(
                    Button::new("open-cloud")
                        .small()
                        .primary()
                        .label(label)
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(OpenCloud))),
                )
            }))
    }

    fn unconnected(&self, cx: &Cx) -> Div {
        v_flex()
            .gap(px(22.))
            .child(
                v_flex()
                    .gap_3()
                    .child(words(
                        "Create a Slack app from a link and paste its two tokens here. You don’t need a public address or a repository."
                    ))
                    .child(
                        h_flex().child(
                            Button::new("setup-slack")
                                .small()
                                .primary()
                                .label("Connect Slack")
                                .disabled(self.busy)
                                .on_click(cx.listener(|this, _, window, cx| this.edit(window, cx))),
                        ),
                    ),
            )
            .child(example(cx))
    }

    fn connected(&self, status: &Status, config: &Config, cx: &Cx) -> Div {
        if let Some(form) = &self.personal {
            return form.render(status, self.place(), cx);
        }
        let mut parts = v_flex().gap_4();
        if status.needs_tokens {
            parts = parts.child(words(
                "This Mac can’t read the saved Slack tokens. Disconnect Slack, then connect it again. Disconnecting drops waiting requests but keeps your runs.",
            ));
        } else if !status.connected {
            parts = parts.child(words(
                "This takes a few seconds. If it goes on, check the connection to see why.",
            ));
        }
        if status.managed {
            parts = parts.child(words(
                "Your server’s deployment manages this connection. Change it there.",
            ));
        }
        let actions = if self.confirming && !status.managed {
            self.disconnecting(status.version, cx)
        } else {
            self.actions(status, config, cx)
        };
        parts
            .child(facts(self.place(), status, config, cx))
            .child(actions)
            .children(
                (!status.managed && !status.needs_tokens && !self.confirming)
                    .then(|| self.personal_access(status, cx)),
            )
    }

    fn actions(&self, status: &Status, config: &Config, cx: &Cx) -> Div {
        let slack = (!status.app_id.is_empty()).then(|| {
            let url = format!(
                "https://slack.com/app_redirect?app={}&team={}",
                status.app_id, config.team
            );
            Button::new("open-slack")
                .small()
                .primary()
                .label("Open in Slack")
                .on_click(move |_, _, cx| cx.open_url(&url))
        });
        let edit = (!status.managed && !status.needs_tokens).then(|| {
            Button::new("setup-slack")
                .small()
                .outline()
                .label("Edit settings")
                .disabled(self.busy)
                .on_click(cx.listener(|this, _, window, cx| this.edit(window, cx)))
        });
        let test = Button::new("test-slack")
            .small()
            .outline()
            .label(if self.busy {
                "Checking…"
            } else {
                "Check connection"
            })
            .disabled(self.busy || status.needs_tokens)
            .on_click(cx.listener(|this, _, window, cx| this.test(window, cx)));
        let disconnect = (!status.managed).then(|| {
            Button::new("ask-disconnect-slack")
                .small()
                .ghost()
                .label("Disconnect…")
                .disabled(self.busy)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.confirming = true;
                    this.note = None;
                    cx.notify();
                }))
        });
        h_flex()
            .gap_2()
            .flex_wrap()
            .children(slack)
            .children(edit)
            .child(test)
            .children(disconnect)
    }

    fn disconnecting(&self, version: i64, cx: &Cx) -> Div {
        v_flex()
            .gap_3()
            .child(words(
                "Disconnect Slack and forget its tokens and waiting requests? Runs go on, and the app stays in your workspace until you remove it there.",
            ))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("disconnect-slack")
                            .small()
                            .danger()
                            .label("Disconnect Slack")
                            .disabled(self.busy)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.work(window, cx, move |target| async move {
                                    match target {
                                        Target::Mac(service) => service.delete_slack(version).await,
                                        Target::Cloud(client) => client.delete_slack(version).await,
                                    }
                                    .map(Reply::Changed)
                                });
                            })),
                    )
                    .child(
                        Button::new("keep-slack")
                            .small()
                            .ghost()
                            .label("Cancel")
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirming = false;
                                cx.notify();
                            })),
                    ),
            )
    }
}

/// A thread as it looks in Slack, with the labels the app uses there.
fn example(cx: &App) -> Div {
    let theme = cx.theme();
    let person = theme::tile(cx)
        .size(px(26.))
        .rounded(px(6.))
        .text_size(px(12.))
        .text_color(theme.muted_foreground)
        .child("A");
    let app = div().flex_none().child(theme::logo(px(26.)));
    let message = |tile: Div, name: &'static str, said: Div| {
        h_flex().items_start().gap(px(10.)).child(tile).child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(3.))
                .child(div().text_size(px(13.)).font_semibold().child(name))
                .child(said),
        )
    };
    let step = |what: &'static str| {
        h_flex()
            .gap_2()
            .child(
                Icon::new(IconName::Check)
                    .xsmall()
                    .text_color(theme.success),
            )
            .child(theme::note(cx).child(what))
    };
    let button = |label: &'static str| {
        div()
            .px(px(9.))
            .py(px(3.))
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.input)
            .text_size(theme::SMALL)
            .child(label)
    };
    let steps = v_flex()
        .gap(px(4.))
        .child(step("Find the failing sign-in test"))
        .child(step("Wait for the session before the redirect"))
        .child(step("Run the tests"));
    let answer = v_flex()
        .gap(px(8.))
        .child(steps)
        .child(words(
            "The redirect ran before the session was saved. It waits now, and all tests pass.",
        ))
        .child(
            h_flex()
                .gap(px(6.))
                .flex_wrap()
                .child(button("Review changes"))
                .child(button("Follow up"))
                .child(button("Run tests"))
                .child(button("Draft PR")),
        );
    v_flex()
        .gap_3()
        .child(theme::note(cx).child("How it looks in Slack"))
        .child(
            v_flex()
                .gap_4()
                .pl(px(14.))
                .border_l_1()
                .border_color(theme.border)
                .child(message(
                    person,
                    "Alex",
                    words("The sign-in test fails now and then. Can you fix it?"),
                ))
                .child(message(app, "gratefulagents", answer)),
        )
}

impl Render for Integrations {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(editor) = &self.editor {
            return editor.render(self, cx);
        }
        let current = self.current();
        let details = match &current.status {
            // Until the first answer it isn't known which place to show.
            _ if self.selected.is_none() => None,
            _ if !self.available() => Some(self.no_cloud(cx)),
            None => None,
            Some(status) => Some(match &status.config {
                Some(config) => self.connected(status, config, cx),
                None => self.unconnected(cx),
            }),
        };
        let problem = self.problem.as_ref().or(current.error.as_ref()).cloned();
        let problem = problem.filter(|_| self.available()).map(|why| {
            h_flex()
                .gap_3()
                .child(words(why).flex_1().min_w_0().text_color(cx.theme().danger))
                .child(
                    Button::new("refresh-slack")
                        .small()
                        .outline()
                        .label("Refresh")
                        .disabled(
                            self.busy
                                || current.reading.is_some()
                                || self.confirming
                                || self.personal.is_some(),
                        )
                        .on_click(cx.listener(|this, _, window, cx| this.load(window, cx))),
                )
        });
        let parts = settings::pane(
            "Slack",
            "Start and review runs in Slack. Sign in separately to send messages as yourself from the app.",
            None,
            cx,
        )
        .child(self.places(cx))
        .children(problem)
        .children(self.note.clone().map(words))
        .children(details);
        settings::scroll("integrations-scroll", &self.scroll, parts)
    }
}

pub(super) fn words(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(13.))
        .line_height(px(20.))
        .child(text.into())
}

/// One setting and what it is, a line for each value.
fn fact(name: &'static str, values: Vec<String>, cx: &App) -> Div {
    h_flex()
        .items_start()
        .gap_3()
        .py(px(9.))
        .border_b_1()
        .border_color(cx.theme().border)
        .text_size(px(13.))
        .line_height(px(19.))
        .child(
            div()
                .w(px(96.))
                .flex_none()
                .text_color(cx.theme().muted_foreground)
                .child(name),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .children(values.into_iter().map(|value| div().child(value))),
        )
}

/// The names Slack gave last time, or else the IDs.
fn channel_name(id: &str, channels: &[Channel]) -> String {
    let known = channels.iter().find(|channel| channel.id == id);
    known.map_or_else(|| id.into(), |channel| format!("#{}", channel.name))
}

fn facts(place: Place, status: &Status, config: &Config, cx: &App) -> Div {
    let or = |name: &String, id: &String| if name.is_empty() { id } else { name }.clone();
    let mut repos = config.repos.clone();
    if repos.len() > 1 {
        repos[0].push_str(" (used by default)");
    }
    for repo in repos.iter_mut().skip(1) {
        let own = config.channel_repos.iter().filter(|(_, own)| *own == repo);
        let own: Vec<_> = own
            .map(|(id, _)| channel_name(id, &status.channels))
            .collect();
        if !own.is_empty() {
            repo.push_str(&format!(" (used in {})", own.join(", ")));
        }
    }
    let teammates = match config.commanders.len() {
        0 => None,
        1 => Some("1 person can ask for work".to_owned()),
        n => Some(format!("{n} people can ask for work")),
    };
    let start = match config.branch.as_str() {
        _ if repos.is_empty() => "Start in an empty folder".into(),
        "HEAD" if place == Place::Here => "Start from your current commit".into(),
        branch => format!("Start from {branch}"),
    };
    v_flex()
        .border_t_1()
        .border_color(cx.theme().border)
        .child(fact(
            "Workspace",
            vec![or(&status.workspace, &config.team)],
            cx,
        ))
        .child(fact(
            "Owner",
            vec![or(&status.owner_name, &config.owner)],
            cx,
        ))
        .children((!repos.is_empty()).then(|| {
            fact(
                match place {
                    Place::Here => "Folders",
                    Place::Cloud => "Repositories",
                },
                repos,
                cx,
            )
        }))
        .child(fact(
            "Answers in",
            if config.channels.is_empty() {
                vec!["Your DMs".into()]
            } else {
                vec![
                    config
                        .channels
                        .iter()
                        .fold("Your DMs".to_owned(), |all, id| {
                            all + ", " + &channel_name(id, &status.channels)
                        }),
                    if config.direct {
                        "Answers in channels are posted directly".into()
                    } else {
                        "You review answers in channels before they are posted".into()
                    },
                ]
            },
            cx,
        ))
        .children(teammates.map(|who| fact("Teammates", vec![who], cx)))
        .children(config.draft_runs.then(|| {
            fact(
                "Draft runs",
                vec!["I ask you privately about DMs and @mentions.".into()],
                cx,
            )
        }))
        .child(fact(
            "New runs",
            vec![format!("{start} with {}", config.model)],
            cx,
        ))
}
