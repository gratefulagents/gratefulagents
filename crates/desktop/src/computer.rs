//! A local message can offer reviewer-led access or share a narrower scope.

use std::sync::Arc;

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Selectable as _, Sizable as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::Provider;
use runner_core::picture::Message;
use service::{ComputerUse, Service};

use crate::app::{App as Main, at_work};
use crate::runs::{Place, RunId};
use crate::{mac_window, settings, theme};

/// Also read by approval cards in open conversations.
pub(crate) struct Limit(pub ComputerUse);
impl Global for Limit {}

pub(crate) struct Computer {
    service: Service,
    main: WeakEntity<Main>,
    permissions: mac_window::Permissions,
    testing: bool,
    note: Option<SharedString>,
    error: Option<SharedString>,
    scroll: ScrollHandle,
}

impl Computer {
    pub fn new(
        service: Service,
        main: WeakEntity<Main>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.permissions = mac_window::permissions();
                cx.notify();
            }
        })
        .detach();
        Self {
            service,
            main,
            permissions: mac_window::permissions(),
            testing: false,
            note: None,
            error: None,
            scroll: ScrollHandle::new(),
        }
    }

    fn save(&mut self, limit: ComputerUse, cx: &mut Context<Self>) {
        self.note = None;
        // Stop immediately even if the disk is full and saving fails.
        mac_window::restrict(limit);
        self.error = self
            .service
            .set_computer_use(limit)
            .err()
            .map(|e| format!("Couldn’t save Computer Use: {e}").into());
        if self.error.is_none() {
            cx.set_global(Limit(limit));
            self.main
                .update(cx, |main, cx| {
                    main.share = None;
                    cx.notify();
                })
                .ok();
            cx.refresh_windows();
        }
        cx.notify();
    }

    fn test(&mut self, desktop: bool, cx: &mut Context<Self>) {
        self.testing = true;
        self.note = None;
        self.error = None;
        cx.notify();
        let worked = tokio::spawn(mac_window::test(self.service.clone(), desktop));
        cx.spawn(async move |this, cx| {
            let result = worked.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                this.testing = false;
                this.permissions = mac_window::permissions();
                match result {
                    Ok(true) => {
                        this.note = Some("Capture worked. The test image was discarded.".into())
                    }
                    Ok(false) => this.note = Some("Test canceled. Nothing was shared.".into()),
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

impl Render for Computer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let limit = cx.global::<Limit>().0;
        let supported = mac_window::available();
        let enabled = supported && limit.enabled;
        let theme = cx.theme();
        let enable = Switch::new("computer-on")
            .checked(enabled)
            .disabled(!supported)
            .accessibility_label("Enable Computer Use")
            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                this.save(
                    ComputerUse {
                        enabled: *on,
                        automatic: *on && limit.automatic,
                        ..limit
                    },
                    cx,
                );
            }));
        let control = Switch::new("computer-control")
            .checked(limit.control)
            .disabled(!enabled)
            .accessibility_label("Offer control when sharing")
            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                this.save(
                    ComputerUse {
                        control: *on,
                        ..limit
                    },
                    cx,
                );
            }));
        let desktop = Switch::new("computer-desktop")
            .checked(limit.desktop)
            .disabled(!enabled)
            .accessibility_label("Desktop sharing")
            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                this.save(
                    ComputerUse {
                        desktop: *on,
                        automatic: *on && limit.automatic,
                        ..limit
                    },
                    cx,
                );
            }));
        let automatic = Switch::new("computer-automatic")
            .checked(limit.automatic)
            .disabled(!enabled)
            .accessibility_label("Automatic desktop access")
            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                this.save(
                    ComputerUse {
                        desktop: *on || limit.desktop,
                        automatic: *on,
                        ..limit
                    },
                    cx,
                );
            }));
        let mode = if limit.automatic && limit.control {
            "The reviewer decides whether to allow clicks, typing, shortcuts and opening apps. It asks you when needed."
        } else if limit.control {
            "You choose each time. Clicks, scrolling and typing still go through review."
        } else {
            "Guide only. The agent can look and point, but can’t click, scroll or type."
        };
        // What came of it is said beside the button.
        let tested =
            self.note.clone().unwrap_or_else(|| match limit.desktop {
                true => "Captures the main display once and discards it. Nothing goes to a model."
                    .into(),
                false => "Captures one image on this Mac and discards it. Nothing goes to a model."
                    .into(),
            });
        let test = Button::new("computer-test")
            .small()
            .outline()
            .disabled(!enabled || self.testing || (limit.desktop && !self.permissions.recording))
            .label(match (self.testing, limit.desktop) {
                (true, _) => "Testing…",
                (_, true) => "Test desktop",
                (_, false) => "Test window…",
            })
            .on_click(cx.listener(move |this, _, _, cx| this.test(limit.desktop, cx)));
        let row = |name: &'static str, about: SharedString, end: AnyElement| {
            settings::row()
                .gap(px(16.))
                .child(settings::words(name, about, cx))
                .child(div().flex_none().child(end))
        };
        let access = [
            row(
                "Enable Computer Use",
                "Turn off to stop sharing and remove these tools from local runs.".into(),
                enable.small().into_any_element(),
            ),
            row(
                "Desktop sharing",
                "Make all displays available in Share Screen. Turning this off also stops automatic access.".into(),
                desktop.small().into_any_element(),
            ),
            row(
                "Automatic desktop access",
                "Just ask in a chat on This Mac. After review, the app can send images from any display to your model for that turn, without asking you to pick a window.".into(),
                automatic.small().into_any_element(),
            ),
            row(
                "Offer control when sharing",
                mode.into(),
                control.small().into_any_element(),
            ),
            row("Test capture", tested, test.into_any_element()),
        ];
        // Without it the desktop that was turned on can't be shared.
        let missing = enabled && limit.desktop && !self.permissions.recording;
        let state = |allowed: bool, color: Hsla, otherwise: &'static str| {
            let (color, said) = match allowed {
                true => (theme.success, "Allowed"),
                false => (color, otherwise),
            };
            h_flex()
                .flex_none()
                .gap(px(8.))
                .child(theme::dot(color))
                .child(theme::note(cx).child(said))
        };
        let quiet = theme.muted_foreground;
        let recorded = match missing {
            _ if !supported => state(false, quiet, "Unavailable"),
            true => state(false, theme.warning, "Not allowed yet"),
            false => state(self.permissions.recording, quiet, "One window only"),
        };
        let allow = missing.then(|| {
            Button::new("computer-recording")
                .small()
                .outline()
                .label("Set up…")
                .accessibility_label("Set up Screen Recording")
                .on_click(cx.listener(|this, _, _, cx| {
                    if !mac_window::request_recording() {
                        cx.open_url("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture");
                    }
                    this.permissions = mac_window::permissions();
                    cx.notify();
                }))
        });
        let recording = row(
            "Screen Recording",
            match missing {
                true => "Allow gratefulagents under Screen & System Audio Recording, then quit and reopen it. No audio is recorded.",
                false => "Needed for desktop sharing, not for one window. No audio is recorded.",
            }
            .into(),
            h_flex().gap(px(12.)).child(recorded).children(allow).into_any_element(),
        );
        let open = Button::new("computer-accessibility")
            .small()
            .outline()
            .label("System Settings…")
            .accessibility_label("Open Accessibility in System Settings")
            .on_click(|_, _, cx| {
                cx.open_url(
                    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
                );
            });
        let accessibility = row(
            "Accessibility",
            "Needed for control, not for guidance.".into(),
            h_flex()
                .gap(px(12.))
                .child(state(self.permissions.accessibility, quiet, "Not allowed"))
                .child(open)
                .into_any_element(),
        );
        let key = || Kbd::label("Esc").outline();
        let stop = row(
            "Stop sharing",
            match self.permissions.listening {
                true => "Press Esc twice within a second, or click Stop on the floating bar.",
                false => "Press Esc twice within a second while gratefulagents is active. In another app, use Stop on the floating bar.",
            }
            .into(),
            h_flex().gap(px(4.)).child(key()).child(key()).into_any_element(),
        );
        let about = if supported && limit.automatic {
            "Ask in chat, or choose Share Screen → One window to limit what the agent sees."
        } else if supported {
            "Use Share Screen beside your message on This Mac. Share one window or your desktop for one turn."
        } else {
            "Computer Use needs macOS 15.2 or later."
        };
        let error = self.error.clone().map(|error| {
            let close = cx.listener(|this, _, _, cx| {
                this.error = None;
                cx.notify();
            });
            theme::problem("computer-problem", error, close, cx)
        });
        let parts = settings::pane("Computer Use", about, None, cx)
            .children(error)
            .child(settings::rows(access, cx))
            .child(
                settings::section("Mac permissions and safety", "", None, cx)
                    .child(settings::rows([recording, accessibility, stop], cx)),
            );
        settings::scroll("computer-scroll", &self.scroll, parts)
    }
}

/// Only for the current composer, never a saved draft or a queued turn.
pub(crate) enum Share {
    Choose {
        desktop: bool,
        control: bool,
    },
    Picking {
        desktop: bool,
        control: bool,
        id: tokio::task::Id,
    },
    Selected(Arc<mac_window::Window>, Message),
}

/// One of two choices for the next message.
fn option(id: &'static str, label: &'static str, chosen: bool, cx: &App) -> Button {
    let theme = cx.theme();
    Button::new(id)
        .ghost()
        .xsmall()
        .px(px(6.))
        .rounded(theme.radius - px(2.))
        .selected(chosen)
        .when(!chosen, |this| this.text_color(theme.muted_foreground))
        .label(label)
}

/// Two such choices, one of which is in use, in one frame.
fn either(one: Button, other: Button, cx: &App) -> Div {
    let theme = cx.theme();
    h_flex()
        .flex_none()
        .p(px(1.))
        .gap(px(1.))
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .child(one)
        .child(other)
}

impl Main {
    pub(crate) fn automatic_desktop(&self, cx: &App) -> bool {
        cx.global::<Limit>().0.check_automatic(false).is_ok() && self.cannot_share(cx).is_none()
    }

    fn cannot_share(&self, cx: &App) -> Option<&'static str> {
        if !mac_window::available() {
            Some("Computer Use needs macOS 15.2 or later.")
        } else if !cx.global::<Limit>().0.enabled {
            Some("Enable Computer Use in Settings first.")
        } else if !matches!(self.selection(cx), Some((Place::Here, _))) {
            Some("Choose This Mac to share.")
        } else if self.shown_run(cx).is_some_and(|run| run.coordinator) {
            Some("The project conversation can’t use your screen.")
        } else if self.blind_model(cx).is_some() {
            Some("Choose a model that can see images.")
        } else if self.shown_run(cx).is_some_and(at_work) {
            Some("Wait for this turn to finish before sharing.")
        } else if self.shown.is_none() && self.copies.chosen().is_some() {
            Some("Start the run in its separate copy first, then share.")
        } else if self.shown.is_none() && self.next_project(cx).is_some() {
            Some("Start the run in its project first, then share.")
        } else if self.shown.is_none() && (self.folders.is_cloning() || self.copies.is_making()) {
            Some("Wait for the folder to be ready.")
        } else {
            None
        }
    }

    pub(crate) fn share_button(&self, compact: bool, cx: &Context<Self>) -> Option<Button> {
        if !matches!(self.selection(cx), Some((Place::Here, _)))
            || self.shown_run(cx).is_some_and(|run| run.coordinator)
        {
            return None;
        }
        let open = self.share.is_some();
        let why = self.cannot_share(cx).filter(|_| !open);
        Some(
            Button::new("share-window")
                .small()
                .ghost()
                .icon(theme::icon(Extra::Monitor, cx).small())
                // As quiet as what is beside it until it is in use.
                .when(open && !compact, |button| button.label("Share Screen"))
                .accessibility_label("Share Screen")
                .selected(open)
                .tooltip(why.unwrap_or("Share one window or your desktop with your next message"))
                .disabled(why.is_some())
                .on_click(cx.listener(|this, _, window, cx| {
                    this.share = this.share.is_none().then_some(Share::Choose {
                        desktop: cx.global::<Limit>().0.desktop,
                        control: false,
                    });
                    this.composer
                        .update(cx, |composer, cx| composer.focus(window, cx));
                    cx.notify();
                })),
        )
    }

    pub(crate) fn share_options(&self, cx: &Context<Self>) -> Option<Div> {
        let share = self.share.as_ref()?;
        let (_, model) = self.selection(cx)?;
        let provider = Provider::for_model(model).name();
        let (desktop, control) = match share {
            Share::Choose { desktop, control }
            | Share::Picking {
                desktop, control, ..
            } => (*desktop, *control),
            Share::Selected(..) => return None,
        };
        let limit = cx.global::<Limit>().0;
        let picking = matches!(share, Share::Picking { .. });
        let info = match (self.cannot_share(cx), picking) {
            (Some(why), _) => why.to_owned(),
            (_, true) if desktop => "Starting desktop sharing…".into(),
            (_, true) => "Choose a window in the Mac picker. Cancel to keep your draft.".into(),
            _ if desktop => format!(
                "Send shares app windows on all displays with {provider} for this turn, including windows behind gratefulagents. Hide private information first."
            ),
            _ => format!(
                "Send opens the Mac picker. {provider} sees one window for this turn. Hide private details first."
            ),
        };
        let close = Button::new("window-cancel")
            .xsmall()
            .ghost()
            .icon(theme::icon(IconName::Close, cx))
            .accessibility_label("Cancel sharing")
            .tooltip("Cancel sharing")
            .on_click(cx.listener(|this, _, _, cx| {
                this.share = None;
                cx.notify();
            }));
        let scope = |id: &'static str, label: &'static str, screen: bool| {
            option(id, label, screen == desktop, cx)
                .disabled(picking)
                .on_click(cx.listener(move |this, _, window, cx| {
                    if screen && !limit.desktop {
                        this.computer_settings(window, cx);
                    } else if desktop != screen {
                        // Consent to control a window never carries over to the desktop.
                        this.share = Some(Share::Choose {
                            desktop: screen,
                            control: false,
                        });
                        cx.notify();
                    }
                }))
        };
        let scopes = either(
            scope("one-window", "One window", false),
            scope(
                "desktop-share",
                if limit.desktop {
                    "Desktop"
                } else {
                    "Set up Desktop…"
                },
                true,
            ),
            cx,
        );
        // The one that is not in use switches to itself.
        let mode = |label: &'static str, controls: bool| {
            if controls == control {
                return option("window-mode-now", label, true, cx)
                    .accessibility_label(format!("{label}, in use"));
            }
            option("window-mode", label, false, cx).on_click(cx.listener(move |this, _, _, cx| {
                this.share = Some(Share::Choose {
                    desktop,
                    control: controls,
                });
                cx.notify();
            }))
        };
        let allowed = if control {
            "Control after review"
        } else {
            "Guide only"
        };
        let modes = match limit.control && !picking {
            true => either(mode("Guide only", false), mode("Allow control", true), cx),
            false => theme::note(cx).px_1().child(allowed),
        };
        let choice = h_flex()
            .w_full()
            .flex_wrap()
            .gap_2()
            .child(scopes)
            .child(modes)
            .child(div().flex_1())
            .child(close);
        let info = match control && !picking {
            true => format!("{allowed}. {info}"),
            false => info,
        };
        Some(
            v_flex()
                // From edge to edge of the box, its words in line with those
                // of the message.
                .mx(px(-8.))
                .pl(px(18.))
                .pr(px(8.))
                .pt(px(2.))
                .pb(px(8.))
                .gap(px(6.))
                .border_b_1()
                .border_color(cx.theme().border)
                .child(choice)
                .child(theme::note(cx).line_height(px(17.)).child(info)),
        )
    }

    /// The message stays editable while the picker is open. Recheck the
    /// recipient, folder and exact draft before the first capture.
    pub(crate) fn window_ready(
        &mut self,
        message: &Message,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(why) = self.cannot_share(cx) {
            self.share = None;
            self.error = Some(why.into());
            cx.notify();
            return false;
        }
        let (desktop, control) = match &self.share {
            Some(Share::Choose { desktop, control }) => (*desktop, *control),
            Some(Share::Selected(_, original)) if original == message => return true,
            Some(Share::Selected(..)) => {
                self.share = None;
                self.error = Some("Your message changed. Choose Share Screen again.".into());
                cx.notify();
                return false;
            }
            _ => return false,
        };
        let model = self.selection(cx).unwrap().1.to_owned();
        let folder = self.folder.clone();
        let original = message.clone();
        let pick = tokio::spawn(mac_window::pick(
            self.runs.service().clone(),
            desktop,
            control,
        ));
        let id = pick.id();
        self.share = Some(Share::Picking {
            desktop,
            control,
            id,
        });
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = pick.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                if !matches!(this.share, Some(Share::Picking { id: current, .. }) if current == id)
                {
                    return;
                }
                this.share = None;
                let Some(Some(picked)) = this.done(result, cx) else {
                    return;
                };
                if this.selection(cx) != Some((Place::Here, &model)) || this.folder != folder {
                    this.error =
                        Some("The model or folder changed. Choose Share Screen again.".into());
                    return;
                }
                this.share = Some(Share::Selected(picked, original));
                this.send(window, cx);
                // A draft can become empty or stop being sendable mid-pick.
                this.share = None;
            })
            .ok();
        })
        .detach();
        false
    }

    pub(crate) fn send_window(
        &mut self,
        message: Message,
        cx: &mut Context<Self>,
    ) -> tokio::task::JoinHandle<anyhow::Result<Option<RunId>>> {
        let share = self.share.take();
        let model = self.selection(cx).unwrap().1.to_owned();
        let run = self.shown.as_ref().map(|shown| {
            shown.update(cx, |shown, cx| shown.sent(cx));
            shown.read(cx).run.id.clone()
        });
        let new = run.is_none();
        let folder = self.folder.clone().filter(|_| new);
        let service = self.runs.service().clone();
        tokio::spawn(async move {
            let id = match share {
                Some(Share::Selected(window, _)) => {
                    window.send(service, run, folder, model, message).await?
                }
                None => {
                    let (id, session) = service
                        .start_desktop_turn(run, folder, model, message)
                        .await?;
                    if let Some(session) = session {
                        tokio::spawn(mac_window::automatic(service, session));
                    }
                    id
                }
                _ => unreachable!(),
            };
            Ok(new.then_some(RunId {
                place: Place::Here,
                id,
            }))
        })
    }
}
