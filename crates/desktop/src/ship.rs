//! Committing what a run changed, pushing it, and opening a pull request,
//! from the view of its changes: a way out of this Mac, with the next step as
//! the one button on it. Each happens only by the user's own click, once they
//! have been shown what goes where.

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::github::{self, Api, Checks, NewPull, Pull, PullState};
use runner_core::tools::visible;
use runner_core::words::sentence;
use service::Shipping;

use crate::review::{self, Review};
use crate::theme::{self, Spinner};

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

    /// How it stands itself, in a word.
    pub fn state(&self) -> &'static str {
        match self.pull.state {
            PullState::Closed if self.pull.merged => "Merged",
            PullState::Closed => "Closed",
            PullState::Open if self.pull.draft => "Draft",
            PullState::Open => "Open",
        }
    }
}

/// A step of the work on its way out of this Mac.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Step {
    Commit,
    Push,
    Pull,
    Checks,
}

/// Whether the work is past a step, or that is what the user can do next.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stands {
    Done,
    Next,
    Ahead,
}

/// The steps of the work, as far as they are known: where it is pushed and
/// whether that can have pull requests. `own` is whether the run changed
/// anything itself, and `pulled` whether the branch has a pull request.
fn way(shipping: &Shipping, own: bool, pulled: bool) -> Vec<(Step, Stands)> {
    let mut way = Vec::new();
    if shipping.can_commit() {
        way.push((Step::Commit, Stands::Next));
    } else if !shipping.left.is_empty() {
        way.push((Step::Commit, Stands::Ahead));
    } else if own {
        way.push((Step::Commit, Stands::Done));
    }
    let (Some(branch), Some(remote)) = (&shipping.branch, &shipping.remote) else {
        return way;
    };
    way.push(match shipping.ahead {
        _ if shipping.can_push() => (Step::Push, Stands::Next),
        Some(0) if !shipping.can_commit() => (Step::Push, Stands::Done),
        _ => (Step::Push, Stands::Ahead),
    });
    // As for [`Shipping::can_pull`], once all is pushed.
    let pulls = remote.follows && shipping.github().is_some();
    if pulled || pulls && shipping.base.as_ref() != Some(branch) {
        way.push(match pulled {
            true => (Step::Pull, Stands::Done),
            false if shipping.can_pull() => (Step::Pull, Stands::Next),
            false => (Step::Pull, Stands::Ahead),
        });
        way.push(match pulled {
            true => (Step::Checks, Stands::Done),
            false => (Step::Checks, Stands::Ahead),
        });
    }
    way
}

/// Where the work stands on its `way`, in words: how far it got, and on which
/// branch. `pulled` is the number of its pull request, if it has one.
fn stands(shipping: &Shipping, way: &[(Step, Stands)], pulled: Option<u64>) -> String {
    let next = way.iter().find(|(_, stands)| *stands == Stands::Next);
    let words = match (next.map(|(step, _)| step), pulled) {
        (Some(Step::Commit), _) => "not committed yet".into(),
        (Some(Step::Push), _) => "not pushed yet".into(),
        (_, Some(number)) => format!("in pull request #{number}"),
        _ if way.contains(&(Step::Commit, Stands::Ahead)) => "left for you to commit".into(),
        _ if way.contains(&(Step::Push, Stands::Done)) => "committed and pushed".into(),
        _ => "committed".into(),
    };
    match &shipping.branch {
        Some(branch) => format!("On {branch}, {words}"),
        None => sentence(&words),
    }
}

/// What a commit for a run called `title` is called at first: without a full
/// stop, and if the title was cut off, its first sentence if that is whole.
fn subject(title: &str) -> &str {
    let cut = title.strip_suffix('…').and_then(|cut| cut.split_once(". "));
    let whole = cut.map_or(title, |(first, _)| first);
    whole.strip_suffix('.').unwrap_or(whole)
}

impl Review {
    /// Read again where the work stands, and if `ask`, its pull request.
    pub(crate) fn read_shipping(&mut self, ask: bool, cx: &mut Context<Self>) {
        let (runs, run) = (self.runs.clone(), self.run.clone());
        // What was being done is over, so this tells what came of it.
        let over = ask && self.sending.is_some_and(|(_, over)| over);
        let read = tokio::spawn(async move {
            let shipping = runs.shipping(&run).await?;
            let pulled = match ask {
                true => Some(pulled(&runs, &shipping).await),
                false => None,
            };
            anyhow::Ok((shipping, pulled))
        });
        cx.spawn(async move |this, cx| {
            let read = read.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                // A run in the cloud says why there is none.
                if let Ok((shipping, pulled)) = read {
                    let was = this.shipping.replace(shipping);
                    let branch = |one: &Option<Shipping>| one.as_ref()?.branch.clone();
                    match pulled {
                        Some(pulled) => this.pulled = pulled,
                        // That of another branch is not this one's.
                        None if branch(&was) != branch(&this.shipping) => this.pulled = None,
                        None => {}
                    }
                }
                if over {
                    this.sending = None;
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The pull request of the run's branch, and the repository it is in.
    pub(crate) fn pull(&self) -> Option<(String, &Pulled)> {
        Some((self.shipping.as_ref()?.github()?, self.pulled.as_ref()?))
    }

    /// Where the work of the run stands, in a line.
    pub(crate) fn stands(&self) -> Option<String> {
        let shipping = self.shipping.as_ref()?;
        if !self.changed_itself() {
            return Some(match self.files().len() {
                1 => "You or another run changed it".into(),
                _ => "You or another run changed them".into(),
            });
        }
        let way = way(shipping, true, self.pulled.is_some());
        let pulled = self.pulled.as_ref().map(|pulled| pulled.pull.number);
        Some(stands(shipping, &way, pulled))
    }

    /// The way of the work out of this Mac: what of it is done, the next step,
    /// which is the only button, and what is ahead. None if nothing of it has
    /// anywhere to go. If that gets `tight`, a mark alone says what is done. It
    /// leaves out the checks where the pull request `told` of them already.
    pub(crate) fn render_way(
        &self,
        tight: bool,
        told: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let shipping = self.shipping.as_ref()?;
        let mut way = way(shipping, self.changed_itself(), self.pulled.is_some());
        let goes = |(step, stands): &(Step, Stands)| {
            *stands == Stands::Next || (*step, *stands) == (Step::Pull, Stands::Done)
        };
        if !self.changed_itself() && !way.iter().any(goes) {
            return None;
        }
        way.retain(|(step, _)| !told || *step != Step::Checks);
        let theme = cx.theme();
        let (muted, ahead) = (theme.muted_foreground, theme.input);
        let mut said = Vec::new();
        let mut line: Vec<AnyElement> = Vec::new();
        let mut before = None;
        for (step, stands) in way {
            if let Some(before) = before.replace(stands) {
                let gone = before == Stands::Done && stands == Stands::Done;
                let leg = div().flex_1().min_w(px(8.)).max_w(px(40.)).h_px();
                let leg = leg.bg(match gone {
                    true => muted.opacity(0.6),
                    false => ahead,
                });
                line.push(leg.into_any_element());
            }
            let (words, stop) = self.render_step(step, stands, tight, cx);
            said.push(words.to_string());
            line.push(stop);
        }
        Some(
            h_flex()
                .id("way")
                .role(Role::Group)
                .aria_label(said.join(", "))
                .h(px(24.))
                .gap(px(8.))
                .text_size(theme::SMALL)
                .text_color(muted)
                .children(line)
                .into_any_element(),
        )
    }

    /// One step of it, and what it says.
    fn render_step(
        &self,
        step: Step,
        stands: Stands,
        tight: bool,
        cx: &mut Context<Self>,
    ) -> (SharedString, AnyElement) {
        let busy = self.sending.is_some_and(|(sending, _)| sending == step);
        let working = self.working;
        let wait = "Wait until the run is done, or stop it";
        let button =
            |id: &'static str, words: &'static str| Button::new(id).primary().small().label(words);
        let words: SharedString = match (step, stands) {
            (Step::Commit, _) if busy => "Committing…".into(),
            (Step::Push, _) if busy => "Pushing…".into(),
            (Step::Pull, _) if busy => "Opening a pull request…".into(),
            (Step::Commit, Stands::Next) => {
                let commit = button("commit", "Commit…")
                    .disabled(working)
                    .tooltip(match working {
                        true => wait,
                        false => "Commit the run’s work, as you",
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.ask_commit(window, cx)));
                return ("Commit next".into(), commit.into_any_element());
            }
            (Step::Push, Stands::Next) => {
                let push = button("push", "Push…")
                    .disabled(working)
                    .tooltip(match working {
                        true => wait,
                        false => "Push the branch, with your own Git sign-in",
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.ask_push(window, cx)));
                return ("Push next".into(), push.into_any_element());
            }
            (Step::Pull, Stands::Next) => {
                let open = button("open-pull", "Open a pull request…")
                    .on_click(cx.listener(|this, _, window, cx| this.ask_pull(window, cx)));
                return ("Open a pull request next".into(), open.into_any_element());
            }
            (Step::Commit, Stands::Done) => "Committed".into(),
            (Step::Push, Stands::Done) => "Pushed".into(),
            (Step::Commit, Stands::Ahead) => "Commit".into(),
            (Step::Push, Stands::Ahead) => "Push".into(),
            (Step::Pull, Stands::Ahead) => "Pull request".into(),
            (Step::Checks, Stands::Ahead | Stands::Next) => "Checks".into(),
            (Step::Pull, Stands::Done) => match &self.pulled {
                Some(pulled) => format!("Pull request #{}", pulled.pull.number).into(),
                None => "Pull request".into(),
            },
            (Step::Checks, Stands::Done) => match self.checks() {
                Some(checks) => in_short(checks).into(),
                None => "Checks".into(),
            },
        };
        let theme = cx.theme();
        let done = theme::icon(IconName::Check, cx).into_any_element();
        let (mark, color) = match (step, stands) {
            _ if busy => (Spinner::new().xsmall().into_any_element(), theme.foreground),
            (_, Stands::Ahead | Stands::Next) => (
                theme::icon(Extra::Circle, cx).into_any_element(),
                theme.muted_foreground,
            ),
            (Step::Checks, _) => match self.checks() {
                Some(checks) if !checks.failed.is_empty() => {
                    let cross = theme::icon(IconName::CircleX, cx).text_color(theme.danger);
                    (cross.into_any_element(), theme.danger)
                }
                Some(checks) if checks.running > 0 => {
                    let spinner = Spinner::new().xsmall().into_any_element();
                    (spinner, theme.muted_foreground)
                }
                Some(checks) if checks.passed > 0 => {
                    let check = theme::icon(IconName::Check, cx).text_color(theme.success);
                    (check.into_any_element(), theme.muted_foreground)
                }
                _ => (
                    theme::icon(Extra::Circle, cx).into_any_element(),
                    theme.muted_foreground,
                ),
            },
            _ => (done, theme.muted_foreground),
        };
        let short = tight && stands == Stands::Done && matches!(step, Step::Commit | Step::Push);
        let stop = h_flex()
            .id(match step {
                Step::Commit => "committed",
                Step::Push => "pushed",
                Step::Pull => "pull",
                Step::Checks => "checks",
            })
            .flex_none()
            .gap(px(5.))
            .text_color(color)
            .child(mark)
            .when(!short, |this| this.child(words.clone()));
        let stop = match (step, &self.pulled) {
            (Step::Pull, Some(pulled)) => {
                let url = pulled.pull.html_url.clone();
                let label = format!("Open pull request #{} on GitHub", pulled.pull.number);
                stop.role(Role::Link)
                    .aria_label(label.clone())
                    .tab_index(0)
                    .h(px(22.))
                    .mx(px(-5.))
                    .px(px(4.))
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(transparent_black())
                    .cursor_pointer()
                    .hover(|this| this.bg(theme.list_hover).text_color(theme.foreground))
                    .focus_visible(|this| this.border_color(theme.ring))
                    .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
                    .on_click(move |_, _, cx| cx.open_url(&url))
            }
            _ if short => {
                let words = words.clone();
                stop.tooltip(move |window, cx| Tooltip::new(words.clone()).build(window, cx))
            }
            _ => stop,
        };
        (words, stop.into_any_element())
    }

    /// How the checks of the branch's pull request stand, if that is known.
    fn checks(&self) -> Option<&Checks> {
        self.pulled.as_ref()?.checks.as_ref()
    }

    /// Why all that is not committed is for the user to commit, if it is.
    pub(crate) fn render_left(&self, cx: &gpui_kit::App) -> Option<Div> {
        let shipping = self.shipping.as_ref()?;
        if shipping.can_commit() || shipping.left.is_empty() {
            return None;
        }
        let words = left(shipping);
        let icon = Icon::new(IconName::Info);
        Some(theme::notice(icon, cx.theme().muted_foreground, words, cx))
    }

    fn ask_commit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shipping) = self.shipping.clone() else {
            return;
        };
        // Exactly these, or nothing if they are not so any more.
        let files: Vec<String> = service::committed(&shipping).into_iter().cloned().collect();
        let many = match files.len() {
            1 => "1 file".to_owned(),
            many => format!("{many} files"),
        };
        let title = SharedString::from(match &shipping.branch {
            _ if shipping.copy => format!("Commit {many} to a branch"),
            Some(branch) => format!("Commit {many} to {branch}"),
            None => format!("Commit {many}"),
        });
        let shown: Vec<_> = files.iter().map(|file| self.changed(file)).collect();
        let author = match &shipping.author {
            Some(author) => SharedString::from(author),
            None => "You, once Git knows your name and email".into(),
        };
        let mut notes = Vec::new();
        if shipping.copy {
            notes.push("Your own folder stays as it is.".to_owned());
        } else {
            let others = self.files().iter().filter(|file| file.others);
            let others = others.filter(|file| !shipping.changed.contains(&file.path));
            match &others.collect::<Vec<_>>()[..] {
                [] => {}
                [one] => notes.push(format!(
                    "{} is not in it, as you or another run changed that.",
                    visible(&one.path)
                )),
                many => notes.push(format!(
                    "{} files are not in it, as you or another run changed those.",
                    many.len()
                )),
            }
        }
        if !shipping.left.is_empty() {
            notes.push(left(&shipping));
        }
        notes.push(
            "Your Git hooks do not run, as they could start what the agent changed outside its \
             limits."
                .to_owned(),
        );
        if shipping.signs {
            notes.push("You have Git sign your commits, but this one is not signed.".to_owned());
        }
        let notes = SharedString::from(notes.join(" "));
        let message = cx.new(|cx| {
            let mut message = TextareaState::new(window, cx).auto_grow(2, 8);
            message.set_value(subject(&self.title).to_owned(), window, cx);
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
            let list = v_flex()
                .id("files")
                .max_h(px(128.))
                .overflow_y_scroll()
                .px(px(10.))
                .py(px(4.))
                .rounded(cx.theme().radius)
                .border_1()
                .border_color(cx.theme().border)
                .bg(theme::well(cx))
                .children(shown.iter().map(|file| {
                    h_flex()
                        .flex_none()
                        .h(px(24.))
                        .gap(px(8.))
                        .child(review::path(&file.path, cx))
                        .children(review::became(file, cx))
                        .child(div().flex_1())
                        .child(review::how_much(file, cx))
                }));
            dialog
                .title(title.clone())
                .w(px(480.))
                .child(
                    v_flex()
                        .pt(px(4.))
                        .gap(px(14.))
                        .child(field(
                            "Message",
                            Textarea::new(&message).aria_label("Message"),
                            cx,
                        ))
                        .children(branch.as_ref().map(|branch| {
                            field("Branch", Input::new(branch).aria_label("Branch"), cx)
                        }))
                        .child(field("Files", list, cx))
                        .child(fact("By", author.clone(), cx))
                        .child(promise(notes.clone(), cx)),
                )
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
        self.after(Step::Commit, done, cx);
    }

    fn ask_push(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shipping) = self.shipping.clone() else {
            return;
        };
        let (Some(branch), Some(remote)) = (&shipping.branch, &shipping.remote) else {
            return;
        };
        let head = shipping.head.as_deref().unwrap_or_default();
        let head = &head[..head.len().min(8)];
        let from = match shipping.ahead {
            Some(1) => format!("{branch}, 1 commit, at {head}"),
            Some(many) => format!("{branch}, {many} commits, up to {head}"),
            None => format!("{branch}, up to commit {head}"),
        };
        let from = SharedString::from(from);
        let to = SharedString::from(format!("{} on {}", remote.branch, remote.name));
        let at: Vec<SharedString> = remote.urls.iter().map(SharedString::from).collect();
        let title = SharedString::from(format!("Push {branch} to {}?", remote.name));
        let this = cx.entity().downgrade();
        let shown = shipping.clone();
        window.open_alert_dialog(cx, move |dialog, _, cx| {
            let (this, shown) = (this.clone(), shown.clone());
            let at = at.iter().map(|url| theme::mono(cx).child(url.clone()));
            dialog
                .title(title.clone())
                .width(px(480.))
                .child(
                    v_flex()
                        .pt(px(4.))
                        .gap(px(14.))
                        .child(
                            v_flex()
                                .gap(px(4.))
                                .child(fact("From", from.clone(), cx))
                                .child(fact("To", to.clone(), cx))
                                .child(fact("At", v_flex().children(at), cx)),
                        )
                        .child(promise(
                            "It uses your own Git sign-in. Your Git hooks do not run, so a \
                             pre-push hook does not either.",
                            cx,
                        )),
                )
                .footer(footer("Push"))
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
        self.after(Step::Push, done, cx);
    }

    fn ask_pull(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shipping) = self.shipping.clone() else {
            return;
        };
        let (Some(branch), Some(name)) = (shipping.branch.clone(), shipping.github()) else {
            return;
        };
        let base = shipping.base.clone().unwrap_or_else(|| "main".into());
        let heading = SharedString::from(format!("Open a pull request on {name}"));
        let (from, into) = (SharedString::from(&branch), SharedString::from(&base));
        let subject = subject(&self.title).to_owned();
        let title = cx.new(|cx| InputState::new(window, cx).default_value(subject));
        let body = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(3, 10)
                .placeholder("What it does, and why")
        });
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
                .title(heading.clone())
                .w(px(480.))
                .child(
                    v_flex()
                        .pt(px(4.))
                        .gap(px(14.))
                        .child(
                            v_flex()
                                .gap(px(4.))
                                .child(fact("From", from.clone(), cx))
                                .child(fact("Into", into.clone(), cx)),
                        )
                        .child(field("Title", Input::new(&title).aria_label("Title"), cx))
                        .child(field(
                            "Description",
                            Textarea::new(&body).aria_label("What it does"),
                            cx,
                        ))
                        .child(promise("It is opened with your GitHub token.", cx)),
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
        self.after(Step::Pull, done, cx);
    }

    /// Until `work` is done the `step` it takes says so, and then what came
    /// of it, as all is read again.
    fn after(
        &mut self,
        step: Step,
        work: tokio::task::JoinHandle<anyhow::Result<impl Send + 'static>>,
        cx: &mut Context<Self>,
    ) {
        self.sending = Some((step, false));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let done = work.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                this.problem = done.err().map(|error| format!("{error:#}").into());
                this.sending = Some((step, true));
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

/// How the checks stand, each way counted.
pub(crate) fn checked(checks: &Checks) -> String {
    let parts = [
        (checks.passed, "passed"),
        (checks.failed.len(), "failed"),
        (checks.running, "running"),
    ];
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

/// How the checks stand, as what matters most of it: which failed, or else
/// how many of them passed by now.
pub(crate) fn in_short(checks: &Checks) -> String {
    let (passed, failed) = (checks.passed, checks.failed.len());
    let all = passed + failed + checks.running;
    let (count, how) = match failed {
        0 => (passed, "passed"),
        _ => (failed, "failed"),
    };
    match all {
        0 => "No checks".into(),
        1 if count == 1 => format!("1 check {how}"),
        all if count == all => format!("{all} checks {how}"),
        1 => "1 check running".into(),
        all => format!("{count} of {all} checks {how}"),
    }
}

/// Why the files of `shipping` that are left for the user are.
fn left(shipping: &Shipping) -> String {
    format!(
        "{} also had changes that are not the run’s alone, yours or another run’s, so they are \
         left for you to commit.",
        shipping.left.join(", ")
    )
}

/// Something to fill in or to look through, under what it is called.
fn field(name: &'static str, field: impl IntoElement, cx: &gpui_kit::App) -> Div {
    v_flex()
        .gap(px(6.))
        .child(theme::label(name, cx))
        .child(field)
}

/// Exactly what or where something is, in line with the others.
fn fact(name: &'static str, what: impl IntoElement, cx: &gpui_kit::App) -> Div {
    h_flex()
        .items_start()
        .gap(px(12.))
        .text_sm()
        .line_height(px(20.))
        .child(
            theme::label(name, cx)
                .flex_none()
                .w(px(36.))
                .line_height(px(20.)),
        )
        .child(div().flex_1().min_w_0().child(what))
}

/// What the user can count on once they agree.
fn promise(words: impl Into<SharedString>, cx: &gpui_kit::App) -> Div {
    theme::note(cx).line_height(px(17.)).child(words.into())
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
    use runner_core::github::{Check, Checks};
    use service::{Remote, Shipping};

    use super::{Stands, Step, checked, in_short, stands, subject, way};

    #[test]
    fn checks_are_counted_by_how_they_stand() {
        let mut checks = Checks {
            passed: 2,
            failed: Vec::new(),
            running: 1,
        };
        assert_eq!(checked(&checks), "Checks: 2 passed, 1 running");
        assert_eq!(in_short(&checks), "2 of 3 checks passed");
        checks.failed.push(Check {
            name: "Lint".into(),
            url: None,
        });
        assert_eq!(checked(&checks), "Checks: 2 passed, 1 failed, 1 running");
        assert_eq!(in_short(&checks), "1 of 4 checks failed");
        (checks.passed, checks.running) = (0, 0);
        assert_eq!(in_short(&checks), "1 check failed");
        assert_eq!(checked(&Checks::default()), "No checks");
        assert_eq!(in_short(&Checks::default()), "No checks");
    }

    #[test]
    fn one_step_is_next_and_only_what_is_known_is_ahead() {
        use Stands::{Ahead, Done, Next};
        use Step::{Checks, Commit, Pull, Push};
        let mut work = Shipping {
            branch: Some("main".into()),
            base: Some("main".into()),
            changed: vec!["a.rs".into(), "b.rs".into()],
            left: vec!["b.rs".into()],
            ..Shipping::default()
        };
        assert_eq!(way(&work, true, false), [(Commit, Next)]);
        work.remote = Some(Remote {
            name: "origin".into(),
            urls: vec!["https://github.com/acme/web.git".into()],
            branch: "main".into(),
            follows: true,
        });
        work.ahead = Some(0);
        assert_eq!(way(&work, true, false), [(Commit, Next), (Push, Ahead)]);
        // All that is left is the user's to commit.
        work.changed.remove(0);
        assert_eq!(way(&work, true, false), [(Commit, Ahead), (Push, Done)]);
        work.changed.clear();
        work.left.clear();
        // Nothing says that what others changed is committed.
        assert_eq!(way(&work, false, false), [(Push, Done)]);

        work.branch = Some("fix".into());
        work.ahead = None;
        let pushing = [(Commit, Done), (Push, Next), (Pull, Ahead), (Checks, Ahead)];
        assert_eq!(way(&work, true, false), pushing);
        work.ahead = Some(0);
        let opening = [(Commit, Done), (Push, Done), (Pull, Next), (Checks, Ahead)];
        assert_eq!(way(&work, true, false), opening);
        let open = [(Commit, Done), (Push, Done), (Pull, Done), (Checks, Done)];
        assert_eq!(way(&work, true, true), open);
        // More work after it was opened.
        work.changed.push("a.rs".into());
        let more = [(Commit, Next), (Push, Ahead), (Pull, Done), (Checks, Done)];
        assert_eq!(way(&work, true, true), more);
    }

    #[test]
    fn where_the_work_is_is_said_by_how_far_it_got() {
        let mut work = Shipping {
            branch: Some("fix".into()),
            base: Some("main".into()),
            changed: vec!["a.rs".into()],
            ..Shipping::default()
        };
        let said = |work: &Shipping, pulled: Option<u64>| {
            stands(work, &way(work, true, pulled.is_some()), pulled)
        };
        assert_eq!(said(&work, None), "On fix, not committed yet");
        work.left = work.changed.clone();
        assert_eq!(said(&work, None), "On fix, left for you to commit");
        (work.changed, work.left) = Default::default();
        assert_eq!(said(&work, None), "On fix, committed");
        work.remote = Some(Remote {
            name: "origin".into(),
            urls: vec!["https://github.com/acme/web.git".into()],
            branch: "fix".into(),
            follows: true,
        });
        assert_eq!(said(&work, None), "On fix, not pushed yet");
        work.ahead = Some(0);
        assert_eq!(said(&work, None), "On fix, committed and pushed");
        assert_eq!(said(&work, Some(7)), "On fix, in pull request #7");
        // A copy whose work is on no branch yet.
        let copy = Shipping {
            copy: true,
            changed: vec!["a.rs".into()],
            ..Shipping::default()
        };
        assert_eq!(said(&copy, None), "Not committed yet");
    }

    #[test]
    fn a_commit_starts_from_what_the_run_is_called() {
        assert_eq!(subject("Fix the clock"), "Fix the clock");
        assert_eq!(subject("Fix the clock."), "Fix the clock");
        let cut = "Make the menu easier to use. It lists every model, and…";
        assert_eq!(subject(cut), "Make the menu easier to use");
        assert_eq!(
            subject("One long sentence, and…"),
            "One long sentence, and…"
        );
    }
}
