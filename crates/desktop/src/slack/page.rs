//! Where Slack works, how that is going, and what it does there.

use api::slack::{Channel, Config, Status};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::radio::Radio;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{Asking, Integrations, OpenCloud, Reply, Snapshot};
use crate::cloud::Reach;
use crate::runs::Place;
use crate::{settings, theme};

type Cx<'a> = Context<'a, Integrations>;

impl Integrations {
    fn choose(&mut self, place: Place, window: &mut Window, cx: &mut Cx) {
        if !self.busy && self.selected != Some(place) {
            self.reset();
            self.selected = Some(place);
            self.choose_set_up(place);
            self.load(window, cx);
            cx.notify();
        }
    }

    fn state(&self, place: Place, snapshot: &Snapshot, cx: &App) -> (Hsla, &'static str) {
        let theme = cx.theme();
        let quiet = theme.muted_foreground;
        if place == Place::Cloud {
            match (&self.state.server, &self.state.reach) {
                (None, _) => return (quiet, "Needs a server"),
                (_, Reach::Refused(_)) => return (theme.warning, "Server refused this Mac"),
                (_, Reach::Away(_)) => return (quiet, "Server not answering"),
                _ => {}
            }
        }
        if snapshot.error.is_some() {
            return (quiet, "Status unavailable");
        } else if snapshot.status.is_none() {
            return (quiet, "Checking…");
        }
        let archived = self.archived(place, cx);
        let mut all = snapshot.set_up();
        if all.is_empty() {
            return (quiet, "Not connected");
        }
        all.retain(|(project, _)| project.as_ref().is_none_or(|id| !archived.contains(id)));
        match &all[..] {
            [] => (quiet, "Paused"),
            all if all.iter().any(|(_, s)| s.needs_tokens) => (theme.warning, "Needs tokens"),
            all if all.iter().all(|(_, s)| s.connected) => (theme.success, "Connected"),
            _ => (quiet, "Waiting for Slack…"),
        }
    }

    fn places(&self, cx: &Cx) -> Div {
        let hover = cx.theme().list_hover;
        let row = |place, id: &'static str, name: &'static str, about: &'static str| {
            let snapshot = match place {
                Place::Here => &self.mac,
                Place::Cloud => &self.cloud,
            };
            let (color, state) = self.state(place, snapshot, cx);
            let radio = Radio::new(id)
                .accessibility_label(format!("{name}, {state}"))
                .checked(self.selected == Some(place))
                .disabled(self.busy)
                .on_change(cx.listener(move |this, _, window, cx| this.choose(place, window, cx)));
            let state = h_flex()
                .self_start()
                .flex_none()
                .h(px(20.))
                .gap(px(8.))
                .child(theme::dot(color))
                .child(theme::note(cx).child(state));
            // Long text does not shrink inside the radio itself.
            let whole = div()
                .id(name)
                .absolute()
                .inset(px(3.))
                .rounded(cx.theme().radius)
                .when(!self.busy, |whole| whole.hover(|whole| whole.bg(hover)))
                .on_click(cx.listener(move |this, _, window, cx| this.choose(place, window, cx)));
            div().relative().w_full().child(whole).child(
                settings::row()
                    .child(settings::lane(radio))
                    .child(settings::words(name, about, cx))
                    .child(state),
            )
        };
        let mac = row(
            Place::Here,
            "slack-mac",
            "This Mac",
            "Works while this Mac is awake. Only you can use it.",
        );
        let cloud = row(
            Place::Cloud,
            "slack-cloud",
            "Cloud",
            "Works even while this Mac sleeps.",
        );
        settings::rows([mac, cloud], cx)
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
        let open = button.map(|label| {
            Button::new("open-cloud")
                .small()
                .primary()
                .label(label)
                .on_click(cx.listener(|_, _, _, cx| cx.emit(OpenCloud)))
        });
        v_flex()
            .items_start()
            .gap(px(12.))
            .child(words(why))
            .children(open)
    }

    fn unconnected(&self, cx: &Cx) -> Div {
        let connect = Button::new("setup-slack")
            .small()
            .primary()
            .label("Connect Slack…")
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| this.edit(window, cx)));
        let first = v_flex()
            .items_start()
            .gap(px(12.))
            .child(words(
                "Create a Slack app from a link and paste its two tokens here. You don’t need a \
                 public address or a repository.",
            ))
            .child(connect);
        v_flex().gap(px(28.)).child(first).child(example(cx))
    }

    fn connected(&self, status: &Status, config: &Config, said: Option<Div>, cx: &Cx) -> Div {
        if let Some(form) = &self.personal {
            return form.render(status, self.place(), said, cx);
        }
        let theme = cx.theme();
        let remark = |color: Hsla, text: SharedString| {
            settings::row()
                .child(settings::lane(theme::dot(color)))
                .child(words(text).flex_1().min_w_0())
        };
        let archived = self.project(cx).filter(|project| project.archived);
        let trouble = if let Some(project) = archived {
            let text = format!(
                "“{}” is archived, so its Slack is paused. Restore the project to use it.",
                project.title()
            );
            Some(remark(theme.muted_foreground, text.into()))
        } else if status.needs_tokens {
            Some(remark(
                theme.warning,
                "This Mac can’t read the saved Slack tokens. Disconnect Slack, then connect it \
                 again. Disconnecting drops waiting requests but keeps your runs."
                    .into(),
            ))
        } else if !status.connected {
            Some(remark(
                theme.muted_foreground,
                "This takes a few seconds. If it goes on, check the connection to see why.".into(),
            ))
        } else {
            None
        };
        let managed = status.managed.then(|| {
            remark(
                theme.muted_foreground,
                "Your server’s deployment manages this connection. Change it there.".into(),
            )
        });
        let facts = self.facts(status, config, cx);
        let rows = trouble.into_iter().chain(managed).chain(facts);
        let actions = match self.confirming.as_ref().filter(|_| !status.managed) {
            Some(Asking::Disconnect) => self.disconnecting(status.version, cx),
            Some(Asking::Move(to)) => self.moving(to, status.version, cx),
            None => self.actions(status, config, cx),
        };
        let personal = !status.managed && !status.needs_tokens;
        v_flex()
            .gap(px(28.))
            .child(
                v_flex()
                    .gap(px(12.))
                    .child(settings::rows(rows, cx))
                    .child(actions)
                    .children(said),
            )
            .children(personal.then(|| self.personal_access(status, cx)))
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
                .label("Edit settings…")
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
                // So that its text ends where the card over it does.
                .mr(px(-8.))
                .text_color(cx.theme().muted_foreground)
                .label("Disconnect…")
                .disabled(self.busy)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.confirming = Some(Asking::Disconnect);
                    this.note = None;
                    cx.notify();
                }))
        });
        let elsewhere = (!status.managed).then(|| self.use_for(cx)).flatten();
        h_flex()
            .flex_wrap()
            .gap(px(8.))
            .children(slack)
            .children(edit)
            .child(test)
            .children(elsewhere)
            .child(div().flex_1())
            .children(disconnect)
    }

    fn disconnecting(&self, version: i64, cx: &Cx) -> Div {
        let yes = Button::new("disconnect-slack")
            .small()
            .danger()
            .label("Disconnect Slack")
            .disabled(self.busy)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.work(window, cx, move |target| async move {
                    target.disconnect(version).await.map(Reply::Changed)
                });
            }));
        let no = Button::new("keep-slack")
            .small()
            .ghost()
            .label("Cancel")
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, _, cx| {
                this.confirming = None;
                cx.notify();
            }));
        v_flex()
            .gap(px(12.))
            .child(words(
                "Disconnect Slack and forget its tokens and waiting requests? Runs go on, and the \
                 app stays in your workspace until you remove it there.",
            ))
            .child(h_flex().gap(px(8.)).child(yes).child(no))
    }

    /// What it is set to, a row for each setting.
    fn facts(&self, status: &Status, config: &Config, cx: &App) -> Vec<Div> {
        let place = self.place();
        let or = |name: &String, id: &String| if name.is_empty() { id } else { name }.clone();
        let plain = |value: String| vec![(value, String::new())];
        let many = config.repos.len() > 1;
        let repos = config.repos.iter().enumerate().map(|(at, repo)| {
            let own = config.channel_repos.iter().filter(|(_, own)| *own == repo);
            let own: Vec<_> = own
                .map(|(id, _)| channel_name(id, &status.channels))
                .collect();
            let about = match at {
                _ if !many => String::new(),
                0 => "Used by default".into(),
                _ if own.is_empty() => String::new(),
                _ => format!("Used in {}", own.join(", ")),
            };
            (repo.clone(), about)
        });
        let repos: Vec<_> = repos.collect();
        let start = match config.branch.as_str() {
            _ if repos.is_empty() => "Start in an empty folder".into(),
            // Each of a project's repositories has its own.
            "" => "Start from the branches chosen in the project".into(),
            "HEAD" if place == Place::Here => "Start from your current commit".into(),
            branch => format!("Start from {branch}"),
        };
        let model = self.model_name(place, &config.model, config.effort.as_deref(), cx);
        let channels = config.channels.iter();
        let channels = channels.map(|id| channel_name(id, &status.channels));
        let answers: Vec<_> = std::iter::once("Your DMs".into()).chain(channels).collect();
        let posted = match (config.channels.is_empty(), config.direct) {
            (true, _) => "",
            (_, true) => "Posted directly in channels",
            (_, false) => "You review answers in channels before they are posted",
        };
        let teammates = match config.commanders.len() {
            0 => None,
            1 => Some("1 person can ask for work".to_owned()),
            n => Some(format!("{n} people can ask for work")),
        };
        let repositories = match place {
            Place::Here => "Folders",
            Place::Cloud => "Repositories",
        };
        let workspace = plain(or(&status.workspace, &config.team));
        let owner = plain(or(&status.owner_name, &config.owner));
        let answers = vec![(answers.join(", "), posted.to_owned())];
        let drafts = plain("It asks you privately about DMs and @mentions".into());
        let room = plain("Go to the project conversation".into());
        [
            Some(("Workspace", workspace)),
            Some(("Owner", owner)),
            (!repos.is_empty()).then_some((repositories, repos)),
            Some(("Answers in", answers)),
            config.conversation.then_some(("Your DMs", room)),
            teammates.map(|who| ("Teammates", plain(who))),
            config.draft_runs.then_some(("Draft runs", drafts)),
            Some(("New runs", plain(format!("{start} with {model}")))),
        ]
        .into_iter()
        .flatten()
        .map(|(name, values)| fact(name, values, cx))
        .collect()
    }

    /// What came of the last thing that was asked for, or what is wrong.
    fn said(&self, cx: &Cx) -> Option<Div> {
        let current = self.current();
        let problem = self.problem.as_ref().or(current.error.as_ref());
        let Some(why) = problem.filter(|_| self.available()) else {
            let note = self.note.clone()?;
            return Some(words(note).text_color(cx.theme().muted_foreground));
        };
        let again = Button::new("refresh-slack")
            .small()
            .outline()
            .label("Refresh")
            .disabled(self.busy || current.reading.is_some() || self.confirming.is_some())
            .on_click(cx.listener(|this, _, window, cx| this.load(window, cx)));
        Some(
            h_flex()
                .gap(px(12.))
                .child(
                    words(why.clone())
                        .flex_1()
                        .min_w_0()
                        .text_color(cx.theme().danger),
                )
                // There is nothing to read again about a form that is open.
                .children(self.personal.is_none().then_some(again)),
        )
    }
}

/// A thread as it looks in Slack, with the labels the app uses there.
fn example(cx: &App) -> Div {
    let theme = cx.theme();
    let person = theme::tile(cx)
        .size(px(26.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary)
        .text_size(theme::SMALL)
        .font_medium()
        .text_color(theme.muted_foreground)
        .child("A");
    let app = div().flex_none().child(theme::logo(px(26.)));
    let message = |picture: Div, name: &'static str, said: Div| {
        h_flex().items_start().gap(px(12.)).child(picture).child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(2.))
                .child(words(name).font_semibold())
                .child(said),
        )
    };
    let step = |what: &'static str| {
        h_flex()
            .gap(px(8.))
            .child(theme::icon(IconName::Check, cx).text_color(theme.success))
            .child(theme::note(cx).line_height(px(17.)).child(what))
    };
    let button = |label: &'static str| {
        div()
            .px(px(8.))
            .py(px(2.))
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.input)
            .text_size(theme::SMALL)
            .line_height(px(17.))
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
                .gap(px(8.))
                .flex_wrap()
                .child(button("Review changes"))
                .child(button("Follow up"))
                .child(button("Run tests"))
                .child(button("Draft PR")),
        );
    let thread = theme::card(cx)
        .p(px(16.))
        .gap(px(16.))
        .child(message(
            person,
            "Alex",
            words("The sign-in test fails now and then. Can you fix it?"),
        ))
        .child(message(app, "gratefulagents", answer));
    v_flex()
        .gap(px(8.))
        .child(theme::label("How it looks in Slack", cx))
        .child(thread)
}

impl Render for Integrations {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(editor) = &self.editor {
            return editor.render(self, cx);
        }
        let mut said = self.said(cx);
        let details = match &self.current().status {
            // Until the first answer it isn't known which place to show.
            _ if self.selected.is_none() => None,
            _ if !self.available() => Some(self.no_cloud(cx)),
            None => None,
            Some(status) => Some(match &status.config {
                // There it is said beside the button it comes from.
                Some(config) => self.connected(status, config, said.take(), cx),
                None => self.unconnected(cx),
            }),
        };
        let parts = settings::pane(
            "Slack",
            "Start and review runs in Slack. Sign in separately to let your runs send messages \
             as you.",
            None,
            cx,
        )
        .child(self.places(cx))
        .children(self.scope(cx))
        .children(said)
        .children(details);
        settings::scroll("integrations-scroll", &self.scroll, parts)
    }
}

pub(super) fn words(text: impl Into<SharedString>) -> Div {
    div().text_sm().line_height(px(20.)).child(text.into())
}

/// One setting and what it is, a line for each value and what to know of it.
fn fact(name: &'static str, values: Vec<(String, String)>, cx: &App) -> Div {
    let values = values.into_iter().map(|(value, about)| {
        let about = Some(about).filter(|about| !about.is_empty());
        h_flex()
            .flex_wrap()
            .gap_x(px(8.))
            .child(div().min_w_0().child(value))
            .children(about.map(|about| theme::note(cx).child(about)))
    });
    settings::row()
        .items_start()
        .py(px(8.))
        .text_sm()
        .line_height(px(20.))
        .child(
            div()
                .w(px(96.))
                .flex_none()
                .text_color(cx.theme().muted_foreground)
                .child(name),
        )
        .child(v_flex().flex_1().min_w_0().children(values))
}

/// The names Slack gave last time, or else the IDs.
fn channel_name(id: &str, channels: &[Channel]) -> String {
    let known = channels.iter().find(|channel| channel.id == id);
    known.map_or_else(|| id.into(), |channel| format!("#{}", channel.name))
}
