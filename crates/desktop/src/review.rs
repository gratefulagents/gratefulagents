//! All that a run changed, in one place: each file, with how many lines it
//! adds and removes and every line of its diff, from where the run started to
//! now, whoever made the changes. Lines can be commented on, and the comments
//! go to the agent with the next message, each saying where it belongs. A
//! file, or a part of one, can be taken back to how it was.

use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::diff::{
    Diff, DiffAnnotation, DiffFile, DiffGutterMarker, DiffHunkSeparator, DiffLinePosition,
    DiffLineRange, DiffSide, DiffState,
};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::changes::{self, Changed, Changes};
use service::Shipping;

use crate::app::{App, at_work};
use crate::runs::{RunId, Runs};
use crate::ship::Pulled;
use crate::theme::{self, Spinner};

/// How often the changes are read again while the run is at work and they
/// are shown.
const AGAIN: Duration = Duration::from_secs(5);

pub struct Review {
    pub run: RunId,
    pub(crate) runs: Runs,
    /// What the run is called, which a commit starts from.
    pub(crate) title: String,
    /// What the run changed, as last read, or why that could not be done.
    pub read: Option<Result<Changes, SharedString>>,
    diff: Entity<DiffState>,
    /// The parts that can be taken back, by where their first change is: the
    /// file and the part's number in it.
    parts: Rc<HashMap<DiffLinePosition, (usize, usize)>>,
    /// The comments that go with the next message, in the order written.
    pub comments: Vec<Comment>,
    writing: Option<Writing>,
    /// Whether the run's agent is at work, so nothing can be taken back.
    pub working: bool,
    /// What went wrong last.
    pub(crate) problem: Option<SharedString>,
    /// Where the work stands in Git, and its pull request if it has one.
    pub(crate) shipping: Option<Shipping>,
    pub(crate) pulled: Option<Pulled>,
    reading: Option<Task<()>>,
    /// Whether to read again once this read is done.
    again: bool,
    read_at: Option<Instant>,
}

pub struct Comment {
    id: u64,
    range: DiffLineRange,
    /// The lines it is about, as the diff shows them.
    quoted: String,
    text: SharedString,
}

/// A comment being written.
struct Writing {
    range: DiffLineRange,
    editor: Entity<TextareaState>,
    _enter: Subscription,
}

impl Review {
    pub fn new(runs: &Runs, run: RunId, title: String, cx: &mut Context<Self>) -> Self {
        let diff = cx.new(|cx| DiffState::new(Vec::<DiffFile>::new(), cx).with_context_lines(None));
        let mut this = Self {
            run,
            runs: runs.clone(),
            title,
            read: None,
            diff,
            parts: Rc::default(),
            comments: Vec::new(),
            writing: None,
            working: false,
            problem: None,
            shipping: None,
            pulled: None,
            reading: None,
            again: false,
            read_at: None,
        };
        this.read_again(cx);
        this
    }

    /// What all the files add and remove, once that is known.
    pub fn lines(&self) -> Option<(usize, usize)> {
        match &self.read {
            Some(Ok(changes)) => Some(changes.lines()),
            _ => None,
        }
    }

    /// Read again what the run changed.
    pub fn read_again(&mut self, cx: &mut Context<Self>) {
        if self.reading.is_some() {
            self.again = true;
            return;
        }
        let (runs, run) = (self.runs.clone(), self.run.clone());
        let read = tokio::spawn(async move { runs.changes(&run).await });
        self.reading = Some(cx.spawn(async move |this, cx| {
            let read = read.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                this.reading = None;
                this.read_at = Some(Instant::now());
                match read {
                    Ok(changes) => this.show(changes, cx),
                    Err(error) => this.read = Some(Err(format!("{error:#}").into())),
                }
                this.read_shipping(cx);
                if std::mem::take(&mut this.again) {
                    this.read_again(cx);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Read again if that was not done for a while.
    pub fn read_if_old(&mut self, cx: &mut Context<Self>) {
        if self.read_at.is_none_or(|at| at.elapsed() >= AGAIN) {
            self.read_again(cx);
        }
    }

    fn show(&mut self, changes: Changes, cx: &mut Context<Self>) {
        let mut parts = HashMap::new();
        let files = changes.files.iter().enumerate().map(|(at, file)| {
            for (number, part) in file
                .patch
                .iter()
                .flat_map(|patch| changes::parts(patch))
                .enumerate()
            {
                let (new, line) = part.first;
                let side = if new {
                    DiffSide::Modified
                } else {
                    DiffSide::Original
                };
                parts.insert(
                    DiffLinePosition::new(file.path.clone(), side, line),
                    (at, number),
                );
            }
            let patch = match &file.patch {
                Some(patch) => patch.clone(),
                // Only its name, with what it is said in place of its lines.
                None => format!("diff --git a/{0} b/{0}\n", file.path),
            };
            let parsed = DiffFile::parse(&patch)
                .ok()
                .and_then(|files| files.into_iter().next());
            parsed.map(|parsed| parsed.with_language(crate::patch::language(&file.path)))
        });
        let files: Vec<DiffFile> = files.flatten().collect();
        self.diff.update(cx, |diff, cx| diff.set_files(files, cx));
        self.parts = Rc::new(parts);
        self.read = Some(Ok(changes));
    }

    /// Start a comment on `range`.
    fn write(&mut self, range: DiffLineRange, window: &mut Window, cx: &mut Context<Self>) {
        let editor = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 8)
                .submit_on_enter(true)
                .placeholder("Say what should be different here")
        });
        editor.update(cx, |editor, cx| editor.focus(window, cx));
        let enter = cx.subscribe(&editor, |this, _, event, cx| {
            if let InputEvent::PressEnter { shift: false, .. } = event {
                this.keep_comment(cx);
            }
        });
        self.writing = Some(Writing {
            range,
            editor,
            _enter: enter,
        });
        cx.notify();
    }

    fn keep_comment(&mut self, cx: &mut Context<Self>) {
        let Some(writing) = self.writing.take() else {
            return;
        };
        let text = writing.editor.read(cx).value().trim().to_owned();
        if !text.is_empty() {
            let quoted = quoted(self.diff.read(cx), &writing.range);
            let id = self.comments.iter().map(|comment| comment.id + 1).max();
            self.comments.push(Comment {
                id: id.unwrap_or(0),
                range: writing.range,
                quoted,
                text: text.into(),
            });
        }
        self.diff
            .update(cx, |diff, cx| diff.set_selected_lines(None, cx));
        cx.notify();
    }

    pub fn clear_comments(&mut self, cx: &mut Context<Self>) {
        self.comments.clear();
        cx.notify();
    }

    /// The message that sends the comments, with what the user typed.
    pub fn message(&self, typed: &str) -> String {
        message(&self.comments, typed)
    }

    /// Ask whether to take back `file`, or `part` of it, and do so.
    fn ask_take_back(
        &mut self,
        file: usize,
        part: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Ok(changes)) = &self.read else {
            return;
        };
        let Some(seen) = changes.files.get(file).cloned() else {
            return;
        };
        let (title, words) = what_goes(&seen, part);
        let this = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let (this, seen) = (this.clone(), seen.clone());
            dialog
                .title(title.clone())
                .description(words.clone())
                .ok_text("Take back")
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .on_ok(move |_, _, cx| {
                    let seen = seen.clone();
                    this.update(cx, |this, cx| this.take_back(seen, part, cx))
                        .ok();
                    true
                })
        });
    }

    fn take_back(&mut self, seen: Changed, part: Option<usize>, cx: &mut Context<Self>) {
        let (runs, run) = (self.runs.clone(), self.run.clone());
        let taken = tokio::spawn(async move { runs.take_back(&run, &seen, part).await });
        cx.spawn(async move |this, cx| {
            let taken = taken.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                this.problem = taken.err().map(|error| format!("{error:#}").into());
                this.read_again(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn render_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let changes = match &self.read {
            None => {
                return h_flex()
                    .p_6()
                    .gap_2()
                    .justify_center()
                    .text_sm()
                    .text_color(muted)
                    .child(Spinner::new().small())
                    .child("Looking at what changed…")
                    .into_any_element();
            }
            Some(Err(why)) => {
                let icon = Icon::new(IconName::Info);
                return theme::notice(icon, muted, why.clone(), cx)
                    .p_6()
                    .into_any_element();
            }
            Some(Ok(changes)) if changes.is_empty() => {
                return theme::note(cx)
                    .p_6()
                    .text_center()
                    .child("Nothing has changed since the run started.")
                    .into_any_element();
            }
            Some(Ok(changes)) => changes,
        };
        let files = Rc::new(changes.files.clone());
        let this = cx.entity().downgrade();
        let working = self.working;
        let markers = self.parts.keys().enumerate().map(|(number, at)| {
            DiffGutterMarker::new(("part", number), at.clone()).with_label("Take back this part")
        });
        let annotations = self
            .comments
            .iter()
            .map(|comment| DiffAnnotation::line(("comment", comment.id), end_of(&comment.range)))
            .chain(
                self.writing
                    .as_ref()
                    .map(|writing| DiffAnnotation::line("writing", end_of(&writing.range))),
            );
        let header = {
            let (this, files) = (this.clone(), files.clone());
            move |file: &DiffFile, _: &mut Window, cx: &mut gpui_kit::App| {
                let at = files.iter().position(|changed| {
                    changed.path == **file.path()
                        || file
                            .original_path()
                            .is_some_and(|path| changed.path == **path)
                });
                let Some(at) = at else {
                    return div().into_any_element();
                };
                let changed = &files[at];
                let this = this.clone();
                h_flex()
                    .gap_2()
                    .when(changed.others, |row| {
                        row.child(
                            theme::note(cx)
                                .child("Also changed by others")
                                .id(("others", at))
                                .tooltip(|window, cx| {
                                    Tooltip::new(
                                        "You or another run also changed this file while the run \
                                         went on.",
                                    )
                                    .build(window, cx)
                                }),
                        )
                    })
                    .child(
                        Button::new(("take-back", at))
                            .ghost()
                            .xsmall()
                            .icon(theme::icon(Extra::Undo2, cx).xsmall())
                            .label("Take back")
                            .disabled(working)
                            .tooltip(match working {
                                true => "Wait until the run is done, or stop it",
                                false => "Take this file back to how it was when the run started",
                            })
                            .on_click(move |_, window, cx| {
                                this.update(cx, |this, cx| {
                                    this.ask_take_back(at, None, window, cx)
                                })
                                .ok();
                            }),
                    )
                    .into_any_element()
            }
        };
        let marker = {
            let (this, parts) = (this.clone(), self.parts.clone());
            move |marker: &DiffGutterMarker, _: &mut Window, cx: &mut gpui_kit::App| {
                let found = parts.get(marker.position()).copied();
                let this = this.clone();
                Button::new(marker.id().clone())
                    .ghost()
                    .xsmall()
                    .icon(theme::icon(Extra::Undo2, cx).xsmall())
                    .accessibility_label(marker.label().clone())
                    .tooltip(marker.label().clone())
                    .disabled(working || found.is_none())
                    .on_click(move |_, window, cx| {
                        if let Some((file, part)) = found {
                            this.update(cx, |this, cx| {
                                this.ask_take_back(file, Some(part), window, cx)
                            })
                            .ok();
                        }
                    })
            }
        };
        let notice = {
            let files = files.clone();
            move |file: &DiffFile, _: &mut Window, cx: &mut gpui_kit::App| {
                let changed = files.iter().find(|changed| changed.path == **file.path())?;
                let words = match changed.lines {
                    None => "A binary file. All of it can be taken back.",
                    Some(_) => "Too large to show here. All of it can be taken back.",
                };
                Some(theme::note(cx).px_3().py_2().child(words))
            }
        };
        let annotation = {
            let this = this.clone();
            move |annotation: &DiffAnnotation, _: &mut Window, cx: &mut gpui_kit::App| {
                let Some(review) = this.upgrade() else {
                    return div().into_any_element();
                };
                let review = review.read(cx);
                if annotation.id() == &ElementId::from("writing") {
                    let editor = review
                        .writing
                        .as_ref()
                        .map(|writing| writing.editor.clone());
                    return match editor {
                        Some(editor) => writing_box(&this, &editor, cx),
                        None => div().into_any_element(),
                    };
                }
                let comment = review
                    .comments
                    .iter()
                    .find(|comment| annotation.id() == &ElementId::from(("comment", comment.id)));
                match comment.map(|comment| (comment.id, comment.text.clone())) {
                    Some((id, text)) => comment_box(&this, id, text, cx),
                    None => div().into_any_element(),
                }
            }
        };
        Diff::new(&self.diff)
            .size_full()
            .border_0()
            .rounded_none()
            .soft_wrap(true)
            .hunk_separator(DiffHunkSeparator::Simple)
            .render_header_suffix(header)
            .notice(notice)
            .gutter_markers(markers)
            .render_gutter_marker(marker)
            .annotations(annotations)
            .render_annotation(annotation)
            .on_add_annotation(move |range, window, cx| {
                this.update(cx, |this, cx| this.write(range.clone(), window, cx))
                    .ok();
            })
            .into_any_element()
    }
}

impl Render for Review {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let summary = match &self.read {
            Some(Ok(changes)) if !changes.is_empty() => {
                let (added, removed) = changes.lines();
                let files = match changes.files.len() {
                    1 => "1 file changed".to_owned(),
                    many => format!("{many} files changed"),
                };
                Some((files, added, removed))
            }
            _ => None,
        };
        let close = cx.listener(|this, _, _, cx| {
            this.problem = None;
            cx.notify();
        });
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .flex_none()
                    .h(px(36.))
                    .px_4()
                    .gap_3()
                    .border_b_1()
                    .border_color(theme.border)
                    .text_sm()
                    .children(summary.map(|(files, added, removed)| {
                        h_flex()
                            .gap_2()
                            .child(div().font_weight(FontWeight::MEDIUM).child(files))
                            .child(crate::tool::counts(added, removed, cx))
                    }))
                    .child(
                        theme::note(cx)
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child("Since the run started. Select lines to comment on them."),
                    )
                    .when(self.reading.is_some(), |this| {
                        this.child(Spinner::new().xsmall())
                    })
                    .child(
                        Button::new("read-changes")
                            .ghost()
                            .xsmall()
                            .icon(theme::icon(Extra::RefreshCw, cx).xsmall())
                            .accessibility_label("Look again")
                            .tooltip("Look again")
                            .on_click(cx.listener(|this, _, _, cx| this.read_again(cx))),
                    ),
            )
            .children(self.render_ship(cx))
            .children(self.problem.clone().map(|problem| {
                div()
                    .px_4()
                    .pt_2()
                    .child(theme::problem("take-back-problem", problem, close, cx))
            }))
            .child(div().flex_1().min_h_0().child(self.render_body(cx)))
    }
}

/// A message with `comments`, each saying exactly where it belongs, and then
/// what the user `typed`.
fn message(comments: &[Comment], typed: &str) -> String {
    if comments.is_empty() {
        return typed.to_owned();
    }
    let mut message = String::from("Comments on the changes:\n");
    for (number, comment) in comments.iter().enumerate() {
        let fence = fence(&comment.quoted);
        message.push_str(&format!(
            "\n{}. `{}`, {}:\n{fence}\n{}\n{fence}\n{}\n",
            number + 1,
            comment.range.path(),
            lines(&comment.range),
            comment.quoted,
            comment.text,
        ));
    }
    if !typed.trim().is_empty() {
        message.push_str(&format!("\n{}", typed.trim()));
    }
    message
}

/// The box a comment is written in.
fn writing_box(
    review: &WeakEntity<Review>,
    editor: &Entity<TextareaState>,
    cx: &mut gpui_kit::App,
) -> AnyElement {
    let theme = cx.theme();
    let (keep, cancel) = (review.clone(), review.clone());
    v_flex()
        .m_2()
        .p_2()
        .gap_2()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.ring)
        .bg(theme.background)
        .child(
            Textarea::new(editor)
                .appearance(false)
                .aria_label("Your comment"),
        )
        .child(
            h_flex()
                .gap_2()
                .justify_end()
                .child(
                    Button::new("cancel-comment")
                        .ghost()
                        .xsmall()
                        .label("Cancel")
                        .on_click(move |_, _, cx| {
                            cancel
                                .update(cx, |this, cx| {
                                    this.writing = None;
                                    cx.notify();
                                })
                                .ok();
                        }),
                )
                .child(
                    Button::new("keep-comment")
                        .primary()
                        .xsmall()
                        .label("Comment")
                        .on_click(move |_, _, cx| {
                            keep.update(cx, |this, cx| this.keep_comment(cx)).ok();
                        }),
                ),
        )
        .into_any_element()
}

/// A comment written, which goes with the next message.
fn comment_box(
    review: &WeakEntity<Review>,
    id: u64,
    text: SharedString,
    cx: &mut gpui_kit::App,
) -> AnyElement {
    let theme = cx.theme();
    let review = review.clone();
    h_flex()
        .m_2()
        .px_3()
        .py_2()
        .gap_2()
        .items_start()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .bg(theme.muted)
        .text_sm()
        .child(theme::icon(Extra::MessageSquareText, cx).small().mt(px(2.)))
        .child(div().flex_1().min_w_0().child(text))
        .child(
            Button::new(("remove-comment", id))
                .ghost()
                .xsmall()
                .icon(IconName::Close)
                .accessibility_label("Remove the comment")
                .tooltip("Remove the comment")
                .on_click(move |_, _, cx| {
                    review
                        .update(cx, |this, cx| {
                            this.comments.retain(|comment| comment.id != id);
                            cx.notify();
                        })
                        .ok();
                }),
        )
        .into_any_element()
}

/// Where the box under `range` goes: under its last line.
fn end_of(range: &DiffLineRange) -> DiffLinePosition {
    DiffLinePosition::new(range.path().clone(), range.end_side(), range.end())
}

/// The lines `range` covers, in the order the diff shows them, those taken
/// away with a minus before them.
fn quoted(diff: &DiffState, range: &DiffLineRange) -> String {
    let Some(file) = diff.files().iter().find(|file| file.path() == range.path()) else {
        return String::new();
    };
    let lines: Vec<(DiffLinePosition, &SharedString)> = file.source_lines().collect();
    let at = |side: DiffSide, line: usize| {
        lines
            .iter()
            .position(|(at, _)| at.side() == side && at.line() == line)
    };
    let (Some(one), Some(other)) = (
        at(range.side(), range.start()),
        at(range.end_side(), range.end()),
    ) else {
        return String::new();
    };
    let shown = &lines[one.min(other)..=one.max(other)];
    let shown = shown.iter().map(|(at, text)| match at.side() {
        DiffSide::Original => format!("-{text}"),
        DiffSide::Modified => format!(" {text}"),
    });
    shown.collect::<Vec<_>>().join("\n")
}

/// Which lines `range` is, as the user and the agent count them.
fn lines(range: &DiffLineRange) -> String {
    let (from, to) = (
        range.start().min(range.end()),
        range.start().max(range.end()),
    );
    let before = match range.side() {
        DiffSide::Original => " as they were before",
        DiffSide::Modified => "",
    };
    match (range.side() == range.end_side(), from == to) {
        (true, true) if before.is_empty() => format!("line {from}"),
        (true, true) => format!("line {from} as it was before"),
        (true, false) => format!("lines {from}–{to}{before}"),
        (false, _) => format!("around line {}", range.end()),
    }
}

/// A fence for code that holds `text`: longer than any run of backticks in it.
fn fence(text: &str) -> String {
    let longest = text
        .split(|letter| letter != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    "`".repeat(longest.max(2) + 1)
}

/// What the user is asked before taking back `file`, or `part` of it.
fn what_goes(file: &Changed, part: Option<usize>) -> (SharedString, SharedString) {
    let name = &file.path;
    let mut words = match (part, file.was, file.is) {
        (Some(_), _, _) => format!(
            "These lines of {name} go back to how they were when the run started. The rest of \
             the file stays as it is."
        ),
        (None, false, _) => format!("{name} was not there when the run started, so it is deleted."),
        (None, true, false) => format!("{name} is put back as it was when the run started."),
        (None, true, true) => {
            format!(
                "{name} goes back to how it was when the run started, and loses all it shows here."
            )
        }
    };
    if file.others {
        words.push_str(
            " You or another run also changed this file while the run went on, and those changes \
             go too.",
        );
    }
    let title = match part {
        Some(_) => "Take back this part?",
        None => "Take back this file?",
    };
    (title.into(), words.into())
}

impl App {
    /// The review of the run that is shown, made when first wanted.
    pub(crate) fn review(&mut self, cx: &mut Context<Self>) -> Option<Entity<Review>> {
        let run = self.shown.as_ref()?.read(cx).run.clone();
        if let Some(review) = self
            .review
            .as_ref()
            .filter(|review| review.read(cx).run == run)
        {
            return Some(review.clone());
        }
        let review = self.new_review(run, cx);
        self.review = Some(review.clone());
        Some(review)
    }

    /// The review of `run`, which says how much it changed.
    pub(crate) fn new_review(&self, run: RunId, cx: &mut Context<Self>) -> Entity<Review> {
        let title = self.list.iter().find(|listed| listed.id == run);
        let title = title.map(|listed| listed.title.clone()).unwrap_or_default();
        let review = cx.new(|cx| Review::new(&self.runs, run, title, cx));
        cx.observe(&review, |_, _, cx| cx.notify()).detach();
        review
    }

    /// Show what the run changed, or the conversation again.
    pub(crate) fn toggle_review(&mut self, cx: &mut Context<Self>) {
        self.zoom_in(cx);
        self.reviewing = !self.reviewing;
        if self.reviewing
            && let Some(review) = self.review(cx)
        {
            review.update(cx, |review, cx| review.read_again(cx));
        }
        cx.notify();
    }

    /// The button over a run that shows what it changed, with how much.
    pub(crate) fn render_changes_button(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let review = self.review.as_ref()?.read(cx);
        let lines = review.lines();
        let label = match lines {
            Some((0, 0)) | None => "Changes".to_owned(),
            Some((added, removed)) => format!("+{added} −{removed}"),
        };
        let button = Button::new("changes")
            .ghost()
            .small()
            .selected(self.reviewing)
            .icon(theme::icon(Extra::FileDiff, cx).small())
            .label(label)
            .accessibility_label(match self.reviewing {
                true => "Show the conversation",
                false => "Show what the run changed",
            })
            .tooltip(match self.reviewing {
                true => "Back to the conversation",
                false => "What the run changed, since it started",
            })
            .on_click(cx.listener(|this, _, _, cx| this.toggle_review(cx)));
        Some(div().flex_none().ml_auto().child(button).into_any_element())
    }

    /// That comments go with the next message, above the message box.
    pub(crate) fn render_comments_note(&self, cx: &mut Context<Self>) -> Option<Div> {
        let review = self.review.as_ref()?;
        let count = review.read(cx).comments.len();
        let words = match count {
            0 => return None,
            1 => "1 comment on the changes goes with your next message.".to_owned(),
            many => format!("{many} comments on the changes go with your next message."),
        };
        let review = review.clone();
        let clear = Button::new("clear-comments")
            .outline()
            .xsmall()
            .label("Clear")
            .accessibility_label("Remove the comments")
            .on_click(cx.listener(move |_, _, _, cx| {
                review.update(cx, |review, cx| review.clear_comments(cx));
            }));
        let icon = Icon::new(Extra::MessageSquareText);
        Some(theme::notice(icon, cx.theme().muted_foreground, words, cx).child(clear))
    }

    /// Keep the review of the shown run up to date with what it does.
    pub(crate) fn review_changed(&mut self, ended: bool, cx: &mut Context<Self>) {
        let run = self.shown_run(cx);
        let working = run.is_some_and(at_work);
        let Some(review) = self.review.clone() else {
            return;
        };
        let reviewing = self.reviewing;
        review.update(cx, |review, cx| {
            // A new run can open its review before it first appears in the list.
            if let Some(run) = run {
                review.title.clone_from(&run.title);
            }
            review.working = working;
            if ended || (reviewing && working) {
                review.read_if_old(cx);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::component::diff::{DiffLineRange, DiffSide};
    use runner_core::changes::Changed;

    use super::{Comment, fence, lines, message, what_goes};

    fn range(side: DiffSide, start: usize, end: usize) -> DiffLineRange {
        DiffLineRange::new("src/a.rs", side, start, end)
    }

    #[test]
    fn a_comment_says_which_lines_it_is_about() {
        assert_eq!(lines(&range(DiffSide::Modified, 12, 12)), "line 12");
        assert_eq!(lines(&range(DiffSide::Modified, 14, 12)), "lines 12–14");
        assert_eq!(
            lines(&range(DiffSide::Original, 3, 4)),
            "lines 3–4 as they were before"
        );
        let across = range(DiffSide::Original, 3, 5).with_end_side(DiffSide::Modified);
        assert_eq!(lines(&across), "around line 5");
        assert_eq!(fence("let a = `b`;"), "```");
        assert_eq!(fence("````"), "`````");
    }

    #[test]
    fn comments_go_as_one_message_that_says_where_each_belongs() {
        let comment = |id, range, quoted: &str, text: &str| Comment {
            id,
            range,
            quoted: quoted.into(),
            text: text.into(),
        };
        let comments = [
            comment(
                0,
                range(DiffSide::Modified, 8, 9),
                " 2 if is_leap(year) => 29,\n 2 => 28,",
                "Keep it short.",
            ),
            comment(
                1,
                range(DiffSide::Original, 3, 3),
                "-Dates.",
                "Why did this go?",
            ),
        ];
        let sent = message(&comments, "  And run the tests. ");
        assert_eq!(
            sent,
            "Comments on the changes:\n\n\
             1. `src/a.rs`, lines 8–9:\n```\n 2 if is_leap(year) => 29,\n 2 => 28,\n```\nKeep it short.\n\n\
             2. `src/a.rs`, line 3 as it was before:\n```\n-Dates.\n```\nWhy did this go?\n\n\
             And run the tests."
        );
        assert_eq!(message(&[], "Just this."), "Just this.");
    }

    #[test]
    fn taking_back_says_what_goes_and_whose_it_was() {
        let mut file = Changed {
            path: "src/a.rs".into(),
            lines: Some((2, 1)),
            was: true,
            is: true,
            now: "abc".into(),
            others: false,
            patch: None,
        };
        let (title, words) = what_goes(&file, None);
        assert_eq!(title, "Take back this file?");
        assert!(words.contains("loses all it shows here") && !words.contains("another run"));
        file.others = true;
        let (_, words) = what_goes(&file, Some(0));
        assert!(words.contains("These lines") && words.contains("those changes go too"));
        file.was = false;
        assert!(what_goes(&file, None).1.contains("so it is deleted"));
    }
}
