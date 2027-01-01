//! The user can have several accounts at one service, each with a sign-in of
//! its own. A project then uses the one it is about.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::*;
use runner_core::connectors::Connector;

use super::{Open, PluginsPage};
use crate::theme;

/// Another account the user is about to connect.
pub(super) struct Another {
    connector: &'static Connector,
    /// The server of the service that they have.
    beside: String,
    name: Entity<InputState>,
}

/// What it is called in the settings, after what the user `typed`.
fn called(typed: &str) -> String {
    let words = typed.split(|c: char| !c.is_ascii_alphanumeric());
    let words: Vec<&str> = words.filter(|word| !word.is_empty()).collect();
    words.join("-").to_lowercase()
}

impl PluginsPage {
    pub(super) fn ask_account(
        &mut self,
        connector: &'static Connector,
        beside: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Work"));
        name.update(cx, |name, cx| name.focus(window, cx));
        cx.subscribe(&name, |this, _, event, cx| match event {
            InputEvent::PressEnter { .. } => this.connect_account(cx),
            InputEvent::Change => cx.notify(),
            _ => {}
        })
        .detach();
        self.another = Some(Another {
            connector,
            beside,
            name,
        });
        cx.notify();
    }

    fn connect_account(&mut self, cx: &mut Context<Self>) {
        let Some(another) = &self.another else {
            return;
        };
        let (connector, name) = (another.connector, called(&another.name.read(cx).value()));
        if connector.account(&name).is_err() {
            return;
        }
        let (service, beside) = (self.service.clone(), another.beside.clone());
        let work =
            move |open: Open| async move { service.connect_account(connector, &name, open).await };
        self.another = None;
        self.in_browser(beside, work, cx);
    }

    /// Below the server `beside` which they asked for another account.
    pub(super) fn render_account(&self, beside: &str, cx: &Context<Self>) -> Option<Div> {
        let another = self.another.as_ref().filter(|one| one.beside == beside)?;
        let title = another.connector.title;
        let named = called(&another.name.read(cx).value());
        let about = format!(
            "Give your other {title} account a name, then sign in to it in your browser. Each \
             project can use only the one you choose."
        );
        let name = Input::new(&another.name)
            .small()
            .aria_label("Name of the account");
        let connect = Button::new("connect-account")
            .small()
            .primary()
            .label("Connect")
            .disabled(another.connector.account(&named).is_err())
            .on_click(cx.listener(|this, _, _, cx| this.connect_account(cx)));
        let cancel = Button::new("cancel-account")
            .small()
            .ghost()
            .label("Cancel")
            .on_click(cx.listener(|this, _, _, cx| {
                this.another = None;
                cx.notify();
            }));
        let row = h_flex()
            .gap(px(8.))
            .child(div().w(px(200.)).child(name))
            .child(connect)
            .child(cancel);
        let about = theme::note(cx).line_height(px(17.)).child(about);
        Some(v_flex().gap(px(8.)).child(about).child(row))
    }
}

#[cfg(test)]
mod tests {
    use super::called;

    #[test]
    fn an_account_can_be_called_anything_with_a_letter_or_digit() {
        for (typed, name) in [
            ("Work", "work"),
            ("  Acme, Inc. ", "acme-inc"),
            ("2nd", "2nd"),
            ("…", ""),
        ] {
            assert_eq!(called(typed), name);
        }
    }
}
