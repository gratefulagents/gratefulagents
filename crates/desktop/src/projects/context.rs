//! What the runs of a project are told: its brief, decisions and references.
//! The user's edits outlive the page, and a change saved elsewhere meanwhile.

use std::collections::{BTreeMap, HashMap};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::model::day;
use runner_core::project::{Decision, Notes};

use super::{Open, Page};
use crate::app::App as Main;
use crate::{settings, setup, sidebar, theme};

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

pub(super) fn forget(key: &str, cx: &mut App) {
    cx.default_global::<Drafts>().0.remove(key);
}

fn keep(key: &str, draft: Draft, cx: &mut App) {
    let drafts = &mut cx.default_global::<Drafts>().0;
    if draft.notes == draft.base && draft.prompt.trim().is_empty() {
        drafts.remove(key);
    } else {
        drafts.insert(key.into(), draft);
    }
}

/// The same `notes`, with the day on each decision that is new or was written
/// again since `saved`.
pub(super) fn dated(mut notes: Notes, saved: &Notes) -> Notes {
    for one in &mut notes.decisions {
        if !saved.decisions.contains(one) {
            one.at = Some(sidebar::now());
        }
    }
    notes
}

/// Both sets of edits to `base`. Of two new briefs the user's is kept, and the
/// other one is returned beside it.
pub(super) fn merge(base: &Notes, mine: &Notes, theirs: &Notes) -> (Notes, Option<String>) {
    fn both<T: Clone>([base, mine, theirs]: [&[T]; 3], same: impl Fn(&T, &T) -> bool) -> Vec<T> {
        let has = |all: &[T], one: &T| all.iter().any(|other| same(other, one));
        let kept = |one: &&T| has(mine, one) || !has(base, one);
        let mut all: Vec<T> = theirs.iter().filter(kept).cloned().collect();
        for one in mine {
            if !has(base, one) && !has(&all, one) {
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
    // One that got another name stays, as does a decision that was written
    // again, even if the other side removed it.
    let renamed = |pin: &String| {
        let new = |notes: &Notes| {
            notes.pins.contains(pin) && notes.labels.get(pin) != base.labels.get(pin)
        };
        new(mine) || new(theirs)
    };
    let mut before = base.pins.clone();
    before.retain(|pin| !renamed(pin));
    let pins = both([&before, &mine.pins, &theirs.pins], String::eq);
    let label = |pin: &String| {
        let [was, own, other] = [base, mine, theirs].map(|notes| notes.labels.get(pin));
        let label = match mine.pins.contains(pin) {
            true if own != was || !theirs.pins.contains(pin) => own,
            _ => other,
        };
        Some((pin.clone(), label?.clone()))
    };
    // The same one can have got its day only when it was saved.
    let same = |a: &Decision, b: &Decision| (&a.text, &a.run) == (&b.text, &b.run);
    let decisions = [&*base.decisions, &mine.decisions, &theirs.decisions];
    let notes = Notes {
        brief,
        decisions: both(decisions, same),
        labels: pins.iter().filter_map(label).collect(),
        pins,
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
    at: Option<i64>,
}

pub(super) struct Editor {
    brief: Field,
    /// A brief saved elsewhere while the user wrote theirs.
    other: Option<SharedString>,
    decisions: Vec<Entry>,
    removed: Option<(usize, Entry)>,
    pins: Vec<String>,
    labels: BTreeMap<String, String>,
    pin: Entity<InputState>,
    label: Entity<InputState>,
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
        let mut line = |hint: &'static str| {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(hint));
            cx.subscribe_in(
                &input,
                window,
                |page: &mut Page, _, event, window, cx| match event {
                    InputEvent::Change => page.touched(cx),
                    InputEvent::PressEnter { .. } => page.add_pin(window, cx),
                    _ => {}
                },
            )
            .detach();
            input
        };
        let (pin, label) = (line("docs/design.md or https://…"), line("Name (optional)"));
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
            labels: notes.labels.clone(),
            pin,
            label,
            checked: false,
        };
        for one in &notes.decisions {
            editor.decide(&one.text, one.run.clone(), one.at, window, cx);
        }
        editor
    }

    pub fn decide(
        &mut self,
        text: &str,
        run: Option<String>,
        at: Option<i64>,
        window: &mut Window,
        cx: &mut Context<Page>,
    ) -> Field {
        let text = field(text, "What did you decide, and why?", (1, 12), window, cx);
        self.decisions.push(Entry {
            text: text.clone(),
            run,
            at,
        });
        text
    }

    /// What would be saved. A decision without text is none, and a reference
    /// still in its field counts, so that saving never leaves it behind.
    pub fn notes(&self, cx: &App) -> Notes {
        let (mut pins, mut labels) = (self.pins.clone(), self.labels.clone());
        let pin = self.pin.read(cx).value().trim().to_owned();
        let label = self.label.read(cx).value().trim().to_owned();
        if !pin.is_empty() {
            if !label.is_empty() {
                labels.insert(pin.clone(), label);
            }
            if !pins.contains(&pin) {
                pins.push(pin);
            }
        }
        Notes {
            brief: self.brief.read(cx).value().trim().into(),
            decisions: self
                .decisions
                .iter()
                .map(|one| Decision {
                    text: one.text.read(cx).value().trim().into(),
                    run: one.run.clone(),
                    at: one.at,
                })
                .filter(|one| !one.text.is_empty())
                .collect(),
            pins,
            labels,
        }
    }

    /// After a save, without taking the cursor out of what the user writes.
    pub fn settle(&mut self, saved: &Notes, window: &mut Window, cx: &mut Context<Page>) {
        self.decisions
            .retain(|one| !one.text.read(cx).value().trim().is_empty());
        for (one, saved) in self.decisions.iter_mut().zip(&saved.decisions) {
            one.at = saved.at;
        }
        self.pins = saved.pins.clone();
        self.labels = saved.labels.clone();
        self.clear_pin(window, cx);
        self.removed = None;
        self.other = None;
        self.checked = false;
    }

    fn clear_pin(&self, window: &mut Window, cx: &mut Context<Page>) {
        for input in [&self.pin, &self.label] {
            if !input.read(cx).value().is_empty() {
                input.update(cx, |input, cx| input.set_value("", window, cx));
            }
        }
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
        let Notes { pins, labels, .. } = editor.notes(cx);
        let notes = Notes {
            pins: pins.clone(),
            labels: labels.clone(),
            ..Notes::default()
        };
        if notes.check().is_err() {
            editor.checked = true;
            cx.notify();
            return;
        }
        editor.pins = pins;
        editor.labels = labels;
        editor.clear_pin(window, cx);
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

    /// When a decision was saved and the run it came from, as far as that is
    /// known.
    fn origin(&self, at: usize, one: &Entry, app: &Main, cx: &Context<Self>) -> Option<AnyElement> {
        let day = one.at.and_then(day);
        let Some(id) = &one.run else {
            let note = theme::note(cx).px(px(8.)).child(day?);
            return Some(note.into_any_element());
        };
        let dated = |words: &str| match &day {
            Some(day) => format!("{day} · {words}"),
            None => words.to_owned(),
        };
        let mut runs = app.list.iter();
        let Some(run) = runs.find(|run| run.id.id == *id && self.contains(run)) else {
            let note = theme::note(cx)
                .px(px(8.))
                .child(dated("From a run that is no longer listed"));
            return Some(note.into_any_element());
        };
        let id = run.id.clone();
        let source = Button::new(("decision-source", at))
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
                    .child(dated(&format!("From {}", run.title))),
            )
            .child(theme::icon(IconName::ChevronRight, cx))
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(Open {
                    run: id.clone(),
                    review: false,
                })
            }));
        Some(source.into_any_element())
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
                at: None,
            }],
            ..Notes::default()
        };
        let origin = self.origin(at, one, app, cx);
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
                    let text = editor.decide("", None, None, window, cx);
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

    fn reference(&self, at: usize, pin: &str, name: Option<&String>, cx: &Context<Self>) -> Div {
        let called = name.map_or(pin, String::as_str);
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
                .accessibility_label(format!("Open {called}"))
                .tooltip("Open in your browser")
                .on_click(move |_, _, cx| cx.open_url(&link))
        });
        let remove = Button::new(("remove-reference", at))
            .small()
            .ghost()
            .icon(theme::icon(IconName::Close, cx))
            .accessibility_label(format!("Remove {called}"))
            .tooltip("Remove")
            .disabled(self.busy)
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(editor) = &mut this.editor
                    && at < editor.pins.len()
                {
                    let pin = editor.pins.remove(at);
                    editor.labels.remove(&pin);
                }
                this.touched(cx);
            }));
        settings::row()
            .pr(px(6.))
            .py(px(6.))
            .child(settings::lane(theme::icon(icon, cx)).self_center())
            .children(name.map(|name| {
                div()
                    .flex_none()
                    .max_w(relative(0.5))
                    .truncate()
                    .text_sm()
                    .child(name.clone())
            }))
            .child(path.flex_1())
            .child(h_flex().flex_none().children(open).child(remove))
    }

    fn references(&self, editor: &Editor, cx: &Context<Self>) -> Div {
        let pin = editor.pin.read(cx).value().trim().to_owned();
        let Notes { pins, labels, .. } = editor.notes(cx);
        let notes = Notes {
            pins,
            labels,
            ..Notes::default()
        };
        let rows = editor.pins.iter().enumerate();
        let rows = rows.map(|(at, pin)| self.reference(at, pin, editor.labels.get(pin), cx));
        let field = Input::new(&editor.pin)
            .aria_label("New reference")
            .disabled(self.busy);
        let name = Input::new(&editor.label)
            .aria_label("Name of the reference")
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
                .flex_wrap()
                .child(div().flex_1().min_w(px(180.)).child(field))
                .child(div().w(px(160.)).child(name))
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

    use super::{dated, merge};

    fn notes(brief: &str, decisions: &[&str], pins: &[&str]) -> Notes {
        Notes {
            brief: brief.into(),
            decisions: decisions
                .iter()
                .map(|text| Decision {
                    text: (*text).into(),
                    run: None,
                    at: Some(1),
                })
                .collect(),
            pins: pins.iter().map(|pin| (*pin).into()).collect(),
            ..Notes::default()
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
    fn a_reference_keeps_the_name_it_was_given_on_either_side() {
        let named = |mut notes: Notes, labels: &[(&str, &str)]| {
            let labels = labels.iter().map(|(pin, label)| (*pin, *label));
            notes.labels = labels.map(|(a, b)| (a.into(), b.into())).collect();
            notes
        };
        let base = named(notes("", &[], &["x", "y", "z"]), &[("x", "Old")]);
        let mine = named(notes("", &[], &["x", "y", "z"]), &[("x", "Mine")]);
        let theirs = named(notes("", &[], &["x", "y"]), &[("x", "Old"), ("y", "Plan")]);
        let (both, _) = merge(&base, &mine, &theirs);
        let wanted = named(notes("", &[], &["x", "y"]), &[("x", "Mine"), ("y", "Plan")]);
        assert_eq!(both, wanted);

        // Also if it was removed on the other one.
        let gone = notes("", &[], &["y", "z"]);
        let renamed = named(notes("", &[], &["x", "y", "z"]), &[("x", "New")]);
        for (mine, theirs, pins) in [
            (&renamed, &gone, ["y", "z", "x"]),
            (&gone, &renamed, ["x", "y", "z"]),
        ] {
            let (both, _) = merge(&base, mine, theirs);
            assert_eq!(both, named(notes("", &[], &pins), &[("x", "New")]));
        }
        assert_eq!(merge(&base, &base, &gone).0, gone);
    }

    #[test]
    fn a_decision_saved_as_the_user_left_is_there_once() {
        let base = notes("", &["one"], &[]);
        let mut mine = notes("", &["one", "two"], &[]);
        mine.decisions[1].at = None;
        let saved = notes("", &["one", "two"], &[]);
        assert_eq!(merge(&base, &mine, &saved), (saved, None));
    }

    #[test]
    fn only_what_was_written_since_gets_a_new_day() {
        let saved = notes("", &["one", "two"], &[]);
        let edited = dated(notes("", &["one", "two, again"], &[]), &saved);
        assert_eq!(edited.decisions[0], saved.decisions[0]);
        assert!(edited.decisions[1].at > Some(1));
        // One from before has no day, and gets none by being there.
        let mut old = saved;
        old.decisions[0].at = None;
        assert_eq!(dated(old.clone(), &old), old);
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
