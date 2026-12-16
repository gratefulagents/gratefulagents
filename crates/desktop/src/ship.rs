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
use runner_core::github::{self, Api, Checks, NewPull, Pull, SITE};
use service::{Remote, Shipping};

use crate::review::Review;
use crate::theme;

/// A pull request of the run's branch, and how its checks stand.
pub struct Pulled {
    pub pull: Pull,
    pub checks: Option<Checks>,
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
        let to_commit = shipping.changed.len() - shipping.left.len();
        let mut said = match &shipping.branch {
            Some(branch) => format!("On {branch}"),
            None => "On no branch yet".to_owned(),
        };
        if let Some(remote) = shipping
            .remote
            .as_ref()
            .filter(|_| shipping.branch.is_some())
        {
            said.push_str(&match shipping.ahead {
                Some(0) => format!(", all pushed to {}", remote.name),
                Some(1) => format!(", 1 commit not pushed to {}", remote.name),
                Some(many) => format!(", {many} commits not pushed to {}", remote.name),
                None => format!(", not pushed to {} yet", remote.name),
            });
        }
        let pushable =
            shipping.branch.is_some() && shipping.remote.is_some() && shipping.ahead != Some(0);
        // Not from a fork, where it would be opened in the fork.
        let follows = shipping
            .remote
            .as_ref()
            .is_some_and(|remote| remote.follows);
        let pull_offered = self.pulled.is_none()
            && shipping.ahead == Some(0)
            && shipping.branch != shipping.base
            && follows
            && github_name(shipping).is_some();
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
                .child(theme::note(cx).flex_1().min_w_0().truncate().child(said))
                .children(pulled)
                .when(to_commit > 0, |this| {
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
                .when(pushable && to_commit == 0, |this| {
                    this.child(
                        Button::new("push")
                            .outline()
                            .xsmall()
                            .label("Push…")
                            .disabled(working)
                            .on_click(cx.listener(|this, _, window, cx| this.ask_push(window, cx))),
                    )
                })
                .when(pull_offered && to_commit == 0, |this| {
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
        let about = SharedString::from(what_commits(&shipping));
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
        let (Some(branch), Some(remote)) = (&shipping.branch, &shipping.remote) else {
            return;
        };
        let commits = match shipping.ahead {
            Some(1) => "1 commit on ".to_owned(),
            Some(many) => format!("{many} commits on "),
            None => String::new(),
        };
        let words = SharedString::from(what_pushes(&shipping, branch, remote, &commits));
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
        let (Some(branch), Some(name)) = (shipping.branch.clone(), github_name(&shipping)) else {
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
    let name = github_name(shipping)?;
    let branch = shipping.branch.as_ref()?;
    shipping.ahead?;
    let token = match runs.cloud().borrow_github().await {
        Ok(Some(github)) => github.token,
        _ => String::new(),
    };
    let api = Api::new(github::API).ok()?;
    let owner = name.split('/').next()?;
    let pull = api.pull_from(&token, &name, owner, branch).await.ok()??;
    let checks = api.checks(&token, &name, &pull.head.sha).await.ok();
    Some(Pulled { pull, checks })
}

/// The repository on GitHub the work is pushed to, such as `acme/web`.
fn github_name(shipping: &Shipping) -> Option<String> {
    let url = crate::git::public(shipping.remote.as_ref()?.urls.first()?)?;
    url.starts_with(&format!("{SITE}/"))
        .then(|| crate::git::name(&url).to_owned())
}

/// How the checks stand, in a few words.
fn checked(checks: Checks) -> String {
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

/// What the user is told before committing.
fn what_commits(shipping: &Shipping) -> String {
    let who = match &shipping.author {
        Some(author) => format!("as {author}"),
        None => "as you, once Git knows your name and email".into(),
    };
    let mut words = match shipping.copy {
        true => format!(
            "Commits all of the copy’s work to the branch below, {who}. Your own folder stays \
             as it is."
        ),
        false => {
            let count = shipping.changed.len() - shipping.left.len();
            let files = match count {
                1 => "1 file".to_owned(),
                many => format!("{many} files"),
            };
            let branch = shipping.branch.as_deref().unwrap_or("what is checked out");
            format!("Commits {files} the run changed to {branch} in your folder, {who}.")
        }
    };
    if !shipping.left.is_empty() {
        words.push_str(&format!(
            " {} also had changes that are not the run's alone, yours or another run's, so they \
             are left for you to commit.",
            shipping.left.join(", ")
        ));
    }
    words.push_str(
        " Your Git hooks do not run, as they could start what the agent changed outside its \
         limits.",
    );
    if shipping.signs {
        words.push_str(" You have Git sign your commits, but this one is not signed.");
    }
    words
}

/// What the user is told before pushing `commits` on `branch` to `remote`.
fn what_pushes(shipping: &Shipping, branch: &str, remote: &Remote, commits: &str) -> String {
    let at = match &remote.urls[..] {
        [one] => format!("at {one}"),
        all => format!("at each of {}", all.join(", ")),
    };
    let head = shipping
        .head
        .as_deref()
        .map_or("", |head| &head[..head.len().min(8)]);
    format!(
        "Sends {commits}{branch}, as at commit {head}, to the branch {} on {}, {at}. It uses \
         your own Git sign-in, but your Git hooks do not run, so a pre-push hook does not \
         either.",
        remote.branch, remote.name
    )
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
    use service::{Remote, Shipping};

    use super::{checked, github_name, what_commits, what_pushes};

    #[test]
    fn what_goes_where_is_said_before_committing() {
        let mut shipping = Shipping {
            branch: Some("feature".into()),
            author: Some("Ada <ada@example.com>".into()),
            changed: vec!["README.md".into(), "a.rs".into(), "b.rs".into()],
            left: vec!["README.md".into()],
            ..Shipping::default()
        };
        let words = what_commits(&shipping);
        assert!(
            words.starts_with("Commits 2 files the run changed to feature"),
            "{words}"
        );
        assert!(words.contains("as Ada <ada@example.com>"), "{words}");
        assert!(
            words.contains("README.md also had changes that are not the run's alone"),
            "{words}"
        );
        assert!(words.contains("hooks do not run"), "{words}");
        shipping.copy = true;
        shipping.left.clear();
        assert!(what_commits(&shipping).contains("all of the copy’s work"));

        shipping.signs = true;
        assert!(what_commits(&shipping).contains("this one is not signed"));

        let remote = Remote {
            name: "origin".into(),
            urls: vec!["git@github.com:acme/web.git".into()],
            branch: "feature".into(),
            follows: true,
        };
        shipping.remote = Some(remote.clone());
        shipping.head = Some("0123456789abcdef".into());
        assert_eq!(github_name(&shipping).as_deref(), Some("acme/web"));
        let words = what_pushes(&shipping, "feature", &remote, "1 commit on ");
        assert!(words.starts_with("Sends 1 commit on feature, as at commit 01234567, to the branch feature on origin, at git@github.com:acme/web.git"), "{words}");
        assert!(words.contains("pre-push hook does not"), "{words}");
        let mut two = remote.clone();
        two.urls.push("https://gitlab.com/acme/web".into());
        let words = what_pushes(&shipping, "feature", &two, "");
        assert!(
            words.contains("at each of git@github.com:acme/web.git, https://gitlab.com/acme/web")
        );
        shipping.remote.as_mut().unwrap().urls = vec!["https://gitlab.com/acme/web".into()];
        assert_eq!(github_name(&shipping), None);
        let checks = Checks {
            passed: 2,
            failed: 0,
            running: 1,
        };
        assert_eq!(checked(checks), "Checks: 2 passed, 1 running");
        assert_eq!(checked(Checks::default()), "No checks");
    }
}
