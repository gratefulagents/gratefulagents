//! The Settings window shares the main window's sign-ins and plan cache,
//! without changing which model or conversation the user is working with.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::sidebar::{SidebarItem, SidebarMenu, SidebarMenuItem};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, TitleBar,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::chatgpt::SignInMethod;
use runner_core::login::account_label;
use runner_core::words::sentence;
use runner_core::{ByProvider, Provider};

use crate::app::{Abort, App as Main};
use crate::cloud::Account;
use crate::remote::Remote;
use crate::runs::Place;
use crate::settings::{self, CloudSettings, ReviewerSettings};
use crate::share::Sharing;
use crate::slack::{Integrations, OpenCloud};
use crate::theme;

gpui_kit::actions!([OpenSettings, CloseSettings]);

#[derive(Default)]
pub(crate) struct Settings {
    window: Option<(AnyWindowHandle, WeakEntity<SettingsWindow>)>,
    opening: bool,
    labels: ByProvider<Option<SharedString>>,
    reading: ByProvider<Option<Task<()>>>,
    confirming: Option<(Provider, Scope)>,
    signing_out: ByProvider<bool>,
    auto_resume: bool,
    resume_error: Option<SharedString>,
    pub(crate) problem: ByProvider<Option<SharedString>>,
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
fn scopes(here: bool, account: &Account) -> Vec<Scope> {
    if !account.on_server() {
        return here.then_some(Scope::Mac).into_iter().collect();
    }
    if !here {
        return vec![Scope::Server];
    }
    if account.kept_here() {
        return vec![Scope::Mac, Scope::Server];
    }
    vec![Scope::Shared]
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pane {
    Accounts,
    Reviewer,
    Cloud,
    Integrations,
    Remote,
    #[cfg(target_os = "macos")]
    Computer,
    Panes,
}

struct SettingsWindow {
    main: WeakEntity<Main>,
    home: AnyWindowHandle,
    focus: FocusHandle,
    pane: Pane,
    accounts_scroll: ScrollHandle,
    reviewer: Option<Entity<ReviewerSettings>>,
    cloud: Option<Entity<CloudSettings>>,
    integrations: Option<Entity<Integrations>>,
    remote: Option<Entity<Remote>>,
    #[cfg(target_os = "macos")]
    computer: Option<Entity<crate::computer::Computer>>,
    panes_scroll: ScrollHandle,
}

impl Main {
    pub(crate) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_at(None, window, cx);
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn computer_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_at(Some(Pane::Computer), window, cx);
    }

    fn settings_at(&mut self, pane: Option<Pane>, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.opening {
            return;
        }
        // Selecting a pane reads the main view, after this update has finished.
        let show =
            move |handle: AnyWindowHandle, settings: WeakEntity<SettingsWindow>, cx: &mut App| {
                if let Some(pane) = pane {
                    cx.defer(move |cx| {
                        handle
                            .update(cx, |_, window, cx| {
                                settings
                                    .update(cx, |settings, cx| settings.show(pane, window, cx))
                                    .ok();
                            })
                            .ok();
                    });
                }
            };
        if let Some((handle, view)) = self.settings.window.clone()
            && handle
                .update(cx, |_, window, _| window.activate_window())
                .is_ok()
        {
            show(handle, view, cx);
            self.read_accounts(false, cx);
            return;
        }
        self.settings.opening = true;
        let home = window.window_handle();
        let main = cx.entity();
        let mut options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(840.), px(610.)), cx)),
            window_min_size: Some(size(px(675.), px(455.))),
            ..TitleBar::window_options()
        };
        if let Some(titlebar) = &mut options.titlebar {
            titlebar.traffic_light_position = Some(point(px(15.), px(15.)));
        }
        let opening = gpui_kit::open_window(options, cx, move |window, cx| {
            window.set_window_title("Settings");
            window
                .observe_release(&main, cx, |_, window, _| window.remove_window())
                .detach();
            cx.new(|cx| {
                let focus = cx.focus_handle();
                focus.focus(window, cx);
                cx.observe(&main, |this: &mut SettingsWindow, _, cx| {
                    if matches!(this.pane, Pane::Accounts | Pane::Panes) {
                        cx.notify();
                    }
                })
                .detach();
                // A successful edit can remove the focused field. Keep ⌘W and
                // ⌘, on the Settings action path, leaving dialogs to the kit.
                cx.on_focus_lost(window, |this, window, cx| {
                    if !window.has_active_dialog(cx) && !window.has_active_sheet(cx) {
                        this.focus.focus(window, cx);
                        window.defer(cx, |window, _| window.refresh());
                    }
                })
                .detach();
                cx.on_release(|this, cx| {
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
                SettingsWindow {
                    main: main.downgrade(),
                    home,
                    focus,
                    pane: Pane::Accounts,
                    accounts_scroll: ScrollHandle::new(),
                    reviewer: None,
                    cloud: None,
                    integrations: None,
                    remote: None,
                    #[cfg(target_os = "macos")]
                    computer: None,
                    panes_scroll: ScrollHandle::new(),
                }
            })
        });
        cx.spawn(async move |this, cx| {
            let opened = opening.await;
            this.update(cx, |this, cx| {
                this.settings.opening = false;
                match opened {
                    Ok((handle, view)) => {
                        this.settings.window = Some((handle, view.downgrade()));
                        show(handle, view.downgrade(), cx);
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
        scopes(self.signed_in(provider), &self.cloud.accounts[provider])
    }

    pub(crate) fn read_accounts(&mut self, refresh: bool, cx: &mut Context<Self>) {
        if self.settings.window.is_none() {
            return;
        }
        self.settings.confirming = None;
        match self.runs.service().defaults() {
            Ok(settings) => {
                self.settings.auto_resume = settings.auto_resume;
                self.settings.resume_error = None;
            }
            Err(error) => self.settings.resume_error = Some(format!("{error:#}").into()),
        }
        if refresh {
            self.runs.cloud().check_now();
            self.models.update(cx, |models, cx| models.reload(true, cx));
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
                this.settings.problem[provider] = result.err().map(|error| {
                    let why = match provider {
                        // Trying again may not be what helps, so say what does.
                        Provider::ChatGpt => sentence(&format!("{error:#}")),
                        Provider::Claude | Provider::Copilot => {
                            "Check the connection and try again.".into()
                        }
                    };
                    format!("Could not sign out of {}. {why}", provider.name()).into()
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
        let button = |device: bool, label: &'static str| {
            let main = cx.entity().downgrade();
            let id = if device { "code" } else { "sign-in" };
            Button::new(SharedString::from(format!("{id}-{}", provider.key())))
                .small()
                .h(px(26.))
                .min_w(px(68.))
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
                            if device {
                                app.start_sign_in(provider, SignInMethod::DeviceCode, cx);
                            } else {
                                app.add_account(provider, window, cx);
                            }
                        })
                        .ok();
                    })
                    .ok();
                })
        };
        h_flex()
            .gap(px(6.))
            .flex_none()
            .when(provider == Provider::ChatGpt, |buttons| {
                buttons.child(
                    button(true, "Use a device code")
                        .ghost()
                        .text_color(cx.theme().sidebar_foreground),
                )
            })
            .child(button(false, "Sign in").primary())
    }

    fn account(
        &self,
        provider: Provider,
        scope: Scope,
        first: bool,
        cx: &mut Context<Self>,
    ) -> Div {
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
        let usage = plan.render(
            v_flex()
                .gap(px(10.))
                .text_size(theme::SMALL)
                .line_height(px(17.)),
            cx,
        );
        let status = h_flex()
            .flex_none()
            .gap(px(7.))
            .child(theme::dot(cx.theme().success))
            .child(theme::note(cx).child(format!("Signed in · {}", scope.name())));
        let info = v_flex()
            .flex_1()
            .min_w_0()
            .gap(px(2.))
            .when(first, |info| info.child(provider_name(provider)))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_x(px(12.))
                    .line_height(px(18.))
                    .child(status)
                    .children(
                        label.map(|s| div().min_w_0().truncate().text_size(px(13.)).child(s)),
                    ),
            );
        let header = h_flex().gap_3().child(info);
        let row = v_flex().gap(px(12.)).when(!first, |row| {
            row.border_t_1().border_color(cx.theme().border).pt(px(14.))
        });
        if matches!(self.cloud.accounts[provider].sharing, Sharing::Unsure(_)) {
            return row
                .child(header)
                .child(usage)
                .child(theme::note(cx).child("Waiting for the server to confirm this sign-in."));
        }
        if scope == Scope::Server && self.signed_in(provider) {
            return row.child(header).child(usage).child(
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
        let busy = self.settings.signing_out[provider];
        let buttons = h_flex()
            .flex_none()
            .gap_2()
            .when(asking, |row| {
                row.child(
                    Button::new("cancel-sign-out")
                        .small()
                        .h(px(26.))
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
                    .h(px(26.))
                    .min_w(px(68.))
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
            );
        if asking {
            let question = theme::note(cx)
                .flex_1()
                .min_w_0()
                .child(format!("Sign out of {} {destination}?", provider.name()));
            row.child(header)
                .child(h_flex().gap_3().child(question).child(buttons))
                .child(usage)
        } else {
            row.child(header.child(buttons)).child(usage)
        }
    }

    fn provider_row(
        &self,
        provider: Provider,
        home: AnyWindowHandle,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut details = v_flex().flex_1().min_w_0().gap(px(12.));
        let scopes = self.scopes(provider);
        if scopes.is_empty() {
            // What a server gave this Mac has run out, and it does not answer
            // for more.
            let left = self.cloud.server.is_some()
                && self.cloud.accounts[provider].login.is_none()
                && self.runs.service().login(provider).is_kept();
            let about = match (provider, self.cloud.server.is_some()) {
                _ if self.cloud.accounts[provider].sharing == Sharing::Unsupported => {
                    "Sign in for runs on this Mac. Update your server to use this subscription in the cloud."
                }
                _ if left => {
                    "This Mac cannot use the sign-in on your server now. Check the server under \
                     Cloud, or sign in here."
                }
                (Provider::Claude, false) => {
                    "Approve access in your browser, then paste the code from Claude."
                }
                (Provider::Copilot, false) => {
                    "Enter a device code on GitHub to use your Copilot subscription."
                }
                (_, true) => "Sign in once for runs on this Mac and your server.",
                (Provider::ChatGpt, false) => {
                    "Sign in with ChatGPT to run tasks on this Mac and track usage."
                }
            };
            let info = v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(2.))
                .child(provider_name(provider))
                .child(
                    h_flex()
                        .gap(px(7.))
                        .line_height(px(18.))
                        .child(theme::dot(cx.theme().muted_foreground))
                        .child(theme::note(cx).child("Signed out")),
                );
            details = details
                .child(
                    h_flex()
                        .gap_2()
                        .child(info)
                        .child(self.sign_in_buttons(provider, home, cx)),
                )
                .child(theme::note(cx).line_height(px(18.)).child(about));
        }
        for (i, scope) in scopes.into_iter().enumerate() {
            details = details.child(self.account(provider, scope, i == 0, cx));
        }
        h_flex()
            .w_full()
            .items_start()
            .py(px(18.))
            .gap(px(14.))
            .child(provider_mark(provider, cx))
            .child(
                details.when_some(self.settings.problem[provider].clone(), |row, problem| {
                    row.child(theme::note(cx).text_color(cx.theme().danger).child(problem))
                }),
            )
    }

    fn set_auto_resume(&mut self, on: bool, cx: &mut Context<Self>) {
        let service = self.runs.service();
        let saved = service.defaults().and_then(|mut settings| {
            settings.auto_resume = on;
            service.set_defaults(&settings)
        });
        match saved {
            Ok(()) => {
                self.settings.auto_resume = on;
                self.settings.resume_error = None;
                self.runs.cloud().check_now();
            }
            Err(error) => {
                self.settings.resume_error = Some(format!("Couldn’t save. {error:#}").into())
            }
        }
        cx.notify();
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
        let label = "Resume runs when usage resets";
        let resume = h_flex()
            .items_start()
            .gap_4()
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(div().text_sm().font_medium().child(label))
                    .child(theme::note(cx).child(
                        "When ChatGPT or Claude Code gives a reset time, runs wait and continue automatically. Use Stop to cancel a wait.",
                    ))
                    .children(self.settings.resume_error.clone().map(|error| {
                        theme::note(cx).text_color(cx.theme().danger).child(error)
                    })),
            )
            .child(
                Switch::new("auto-resume")
                    .accessibility_label(label)
                    .checked(self.settings.auto_resume)
                    .disabled(self.settings.resume_error.is_some())
                    .on_change(cx.listener(|this, on: &bool, _, cx| this.set_auto_resume(*on, cx))),
            );
        let mut providers = v_flex()
            .w_full()
            .px(px(18.))
            .rounded(px(10.))
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().sidebar);
        for (index, provider) in Provider::ALL.into_iter().enumerate() {
            if index > 0 {
                providers = providers.child(div().h_px().bg(cx.theme().border));
            }
            providers = providers.child(self.provider_row(provider, home, cx));
        }
        settings::pane(
            "Accounts",
            "Each run uses the subscription for its selected model.",
            Some(refresh),
            cx,
        )
        .child(resume)
        .child(providers)
    }
}

fn provider_name(provider: Provider) -> Div {
    div()
        .text_size(px(15.))
        .line_height(px(20.))
        .font_semibold()
        .child(provider.name())
}

/// Small, single-ink marks. Only the status dot carries a color.
fn provider_mark(provider: Provider, cx: &App) -> Div {
    let mark: &[u8] = match provider {
        Provider::ChatGpt => {
            br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"
            xmlns:xlink="http://www.w3.org/1999/xlink" fill="none" stroke="black"
            stroke-width="1.7" stroke-linejoin="round" stroke-linecap="round">
                <path id="arm" d="M9.25 13.59V7.24l4.77-2.75a5.5 5.5 0 0 1 7.51 7.51"/>
                <use xlink:href="#arm" transform="rotate(60 12 12)"/>
                <use xlink:href="#arm" transform="rotate(120 12 12)"/>
                <use xlink:href="#arm" transform="rotate(180 12 12)"/>
                <use xlink:href="#arm" transform="rotate(240 12 12)"/>
                <use xlink:href="#arm" transform="rotate(300 12 12)"/>
        </svg>"##
        }
        Provider::Claude => {
            br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
            <polygon points="10.5,1.1 12,.6 12.6,8.9 16.4,1.8 17.8,2.5 14.6,9.7
                21.3,5.1 22.4,6.7 15.6,11.1 23.2,10.4 23.4,12.1 15.6,13.2
                22.3,16.6 21.4,18.4 14.4,14.6 18,21.7 16.3,22.5 12.9,15.3
                12.3,23.5 10.3,23.4 10.8,15 5.7,21.8 4.1,20.5 9.2,14.4
                1.6,17.1 1,15.3 8.9,12.7 .7,11 1,9.2 9,10.9
                2.7,5.7 3.9,4.2 9.9,9.6 6.5,2.8 7.9,2.1 10.9,9"/>
        </svg>"#
        }
        Provider::Copilot => {
            br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"
            fill="none" stroke="black" stroke-width="1.8" stroke-linecap="round">
                <path d="M3.5 8v9Q12 24.5 20.5 17V8M1.5 12v4m21-4v4M9 13v2.5m6-2.5v2.5"/>
                <path d="M12 5Q9 2 5 4Q2 6 4 10Q11 12 12 5Q15 2 19 4Q22 6 20 10Q13 12 12 5Z"/>
        </svg>"#
        }
    };
    theme::tile(cx)
        .size(px(40.))
        .rounded(px(9.))
        .bg(cx.theme().background)
        .child(
            svg()
                .data(mark)
                .size(px(23.))
                .text_color(cx.theme().foreground),
        )
}

impl SettingsWindow {
    fn show(&mut self, pane: Pane, window: &mut Window, cx: &mut Context<Self>) {
        if self.pane == pane {
            return;
        }
        let Some(main) = self.main.upgrade() else {
            return;
        };
        // Keep each form and its work alive, but only put the visible one in
        // the tab order. An input in the old pane must give up the keyboard.
        self.focus.focus(window, cx);
        let app = main.read(cx);
        match pane {
            Pane::Reviewer if self.reviewer.is_none() => {
                let service = app.runs.service().clone();
                let cloud = app.runs.cloud().clone();
                self.reviewer =
                    Some(cx.new(|cx| ReviewerSettings::new(service, cloud, window, cx)));
            }
            Pane::Cloud if self.cloud.is_none() => {
                let cloud = app.runs.cloud().clone();
                self.cloud = Some(cx.new(|cx| CloudSettings::new(cloud, window, cx).embedded()));
            }
            Pane::Integrations if self.integrations.is_none() => {
                let cloud = app.runs.cloud().clone();
                let service = app.runs.service().clone();
                let repos = app.repos.clone();
                let models = app.models.clone();
                let view =
                    cx.new(|cx| Integrations::new(service, cloud, repos, models, window, cx));
                cx.subscribe_in(&view, window, |this, _, _: &OpenCloud, window, cx| {
                    this.show(Pane::Cloud, window, cx);
                })
                .detach();
                self.integrations = Some(view);
            }
            Pane::Remote if self.remote.is_none() => {
                let service = app.runs.service().clone();
                self.remote = Some(cx.new(|cx| Remote::new(service, window, cx)));
            }
            #[cfg(target_os = "macos")]
            Pane::Computer if self.computer.is_none() => {
                let service = app.runs.service().clone();
                let main = self.main.clone();
                self.computer =
                    Some(cx.new(|cx| crate::computer::Computer::new(service, main, window, cx)));
            }
            _ => {}
        }
        self.pane = pane;
        cx.notify();
    }

    fn sidebar(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let item = |pane, id: &'static str, label: &'static str, icon: IconName| {
            let selected = self.pane == pane;
            let color = if selected {
                theme.sidebar_accent_foreground
            } else {
                theme.muted_foreground
            };
            SidebarMenuItem::new(label)
                .id(id)
                .icon(Icon::new(icon).size(px(17.)).text_color(color))
                .min_h(px(34.))
                .px(px(11.))
                .gap_x(px(10.))
                .rounded(theme.radius_lg)
                .active(selected)
                .on_click(cx.listener(move |this, _, window, cx| this.show(pane, window, cx)))
        };
        let nav = SidebarMenu::new()
            .gap(px(4.))
            .child(item(
                Pane::Accounts,
                "settings-accounts",
                "Accounts",
                IconName::CircleUser,
            ))
            .child(item(
                Pane::Reviewer,
                "settings-reviewer",
                "Reviewer",
                IconName::ShieldCheck,
            ))
            .child(item(
                Pane::Cloud,
                "settings-cloud",
                "Cloud",
                IconName::Cloud,
            ))
            .child(item(
                Pane::Integrations,
                "settings-integrations",
                "Integrations",
                IconName::Plug,
            ))
            .child(item(
                Pane::Remote,
                "settings-remote",
                "Remote",
                IconName::Smartphone,
            ));
        #[cfg(target_os = "macos")]
        let nav = nav.child(item(
            Pane::Computer,
            "settings-computer",
            "Computer Use",
            IconName::Monitor,
        ));
        let nav = nav.child(item(
            Pane::Panes,
            "settings-side-by-side",
            "Panes",
            IconName::Columns2,
        ));
        v_flex()
            .id("settings-sidebar")
            .flex_none()
            .w(px(184.))
            .bg(theme.sidebar)
            .text_color(theme.sidebar_foreground)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .child(
                TitleBar::new()
                    .window_controls(false)
                    .h(theme::BAR)
                    .pl(px(90.))
                    .border_b_0()
                    .bg(theme.sidebar)
                    .child(div().text_sm().font_semibold().child("Settings")),
            )
            .child(div().pt(px(9.)).px(px(10.)).child(SidebarItem::render(
                nav,
                "settings-panes",
                window,
                cx,
            )))
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let area = div().flex_1().min_h_0().overflow_hidden();
        let content =
            match self.pane {
                Pane::Accounts => {
                    let parts = self
                        .main
                        .update(cx, |app, cx| app.subscriptions(self.home, cx))
                        .ok();
                    area.children(parts.map(|parts| {
                        settings::scroll("settings-scroll", &self.accounts_scroll, parts)
                    }))
                }
                Pane::Reviewer => area.children(self.reviewer.clone()),
                Pane::Cloud => area.children(self.cloud.clone()),
                Pane::Integrations => area.children(self.integrations.clone()),
                Pane::Remote => area.children(self.remote.clone()),
                #[cfg(target_os = "macos")]
                Pane::Computer => area.children(self.computer.clone()),
                Pane::Panes => {
                    let parts = self
                        .main
                        .update(cx, |app, cx| app.render_panes_settings(cx))
                        .ok();
                    area.children(parts.map(|parts| {
                        settings::scroll("settings-panes-scroll", &self.panes_scroll, parts)
                    }))
                }
            };
        h_flex()
            .size_full()
            .items_stretch()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .key_context("Settings")
            .track_focus(&self.focus)
            .on_action(|_: &CloseSettings, window, _| window.remove_window())
            .on_action(|_: &OpenSettings, window, _| window.activate_window())
            .child(self.sidebar(window, cx))
            .child(
                v_flex()
                    .id("settings-detail")
                    .flex_1()
                    .min_w_0()
                    .child(
                        TitleBar::new()
                            .h(theme::BAR)
                            .border_b_0()
                            .bg(cx.theme().background),
                    )
                    .child(content),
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
        assert!(scopes(false, &account).is_empty());
        assert_eq!(scopes(true, &account), [Mac]);
        account.login = Some(LoginStatus {
            signed_in: true,
            account_id: None,
        });
        assert_eq!(scopes(false, &account), [Server]);
        assert_eq!(scopes(true, &account), [Shared]);
        account.sharing = Sharing::Other;
        assert_eq!(scopes(true, &account), [Mac, Server]);
        account.sharing = Sharing::Kept("different account".into());
        assert_eq!(scopes(true, &account), [Mac, Server]);
    }
}
