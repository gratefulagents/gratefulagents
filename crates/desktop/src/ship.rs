//! Committing what a run changed, pushing it, and opening a pull request,
//! from the view of its changes. Each happens only by the user's own click,
//! once they have been shown what goes where.

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _, h_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::github::{self, Api, Checks, NewPull, Pull, PullState};
use service::Shipping;

use crate::review::Review;
use crate::theme;

/// A pull request and how its checks stand.
pub struct Pulled {
    pub pull: Pull,
    pub checks: Option<Checks>,
}

impl Pulled {
    pub async fn read(api: &Api, token: &str, name: &str, pull: Pull) -> Self {
        let checks = match pull.state {
            PullState::Open => api.checks(token, name, &pull.head.sha).await.ok(),
            PullState::Closed => None,
        };
        Self { pull, checks }
    }
}

impl Review {
    /// Read again where the work stands, and its pull request if it has one.
    pub(crate) fn read_shipping(&mut self, cx: &mut Context<Self>) {
        let (runs, run) = (self.runs.clone(), self.run.clone());
        let read = tokio::spawn(async move {
            let shipping = runs.shipping(&run).await?;
            let pulled = pulled(&runs, &shipping).await;
            anyhow::Ok((shipping, pulled))
        });
        cx.spawn(async move |this, cx| {
            let read = read.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                // A run in the cloud says why there is none.
                if let Ok((shipping, pulled)) = read {
                    this.shipping = Some(shipping);
                    this.pulled = pulled;
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Where the work is, and what can be done with it next.
    pub(crate) fn render_ship(&self, cx: &mut Context<Self>) -> Option<Div> {
        let shipping = self.shipping.as_ref()?;
        let working = self.working;
        let pulled = self.pulled.as_ref().map(|pulled| {
            let url = pulled.pull.html_url.clone();
            h_flex()
                .gap_2()
                .child(
                    Button::new("pull")
                        .ghost()
                        .xsmall()
                        .icon(theme::icon(Extra::GitPullRequest, cx).xsmall())
                        .label(format!("Pull request #{}", pulled.pull.number))
                        .tooltip("Open it on GitHub")
                        .on_click(move |_, _, cx| cx.open_url(&url)),
                )
                .children(
                    pulled
                        .checks
                        .map(|checks| theme::note(cx).child(checked(checks))),
                )
        });
        Some(
            h_flex()
                .flex_none()
                .px_4()
                .py_1()
                .gap_3()
                .border_b_1()
                .border_color(cx.theme().border)
                .text_sm()
                .child(theme::icon(Extra::GitBranch, cx))
                .child(
                    theme::note(cx)
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(shipping.told()),
                )
                .children(pulled)
                .when(shipping.can_commit(), |this| {
                    this.child(
                        Button::new("commit")
                            .outline()
                            .xsmall()
                            .label("Commit…")
                            .disabled(working)
                            .tooltip("Commit the run’s work, as you")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.ask_commit(window, cx)),
                            ),
                    )
                })
                .when(shipping.can_push(), |this| {
                    this.child(
                        Button::new("push")
                            .outline()
                            .xsmall()
                            .label("Push…")
                            .disabled(working)
                            .on_click(cx.listener(|this, _, window, cx| this.ask_push(window, cx))),
                    )
                })
                .when(self.pulled.is_none() && shipping.can_pull(), |this| {
                    this.child(
                        Button::new("open-pull")
                            .outline()
                            .xsmall()
                            .label("Open a pull request…")
                            .on_click(cx.listener(|this, _, window, cx| this.ask_pull(window, cx))),
                    )
                }),
        )
    }

    fn ask_commit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shipping) = self.shipping.clone() else {
            return;
        };
        let about = SharedString::from(shipping.what_commits());
        // Exactly these, or nothing if they are not so any more.
        let files: Vec<String> = service::committed(&shipping).into_iter().cloned().collect();
        let message = cx.new(|cx| {
            let mut message = TextareaState::new(window, cx).auto_grow(2, 8);
            message.set_value(self.title.clone(), window, cx);
            message
        });
        let branch = shipping.copy.then(|| {
            let name = shipping.branch_name.clone().unwrap_or_default();
            cx.new(|cx| InputState::new(window, cx).default_value(name))
        });
        let first = Cell::new(true);
        let this = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, window, cx| {
            if first.replace(false) {
                message.update(cx, |message, cx| message.focus(window, cx));
            }
            let (this, typed, named) = (this.clone(), message.clone(), branch.clone());
            let files = files.clone();
            dialog
                .title("Commit the run’s work")
                .w(px(480.))
                .child(theme::note(cx).pb_2().child(about.clone()))
                .child(
                    div()
                        .p_2()
                        .rounded(cx.theme().radius)
                        .border_1()
                        .border_color(cx.theme().input)
                        .child(
                            Textarea::new(&message)
                                .appearance(false)
                                .aria_label("Message"),
                        ),
                )
                .children(branch.as_ref().map(|branch| {
                    div()
                        .pt_2()
                        .child(theme::note(cx).pb_1().child("Branch"))
                        .child(Input::new(branch).aria_label("Branch"))
                }))
                .footer(footer("Commit"))
                .on_ok(move |_, _, cx| {
                    let message = typed.read(cx).value().trim().to_owned();
                    let branch = named
                        .as_ref()
                        .map(|named| named.read(cx).value().trim().to_owned());
                    if message.is_empty() || branch.as_ref().is_some_and(String::is_empty) {
                        return false;
                    }
                    let files = files.clone();
                    this.update(cx, |this, cx| this.commit(message, branch, files, cx))
                        .ok();
                    true
                })
        });
    }

    fn commit(
        &mut self,
        message: String,
        branch: Option<String>,
        files: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let (runs, run) = (self.runs.clone(), self.run.clone());
        let done =
            tokio::spawn(
                async move { runs.commit(&run, &message, branch.as_deref(), &files).await },
            );
        self.after(done, cx);
    }

    fn ask_push(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shipping) = self.shipping.clone() else {
            return;
        };
        let (Some(branch), Some(words)) = (&shipping.branch, shipping.what_pushes()) else {
            return;
        };
        let words = SharedString::from(words);
        let title = SharedString::from(format!("Push {branch}?"));
        let this = cx.entity().downgrade();
        let shown = shipping.clone();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let (this, shown) = (this.clone(), shown.clone());
            dialog
                .title(title.clone())
                .description(words.clone())
                .ok_text("Push")
                .show_cancel(true)
                .on_ok(move |_, _, cx| {
                    let shown = shown.clone();
                    this.update(cx, |this, cx| this.push(shown, cx)).ok();
                    true
                })
        });
    }

    fn push(&mut self, shown: Shipping, cx: &mut Context<Self>) {
        let (runs, run) = (self.runs.clone(), self.run.clone());
        let done = tokio::spawn(async move { runs.push(&run, &shown).await.map(drop) });
        self.after(done, cx);
    }

    fn ask_pull(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shipping) = self.shipping.clone() else {
            return;
        };
        let (Some(branch), Some(name)) = (shipping.branch.clone(), shipping.github()) else {
            return;
        };
        let base = shipping.base.clone().unwrap_or_else(|| "main".into());
        let about = SharedString::from(format!(
            "Opens a pull request on {name} from {branch} into {base}, with your GitHub token."
        ));
        let title = cx.new(|cx| InputState::new(window, cx).default_value(self.title.clone()));
        let body = cx.new(|cx| TextareaState::new(window, cx).auto_grow(3, 10));
        let first = Cell::new(true);
        let this = cx.entity().downgrade();
        let wanted = Rc::new((name, branch, base));
        window.open_dialog(cx, move |dialog, window, cx| {
            if first.replace(false) {
                title.update(cx, |title, cx| title.focus(window, cx));
            }
            let (this, titled, said, wanted) =
                (this.clone(), title.clone(), body.clone(), wanted.clone());
            dialog
                .title("Open a pull request")
                .w(px(480.))
                .child(theme::note(cx).pb_2().child(about.clone()))
                .child(Input::new(&title).aria_label("Title"))
                .child(
                    div()
                        .mt_2()
                        .p_2()
                        .rounded(cx.theme().radius)
                        .border_1()
                        .border_color(cx.theme().input)
                        .child(
                            Textarea::new(&body)
                                .appearance(false)
                                .aria_label("What it does"),
                        ),
                )
                .footer(footer("Open"))
                .on_ok(move |_, _, cx| {
                    let title = titled.read(cx).value().trim().to_owned();
                    if title.is_empty() {
                        return false;
                    }
                    let new = NewPull {
                        title,
                        body: said.read(cx).value().trim().to_owned(),
                        head: wanted.1.clone(),
                        base: wanted.2.clone(),
                    };
                    let name = wanted.0.clone();
                    this.update(cx, |this, cx| this.open_pull(name, new, cx))
                        .ok();
                    true
                })
        });
    }

    fn open_pull(&mut self, name: String, new: NewPull, cx: &mut Context<Self>) {
        let runs = self.runs.clone();
        let done = tokio::spawn(async move {
            let github = runs.cloud().borrow_github().await?;
            let github = github.ok_or_else(|| {
                anyhow::anyhow!(
                    "Add a GitHub token under Cloud first: pull requests are opened with it."
                )
            })?;
            let api = Api::new(github::API)?;
            api.open_pull(&github.token, &name, &new).await?;
            anyhow::Ok(())
        });
        self.after(done, cx);
    }

    /// When `work` is done, show how it went and read all again.
    fn after(
        &mut self,
        work: tokio::task::JoinHandle<anyhow::Result<impl Send + 'static>>,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let done = work.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                this.problem = done.err().map(|error| format!("{error:#}").into());
                this.read_again(cx);
            })
            .ok();
        })
        .detach();
    }
}

/// The open pull request of the branch, if it is on GitHub and has one.
async fn pulled(runs: &crate::runs::Runs, shipping: &Shipping) -> Option<Pulled> {
    let name = shipping.github()?;
    let branch = shipping.branch.as_ref()?;
    shipping.ahead?;
    let token = match runs.cloud().borrow_github().await {
        Ok(Some(github)) => github.token,
        _ => String::new(),
    };
    let api = Api::new(github::API).ok()?;
    let owner = name.split('/').next()?;
    let pull = api.pull_from(&token, &name, owner, branch).await.ok()??;
    Some(Pulled::read(&api, &token, &name, pull).await)
}

/// How the checks stand, in a few words.
pub(crate) fn checked(checks: Checks) -> String {
    let Checks {
        passed,
        failed,
        running,
    } = checks;
    let parts = [(passed, "passed"), (failed, "failed"), (running, "running")];
    let parts: Vec<String> = parts
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, what)| format!("{count} {what}"))
        .collect();
    match parts.is_empty() {
        true => "No checks".into(),
        false => format!("Checks: {}", parts.join(", ")),
    }
}

/// Cancel and `ok`, each as wide as its words.
fn footer(ok: &'static str) -> DialogFooter {
    DialogFooter::new()
        .child(
            div()
                .flex_none()
                .child(DialogClose::new().trigger(|button| button.outline().label("Cancel"))),
        )
        .child(
            div()
                .flex_none()
                .child(DialogAction::new().child(Button::new("agree").primary().label(ok))),
        )
}

#[cfg(test)]
mod tests {
    use runner_core::github::Checks;

    use super::checked;

    #[test]
    fn checks_are_counted_by_how_they_stand() {
        let checks = Checks {
            passed: 2,
            failed: 0,
            running: 1,
        };
        assert_eq!(checked(checks), "Checks: 2 passed, 1 running");
        assert_eq!(checked(Checks::default()), "No checks");
    }
}
