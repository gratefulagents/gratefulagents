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
use crate::slack::{Integrations, OpenCloud, OpenSlack};
use crate::theme;

gpui_kit::actions!([OpenSettings, CloseSettings]);

#[derive(Default)]
pub(crate) struct Settings {
    window: Option<(AnyWindowHandle, WeakEntity<SettingsWindow>)>,
    home: Option<AnyWindowHandle>,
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

    /// Where the sign-in is, in the middle of a sentence.
    fn told(self) -> &'static str {
        match self {
            Self::Mac => "on this Mac",
            Self::Shared => "on this Mac and the server",
            Self::Server => "on the server",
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
    /// The main window handle that opened Settings, if any.
    pub(crate) fn settings_home(&self) -> Option<AnyWindowHandle> {
        self.settings.home
    }

    pub(crate) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_at(None, None, window, cx);
    }

    /// What is set up of a project's own Slack there, or the way to do that.
    pub(crate) fn slack_settings(
        &mut self,
        action: OpenSlack,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings_at(Some(Pane::Integrations), Some(action), window, cx);
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn computer_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_at(Some(Pane::Computer), None, window, cx);
    }

    fn settings_at(
        &mut self,
        pane: Option<Pane>,
        slack: Option<OpenSlack>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings.opening {
            return;
        }
        // Selecting a pane reads the main view, after this update has finished.
        let show =
            move |handle: AnyWindowHandle, settings: WeakEntity<SettingsWindow>, cx: &mut App| {
                if let Some(pane) = pane {
                    let slack = slack.clone();
                    cx.defer(move |cx| {
                        handle
                            .update(cx, |_, window, cx| {
                                settings
                                    .update(cx, |settings, cx| {
                                        settings.show(pane, window, cx);
                                        settings.show_slack(slack, window, cx);
                                    })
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
        self.settings.home = Some(home);
        let main = cx.entity();
        let mut options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(840.), px(610.)), cx)),
            window_min_size: Some(size(px(675.), px(455.))),
            ..TitleBar::window_options()
        };
        if let Some(titlebar) = &mut options.titlebar {
            titlebar.traffic_light_position = Some(theme::BUTTONS);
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
                            app.settings.home = None;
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
            .gap(px(4.))
            .flex_none()
            .when(provider == Provider::ChatGpt, |buttons| {
                buttons.child(button(true, "Use a device code").ghost())
            })
            .child(button(false, "Sign in").outline())
    }

    /// One sign-in: where it is and whose, and how much of its plan is used.
    fn account(
        &self,
        provider: Provider,
        scope: Scope,
        first: bool,
        wide: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = cx.theme();
        let label = match scope {
            Scope::Mac => self.settings.labels[provider].clone(),
            _ => self.cloud.accounts[provider]
                .login
                .as_ref()
                .and_then(|login| login.account_id.as_deref())
                .and_then(account_label)
                .map(Into::into),
        };
        let destination = scope.told();
        let asking = self.settings.confirming == Some((provider, scope));
        let busy = self.settings.signing_out[provider];
        let status = match label {
            _ if asking => format!("Sign out of {} {destination}?", provider.name()),
            Some(label) => match label.strip_prefix("Account ") {
                Some(id) => format!("Signed in {destination} with account {id}"),
                None => format!("Signed in {destination} as {label}"),
            },
            None => format!("Signed in {destination}"),
        };
        let status = theme::note(cx)
            .line_height(px(17.))
            .when(asking, |note| note.text_color(theme.foreground))
            .child(status);
        // What keeps them from signing out here, if anything does.
        let wait = if matches!(self.cloud.accounts[provider].sharing, Sharing::Unsure(_)) {
            Some("Waiting for the server to confirm this sign-in.")
        } else if scope == Scope::Server && self.signed_in(provider) {
            Some("Sign out on this Mac first or choose an account in Cloud settings.")
        } else {
            None
        };
        let cancel = Button::new("cancel-sign-out")
            .small()
            .ghost()
            .label("Cancel")
            .on_click(cx.listener(|this, _, _, cx| {
                this.settings.confirming = None;
                cx.notify();
            }));
        let id = format!("sign-out-{}-{:?}", provider.key(), scope.place());
        let sign_out = Button::new(SharedString::from(id))
            .small()
            .map(|button| match asking {
                true => button.danger(),
                false => button.ghost().text_color(theme.muted_foreground),
            })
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
            }));
        let plan = self.plans.summary(scope.place(), provider);
        v_flex()
            .gap(px(10.))
            .child(
                heading(provider, first, status, cx).when(wait.is_none(), |heading| {
                    heading.child(
                        h_flex()
                            .flex_none()
                            .gap(px(4.))
                            .when(asking, |row| row.child(cancel))
                            .child(sign_out),
                    )
                }),
            )
            .child(indented(plan.render(wide, cx)))
            .children(wait.map(|wait| indented(theme::note(cx).child(wait))))
    }

    fn provider_row(
        &self,
        provider: Provider,
        home: AnyWindowHandle,
        wide: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let scopes = self.scopes(provider);
        let mut row = v_flex().w_full().px(px(14.)).py(px(16.)).gap(px(16.));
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
            let about = theme::note(cx).line_height(px(17.)).child(about);
            row = row.child(
                heading(provider, true, about, cx).child(self.sign_in_buttons(provider, home, cx)),
            );
        }
        for (at, scope) in scopes.into_iter().enumerate() {
            row = row.child(self.account(provider, scope, at == 0, wide, cx));
        }
        row.children(self.settings.problem[provider].clone().map(|problem| {
            let problem = theme::note(cx).line_height(px(17.)).child(problem);
            indented(problem.text_color(cx.theme().danger))
        }))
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

    /// Whether a run that hit a limit goes on by itself.
    fn resume_row(&self, cx: &mut Context<Self>) -> Div {
        let label = "Resume runs when usage resets";
        let error = self.settings.resume_error.clone();
        let broken = error.is_some();
        let about = "When ChatGPT or Claude Code gives a reset time, runs wait and continue \
                     automatically. Use Stop to cancel a wait.";
        settings::row()
            .child(
                settings::words(label, about, cx).children(error.map(|error| {
                    theme::note(cx)
                        .line_height(px(17.))
                        .text_color(cx.theme().danger)
                        .child(error)
                })),
            )
            .child(
                Switch::new("auto-resume")
                    .small()
                    .accessibility_label(label)
                    .checked(self.settings.auto_resume)
                    .disabled(broken)
                    .on_change(cx.listener(|this, on: &bool, _, cx| this.set_auto_resume(*on, cx))),
            )
    }

    /// `wide` is whether the bars have room for what is said beside them.
    fn subscriptions(&self, home: AnyWindowHandle, wide: bool, cx: &mut Context<Self>) -> Div {
        let plans: Vec<_> = Provider::ALL
            .into_iter()
            .flat_map(|p| {
                let scopes = self.scopes(p).into_iter();
                scopes.map(move |scope| self.plans.summary(scope.place(), p))
            })
            .collect();
        let reading = plans.iter().any(|plan| plan.reading);
        let timed = plans.iter().any(|plan| plan.timed());
        let refresh = Button::new("refresh-usage")
            .small()
            .ghost()
            // As dim as its label while it is disabled.
            .icon(Icon::new(IconName::RefreshCw).xsmall())
            .label(if reading { "Checking…" } else { "Refresh" })
            .accessibility_label("Refresh subscription usage")
            .disabled(reading)
            .on_click(cx.listener(|this, _, _, cx| this.read_accounts(true, cx)));
        let providers = Provider::ALL.map(|p| self.provider_row(p, home, wide, cx));
        let resume = self.resume_row(cx);
        settings::pane(
            "Accounts",
            "A run uses the plan that its model belongs to.",
            Some(refresh),
            cx,
        )
        .gap(px(20.))
        .child(settings::rows(providers, cx))
        .when(timed, |page| {
            page.child(
                theme::note(cx)
                    .mt(px(-8.))
                    .child("The mark under a bar shows how much of its time has passed."),
            )
        })
        .child(settings::rows([resume], cx))
    }
}

/// A provider's mark and name, and how its sign-in is. Under the first of two
/// sign-ins the other one has no name of its own.
fn heading(provider: Provider, first: bool, status: Div, cx: &App) -> Div {
    let mark = mark(provider)
        .size(px(16.))
        .text_color(cx.theme().foreground);
    let name = div()
        .text_size(px(15.))
        .line_height(px(22.))
        .font_semibold()
        .child(provider.name());
    h_flex()
        .gap(px(10.))
        .child(settings::lane(div().when(first, |lane| lane.child(mark))).h(px(22.)))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .when(first, |words| words.child(name))
                .child(status),
        )
}

/// Level with the text beside a mark.
fn indented(part: Div) -> Div {
    div().pl(px(26.)).child(part)
}

/// Small, single-ink marks.
pub(crate) fn mark(provider: Provider) -> Icon {
    Icon::default().data(match provider {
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
    })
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
                self.cloud = Some(cx.new(|cx| CloudSettings::new(cloud, window, cx)));
            }
            Pane::Integrations if self.integrations.is_none() => {
                let cloud = app.runs.cloud().clone();
                let service = app.runs.service().clone();
                let repos = app.repos.clone();
                let models = app.models.clone();
                let main = self.main.clone();
                let view =
                    cx.new(|cx| Integrations::new(main, service, cloud, repos, models, window, cx));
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

    fn show_slack(&self, slack: Option<OpenSlack>, window: &mut Window, cx: &mut Context<Self>) {
        if let (Some(action), Some(view)) = (slack, &self.integrations) {
            view.update(cx, |view, cx| view.show_project(action, window, cx));
        }
    }

    /// The panes, in rows like those of the list in the main window.
    fn sidebar(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let panes = [
            (Pane::Accounts, "Accounts", IconName::CircleUser),
            (Pane::Reviewer, "Reviewer", IconName::ShieldCheck),
            (Pane::Cloud, "Cloud", IconName::Cloud),
            (Pane::Integrations, "Integrations", IconName::Plug),
            (Pane::Remote, "Remote", IconName::Smartphone),
            #[cfg(target_os = "macos")]
            (Pane::Computer, "Computer Use", IconName::Monitor),
            (Pane::Panes, "Panes", IconName::Columns2),
        ];
        let rows = panes.map(|(pane, name, icon)| {
            let here = self.pane == pane;
            let theme = cx.theme();
            // Colors of their own, as in the main window's list: with the
            // kit's, the one just left stays bright until it is drawn again.
            let (text, mark) = match here {
                true => (
                    theme.sidebar_accent_foreground,
                    theme.sidebar_accent_foreground,
                ),
                false => (theme.sidebar_foreground, theme.muted_foreground),
            };
            SidebarMenuItem::new(name)
                .id(SharedString::from(format!("settings-{name}")))
                .icon(Icon::new(icon).small().text_color(mark))
                .active(here)
                .label_style(StyleRefinement::default().font_normal().text_color(text))
                .on_click(cx.listener(move |this, _, window, cx| this.show(pane, window, cx)))
        });
        let list = SidebarMenu::new().gap(px(1.)).children(rows);
        let list = SidebarItem::render(list, "settings-panes", window, cx).into_any_element();
        let theme = cx.theme();
        v_flex()
            .id("settings-sidebar")
            .flex_none()
            .w(px(184.))
            .px(rems(0.75))
            .bg(theme.sidebar)
            .text_color(theme.sidebar_foreground)
            .child(
                // Where the window's own buttons are, and where it is dragged.
                TitleBar::new()
                    .window_controls(false)
                    .h(theme::TOP + theme::BAR)
                    .mx(rems(-0.75))
                    .border_b_0()
                    .bg(theme.sidebar),
            )
            .child(list)
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let area = div().flex_1().min_h_0().overflow_hidden();
        let content =
            match self.pane {
                Pane::Accounts => {
                    let wide = window.viewport_size().width >= px(800.);
                    let parts = self
                        .main
                        .update(cx, |app, cx| app.subscriptions(self.home, wide, cx))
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
            .bg(cx.theme().sidebar)
            .text_color(cx.theme().foreground)
            .key_context("Settings")
            .track_focus(&self.focus)
            .on_action(|_: &CloseSettings, window, _| window.remove_window())
            .on_action(|_: &OpenSettings, window, _| window.activate_window())
            .child(self.sidebar(window, cx))
            .child(
                theme::sheet(cx)
                    .id("settings-detail")
                    .ml_0()
                    .child(
                        TitleBar::new()
                            .h(theme::BAR)
                            .border_b_0()
                            .bg(transparent_black()),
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
