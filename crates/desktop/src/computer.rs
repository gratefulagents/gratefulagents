//! Computer Use is local to this Mac. Settings limit what the user can
//! offer; only the system picker can grant access to an actual window.

use std::sync::Arc;

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _, h_flex, v_flex,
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

    fn test(&mut self, cx: &mut Context<Self>) {
        self.testing = true;
        self.note = None;
        self.error = None;
        cx.notify();
        let worked = tokio::spawn(mac_window::test(self.service.clone()));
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
        let row = |title: &'static str, about: &'static str| {
            h_flex().gap_4().px(px(14.)).py(px(11.)).child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(3.))
                    .child(div().text_sm().font_medium().child(title))
                    .child(theme::note(cx).line_height(px(17.)).child(about)),
            )
        };
        let enable = Switch::new("computer-on")
            .checked(enabled)
            .disabled(!supported)
            .accessibility_label("Enable Computer Use")
            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                this.save(
                    ComputerUse {
                        enabled: *on,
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
        let mode = if limit.control {
            "You choose each time. Clicks, scrolling and typing still go through review."
        } else {
            "Guide only. The agent can look and point, but can’t click, scroll or type."
        };
        let access = settings::boxed(cx)
            .child(
                row(
                    "Enable Computer Use",
                    "Turning this off stops sharing and removes window tools from local runs.",
                )
                .child(enable),
            )
            .child(
                row("Offer control when sharing", mode)
                    .border_t_1()
                    .border_color(theme.border)
                    .child(control),
            );
        let status = |allowed, otherwise: &'static str| {
            let (color, label) = if allowed {
                (theme.success, "Allowed")
            } else {
                (theme.muted_foreground, otherwise)
            };
            h_flex()
                .gap_2()
                .child(theme::dot(color))
                .child(theme::note(cx).child(label))
        };
        let recording = row(
            "Screen capture",
            "You choose one window. Full screen recording isn’t required.",
        )
        .child(status(
            self.permissions.recording,
            if supported {
                "Picker only"
            } else {
                "Unavailable"
            },
        ));
        let open = Button::new("computer-accessibility")
            .small()
            .outline()
            .label("Open Settings")
            .accessibility_label("Open Accessibility in System Settings")
            .on_click(|_, _, cx| {
                cx.open_url(
                    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
                );
            });
        let accessibility = row(
            "Accessibility",
            "Only needed to control a window, not to guide you.",
        )
        .border_t_1()
        .border_color(theme.border)
        .child(status(self.permissions.accessibility, "Not allowed"))
        .child(open);
        let stop = if self.permissions.listening {
            "Press Esc twice within a second, or click Stop on the floating bar."
        } else {
            "Press Esc twice within a second while gratefulagents is active. In another app, use Stop on the floating bar."
        };
        let key = || {
            theme::mono(cx)
                .px_2()
                .py_1()
                .rounded(px(5.))
                .bg(theme.background)
                .border_1()
                .border_color(theme.border)
                .child("Esc")
        };
        let emergency = row("Stop sharing", stop)
            .border_t_1()
            .border_color(theme.border)
            .child(h_flex().gap_1().child(key()).child(key()));
        let test = Button::new("computer-test")
            .small()
            .outline()
            .disabled(!enabled || self.testing)
            .label(if self.testing {
                "Testing…"
            } else {
                "Test Window…"
            })
            .on_click(cx.listener(|this, _, _, cx| this.test(cx)));
        let about = if supported {
            "Use Share Window beside your message on This Mac. The model sees just the window you choose, for one turn."
        } else {
            "Window sharing needs macOS 15.2 or later."
        };
        let test_note = self.note.clone().unwrap_or_else(|| {
            "Test Window captures one image on this Mac and discards it. Nothing goes to a model.".into()
        });
        let content = settings::pane("Computer Use", about, Some(test), cx)
            .child(access)
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_medium()
                            .child("Mac permissions and safety"),
                    )
                    .child(
                        settings::boxed(cx)
                            .child(recording)
                            .child(accessibility)
                            .child(emergency),
                    )
                    .child(theme::note(cx).line_height(px(17.)).child(test_note))
                    .children(
                        self.error
                            .clone()
                            .map(|error| theme::note(cx).text_color(theme.warning).child(error)),
                    ),
            );
        settings::scroll("computer-scroll", &self.scroll, content)
    }
}

/// Only for the current composer, never a saved draft or a queued turn.
pub(crate) enum Share {
    Choose { control: bool },
    Picking { control: bool, id: tokio::task::Id },
    Selected(Arc<mac_window::Window>, Message),
}

impl Main {
    fn cannot_share(&self, cx: &App) -> Option<&'static str> {
        if !mac_window::available() {
            Some("Window sharing needs macOS 15.2 or later.")
        } else if !cx.global::<Limit>().0.enabled {
            Some("Enable Computer Use in Settings first.")
        } else if !matches!(self.selection(cx), Some((Place::Here, _))) {
            Some("Choose This Mac to share a window.")
        } else if self.blind_model(cx).is_some() {
            Some("Choose a model that can see images.")
        } else if self.shown_run(cx).is_some_and(at_work) {
            Some("Wait for this turn to finish before sharing a window.")
        } else if self.shown.is_none() && self.copies.chosen().is_some() {
            Some("Start the run in its separate copy first, then share a window.")
        } else if self.shown.is_none() && (self.folders.is_cloning() || self.copies.is_making()) {
            Some("Wait for the folder to be ready.")
        } else {
            None
        }
    }

    pub(crate) fn share_button(&self, compact: bool, cx: &Context<Self>) -> Option<Button> {
        if !matches!(self.selection(cx), Some((Place::Here, _))) {
            return None;
        }
        let open = self.share.is_some();
        let why = self.cannot_share(cx).filter(|_| !open);
        Some(
            Button::new("share-window")
                .small()
                .ghost()
                .icon(theme::icon(Extra::AppWindow, cx).small())
                .when(!compact, |button| button.label("Share Window"))
                .accessibility_label("Share Window")
                .tooltip(why.unwrap_or("Choose one window to share with your next message"))
                .disabled(why.is_some())
                .on_click(cx.listener(|this, _, window, cx| {
                    this.share = this
                        .share
                        .is_none()
                        .then_some(Share::Choose { control: false });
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
        let control = matches!(
            share,
            Share::Choose { control: true } | Share::Picking { control: true, .. }
        );
        let picking = matches!(share, Share::Picking { .. });
        let info = match (self.cannot_share(cx), picking) {
            (Some(why), _) => why.to_owned(),
            (_, true) => "Choose a window in the Mac picker. Cancel to keep your draft.".into(),
            _ => format!(
                "Send opens the Mac picker. {provider} sees one window for this turn. Hide private details first."
            ),
        };
        let close = Button::new("window-cancel")
            .xsmall()
            .ghost()
            .icon(IconName::Close)
            .accessibility_label("Don’t share a window")
            .on_click(cx.listener(|this, _, _, cx| {
                this.share = None;
                cx.notify();
            }));
        let allow = cx.global::<Limit>().0.control && !picking;
        let choice = h_flex()
            .gap_2()
            .child(div().text_sm().font_medium().child(if control {
                "Control after review"
            } else {
                "Guide only"
            }))
            .when(allow, |line| {
                line.child(
                    Button::new("window-mode")
                        .xsmall()
                        .outline()
                        .label(if control {
                            "Guide only"
                        } else {
                            "Allow control"
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.share = Some(Share::Choose { control: !control });
                            cx.notify();
                        })),
                )
            })
            .child(div().flex_1())
            .child(close);
        Some(
            v_flex()
                .px_2()
                .pb_2()
                .gap_1()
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
        let control = match &self.share {
            Some(Share::Choose { control }) => *control,
            Some(Share::Selected(_, original)) if original == message => return true,
            Some(Share::Selected(..)) => {
                self.share = None;
                self.error = Some("Your message changed. Choose Share Window again.".into());
                cx.notify();
                return false;
            }
            _ => return false,
        };
        let model = self.selection(cx).unwrap().1.to_owned();
        let folder = self.folder.clone();
        let original = message.clone();
        let pick = tokio::spawn(mac_window::pick(self.runs.service().clone(), control));
        let id = pick.id();
        self.share = Some(Share::Picking { control, id });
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
                        Some("The model or folder changed. Choose Share Window again.".into());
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
        let Some(Share::Selected(window, _)) = self.share.take() else {
            unreachable!()
        };
        let model = self.selection(cx).unwrap().1.to_owned();
        let run = self.shown.as_ref().map(|shown| {
            shown.update(cx, |shown, cx| shown.sent(cx));
            shown.read(cx).run.id.clone()
        });
        let new = run.is_none();
        let folder = self.folder.clone().filter(|_| new);
        let service = self.runs.service().clone();
        tokio::spawn(async move {
            let id = window.send(service, run, folder, model, message).await?;
            Ok(new.then_some(RunId {
                place: Place::Here,
                id,
            }))
        })
    }
}
