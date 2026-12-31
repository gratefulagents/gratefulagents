//! What the runs of a project are told: its brief, decisions and references.
//! The user's edits outlive the page, and a change saved elsewhere meanwhile.

use std::collections::HashMap;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::project::{Decision, Notes};

use super::{Open, Page};
use crate::app::App as Main;
use crate::{setup, theme};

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
        let text = field(text, "What did you decide, and why?", (2, 12), window, cx);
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
        Some(
            h_flex()
                .gap_1p5()
                .items_start()
                .child(
                    Icon::new(IconName::CircleAlert)
                        .xsmall()
                        .mt(px(2.))
                        .text_color(cx.theme().danger),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(theme::SMALL)
                        .text_color(cx.theme().danger)
                        .child(error.to_string()),
                ),
        )
    }
}

fn section(
    title: &'static str,
    about: &'static str,
    action: Option<Button>,
    cx: &Context<Page>,
) -> Div {
    v_flex().gap_2().child(
        v_flex()
            .child(
                h_flex()
                    .min_h(px(26.))
                    .gap_2()
                    .justify_between()
                    .child(div().text_sm().font_semibold().child(title))
                    .children(action),
            )
            .child(theme::note(cx).child(about)),
    )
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
        section(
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
        .children(editor.other.clone().map(|other| {
            let theirs = other.clone();
            v_flex()
                .gap_2()
                .p_3()
                .rounded(cx.theme().radius)
                .border_1()
                .border_color(cx.theme().border)
                .child(
                    div()
                        .text_sm()
                        .font_medium()
                        .child("Another brief was saved while you wrote yours"),
                )
                .child(if other.is_empty() {
                    theme::note(cx).child("It is empty now.").into_any_element()
                } else {
                    theme::block("other-brief", other, px(140.), cx).into_any_element()
                })
                .child(
                    h_flex()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            Button::new("keep-brief")
                                .small()
                                .outline()
                                .label("Keep mine")
                                .disabled(self.busy)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(editor) = &mut this.editor {
                                        editor.other = None;
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("use-other-brief")
                                .small()
                                .ghost()
                                .label("Use this one")
                                .disabled(self.busy)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if let Some(editor) = &mut this.editor {
                                        editor.other = None;
                                        editor.brief.update(cx, |input, cx| {
                                            input.set_value(theirs.clone(), window, cx)
                                        });
                                    }
                                    this.touched(cx);
                                })),
                        ),
                )
        }))
    }

    fn decisions(&self, editor: &Editor, app: &Main, cx: &Context<Self>) -> Div {
        let add = Button::new("add-decision")
            .small()
            .ghost()
            .icon(IconName::Plus)
            .label("Add decision")
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| {
                if let Some(editor) = &mut this.editor {
                    let text = editor.decide("", None, window, cx);
                    text.update(cx, |input, cx| input.focus(window, cx));
                }
                cx.notify();
            }));
        let mut parts = section(
            "Decisions",
            "Settled choices, newest first, so that no run has to ask again.",
            Some(add),
            cx,
        );
        if editor.removed.is_some() {
            parts = parts.child(
                h_flex()
                    .gap_2()
                    .child(theme::note(cx).child("Decision removed."))
                    .child(
                        Button::new("undo-remove")
                            .xsmall()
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
                            })),
                    ),
            );
        }
        if editor.decisions.is_empty() {
            return parts.child(
                theme::note(cx)
                    .py_2()
                    .child("None yet. Add one here, or right-click a reply in a run to save it."),
            );
        }
        // A new one appears beside the button that adds it.
        for (index, one) in editor.decisions.iter().enumerate().rev() {
            let text = one.text.read(cx).value().trim().to_owned();
            let notes = Notes {
                decisions: vec![Decision {
                    text: text.clone(),
                    run: None,
                }],
                ..Notes::default()
            };
            let source = one.run.as_ref().map(|id| {
                app.list
                    .iter()
                    .find(|run| run.id.id == *id && self.contains(run))
            });
            let source = match source {
                Some(Some(source)) => {
                    let run = source.id.clone();
                    Button::new(("decision-source", index))
                        .ghost()
                        .xsmall()
                        .min_w_0()
                        .accessibility_label(format!("Open source: {}", source.title))
                        .tooltip("Open the run this came from")
                        .child(
                            theme::note(cx)
                                .min_w_0()
                                .truncate()
                                .child(format!("From {}", source.title)),
                        )
                        .child(theme::icon(IconName::ChevronRight, cx))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(Open {
                                run: run.clone(),
                                review: false,
                            })
                        }))
                        .into_any_element()
                }
                Some(None) => theme::note(cx)
                    .px_1()
                    .child("From a run that is no longer listed")
                    .into_any_element(),
                None => theme::note(cx)
                    .px_1()
                    .child("Added here")
                    .into_any_element(),
            };
            parts = parts.child(
                v_flex()
                    .gap_1()
                    .pb_1()
                    .child(
                        Textarea::new(&one.text)
                            .aria_label(format!("Decision {}", index + 1))
                            .disabled(self.busy),
                    )
                    .children(editor.trouble(&text, notes, cx))
                    .child(
                        h_flex()
                            .gap_2()
                            .justify_between()
                            .child(h_flex().flex_1().min_w_0().child(source))
                            .child(
                                Button::new(("remove-decision", index))
                                    .xsmall()
                                    .ghost()
                                    .flex_none()
                                    .label("Remove")
                                    .accessibility_label(format!("Remove decision {}", index + 1))
                                    .text_color(cx.theme().muted_foreground)
                                    .disabled(self.busy)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(editor) = &mut this.editor
                                            && index < editor.decisions.len()
                                        {
                                            let entry = editor.decisions.remove(index);
                                            let blank =
                                                entry.text.read(cx).value().trim().is_empty();
                                            editor.removed = (!blank).then_some((index, entry));
                                        }
                                        this.touched(cx);
                                    })),
                            ),
                    ),
            );
        }
        parts
    }

    fn references(&self, editor: &Editor, cx: &Context<Self>) -> Div {
        let pin = editor.pin.read(cx).value().trim().to_owned();
        let notes = Notes {
            pins: editor.notes(cx).pins,
            ..Notes::default()
        };
        let rows = editor.pins.iter().enumerate().map(|(index, pin)| {
            let link = pin.starts_with("https://").then(|| pin.clone());
            h_flex()
                .h(px(34.))
                .pl_2()
                .gap_2()
                .when(index > 0, |row| {
                    row.border_t_1().border_color(cx.theme().border)
                })
                .child(theme::icon(
                    if link.is_some() {
                        IconName::Globe
                    } else {
                        IconName::File
                    },
                    cx,
                ))
                .child(
                    theme::mono(cx)
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(pin.clone()),
                )
                .children(link.map(|link| {
                    Button::new(("open-reference", index))
                        .xsmall()
                        .ghost()
                        .icon(theme::icon(IconName::ExternalLink, cx))
                        .accessibility_label(format!("Open {pin}"))
                        .tooltip("Open in your browser")
                        .on_click(move |_, _, cx| cx.open_url(&link))
                }))
                .child(
                    Button::new(("remove-reference", index))
                        .xsmall()
                        .ghost()
                        .mr_1()
                        .icon(theme::icon(IconName::Close, cx))
                        .accessibility_label(format!("Remove {pin}"))
                        .tooltip("Remove")
                        .disabled(self.busy)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(editor) = &mut this.editor
                                && index < editor.pins.len()
                            {
                                editor.pins.remove(index);
                            }
                            this.touched(cx);
                        })),
                )
        });
        section(
            "References",
            "Files in the project or public web pages. Runs get this list, not what is in them.",
            None,
            cx,
        )
        .when(!editor.pins.is_empty(), |parts| {
            parts.child(
                v_flex()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(cx.theme().border)
                    .children(rows),
            )
        })
        .child(
            h_flex()
                .gap_2()
                .child(
                    div().flex_1().min_w_0().child(
                        Input::new(&editor.pin)
                            .small()
                            .aria_label("New reference")
                            .disabled(self.busy),
                    ),
                )
                .child(
                    Button::new("add-reference")
                        .small()
                        .outline()
                        .label("Add")
                        .accessibility_label("Add reference")
                        .disabled(self.busy || pin.is_empty())
                        .on_click(cx.listener(|this, _, window, cx| this.add_pin(window, cx))),
                ),
        )
        .children(editor.trouble(&pin, notes, cx))
    }

    pub(super) fn context(&self, app: &Main, cx: &Context<Self>) -> Div {
        let Some(editor) = &self.editor else {
            return div();
        };
        v_flex()
            .gap_6()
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
            .min_h(px(28.))
            .gap_3()
            .justify_between()
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .when(dirty && !self.busy, |row| {
                        row.child(theme::dot(cx.theme().warning))
                    })
                    .child(
                        theme::note(cx)
                            .flex_1()
                            .min_w_0()
                            .when(dirty, |note| note.text_color(cx.theme().foreground))
                            .child(words),
                    ),
            )
            .child(buttons.flex_none().gap_2())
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
