//! What a command that a run's agents left running printed, as the panel shows
//! it. [`runner_core::told`] tells which there are.

use std::time::Duration;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::told::commands::plain;
pub use runner_core::told::commands::{Commands, Ran};

use crate::runs::{Place, RunId, Runs};
use crate::subagents::State;
use crate::theme;
use crate::transcript::Transcript;

/// What one command printed: read again as long as it runs, and followed at
/// its end.
pub struct Output {
    pub call: String,
    shown: Entity<Transcript>,
    text: Option<SharedString>,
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
        let Some(text) = self.text.clone() else {
            return div().size_full().into_any_element();
        };
        let padded = || div().px(px(14.)).py(px(10.));
        let note = self.note.clone().map(|note| {
            let note = theme::note(cx).child(note);
            padded().pb_0().child(note)
        });
        if text.is_empty() {
            let nothing = match self.goes_on(cx) {
                true => "Nothing printed yet",
                false => "It printed nothing",
            };
            let nothing = padded().child(theme::note(cx).child(nothing));
            return div()
                .size_full()
                .children(note)
                .child(nothing)
                .into_any_element();
        }
        let printed = theme::mono(cx)
            .w_full()
            .px(px(14.))
            .py(px(10.))
            .text_color(cx.theme().sidebar_foreground)
            .child(text.clone());
        let copy = div()
            .absolute()
            .top(px(6.))
            .right(px(10.))
            .invisible()
            .group_hover("output", |this| this.visible())
            .child(
                Clipboard::new("copy-output")
                    .accessibility_label("Copy what it printed")
                    .value(text),
            );
        div()
            .group("output")
            .relative()
            .size_full()
            .child(
                div()
                    .id("output")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .when_some(note, |this, note| this.child(note))
                    .child(printed),
            )
            .child(copy)
            .into_any_element()
    }
}
