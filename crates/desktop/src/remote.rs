//! Which of the user's phones, tablets and other browsers may start, follow
//! and steer runs on this Mac.

use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use qrcodegen::{QrCode, QrCodeEcc};
use service::Service;
use service::phones::{Pairing, Phone, Problem, Status};

use crate::sidebar::{ago, now};
use crate::{settings, theme};

/// How often to look who came.
const EVERY: Duration = Duration::from_secs(2);

/// What lets one more device in, while it is on the screen.
struct Code {
    qr: QrCode,
    link: SharedString,
    ends_at: i64,
    /// The devices there were before.
    before: Vec<String>,
}

impl Code {
    /// What became of it, once it is good no longer.
    fn over(&self, status: &Status, now: i64) -> Option<String> {
        let mut phones = status.phones.iter();
        if let Some(new) = phones.find(|phone| !self.before.contains(&phone.id)) {
            return Some(format!("{} is connected.", new.name));
        }
        let late = "That code is no longer good. Choose Connect a device for a new one.";
        (now >= self.ends_at).then(|| late.into())
    }
}

pub(crate) struct Remote {
    service: Service,
    /// None until it is known, or why it cannot be.
    status: Option<Result<Status, SharedString>>,
    code: Option<Code>,
    /// The device to remove, once the user agrees.
    removing: Option<String>,
    /// Something the user or this pane asked for goes on.
    busy: bool,
    /// Counts what was asked for, as an answer to anything before says how it
    /// was then.
    turn: usize,
    note: Option<SharedString>,
    problem: Option<SharedString>,
    scroll: ScrollHandle,
    _watching: Task<()>,
    _back: Subscription,
}

impl Remote {
    pub(crate) fn new(service: Service, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let watching = cx.spawn(async move |this, cx| {
            loop {
                let look = this.update(cx, |this, _| {
                    (!this.busy).then(|| (this.turn, this.service.clone()))
                });
                let Ok(look) = look else { return };
                if let Some((turn, service)) = look {
                    let looked = tokio::spawn(async move { service.phones().await });
                    let status = looked.await.map_err(anyhow::Error::from).flatten();
                    let shown = this.update(cx, |this, cx| {
                        if this.turn == turn {
                            match status {
                                Ok(status) => this.take(status, cx),
                                Err(why) => this.status = Some(Err(format!("{why:#}").into())),
                            }
                            cx.notify();
                        }
                    });
                    if shown.is_err() {
                        return;
                    }
                }
                cx.background_executor().timer(EVERY).await;
            }
        });
        // The user may have been at Tailscale, to see to what was missing.
        let back = cx.observe_window_activation(window, |this, window, cx| {
            let missing = this.known().is_some_and(|status| status.problem.is_some());
            if window.is_window_active() && missing && !this.busy {
                this.check(cx);
            }
        });
        Self {
            service,
            status: None,
            code: None,
            removing: None,
            busy: false,
            turn: 0,
            note: None,
            problem: None,
            scroll: ScrollHandle::new(),
            _watching: watching,
            _back: back,
        }
    }

    fn known(&self) -> Option<&Status> {
        self.status.as_ref()?.as_ref().ok()
    }

    /// Show how it is now.
    fn take(&mut self, status: Status, cx: &mut Context<Self>) {
        let over = self.code.as_ref().map(|code| code.over(&status, now()));
        if let Some(over) = over.flatten() {
            self.code = None;
            self.note = Some(over.into());
        }
        // A background process that was started anew knows neither the address
        // nor the code any more.
        let anew = status.address.is_none() && status.problem.is_none();
        if anew {
            self.code = None;
        }
        // Tailscale may also have been turned off since it was last asked.
        let ask = status.on && (anew || self.known().is_none());
        self.status = Some(Ok(status));
        if ask {
            self.check(cx);
        }
    }

    /// Have the background process do `work` in place of what goes on, and
    /// give what comes of it to `then`.
    fn work<T: Send + 'static>(
        &mut self,
        work: impl Future<Output = anyhow::Result<T>> + Send + 'static,
        then: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        self.turn += 1;
        self.busy = true;
        self.note = None;
        self.problem = None;
        let turn = self.turn;
        let work = tokio::spawn(work);
        cx.spawn(async move |this, cx| {
            let done = work.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                if this.turn != turn {
                    return;
                }
                this.busy = false;
                match done {
                    Ok(done) => then(this, done, cx),
                    Err(why) => this.problem = Some(format!("{why:#}").into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn check(&mut self, cx: &mut Context<Self>) {
        let service = self.service.clone();
        self.work(async move { service.check_phones().await }, Self::take, cx);
    }

    fn switch(&mut self, on: bool, cx: &mut Context<Self>) {
        let Some(Ok(status)) = &mut self.status else {
            return;
        };
        // It moves at once, though Tailscale may take a while to answer.
        *status = Status {
            on,
            phones: std::mem::take(&mut status.phones),
            ..Status::default()
        };
        self.code = None;
        let service = self.service.clone();
        let work = async move { service.switch_phones(on).await };
        self.work(work, Self::take, cx);
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        let Some(status) = self.known() else { return };
        let before = status.phones.iter().map(|phone| phone.id.clone()).collect();
        let service = self.service.clone();
        let work = async move {
            let Pairing { link, ends_at } = service.pair_phone().await?;
            Ok(Code {
                // Nothing covers part of it on a screen.
                qr: QrCode::encode_text(&link, QrCodeEcc::Low)?,
                link: link.into(),
                ends_at,
                before,
            })
        };
        let show = |this: &mut Self, code, _: &mut Context<Self>| {
            this.code = Some(code);
            // It is the last thing here, and too tall for a small window.
            this.scroll.scroll_to_bottom();
        };
        self.work(work, show, cx);
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        self.code = None;
        let service = self.service.clone();
        let work = async move { service.cancel_pairing().await };
        self.work(work, Self::take, cx);
    }

    fn remove(&mut self, id: String, cx: &mut Context<Self>) {
        self.removing = None;
        let service = self.service.clone();
        let work = async move { service.remove_phone(&id).await };
        self.work(work, Self::take, cx);
    }

    fn this_mac(&self, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let status = self.known();
        let (color, state) = match (&self.status, status) {
            (None, _) => (theme.muted_foreground, "Checking…"),
            (_, None) => (theme.muted_foreground, "Not available"),
            (_, Some(status)) if status.ready().is_some() => (theme.success, "Ready"),
            (_, Some(status)) if status.problem.is_some() => {
                (theme.warning, "Can’t be reached yet")
            }
            (_, Some(status)) if status.on => (theme.muted_foreground, "Asking Tailscale…"),
            _ => (theme.muted_foreground, "Off"),
        };
        let about = "Works while it is awake, even with this app closed. Your devices reach it \
                     through Tailscale, and only those you connect here are let in.";
        let what = v_flex()
            .flex_1()
            .min_w_0()
            .gap(px(3.))
            .child(
                h_flex()
                    .gap(px(7.))
                    .child(div().text_sm().font_medium().child("This Mac"))
                    .child(theme::dot(color).ml_1())
                    .child(theme::note(cx).child(state)),
            )
            .child(theme::note(cx).line_height(px(17.)).child(about));
        let on = Switch::new("remote-on")
            .mt(px(2.))
            .accessibility_label("Let my devices reach this Mac")
            .checked(status.is_some_and(|status| status.on))
            .disabled(status.is_none())
            .on_click(cx.listener(|this, on: &bool, _, cx| this.switch(*on, cx)));
        let address = status.and_then(Status::ready).map(|address| {
            let address = address.to_owned();
            h_flex()
                .gap_2()
                .px(px(14.))
                .py(px(7.))
                .border_t_1()
                .border_color(theme.border)
                .child(theme::note(cx).flex_none().child("Address"))
                .child(theme::mono(cx).flex_1().min_w_0().child(address.clone()))
                .child(
                    Clipboard::new("copy-address")
                        .accessibility_label("Copy the address")
                        .value(address),
                )
        });
        settings::boxed(cx)
            .child(
                h_flex()
                    .items_start()
                    .gap(px(18.))
                    .px(px(14.))
                    .py(px(12.))
                    .child(what)
                    .child(on),
            )
            .children(address)
    }

    /// What the user has to see to before a device gets here.
    fn missing(&self, problem: &Problem, cx: &Context<Self>) -> Div {
        let open = problem.link.clone().map(|link| {
            Button::new("open-tailscale")
                .small()
                .primary()
                .label("Open Tailscale’s page")
                .on_click(move |_, _, cx| cx.open_url(&link))
        });
        let again = Button::new("check-remote")
            .small()
            .outline()
            .label(if self.busy {
                "Checking…"
            } else {
                "Check again"
            })
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, _, cx| this.check(cx)));
        let command = problem.command.clone().map(|command| {
            settings::boxed(cx).child(
                h_flex()
                    .gap_2()
                    .px(px(14.))
                    .py(px(7.))
                    .child(theme::mono(cx).flex_1().min_w_0().child(command.clone()))
                    .child(
                        Clipboard::new("copy-command")
                            .accessibility_label("Copy the command")
                            .value(command),
                    ),
            )
        });
        v_flex()
            .gap_3()
            .child(attention(problem.text.clone(), cx))
            .children(command)
            .child(h_flex().gap_2().children(open).child(again))
    }

    fn devices(&self, status: &Status, cx: &Context<Self>) -> Div {
        let can = "Connect only your own. They can start runs, read and steer every one, and allow \
                   what it asks for.";
        let rows = status.phones.iter().enumerate().map(|(at, phone)| {
            self.device(phone, cx).when(at > 0, |row| {
                row.border_t_1().border_color(cx.theme().border)
            })
        });
        let list = (!status.phones.is_empty()).then(|| settings::boxed(cx).children(rows));
        let connect = match &self.code {
            _ if status.ready().is_none() => None,
            Some(code) => Some(self.scan(code, cx)),
            None => {
                let button = Button::new("connect-device")
                    .small()
                    .label("Connect a device")
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, _, cx| this.connect(cx)));
                Some(h_flex().child(match list {
                    None => button.primary(),
                    Some(_) => button.outline(),
                }))
            }
        };
        v_flex()
            .gap_3()
            .child(
                v_flex()
                    .gap(px(4.))
                    .child(div().text_sm().font_medium().child("Devices"))
                    .child(theme::note(cx).line_height(px(17.)).child(can)),
            )
            .children(list)
            .children(connect)
    }

    fn device(&self, phone: &Phone, cx: &Context<Self>) -> Div {
        let id = |what: &str| SharedString::from(format!("{what}-{}", phone.id));
        let row = v_flex().gap_3().px(px(14.)).py(px(10.));
        let line = h_flex().gap_3().child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(div().truncate().text_sm().child(phone.name.clone()))
                .child(theme::note(cx).child(seen(phone.seen_at, now()))),
        );
        let device = phone.id.clone();
        if self.removing.as_ref() != Some(&phone.id) {
            let ask = Button::new(id("remove"))
                .small()
                .ghost()
                .label("Remove…")
                .accessibility_label(format!("Remove {}", phone.name))
                .disabled(self.busy)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.removing = Some(device.clone());
                    cx.notify();
                }));
            return row.child(line.child(ask));
        }
        let keep = Button::new(id("keep"))
            .small()
            .outline()
            .label("Cancel")
            .on_click(cx.listener(|this, _, _, cx| {
                this.removing = None;
                cx.notify();
            }));
        let remove = Button::new(id("remove-yes"))
            .small()
            .danger()
            .label("Remove")
            .disabled(self.busy)
            .on_click(cx.listener(move |this, _, _, cx| this.remove(device.clone(), cx)));
        let asked = format!(
            "Remove {}? It can no longer see your runs, until you connect it again.",
            phone.name
        );
        row.child(line).child(
            h_flex()
                .gap_2()
                .child(words(asked).flex_1().min_w_0())
                .child(keep)
                .child(remove),
        )
    }

    fn scan(&self, code: &Code, cx: &Context<Self>) -> Div {
        let left = match (code.ends_at - now()).max(0) / 60_000 {
            0 => "It works once, for less than a minute.".into(),
            left => format!("It works once, for {} more minutes.", left + 1),
        };
        let how = "It needs Tailscale too, turned on and signed in to the same account as this \
                   Mac. Then point its camera at the code.";
        let copy = Clipboard::new("copy-link")
            .small()
            .label("Copy link")
            .value(code.link.clone());
        let cancel = Button::new("cancel-code")
            .small()
            .ghost()
            .label("Cancel")
            .on_click(cx.listener(|this, _, _, cx| this.cancel(cx)));
        settings::boxed(cx).child(
            h_flex()
                .gap(px(18.))
                .p(px(14.))
                .child(drawn(&code.qr))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_3()
                        .child(
                            v_flex()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .text_sm()
                                        .font_medium()
                                        .child("Scan this with your iPhone or iPad"),
                                )
                                .child(words(how)),
                        )
                        .child(theme::note(cx).child(left))
                        .child(
                            h_flex()
                                .flex_wrap()
                                .gap_2()
                                // Their words are in line with those above.
                                .ml(px(-8.))
                                .child(copy)
                                .child(cancel),
                        ),
                ),
        )
    }
}

/// `code` as a camera reads it: dark on light, with some room around.
fn drawn(code: &QrCode) -> Stateful<Div> {
    const SQUARE: Pixels = px(4.);
    const AROUND: i32 = 4;
    let side = SQUARE * (code.size() + 2 * AROUND) as f32;
    let code = code.clone();
    let paint = move |bounds: Bounds<Pixels>, (), window: &mut Window, _: &mut App| {
        let all = 0..code.size();
        for (x, y) in all.clone().flat_map(|y| all.clone().map(move |x| (x, y))) {
            if code.get_module(x, y) {
                let at = [x, y].map(|at| SQUARE * (at + AROUND) as f32);
                let at = bounds.origin + point(at[0], at[1]);
                window.paint_quad(fill(Bounds::new(at, size(SQUARE, SQUARE)), black()));
            }
        }
    };
    div()
        .id("remote-code")
        .role(Role::Image)
        .aria_label("QR code that connects a device")
        .flex_none()
        .size(side)
        .rounded(px(8.))
        .bg(white())
        .child(canvas(|_, _, _| {}, paint).size_full())
}

fn words(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(13.))
        .line_height(px(20.))
        .child(text.into())
}

/// Words the user has to do something about.
fn attention(text: impl Into<SharedString>, cx: &App) -> Div {
    let sign = Icon::new(IconName::TriangleAlert)
        .xsmall()
        .text_color(cx.theme().warning);
    h_flex()
        .items_start()
        .gap_2()
        .child(div().flex_none().mt(px(4.)).child(sign))
        .child(words(text).flex_1().min_w_0())
}

/// When a device was last there, which is noted once a minute.
fn seen(at: i64, now: i64) -> String {
    match now - at {
        ..120_000 => "Last seen just now".into(),
        _ => format!("Last seen {} ago", ago(at, now)),
    }
}

impl Render for Remote {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let close = cx.listener(|this, _, _, cx| {
            this.problem = None;
            cx.notify();
        });
        let problem = self.problem.clone();
        let problem = problem.map(|why| theme::problem("remote-problem", why, close, cx));
        let unknown = match &self.status {
            Some(Err(why)) => Some(attention(why.clone(), cx)),
            _ => None,
        };
        let known = self.known();
        let missing = known.and_then(|status| status.problem.as_ref());
        let devices = known.filter(|status| !status.phones.is_empty() || status.ready().is_some());
        let parts = settings::pane(
            "Remote",
            "Start, follow and steer runs from your iPhone, iPad or another browser.",
            None,
            cx,
        )
        .child(self.this_mac(cx))
        .children(problem)
        .children(unknown)
        .children(missing.map(|problem| self.missing(problem, cx)))
        .children(self.note.clone().map(words))
        .children(devices.map(|status| self.devices(status, cx)));
        settings::scroll("remote-scroll", &self.scroll, parts)
    }
}

#[cfg(test)]
mod tests {
    use qrcodegen::{QrCode, QrCodeEcc};
    use service::phones::{Phone, Status};

    use super::{Code, seen};

    #[test]
    fn a_code_goes_once_it_was_used_or_its_time_is_over() {
        let phone = |id: &str, name: &str| Phone {
            id: id.into(),
            name: name.into(),
            seen_at: 0,
        };
        let code = Code {
            qr: QrCode::encode_text("https://my-mac.example", QrCodeEcc::Low).unwrap(),
            link: "".into(),
            ends_at: 1_000,
            before: vec!["1".into()],
        };
        let mut status = Status {
            on: true,
            phones: vec![phone("1", "iPhone")],
            ..Status::default()
        };
        assert_eq!(code.over(&status, 999), None);
        assert!(code.over(&status, 1_000).unwrap().contains("a new one"));
        status.phones.push(phone("2", "iPad"));
        let used = Some("iPad is connected.".to_owned());
        assert_eq!(code.over(&status, 999), used);
        assert_eq!(code.over(&status, 1_000), used);
    }

    #[test]
    fn a_device_that_is_there_was_seen_just_now() {
        const MINUTE: i64 = 60_000;
        assert_eq!(seen(0, MINUTE + 900), "Last seen just now");
        assert_eq!(seen(0, 2 * MINUTE), "Last seen 2m ago");
        assert_eq!(seen(0, 180 * MINUTE), "Last seen 3h ago");
    }
}
