//! What the user has half written. Each run keeps its own, as does the start of
//! a new one, so that none of it is sent to a run it was not meant for.

use std::collections::HashMap;

use gpui_kit::*;
use runner_core::event::said;
use runner_core::picture::Message;

use crate::app::App;
use crate::images::{Attached, pictures};
use crate::review::Comment;
use crate::runs::RunId;

/// A message not sent yet.
#[derive(Default)]
struct Draft {
    text: String,
    attached: Vec<Attached>,
    /// What it says about the run's changes.
    comments: Vec<Comment>,
    /// What it said when an undo put it back here.
    undone: Option<String>,
}

impl Draft {
    fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.attached.is_empty() && self.comments.is_empty()
    }
}

#[derive(Default)]
pub(crate) struct Drafts {
    /// The run that what is in the message box is for, or none for a new one.
    here: Option<RunId>,
    /// What waits until the others are shown again.
    others: HashMap<Option<RunId>, Draft>,
}

impl Drafts {
    /// Put away `draft`, which was in the message box, and take out what was
    /// written to `now`.
    fn turn(&mut self, now: Option<RunId>, draft: Draft) -> Draft {
        let before = std::mem::replace(&mut self.here, now);
        if !draft.is_empty() {
            self.others.insert(before, draft);
        }
        self.others.remove(&self.here).unwrap_or_default()
    }

    /// The run that what is in the message box is for, or none for a new one.
    pub(crate) fn here(&self) -> Option<RunId> {
        self.here.clone()
    }

    /// What waits to be sent to `run`, or to a new one, in words alone.
    pub(crate) fn said(&self, run: &Option<RunId>) -> String {
        let draft = self.others.get(run);
        draft.map_or_else(String::new, |draft| said(&draft.text, draft.attached.len()))
    }

    /// What is written to `from` is for `to`, which it became.
    pub(crate) fn follow(&mut self, from: Option<RunId>, to: RunId) {
        if self.here == from {
            self.here = Some(to);
        } else if let Some(draft) = self.others.remove(&from) {
            self.others.insert(Some(to), draft);
        }
    }

    /// `run` is gone.
    pub(crate) fn forget(&mut self, run: RunId) {
        self.others.remove(&Some(run));
    }
}

impl App {
    /// Have the message box hold what was written to `now`, which is about to
    /// be shown. Returns the comments of that, for its changes.
    pub(crate) fn turn_drafts(
        &mut self,
        now: Option<RunId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Comment> {
        let comments = self
            .review
            .as_ref()
            .map(|review| review.update(cx, |review, _| std::mem::take(&mut review.comments)));
        let before = Draft {
            text: self.composer.read(cx).value().to_string(),
            attached: std::mem::take(&mut self.attached),
            comments: comments.unwrap_or_default(),
            undone: self.undone.take(),
        };
        let draft = self.unsent.turn(now, before);
        self.attached = draft.attached;
        self.undone = draft.undone;
        self.write(draft.text, window, cx);
        draft.comments
    }

    /// Put `text` in the message box in place of what is there.
    fn write(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.composer.update(cx, |composer, cx| {
            if composer.value() != text {
                composer.set_value(text, window, cx);
            }
        });
    }

    /// Put `comments` before those that go with the message in the box.
    pub(crate) fn add_comments(&mut self, comments: Vec<Comment>, cx: &mut Context<Self>) {
        if let Some(review) = self.review.as_ref().filter(|_| !comments.is_empty()) {
            review.update(cx, |review, cx| {
                review.comments.splice(0..0, comments);
                cx.notify();
            });
        }
    }

    /// Give back what could not be sent to `run`, or could not start a new
    /// one, unless something else is written there by now.
    pub(crate) fn give_back(
        &mut self,
        run: Option<RunId>,
        text: String,
        attached: Vec<Attached>,
        comments: Vec<Comment>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.unsent.here == run {
            if self.composer.read(cx).value().is_empty() && self.attached.is_empty() {
                self.attached = attached;
                self.write(text, window, cx);
            }
            return self.add_comments(comments, cx);
        }
        let draft = self.unsent.others.entry(run).or_default();
        if draft.text.is_empty() && draft.attached.is_empty() {
            draft.text = text;
            draft.attached = attached;
        }
        draft.comments.splice(0..0, comments);
    }

    /// `message` was sent though it stayed in the box of `run`, or of a new
    /// one, so take it out unless it was changed since.
    pub(crate) fn was_sent(
        &mut self,
        run: Option<RunId>,
        message: &Message,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let same = |text: &str, attached: &[Attached]| {
            text.trim() == message.text.trim()
                && pictures(attached).as_ref() == Some(&message.images)
        };
        if self.unsent.here == run {
            if same(&self.composer.read(cx).value(), &self.attached) {
                self.attached.clear();
                self.write(String::new(), window, cx);
            }
        } else if let Some(draft) = self.unsent.others.get(&run)
            && same(&draft.text, &draft.attached)
        {
            self.unsent.others.remove(&run);
        }
    }

    /// The images of every message that is being written.
    pub(crate) fn all_attached(&mut self) -> impl Iterator<Item = &mut Vec<Attached>> {
        let others = self.unsent.others.values_mut();
        std::iter::once(&mut self.attached).chain(others.map(|draft| &mut draft.attached))
    }
}

#[cfg(test)]
mod tests {
    use super::{Draft, Drafts};
    use crate::runs::{Place, RunId};

    fn run(id: &str) -> Option<RunId> {
        let id = id.into();
        Some(RunId {
            place: Place::Here,
            id,
        })
    }

    fn saying(text: &str) -> Draft {
        Draft {
            text: text.into(),
            ..Draft::default()
        }
    }

    #[test]
    fn each_run_keeps_what_was_written_to_it() {
        let mut drafts = Drafts::default();
        assert_eq!(drafts.turn(run("a"), saying("for a new one")).text, "");
        assert_eq!(drafts.turn(run("b"), saying("for a")).text, "");
        assert_eq!(drafts.turn(None, saying("")).text, "for a new one");
        assert_eq!(drafts.turn(run("a"), saying("changed")).text, "for a");
        // Sent or deleted there, so nothing is left to come back.
        assert_eq!(drafts.turn(None, saying(" ")).text, "changed");
        assert_eq!(drafts.turn(run("a"), saying("")).text, "");
        // Shown again while it is shown.
        assert_eq!(
            drafts.turn(run("a"), saying("still here")).text,
            "still here"
        );
    }

    #[test]
    fn what_is_written_follows_a_run_that_starts_or_moves() {
        let mut drafts = Drafts::default();
        // Typed on while the new run was being made.
        drafts.follow(None, run("new").unwrap());
        assert_eq!(drafts.turn(run("new"), saying("and this")).text, "and this");
        drafts.turn(None, saying("and this"));
        drafts.follow(run("new"), run("in the cloud").unwrap());
        assert_eq!(
            drafts.turn(run("in the cloud"), saying("")).text,
            "and this"
        );
        drafts.turn(None, saying("and this"));
        drafts.forget(run("in the cloud").unwrap());
        assert_eq!(drafts.turn(run("in the cloud"), saying("")).text, "");
    }
}
