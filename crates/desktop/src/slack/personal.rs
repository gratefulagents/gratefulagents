//! Personal access is optional and belongs only to the selected destination.

use api::slack::{Status, Tokens, Update};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::InputState;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::*;
use runner_core::mcp::slack::{SCOPES, SignIn};

use super::{
    Integrations,
    editor::{field, guide},
    page::words,
};
use crate::{app::Abort, runs::Place, theme};

type Cx<'a> = Context<'a, Integrations>;

pub(super) struct Form {
    client: Entity<InputState>,
    secret: Entity<InputState>,
    signing_in: Option<Task<()>>,
}

impl Integrations {
    pub(super) fn personal_access(&self, status: &Status, cx: &Cx) -> Div {
        let mut section = v_flex()
            .gap_2()
            .border_t_1()
            .border_color(cx.theme().border)
            .pt_4()
            .child(div().text_sm().font_medium().child("Send as yourself"));
        let Some(signed_in) = status.personal else {
            return section.child(words(
                "Update gratefulagents at this destination to sign in with your Slack account.",
            ));
        };
        let about = if signed_in {
            "Runs you start in the app or Slack can search Slack and send messages as you. Only you can use the bot. Signing out here leaves the bot connected."
        } else {
            "Let runs you start in the app or Slack find people, search public channels and send messages as you. Replies go to you, not the bot."
        };
        section = section.child(words(about));
        let sign_in = Button::new("personal-slack")
            .small()
            .outline()
            .label(if signed_in {
                "Sign in again"
            } else {
                "Sign in with Slack"
            })
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| {
                this.reset();
                this.snapshot(this.place()).reading = None;
                let client =
                    cx.new(|cx| InputState::new(window, cx).placeholder("123456789.123456789"));
                let secret = cx.new(|cx| InputState::new(window, cx).masked(true));
                this.personal = Some(Form {
                    client,
                    secret,
                    signing_in: None,
                });
                cx.notify();
            }));
        let sign_out =
            signed_in.then(|| {
                Button::new("forget-personal-slack")
                    .small()
                    .ghost()
                    .label("Sign out of personal Slack")
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.keep_personal(String::new(), window, cx)
                    }))
            });
        section.child(
            h_flex()
                .flex_wrap()
                .gap_2()
                .child(sign_in)
                .children(sign_out),
        )
    }

    fn keep_personal(&mut self, token: String, window: &mut Window, cx: &mut Cx) {
        let Some(status) = self.current().status.as_ref() else {
            return;
        };
        let Some(mut config) = status.config.clone() else {
            return;
        };
        config.commanders.clear();
        let update = Update {
            version: status.version,
            config,
            tokens: Tokens {
                personal: Some(token),
                ..Tokens::default()
            },
        };
        self.save(update, status.app_id.clone(), window, cx);
    }

    fn authorize(&mut self, window: &mut Window, cx: &mut Cx) {
        let Some(status) = self.current().status.as_ref() else {
            return;
        };
        let Some(config) = &status.config else { return };
        let Some(form) = self.personal.as_ref() else {
            return;
        };
        if self.busy || form.signing_in.is_some() {
            return;
        }
        let login = SignIn {
            client_id: form.client.read(cx).value().trim().into(),
            secret: form.secret.read(cx).value().trim().into(),
            app: status.app_id.clone(),
            team: config.team.clone(),
            owner: config.owner.clone(),
        };
        self.problem = None;
        self.busy = true;
        let (send, page) = tokio::sync::oneshot::channel();
        let work = tokio::spawn(login.authorize(move |url| drop(send.send(url))));
        let stop = Abort(work.abort_handle());
        let task = cx.spawn_in(window, async move |this, cx| {
            let _stop = stop;
            if let Ok(url) = page.await {
                this.update(cx, |_, cx| cx.open_url(&url)).ok();
            }
            let result = work
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Slack sign-in stopped.")));
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(token) => {
                        this.personal = None;
                        if this.available() {
                            this.keep_personal(token, window, cx);
                        } else {
                            this.problem = Some(
                                "The server went offline. Sign in again when it’s back.".into(),
                            );
                        }
                    }
                    Err(error) => {
                        if let Some(form) = &mut this.personal {
                            form.signing_in = None;
                        }
                        this.problem = Some(error.to_string().into());
                    }
                }
                cx.notify();
            })
            .ok();
        });
        if let Some(form) = &mut self.personal {
            form.signing_in = Some(task);
        }
        cx.notify();
    }
}

impl Form {
    pub(super) fn render(&self, status: &Status, place: Place, cx: &Cx) -> Div {
        let url = format!("https://api.slack.com/apps/{}", status.app_id);
        let busy = self.signing_in.is_some();
        let destination = if place == Place::Here {
            "on this Mac"
        } else {
            "on your cloud server"
        };
        let heading = format!("Send as {} in {}", status.owner_name, status.workspace);
        let about = format!(
            "Your Slack sign-in will be saved {destination}. Messages and search results become part of the run."
        );
        let settings = Button::new("open-slack-app")
            .small()
            .outline()
            .label("Open Slack app settings")
            .on_click(move |_, _, cx| cx.open_url(&url));
        let sign_in = Button::new("authorize-slack")
            .small()
            .primary()
            .label(if busy {
                "Waiting for Slack…"
            } else {
                "Continue to Slack"
            })
            .disabled(busy)
            .on_click(cx.listener(|this, _, window, cx| this.authorize(window, cx)));
        let cancel = Button::new("cancel-personal-slack")
            .small()
            .ghost()
            .label("Cancel")
            .on_click(cx.listener(|this, _, window, cx| {
                this.busy = false;
                this.reset();
                this.load(window, cx);
                cx.notify();
            }));
        v_flex()
            .gap_3()
            .child(div().text_sm().font_medium().child(heading))
            .child(words(about))
            .children((place == Place::Cloud).then(|| {
                words("Signing in turns off teammate requests. Only you can use the bot.")
            }))
            .child(h_flex().child(settings))
            .child(guide(
                "In *Agents*, enable *Slack MCP Server*. In *OAuth & Permissions*, add *http://127.0.0.1* as a redirect URL and add these user token scopes:",
                cx,
            ))
            .child(theme::note(cx).child(SCOPES.replace(',', ", ")))
            .child(guide(
                "Copy both values from *Basic Information*. The secret is used only on this Mac and isn’t saved.",
                cx,
            ))
            .child(field("Client ID", &self.client, busy))
            .child(field("Client Secret", &self.secret, busy))
            .child(h_flex().gap_2().flex_wrap().child(sign_in).child(cancel))
    }
}
