//! Undoing the last turn of the run that is shown, and redoing it. The user
//! is told first what goes back and what does not, and gets the message back
//! in the box, to send again or change.

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::button::ButtonVariant;
use gpui_kit::*;
use service::Undoing;

use crate::app::App;
use crate::images::Given;
use crate::runs::RunId;
use crate::transcript::Undo;

/// How many file names are said before the rest are counted.
const NAMED: usize = 4;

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
                let words = SharedString::from(what_undoing_does(&undoing));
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
                if !stayed.is_empty() {
                    let names = named(&stayed);
                    this.note = Some(
                        format!("These stayed as they are, as they changed since: {names}.").into(),
                    );
                }
            })
            .ok();
        })
        .detach();
    }
}

/// What the user is told before undoing, in plain words.
fn what_undoing_does(undoing: &Undoing) -> String {
    let mut words = vec![
        "Your message comes back to the box below, and the conversation goes back to before \
         it."
        .to_owned(),
    ];
    words.push(match (undoing.files_kept, &undoing.files[..]) {
        (false, _) => "gratefulagents did not keep the files as they were before it, so they stay \
                       as they are now."
            .into(),
        (true, []) => "No file needs to go back.".into(),
        (true, files) => format!(
            "These files go back to how they were before it: {}. Anything you changed in them \
             while it worked goes back too.",
            named(files)
        ),
    });
    if !undoing.kept.is_empty() {
        words.push(format!(
            "These stay as they are, as you or another run changed them since: {}.",
            named(&undoing.kept)
        ));
    }
    if undoing.commands {
        words.push(
            "What its commands did beyond these files is not undone: packages they installed, \
             files Git ignores such as builds, and anything outside the folder."
                .into(),
        );
    }
    match undoing.commits {
        0 => {}
        1 => words.push(
            "The commit it made stays: the files go back, but the commit is still there.".into(),
        ),
        many => words.push(format!(
            "The {many} commits it made stay: the files go back, but the commits are still there."
        )),
    }
    if !undoing.running.is_empty() {
        words.push(format!(
            "What it left running goes on: {}.",
            undoing.running.join(", ")
        ));
    }
    words.push("You can redo it until you send something new.".into());
    words.join(" ")
}

/// The first few of `names`, and how many more there are.
fn named(names: &[String]) -> String {
    let shown = names.iter().take(NAMED).cloned().collect::<Vec<_>>();
    match names.len().saturating_sub(NAMED) {
        0 => shown.join(", "),
        more => format!("{} and {more} more", shown.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use runner_core::picture::Message;
    use service::Undoing;

    use super::what_undoing_does;

    #[test]
    fn undoing_says_what_goes_back_and_what_does_not() {
        let mut undoing = Undoing {
            from: 4,
            message: Message::from("Add two"),
            files_kept: true,
            files: (1..=6).map(|n| format!("f{n}.rs")).collect(),
            kept: vec!["api/main.rs".into()],
            commands: true,
            commits: 1,
            running: vec!["npm run dev".into()],
        };
        let words = what_undoing_does(&undoing);
        for said in [
            "comes back to the box",
            "f1.rs, f2.rs, f3.rs, f4.rs and 2 more",
            "Anything you changed in them while it worked goes back too",
            "you or another run changed them since: api/main.rs",
            "packages they installed",
            "The commit it made stays",
            "goes on: npm run dev",
            "redo it until you send something new",
        ] {
            assert!(words.contains(said), "{said}: {words}");
        }
        undoing.files_kept = false;
        undoing.kept.clear();
        (undoing.commands, undoing.commits) = (false, 0);
        undoing.running.clear();
        let words = what_undoing_does(&undoing);
        assert!(words.contains("did not keep the files"), "{words}");
        assert!(
            !words.contains("commands") && !words.contains("commit"),
            "{words}"
        );
    }
}
