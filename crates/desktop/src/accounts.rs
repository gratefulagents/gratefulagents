//! The account window uses the main window's sign-ins and plan cache. Opening
//! it never changes which model or conversation the user is working with.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _, TitleBar, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::chatgpt::SignInMethod;
use runner_core::login::account_label;
use runner_core::{ByProvider, Provider};

use crate::app::{Abort, App as Main};
use crate::cloud::Account;
use crate::runs::Place;
use crate::share::Sharing;
use crate::theme;

gpui_kit::actions!([OpenSettings, CloseSettings]);

#[derive(Default)]
pub(crate) struct Settings {
    window: Option<AnyWindowHandle>,
    opening: bool,
    labels: ByProvider<Option<SharedString>>,
    reading: ByProvider<Option<Task<()>>>,
    confirming: Option<(Provider, Scope)>,
    signing_out: ByProvider<bool>,
    problem: ByProvider<Option<SharedString>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    Mac,
    Shared,
    Server,
}

impl Scope {
    fn place(self) -> Place {
        match self {
            Self::Mac => Place::Here,
            Self::Shared | Self::Server => Place::Cloud,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Mac => "This Mac",
            Self::Shared => "This Mac and server",
            Self::Server => "Server",
        }
    }
}

/// A local access-only copy of a server login is not a second account.
fn scopes(here: bool, profile: bool, account: &Account) -> Vec<Scope> {
    if !account.on_server() {
        return here.then_some(Scope::Mac).into_iter().collect();
    }
    if !here {
        return vec![Scope::Server];
    }
    if profile || matches!(account.sharing, Sharing::Other | Sharing::Kept(_)) {
        return vec![Scope::Mac, Scope::Server];
    }
    vec![Scope::Shared]
}

struct Accounts {
    main: WeakEntity<Main>,
    home: AnyWindowHandle,
    focus: FocusHandle,
}

impl Main {
    pub(crate) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.opening {
            return;
        }
        if let Some(handle) = self.settings.window
            && handle
                .update(cx, |_, window, _| window.activate_window())
                .is_ok()
        {
            self.read_accounts(false, cx);
            return;
        }
        self.settings.opening = true;
        let home = window.window_handle();
        let main = cx.entity();
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(710.), px(490.)), cx)),
            window_min_size: Some(size(px(600.), px(360.))),
            ..TitleBar::window_options()
        };
        let opening = gpui_kit::open_window(options, cx, move |window, cx| {
            window.set_window_title("Settings");
            window
                .observe_release(&main, cx, |_, window, _| window.remove_window())
                .detach();
            cx.new(|cx| {
                let focus = cx.focus_handle();
                focus.focus(window, cx);
                cx.observe(&main, |_, _, cx| cx.notify()).detach();
                cx.on_release(|this: &mut Accounts, cx| {
                    this.main
                        .update(cx, |app, _| {
                            app.settings.window = None;
                            app.settings.confirming = None;
                            app.settings.labels = ByProvider::default();
                            app.settings.reading = ByProvider::default();
                        })
                        .ok();
                })
                .detach();
                Accounts {
                    main: main.downgrade(),
                    home,
                    focus,
                }
            })
        });
        cx.spawn(async move |this, cx| {
            let opened = opening.await;
            this.update(cx, |this, cx| {
                this.settings.opening = false;
                match opened {
                    Ok((handle, _)) => {
                        this.settings.window = Some(handle);
                        this.read_accounts(false, cx);
                    }
                    Err(error) => {
                        this.done(Err::<(), _>(error), cx);
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn scopes(&self, provider: Provider) -> Vec<Scope> {
        scopes(
            self.signed_in(provider),
            self.runs
                .service()
                .login(provider)
                .claude_profile()
                .is_some(),
            &self.cloud.accounts[provider],
        )
    }

    pub(crate) fn read_accounts(&mut self, refresh: bool, cx: &mut Context<Self>) {
        if self.settings.window.is_none() {
            return;
        }
        self.settings.confirming = None;
        if refresh {
            self.runs.cloud().check_now();
        }
        for provider in Provider::ALL {
            self.settings.reading[provider] = None;
            self.settings.labels[provider] = None;
            for scope in self.scopes(provider) {
                self.read_plan(scope.place(), provider, refresh, cx);
                if scope != Scope::Mac {
                    continue;
                }
                let login = self.runs.service().login(provider).clone();
                let work = tokio::spawn(async move { login.account_label().await });
                let stop = Abort(work.abort_handle());
                self.settings.reading[provider] = Some(cx.spawn(async move |this, cx| {
                    let _stop = stop;
                    let label = work.await.ok().and_then(Result::ok).flatten();
                    this.update(cx, |this, cx| {
                        this.settings.labels[provider] = label.map(Into::into);
                        this.settings.reading[provider] = None;
                        cx.notify();
                    })
                    .ok();
                }));
            }
        }
        cx.notify();
    }

    fn sign_out(&mut self, provider: Provider, scope: Scope, cx: &mut Context<Self>) {
        if self.settings.confirming.take() != Some((provider, scope))
            || !self.scopes(provider).contains(&scope)
            || self.settings.signing_out[provider]
        {
            return;
        }
        let cloud = self.runs.cloud().clone();
        self.settings.signing_out[provider] = true;
        self.settings.problem[provider] = None;
        let work = tokio::spawn(async move {
            match scope {
                Scope::Mac => cloud.sign_out_local(provider).await,
                Scope::Shared | Scope::Server => cloud.sign_out(provider).await,
            }
        });
        cx.spawn(async move |this, cx| {
            let result = work.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                this.settings.signing_out[provider] = false;
                this.settings.problem[provider] = result.err().map(|_| {
                    format!(
                        "Could not sign out of {}. Check the connection and try again.",
                        provider.name()
                    )
                    .into()
                });
                this.accounts_changed(cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn sign_in_buttons(
        &self,
        provider: Provider,
        home: AnyWindowHandle,
        cx: &mut Context<Self>,
    ) -> Div {
        // Keep browser callbacks, secret fields and cancellation in the main
        // window. Closing Settings must not cancel a sign-in in progress.
        let button = |code: bool, label: &'static str| {
            let main = cx.entity().downgrade();
            let id = if code { "code" } else { "sign-in" };
            Button::new(SharedString::from(format!("{id}-{}", provider.key())))
                .small()
                .label(label)
                .accessibility_label(format!("{label} — {}", provider.name()))
                .disabled(self.signing_in() || self.settings.signing_out[provider])
                .on_click(move |_, window, cx| {
                    window.remove_window();
                    home.update(cx, |_, window, cx| {
                        window.activate_window();
                        main.update(cx, |app, cx| {
                            if app.signing_in() || app.signed_in(provider) {
                                return;
                            }
                            match (provider, code) {
                                (Provider::ChatGpt, true) => {
                                    app.start_sign_in(SignInMethod::DeviceCode, cx)
                                }
                                (Provider::Claude, true) => app.start_claude_code_entry(window, cx),
                                _ => app.add_account(provider, window, cx),
                            }
                        })
                        .ok();
                    })
                    .ok();
                })
        };
        let buttons = h_flex().gap_1().flex_wrap();
        if provider == Provider::Claude && self.cloud.server.is_some() {
            return buttons.child(button(true, "Use a sign-in code").primary());
        }
        let method = match provider {
            Provider::ChatGpt => "Use a device code",
            Provider::Claude => "Use a sign-in code",
        };
        buttons
            .child(button(false, "Sign in").primary())
            .child(button(true, method).ghost())
    }

    fn account(&self, provider: Provider, scope: Scope, cx: &mut Context<Self>) -> Div {
        let label = match scope {
            Scope::Mac => self.settings.labels[provider].clone(),
            _ => self.cloud.accounts[provider]
                .login
                .as_ref()
                .and_then(|login| login.account_id.as_deref())
                .and_then(account_label)
                .map(Into::into),
        };
        let plan = self.plans.summary(scope.place(), provider);
        let usage = plan.render(v_flex().gap_3().text_size(theme::SMALL), cx);
        let info = v_flex()
            .gap_2()
            .flex_1()
            .child(
                h_flex()
                    .gap_2()
                    .child(theme::dot(cx.theme().success))
                    .child(theme::note(cx).child(format!("Signed in · {}", scope.name()))),
            )
            .children(label.map(|s| div().text_sm().truncate().child(s)))
            .child(
                div()
                    .mt_1()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .pt_3()
                    .child(usage),
            );
        let mut row = v_flex().gap_4().flex_1().child(info);
        if matches!(self.cloud.accounts[provider].sharing, Sharing::Unsure(_)) {
            return row
                .child(theme::note(cx).child("Waiting for the server to confirm this sign-in."));
        }
        if scope == Scope::Server
            && self.signed_in(provider)
            && self
                .runs
                .service()
                .login(provider)
                .claude_profile()
                .is_none()
        {
            return row.child(
                theme::note(cx)
                    .child("Sign out on this Mac first or choose an account in Cloud settings."),
            );
        }
        let destination = match scope {
            Scope::Mac => "on this Mac",
            Scope::Server => "on the server",
            Scope::Shared => "on this Mac and the server",
        };
        let id = format!("{}-{:?}", provider.key(), scope.place());
        let asking = self.settings.confirming == Some((provider, scope));
        if asking {
            row = row.child(
                theme::note(cx).child(format!("Sign out of {} {destination}?", provider.name())),
            );
        }
        let busy = self.settings.signing_out[provider];
        row.child(
            h_flex()
                .gap_2()
                .when(asking, |row| {
                    row.child(
                        Button::new("cancel-sign-out")
                            .small()
                            .outline()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.settings.confirming = None;
                                cx.notify();
                            })),
                    )
                })
                .child(
                    Button::new(SharedString::from(format!("sign-out-{id}")))
                        .small()
                        .outline()
                        .when(asking, |button| button.danger())
                        .disabled(busy || self.signing_in())
                        .label(if busy { "Signing out…" } else { "Sign out" })
                        .accessibility_label(format!(
                            "{} of {} {destination}",
                            if asking {
                                "Confirm sign out"
                            } else {
                                "Sign out"
                            },
                            provider.name()
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if asking {
                                this.sign_out(provider, scope, cx);
                            } else {
                                this.settings.confirming = Some((provider, scope));
                                cx.notify();
                            }
                        })),
                ),
        )
    }

    fn card(&self, provider: Provider, home: AnyWindowHandle, cx: &mut Context<Self>) -> Div {
        let mut card = v_flex()
            .flex_1()
            .min_w_0()
            .gap_3()
            .p_4()
            .border_1()
            .border_color(cx.theme().border)
            .rounded(cx.theme().radius_lg)
            .bg(cx.theme().sidebar)
            .child(
                div()
                    .text_size(px(16.))
                    .font_semibold()
                    .child(provider.name()),
            );
        let scopes = self.scopes(provider);
        if scopes.is_empty() {
            let about = match (provider, self.cloud.server.is_some()) {
                (Provider::Claude, false) => {
                    "Sign in through Claude Code on this Mac to use your subscription and see usage."
                }
                (_, true) => "Your server keeps this sign-in for runs here and in the cloud.",
                _ => "Sign in with your ChatGPT subscription to use it on this Mac and see usage.",
            };
            card = card
                .child(
                    h_flex()
                        .gap_2()
                        .child(theme::dot(cx.theme().muted_foreground))
                        .child(theme::note(cx).child("Signed out")),
                )
                .child(theme::note(cx).flex_1().child(about))
                .child(self.sign_in_buttons(provider, home, cx));
        }
        for scope in scopes {
            card = card.child(self.account(provider, scope, cx));
        }
        card.when_some(self.settings.problem[provider].clone(), |card, problem| {
            card.child(theme::note(cx).text_color(cx.theme().danger).child(problem))
        })
    }

    fn subscriptions(&self, home: AnyWindowHandle, cx: &mut Context<Self>) -> Div {
        let reading = Provider::ALL.into_iter().any(|p| {
            self.scopes(p)
                .into_iter()
                .any(|scope| self.plans.summary(scope.place(), p).reading)
        });
        let refresh = Button::new("refresh-usage")
            .small()
            .ghost()
            .icon(theme::icon(IconName::RefreshCw, cx))
            .label(if reading { "Checking…" } else { "Refresh" })
            .accessibility_label("Refresh subscription usage")
            .disabled(reading)
            .on_click(cx.listener(|this, _, _, cx| this.read_accounts(true, cx)));
        v_flex()
            .w_full()
            .p_6()
            .gap_4()
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(20.))
                            .font_semibold()
                            .child("Accounts and usage"),
                    )
                    .child(refresh),
            )
            .child(
                h_flex()
                    .items_stretch()
                    .gap_4()
                    .min_h(px(284.))
                    .children(Provider::ALL.map(|p| self.card(p, home, cx))),
            )
            .child(theme::note(cx).child("Each run uses the subscription for its selected model."))
    }
}

impl Render for Accounts {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = self
            .main
            .update(cx, |app, cx| app.subscriptions(self.home, cx))
            .ok();
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .key_context("Settings")
            .track_focus(&self.focus)
            .on_action(|_: &CloseSettings, window, _| window.remove_window())
            .on_action(|_: &OpenSettings, window, _| window.activate_window())
            .child(
                TitleBar::new()
                    .h(theme::BAR)
                    .bg(cx.theme().background)
                    .child(
                        div()
                            .w_full()
                            .pr(px(80.))
                            .text_center()
                            .text_sm()
                            .font_medium()
                            .child("Settings"),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .id("settings-scroll")
                    .children(content),
            )
    }
}

#[cfg(test)]
mod tests {
    use api::LoginStatus;

    use super::{Account, Scope, Sharing, scopes};

    #[test]
    fn a_shared_account_is_shown_once_but_separate_logins_each_have_their_own_usage() {
        use Scope::{Mac, Server, Shared};

        let mut account = Account::default();
        assert!(scopes(false, false, &account).is_empty());
        assert_eq!(scopes(true, true, &account), [Mac]);
        assert_eq!(scopes(true, false, &account), [Mac]);
        account.login = Some(LoginStatus {
            signed_in: true,
            account_id: None,
        });
        assert_eq!(scopes(false, false, &account), [Server]);
        assert_eq!(scopes(true, false, &account), [Shared]);
        assert_eq!(scopes(true, true, &account), [Mac, Server]);
        account.sharing = Sharing::Other;
        assert_eq!(scopes(true, false, &account), [Mac, Server]);
        account.sharing = Sharing::Kept("different account".into());
        assert_eq!(scopes(true, false, &account), [Mac, Server]);
    }
}
