//! A connection test discovers the workspace; nothing is saved until the
//! owner, repositories and channel policy have all been shown together.

use api::slack::{Check, Config, Probe, Status, Tokens, Update};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::Provider;

use super::choices::{Choices, Source};
use super::{Integrations, SEPARATE_APPS, channel_names};
use crate::runs::Place;
use crate::{settings, theme};

const MANIFEST: &str = include_str!("../../../../deploy/slack-manifest.yaml");
type Field = Entity<InputState>;
type Cx<'a> = Context<'a, Integrations>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Identity,
    Access,
    Review,
}

pub(super) struct Editor {
    pub(super) place: Place,
    step: Step,
    app: Field,
    bot: Field,
    user: Field,
    owner: Field,
    branch: Field,
    idle: Field,
    model: Field,
    effort: Field,
    teammates: Option<Field>,
    remove_user: bool,
    direct: bool,
    code: bool,
    optional: bool,
    advanced: bool,
    copied: bool,
    check: Option<Check>,
    choices: Option<Entity<Choices>>,
}

fn text(field: &Field, cx: &App) -> String {
    field.read(cx).value().trim().into()
}

fn initial(status: &Status, place: Place) -> Config {
    let mut config = status.config.clone().unwrap_or_default();
    if place == Place::Here {
        if status.config.is_none() {
            config.branch = "HEAD".into();
        }
        config.commanders.clear();
    }
    config
}

impl Editor {
    pub(super) fn new(
        status: &Status,
        page: &Integrations,
        window: &mut Window,
        cx: &mut Cx,
    ) -> Self {
        let place = page.place();
        let mut config = initial(status, place);
        if config.model.is_empty() {
            config.model = match place {
                Place::Here => {
                    let defaults = page.service.defaults().unwrap_or_default();
                    page.service.available_model(defaults.model()).to_owned()
                }
                Place::Cloud => {
                    let default = Provider::ChatGpt.default_model();
                    page.state
                        .model_for_cloud(default)
                        .unwrap_or(default)
                        .into()
                }
            };
        }
        let mut field = |value: String, tip: &'static str, secret: bool| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(value)
                    .placeholder(tip)
                    .masked(secret)
            })
        };
        let kept = status.config.is_some();
        let editor = Self {
            place,
            step: Step::Identity,
            app: field(
                String::new(),
                if kept {
                    "Saved · leave blank to keep"
                } else {
                    "xapp-…"
                },
                true,
            ),
            bot: field(
                String::new(),
                if kept {
                    "Saved · leave blank to keep"
                } else {
                    "xoxb-…"
                },
                true,
            ),
            user: field(
                String::new(),
                if status.has_user_token {
                    "Saved · leave blank to keep"
                } else {
                    "xoxp-…"
                },
                true,
            ),
            owner: field(config.owner, "U0123456789", false),
            branch: field(
                config.branch,
                if place == Place::Here { "HEAD" } else { "main" },
                false,
            ),
            idle: field(config.idle_minutes.to_string(), "720", false),
            model: field(config.model, "Model ID", false),
            effort: field(config.effort.unwrap_or_default(), "Model default", false),
            teammates: (place == Place::Cloud).then(|| {
                field(
                    config.commanders.join(", "),
                    "U0123456789, U0987654321",
                    false,
                )
            }),
            remove_user: false,
            direct: config.direct,
            code: config.code,
            optional: status.has_user_token,
            advanced: false,
            copied: false,
            check: None,
            choices: None,
        };
        cx.subscribe(&editor.model, |_, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        })
        .detach();
        editor
    }

    pub(super) fn probe(&self, status: &Status, cx: &App) -> Probe {
        Probe {
            version: status.version,
            owner: text(&self.owner, cx),
            tokens: Tokens {
                app: text(&self.app, cx),
                bot: text(&self.bot, cx),
                user: if self.remove_user {
                    String::new()
                } else {
                    text(&self.user, cx)
                },
                remove_user: self.remove_user,
            },
        }
    }

    pub(super) fn verified(
        &mut self,
        check: Check,
        config: &Config,
        source: Source,
        window: &mut Window,
        cx: &mut Cx,
    ) {
        if let Some(choices) = &self.choices {
            choices.update(cx, |choices, cx| choices.refresh(&check, cx));
        } else {
            let choices = cx.new(|cx| Choices::new(source, config, &check, window, cx));
            cx.observe(&choices, |_, _, cx| cx.notify()).detach();
            self.choices = Some(choices);
        }
        self.check = Some(check);
        self.step = Step::Access;
    }

    fn update(&self, status: &Status, cx: &App) -> Result<(Update, String), &'static str> {
        let check = self.check.as_ref().ok_or("Test the connection first.")?;
        let mut config = Config {
            team: check.team.clone(),
            owner: check.owner.clone(),
            branch: text(&self.branch, cx),
            model: text(&self.model, cx),
            effort: Some(text(&self.effort, cx)).filter(|s| !s.is_empty()),
            idle_minutes: text(&self.idle, cx)
                .parse::<i64>()
                .ok()
                .filter(|n| (1..=525600).contains(n))
                .ok_or("Enter a timeout between 1 and 525600 minutes.")?,
            code: self.code,
            ..Config::default()
        };
        self.choices
            .as_ref()
            .ok_or("Choose a repository first.")?
            .read(cx)
            .apply(&mut config, cx);
        super::choices::validate(self.place, &config.repos)?;
        if config.branch.is_empty() {
            return Err("Enter a default branch.");
        }
        if !config.channels.is_empty() {
            config.direct = self.direct;
            if let Some(teammates) = &self.teammates {
                config.commanders = text(teammates, cx)
                    .split([',', ' '])
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(String::from)
                    .collect();
            }
        }
        let update = Update {
            version: status.version,
            config,
            tokens: self.probe(status, cx).tokens,
        };
        Ok((update, check.app_id.clone()))
    }

    fn identity(&self, status: &Status, busy: bool, cx: &Cx) -> Div {
        let hint = |s| theme::note(cx).line_height(px(18.)).child(s);
        let start = h_flex()
            .gap_2()
            .flex_wrap()
            .child(
                Button::new("copy-slack-manifest")
                    .small()
                    .outline()
                    .label(if self.copied {
                        "Manifest copied"
                    } else {
                        "Copy manifest"
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(MANIFEST.to_owned()));
                        if let Some(editor) = &mut this.editor {
                            editor.copied = true;
                        }
                        cx.notify();
                    })),
            )
            .child(
                Button::new("create-slack-app")
                    .small()
                    .outline()
                    .label("Open Slack apps ↗")
                    .on_click(|_, _, cx| cx.open_url("https://api.slack.com/apps")),
            );
        let editing = status.config.is_some();
        let guide = v_flex().gap_2().rounded(px(9.)).bg(cx.theme().sidebar).border_1().border_color(cx.theme().border).p_3()
            .child(hint(if editing { "Leave tokens blank to keep them. Disconnect first to change the app, workspace or owner." } else { "In Slack, choose Create New App → From a manifest. Pick your workspace, paste the YAML and install the app." }))
            .child(hint(SEPARATE_APPS))
            .child(start);
        let mut body = v_flex().gap(px(12.)).child(guide)
            .child(field("Your Slack member ID", &self.owner, busy || editing)
                .when(!editing, |owner| owner.child(hint(match self.place {
                    Place::Here => "Slack profile → More → Copy member ID. Only this member can run tasks on this Mac.",
                    Place::Cloud => "In your Slack profile, choose More → Copy member ID. This person controls the server from Slack.",
                }))))
            .child(field("App-level token", &self.app, busy)
                .child(hint("Basic Information → App-Level Tokens. Add connections:write and authorizations:read.")))
            .child(field("Bot token", &self.bot, busy).child(hint("OAuth & Permissions → Bot User OAuth Token, after installation.")));
        body = body.child(h_flex().child(
            disclosure("slack-user-token", "Optional search access", self.optional).on_click(
                cx.listener(|this, _, _, cx| this.change(cx, |e| e.optional = !e.optional)),
            ),
        ));
        if self.optional {
            body = body.child(field("User token", &self.user, busy || self.remove_user)
                .child(hint("For !search, add the search:read.public user scope, reinstall and use your own user token.")));
            if status.has_user_token {
                body = body.child(
                    toggle(
                        "remove-slack-user",
                        "Remove saved user token",
                        self.remove_user,
                        busy,
                    )
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        this.change(cx, |e| e.remove_user = *on)
                    })),
                );
            }
        }
        body
    }

    fn access(&self, busy: bool, cx: &Cx) -> Div {
        let mut body = v_flex().gap_4();
        if let Some(check) = &self.check {
            body = body.child(
                h_flex()
                    .gap_2()
                    .child(theme::dot(cx.theme().success))
                    .child(div().flex_1().min_w_0().text_sm().truncate().child(format!(
                        "{} · {} ({})",
                        check.workspace, check.owner_name, check.owner
                    )))
                    .child(
                        Button::new("refresh-slack-channels")
                            .small()
                            .ghost()
                            .disabled(busy)
                            .label("Refresh channels")
                            .on_click(cx.listener(|this, _, window, cx| this.test(window, cx))),
                    ),
            );
        }
        body.children(self.choices.clone())
    }

    fn review(&self, page: &Integrations, status: &Status, cx: &Cx) -> Div {
        let busy = page.busy;
        let mut config = Config::default();
        if let Some(choices) = &self.choices {
            choices.read(cx).apply(&mut config, cx);
        }
        let mut body = v_flex().gap_4();
        if let Some(check) = &self.check {
            let where_ = if config.channels.is_empty() {
                "Private DMs only".into()
            } else {
                format!("DMs and {}", channel_names(&config, &check.channels))
            };
            let mut summary = v_flex()
                .p_3()
                .gap_1()
                .rounded(px(9.))
                .bg(cx.theme().sidebar)
                .border_1()
                .border_color(cx.theme().border)
                .child(div().text_sm().font_medium().child(format!(
                    "{} · {} ({})",
                    check.workspace, check.owner_name, check.owner
                )))
                .child(
                    theme::note(cx).child(config.repos.join(if self.place == Place::Here {
                        "\n"
                    } else {
                        ", "
                    })),
                )
                .child(theme::note(cx).child(where_));
            if !self.remove_user && (status.has_user_token || !text(&self.user, cx).is_empty()) {
                summary = summary.child(theme::note(cx).child("Owner search enabled"));
            }
            body = body.child(summary);
        }
        let current = text(&self.model, cx);
        let model = self.model.clone();
        let defaults = Button::new("slack-model")
            .small()
            .outline()
            .disabled(busy)
            .icon(IconName::ChevronDown)
            .accessibility_label("Choose a default model")
            .tooltip("Choose a default model")
            .dropdown_menu(move |mut menu, _, _| {
                for provider in Provider::ALL {
                    let name = provider.default_model();
                    let model = model.clone();
                    menu = menu.item(
                        PopupMenuItem::new(format!("{} · {name}", provider.name()))
                            .checked(current == name)
                            .on_click(move |_, window, cx| {
                                model.update(cx, |field, cx| field.set_value(name, window, cx));
                            }),
                    );
                }
                menu
            });
        body = body.child(
            h_flex()
                .gap_3()
                .items_end()
                .child(field("Default branch", &self.branch, busy).flex_1())
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .items_end()
                        .gap_1()
                        .child(field("Model", &self.model, busy).flex_1())
                        .child(div().pb(px(3.)).child(defaults)),
                ),
        );
        let provider = Provider::for_model(&text(&self.model, cx));
        let (signed_in, where_) = match self.place {
            Place::Here => {
                body = body.child(theme::note(cx).line_height(px(18.)).child(
                    "Each run uses a separate worktree from a local branch. HEAD uses the current committed checkout, without uncommitted changes.",
                ));
                (page.service.signed_in(provider), "on this Mac")
            }
            Place::Cloud => (page.state.accounts[provider].on_server(), "on the server"),
        };
        if !signed_in {
            body = body.child(
                theme::note(cx)
                    .text_color(cx.theme().warning)
                    .child(format!(
                        "Sign in to {} {where_} before starting runs.",
                        provider.name()
                    )),
            );
        }
        if !config.channels.is_empty() {
            if let Some(teammates) = &self.teammates {
                body = body.child(field("Teammates who can propose work", teammates, busy)
                    .child(theme::note(cx).child("Optional member IDs, separated by commas. You approve each request privately.")));
            }
            body =
                body.child(
                    v_flex()
                        .gap_1()
                        .child(
                            toggle(
                                "direct-slack",
                                "Post answers directly in channels",
                                self.direct,
                                busy,
                            )
                            .on_click(cx.listener(
                                |this, on: &bool, _, cx| this.change(cx, |e| e.direct = *on),
                            )),
                        )
                        .child(theme::note(cx).child(if self.direct {
                            "Everyone in those channels can see responses without your review."
                        } else {
                            "You review channel drafts in your DMs before posting."
                        })),
                );
        }
        body = body.child(h_flex().child(
            disclosure("slack-advanced", "Advanced settings", self.advanced).on_click(
                cx.listener(|this, _, _, cx| this.change(cx, |e| e.advanced = !e.advanced)),
            ),
        ));
        if self.advanced {
            body = body
                .child(
                    h_flex()
                        .gap_3()
                        .items_start()
                        .child(field("Thread timeout (minutes)", &self.idle, busy).flex_1())
                        .child(field("Reasoning effort", &self.effort, busy).flex_1()),
                )
                .child(
                    v_flex()
                        .gap_1()
                        .child(
                            toggle("slack-code", "Enable Slack Code", self.code, busy).on_click(
                                cx.listener(|this, on: &bool, _, cx| {
                                    this.change(cx, |e| e.code = *on)
                                }),
                            ),
                        )
                        .child(theme::note(cx).child(
                            "Use !code in your DM. Members of a Code channel can see its diff.",
                        )),
                );
        }
        body
    }

    pub(super) fn render(&self, page: &Integrations, cx: &Cx) -> Div {
        let Some(status) = &page.current().status else {
            return div();
        };
        let (title, detail, next) = match self.step {
            Step::Identity => (
                if status.config.is_some() {
                    "Edit Slack settings"
                } else {
                    "Connect Slack"
                },
                "1 of 3  ·  Verify the app and its owner",
                "Test connection",
            ),
            Step::Access => (
                "Choose access",
                "2 of 3  ·  Choose where gratefulagents can work",
                "Continue",
            ),
            Step::Review => (
                "Review Slack settings",
                "3 of 3  ·  Confirm access and defaults",
                if status.config.is_some() {
                    "Save changes"
                } else {
                    "Connect Slack"
                },
            ),
        };
        let body = match self.step {
            Step::Identity => self.identity(status, page.busy, cx),
            Step::Access => self.access(page.busy, cx),
            Step::Review => self.review(page, status, cx),
        };
        let destination = match self.place {
            Place::Here => "This Mac",
            Place::Cloud => "Cloud",
        };
        let parts =
            settings::pane(title, format!("{destination}  ·  {detail}"), None, cx).child(body);
        let ready = self.step != Step::Access
            || self
                .choices
                .as_ref()
                .is_some_and(|view| view.read(cx).ready());
        let buttons = h_flex()
            .gap_2()
            .child(
                Button::new("cancel-slack")
                    .small()
                    .ghost()
                    .label("Cancel")
                    .disabled(page.busy)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.reset();
                        this.load(window, cx);
                        cx.notify();
                    })),
            )
            .child(div().flex_1())
            .when(self.step == Step::Identity, |row| {
                row.child(theme::note(cx).child("Testing won’t save tokens."))
            })
            .when(self.step == Step::Review, |row| {
                row.child(theme::note(cx).child(match self.place {
                    Place::Here => "Tokens in Keychain.",
                    Place::Cloud => "Encrypted on your server.",
                }))
            })
            .when(self.step != Step::Identity, |buttons| {
                buttons.child(
                    Button::new("back-slack")
                        .small()
                        .outline()
                        .label("Back")
                        .disabled(page.busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.scroll.set_offset(Point::default());
                            this.change(cx, |e| {
                                e.step = match e.step {
                                    Step::Review => Step::Access,
                                    _ => Step::Identity,
                                }
                            });
                        })),
                )
            })
            .child(
                Button::new("next-slack")
                    .small()
                    .primary()
                    .label(if page.busy { "Working…" } else { next })
                    .disabled(page.busy || !ready || !page.available())
                    .on_click(cx.listener(|this, _, window, cx| this.next(window, cx))),
            );
        let problem = if page.available() {
            page.problem.clone()
        } else {
            Some("Waiting for your cloud server…".into())
        };
        let footer = v_flex()
            .flex_none()
            .w_full()
            .border_t_1()
            .border_color(cx.theme().border)
            .py_3()
            .px(px(28.))
            .gap_2()
            .children(problem.map(|p| theme::note(cx).text_color(cx.theme().danger).child(p)))
            .child(buttons);
        v_flex()
            .size_full()
            .child(div().flex_1().min_h_0().child(settings::scroll(
                "slack-form",
                &page.scroll,
                parts,
            )))
            .child(footer)
    }
}

impl Integrations {
    fn change(&mut self, cx: &mut Cx, change: impl FnOnce(&mut Editor)) {
        if let Some(editor) = &mut self.editor {
            change(editor);
            self.problem = None;
            cx.notify();
        }
    }

    fn next(&mut self, window: &mut Window, cx: &mut Cx) {
        let (Some(editor), Some(status)) = (&self.editor, &self.current().status) else {
            return;
        };
        match editor.step {
            Step::Identity => {
                let request = editor.probe(status, cx);
                let tokens = &request.tokens;
                if request.owner.is_empty()
                    || (status.config.is_none() && (tokens.app.is_empty() || tokens.bot.is_empty()))
                {
                    self.problem =
                        Some("Enter your member ID, app-level token and bot token.".into());
                    cx.notify();
                    return;
                }
                self.test(window, cx);
            }
            Step::Access => {
                self.scroll.set_offset(Point::default());
                self.change(cx, |e| e.step = Step::Review);
            }
            Step::Review => match editor.update(status, cx) {
                Ok((update, app_id)) => self.save(update, app_id, window, cx),
                Err(why) => {
                    self.problem = Some(why.into());
                    cx.notify();
                }
            },
        }
    }
}

fn field(label: &'static str, state: &Field, disabled: bool) -> Div {
    v_flex()
        .gap(px(5.))
        .min_w_0()
        .child(div().text_size(px(13.)).font_medium().child(label))
        .child(Input::new(state).aria_label(label).disabled(disabled))
}

fn disclosure(id: &'static str, label: &'static str, shown: bool) -> Button {
    Button::new(id).small().ghost().label(label).icon(if shown {
        IconName::ChevronDown
    } else {
        IconName::ChevronRight
    })
}

fn toggle(id: &'static str, label: &'static str, on: bool, disabled: bool) -> Switch {
    Switch::new(id)
        .label(label)
        .accessibility_label(label)
        .checked(on)
        .disabled(disabled)
}

#[cfg(test)]
mod tests {
    use super::{Config, Place, Status, initial};

    #[test]
    fn head_is_only_the_default_for_new_local_connections() {
        let mut status = Status::default();
        assert_eq!(initial(&status, Place::Here).branch, "HEAD");
        assert_eq!(initial(&status, Place::Cloud).branch, "main");
        let saved = Config {
            branch: "stable".into(),
            commanders: vec!["U2".into()],
            code: true,
            ..Config::default()
        };
        status.config = Some(saved.clone());
        let local = initial(&status, Place::Here);
        assert_eq!(local.branch, "stable");
        assert!(local.commanders.is_empty());
        assert!(local.code);
        assert_eq!(initial(&status, Place::Cloud), saved);
    }
}
