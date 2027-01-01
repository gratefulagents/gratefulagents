//! How every page is laid out, in Settings and in the main window, and two of
//! them: the reviewer's instructions, and the Cloud page, which is in both.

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
use jiff::ZonedDateTime;
use runner_core::Provider;
use service::Service;

use crate::cloud::{Cloud, Reach, State};
use crate::environments::Environments;
use crate::share::Sharing;
use crate::theme::{self, Spinner};

/// The column of a page. Its edges are those of the conversations.
pub(crate) fn column() -> Div {
    v_flex().w_full().max_w(theme::COLUMN).mx_auto().px_6()
}

/// What a page is called, and what it is for. An action stands beside the
/// title, not beside the description, so it never changes where that wraps.
pub(crate) fn title(
    name: impl Into<SharedString>,
    about: impl Into<SharedString>,
    action: Option<AnyElement>,
    cx: &App,
) -> Div {
    let about = about.into();
    v_flex()
        .gap(px(4.))
        .child(
            h_flex()
                .h(px(28.))
                .gap_3()
                .justify_between()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(20.))
                        .line_height(px(28.))
                        .font_semibold()
                        .child(name.into()),
                )
                .children(action),
        )
        .when(!about.is_empty(), |title| {
            title.child(
                div()
                    .max_w(px(600.))
                    .text_sm()
                    .line_height(px(20.))
                    .text_color(cx.theme().muted_foreground)
                    .child(about),
            )
        })
}

/// A page, in Settings or in the main window: its title, which is level with
/// the top of the list beside it, and its parts one under the other.
pub(crate) fn pane(
    name: impl Into<SharedString>,
    about: impl Into<SharedString>,
    action: Option<Button>,
    cx: &App,
) -> Div {
    let action = action.map(IntoElement::into_any_element);
    column()
        .pb(px(40.))
        .gap(px(28.))
        .child(title(name, about, action, cx))
}

/// A part of a page, under a heading of its own.
pub(crate) fn section(
    name: impl Into<SharedString>,
    about: impl Into<SharedString>,
    action: Option<Button>,
    cx: &App,
) -> Div {
    let about = about.into();
    v_flex().gap(px(12.)).child(
        v_flex()
            .gap(px(2.))
            .child(
                h_flex()
                    .min_h(px(24.))
                    .gap_3()
                    .justify_between()
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(15.))
                            .line_height(px(22.))
                            .font_semibold()
                            .child(name.into()),
                    )
                    .children(action),
            )
            .when(!about.is_empty(), |heading| {
                heading.child(
                    theme::note(cx)
                        .max_w(px(600.))
                        .line_height(px(17.))
                        .child(about),
                )
            }),
    )
}

/// Rows that belong together, with a line between two of them.
pub(crate) fn rows(rows: impl IntoIterator<Item = Div>, cx: &App) -> Div {
    let line = cx.theme().border;
    let rows = rows.into_iter().enumerate();
    theme::card(cx)
        .children(rows.map(|(at, row)| row.when(at > 0, |row| row.border_t_1().border_color(line))))
}

/// One of them, with the room inside its edges.
pub(crate) fn row() -> Div {
    h_flex().w_full().gap(px(10.)).px(px(14.)).py(px(11.))
}

/// What a row says: what it is, and under it what it does or how it is.
pub(crate) fn words(
    name: impl Into<SharedString>,
    about: impl Into<SharedString>,
    cx: &App,
) -> Div {
    let about = about.into();
    v_flex()
        .flex_1()
        .min_w_0()
        .gap(px(2.))
        .child(
            div()
                .text_sm()
                .line_height(px(20.))
                .font_medium()
                .child(name.into()),
        )
        .when(!about.is_empty(), |words| {
            words.child(theme::note(cx).line_height(px(17.)).child(about))
        })
}

/// Where a row has a mark: before its text, level with the first line.
pub(crate) fn lane(mark: impl IntoElement) -> Div {
    h_flex()
        .self_start()
        .flex_none()
        .w(px(16.))
        .h(px(20.))
        .justify_center()
        .child(mark)
}

/// A `row` that `open` is pressed with, wherever it has no buttons of its own,
/// which are in [`buttons`].
pub(crate) fn opens(row: Div, open: Button) -> Div {
    div()
        .relative()
        .w_full()
        .child(open.ghost().absolute().inset(px(3.)).w_auto().h_auto())
        .child(row.relative())
}

/// What can be done with a row, at its end.
pub(crate) fn buttons() -> Div {
    h_flex().flex_none().gap(px(4.)).block_mouse_except_scroll()
}

/// A field of a form goes under its name.
pub(crate) fn field(name: impl Into<SharedString>) -> Div {
    v_flex().w_full().min_w_0().gap(px(6.)).child(
        div()
            .text_sm()
            .line_height(px(20.))
            .font_medium()
            .child(name.into()),
    )
}

/// Digits that are all as wide, so that numbers under each other line up.
pub(crate) fn numeral(text: Div) -> Div {
    text.font_features(FontFeatures(std::sync::Arc::new(vec![("tnum".into(), 1)])))
}

/// A file, whose folder gives way before its name does.
pub(crate) fn file(path: &str, cx: &App) -> Div {
    let (folder, name) = match path.rsplit_once('/') {
        Some((folder, name)) => (format!("{folder}/"), name),
        None => (String::new(), path),
    };
    let folder = div()
        .min_w_0()
        .truncate()
        .text_color(cx.theme().muted_foreground)
        .child(folder);
    let name = div()
        .flex_shrink_0()
        .max_w_full()
        .truncate()
        .child(name.to_owned());
    theme::mono(cx).flex().min_w_0().child(folder).child(name)
}

/// A day and a time as the user says them: "today at 16:00", "on Friday at
/// 09:00", "on 1 February at 09:00".
pub(crate) fn day(at: &ZonedDateTime, now: &ZonedDateTime) -> String {
    let days = (at.date() - now.date()).get_days();
    let day = match days {
        0 => "today".into(),
        1 => "tomorrow".into(),
        2..=6 => at.strftime("on %A").to_string(),
        _ if at.year() == now.year() => at.strftime("on %-d %B").to_string(),
        _ => at.strftime("on %-d %B %Y").to_string(),
    };
    format!("{day} at {}", at.strftime("%H:%M"))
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

/// What a form holds stays in reach at the bottom of the page: the buttons
/// that save it, and before them what there is to say about that.
pub(crate) fn footer(parts: Div, cx: &App) -> Div {
    div()
        .w_full()
        .flex_none()
        .border_t_1()
        .border_color(cx.theme().border)
        .child(column().py(px(10.)).gap_2().child(parts))
}

pub(crate) struct ReviewerSettings {
    service: Service,
    cloud: Cloud,
    scroll: ScrollHandle,
    input: Entity<TextareaState>,
    saved: Option<SharedString>,
    /// It was saved here and not changed since.
    just_saved: bool,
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
                this.just_saved = false;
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
            just_saved: false,
            error,
        }
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value();
        match self.service.set_reviewer_instructions(&text) {
            Ok(()) => {
                self.saved = Some(text);
                self.just_saved = true;
                self.error = None;
                self.cloud.check_now();
            }
            Err(error) => self.error = Some(format!("{error:#}").into()),
        }
        cx.notify();
    }

    fn discard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let saved = self.saved.clone().unwrap_or_default();
        self.input.update(cx, |input, cx| {
            input.set_value(saved, window, cx);
            input.focus(window, cx);
        });
        self.error = None;
        cx.notify();
    }
}

impl Render for ReviewerSettings {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let changed = self
            .saved
            .as_ref()
            .is_some_and(|saved| *saved != self.input.read(cx).value());
        let used = self.saved.as_ref().is_some_and(|saved| !saved.is_empty());
        let state = match &self.error {
            Some(why) => theme::note(cx).text_color(theme.danger).child(why.clone()),
            None if changed => theme::note(cx)
                .text_color(theme.foreground)
                .child("Not saved yet"),
            None if self.just_saved => h_flex()
                .gap(px(6.))
                .child(theme::icon(IconName::Check, cx))
                .child(theme::note(cx).child("Saved")),
            None if used => theme::note(cx).child("In use for all runs"),
            None => theme::note(cx).child("Empty: the reviewer makes its usual checks"),
        };
        let discard = Button::new("discard-reviewer")
            .small()
            .ghost()
            .label("Discard")
            .accessibility_label("Discard unsaved changes")
            .on_click(cx.listener(|this, _, window, cx| this.discard(window, cx)));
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
            None,
            cx,
        )
        .child(
            v_flex()
                .gap(px(8.))
                .child(
                    Textarea::new(&self.input)
                        .aria_label("Reviewer instructions")
                        .disabled(self.saved.is_none()),
                )
                .child(
                    h_flex()
                        .min_h(px(24.))
                        .gap(px(8.))
                        .child(div().flex_1().min_w_0().child(state))
                        .when(changed, |row| row.child(discard))
                        .child(save),
                ),
        )
        .child(theme::note(cx).max_w(px(600.)).line_height(px(17.)).child(
            "With instructions, the reviewer also checks routine commands and file edits, \
                     which can take longer. A folder’s .grateful/reviewer.md can add precautions \
                     but can’t relax yours. Don’t include secrets.",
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
    scroll: ScrollHandle,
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
            scroll: ScrollHandle::new(),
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

    fn render_connect(&self, cx: &mut Context<Self>) -> Div {
        let field = |name: &'static str, input: Input| field(name).child(input.aria_label(name));
        v_flex()
            .max_w(px(460.))
            .gap(px(16.))
            .child(field("Server address", Input::new(&self.address)))
            .child(
                field("Install token", Input::new(&self.token).mask_toggle()).child(
                    theme::note(cx).line_height(px(17.)).child(
                        "The server shows it once, when it is installed. This Mac saves it in a \
                         file only your user account can read.",
                    ),
                ),
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(
                        Button::new("connect")
                            .primary()
                            .small()
                            .label("Connect")
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, window, cx| this.connect(window, cx))),
                    )
                    .when(self.busy, |this| this.child(Spinner::new().small())),
            )
    }

    /// How the server is, which is what this page is mostly opened for.
    fn render_server(&self, server: &str, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let (color, state, why) = match &self.state.reach {
            Reach::Checking => (theme.muted_foreground, "Checking the server…", None),
            Reach::Answering => (theme.success, "Connected", None),
            Reach::Away(why) => (theme.warning, "Not answering, trying again", Some(why)),
            Reach::Refused(why) => (theme.danger, "The server refuses this Mac", Some(why)),
        };
        let ask = Button::new("disconnect")
            .small()
            .outline()
            .label("Disconnect…")
            .disabled(self.confirming || self.busy)
            .on_click(cx.listener(|this, _, _, cx| {
                this.confirming = true;
                cx.notify();
            }));
        let facts = row()
            .child(lane(theme::dot(color)))
            .child(
                words(state, "", cx)
                    .child(
                        theme::mono(cx)
                            .text_size(theme::SMALL)
                            .text_color(theme.muted_foreground)
                            .child(server.to_owned()),
                    )
                    .children(
                        why.map(|why| theme::note(cx).line_height(px(17.)).child(why.clone())),
                    ),
            )
            .child(ask.flex_none());
        let sure = self.confirming.then(|| self.render_disconnect(server, cx));
        rows([Some(facts), sure].into_iter().flatten(), cx)
    }

    fn render_disconnect(&self, server: &str, cx: &Context<Self>) -> Div {
        let yes = Button::new("disconnect-yes")
            .small()
            .danger()
            .label("Disconnect")
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, _, cx| {
                let cloud = this.cloud.clone();
                this.work(async move { cloud.disconnect().await }, cx);
            }));
        let no = Button::new("disconnect-no")
            .small()
            .ghost()
            .label("Cancel")
            .on_click(cx.listener(|this, _, _, cx| {
                this.confirming = false;
                cx.notify();
            }));
        row().items_start().child(lane(div())).child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(10.))
                .child(div().text_sm().line_height(px(20.)).child(format!(
                    "Disconnect from {server}? Runs in the cloud carry on there, but this Mac \
                     stops showing them. Shared sign-ins and any GitHub token stay on the \
                     server, so you will have to sign in again on this Mac."
                )))
                .child(h_flex().gap(px(8.)).child(yes).child(no)),
        )
    }

    /// Where each sign-in is. What is as it should be takes one quiet line.
    fn render_logins(&self, cx: &Context<Self>) -> Div {
        section(
            "Sign-ins",
            "Sign in under Accounts in Settings. The server keeps what you share, for runs there \
             and here.",
            None,
            cx,
        )
        .child(rows(Provider::ALL.map(|p| self.render_login(p, cx)), cx))
    }

    fn render_login(&self, provider: Provider, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let (trouble, said) = self.login(provider);
        let mark = crate::accounts::mark(provider)
            .size(px(14.))
            .text_color(theme.muted_foreground);
        let login = row().child(lane(mark));
        if !trouble {
            return login
                .child(words(provider.name(), "", cx))
                .child(theme::note(cx).flex_none().child(said));
        }
        let button = |id: &str, label: &'static str| {
            Button::new(SharedString::from(format!("{id}-{}", provider.key())))
                .small()
                .outline()
                .label(label)
                .disabled(self.busy)
        };
        let choose = |mine: bool| {
            cx.listener(move |this: &mut Self, _: &ClickEvent, _, cx| {
                let cloud = this.cloud.clone();
                this.work(async move { cloud.choose(provider, mine).await }, cx);
            })
        };
        let buttons = h_flex().flex_wrap().gap(px(8.)).pt(px(6.));
        let buttons = match &self.state.accounts[provider].sharing {
            Sharing::Other => Some(
                buttons
                    .child(button("use-theirs", "Use the server’s").on_click(choose(false)))
                    .child(button("use-mine", "Replace it with mine").on_click(choose(true))),
            ),
            Sharing::Kept(_) => Some(buttons.child(button("share-again", "Try again").on_click(
                cx.listener(move |this, _, _, cx| {
                    this.cloud.check_now();
                    cx.notify();
                }),
            ))),
            _ => None,
        };
        let said = h_flex()
            .items_start()
            .gap(px(8.))
            .child(theme::dot(theme.warning).mt(px(6.)))
            .child(
                theme::note(cx)
                    .flex_1()
                    .min_w_0()
                    .line_height(px(17.))
                    .text_color(theme.foreground)
                    .child(said),
            );
        login.child(words(provider.name(), "", cx).child(said).children(buttons))
    }

    /// Where the sign-in is, in a few words, and whether something is to be
    /// done or waited for.
    fn login(&self, provider: Provider) -> (bool, SharedString) {
        let state = &self.state.accounts[provider];
        match &state.sharing {
            Sharing::Unsupported => (
                true,
                format!("Update the server to use {} in the cloud.", provider.name()).into(),
            ),
            Sharing::Unsure(_) => (
                true,
                "Handing your sign-in to the server. Waiting to hear that it arrived; nothing \
                 here refreshes it meanwhile."
                    .into(),
            ),
            Sharing::Kept(why) => (
                true,
                format!(
                    "Your sign-in is still kept only on this Mac: the server would not take it. \
                     {why}"
                )
                .into(),
            ),
            Sharing::Other => (
                true,
                "The server already has a sign-in. Use it here too, or replace it with yours?"
                    .into(),
            ),
            Sharing::Done => match &state.login {
                _ if self.state.reach != Reach::Answering => {
                    (false, "Not known while the server doesn’t answer".into())
                }
                Some(login) if login.signed_in => (false, "On this Mac and the server".into()),
                _ => (false, "Signed out".into()),
            },
        }
    }

    /// Which repositories runs in the cloud reach, and the token for that.
    fn render_github(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let account = self.state.github.as_ref().map(|github| &github.account);
        let alone = self.state.server.is_none();
        let known = (alone || self.state.reach == Reach::Answering) && account.is_some();
        let quiet = theme.muted_foreground;
        let (color, name, about): (Hsla, SharedString, SharedString) = match account {
            _ if !alone && self.state.reach != Reach::Answering => (
                quiet,
                "Not known now".into(),
                "The server doesn’t answer.".into(),
            ),
            None => (
                theme.warning,
                "Public repositories only".into(),
                "This server is too old for private repositories. Upgrade it.".into(),
            ),
            Some(None) if alone => (
                quiet,
                "No token".into(),
                "Add one to browse and clone your GitHub repositories on this Mac.".into(),
            ),
            Some(None) => (
                quiet,
                "Public repositories only".into(),
                "Add a token for private repositories.".into(),
            ),
            Some(Some(account)) => {
                let reach = match account.limited {
                    true => "It reaches the repositories you chose for it.",
                    false => {
                        "It may reach every repository the account can. One for only the \
                         repositories you need is safer."
                    }
                };
                let (soon, left) = expires(account.expires_at, crate::sidebar::now() / 1000);
                let color = match soon {
                    true => theme.warning,
                    false => theme.success,
                };
                let name = format!("{}’s token", account.login);
                (color, name.into(), format!("{reach}{left}").into())
            }
        };
        let has = matches!(account, Some(Some(_)));
        let forget = Button::new("github-forget")
            .small()
            .ghost()
            .label("Remove")
            .accessibility_label("Remove the GitHub token")
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, _, cx| {
                let cloud = this.cloud.clone();
                this.work(async move { cloud.forget_github().await }, cx);
            }));
        let give = Button::new("github-give")
            .small()
            .outline()
            .label(if has { "Replace…" } else { "Add a token…" })
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| this.open_github(window, cx)));
        let facts = row()
            .child(lane(theme::dot(color)))
            .child(words(name, about, cx))
            .when(known && !self.giving, |row| {
                row.child(
                    h_flex()
                        .flex_none()
                        .gap(px(4.))
                        .when(has, |row| row.child(forget))
                        .child(give),
                )
            });
        let form = (known && self.giving).then(|| self.render_github_form(cx));
        section("GitHub", "", None, cx).child(rows([Some(facts), form].into_iter().flatten(), cx))
    }

    fn render_github_form(&self, cx: &Context<Self>) -> Div {
        let about = match self.state.server {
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
        };
        let new = Button::new("github-new")
            .small()
            .outline()
            .icon(theme::icon(IconName::ExternalLink, cx))
            .label("Make one on GitHub")
            .on_click(|_, _, cx| cx.open_url(NEW_TOKEN));
        let save = Button::new("github-save")
            .small()
            .primary()
            .label("Save token")
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| this.give_github(window, cx)));
        let cancel = Button::new("github-cancel")
            .small()
            .ghost()
            .label("Cancel")
            .on_click(cx.listener(|this, _, window, cx| this.close_github(window, cx)));
        let token = Input::new(&self.github)
            .mask_toggle()
            .aria_label("GitHub token");
        row().items_start().child(lane(div())).child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(12.))
                .child(theme::note(cx).line_height(px(17.)).child(about))
                .child(h_flex().child(new))
                .child(token)
                .child(
                    h_flex()
                        .gap(px(8.))
                        .child(save)
                        .child(cancel)
                        .when(self.busy, |this| this.child(Spinner::new().small())),
                ),
        )
    }
}

impl Render for CloudSettings {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let error = self.error.clone().map(|error| {
            let close = cx.listener(|this, _, _, cx| {
                this.error = None;
                cx.notify();
            });
            theme::problem("cloud-error", error, close, cx)
        });
        let parts = pane(
            "Cloud",
            "Run tasks on your own gratefulagents server, also while this Mac sleeps. It keeps \
             your sign-ins and shares access with this Mac.",
            None,
            cx,
        )
        .children(error);
        // A server that refuses this Mac only needs another token.
        let refused =
            matches!(self.state.reach, Reach::Refused(_)) && self.state.client().is_none();
        let parts = match &self.state.server {
            Some(server) if refused => parts
                .child(self.render_server(server, cx))
                .child(self.render_connect(cx)),
            Some(server) => parts
                .child(self.render_server(server, cx))
                .child(self.render_logins(cx))
                .child(self.render_github(cx))
                .child(self.environments.clone()),
            None => parts
                .child(self.render_connect(cx))
                .child(self.render_github(cx)),
        };
        scroll("cloud-scroll", &self.scroll, parts).track_focus(&self.focus)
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
