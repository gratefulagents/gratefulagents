//! Undoing the last turn of the run that is shown, and redoing it. The user
//! is told first what goes back and what does not, and gets the message back
//! in the box, to send again or change.

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::button::ButtonVariant;
use gpui_kit::*;

use crate::app::App;
use crate::images::Given;
use crate::runs::RunId;
use crate::transcript::Undo;

impl App {
    pub(crate) fn undo_asked(&mut self, undo: &Undo, window: &mut Window, cx: &mut Context<Self>) {
        match undo {
            Undo::From(from) => self.ask_undo(*from, window, cx),
            Undo::Redo => self.redo(window, cx),
        }
    }

    /// Have what the run changed read again.
    fn files_changed(&mut self, cx: &mut Context<Self>) {
        if let Some(review) = &self.review {
            review.update(cx, |review, cx| review.read_again(cx));
        }
    }

    fn shown_id(&self, cx: &gpui_kit::App) -> Option<RunId> {
        Some(self.shown.as_ref()?.read(cx).run.clone())
    }

    /// Say what undoing from the message numbered `from` does, and do it if
    /// the user wants to.
    fn ask_undo(&mut self, from: i64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(run) = self.shown_id(cx) else {
            return;
        };
        let runs = self.runs.clone();
        let asked = {
            let run = run.clone();
            tokio::spawn(async move { runs.undoing(&run).await })
        };
        cx.spawn_in(window, async move |this, cx| {
            let undoing = asked.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                let Some(undoing) = this.done(undoing, cx) else {
                    return;
                };
                if undoing.from != from {
                    // The run went on since the button was shown.
                    return;
                }
                let words = SharedString::from(undoing.told());
                let app = cx.entity().downgrade();
                // Where the keys go again after the question.
                this.focus_again(window, cx);
                window.open_alert_dialog(cx, move |dialog, _, _| {
                    let (app, run) = (app.clone(), run.clone());
                    dialog
                        .title("Undo your last message?")
                        .description(words.clone())
                        .ok_text("Undo")
                        .ok_variant(ButtonVariant::Danger)
                        .show_cancel(true)
                        .on_ok(move |_, window, cx| {
                            app.update(cx, |this, cx| this.undo(run.clone(), from, window, cx))
                                .ok();
                            true
                        })
                });
            })
            .ok();
        })
        .detach();
    }

    fn undo(&mut self, run: RunId, from: i64, window: &mut Window, cx: &mut Context<Self>) {
        let runs = self.runs.clone();
        let of = Some(run.clone());
        let undone = tokio::spawn(async move { runs.undo(&run, from).await });
        cx.spawn_in(window, async move |this, cx| {
            let undone = undone.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                let Some(message) = this.done(undone, cx) else {
                    return;
                };
                this.files_changed(cx);
                let writing =
                    !this.composer.read(cx).value().trim().is_empty() || !this.attached.is_empty();
                let why = match this.unsent.here() == of {
                    true => writing.then_some("you are writing another"),
                    false => Some("you turned to another run"),
                };
                if let Some(why) = why {
                    let text = &message.text;
                    let note = format!(
                        "Your message is not put back in the box, as {why}. It said: {text}"
                    );
                    this.note = Some(note.into());
                    return;
                }
                let text = message.text.clone();
                this.composer.update(cx, |composer, cx| {
                    composer.set_value(text, window, cx);
                    composer.focus(window, cx);
                });
                let images = message.images.iter();
                let images = images.map(|picture| Given::Copied(picture.bytes().to_vec()));
                this.attach(images.collect(), cx);
                this.undone = Some(message.text);
            })
            .ok();
        })
        .detach();
    }

    fn redo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(run) = self.shown_id(cx) else {
            return;
        };
        let runs = self.runs.clone();
        let redone = tokio::spawn(async move { runs.redo(&run).await });
        cx.spawn_in(window, async move |this, cx| {
            let redone = redone.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                let Some(stayed) = this.done(redone, cx) else {
                    return;
                };
                this.files_changed(cx);
                // The message is in the conversation again.
                let undone = this.undone.take();
                if undone.as_deref() == Some(&*this.composer.read(cx).value()) {
                    this.attached.clear();
                    this.composer
                        .update(cx, |composer, cx| composer.set_value("", window, cx));
                }
                if let Some(told) = service::stayed(&stayed) {
                    this.note = Some(told.into());
                }
            })
            .ok();
        })
        .detach();
    }
}
