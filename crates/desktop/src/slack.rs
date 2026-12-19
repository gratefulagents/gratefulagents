//! Slack belongs to a cloud installation, not to this Mac or to an MCP server.
//! Keep a form only as long as the user is editing that same installation.

mod choices;
mod editor;

use api::slack::{Check, Probe, Status};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::cloud::{Cloud, Reach, State};
use crate::github::Repos;
use crate::{settings, theme};
use editor::Editor;

pub(crate) struct OpenCloud;

enum Reply {
    Status(Status),
    Tested(Check),
    Changed(Status),
}

pub(crate) struct Integrations {
    state: State,
    repos: Entity<Repos>,
    status: Option<Status>,
    editor: Option<Editor>,
    scroll: ScrollHandle,
    busy: bool,
    confirming: bool,
    note: Option<SharedString>,
    problem: Option<SharedString>,
    generation: u64,
    _watching: Task<()>,
}

impl EventEmitter<OpenCloud> for Integrations {}

impl Integrations {
    pub(crate) fn new(
        cloud: Cloud,
        repos: Entity<Repos>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut states = cloud.state();
        let state = states.borrow().clone();
        let watching = cx.spawn_in(window, async move |this, cx| {
            loop {
                let state = states.borrow_and_update().clone();
                let updated = this.update_in(cx, |this, window, cx| {
                    let switched = this.state.server != state.server;
                    let back = this.state.reach != Reach::Answering;
                    if switched {
                        this.generation += 1;
                        this.busy = false;
                        this.status = None;
                        this.reset();
                    }
                    this.state = state;
                    // The cloud already checks in every five seconds. Use that
                    // tick to follow the socket, never to overwrite an edit.
                    if this.available()
                        && !this.busy
                        && this.editor.is_none()
                        && !this.confirming
                        && (switched || back || this.problem.is_none())
                    {
                        this.load(window, cx);
                    }
                    cx.notify();
                });
                if updated.is_err() || states.changed().await.is_err() {
                    break;
                }
            }
        });
        Self {
            state,
            repos,
            status: None,
            editor: None,
            scroll: ScrollHandle::new(),
            busy: false,
            confirming: false,
            problem: None,
            note: None,
            generation: 0,
            _watching: watching,
        }
    }

    fn available(&self) -> bool {
        self.state.server.is_some() && self.state.reach == Reach::Answering
    }

    fn reset(&mut self) {
        self.scroll.set_offset(Point::default());
        self.editor = None;
        self.confirming = false;
        self.problem = None;
        self.note = None;
    }

    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.work(window, cx, |client| async move {
            client.slack().await.map(Reply::Status)
        });
    }

    fn work<F, Fut>(&mut self, window: &mut Window, cx: &mut Context<Self>, start: F)
    where
        F: FnOnce(api::Client) -> Fut,
        Fut: Future<Output = api::Result<Reply>> + Send + 'static,
    {
        if self.busy || !self.available() {
            return;
        }
        let Some(client) = self.state.client() else {
            return;
        };
        self.busy = true;
        self.problem = None;
        let generation = self.generation;
        let work = tokio::spawn(start(client));
        cx.spawn_in(window, async move |this, cx| {
            let result = work.await.unwrap_or_else(|_| Err(api::Error::new(api::Code::Internal, "Could not finish the Slack request.")));
            this.update_in(cx, |this, window, cx| {
                if this.generation != generation { return; }
                this.busy = false;
                match result {
                    Ok(Reply::Status(status)) => {
                        if this.status.as_ref().is_some_and(|old| old.version != status.version) {
                            this.note = None;
                        }
                        this.status = Some(status);
                    }
                    Ok(Reply::Changed(status)) => {
                        this.reset();
                        if status.config.is_none() {
                            this.note = Some("Disconnected. Your cloud runs are unchanged.".into());
                        }
                        this.status = Some(status);
                    }
                    Ok(Reply::Tested(check)) => {
                        if let Some(editor) = &mut this.editor {
                            let config = this.status.as_ref().and_then(|s| s.config.clone()).unwrap_or_default();
                            editor.verified(check, &config, this.repos.clone(), window, cx);
                            this.scroll.set_offset(Point::default());
                        } else {
                            if let Some(status) = &mut this.status {
                                status.owner_name.clone_from(&check.owner_name);
                                status.workspace.clone_from(&check.workspace);
                                status.channels = check.channels;
                            }
                            this.note = Some(format!("Verified {} in {}. The bot can reach your DMs.", check.owner_name, check.workspace).into());
                        }
                    }
                    Err(error) => {
                        this.note = None;
                        this.problem = Some(match error.code {
                            api::Code::NotFound => "Update your Grateful server to manage Slack in Settings.".into(),
                            api::Code::Conflict if this.editor.is_some() => "Settings changed on the server. Cancel this edit to reload them.".into(),
                            api::Code::Conflict => "Settings changed on the server. Refresh to see the latest version.".into(),
                            api::Code::Unreachable => "No reply from the server. Refresh to check what was saved before trying again.".into(),
                            _ => error.message.into(),
                        });
                        this.confirming = false;
                    }
                }
                cx.notify();
            }).ok();
        }).detach();
        cx.notify();
    }

    fn test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(status) = &self.status else { return };
        let request = if let Some(editor) = &self.editor {
            editor.probe(status, cx)
        } else {
            let Some(config) = &status.config else { return };
            Probe {
                version: status.version,
                owner: config.owner.clone(),
                ..Probe::default()
            }
        };
        self.note = None;
        self.work(window, cx, move |client| async move {
            client.check_slack(&request).await.map(Reply::Tested)
        });
    }

    fn edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reset();
        if let Some(status) = &self.status
            && !status.managed
        {
            self.editor = Some(Editor::new(status, &self.state, window, cx));
        }
        cx.notify();
    }

    fn cloud_button(&self, cx: &Context<Self>) -> Button {
        Button::new("open-cloud")
            .small()
            .primary()
            .label("Open Cloud settings")
            .on_click(cx.listener(|_, _, _, cx| cx.emit(OpenCloud)))
    }

    fn summary(&self, cx: &Context<Self>) -> Div {
        let status = self.status.as_ref();
        let config = status.and_then(|s| s.config.as_ref());
        let managed = status.is_some_and(|s| s.managed);
        let (color, label) = if !self.available() {
            (cx.theme().muted_foreground, "Requires a cloud server")
        } else if status.is_none() {
            (
                cx.theme().muted_foreground,
                if self.busy {
                    "Checking…"
                } else {
                    "Status unavailable"
                },
            )
        } else if config.is_none() {
            (cx.theme().muted_foreground, "Not connected")
        } else if status.is_some_and(|s| s.connected) {
            (cx.theme().success, "Connected")
        } else {
            (cx.theme().warning, "Waiting for Slack…")
        };
        let mut header = h_flex().gap_3().child(slack_mark(cx)).child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(2.))
                .child(div().text_size(px(15.)).font_semibold().child("Slack"))
                .child(
                    h_flex()
                        .gap(px(7.))
                        .child(theme::dot(color))
                        .child(theme::note(cx).child(label)),
                ),
        );
        if !self.available() {
            header = header.child(self.cloud_button(cx));
        } else if !managed && status.is_some() {
            header = header.child(
                Button::new("setup-slack")
                    .small()
                    .disabled(self.busy)
                    .when(config.is_none(), |b| b.primary())
                    .when(config.is_some(), |b| b.outline())
                    .label(if config.is_some() {
                        "Edit settings"
                    } else {
                        "Connect Slack"
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.edit(window, cx))),
            );
        }
        let mut body = v_flex().gap(px(16.)).child(header);
        if !self.available() || config.is_none() {
            let why = match (&self.state.server, &self.state.reach) {
                (None, _) => {
                    "Connect a Grateful server first. It keeps working when this Mac sleeps. Local runs stay on this Mac."
                }
                (_, Reach::Refused(_)) => {
                    "Your server refused this Mac. Check the installation token in Cloud."
                }
                (_, Reach::Away(_) | Reach::Checking) => {
                    "Waiting for the cloud server. Your settings are unchanged."
                }
                _ => {
                    "Start with your private DMs. You choose which repositories and channels the app can use."
                }
            };
            return body.child(theme::note(cx).line_height(px(18.)).child(why));
        }
        let (Some(status), Some(config)) = (status, config) else {
            return body;
        };
        let line = |title: &'static str, text: String| {
            h_flex()
                .items_start()
                .gap_2()
                .child(theme::note(cx).w(px(100.)).flex_none().child(title))
                .child(div().min_w_0().flex_1().text_size(px(13.)).child(text))
        };
        let owner = if status.owner_name.is_empty() || status.owner_name == config.owner {
            config.owner.clone()
        } else {
            format!("{} · {}", status.owner_name, config.owner)
        };
        let channels = if config.channels.is_empty() {
            "Private DMs only".to_owned()
        } else {
            format!(
                "{} · {}",
                channel_names(config, &status.channels),
                if config.direct {
                    "Direct replies"
                } else {
                    "Review drafts first"
                }
            )
        };
        body =
            body.child(div().h_px().bg(cx.theme().border))
                .child(
                    v_flex()
                        .gap_2()
                        .child(line(
                            "Workspace",
                            format!("{} · {}", status.workspace, config.team),
                        ))
                        .child(line("Owner", owner))
                        .child(line("Repositories", config.repos.join(", ")))
                        .child(line("Channels", channels))
                        .when(!config.commanders.is_empty(), |list| {
                            list.child(line("Can propose", config.commanders.join(", ")))
                        })
                        .child(line(
                            "Defaults",
                            format!("{} · {}", config.branch, config.model),
                        )),
                )
                .when(managed, |body| {
                    body.child(theme::note(cx).child(
                        "Managed by your server deployment. Change the configuration there.",
                    ))
                });
        if self.confirming {
            let version = status.version;
            return body.child(div().text_sm().child("Disconnect Slack and forget its tokens and pending requests? Existing runs will continue. This won’t uninstall the Slack app."))
                .child(h_flex().gap_2().child(Button::new("keep-slack").small().outline().label("Cancel").disabled(self.busy)
                    .on_click(cx.listener(|this, _, _, cx| { this.confirming = false; cx.notify(); })))
                    .child(Button::new("disconnect-slack").small().danger().label("Disconnect Slack").disabled(self.busy)
                        .on_click(cx.listener(move |this, _, window, cx| this.work(window, cx, move |client| async move {
                            client.delete_slack(version).await.map(Reply::Changed)
                        })))));
        }
        let mut controls = h_flex().gap_2().flex_wrap().child(
            Button::new("test-slack")
                .small()
                .outline()
                .label("Test connection")
                .disabled(self.busy)
                .on_click(cx.listener(|this, _, window, cx| this.test(window, cx))),
        );
        if !status.app_id.is_empty() {
            let url = format!(
                "https://slack.com/app_redirect?app={}&team={}",
                status.app_id, config.team
            );
            controls = controls.child(
                Button::new("open-slack")
                    .small()
                    .outline()
                    .label("Open in Slack")
                    .on_click(move |_, _, cx| cx.open_url(&url)),
            );
        }
        body.child(controls.when(!managed, |row| {
            row.child(
                Button::new("ask-disconnect-slack")
                    .small()
                    .ghost()
                    .label("Disconnect…")
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.confirming = true;
                        this.note = None;
                        cx.notify();
                    })),
            )
        }))
    }
}

fn channel_names(config: &api::slack::Config, channels: &[api::slack::Channel]) -> String {
    config
        .channels
        .iter()
        .map(|id| {
            channels
                .iter()
                .find(|c| &c.id == id)
                .map(|c| format!("#{}", c.name))
                .unwrap_or_else(|| id.clone())
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn slack_mark(cx: &App) -> Div {
    let mark: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="black">
        <rect x="7" width="4.5" height="11.5" rx="2.25"/><path d="M4.5 11.5H2.25A2.25 2.25 0 1 1 4.5 9.25Z"/>
        <rect x="12.5" y="7" width="11.5" height="4.5" rx="2.25"/><path d="M12.5 4.5V2.25A2.25 2.25 0 1 1 14.75 4.5Z"/>
        <rect x="12.5" y="12.5" width="4.5" height="11.5" rx="2.25"/><path d="M19.5 12.5H21.75A2.25 2.25 0 1 1 19.5 14.75Z"/>
        <rect y="12.5" width="11.5" height="4.5" rx="2.25"/><path d="M11.5 19.5V21.75A2.25 2.25 0 1 1 9.25 19.5Z"/>
    </svg>"#;
    theme::tile(cx)
        .size(px(40.))
        .rounded(px(9.))
        .bg(cx.theme().background)
        .child(
            svg()
                .data(mark)
                .size(px(22.))
                .text_color(cx.theme().foreground),
        )
}

impl Render for Integrations {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(editor) = &self.editor {
            return editor.render(self, cx);
        }
        let refresh = self.available().then(|| {
            Button::new("refresh-slack")
                .small()
                .ghost()
                .icon(theme::icon(IconName::RefreshCw, cx))
                .label("Refresh")
                .disabled(self.busy)
                .on_click(cx.listener(|this, _, window, cx| this.load(window, cx)))
        });
        let card = v_flex()
            .w_full()
            .p(px(18.))
            .rounded(px(10.))
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().sidebar)
            .gap_3()
            .child(self.summary(cx))
            .children(
                self.problem
                    .clone()
                    .map(|s| theme::note(cx).text_color(cx.theme().danger).child(s)),
            )
            .children(self.note.clone().map(|s| theme::note(cx).child(s)));
        let mut parts = settings::pane(
            "Integrations",
            "Start cloud runs, review changes and answer approval requests from Slack.",
            refresh,
            cx,
        )
        .child(card);
        if self.status.as_ref().is_some_and(|s| s.connected) && self.available() {
            parts = parts.child(theme::note(cx).child(
                "Send !help in your DM with Grateful, or open its Home tab to see your runs.",
            ));
        }
        settings::scroll("integrations-scroll", &self.scroll, parts)
    }
}
