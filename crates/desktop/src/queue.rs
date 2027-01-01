//! What the user writes while the agent works: it reads that after its step.
//! Until then it lies on the tray the message box stands on, where they can
//! take it back, to change it or to leave it.

use std::time::Duration;

use gpui_kit::assets::IconName as Extra;
use gpui_kit::base::Collapsible;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::picture::Message;
use runner_core::words::quoted;

use crate::app::{App, INSET, ReadNow};
use crate::images::Given;
use crate::runs;
use crate::theme;
use crate::transcript::Transcript;

/// How high the messages are together before they are scrolled.
const HIGH: Pixels = px(140.);
/// How long the tray takes to come up.
const RISE: Duration = Duration::from_millis(180);

impl App {
    /// The messages that wait for the agent of the run `shown`, on a tray of
    /// their own over the line of its pane.
    pub(crate) fn render_queue(
        &self,
        shown: &Entity<Transcript>,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let waiting = self.render_waiting(shown, cx)?;
        let theme = cx.theme();
        let tray = div()
            .mx(px(10.))
            .rounded_t(px(10.))
            .border_1()
            .border_b_0()
            .border_color(theme.border)
            .bg(theme.group_box);
        Some(tray.child(waiting))
    }

    /// The messages that wait for the agent of the run `shown`, in line with
    /// the text in the box under them. In a pane the user is not in only the
    /// place of their buttons is kept.
    pub(crate) fn render_waiting(
        &self,
        shown: &Entity<Transcript>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let aside = self.shown.as_ref() != Some(shown);
        let shown = shown.read(cx);
        let last = shown.queued().len().checked_sub(1)?;
        let theme = cx.theme();
        let rows = shown.queued().iter().enumerate().map(|(at, text)| {
            let edit = Button::new(("edit", at))
                .ghost()
                .xsmall()
                .icon(theme::icon(Extra::Pencil, cx))
                .accessibility_label("Edit this message")
                .tooltip(match at == last {
                    true => "Edit, or press ↑",
                    false => "Edit",
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.unsend(at, true, window, cx);
                }));
            let remove = Button::new(("remove", at))
                .ghost()
                .xsmall()
                .icon(theme::icon(IconName::Close, cx))
                .accessibility_label("Remove this message")
                .tooltip("Remove")
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.unsend(at, false, window, cx);
                }));
            h_flex()
                .w_full()
                .items_start()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .line_clamp(2)
                        .text_ellipsis()
                        .text_color(theme.sidebar_foreground)
                        .child(quoted(text)),
                )
                .child(
                    h_flex()
                        .flex_none()
                        .h(px(20.))
                        .when(aside, |this| this.invisible())
                        .child(edit)
                        .child(remove),
                )
        });
        let now = match (shown.at_work, shown.hurried()) {
            (false, _) => None,
            (true, true) => Some(theme::note(cx).child("Interrupting…").into_any_element()),
            (true, false) => Some(
                Button::new("read-now")
                    .ghost()
                    .xsmall()
                    .when(aside, |this| this.invisible())
                    .text_color(theme.muted_foreground)
                    .label("Send now")
                    // The key's sign looks like one for undoing.
                    .child(Kbd::label("esc").outline())
                    .tooltip("Interrupt the agent, so that it reads this now")
                    .on_click(|_, window, cx| window.dispatch_action(Box::new(ReadNow), cx))
                    .into_any_element(),
            ),
        };
        let head = h_flex()
            .w_full()
            .h(px(24.))
            .justify_between()
            .child(theme::label(
                match shown.at_work {
                    true => "Up next",
                    false => "Not read yet",
                },
                cx,
            ))
            .children(now);
        let scrolled = shown.queue.offset().y < px(0.);
        let rows = v_flex()
            .w_full()
            .pl(INSET)
            .pr(px(6.))
            .pt(px(5.))
            .text_size(px(13.))
            .line_height(px(20.))
            .child(head)
            .child(
                v_flex()
                    .id("queue")
                    .w_full()
                    .max_h(HIGH)
                    .pt(px(3.))
                    .pb(px(8.))
                    .gap(px(4.))
                    .border_t_1()
                    .border_color(match scrolled {
                        true => theme.border,
                        false => transparent_black(),
                    })
                    .overflow_y_scroll()
                    .track_scroll(&shown.queue)
                    .children(rows),
            );
        // From behind the box, which the message was in.
        let rise = Animation::new(RISE).with_easing(ease_out_quint());
        let rows = Collapsible::new().content(rows);
        let rows = rows.with_animation("tray", rise, |rows, up| match up < 1. {
            true => rows.reveal("rise", up),
            false => rows.open(true),
        });
        Some(rows.into_any_element())
    }

    /// Take back the message at `at` of those that wait for the agent of the
    /// run shown. To be changed, it goes into the box, before what is written
    /// there.
    fn unsend(&mut self, at: usize, edit: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shown) = self.shown.clone() else {
            return;
        };
        let Some(text) = shown.update(cx, |shown, cx| shown.take_out(at, cx)) else {
            return;
        };
        let run = shown.read(cx).run.clone();
        let taken = tokio::spawn({
            let (runs, run, text) = (self.runs.clone(), run.clone(), text.clone());
            async move { runs.unsend(&run, at, &text).await }
        });
        cx.spawn_in(window, async move |this, cx| {
            let taken = taken.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                let here = this.unsent.here().as_ref() == Some(&run);
                // Then it may be gone all the same.
                let lost = taken.as_ref().is_err_and(runs::lost);
                let message = match this.done(taken, cx) {
                    Some(Some(message)) => Some(message),
                    Some(None) => {
                        if here {
                            let read = "The agent has read that message already.";
                            this.note = Some(read.into());
                        }
                        None
                    }
                    None => {
                        let words = Message::from(&*text);
                        shown.update(cx, |shown, cx| shown.put_back(at, text, cx));
                        lost.then_some(words)
                    }
                };
                let Some(message) = message.filter(|_| edit) else {
                    return;
                };
                if here {
                    this.write_before(message, window, cx);
                } else {
                    // They turned to another run since, so it waits again.
                    let runs = this.runs.clone();
                    this.start(async move { runs.send_message(&run, message).await }, cx);
                }
            })
            .ok();
        })
        .detach();
        self.focus_again(window, cx);
    }

    /// Take back the last message that waits, to change it, if nothing else is
    /// being written.
    pub(crate) fn edit_last(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let empty = self.composer.read(cx).value().is_empty() && self.attached.is_empty();
        let queued = self.shown.as_ref().filter(|_| empty);
        let queued = queued.map_or(0, |shown| shown.read(cx).queued().len());
        if let Some(last) = queued.checked_sub(1) {
            cx.stop_propagation();
            self.unsend(last, true, window, cx);
        }
    }

    /// Put `message` in the box before what is written there, to go on at its
    /// end.
    fn write_before(&mut self, message: Message, window: &mut Window, cx: &mut Context<Self>) {
        let at = message.text.len();
        self.composer.update(cx, |composer, cx| {
            let text = joined(message.text, &composer.value());
            composer.set_value(text, window, cx);
            composer.set_selected_range(at..at, cx);
            composer.focus(window, cx);
        });
        let images = message.images.iter();
        let images = images.map(|picture| Given::Copied(picture.bytes().to_vec()));
        let images: Vec<Given> = images.collect();
        if !images.is_empty() {
            self.attach(images, cx);
        }
    }
}

/// `first` and then `rest`, in a paragraph of its own.
fn joined(first: String, rest: &str) -> String {
    match first.is_empty() || rest.trim().is_empty() {
        true => first + rest.trim(),
        false => format!("{first}\n\n{rest}"),
    }
}

#[cfg(test)]
mod tests {
    use super::joined;

    #[test]
    fn a_message_taken_back_goes_before_what_is_being_written() {
        assert_eq!(joined("Look".into(), ""), "Look");
        assert_eq!(joined("Look".into(), " \n"), "Look");
        assert_eq!(joined(String::new(), "and this"), "and this");
        assert_eq!(joined("Look".into(), "and this"), "Look\n\nand this");
    }
}
