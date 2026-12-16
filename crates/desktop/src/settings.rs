//! The cloud settings: which server to use, whether it answers, and where
//! the ChatGPT sign-in is kept.

use gpui_kit::assets::IconName;
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::cloud::{Cloud, Reach, State};
use crate::share::Sharing;

pub struct CloudSettings {
    cloud: Cloud,
    state: State,
    address: Entity<InputState>,
    token: Entity<InputState>,
    /// Connecting, choosing or disconnecting now.
    busy: bool,
    /// Disconnecting was asked for, and waits to be confirmed.
    confirming: bool,
    error: Option<SharedString>,
    _watching: Task<()>,
}

impl CloudSettings {
    pub fn new(cloud: Cloud, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let address =
            cx.new(|cx| InputState::new(window, cx).placeholder("https://grateful.example.com"));
        let token = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("Install token")
        });
        let mut states = cloud.state();
        let state = states.borrow_and_update().clone();
        let watching = cx.spawn(async move |this, cx| {
            while states.changed().await.is_ok() {
                let state = states.borrow_and_update().clone();
                let shown = this.update(cx, |this, cx| {
                    this.state = state;
                    cx.notify();
                });
                if shown.is_err() {
                    return;
                }
            }
        });
        Self {
            cloud,
            state,
            address,
            token,
            busy: false,
            confirming: false,
            error: None,
            _watching: watching,
        }
    }

    fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cloud = self.cloud.clone();
        let address = self.address.read(cx).value().to_string();
        let token = self.token.read(cx).value().to_string();
        let work = tokio::spawn(async move { cloud.connect(&address, &token).await });
        self.busy = true;
        self.error = None;
        cx.spawn_in(window, async move |this, cx| {
            let connected = work.await.unwrap_or_else(|error| Err(error.to_string()));
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match connected {
                    Ok(()) => this
                        .token
                        .update(cx, |token, cx| token.set_value("", window, cx)),
                    Err(why) => this.error = Some(why.into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Do `work` with the cloud, and show it if it fails.
    fn work(
        &mut self,
        work: impl Future<Output = anyhow::Result<()>> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let work = tokio::spawn(work);
        self.busy = true;
        self.error = None;
        cx.spawn(async move |this, cx| {
            let result = work.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                this.busy = false;
                this.confirming = false;
                this.error = result.err().map(|error| format!("{error:#}").into());
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn render_connect(&self, cx: &mut Context<Self>) -> AnyElement {
        let label = |text: &'static str| div().text_sm().font_medium().child(text);
        v_flex()
            .gap_4()
            .child(
                v_flex()
                    .gap_2()
                    .child(label("Server address"))
                    .child(Input::new(&self.address)),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(label("Install token"))
                    .child(Input::new(&self.token).mask_toggle())
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("The server shows it once, when it is installed. It is kept in your keychain."),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("connect")
                            .primary()
                            .label("Connect")
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, window, cx| this.connect(window, cx))),
                    )
                    .when(self.busy, |this| this.child(Spinner::new().small())),
            )
            .into_any_element()
    }

    fn render_server(&self, server: &str, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (color, reach): (Hsla, SharedString) = match &self.state.reach {
            Reach::Checking => (theme.muted_foreground, "Checking…".into()),
            Reach::Answering => (theme.success, "Connected".into()),
            Reach::Away(why) => (
                theme.warning,
                format!("Not answering, trying again. {why}").into(),
            ),
            Reach::Refused(why) => (theme.danger, why.clone().into()),
        };
        let row = |name: &'static str, dot_color: Hsla, text: SharedString| {
            h_flex()
                .w_full()
                .gap_3()
                .px_3()
                .py_2()
                .items_start()
                .child(
                    div()
                        .w(px(72.))
                        .flex_none()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(name),
                )
                .child(div().mt(px(6.)).child(dot(dot_color)))
                .child(div().flex_1().min_w_0().text_sm().child(text))
        };
        let (login_color, login) = self.login(cx);
        let choice = (self.state.sharing == Sharing::Other).then(|| {
            h_flex()
                .gap_2()
                .px_3()
                .pb_3()
                .pl(px(108.))
                .child(
                    Button::new("use-theirs")
                        .small()
                        .label("Use the server’s")
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            let cloud = this.cloud.clone();
                            this.work(async move { cloud.choose(false).await }, cx);
                        })),
                )
                .child(
                    Button::new("use-mine")
                        .small()
                        .label("Replace it with mine")
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            let cloud = this.cloud.clone();
                            this.work(async move { cloud.choose(true).await }, cx);
                        })),
                )
        });
        let again = matches!(self.state.sharing, Sharing::Kept(_)).then(|| {
            h_flex().px_3().pb_3().pl(px(108.)).child(
                Button::new("share-again")
                    .small()
                    .label("Try again")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.cloud.check_now();
                        cx.notify();
                    })),
            )
        });
        let server_row = h_flex()
            .w_full()
            .gap_3()
            .px_3()
            .py_2()
            .child(
                div()
                    .w(px(72.))
                    .flex_none()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("Server"),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_family(theme.mono_font_family.clone())
                    .text_xs()
                    .child(server.to_owned()),
            );
        v_flex()
            .gap_4()
            .child(
                v_flex()
                    .w_full()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .child(server_row)
                    .child(
                        div()
                            .border_t_1()
                            .border_color(theme.border)
                            .child(row("Status", color, reach)),
                    )
                    .child(
                        v_flex()
                            .border_t_1()
                            .border_color(theme.border)
                            .child(row("ChatGPT", login_color, login))
                            .children(choice)
                            .children(again),
                    ),
            )
            .child(self.render_disconnect(server, cx))
            .into_any_element()
    }

    /// Where the ChatGPT sign-in is, in a few words.
    fn login(&self, cx: &App) -> (Hsla, SharedString) {
        let theme = cx.theme();
        let state = &self.state;
        match &state.sharing {
            Sharing::Unsure(_) => (
                theme.warning,
                "Handing your sign-in to the server. Waiting to hear that it arrived; nothing here refreshes it meanwhile.".into(),
            ),
            Sharing::Kept(why) => (
                theme.warning,
                format!("Your sign-in is still kept only on this Mac: the server would not take it. {why}").into(),
            ),
            Sharing::Other => (
                theme.warning,
                "The server is signed in to ChatGPT with another account. Use that one here too, or replace it with yours?".into(),
            ),
            Sharing::Done => match &state.login {
                _ if state.reach != Reach::Answering => (
                    theme.muted_foreground,
                    "Not known while the server does not answer.".into(),
                ),
                Some(login) if login.signed_in => (
                    theme.success,
                    "Signed in on the server. Runs here and in the cloud use it.".into(),
                ),
                _ => (
                    theme.warning,
                    "The server has no ChatGPT sign-in. Sign in to give it one.".into(),
                ),
            },
        }
    }

    fn render_disconnect(&self, server: &str, cx: &mut Context<Self>) -> AnyElement {
        if !self.confirming {
            return h_flex()
                .child(
                    Button::new("disconnect")
                        .ghost()
                        .small()
                        .label("Disconnect…")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirming = true;
                            cx.notify();
                        })),
                )
                .into_any_element();
        }
        let theme = cx.theme();
        v_flex()
            .gap_3()
            .p_3()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .child(div().text_sm().child(format!(
                "Disconnect from {server}? Runs in the cloud carry on there, but this Mac stops \
                 showing them. The ChatGPT sign-in stays on the server, so you will have to sign \
                 in again on this Mac."
            )))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("disconnect-yes")
                            .small()
                            .danger()
                            .label("Disconnect")
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let cloud = this.cloud.clone();
                                this.work(async move { cloud.disconnect().await }, cx);
                            })),
                    )
                    .child(
                        Button::new("disconnect-no")
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirming = false;
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element()
    }
}

impl Render for CloudSettings {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match self.state.server.clone() {
            Some(server) => self.render_server(&server, cx),
            None => self.render_connect(cx),
        };
        div().id("cloud").size_full().overflow_y_scroll().child(
            v_flex()
                .w_full()
                .max_w(px(780.))
                .mx_auto()
                .px_6()
                .py_6()
                .gap_6()
                .child(
                    v_flex()
                        .gap_2()
                        .child(div().text_lg().font_semibold().child("Cloud"))
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(
                                    "Run tasks on your own Grateful server as well as on this \
                                     Mac. A run in the cloud works on a public Git repository. \
                                     The server keeps your ChatGPT sign-in, and this Mac gets \
                                     its access from there.",
                                ),
                        ),
                )
                .children(self.error.clone().map(|error| {
                    Alert::error("cloud-error", error).on_close(cx.listener(|this, _, _, cx| {
                        this.error = None;
                        cx.notify();
                    }))
                }))
                .child(body),
        )
    }
}

pub fn dot(color: Hsla) -> AnyElement {
    div()
        .flex_none()
        .size(px(8.))
        .rounded_full()
        .bg(color)
        .into_any_element()
}

pub fn cloud_icon() -> Icon {
    Icon::new(IconName::Cloud)
}

pub fn cloud_off_icon() -> Icon {
    Icon::new(IconName::CloudOff)
}

pub fn here_icon() -> Icon {
    Icon::new(IconName::Laptop)
}

/// The quiet mark of a run in the cloud.
pub fn cloud_mark(cx: &App) -> AnyElement {
    div()
        .id("in-the-cloud")
        .tooltip(|window, cx| Tooltip::new("In the cloud").build(window, cx))
        .child(
            cloud_icon()
                .xsmall()
                .text_color(cx.theme().muted_foreground),
        )
        .into_any_element()
}

/// A line saying the server does not answer, or refuses this Mac, if so.
pub fn reach_line(state: &State, cx: &App) -> Option<AnyElement> {
    let theme = cx.theme();
    let (color, text) = match &state.reach {
        Reach::Away(_) => (theme.muted_foreground, "Reconnecting to the server…"),
        Reach::Refused(_) => (theme.warning, "The server refuses this Mac"),
        Reach::Checking | Reach::Answering => return None,
    };
    Some(
        h_flex()
            .px_2()
            .gap_2()
            .text_xs()
            .text_color(color)
            .child(cloud_off_icon().xsmall())
            .child(text)
            .into_any_element(),
    )
}
