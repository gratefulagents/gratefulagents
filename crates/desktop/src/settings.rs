//! Settings panes and the Cloud page, also shown in the main window.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::Provider;
use service::Service;

use crate::cloud::{Cloud, Reach, State};
use crate::environments::Environments;
use crate::share::Sharing;
use crate::theme::{self, Spinner};

/// The column inside a Settings pane. An action sits beside the title, not
/// beside the description, so it never changes where the text wraps.
pub(crate) fn pane(
    title: &'static str,
    about: impl Into<SharedString>,
    action: Option<Button>,
    cx: &App,
) -> Div {
    let heading = v_flex()
        .gap(px(4.))
        .child(
            h_flex()
                .h(px(28.))
                .justify_between()
                .child(
                    div()
                        .text_size(px(20.))
                        .line_height(px(28.))
                        .font_semibold()
                        .child(title),
                )
                .children(action),
        )
        .child(
            div()
                .text_size(px(13.))
                .line_height(px(19.))
                .text_color(cx.theme().muted_foreground)
                .child(about.into()),
        );
    v_flex()
        .w_full()
        .max_w(theme::COLUMN)
        .mx_auto()
        .px(px(28.))
        .pt(px(12.))
        .pb(px(32.))
        .gap(px(22.))
        .child(heading)
}

/// What holds the rows of a Settings pane.
pub(crate) fn boxed(cx: &App) -> Div {
    v_flex()
        .w_full()
        .rounded(px(10.))
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().sidebar)
}

/// Keep the position in the view, even while another pane is on screen.
pub(crate) fn scroll(id: &'static str, handle: &ScrollHandle, parts: Div) -> Div {
    div()
        .relative()
        .size_full()
        .child(
            div()
                .id(id)
                .size_full()
                .overflow_y_scroll()
                .track_scroll(handle)
                .child(parts),
        )
        .vertical_scrollbar(handle)
}

pub(crate) struct ReviewerSettings {
    service: Service,
    cloud: Cloud,
    scroll: ScrollHandle,
    input: Entity<TextareaState>,
    saved: Option<SharedString>,
    error: Option<SharedString>,
}

impl ReviewerSettings {
    pub(crate) fn new(
        service: Service,
        cloud: Cloud,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Don't offer to overwrite instructions we couldn't read.
        let (saved, error) = match service.reviewer_instructions() {
            Ok(text) => (Some(SharedString::from(text.unwrap_or_default())), None),
            Err(error) => (None, Some(format!("{error:#}").into())),
        };
        let input = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx)
                .auto_grow(6, 12)
                .placeholder("Allow safe read-only calls. Ask me before every write.");
            input.set_value(saved.clone().unwrap_or_default(), window, cx);
            input
        });
        cx.subscribe(&input, |this, _, event, cx| {
            if matches!(event, InputEvent::Change) && this.saved.is_some() {
                this.error = None;
                cx.notify();
            }
        })
        .detach();
        Self {
            service,
            cloud,
            scroll: ScrollHandle::new(),
            input,
            saved,
            error,
        }
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value();
        match self.service.set_reviewer_instructions(&text) {
            Ok(()) => {
                self.saved = Some(text);
                self.error = None;
                self.cloud.check_now();
            }
            Err(error) => self.error = Some(format!("{error:#}").into()),
        }
        cx.notify();
    }
}

impl Render for ReviewerSettings {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let changed = self
            .saved
            .as_ref()
            .is_some_and(|saved| *saved != self.input.read(cx).value());
        let save = Button::new("save-reviewer")
            .small()
            .primary()
            .label("Save")
            .disabled(!changed)
            .on_click(cx.listener(|this, _, _, cx| this.save(cx)));
        let parts = pane(
            "Reviewer",
            "Tell the reviewer when to ask your permission to use a tool. These instructions \
             apply when work starts or resumes on this Mac or your connected server.",
            Some(save),
            cx,
        )
        .child(
            v_flex()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_medium()
                        .child("Instructions for all runs"),
                )
                .child(
                    Textarea::new(&self.input)
                        .aria_label("Reviewer instructions")
                        .disabled(self.saved.is_none()),
                )
                .children(
                    self.error
                        .clone()
                        .map(|why| theme::note(cx).text_color(cx.theme().danger).child(why)),
                )
                .child(
                    theme::note(cx)
                        .child("Leave blank for the usual checks. Don’t include secrets."),
                ),
        )
        .child(theme::note(cx).line_height(px(18.)).child(
            "Adding instructions means the reviewer also checks routine commands and file edits, \
             which can take longer. A folder’s .grateful/reviewer.md can add precautions but \
             can’t relax yours.",
        ));
        scroll("reviewer-scroll", &self.scroll, parts)
    }
}

/// GitHub's page for a new token, filled in but for the repositories, which
/// only the user can choose. It may read what a pull request needs read, and
/// not change workflows, which could then reach a repository's secrets.
const NEW_TOKEN: &str = "https://github.com/settings/personal-access-tokens/new\
    ?name=gratefulagents&description=For+my+gratefulagents+runs+in+the+cloud&expires_in=90\
    &contents=write&pull_requests=write&issues=read&actions=read";

/// From how many days before a token expires the app says so in colour.
const SOON: i64 = 7;

pub struct CloudSettings {
    cloud: Cloud,
    state: State,
    /// Only the Settings window keeps this page when it is not showing.
    embedded: Option<ScrollHandle>,
    address: Entity<InputState>,
    token: Entity<InputState>,
    github: Entity<InputState>,
    /// The field for a GitHub token is open.
    giving: bool,
    /// Where the keyboard goes once that field is gone.
    focus: FocusHandle,
    /// Connecting, choosing or disconnecting now.
    busy: bool,
    /// Disconnecting was asked for, and waits to be confirmed.
    confirming: bool,
    error: Option<SharedString>,
    /// What runs start with on each repository.
    environments: Entity<Environments>,
    _watching: Task<()>,
}

impl CloudSettings {
    pub fn new(cloud: Cloud, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut states = cloud.state();
        let state = states.borrow_and_update().clone();
        let address = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(state.server.clone().unwrap_or_default())
                .placeholder("https://gratefulagents.example.com")
        });
        let token = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("Install token")
        });
        let github = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("github_pat_…")
        });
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
        let environments = cx.new(|cx| Environments::new(cloud.clone(), cx));
        Self {
            cloud,
            state,
            embedded: None,
            address,
            token,
            github,
            giving: false,
            focus: cx.focus_handle(),
            busy: false,
            confirming: false,
            error: None,
            environments,
            _watching: watching,
        }
    }

    pub(crate) fn embedded(mut self) -> Self {
        self.embedded = Some(ScrollHandle::new());
        self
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

    fn give_github(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cloud = self.cloud.clone();
        let token = self.github.read(cx).value().trim().to_owned();
        let work = tokio::spawn(async move { cloud.give_github(token).await });
        self.busy = true;
        self.error = None;
        cx.spawn_in(window, async move |this, cx| {
            let given = work.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match given {
                    Ok(()) => this.close_github(window, cx),
                    Err(error) => this.error = Some(format!("{error:#}").into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Open the field for a GitHub token, to type in.
    pub fn open_github(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.giving = true;
        self.github.update(cx, |token, cx| token.focus(window, cx));
        cx.notify();
    }

    fn close_github(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.giving = false;
        // Saving can finish after the user has switched panes.
        if self.focus.contains_focused(window, cx) {
            self.focus.focus(window, cx);
        }
        self.error = None;
        self.github
            .update(cx, |token, cx| token.set_value("", window, cx));
        cx.notify();
    }

    fn render_connect(&self, cx: &mut Context<Self>) -> AnyElement {
        let label = |text: &'static str| div().text_sm().font_medium().child(text);
        v_flex()
            .when(self.embedded.is_none(), |form| form.max_w(px(460.)))
            .gap(px(18.))
            .child(
                v_flex()
                    .gap(px(6.))
                    .child(label("Server address"))
                    .child(Input::new(&self.address).aria_label("Server address")),
            )
            .child(
                v_flex()
                    .gap(px(6.))
                    .child(label("Install token"))
                    .child(
                        Input::new(&self.token)
                            .mask_toggle()
                            .aria_label("Install token"),
                    )
                    .child(theme::note(cx).child(
                        "The server shows it once, when it is installed. This Mac saves it in a \
                         file only your user account can read.",
                    )),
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
        let github = self.render_github(cx);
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
        let row = |name: &'static str, rest: Div| {
            h_flex()
                .w_full()
                .px(px(14.))
                .py(px(10.))
                .gap_3()
                .items_start()
                .text_sm()
                .child(
                    div()
                        .w(px(84.))
                        .flex_none()
                        .text_color(theme.muted_foreground)
                        .child(name),
                )
                .child(rest.flex_1().min_w_0())
        };
        let how = |color: Hsla, text: SharedString| {
            h_flex()
                .gap_2()
                .items_start()
                .child(theme::dot(color).mt(px(7.)))
                .child(div().flex_1().min_w_0().child(text))
        };
        let address = theme::mono(cx)
            .line_height(px(22.))
            .child(server.to_owned());
        let account = |provider: Provider| {
            let (login_color, login) = self.login(provider, cx);
            let choice = (self.state.accounts[provider].sharing == Sharing::Other).then(|| {
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        Button::new(SharedString::from(format!("use-theirs-{}", provider.key())))
                            .small()
                            .outline()
                            .label("Use the server’s")
                            .disabled(self.busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let cloud = this.cloud.clone();
                                this.work(async move { cloud.choose(provider, false).await }, cx);
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("use-mine-{}", provider.key())))
                            .small()
                            .outline()
                            .label("Replace it with mine")
                            .disabled(self.busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let cloud = this.cloud.clone();
                                this.work(async move { cloud.choose(provider, true).await }, cx);
                            })),
                    )
            });
            let again =
                matches!(self.state.accounts[provider].sharing, Sharing::Kept(_)).then(|| {
                    h_flex().child(
                        Button::new(SharedString::from(format!(
                            "share-again-{}",
                            provider.key()
                        )))
                        .small()
                        .outline()
                        .label("Try again")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.cloud.check_now();
                            cx.notify();
                        })),
                    )
                });
            let login = v_flex()
                .gap_2()
                .child(how(login_color, login))
                .children(choice)
                .children(again);
            row(provider.name(), login)
        };
        let line = || div().h_px().bg(theme.border);
        v_flex()
            .gap_4()
            .child(
                v_flex()
                    .w_full()
                    .rounded(px(10.))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .child(row("Server", address))
                    .child(line())
                    .child(row("Status", how(color, reach)))
                    .child(line())
                    .child(account(Provider::ChatGpt))
                    .child(line())
                    .child(account(Provider::Claude))
                    .child(line())
                    .child(row("GitHub", github)),
            )
            .child(self.environments.clone())
            .child(self.render_disconnect(server, cx))
            .into_any_element()
    }

    /// Which repositories runs in the cloud reach, and the token for that.
    fn render_github(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let account = self.state.github.as_ref().map(|github| &github.account);
        let alone = self.state.server.is_none();
        let (color, text): (Hsla, SharedString) = match account {
            _ if !alone && self.state.reach != Reach::Answering => (
                theme.muted_foreground,
                "Not known while the server does not answer.".into(),
            ),
            None => (
                theme.warning,
                "This server is too old for private repositories. Upgrade it.".into(),
            ),
            Some(None) if alone => (
                theme.muted_foreground,
                "Add a token to browse and clone your GitHub repositories on this Mac.".into(),
            ),
            Some(None) => (
                theme.muted_foreground,
                "Public repositories only. Add a token for private repositories.".into(),
            ),
            Some(Some(account)) => {
                let reach = match account.limited {
                    true => "It reaches the repositories you chose for it.",
                    false => "It may reach every repository the account can.",
                };
                let (soon, left) = expires(account.expires_at, crate::sidebar::now() / 1000);
                let color = match soon || !account.limited {
                    true => theme.warning,
                    false => theme.success,
                };
                let text = format!("{}’s token. {reach}{left}", account.login);
                (color, text.into())
            }
        };
        let known = (alone || self.state.reach == Reach::Answering) && account.is_some();
        let has = matches!(account, Some(Some(_)));
        let open = cx.listener(|this, _, window, cx| this.open_github(window, cx));
        let buttons = (known && !self.giving).then(|| {
            h_flex()
                .gap_2()
                .child(
                    Button::new("github-give")
                        .small()
                        .outline()
                        .label(if has { "Replace…" } else { "Add a token…" })
                        .disabled(self.busy)
                        .on_click(open),
                )
                .when(has, |this| {
                    this.child(
                        Button::new("github-forget")
                            .small()
                            .outline()
                            .label("Remove")
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let cloud = this.cloud.clone();
                                this.work(async move { cloud.forget_github().await }, cx);
                            })),
                    )
                })
        });
        let form = (known && self.giving).then(|| self.render_github_form(cx));
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .items_start()
                    .child(theme::dot(color).mt(px(7.)))
                    .child(div().flex_1().min_w_0().child(text)),
            )
            .children(buttons)
            .children(form)
    }

    fn render_github_form(&self, cx: &mut Context<Self>) -> Div {
        v_flex()
            .gap_3()
            .pt_1()
            .child(theme::note(cx).child(match self.state.server {
                Some(_) => {
                    "Make a token on GitHub: choose who owns the repositories, then “Only select \
                     repositories”, and paste it here. Runs in the cloud use it through gratefulagents, \
                     which lets a push or another change on GitHub through only once it is \
                     checked against what you asked. Their commands can still read all it \
                     reaches, and a run can reach the whole internet, so let it reach no more \
                     than you need. The server keeps it encrypted, and this app asks for it to \
                     list and clone your repositories."
                }
                None => {
                    "Make a token on GitHub: choose who owns the repositories, then “Only select \
                     repositories”, and paste it here. This Mac saves it in a file only your user \
                     account can read. The app uses it to list and clone your repositories. Once \
                     you connect a server, that keeps it instead, and runs there can use it."
                }
            }))
            .child(
                h_flex().child(
                    Button::new("github-new")
                        .small()
                        .outline()
                        .label("Make one on GitHub")
                        .on_click(|_, _, cx| cx.open_url(NEW_TOKEN)),
                ),
            )
            .child(
                Input::new(&self.github)
                    .small()
                    .mask_toggle()
                    .aria_label("GitHub token"),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("github-save")
                            .small()
                            .primary()
                            .label("Save token")
                            .disabled(self.busy)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.give_github(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("github-cancel")
                            .small()
                            .outline()
                            .label("Cancel")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.close_github(window, cx)),
                            ),
                    )
                    .when(self.busy, |this| this.child(Spinner::new().small())),
            )
    }

    /// Where the sign-in is, in a few words.
    fn login(&self, provider: Provider, cx: &App) -> (Hsla, SharedString) {
        let theme = cx.theme();
        let state = &self.state.accounts[provider];
        match &state.sharing {
            Sharing::Unsupported => (
                theme.warning,
                format!("Update the server to use {} in the cloud.", provider.name()).into(),
            ),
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
                "The server uses a different account. Use that one here too, or replace it with yours?".into(),
            ),
            Sharing::Done => match &state.login {
                _ if self.state.reach != Reach::Answering => (
                    theme.muted_foreground,
                    "Not known while the server does not answer.".into(),
                ),
                Some(login) if login.signed_in => (
                    theme.success,
                    "Signed in on this Mac and the server.".into(),
                ),
                _ => (
                    theme.muted_foreground,
                    "Signed out. Sign in under Accounts.".into(),
                ),
            },
        }
    }

    fn render_disconnect(&self, server: &str, cx: &mut Context<Self>) -> AnyElement {
        if !self.confirming {
            return h_flex()
                .child(
                    Button::new("disconnect")
                        .outline()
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
            .p(px(14.))
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.danger.opacity(0.45))
            .child(div().text_sm().child(format!(
                "Disconnect from {server}? Runs in the cloud carry on there, but this Mac stops \
                 showing them. Shared sign-ins and any GitHub token stay on the server, so \
                 you will have to sign in again on this Mac."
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
                            .outline()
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
        let body = match (&self.state.server, &self.state.reach) {
            (Some(server), Reach::Refused(why)) if self.state.client().is_none() => v_flex()
                .gap_4()
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().warning)
                        .child(why.clone()),
                )
                .child(self.render_connect(cx))
                .child(self.render_disconnect(server, cx))
                .into_any_element(),
            (Some(server), _) => self.render_server(server, cx),
            (None, _) => v_flex()
                .gap(px(28.))
                .child(self.render_connect(cx))
                .child(
                    v_flex()
                        .when(self.embedded.is_none(), |form| form.max_w(px(460.)))
                        .when(self.embedded.is_some(), |form| {
                            form.border_t_1()
                                .border_color(cx.theme().border)
                                .pt(px(20.))
                        })
                        .gap(px(6.))
                        .child(div().text_sm().font_medium().child("GitHub"))
                        .child(self.render_github(cx).text_sm()),
                )
                .into_any_element(),
        };
        let error = self.error.clone().map(|error| {
            let close = cx.listener(|this, _, _, cx| {
                this.error = None;
                cx.notify();
            });
            theme::problem("cloud-error", error, close, cx)
        });
        if let Some(handle) = &self.embedded {
            let parts = pane(
                "Cloud",
                "Run tasks on your own gratefulagents server. It keeps your sign-ins and shares access \
                 with this Mac.",
                None,
                cx,
            )
            .children(error)
            .child(body);
            return scroll("settings-cloud-scroll", handle, parts)
                .track_focus(&self.focus)
                .into_any_element();
        }
        let (page, parts) = theme::page("cloud");
        page.track_focus(&self.focus).child(
            parts
                .child(theme::heading(
                    "Cloud",
                    "Run tasks on your own gratefulagents server as well as on this Mac. A run in the \
                     cloud works on a public Git repository, or on a private one your GitHub \
                     token reaches. The server keeps your sign-ins, and this Mac gets its \
                     access from there.",
                    cx,
                ))
                .children(error)
                .child(body),
        )
        .into_any_element()
    }
}

/// When a token that expires at `at` does, as the end of a sentence about it,
/// and whether that is soon.
fn expires(at: Option<i64>, now: i64) -> (bool, String) {
    let Some(at) = at else {
        return (false, " It does not expire.".into());
    };
    match (at - now).div_euclid(86_400) {
        ..0 => (true, " It has expired: give another.".into()),
        0 => (true, " It expires today.".into()),
        1 => (true, " It expires tomorrow.".into()),
        days => (days <= SOON, format!(" It expires in {days} days.")),
    }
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
        Reach::Refused(_) if state.client().is_none() => {
            (theme.warning, "Reconnect in Cloud settings")
        }
        Reach::Refused(_) => (theme.warning, "The server refuses this Mac"),
        Reach::Checking | Reach::Answering => return None,
    };
    Some(
        h_flex()
            .px_2()
            .gap_2()
            .text_size(theme::SMALL)
            .text_color(color)
            .child(cloud_off_icon().xsmall())
            .child(text)
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    // Not all of it, which has GPUI's own `test`.
    use super::expires;

    #[test]
    fn a_tokens_end_is_told_ahead() {
        const DAY: i64 = 86_400;
        let said = |at: i64| expires(Some(at), 100 * DAY);
        assert_eq!(said(100 * DAY - 1).1, " It has expired: give another.");
        assert_eq!(said(100 * DAY + 60).1, " It expires today.");
        assert_eq!(said(107 * DAY), (true, " It expires in 7 days.".into()));
        assert_eq!(said(190 * DAY), (false, " It expires in 90 days.".into()));
        assert!(!expires(None, 0).0);
    }
}
