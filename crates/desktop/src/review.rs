//! All that a run changed, in one place: how much, what of it has left this
//! Mac, each file, and every line of its diff, from where the run started to
//! now, whoever made the changes. Lines can be commented on, and the comments
//! go to the agent with the next message, each saying where it belongs. A
//! file, or a part of one, can be taken back to how it was.
//!
//! The list of the files leads through their lines and follows them. It is
//! beside them where there is room, or in the side panel if that is open.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::diff::{
    Diff, DiffAnnotation, DiffFile, DiffGutterMarker, DiffHunkSeparator, DiffLinePosition,
    DiffLineRange, DiffSide, DiffState,
};
use gpui_kit::component::input::{self, InputEvent, Textarea, TextareaState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _,
    StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::changes::{self, Changed, Changes, Lines};
use runner_core::tools::visible;
use runner_core::words::sentence;
use service::Shipping;

use crate::app::{App, at_work};
use crate::panel::{Fit, chevron};
use crate::runs::{RunId, Runs};
use crate::ship::{Pulled, Step};
use crate::theme::{self, Spinner};
use crate::{pulls, tool};

/// How often the changes are read again while the run is at work and they
/// are shown.
const AGAIN: Duration = Duration::from_secs(5);
/// From this width on the files are listed beside their lines, in a column
/// this wide.
const WIDE: Pixels = px(720.);
const LIST: Pixels = px(272.);
/// With less than this to look at the changes in, nothing is over them that
/// is not needed.
const LOW: Pixels = px(600.);
/// How high a row of that list is.
pub(crate) const FILE: Pixels = px(28.);

pub struct Review {
    pub run: RunId,
    pub(crate) runs: Runs,
    app: WeakEntity<App>,
    /// What the run is called, which a commit starts from.
    pub(crate) title: String,
    /// What the run changed, as last read, or why that could not be done.
    pub read: Option<Result<Changes, SharedString>>,
    diff: Entity<DiffState>,
    /// The parts that can be taken back, by where their first change is: the
    /// file and the part's number in it.
    parts: Rc<HashMap<DiffLinePosition, (usize, usize)>>,
    /// The file the list marks: the one whose lines are on top, or the one
    /// that was chosen since and may not come so high.
    at: usize,
    top: Option<usize>,
    chosen: bool,
    /// Whether the list is open where it takes room from the lines, once the
    /// user said.
    listed: Option<bool>,
    /// Its rows, for the keys, and how far it is scrolled.
    rows: Vec<FocusHandle>,
    pub(crate) scroll: ScrollHandle,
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
    /// The step the work is being taken through, and whether that is over and
    /// only has to be read.
    pub(crate) sending: Option<(Step, bool)>,
    reading: Option<Task<()>>,
    /// Whether the user asked for that.
    looking: bool,
    /// Whether to read again once this read is done.
    again: bool,
    read_at: Option<Instant>,
    /// The number of the run's last event when the panel last had it counted.
    counted: i64,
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
    /// Whether its box was brought into view.
    placed: bool,
    _enter: Subscription,
}

/// Where things are in the lines, as they say while they are laid out: the
/// top and the end of them all, which file is on top, and the end of the box
/// a comment is written in.
#[derive(Default)]
struct Top {
    edge: Cell<Pixels>,
    end: Cell<Pixels>,
    file: Cell<Option<usize>>,
    writing: Cell<Option<Pixels>>,
}

impl Review {
    pub fn new(
        app: WeakEntity<App>,
        runs: &Runs,
        run: RunId,
        title: String,
        cx: &mut Context<Self>,
    ) -> Self {
        let diff = cx.new(|cx| DiffState::new(Vec::<DiffFile>::new(), cx).with_context_lines(None));
        let mut this = Self {
            run,
            runs: runs.clone(),
            app,
            title,
            read: None,
            diff,
            parts: Rc::default(),
            at: 0,
            top: None,
            chosen: false,
            listed: None,
            rows: Vec::new(),
            scroll: ScrollHandle::new(),
            comments: Vec::new(),
            writing: None,
            working: false,
            problem: None,
            shipping: None,
            pulled: None,
            sending: None,
            reading: None,
            looking: false,
            again: false,
            read_at: None,
            counted: 0,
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

    /// The files it changed, as far as that is known.
    pub(crate) fn files(&self) -> &[Changed] {
        match &self.read {
            Some(Ok(changes)) => &changes.files,
            _ => &[],
        }
    }

    /// Whether any of it is the run's own.
    pub(crate) fn changed_itself(&self) -> bool {
        self.files().iter().any(|file| !file.others)
    }

    /// The file at `path`, as far as it is known.
    pub(crate) fn changed(&self, path: &str) -> Changed {
        let mut files = self.files().iter();
        let found = files.find(|file| file.path == path).cloned();
        found.unwrap_or_else(|| Changed {
            path: path.to_owned(),
            lines: Some((0, 0)),
            was: true,
            is: true,
            now: String::new(),
            others: false,
            patch: None,
        })
    }

    /// Read again what the run changed.
    pub fn read_again(&mut self, cx: &mut Context<Self>) {
        match self.reading {
            Some(_) => self.again = true,
            None => self.read_now(true, cx),
        }
    }

    /// Read what the run changed and where that stands, with its pull request
    /// if `ask`.
    fn read_now(&mut self, ask: bool, cx: &mut Context<Self>) {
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
                this.read_shipping(ask, cx);
                match std::mem::take(&mut this.again) {
                    true => this.read_again(cx),
                    false => this.looking = false,
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn is_old(&self) -> bool {
        self.read_at.is_none_or(|at| at.elapsed() >= AGAIN)
    }

    /// Read again if that was not done for a while.
    pub fn read_if_old(&mut self, cx: &mut Context<Self>) {
        if self.is_old() {
            self.read_again(cx);
        }
    }

    /// The same for what the panel tells while the run is at work, if it did
    /// anything since: `last` is the number of its last event. Its pull
    /// request can wait until it is done, as GitHub answers only so many
    /// questions an hour.
    fn count_if_old(&mut self, last: i64, cx: &mut Context<Self>) {
        if self.counted != last && self.reading.is_none() && self.is_old() {
            self.counted = last;
            self.read_now(false, cx);
        }
    }

    fn show(&mut self, changes: Changes, cx: &mut Context<Self>) {
        if matches!(&self.read, Some(Ok(shown)) if *shown == changes) {
            return;
        }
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
        // The user goes on reading where they were, as the agent goes on.
        let place = self.place(cx);
        self.diff.update(cx, |diff, cx| {
            let marked = diff.selected_lines();
            diff.set_files(files, cx);
            match place {
                Some((_, Some(line))) if diff.has_line(&line) => diff.scroll_to_line(line, cx),
                Some((path, _)) => diff.scroll_to_file(&path, cx),
                None => {}
            }
            diff.set_selected_lines(marked, cx);
        });
        let marked = self.files().get(self.at).map(|file| file.path.clone());
        let same = |file: &Changed| Some(&file.path) == marked.as_ref();
        self.at = changes.files.iter().position(same).unwrap_or_default();
        self.top = None;
        self.chosen = true;
        self.rows
            .resize_with(changes.files.len(), || cx.focus_handle());
        self.parts = Rc::new(parts);
        self.read = Some(Ok(changes));
    }

    /// Where the user is in the lines: which file is on top, and the first
    /// line of it under its header, unless it is at its start.
    fn place(&self, cx: &gpui_kit::App) -> Option<(SharedString, Option<DiffLinePosition>)> {
        // How many lines the header covers.
        const UNDER: usize = 2;
        let diff = self.diff.read(cx);
        let tops = [DiffSide::Original, DiffSide::Modified]
            .into_iter()
            .filter_map(|side| {
                let line = diff.top_visible_line(side)?;
                let mut files = diff.files().iter();
                let file = files.position(|file| file.path() == line.path())?;
                let mut lines = diff.files()[file].source_lines();
                Some((file, lines.position(|(at, _)| at == line)?))
            });
        let (file, line) = tops.min()?;
        let file = &diff.files()[file];
        let under = file.source_lines().nth(line + UNDER);
        let under = under.filter(|_| line > 0).map(|(at, _)| at);
        Some((file.path().clone(), under))
    }

    /// Go to the lines of the file at `at`.
    fn choose(&mut self, at: usize, cx: &mut Context<Self>) {
        let Some(path) = self.files().get(at).map(|file| file.path.clone()) else {
            return;
        };
        self.diff.update(cx, |diff, cx| {
            diff.set_file_collapsed(&path, false, cx);
            diff.scroll_to_file(&path, cx);
        });
        (self.at, self.chosen) = (at, true);
        self.scroll.scroll_to_item(at);
        cx.notify();
    }

    /// The lines of the file at `top` are on top now.
    fn reached(&mut self, top: usize, cx: &mut Context<Self>) {
        let other = self.top.replace(top) != Some(top);
        if !std::mem::take(&mut self.chosen) && other && self.at != top {
            self.at = top;
            self.scroll.scroll_to_item(top);
            cx.notify();
        }
    }

    /// Start a comment on `range`. What was written on other lines is kept.
    fn write(&mut self, range: DiffLineRange, window: &mut Window, cx: &mut Context<Self>) {
        self.keep_comment(window, cx);
        let editor = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 8)
                .submit_on_enter(true)
                .placeholder("Say what should be different here")
        });
        editor.update(cx, |editor, cx| editor.focus(window, cx));
        let enter = cx.subscribe_in(&editor, window, |this, _, event, window, cx| {
            if let InputEvent::PressEnter { shift: false, .. } = event {
                this.keep_comment(window, cx);
            }
        });
        self.writing = Some(Writing {
            range,
            editor,
            placed: false,
            _enter: enter,
        });
        cx.notify();
    }

    /// The box for a comment was laid out for the first time. If it is `cut`
    /// off, what it is about goes to the top, and it is in view under that.
    fn placed(&mut self, cut: bool, cx: &mut Context<Self>) {
        let Some(writing) = self.writing.as_mut().filter(|writing| !writing.placed) else {
            return;
        };
        writing.placed = true;
        if cut {
            let range = &writing.range;
            let first = DiffLinePosition::new(range.path().clone(), range.side(), range.start());
            self.diff
                .update(cx, |diff, cx| diff.scroll_to_line(first, cx));
        }
    }

    fn keep_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
        self.stop_writing(window, cx);
    }

    /// Without the box for a comment, and back in the lines if the user was
    /// in it.
    fn stop_writing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.writing = None;
        self.diff.update(cx, |diff, cx| {
            diff.set_selected_lines(None, cx);
            diff.focus_handle(cx).focus(window, cx);
        });
        cx.notify();
    }

    pub fn clear_comments(&mut self, cx: &mut Context<Self>) {
        self.comments.clear();
        cx.notify();
    }

    /// The message that sends the comments, with what the user typed.
    pub fn message(&self, typed: &str) -> String {
        let comments = self.comments.iter().map(|comment| changes::Comment {
            path: comment.range.path().to_string(),
            lines: lines(&comment.range),
            quoted: comment.quoted.clone(),
            text: comment.text.to_string(),
        });
        changes::commented(&comments.collect::<Vec<_>>(), typed)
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
        let changes = match &self.read {
            None => {
                let looking = h_flex().gap(px(8.)).child(Spinner::new().xsmall());
                return empty(cx)
                    .child(looking.child("Looking at what changed…"))
                    .into_any_element();
            }
            Some(Err(why)) => {
                let again = Button::new("read-changes")
                    .outline()
                    .small()
                    .label("Look again")
                    .disabled(self.looking)
                    .on_click(cx.listener(|this, _, _, cx| this.look_again(cx)));
                return empty(cx)
                    .child("What changed could not be read.")
                    .child(theme::note(cx).text_center().child(why.clone()))
                    .child(div().pt(px(8.)).child(again))
                    .into_any_element();
            }
            Some(Ok(changes)) if changes.is_empty() => {
                return empty(cx)
                    .child(match self.working {
                        true => "Nothing has changed so far. What the agent does shows up here.",
                        false => "Nothing has changed since the run started.",
                    })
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
        let top = Rc::new(Top::default());
        let header = {
            let (this, files, top) = (this.clone(), files.clone(), top.clone());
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
                let (this, top) = (this.clone(), top.clone());
                let tell = move |bounds: Bounds<Pixels>, _: &mut Window, _: &mut gpui_kit::App| {
                    if bounds.top() <= top.edge.get() + px(8.) {
                        top.file.set(top.file.get().max(Some(at)));
                    }
                };
                let others = changed.others.then(|| {
                    h_flex()
                        .id(("others", at))
                        .flex_none()
                        .child(theme::icon(IconName::User, cx))
                        .tooltip(|window, cx| {
                            Tooltip::new(
                                "You or another run also changed this file while the run went on.",
                            )
                            .build(window, cx)
                        })
                });
                let take_back = Button::new(("take-back", at))
                    .ghost()
                    .xsmall()
                    .icon(theme::icon(Extra::Undo2, cx).xsmall())
                    .accessibility_label(format!("Take back {}", changed.path))
                    .disabled(working)
                    .tooltip(match working {
                        true => "Wait until the run is done, or stop it",
                        false => "Take this file back to how it was when the run started",
                    })
                    .on_click(move |_, window, cx| {
                        this.update(cx, |this, cx| this.ask_take_back(at, None, window, cx))
                            .ok();
                    });
                h_flex()
                    .relative()
                    .w_full()
                    .min_w_0()
                    .h(px(24.))
                    // In line with what is over the lines.
                    .ml(px(-3.75))
                    .pr(px(3.75))
                    .gap(px(8.))
                    .child(canvas(tell, |_, (), _, _| {}).absolute().inset_0())
                    .child(path(&changed.path, cx))
                    .children(became(changed, cx))
                    .child(div().flex_1())
                    .children(others)
                    .child(how_much(changed, cx))
                    .child(div().flex_none().pl(px(4.)).child(take_back))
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
            let (this, top) = (this.clone(), top.clone());
            move |annotation: &DiffAnnotation, window: &mut Window, cx: &mut gpui_kit::App| {
                let Some(review) = this.upgrade() else {
                    return div().into_any_element();
                };
                let review = review.read(cx);
                if annotation.id() == &ElementId::from("writing") {
                    let writing = review.writing.as_ref();
                    let writing = writing.map(|one| (told(&one.range), one.editor.clone()));
                    let top = top.clone();
                    let tell =
                        move |bounds: Bounds<Pixels>, _: &mut Window, _: &mut gpui_kit::App| {
                            top.writing.set(Some(bounds.bottom()));
                        };
                    return match writing {
                        Some((lines, editor)) => div()
                            .relative()
                            .child(writing_box(&this, lines, &editor, window, cx))
                            .child(canvas(tell, |_, (), _, _| {}).absolute().inset_0())
                            .into_any_element(),
                        None => div().into_any_element(),
                    };
                }
                let comment = review
                    .comments
                    .iter()
                    .find(|comment| annotation.id() == &ElementId::from(("comment", comment.id)));
                let comment = comment.map(|one| (one.id, told(&one.range), one.text.clone()));
                match comment {
                    Some((id, lines, text)) => comment_box(&this, id, lines, text, cx),
                    None => div().into_any_element(),
                }
            }
        };
        let diff = Diff::new(&self.diff)
            .size_full()
            .border_0()
            .rounded_none()
            .bg(theme::well(cx))
            .soft_wrap(true)
            .hunk_separator(DiffHunkSeparator::Simple)
            .render_header(header)
            .notice(notice)
            .gutter_markers(markers)
            .render_gutter_marker(marker)
            .annotations(annotations)
            .render_annotation(annotation)
            .on_add_annotation({
                let this = this.clone();
                move |range, window, cx| {
                    this.update(cx, |this, cx| this.write(range.clone(), window, cx))
                        .ok();
                }
            });
        // One measures before the headers are laid out, and one tells after.
        let before = {
            let top = top.clone();
            move |bounds: Bounds<Pixels>, _: &mut Window, _: &mut gpui_kit::App| {
                top.edge.set(bounds.top());
                top.end.set(bounds.bottom());
                top.file.set(None);
                top.writing.set(None);
            }
        };
        let after = move |_: Bounds<Pixels>, _: &mut Window, cx: &mut gpui_kit::App| {
            let (file, writing) = (top.file.get(), top.writing.get());
            let cut = writing.is_none_or(|end| end > top.end.get());
            this.update(cx, |this, cx| {
                this.placed(cut, cx);
                if let Some(at) = file {
                    this.reached(at, cx);
                }
            })
            .ok();
        };
        div()
            .relative()
            .size_full()
            .border_b_1()
            .border_color(cx.theme().border)
            // The lines marked with the keys are commented on with them too.
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let diff = this.diff.read(cx);
                let marked = diff.selected_lines();
                let here = diff.focus_handle(cx).is_focused(window);
                let keys = &event.keystroke;
                if here
                    && keys.key == "enter"
                    && !keys.modifiers.modified()
                    && let Some(range) = marked
                {
                    cx.stop_propagation();
                    this.write(range, window, cx);
                }
            }))
            .child(canvas(before, |_, (), _, _| {}).absolute().inset_0())
            .child(diff)
            .child(canvas(after, |_, (), _, _| {}).absolute().inset_0())
            .into_any_element()
    }

    /// Read again what changed, as the user asked.
    fn look_again(&mut self, cx: &mut Context<Self>) {
        self.looking = true;
        self.read_again(cx);
        cx.notify();
    }

    /// How much changed, which shows or hides the files if the list `folds`,
    /// and on which branch.
    fn render_heading(&self, folds: Option<bool>, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let words: SharedString = match &self.read {
            Some(Ok(changes)) if !changes.is_empty() => how_many(changes.files.len()).into(),
            Some(Ok(_)) => "Nothing changed".into(),
            Some(Err(_)) | None => "Changes".into(),
        };
        let heading = div()
            .flex_none()
            .text_size(px(15.))
            .line_height(px(22.))
            .font_semibold()
            .child(words.clone());
        let heading = match folds {
            None => heading.into_any_element(),
            Some(open) => h_flex()
                .id("list-files")
                .role(Role::Button)
                .aria_label(words)
                .aria_expanded(open)
                .tab_index(0)
                .flex_none()
                .h(px(24.))
                .ml(px(-7.))
                .px(px(6.))
                .gap(px(6.))
                .rounded(theme.radius)
                .border_1()
                .border_color(transparent_black())
                .hover(|this| this.bg(theme.list_hover))
                .focus_visible(|this| this.border_color(theme.ring))
                .tooltip(move |window, cx| {
                    let words = match open {
                        true => "Hide the files",
                        false => "Show the files",
                    };
                    Tooltip::new(words).build(window, cx)
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.listed = Some(!open);
                    cx.notify();
                }))
                .child(heading)
                .child(theme::icon(chevron(open), cx))
                .test_support()
                .into_any_element(),
        };
        let branch = self.shipping.as_ref().and_then(|shipping| {
            let told = SharedString::from(shipping.told());
            let name = SharedString::from(shipping.branch.as_ref()?);
            let branch = h_flex()
                .id("branch")
                .min_w_0()
                .gap(px(5.))
                .child(theme::icon(Extra::GitBranch, cx))
                .child(theme::note(cx).min_w_0().truncate().child(name))
                .tooltip(move |window, cx| Tooltip::new(told.clone()).build(window, cx));
            Some(branch)
        });
        let again = matches!(self.read, Some(Ok(_))).then(|| match self.looking {
            true => h_flex()
                .size(px(20.))
                .justify_center()
                .text_color(theme.muted_foreground)
                .child(Spinner::new().xsmall())
                .into_any_element(),
            false => Button::new("read-changes")
                .ghost()
                .xsmall()
                .icon(theme::icon(Extra::RefreshCw, cx).xsmall())
                .accessibility_label("Look again")
                .tooltip("Look again at what changed")
                .on_click(cx.listener(|this, _, _, cx| this.look_again(cx)))
                .into_any_element(),
        });
        h_flex()
            .h(px(24.))
            .gap(px(12.))
            .child(heading)
            .children(
                self.lines()
                    .map(|(added, removed)| tool::counts(added, removed, cx)),
            )
            .child(div().flex_1())
            .children(branch)
            .children(again.map(|again| div().flex_none().mr(px(-4.)).child(again)))
    }

    /// The files that changed, each in a row that goes to its lines: at most
    /// `most` of them, and if the lines are `shown`, the one on top marked.
    pub(crate) fn render_files(
        &self,
        shown: bool,
        most: usize,
        cx: &gpui_kit::App,
    ) -> Stateful<Div> {
        let theme = cx.theme();
        let files = self.files();
        let last = files.len().min(most).saturating_sub(1);
        let rows = files.iter().zip(&self.rows).take(most).enumerate();
        let rows = rows.map(|(at, (file, focus))| {
            let marked = shown && at == self.at;
            let (go, turn) = (self.app.clone(), self.app.clone());
            let whole = SharedString::from(visible(&file.path));
            let mut label = whole.to_string();
            if let Some(what) = what_became(file) {
                label.push_str(&format!(", {what}"));
            }
            if let Some((added, removed)) = file.lines {
                label.push_str(&format!(", {added} added, {removed} removed"));
            }
            h_flex()
                .id(("file", at))
                // The keys go from one to the next, so Tab stops at one alone.
                .track_focus(&focus.clone().tab_index(0).tab_stop(at == self.at.min(last)))
                .role(Role::ListBoxOption)
                .aria_label(label)
                .aria_selected(marked)
                .flex_none()
                .h(FILE)
                .px(px(7.))
                .gap(px(8.))
                .rounded(theme.radius)
                .border_1()
                .border_color(transparent_black())
                .map(|row| match marked {
                    // The kit leaves `list_active` a fifth of its color.
                    true => row.bg(theme.accent),
                    false => row.hover(|row| row.bg(theme.list_hover)),
                })
                .focus_visible(|row| row.border_color(theme.ring))
                .tooltip(move |window, cx| Tooltip::new(whole.clone()).build(window, cx))
                .on_click(move |click, window, cx| {
                    let keys = matches!(click, ClickEvent::Keyboard(_));
                    go.update(cx, |app, cx| app.show_file(at, keys, window, cx))
                        .ok();
                })
                .on_key_down(move |event: &KeyDownEvent, window, cx| {
                    let to = match event.keystroke.key.as_str() {
                        "up" => at.saturating_sub(1),
                        "down" => (at + 1).min(last),
                        "home" => 0,
                        "end" => last,
                        _ => return,
                    };
                    cx.stop_propagation();
                    turn.update(cx, |app, cx| app.turn_to_file(to, window, cx))
                        .ok();
                })
                .child(path(&file.path, cx))
                .children(became(file, cx))
                .child(div().flex_1())
                .children(
                    file.others
                        .then(|| theme::icon(IconName::User, cx).flex_none()),
                )
                .child(how_much(file, cx))
                .test_support()
        });
        v_flex()
            .id("changed-files")
            .role(Role::ListBox)
            .aria_label("Changed files")
            .children(rows)
    }
}

impl Render for Review {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let app = self.app.upgrade();
        let room = app.map(|app| app.read(cx).room_for_changes(window, cx));
        let (width, beside) = room.unwrap_or((theme::COLUMN, false));
        let low = window.viewport_size().height < LOW;
        let wide = width >= WIDE;
        // The panel has the files and the pull request, if it is there.
        let many = self.files().len() > 1 && !beside;
        let folds = (many && !wide).then(|| self.listed.unwrap_or(!low));
        let files = (many && wide).then(|| {
            let files = self.render_files(true, usize::MAX, cx);
            files
                .flex_none()
                .w(LIST)
                .h_full()
                .py(px(8.))
                .pl(px(14.5))
                .pr(px(8.))
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .border_r_1()
                .border_color(cx.theme().border)
        });
        let folded = folds.filter(|open| *open).map(|_| {
            let files = self.render_files(true, usize::MAX, cx);
            files
                .mx(px(-8.))
                // Half a row more says that there are more.
                .max_h(FILE * 5.5)
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
        });
        let pull = self.pull();
        // The pull request tells of its checks, here or in the panel.
        let told = pull.is_some() && (beside || !low);
        let pull = pull.filter(|_| !beside && !low).map(|(repo, pulled)| {
            let (number, title) = (pulled.pull.number, &pulled.pull.title);
            pulls::card([pulls::row(&repo, number, title, Some(pulled), cx)], cx)
        });
        // Beside the rest of the heading where there is room.
        let (right, under) = match wide {
            true => (pull.map(|pull| pull.flex_none().w(px(380.))), None),
            false => (None, pull),
        };
        let heading = v_flex()
            .flex_1()
            .min_w_0()
            .gap(px(8.))
            .child(self.render_heading(folds, cx))
            .children(self.render_way(width < px(520.), told, cx))
            .children(self.render_left(cx));
        let close = cx.listener(|this, _, _, cx| {
            this.problem = None;
            cx.notify();
        });
        let problem = self.problem.clone();
        v_flex()
            .size_full()
            .child(
                v_flex()
                    .flex_none()
                    .px_6()
                    .pt(px(12.))
                    .pb(px(12.))
                    .gap(px(12.))
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        h_flex()
                            .items_start()
                            .gap(px(28.))
                            .child(heading)
                            .children(right),
                    )
                    .children(under)
                    .children(folded)
                    .children(
                        problem.map(|why| theme::problem("take-back-problem", why, close, cx)),
                    ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .children(files)
                    .child(div().flex_1().min_w_0().child(self.render_body(cx))),
            )
    }
}

/// What is said in place of the lines, if there are none.
fn empty(cx: &gpui_kit::App) -> Div {
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap(px(4.))
        .p_6()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
}

/// How many files changed, in words.
pub(crate) fn how_many(files: usize) -> String {
    match files {
        1 => "1 file changed".into(),
        many => format!("{many} files changed"),
    }
}

/// Where a file is and what it is called. The folder gives way first.
pub(crate) fn path(path: &str, cx: &gpui_kit::App) -> Div {
    let path = visible(path);
    let (folder, name) = path.split_at(path.rfind('/').map_or(0, |at| at + 1));
    let theme = cx.theme();
    theme::mono(cx)
        .flex()
        .min_w_0()
        .when(!folder.is_empty(), |this| {
            this.child(
                div()
                    .flex_shrink(1000.)
                    .min_w_0()
                    .truncate()
                    .text_ellipsis_start()
                    // Up to the name also when it is cut.
                    .text_right()
                    .text_color(theme.muted_foreground)
                    .child(folder.to_owned()),
            )
        })
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_ellipsis_middle()
                .text_color(theme.foreground)
                .child(name.to_owned()),
        )
}

/// What became of a file, unless it only changed.
fn what_became(file: &Changed) -> Option<&'static str> {
    match (file.was, file.is) {
        (false, _) => Some("New"),
        (true, false) => Some("Deleted"),
        (true, true) => None,
    }
}

pub(crate) fn became(file: &Changed, cx: &gpui_kit::App) -> Option<Div> {
    what_became(file).map(|what| theme::chip(what, cx.theme().muted_foreground, cx))
}

/// How much of a file changed.
pub(crate) fn how_much(file: &Changed, cx: &gpui_kit::App) -> Div {
    match file.lines {
        Some((added, removed)) => tool::counts(added, removed, cx),
        None => theme::note(cx).flex_none().child("Binary"),
    }
}

/// The box a comment is written in.
fn writing_box(
    review: &WeakEntity<Review>,
    lines: SharedString,
    editor: &Entity<TextareaState>,
    window: &Window,
    cx: &mut gpui_kit::App,
) -> AnyElement {
    let here = editor.focus_handle(cx).is_focused(window);
    let theme = cx.theme();
    let (keep, cancel, escape) = (review.clone(), review.clone(), review.clone());
    note_box(lines, cx)
        .id("writing-comment")
        .gap(px(2.))
        .border_1()
        .border_color(match here {
            true => theme.ring,
            false => theme.input,
        })
        .bg(theme.background)
        .capture_action(move |_: &input::Escape, window, cx| {
            cx.stop_propagation();
            escape
                .update(cx, |this, cx| this.stop_writing(window, cx))
                .ok();
        })
        .child(
            // The kit sets the text in from its edge as far as this box does.
            div().mx(px(-10.)).child(
                Textarea::new(editor)
                    .appearance(false)
                    .aria_label("Your comment"),
            ),
        )
        .child(
            h_flex()
                .gap(px(8.))
                .child(
                    theme::note(cx)
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child("It goes with your next message."),
                )
                .child(
                    Button::new("cancel-comment")
                        .ghost()
                        .small()
                        .label("Cancel")
                        .on_click(move |_, window, cx| {
                            cancel
                                .update(cx, |this, cx| this.stop_writing(window, cx))
                                .ok();
                        }),
                )
                .child(
                    Button::new("keep-comment")
                        .primary()
                        .small()
                        .label("Comment")
                        .tooltip("Comment (Return)")
                        .on_click(move |_, window, cx| {
                            keep.update(cx, |this, cx| this.keep_comment(window, cx))
                                .ok();
                        }),
                ),
        )
        .into_any_element()
}

/// What is said of some `lines`, under them.
fn note_box(lines: SharedString, cx: &gpui_kit::App) -> Div {
    v_flex()
        .w_full()
        .max_w(px(620.))
        .p(px(10.))
        .gap(px(8.))
        .rounded(cx.theme().radius_lg)
        .child(theme::label(lines, cx).line_height(px(17.)))
}

/// A comment written, which goes with the next message.
fn comment_box(
    review: &WeakEntity<Review>,
    id: u64,
    lines: SharedString,
    text: SharedString,
    cx: &mut gpui_kit::App,
) -> AnyElement {
    let theme = cx.theme();
    let review = review.clone();
    let remove = Button::new(("remove-comment", id))
        .ghost()
        .xsmall()
        .icon(theme::icon(IconName::Close, cx))
        .accessibility_label("Remove the comment")
        .tooltip("Remove the comment")
        .on_click(move |_, _, cx| {
            review
                .update(cx, |this, cx| {
                    this.comments.retain(|comment| comment.id != id);
                    cx.notify();
                })
                .ok();
        });
    note_box(lines, cx)
        .relative()
        .gap(px(4.))
        .bg(theme.secondary)
        .child(div().text_sm().line_height(px(20.)).child(text))
        .child(div().absolute().top(px(8.)).right(px(8.)).child(remove))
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

/// Which lines `range` is.
fn lines(range: &DiffLineRange) -> Lines {
    let at = |side, line| match side {
        DiffSide::Original => changes::Side::Was(line),
        DiffSide::Modified => changes::Side::Is(line),
    };
    Lines {
        from: at(range.side(), range.start()),
        to: at(range.end_side(), range.end()),
    }
}

/// The same in words, to go over a comment.
fn told(range: &DiffLineRange) -> SharedString {
    sentence(&lines(range).told()).into()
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
        if self.shown_run(cx).is_some_and(|run| run.coordinator) {
            return None;
        }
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
        let app = cx.entity().downgrade();
        let review = cx.new(|cx| Review::new(app, &self.runs, run, title, cx));
        cx.observe(&review, |_, _, cx| cx.notify()).detach();
        review
    }

    /// Show what the run changed, or the conversation again.
    pub(crate) fn toggle_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.shown_run(cx).is_some_and(|run| run.coordinator) {
            return;
        }
        self.zoom_in(cx);
        // Behind the panel nobody saw which of the two was there.
        self.reviewing = self.uncover(window, cx) || !self.reviewing;
        if self.reviewing
            && let Some(review) = self.review(cx)
        {
            review.update(cx, |review, cx| review.read_again(cx));
        }
        cx.notify();
    }

    /// How wide the changes are shown, and whether the panel beside them
    /// tells of them too.
    fn room_for_changes(&self, window: &Window, cx: &gpui_kit::App) -> (Pixels, bool) {
        let width = self.inside(window).size.width;
        match self.panel_fit(window, cx) {
            Some(Fit::Beside(panel)) => (width - px(panel), self.panel_lists(cx)),
            _ => (width, false),
        }
    }

    /// Show what changed in the file at `at`. With the `keys` the user goes
    /// on in its lines.
    pub(crate) fn show_file(
        &mut self,
        at: usize,
        keys: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.reviewing {
            self.toggle_review(window, cx);
        }
        self.uncover(window, cx);
        let Some(review) = self.review(cx) else {
            return;
        };
        review.update(cx, |review, cx| {
            review.choose(at, cx);
            if keys {
                review.diff.focus_handle(cx).focus(window, cx);
            }
        });
    }

    /// Go to the file at `at` in the list of them, and in the lines if they
    /// are shown.
    fn turn_to_file(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        let reviewing = self.reviewing;
        let Some(review) = &self.review else {
            return;
        };
        review.update(cx, |review, cx| {
            if let Some(row) = review.rows.get(at) {
                row.focus(window, cx);
            }
            match reviewing {
                true => review.choose(at, cx),
                false => review.at = at,
            }
            cx.notify();
        });
    }

    /// The button over a run that shows what it changed, with how much.
    pub(crate) fn render_changes_button(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let seen = self.reviewing && self.panel_fit(window, cx) != Some(Fit::Instead);
        let review = self.review.as_ref()?.read(cx);
        let lines = review.lines().filter(|lines| *lines != (0, 0));
        let button = Button::new("changes")
            .ghost()
            .small()
            .selected(seen)
            .icon(theme::icon(Extra::FileDiff, cx).small())
            .map(|button| match lines {
                Some((added, removed)) => button.child(tool::counts(added, removed, cx)),
                None => button.label("Changes"),
            })
            .accessibility_label(match lines {
                _ if seen => "Show the conversation".to_owned(),
                Some((added, removed)) => {
                    format!("Show what the run changed, {added} added, {removed} removed")
                }
                None => "Show what the run changed".to_owned(),
            })
            .tooltip(match seen {
                true => "Back to the conversation",
                false => "What the run changed, since it started",
            })
            .on_click(cx.listener(|this, _, window, cx| this.toggle_review(window, cx)));
        Some(div().flex_none().ml_auto().child(button).into_any_element())
    }

    /// That comments go with the next message, above the message box, or how
    /// to make one while there is none.
    pub(crate) fn render_comments_note(&self, cx: &mut Context<Self>) -> Option<Div> {
        let review = self.review.as_ref()?;
        let (count, files) = (review.read(cx).comments.len(), review.read(cx).files());
        let words = match count {
            0 if self.reviewing && !files.is_empty() => {
                "Select lines by their numbers and press + to comment on them.".to_owned()
            }
            0 => return None,
            1 => "1 comment on the changes goes with your next message.".to_owned(),
            many => format!("{many} comments on the changes go with your next message."),
        };
        let review = review.clone();
        let clear = (count > 0).then(|| {
            Button::new("clear-comments")
                .outline()
                .xsmall()
                .label("Clear")
                .accessibility_label("Remove the comments")
                .on_click(cx.listener(move |_, _, _, cx| {
                    review.update(cx, |review, cx| review.clear_comments(cx));
                }))
        });
        let icon = Icon::new(Extra::MessageSquareText);
        Some(theme::notice(icon, cx.theme().muted_foreground, words, cx).children(clear))
    }

    /// Keep the review of the shown run up to date with what it does.
    pub(crate) fn review_changed(&mut self, ended: bool, cx: &mut Context<Self>) {
        let run = self.shown_run(cx);
        let working = run.is_some_and(at_work);
        let Some(review) = self.review.clone() else {
            return;
        };
        let (reviewing, told) = (self.reviewing, self.panel_lists(cx));
        let last = self.shown.as_ref().map_or(0, |shown| shown.read(cx).after);
        review.update(cx, |review, cx| {
            // A new run can open its review before it first appears in the list.
            if let Some(run) = run {
                review.title.clone_from(&run.title);
            }
            review.working = working;
            if ended {
                // However short its turn was, all of it is there now.
                review.read_again(cx);
            } else if working && reviewing {
                review.read_if_old(cx);
            } else if working && told {
                review.count_if_old(last, cx);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::component::diff::{DiffLineRange, DiffSide};
    use runner_core::changes::Changed;

    use super::{lines, what_goes};

    #[test]
    fn a_comment_is_about_the_lines_that_were_marked() {
        let range = DiffLineRange::new("src/a.rs", DiffSide::Original, 3, 5);
        assert_eq!(lines(&range).told(), "lines 3–5 as they were before");
        let across = range.with_end_side(DiffSide::Modified);
        assert_eq!(lines(&across).told(), "around line 5");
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
