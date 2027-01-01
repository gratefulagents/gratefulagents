//! How the commands that a run's agents left running are shown, and what one
//! printed. [`runner_core::told`] tells which there are.

use std::time::Duration;

use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::{ActiveTheme as _, v_flex};
use gpui_kit::*;
use runner_core::told::commands::plain;
pub use runner_core::told::commands::{Commands, Ran};

use crate::runs::{Place, RunId, Runs};
use crate::subagents::{State, Told};
use crate::theme;
use crate::transcript::Transcript;

/// What the row of `ran` says of it at `state`. What its agent said it does is
/// no proof of it, so the command shows under that.
pub fn told(ran: &Ran, state: &State) -> Told {
    let mut told = how(state);
    told.code = ran.name.as_ref().map(|_| ran.line.clone());
    if told.code.is_some() && *state != State::Working {
        told.words = format!("{} ·", told.words).into();
    }
    told
}

/// How one at `state` stands, in words.
pub fn how(state: &State) -> Told {
    let (words, failed) = match state {
        State::Working | State::Waiting => ("Running".into(), false),
        State::Done => ("Done".into(), false),
        State::Failed(how) => (how.clone(), true),
        State::Ended(how) => (how.clone(), false),
    };
    Told {
        words,
        code: None,
        failed,
    }
}

/// One command and what it printed, as the panel shows it: read again as long
/// as it runs, and followed at its end.
pub struct Output {
    pub call: String,
    shown: Entity<Transcript>,
    text: Option<SharedString>,
    /// The same as it is drawn, with an address in it in one piece.
    drawn: SharedString,
    /// Why this is not all it printed, if that is so.
    note: Option<SharedString>,
    scroll: ScrollHandle,
    _reading: Task<()>,
}

impl Output {
    pub fn new(
        runs: &Runs,
        shown: Entity<Transcript>,
        call: String,
        cx: &mut Context<Self>,
    ) -> Self {
        let run = shown.read(cx).run.clone();
        // One in the cloud is asked over the network, through its server.
        let every = Duration::from_millis(match run.place {
            Place::Here => 700,
            Place::Cloud => 3_000,
        });
        let runs = runs.clone();
        let reading = cx.spawn({
            let call = call.clone();
            async move |this, cx| {
                loop {
                    // From before it is read, so that its last words are.
                    let Ok(goes_on) = this.update(cx, |this, cx| this.goes_on(cx)) else {
                        return;
                    };
                    let read = read(runs.clone(), run.clone(), call.clone()).await;
                    let failed = read.is_err();
                    let told = this.update(cx, |this, cx| this.read(read, cx));
                    if told.is_err() || failed || !goes_on {
                        return;
                    }
                    cx.background_executor().timer(every).await;
                }
            }
        });
        let scroll = ScrollHandle::new();
        scroll.scroll_to_bottom();
        Self {
            call,
            shown,
            text: None,
            drawn: SharedString::default(),
            note: None,
            scroll,
            _reading: reading,
        }
    }

    fn goes_on(&self, cx: &App) -> bool {
        let found = self.shown.read(cx).command(&self.call);
        found.is_some_and(|(_, state)| state == State::Working)
    }

    fn read(&mut self, read: anyhow::Result<Option<String>>, cx: &mut Context<Self>) {
        let seen = || {
            let shown = self.shown.read(cx);
            let found = shown.command(&self.call);
            found.map_or(String::new(), |(ran, _)| ran.seen().to_owned())
        };
        let (text, note) = match read {
            Ok(Some(text)) => (text, None),
            Ok(None) => (seen(), Some("Only what the agent saw of it is left.")),
            Err(_) => (
                seen(),
                Some(
                    "The run’s machine in the cloud does not answer, so this is what the agent saw of it.",
                ),
            ),
        };
        let text = SharedString::from(plain(&text));
        let note = note.map(SharedString::from);
        if self.text.as_ref() != Some(&text) || self.note != note {
            // Stay at the end, unless the user scrolled up to read.
            let below = self.scroll.max_offset().y + self.scroll.offset().y;
            if below < px(24.) {
                self.scroll.scroll_to_bottom();
            }
            self.drawn = theme::unbroken(&text);
            self.text = Some(text);
            self.note = note;
            cx.notify();
        }
    }
}

async fn read(runs: Runs, run: RunId, call: String) -> anyhow::Result<Option<String>> {
    let read = tokio::spawn(async move { runs.printed(&run, &call).await });
    read.await.map_err(anyhow::Error::from).flatten()
}

impl Render for Output {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let shown = self.shown.read(cx);
        let found = shown.command(&self.call);
        let goes_on = matches!(found, Some((_, State::Working)));
        let command = found.map(|(ran, _)| theme::unbroken(&ran.command));
        // One in the cloud is a while away. One here is there at once.
        let away = shown.run.place == Place::Cloud;
        let theme = cx.theme();
        let said = |words: &'static str| {
            let words = theme::note(cx).px(px(12.)).py(px(9.)).child(words);
            words.into_any_element()
        };
        let printed = match &self.text {
            None if away => said("Reading what it printed…"),
            None => div().h(px(36.)).into_any_element(),
            Some(text) if text.is_empty() => said(match goes_on {
                true => "Nothing printed yet",
                false => "It printed nothing",
            }),
            Some(text) => {
                let printed = theme::mono(cx)
                    .id("output")
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .pl(px(12.))
                    // The button over it hides none of it.
                    .pr(px(40.))
                    .py(px(9.))
                    .text_color(theme.sidebar_foreground)
                    .child(self.drawn.clone());
                let copy = Clipboard::new("copy-output")
                    .accessibility_label("Copy what it printed")
                    .value(text.clone());
                v_flex()
                    .relative()
                    .min_h_0()
                    .child(printed)
                    .child(div().absolute().top(px(7.)).right(px(8.)).child(copy))
                    .into_any_element()
            }
        };
        let command = command.map(|command| {
            theme::mono(cx)
                .id("opened-command")
                .flex_none()
                .max_h(px(128.))
                .overflow_y_scroll()
                .px(px(12.))
                .py(px(9.))
                .border_b_1()
                .border_color(theme.border)
                .child(command)
        });
        let note = self.note.clone();
        v_flex()
            .flex_1()
            .min_h_0()
            .px_6()
            .pb_6()
            .gap(px(10.))
            .children(note.map(|note| theme::note(cx).flex_none().child(note)))
            .child(
                v_flex()
                    .min_h_0()
                    .overflow_hidden()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme::well(cx))
                    .children(command)
                    .child(printed),
            )
    }
}
