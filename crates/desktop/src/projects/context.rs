//! What the runs of a project are told: its brief, decisions and references.
//! The user's edits outlive the page, and a change saved elsewhere meanwhile.

use std::collections::HashMap;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::project::{Decision, Notes};

use super::{Open, Page};
use crate::app::App as Main;
use crate::{settings, setup, theme};

pub(super) type Field = Entity<TextareaState>;

/// What the user left without saving, until the app quits.
#[derive(Clone, Default)]
pub(super) struct Draft {
    /// What was saved when they began.
    pub base: Notes,
    pub notes: Notes,
    pub prompt: String,
}

#[derive(Default)]
struct Drafts(HashMap<String, Draft>);

impl Global for Drafts {}

pub(super) fn left(key: &str, cx: &App) -> Option<Draft> {
    cx.try_global::<Drafts>()?.0.get(key).cloned()
}

pub(super) fn rekey(old: &str, new: &str, cx: &mut App) {
    let drafts = &mut cx.default_global::<Drafts>().0;
    if let Some(draft) = drafts.remove(old) {
        drafts.insert(new.into(), draft);
    }
}

fn keep(key: &str, draft: Draft, cx: &mut App) {
    let drafts = &mut cx.default_global::<Drafts>().0;
    if draft.notes == draft.base && draft.prompt.trim().is_empty() {
        drafts.remove(key);
    } else {
        drafts.insert(key.into(), draft);
    }
}

/// Both sets of edits to `base`. Of two new briefs the user's is kept, and the
/// other one is returned beside it.
pub(super) fn merge(base: &Notes, mine: &Notes, theirs: &Notes) -> (Notes, Option<String>) {
    fn both<T: Clone + PartialEq>(base: &[T], mine: &[T], theirs: &[T]) -> Vec<T> {
        let kept = |one: &&T| mine.contains(one) || !base.contains(one);
        let mut all: Vec<T> = theirs.iter().filter(kept).cloned().collect();
        for one in mine {
            if !base.contains(one) && !all.contains(one) {
                all.push(one.clone());
            }
        }
        all
    }
    if base == theirs {
        return (mine.clone(), None);
    }
    let (brief, other) = if mine.brief == base.brief || mine.brief == theirs.brief {
        (theirs.brief.clone(), None)
    } else if theirs.brief == base.brief {
        (mine.brief.clone(), None)
    } else {
        (mine.brief.clone(), Some(theirs.brief.clone()))
    };
    let notes = Notes {
        brief,
        decisions: both(&base.decisions, &mine.decisions, &theirs.decisions),
        pins: both(&base.pins, &mine.pins, &theirs.pins),
    };
    (notes, other)
}

pub(super) fn field(
    text: &str,
    hint: &'static str,
    (least, most): (usize, usize),
    window: &mut Window,
    cx: &mut Context<Page>,
) -> Field {
    let input = cx.new(|cx| {
        let mut input = TextareaState::new(window, cx)
            .auto_grow(least, most)
            .placeholder(hint);
        input.set_value(text.to_owned(), window, cx);
        input
    });
    cx.subscribe(&input, |page: &mut Page, _, event, cx| {
        if matches!(event, InputEvent::Change) {
            page.touched(cx);
        }
    })
    .detach();
    input
}

struct Entry {
    text: Field,
    /// The run it was saved from.
    run: Option<String>,
}

pub(super) struct Editor {
    brief: Field,
    /// A brief saved elsewhere while the user wrote theirs.
    other: Option<SharedString>,
    decisions: Vec<Entry>,
    removed: Option<(usize, Entry)>,
    pins: Vec<String>,
    pin: Entity<InputState>,
    /// Say what is wrong while they write, once they tried to save it.
    pub checked: bool,
}

impl Editor {
    pub fn new(
        notes: &Notes,
        other: Option<String>,
        window: &mut Window,
        cx: &mut Context<Page>,
    ) -> Self {
        let pin =
            cx.new(|cx| InputState::new(window, cx).placeholder("docs/design.md or https://…"));
        cx.subscribe_in(
            &pin,
            window,
            |page: &mut Page, _, event, window, cx| match event {
                InputEvent::Change => page.touched(cx),
                InputEvent::PressEnter { .. } => page.add_pin(window, cx),
                _ => {}
            },
        )
        .detach();
        let mut editor = Self {
            brief: field(
                &notes.brief,
                "Goals, constraints and how you like things done",
                (4, 16),
                window,
                cx,
            ),
            other: other.map(Into::into),
            decisions: Vec::new(),
            removed: None,
            pins: notes.pins.clone(),
            pin,
            checked: false,
        };
        for one in &notes.decisions {
            editor.decide(&one.text, one.run.clone(), window, cx);
        }
        editor
    }

    pub fn decide(
        &mut self,
        text: &str,
        run: Option<String>,
        window: &mut Window,
        cx: &mut Context<Page>,
    ) -> Field {
        let text = field(text, "What did you decide, and why?", (1, 12), window, cx);
        self.decisions.push(Entry {
            text: text.clone(),
            run,
        });
        text
    }

    /// What would be saved. A decision without text is none, and a reference
    /// still in its field counts, so that saving never leaves it behind.
    pub fn notes(&self, cx: &App) -> Notes {
        let mut pins = self.pins.clone();
        let pin = self.pin.read(cx).value().trim().to_owned();
        if !pin.is_empty() && !pins.contains(&pin) {
            pins.push(pin);
        }
        Notes {
            brief: self.brief.read(cx).value().trim().into(),
            decisions: self
                .decisions
                .iter()
                .map(|one| Decision {
                    text: one.text.read(cx).value().trim().into(),
                    run: one.run.clone(),
                })
                .filter(|one| !one.text.is_empty())
                .collect(),
            pins,
        }
    }

    /// After a save, without taking the cursor out of what the user writes.
    pub fn settle(&mut self, saved: &Notes, window: &mut Window, cx: &mut Context<Page>) {
        self.decisions
            .retain(|one| !one.text.read(cx).value().trim().is_empty());
        self.pins = saved.pins.clone();
        if !self.pin.read(cx).value().is_empty() {
            self.pin
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.removed = None;
        self.other = None;
        self.checked = false;
    }

    /// What is wrong with one part. A secret is worth saying at once.
    fn trouble(&self, text: &str, notes: Notes, cx: &App) -> Option<Div> {
        if text.is_empty() || !self.checked && !setup::holds_secret(text) {
            return None;
        }
        let error = notes.check().err()?;
        let danger = cx.theme().danger;
        Some(
            theme::notice(
                Icon::new(IconName::CircleAlert),
                danger,
                error.to_string(),
                cx,
            )
            .text_color(danger),
        )
    }
}

impl Page {
    pub(super) fn dirty(&self, cx: &App) -> bool {
        match (&self.editor, &self.project) {
            (Some(editor), Some(project)) => editor.notes(cx) != project.notes,
            _ => false,
        }
    }

    /// Keep what the user wrote, wherever they go next.
    pub(super) fn touched(&mut self, cx: &mut Context<Self>) {
        let prompt = self.prompt.read(cx).value().to_string();
        let draft = match (&self.editor, &self.project) {
            (Some(editor), Some(project)) => Draft {
                base: project.notes.clone(),
                notes: editor.notes(cx),
                prompt,
            },
            // Until it is read, what they left before still stands.
            _ => Draft {
                prompt,
                ..left(&self.key, cx).unwrap_or_default()
            },
        };
        if draft.notes != draft.base {
            self.saved = false;
        }
        if self.project.is_some() {
            self.error = None;
        }
        keep(&self.key, draft, cx);
        cx.notify();
    }

    fn add_pin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.as_mut().filter(|_| !self.busy) else {
            return;
        };
        let pin = editor.pin.read(cx).value().trim().to_owned();
        if pin.is_empty() {
            return;
        }
        let pins = editor.notes(cx).pins;
        let notes = Notes {
            pins: pins.clone(),
            ..Notes::default()
        };
        if notes.check().is_err() {
            editor.checked = true;
            cx.notify();
            return;
        }
        editor.pins = pins;
        editor
            .pin
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.touched(cx);
    }

    fn brief(&self, editor: &Editor, cx: &Context<Self>) -> Div {
        let text = editor.brief.read(cx).value().trim().to_owned();
        let notes = Notes {
            brief: text.clone(),
            ..Notes::default()
        };
        settings::section(
            "Brief",
            "What every run here should know before it starts.",
            None,
            cx,
        )
        .child(
            Textarea::new(&editor.brief)
                .aria_label("Project brief")
                .disabled(self.busy),
        )
        .children(editor.trouble(&text, notes, cx))
        .children(self.other_brief(editor, cx))
    }

    /// Of two briefs written at the same time the user keeps one.
    fn other_brief(&self, editor: &Editor, cx: &Context<Self>) -> Option<Div> {
        let other = editor.other.clone()?;
        let theirs = other.clone();
        let keep = Button::new("keep-brief")
            .small()
            .outline()
            .label("Keep mine")
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, _, cx| {
                if let Some(editor) = &mut this.editor {
                    editor.other = None;
                }
                cx.notify();
            }));
        let take = Button::new("use-other-brief")
            .small()
            .ghost()
            .label("Use this one")
            .disabled(self.busy)
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Some(editor) = &mut this.editor {
                    editor.other = None;
                    editor
                        .brief
                        .update(cx, |input, cx| input.set_value(theirs.clone(), window, cx));
                }
                this.touched(cx);
            }));
        let said = match other.is_empty() {
            true => "It is empty now.",
            false => "",
        };
        let name = "Another brief was saved while you wrote yours";
        Some(
            theme::card(cx)
                .p(px(14.))
                .gap(px(10.))
                .child(h_flex().child(settings::words(name, said, cx)))
                .when(!other.is_empty(), |card| {
                    card.child(theme::block("other-brief", other, px(140.), cx))
                })
                .child(h_flex().flex_wrap().gap(px(8.)).child(keep).child(take)),
        )
    }

    /// The run a decision was saved from.
    fn origin(&self, at: usize, id: &str, app: &Main, cx: &Context<Self>) -> AnyElement {
        let mut runs = app.list.iter();
        let Some(run) = runs.find(|run| run.id.id == id && self.contains(run)) else {
            return theme::note(cx)
                .px(px(8.))
                .child("From a run that is no longer listed")
                .into_any_element();
        };
        let id = run.id.clone();
        Button::new(("decision-source", at))
            .ghost()
            .small()
            .min_w_0()
            .text_color(cx.theme().muted_foreground)
            .accessibility_label(format!("Open source: {}", run.title))
            .tooltip("Open the run this came from")
            .child(
                theme::note(cx)
                    .min_w_0()
                    .truncate()
                    .child(format!("From {}", run.title)),
            )
            .child(theme::icon(IconName::ChevronRight, cx))
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(Open {
                    run: id.clone(),
                    review: false,
                })
            }))
            .into_any_element()
    }

    fn decision(
        &self,
        at: usize,
        editor: &Editor,
        one: &Entry,
        app: &Main,
        cx: &Context<Self>,
    ) -> Div {
        let text = one.text.read(cx).value().trim().to_owned();
        let notes = Notes {
            decisions: vec![Decision {
                text: text.clone(),
                run: None,
            }],
            ..Notes::default()
        };
        let origin = one.run.as_ref().map(|id| self.origin(at, id, app, cx));
        let remove = Button::new(("remove-decision", at))
            .small()
            .ghost()
            .icon(theme::icon(IconName::Close, cx))
            .accessibility_label(format!("Remove decision {}", at + 1))
            .tooltip("Remove")
            .disabled(self.busy)
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(editor) = &mut this.editor
                    && at < editor.decisions.len()
                {
                    let entry = editor.decisions.remove(at);
                    let blank = entry.text.read(cx).value().trim().is_empty();
                    editor.removed = (!blank).then_some((at, entry));
                }
                this.touched(cx);
            }));
        let field = Textarea::new(&one.text)
            .appearance(false)
            .aria_label(format!("Decision {}", at + 1))
            .disabled(self.busy);
        settings::row()
            .items_start()
            .px(px(6.))
            .py(px(5.))
            .gap(px(4.))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(field)
                    .children(editor.trouble(&text, notes, cx))
                    .children(origin.map(|origin| h_flex().min_w_0().child(origin))),
            )
            .child(div().flex_none().pt(px(7.)).child(remove))
    }

    fn decisions(&self, editor: &Editor, app: &Main, cx: &Context<Self>) -> Div {
        let add = Button::new("add-decision")
            .small()
            .outline()
            .icon(theme::icon(IconName::Plus, cx))
            .label("Add decision")
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| {
                if let Some(editor) = &mut this.editor {
                    let text = editor.decide("", None, window, cx);
                    text.update(cx, |input, cx| input.focus(window, cx));
                }
                cx.notify();
            }));
        let undo = editor.removed.is_some().then(|| {
            let undo = Button::new("undo-remove")
                .small()
                .ghost()
                .label("Undo")
                .disabled(self.busy)
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(editor) = &mut this.editor
                        && let Some((at, entry)) = editor.removed.take()
                    {
                        let at = at.min(editor.decisions.len());
                        editor.decisions.insert(at, entry);
                    }
                    this.touched(cx);
                }));
            h_flex()
                .gap(px(4.))
                .child(theme::note(cx).child("Decision removed."))
                .child(undo)
        });
        // A new one appears beside the button that adds it.
        let rows = editor.decisions.iter().enumerate().rev();
        let rows = rows.map(|(at, one)| self.decision(at, editor, one, app, cx));
        settings::section(
            "Decisions",
            "Settled choices, newest first, so that no run has to ask again.",
            Some(add),
            cx,
        )
        .children(undo)
        .child(match editor.decisions.is_empty() {
            true => theme::note(cx)
                .child("None yet. Add one here, or right-click a reply in a run to save it."),
            false => settings::rows(rows, cx),
        })
    }

    fn reference(&self, at: usize, pin: &str, cx: &Context<Self>) -> Div {
        let link = pin.starts_with("https://").then(|| pin.to_owned());
        let path = match link {
            Some(_) => theme::mono(cx).min_w_0().truncate().child(pin.to_owned()),
            None => settings::file(pin, cx),
        };
        let icon = match link {
            Some(_) => IconName::Globe,
            None => IconName::File,
        };
        let open = link.map(|link| {
            Button::new(("open-reference", at))
                .small()
                .ghost()
                .icon(theme::icon(IconName::ExternalLink, cx))
                .accessibility_label(format!("Open {pin}"))
                .tooltip("Open in your browser")
                .on_click(move |_, _, cx| cx.open_url(&link))
        });
        let remove = Button::new(("remove-reference", at))
            .small()
            .ghost()
            .icon(theme::icon(IconName::Close, cx))
            .accessibility_label(format!("Remove {pin}"))
            .tooltip("Remove")
            .disabled(self.busy)
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(editor) = &mut this.editor
                    && at < editor.pins.len()
                {
                    editor.pins.remove(at);
                }
                this.touched(cx);
            }));
        settings::row()
            .pr(px(6.))
            .py(px(6.))
            .child(settings::lane(theme::icon(icon, cx)).self_center())
            .child(path.flex_1())
            .child(h_flex().flex_none().children(open).child(remove))
    }

    fn references(&self, editor: &Editor, cx: &Context<Self>) -> Div {
        let pin = editor.pin.read(cx).value().trim().to_owned();
        let notes = Notes {
            pins: editor.notes(cx).pins,
            ..Notes::default()
        };
        let rows = editor.pins.iter().enumerate();
        let rows = rows.map(|(at, pin)| self.reference(at, pin, cx));
        let field = Input::new(&editor.pin)
            .aria_label("New reference")
            .disabled(self.busy);
        let add = Button::new("add-reference")
            .outline()
            .label("Add")
            .accessibility_label("Add reference")
            .disabled(self.busy || pin.is_empty())
            .on_click(cx.listener(|this, _, window, cx| this.add_pin(window, cx)));
        settings::section(
            "References",
            "Files in the project or public web pages. Runs get this list, not what is in them.",
            None,
            cx,
        )
        .when(!editor.pins.is_empty(), |parts| {
            parts.child(settings::rows(rows, cx))
        })
        .child(
            h_flex()
                .gap(px(8.))
                .child(div().flex_1().min_w_0().child(field))
                .child(add),
        )
        .children(editor.trouble(&pin, notes, cx))
    }

    pub(super) fn context(&self, app: &Main, cx: &Context<Self>) -> Div {
        let Some(editor) = &self.editor else {
            return div();
        };
        v_flex()
            .gap(px(32.))
            .children(self.notice.clone().map(|notice| {
                theme::notice(
                    Icon::new(IconName::Info),
                    cx.theme().muted_foreground,
                    notice,
                    cx,
                )
            }))
            .child(self.brief(editor, cx))
            .child(self.decisions(editor, app, cx))
            .child(self.references(editor, cx))
    }

    /// Always at the bottom, so that saving is in reach of a long list.
    pub(super) fn save_bar(&self, cx: &Context<Self>) -> Div {
        let dirty = self.dirty(cx);
        let words = match (self.busy, self.discarding, dirty) {
            (true, ..) => "Working…",
            (_, true, true) => "Discard your unsaved changes?",
            (_, _, true) => "Unsaved changes",
            _ if self.saved => "Saved. Runs read it when they start or resume.",
            _ if self.in_cloud() => "Kept on your server, not in Git. Runs send it to their model.",
            _ => "Kept on this Mac, not in Git. Runs send it to their model.",
        };
        let buttons = if self.discarding && dirty {
            h_flex()
                .child(
                    Button::new("keep-editing")
                        .small()
                        .ghost()
                        .label("Keep editing")
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.discarding = false;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("confirm-discard")
                        .small()
                        .danger()
                        .label("Discard")
                        .accessibility_label("Discard unsaved changes")
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, window, cx| this.discard(window, cx))),
                )
        } else {
            h_flex()
                .when(dirty, |row| {
                    row.child(
                        Button::new("discard-project")
                            .small()
                            .ghost()
                            .label("Discard…")
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.discarding = true;
                                cx.notify();
                            })),
                    )
                })
                .child(
                    Button::new("save-project")
                        .small()
                        .primary()
                        .label("Save")
                        .accessibility_label("Save context")
                        .tooltip(if cfg!(target_os = "macos") {
                            "Save (⌘S)"
                        } else {
                            "Save (Ctrl+S)"
                        })
                        .disabled(self.busy || !dirty)
                        .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                )
        };
        h_flex()
            .w_full()
            .gap(px(16.))
            .child(
                theme::note(cx)
                    .flex_1()
                    .min_w_0()
                    .line_height(px(17.))
                    .when(dirty, |note| note.text_color(cx.theme().foreground))
                    .child(words),
            )
            .child(buttons.flex_none().gap(px(8.)))
    }
}

#[cfg(test)]
mod tests {
    use runner_core::project::{Decision, Notes};

    use super::merge;

    fn notes(brief: &str, decisions: &[&str], pins: &[&str]) -> Notes {
        Notes {
            brief: brief.into(),
            decisions: decisions
                .iter()
                .map(|text| Decision {
                    text: (*text).into(),
                    run: None,
                })
                .collect(),
            pins: pins.iter().map(|pin| (*pin).into()).collect(),
        }
    }

    #[test]
    fn edits_are_as_written_when_nothing_else_changed() {
        let base = notes("a", &["one", "two"], &["x"]);
        let mine = notes("b", &["first", "two"], &[]);
        assert_eq!(merge(&base, &mine, &base), (mine, None));
    }

    #[test]
    fn edits_made_on_both_sides_are_kept() {
        let base = notes("a", &["one", "two"], &["x", "y"]);
        let mine = notes("mine", &["one", "mine"], &["x", "y", "z"]);
        let theirs = notes("a", &["one", "two", "theirs"], &["y"]);
        let both = notes("mine", &["one", "theirs", "mine"], &["y", "z"]);
        assert_eq!(merge(&base, &mine, &theirs), (both, None));
    }

    #[test]
    fn of_two_new_briefs_the_other_one_is_shown() {
        let base = notes("a", &[], &[]);
        let (both, other) = merge(&base, &notes("b", &[], &[]), &notes("c", &[], &[]));
        assert_eq!((both.brief.as_str(), other.as_deref()), ("b", Some("c")));
        let (both, other) = merge(&base, &base, &notes("c", &[], &[]));
        assert_eq!((both.brief.as_str(), other), ("c", None));
    }
}
