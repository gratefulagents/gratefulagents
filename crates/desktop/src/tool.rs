//! One call of a tool: a quiet line that says what it did, and opens to show
//! the rest of it. The agent wrote the calls, so nothing in one may hide or
//! reorder.

use std::collections::HashSet;

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::diff::{Diff, DiffHunkSeparator, DiffState};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::commands::{STOPPED_BY_USER, session_of};
use runner_core::event::{Answer, Answerer, Browse, Call, Image, ToolStatus};
use runner_core::model::is_web;
use runner_core::past;
use runner_core::plan::{self, Status};
use runner_core::tools::visible;

use crate::patch::{self, FilePatch, What};
use crate::question::Question;
use crate::theme::{self, Spinner};
use crate::transcript::{Open, Transcript};

/// How much of a long output is shown at first.
const LINES: usize = 12;
/// How many letters always fit in the line of a call.
const SHORT: usize = 40;

pub struct Tool {
    pub call: Call,
    pub question: Option<Box<Question>>,
    /// Who allowed it or not, and why.
    pub answer: Option<(Answerer, Answer, Option<SharedString>)>,
    pub result: Option<(ToolStatus, SharedString)>,
    /// The images that came of it.
    pub images: Vec<Image>,
    line: Line,
    /// What its patch changes, if it is one that can be shown as a diff.
    files: Option<Vec<FilePatch>>,
    /// The files' lines, once they have been shown.
    diffs: Vec<Option<Entity<DiffState>>>,
}

/// Where a call without a result stands.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Turn {
    /// It waits for those before it: they run one by one.
    Next,
    Now,
    /// Its agent is over, so it never gets one.
    Never,
}

/// What kind of thing a call does.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Run,
    /// It came back to a command left running.
    Return,
    /// Such a command ended, or the user stopped it.
    End,
    Read,
    /// At an image.
    See,
    Edit,
    Find,
    /// A search of the web.
    Web,
    /// A page of the web.
    Page,
    /// Look back in earlier runs, or in this one.
    Past,
    Look,
    Set,
    Use,
    /// Hand work to a subagent.
    Hand,
    /// Write to one.
    Tell,
    /// Wait for them.
    Wait,
    /// Stop one.
    Halt,
    /// Keep the plan.
    Plan,
}

/// What a call is doing, what it did, and what it did not.
type Verbs = (&'static str, &'static str, &'static str);

/// A call in one line, with more to show when it is opened.
struct Line {
    kind: Kind,
    verbs: Verbs,
    subject: SharedString,
    detail: Option<SharedString>,
}

impl Kind {
    const ALL: [Self; 18] = [
        Self::Run,
        Self::Return,
        Self::End,
        Self::Read,
        Self::See,
        Self::Edit,
        Self::Find,
        Self::Web,
        Self::Page,
        Self::Past,
        Self::Look,
        Self::Set,
        Self::Use,
        Self::Hand,
        Self::Tell,
        Self::Wait,
        Self::Halt,
        Self::Plan,
    ];

    fn icon(self) -> Icon {
        match self {
            Self::Run | Self::Return | Self::End => Icon::new(Extra::SquareTerminal),
            Self::Read => Icon::new(IconName::FileText),
            Self::See => Icon::new(Extra::Image),
            Self::Edit => Icon::new(Extra::Pencil),
            Self::Find => Icon::new(IconName::Search),
            Self::Web | Self::Page => Icon::new(Extra::Globe),
            Self::Past => Icon::new(Extra::RotateCcwClock),
            Self::Look | Self::Set => Icon::new(IconName::Settings2),
            Self::Use => Icon::new(Extra::Plug),
            Self::Hand => Icon::new(Extra::Bot),
            Self::Tell => Icon::new(Extra::MessageSquareText),
            Self::Wait => Icon::new(Extra::Clock),
            Self::Halt => Icon::new(Extra::CircleStop),
            Self::Plan => Icon::new(Extra::ListTodo),
        }
    }

    fn verbs(self) -> Verbs {
        match self {
            Self::Run => ("Running", "Ran", "run"),
            Self::Return => ("Waiting for", "Waited for", "wait for"),
            Self::End => ("Ended:", "Ended:", "end"),
            Self::Read => ("Reading", "Read", "read"),
            Self::See => ("Looking at", "Looked at", "look at"),
            Self::Edit => ("Editing", "Edited", "edit"),
            Self::Find => ("Looking for tools", "Looked for tools", "look for tools"),
            Self::Web => (
                "Searching the web for",
                "Searched the web for",
                "search the web for",
            ),
            Self::Page => ("Opening", "Opened", "open"),
            Self::Past => (
                "Searching earlier runs for",
                "Searched earlier runs for",
                "search earlier runs for",
            ),
            Self::Look => (
                "Looking at the setup",
                "Looked at the setup",
                "look at the setup",
            ),
            Self::Set => (
                "Changing the setup",
                "Changed the setup",
                "change the setup",
            ),
            Self::Use => ("Using", "Used", "use"),
            Self::Hand => (
                "Asking a subagent to",
                "Asked a subagent to",
                "ask a subagent to",
            ),
            Self::Tell => ("Writing to", "Wrote to", "write to"),
            Self::Wait => ("Waiting for", "Waited for", "wait for"),
            Self::Halt => ("Stopping", "Stopped", "stop"),
            Self::Plan => ("Updating the plan:", "Updated the plan:", "update the plan"),
        }
    }

    /// What `count` calls of it did.
    fn summary(self, count: usize) -> String {
        let some = |verb: &str, one: &str| match count {
            1 => format!("{verb} 1 {one}"),
            _ => format!("{verb} {count} {one}s"),
        };
        match self {
            Self::Run => some("ran", "command"),
            Self::Return => "came back to a running command".into(),
            Self::End if count == 1 => "a command ended".into(),
            Self::End => format!("{count} commands ended"),
            Self::Read => some("read", "file"),
            Self::See => some("looked at", "image"),
            Self::Edit => some("made", "edit"),
            Self::Find => "looked for tools".into(),
            Self::Web if count == 1 => "searched the web".into(),
            Self::Web => format!("searched the web {count} times"),
            Self::Page => some("opened", "web page"),
            Self::Past => "looked back at earlier work".into(),
            Self::Look => "looked at the setup".into(),
            Self::Set => "changed the setup".into(),
            Self::Use => some("made", "tool call"),
            Self::Hand if count == 1 => "asked a subagent".into(),
            Self::Hand => format!("asked {count} subagents"),
            Self::Tell if count == 1 => "wrote to a subagent".into(),
            Self::Tell => format!("wrote to subagents {count} times"),
            Self::Wait => "waited for subagents".into(),
            Self::Halt if count == 1 => "stopped a subagent".into(),
            Self::Halt => format!("stopped {count} subagents"),
            Self::Plan => "updated the plan".into(),
        }
    }
}

/// What several calls did, in a few words, and how many of them failed.
pub fn summary<'a>(tools: impl Iterator<Item = &'a Tool>) -> (String, usize) {
    let (mut counts, mut failed) = ([0; Kind::ALL.len()], 0);
    let mut pages = HashSet::new();
    for tool in tools {
        // Looking for something in a page opens no other one.
        if tool.line.kind == Kind::Page && !pages.insert(&tool.line.detail) {
            continue;
        }
        counts[tool.line.kind as usize] += 1;
        failed += usize::from(matches!(tool.result, Some((ToolStatus::Error, _))));
    }
    let did: Vec<String> = Kind::ALL
        .into_iter()
        .filter(|kind| counts[*kind as usize] > 0)
        .map(|kind| kind.summary(counts[kind as usize]))
        .collect();
    let mut did = did.join(", ");
    if let Some(first) = did.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    (did, failed)
}

impl Tool {
    pub fn new(call: Call) -> Self {
        let line = describe(&call);
        let files = (call.name == "apply_patch")
            .then(|| patch::files(&argument(&call, "patch")))
            .flatten();
        Self {
            call,
            question: None,
            answer: None,
            result: None,
            images: Vec::new(),
            line,
            files,
            diffs: Vec::new(),
        }
    }

    /// What the model did on the web, in the event numbered `seq`. It is over
    /// by the time we hear of it.
    pub fn browsed(seq: i64, step: &Browse) -> Self {
        let verbs = ("Looking for", "Looked for", "look for");
        let (kind, verbs, subject, detail) = match step {
            Browse::Search { queries } => (
                Kind::Web,
                Kind::Web.verbs(),
                queries.join(" · "),
                queries.join("\n"),
            ),
            Browse::Open { url } => (Kind::Page, Kind::Page.verbs(), url.clone(), url.clone()),
            Browse::Find { url, text } => {
                let subject = format!("“{text}” in {url}");
                (Kind::Page, verbs, subject, url.clone())
            }
        };
        Self {
            call: Call {
                id: format!("web-{seq}"),
                name: "web_search".into(),
                arguments: Default::default(),
            },
            question: None,
            answer: None,
            result: Some((ToolStatus::Ok, "".into())),
            images: Vec::new(),
            line: Line {
                kind,
                verbs,
                subject: theme::quoted(&visible(&subject)).into(),
                detail: Some(visible(&detail).into()),
            },
            files: None,
            diffs: Vec::new(),
        }
    }

    /// A command that was left running ended after the agent's turn, with the
    /// `text` the agent was told, in the event numbered `seq`.
    pub fn ended(seq: i64, command: &str, status: ToolStatus, how: &str, text: &str) -> Self {
        // That needs nothing of the user, as they did it.
        let (verb, status) = match how == STOPPED_BY_USER {
            true => ("You stopped", ToolStatus::Ok),
            false => ("Ended:", status),
        };
        // Between what it was and what the agent is to do about it, without
        // the line that tells the agent which it was: the row says how.
        let output = text.split_once('\n').map_or("", |(_, rest)| rest);
        let output = output.rsplit_once('\n').map_or("", |(output, _)| output);
        let output = output
            .rfind("[session_id ")
            .map_or(output, |at| &output[..at]);
        let mut output = output.trim().to_owned();
        if let Some(code) = how.strip_prefix("exit status: ") {
            output.push_str(&format!("\n\nExit code {code}"));
        }
        Self {
            call: Call {
                id: format!("ended-{seq}"),
                name: "write_stdin".into(),
                arguments: Default::default(),
            },
            question: None,
            answer: None,
            result: Some((status, output.trim().to_owned().into())),
            images: Vec::new(),
            line: Line {
                kind: Kind::End,
                verbs: (verb, verb, "end"),
                subject: visible(command).into(),
                detail: None,
            },
            files: None,
            diffs: Vec::new(),
        }
    }

    /// The web page it is about.
    fn page(&self) -> Option<SharedString> {
        let page = self.line.detail.clone()?;
        (self.line.kind == Kind::Page && is_web(&page)).then_some(page)
    }

    /// Which command left running it is about.
    pub fn session(&self) -> Option<u32> {
        let id = (self.line.kind == Kind::Return).then(|| &self.call.arguments["session_id"]);
        id?.as_u64()?.try_into().ok()
    }

    /// Say which command that is.
    pub fn name_session(&mut self, command: SharedString) {
        self.line.subject = command;
    }

    /// Its command, if that went on as `session`.
    pub fn left_running(&self, session: u32) -> Option<SharedString> {
        let (status, output) = self.result.as_ref()?;
        let left = self.line.kind == Kind::Run
            && *status == ToolStatus::Running
            && session_of(output) == Some(session);
        left.then(|| self.line.subject.clone())
    }

    /// The subagent it is about, if one: the one it writes to or stops, or
    /// waits for alone.
    pub fn subagent(&self) -> Option<&str> {
        let arguments = &self.call.arguments;
        let id = match self.line.kind {
            Kind::Tell | Kind::Halt => arguments["id"].as_str(),
            Kind::Wait => match arguments["ids"].as_array().map(Vec::as_slice) {
                Some([one]) => one.as_str(),
                _ => None,
            },
            _ => None,
        };
        id.filter(|id| !id.trim().is_empty())
    }

    /// Say which subagent it is about, by its name.
    pub fn name_subagent(&mut self, name: SharedString) {
        if self.line.kind != Kind::Wait || self.subagent().is_some() {
            self.line.subject = name;
        }
    }

    /// Whether it is over and needs nobody to look at it.
    pub fn is_quiet(&self) -> bool {
        let refused = matches!(self.answer, Some((_, Answer::No, _)));
        self.result.is_some() && self.question.is_none() && !refused
    }

    /// What it is doing now, in one line.
    pub fn doing(&self) -> SharedString {
        let Line { verbs, subject, .. } = &self.line;
        format!("{} {subject}", verbs.0).into()
    }

    /// What it is doing now in fewer words: the verb, and what it is done to,
    /// files by their names only, with whether that is code.
    pub fn briefly(&self) -> (SharedString, SharedString, bool) {
        let Line {
            kind,
            verbs,
            subject,
            ..
        } = &self.line;
        let subject = match kind {
            Kind::Read | Kind::See | Kind::Edit => {
                let names = subject.split(", ").map(|path| path.rsplit('/').next());
                names.flatten().collect::<Vec<_>>().join(", ").into()
            }
            _ => subject.clone(),
        };
        let code = !matches!(
            kind,
            Kind::Hand | Kind::Tell | Kind::Wait | Kind::Halt | Kind::Plan
        );
        (verbs.0.into(), subject, code)
    }

    /// Have the diffs ready to draw.
    pub fn prepare(&mut self, cx: &mut App) {
        if let Some(files) = &self.files
            && self.diffs.is_empty()
        {
            let diff = |file: &FilePatch| {
                let diff = file.diff.clone()?;
                Some(cx.new(|cx| DiffState::new([diff], cx).with_context_lines(None)))
            };
            self.diffs = files.iter().map(diff).collect();
        }
    }

    pub fn render(
        &self,
        turn: Turn,
        open: bool,
        whole: bool,
        cx: &Context<Transcript>,
    ) -> AnyElement {
        let theme = cx.theme();
        let Line {
            kind,
            verbs: (doing, did, base),
            subject,
            detail,
        } = &self.line;
        let muted = theme.muted_foreground;
        let status = self.result.as_ref().map(|(status, _)| *status);
        let refused = matches!(self.answer, Some((_, Answer::No, _)));
        // A command, another server's tool or a subagent did run, even if it
        // failed.
        let ran = matches!(
            kind,
            Kind::Run | Kind::Return | Kind::End | Kind::Use | Kind::Hand
        );
        let did = SharedString::from(*did);
        let mark = |icon: Icon, color| icon.xsmall().text_color(color).into_any_element();
        let danger = || mark(Icon::new(IconName::CircleX), theme.danger);
        let interrupted = || mark(Icon::new(IconName::CircleAlert), theme.warning);
        let (icon, verb, note) = match status {
            None if turn == Turn::Next => {
                let icon = mark(Icon::new(Extra::Clock), muted);
                (icon, format!("Up next: {base}").into(), None)
            }
            None if turn == Turn::Never => (interrupted(), did, Some("interrupted")),
            None => {
                let spinner = Spinner::new().xsmall().into_any_element();
                (spinner, (*doing).into(), None)
            }
            Some(_) if refused => {
                let icon = mark(Icon::new(Extra::Ban), theme.warning);
                (icon, format!("Did not {base}").into(), None)
            }
            Some(ToolStatus::Running) if *kind == Kind::Run => {
                (mark(kind.icon(), muted), "Started".into(), None)
            }
            Some(ToolStatus::Ok | ToolStatus::Running) => (mark(kind.icon(), muted), did, None),
            Some(ToolStatus::Error) if ran => (danger(), did, Some("failed")),
            Some(ToolStatus::Error) => (danger(), format!("Could not {base}").into(), None),
            Some(ToolStatus::Interrupted) => (interrupted(), did, Some("interrupted")),
        };
        let label = [&verb, " ", subject, " ", note.unwrap_or_default()].concat();
        let id = self.call.id.clone();
        let subagent = self.subagent().map(str::to_owned);
        let row = h_flex()
            .id(SharedString::from(format!("tool-{id}")))
            .group("tool")
            .role(Role::Button)
            .aria_label(label.trim_end().to_owned())
            .aria_expanded(open)
            .tab_index(0)
            .h(px(26.))
            .mx(px(-7.))
            .px(px(6.))
            .gap_2()
            .rounded(theme.radius)
            .border_1()
            .border_color(transparent_black())
            .text_sm()
            .text_color(muted)
            .cursor_pointer()
            .hover(|row| row.bg(theme.list_hover))
            .focus_visible(|row| row.border_color(theme.ring))
            .on_click(cx.listener(move |this, _, _, cx| match &subagent {
                // What it was about is that subagent's to show.
                Some(call) => cx.emit(Open(call.clone())),
                None => this.toggle(&id, cx),
            }))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .w(px(14.))
                    .justify_center()
                    .child(icon),
            )
            .child(div().flex_none().child(verb))
            .child(
                // What a subagent is to do and the plan are in words, the
                // rest is code.
                match kind {
                    Kind::Hand | Kind::Tell | Kind::Wait | Kind::Halt | Kind::Plan => div(),
                    _ => theme::mono(cx),
                }
                .min_w_0()
                .truncate()
                .text_color(theme.sidebar_foreground)
                .child(subject.clone()),
            )
            .children(self.files.as_deref().map(|files| {
                let sum = |of: fn(&FilePatch) -> usize| files.iter().map(of).sum();
                counts(sum(|file| file.added), sum(|file| file.removed), cx)
            }))
            .children(note.map(|note| theme::note(cx).flex_none().child(note)))
            .child(div().flex_1())
            .child(
                div()
                    .flex_none()
                    .when(!open, |this| {
                        this.invisible().group_hover("tool", |this| this.visible())
                    })
                    .child(theme::icon(chevron(open), cx)),
            );
        v_flex()
            .child(row)
            .children(self.answer.as_ref().map(|answer| said(answer, open, cx)))
            .when(open, |this| {
                this.child(
                    v_flex()
                        .pl(px(21.))
                        .pt_1()
                        .pb_2()
                        .gap_2()
                        .children(self.changes(cx))
                        .when(self.files.is_none(), |this| {
                            this.children(detail.clone().map(|detail| {
                                let id = format!("detail-{}", self.call.id);
                                text_box(id, detail, cx)
                            }))
                        })
                        .children(self.page().map(|page| {
                            h_flex().child(
                                Button::new(SharedString::from(format!("page-{}", self.call.id)))
                                    .outline()
                                    .xsmall()
                                    .label("Open in the browser")
                                    .on_click(move |_, _, cx| cx.open_url(&page)),
                            )
                        }))
                        // A diff already shows what changed. Older hosted
                        // searches have no output, just the detail above.
                        .when(
                            !(self.files.is_some() && status == Some(ToolStatus::Ok)),
                            |this| {
                                this.children(
                                    self.result
                                        .as_ref()
                                        .filter(|(_, output)| !output.is_empty())
                                        .map(|(_, output)| {
                                            let from_end = !matches!(
                                                kind,
                                                Kind::Read | Kind::Web | Kind::Page | Kind::Past
                                            );
                                            output_box(&self.call.id, output, from_end, whole, cx)
                                        }),
                                )
                            },
                        ),
                )
            })
            .into_any_element()
    }

    /// What its patch changes, every line of it.
    pub fn changes(&self, cx: &App) -> Option<AnyElement> {
        let theme = cx.theme();
        let files = self.files.as_ref()?.iter().zip(&self.diffs);
        let diffs = files.map(|(file, diff)| {
            let what: Option<SharedString> = match &file.what {
                What::Added => Some("New file".into()),
                What::Deleted => Some("Deleted".into()),
                What::Moved(to) => Some(format!("Moved to {to}").into()),
                What::Changed => None,
            };
            let header = h_flex()
                .w_full()
                .min_h(px(28.))
                .px(px(10.))
                .py_1()
                .gap_2()
                .bg(theme.sidebar)
                .child(theme::mono(cx).min_w_0().child(file.path.clone()))
                .children(what.map(|what| theme::note(cx).min_w_0().child(what)))
                .child(div().flex_1())
                .child(counts(file.added, file.removed, cx));
            FileBox {
                header,
                diff: diff.clone(),
                places: file.places,
            }
        });
        Some(v_flex().w_full().gap_2().children(diffs).into_any_element())
    }

    /// All it would do, as the agent wrote it, when there is no diff of it.
    pub fn detail(&self) -> Option<SharedString> {
        self.line.detail.clone()
    }
}

/// What a patch does to one file: a header, and its lines in a box as high as
/// they need, until that gets in the way.
#[derive(IntoElement)]
struct FileBox {
    header: Div,
    diff: Option<Entity<DiffState>>,
    places: usize,
}

impl RenderOnce for FileBox {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        const HIGHEST: Pixels = px(380.);
        let mut unseen = None;
        let lines = self.diff.map(|diff| {
            // The width its rows were counted at, and how many there are.
            let counted = window.use_keyed_state(("rows", diff.entity_id()), cx, |_, cx| {
                let lines = diff.read(cx).files().iter();
                (px(0.), lines.map(|file| file.source_lines().count()).sum())
            });
            let rows: usize = counted.read(cx).1;
            let height = diff_text(window, cx).1 * rows as f32 + px(self.places as f32 * 4. + 2.);
            unseen = (height > HIGHEST).then(|| theme::more(rows, cx));
            let of = diff.clone();
            let count = move |bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App| {
                let width = bounds.size.width;
                if counted.read(cx).0 != width {
                    let rows = diff_rows(&of, width, window, cx);
                    theme::set(&counted, (width, rows), cx);
                }
            };
            div()
                .relative()
                .w_full()
                .h(height.min(HIGHEST))
                .border_t_1()
                .border_color(cx.theme().border)
                .child(canvas(count, |_, (), _, _| {}).absolute().inset_0())
                .child(
                    Diff::new(&diff)
                        .border_0()
                        .rounded_none()
                        .line_number(false)
                        .header_visible(false)
                        .hunk_separator(DiffHunkSeparator::Simple)
                        .soft_wrap(true),
                )
        });
        let theme = cx.theme();
        v_flex()
            .w_full()
            .gap_1()
            .child(
                v_flex()
                    .w_full()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .overflow_hidden()
                    .child(self.header)
                    .children(lines),
            )
            .children(unseen)
    }
}

/// The size of the text in a diff, and how high its rows are, as the diff
/// works them out.
fn diff_text(window: &Window, cx: &App) -> (Pixels, Pixels) {
    let size = window.rem_size() * (f32::from(cx.theme().mono_font_size) / 16.);
    (size, size * 1.6)
}

/// How many rows the lines of `diff` take when it is `width` wide. The diff
/// wraps them itself, and does not tell.
fn diff_rows(diff: &Entity<DiffState>, width: Pixels, window: &Window, cx: &App) -> usize {
    // The padding on both sides, and the column of signs.
    let width = width - window.rem_size() * 2.;
    let (size, _) = diff_text(window, cx);
    let rows = |line: &SharedString| {
        let text = SharedString::from(untabbed(line));
        let run = TextRun {
            len: text.len(),
            font: font(cx.theme().mono_font_family.clone()),
            ..TextRun::default()
        };
        let shaped = window
            .text_system()
            .shape_text(text, size, &[run], Some(width), None);
        let rows = |line: &WrappedLine| 1 + line.wrap_boundaries().len();
        shaped.map_or(1, |lines| lines.iter().map(rows).sum::<usize>().max(1))
    };
    let files = diff.read(cx).files();
    let lines = files.iter().flat_map(|file| file.source_lines());
    lines.map(|(_, line)| rows(line)).sum()
}

/// `line` as a diff draws it, where a tab goes on to the next fourth column.
fn untabbed(line: &str) -> String {
    let mut drawn = String::with_capacity(line.len());
    let mut column = 0;
    for letter in line.chars() {
        let (letter, width) = match letter {
            '\t' => (' ', 4 - column % 4),
            letter => (letter, 1),
        };
        drawn.extend(std::iter::repeat_n(letter, width));
        column += width;
    }
    drawn
}

fn chevron(open: bool) -> IconName {
    match open {
        true => IconName::ChevronDown,
        false => IconName::ChevronRight,
    }
}

/// How many lines a patch adds and removes.
pub(crate) fn counts(added: usize, removed: usize, cx: &App) -> Div {
    let theme = cx.theme();
    let count = |sign: &str, count: usize, color: Hsla| {
        (count > 0).then(|| div().text_color(color).child(format!("{sign}{count}")))
    };
    theme::mono(cx)
        .flex()
        .flex_none()
        .gap_1p5()
        .children(count("+", added, theme.success))
        .children(count("−", removed, theme.danger))
}

/// Who allowed a call or not, and why: in one line, unless it was refused.
fn said(
    (by, answer, reason): &(Answerer, Answer, Option<SharedString>),
    open: bool,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    let said = match (by, answer) {
        (Answerer::User, Answer::Once) => "You allowed this",
        (Answerer::User, Answer::Always) => "You allowed this for the rest of the run",
        (Answerer::User, Answer::No) => "You did not allow this",
        (Answerer::Reviewer, Answer::No) => "The reviewer refused this",
        (Answerer::Reviewer, _) => "The reviewer allowed this",
    };
    let said = match reason {
        Some(reason) => format!("{said}: {}", theme::quoted(reason)),
        None => said.to_owned(),
    };
    let icon = match by {
        Answerer::User => Icon::new(IconName::User),
        Answerer::Reviewer => Icon::new(Extra::ShieldCheck),
    };
    let refused = *answer == Answer::No;
    let color = match refused {
        true => theme.warning,
        false => theme.muted_foreground,
    };
    theme::notice(icon, color, "", cx).pl(px(21.)).pb_1().child(
        div()
            .flex_1()
            .min_w_0()
            .when(!open && !refused, |this| this.truncate())
            .child(said),
    )
}

/// Text in a box of its own, to read and to copy.
fn text_box(id: String, text: SharedString, cx: &App) -> AnyElement {
    div()
        .group("box")
        .relative()
        .w_full()
        .child(
            theme::block(SharedString::from(id.clone()), text.clone(), px(440.), cx)
                .text_color(cx.theme().sidebar_foreground),
        )
        .child(
            div()
                .absolute()
                .top(px(5.))
                .right(px(5.))
                .invisible()
                .group_hover("box", |this| this.visible())
                .child(
                    Clipboard::new(SharedString::from(format!("copy-{id}")))
                        .accessibility_label("Copy")
                        .value(text),
                ),
        )
        .into_any_element()
}

/// What came of a call. The end of a command's output matters most, and the
/// start of a file.
fn output_box(
    id: &str,
    output: &SharedString,
    from_end: bool,
    whole: bool,
    cx: &Context<Transcript>,
) -> AnyElement {
    if output.is_empty() {
        return theme::note(cx).child("No output").into_any_element();
    }
    let lines: Vec<&str> = output.lines().collect();
    let more = lines.len().saturating_sub(LINES);
    // A few more lines are not worth a click.
    if whole || more < 4 {
        return text_box(format!("output-{id}"), output.clone(), cx);
    }
    let (shown, label) = match from_end {
        true => (&lines[more..], format!("Show {more} earlier lines")),
        false => (&lines[..LINES], format!("Show {more} more lines")),
    };
    let wanted = id.to_owned();
    let all = h_flex().child(
        Button::new(SharedString::from(format!("whole-{id}")))
            .ghost()
            .xsmall()
            .text_color(cx.theme().muted_foreground)
            .label(label)
            .on_click(cx.listener(move |this, _, _, cx| this.show_whole(&wanted, cx))),
    );
    let shown = text_box(format!("output-{id}"), shown.join("\n").into(), cx);
    let this = v_flex().w_full().gap_1();
    match from_end {
        true => this.child(all).child(shown),
        false => this.child(shown).child(all),
    }
    .into_any_element()
}

fn argument(call: &Call, name: &str) -> String {
    visible(call.arguments[name].as_str().unwrap_or_default())
}

fn describe(call: &Call) -> Line {
    let line = |kind: Kind, subject: String, detail: Option<String>| Line {
        kind,
        verbs: kind.verbs(),
        subject: subject.into(),
        detail: detail.map(Into::into),
    };
    let arguments = || visible(&format!("{:#}", call.arguments));
    match call.name.as_str() {
        "shell" => {
            let command = argument(call, "command");
            let mut lines = command.trim().lines();
            let mut first = lines.next().unwrap_or_default().to_owned();
            let more = lines.next().is_some();
            if more {
                first.push_str(" …");
            }
            let whole = more || command.chars().count() > SHORT;
            line(Kind::Run, first, whole.then_some(command))
        }
        "write_stdin" => {
            let subject = format!("command {}", call.arguments["session_id"]);
            let chars = argument(call, "chars");
            let back = line(Kind::Return, visible(&subject), None);
            let (verbs, detail) = match &*chars {
                _ if call.arguments["stop"] == true => (("Stopping", "Stopped", "stop"), None),
                "" => return back,
                _ => {
                    let verbs = ("Typing into", "Typed into", "type into");
                    (verbs, Some(chars.into()))
                }
            };
            Line {
                verbs,
                detail,
                ..back
            }
        }
        name @ ("read_file" | "view_image") => {
            let kind = match name {
                "view_image" => Kind::See,
                _ => Kind::Read,
            };
            let path = argument(call, "path");
            let long = (path.chars().count() > SHORT).then(|| path.clone());
            line(kind, path, long)
        }
        "apply_patch" => {
            let patch = argument(call, "patch");
            let files: Vec<&str> = patch
                .lines()
                .filter_map(|line| {
                    ["*** Add File: ", "*** Update File: ", "*** Delete File: "]
                        .iter()
                        .find_map(|heading| line.strip_prefix(heading))
                })
                .collect();
            line(Kind::Edit, files.join(", "), Some(patch.clone()))
        }
        "web_search" => {
            let query = argument(call, "query");
            line(Kind::Web, theme::quoted(&query), Some(query))
        }
        "web_open" => {
            let url = argument(call, "url");
            let find = argument(call, "find");
            if find.is_empty() {
                line(Kind::Page, theme::quoted(&url), Some(url))
            } else {
                let subject = theme::quoted(&format!("“{find}” in {url}"));
                Line {
                    verbs: ("Looking for", "Looked for", "look for"),
                    ..line(Kind::Page, subject, Some(url))
                }
            }
        }
        "find_tools" => line(Kind::Find, argument(call, "query"), None),
        past::SEARCH | past::READ => {
            let (query, run) = (argument(call, "query"), argument(call, "run"));
            let verbs = match call.name == past::READ {
                true if run.trim().is_empty() => (
                    "Looking back in this run",
                    "Looked back in this run",
                    "look back in this run",
                ),
                true => (
                    "Reading an earlier run",
                    "Read an earlier run",
                    "read an earlier run",
                ),
                false if query.trim().is_empty() => (
                    "Looking at the latest runs",
                    "Looked at the latest runs",
                    "look at the latest runs",
                ),
                false => return line(Kind::Past, theme::quoted(&query), Some(query)),
            };
            Line {
                verbs,
                ..line(Kind::Past, String::new(), None)
            }
        }
        plan::TOOL => {
            let steps = plan::of(call).unwrap_or_default();
            let done = steps.iter().filter(|step| step.status == Status::Completed);
            let subject = format!("{} of {} done", done.count(), steps.len());
            let shown: Vec<String> = steps.iter().map(plan::shown).collect();
            line(Kind::Plan, subject, Some(visible(&shown.join("\n"))))
        }
        runner_core::subagents::TOOL => {
            let task = argument(call, "task");
            line(Kind::Hand, argument(call, "description"), Some(task))
        }
        // Named once the transcript knows the subagent.
        runner_core::subagents::MESSAGE => {
            let message = argument(call, "message");
            line(Kind::Tell, "a subagent".into(), Some(message))
        }
        runner_core::subagents::STOP => line(Kind::Halt, "a subagent".into(), None),
        runner_core::subagents::WAIT => {
            let ids = call.arguments["ids"].as_array().map_or(0, Vec::len);
            let subject = match ids {
                0 => "subagents".to_owned(),
                1 => "a subagent".to_owned(),
                ids => format!("{ids} subagents"),
            };
            line(Kind::Wait, subject, None)
        }
        "setup" => line(Kind::Look, String::new(), None),
        "change_setup" => {
            let (name, text) = (argument(call, "name"), argument(call, "text"));
            let text = || text.lines().next().unwrap_or_default().to_owned();
            let (verbs, what) = match &*argument(call, "change") {
                "connect" => (("Connecting", "Connected", "connect"), name),
                "add_server" => (("Adding", "Added", "add"), name),
                "remove_server" | "remove_skill" => (("Removing", "Removed", "remove"), name),
                "switch_server" => match call.arguments["on"] == true {
                    true => (("Turning on", "Turned on", "turn on"), name),
                    false => (("Turning off", "Turned off", "turn off"), name),
                },
                "sign_in" => (("Signing in to", "Signed in to", "sign in to"), name),
                "remember" => (("Remembering", "Remembered", "remember"), text()),
                "forget" => (("Forgetting", "Forgot", "forget"), text()),
                "write_skill" => (
                    ("Saving the skill", "Saved the skill", "save the skill"),
                    name,
                ),
                "set_defaults" => {
                    let verbs = (
                        "Setting the model of new runs to",
                        "Set the model of new runs to",
                        "set the model of new runs to",
                    );
                    (verbs, argument(call, "model"))
                }
                _ => (Kind::Set.verbs(), name),
            };
            Line {
                verbs,
                ..line(Kind::Set, what, Some(arguments()))
            }
        }
        // A server's tool: mcp__<server>__<tool>.
        other => {
            let subject = match runner_core::mcp::parts(other) {
                Some((server, tool)) => format!("{server} · {tool}"),
                None => other.to_owned(),
            };
            line(Kind::Use, visible(&subject), Some(arguments()))
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use runner_core::commands::STOPPED_BY_USER;
    use runner_core::event::{Browse, Call, ToolStatus};

    use super::{Tool, summary, untabbed};

    fn call(name: &str, arguments: serde_json::Value) -> Call {
        Call {
            id: name.into(),
            name: name.into(),
            arguments,
        }
    }

    #[test]
    fn a_line_hides_nothing_the_agent_wrote() {
        let command = "echo \u{202e}safe\nrm -rf ~";
        let tool = Tool::new(call("shell", json!({"command": command})));
        assert_eq!(tool.doing(), "Running echo \\u{202e}safe …");
        assert_eq!(tool.detail().unwrap(), "echo \\u{202e}safe\nrm -rf ~");
        let tool = Tool::new(call("mcp__notes__\u{200b}add", json!({"a": "\u{200b}"})));
        assert_eq!(tool.doing(), "Using notes · \\u{200b}add");
        assert!(tool.detail().unwrap().contains("\\u{200b}"));
    }

    #[test]
    fn a_command_left_running_keeps_its_name() {
        let mut started = Tool::new(call("shell", json!({"command": "npm run dev"})));
        started.result = Some((
            ToolStatus::Running,
            "ready\n[still running, session_id 3]".into(),
        ));
        assert_eq!(started.left_running(3).unwrap(), "npm run dev");
        assert!(started.left_running(4).is_none());
        for (arguments, doing) in [
            (json!({"session_id": 3}), "Waiting for npm run dev"),
            (
                json!({"session_id": 3, "chars": "y\n"}),
                "Typing into npm run dev",
            ),
            (
                json!({"session_id": 3, "stop": true}),
                "Stopping npm run dev",
            ),
        ] {
            let mut tool = Tool::new(call("write_stdin", arguments));
            tool.name_session(started.left_running(tool.session().unwrap()).unwrap());
            assert_eq!(tool.doing(), doing);
        }
        let ended = |how| Tool::ended(9, "npm run dev", ToolStatus::Interrupted, how, "");
        let stopped = ended(STOPPED_BY_USER);
        assert_eq!(stopped.doing(), "You stopped npm run dev");
        assert_eq!(stopped.result.unwrap().0, ToolStatus::Ok, "no warning");
        assert_eq!(ended("killed").doing(), "Ended: npm run dev");
        // What the agent was told, without what is for it alone.
        let told = "[From gratefulagents] It ended: npm test\n2 failed\n[session_id 7 is over: exit status: 3]\nGo on.";
        let failed = Tool::ended(9, "npm test", ToolStatus::Error, "exit status: 3", told);
        assert_eq!(&*failed.result.unwrap().1, "2 failed\n\nExit code 3");
    }

    #[test]
    fn a_look_at_the_web_says_what_was_looked_at() {
        let search = Tool::new(call("web_search", json!({"query":"gpui list"})));
        assert_eq!(search.doing(), "Searching the web for gpui list");
        assert_eq!(search.detail().unwrap(), "gpui list");
        assert_eq!(summary([&search].into_iter()).0, "Searched the web");
        let page = Tool::new(call("web_open", json!({"url":"https://example.test/docs"})));
        let find = Tool::new(call(
            "web_open",
            json!({"url":"https://example.test/docs","find":"list"}),
        ));
        assert_eq!(page.doing(), "Opening https://example.test/docs");
        assert_eq!(
            find.doing(),
            "Looking for “list” in https://example.test/docs"
        );
        assert_eq!(find.page().unwrap(), "https://example.test/docs");
        assert_eq!(summary([&page, &find].into_iter()).0, "Opened 1 web page");
        let looked = |step| Tool::browsed(7, &step);
        let url = || "https://example.com/a\u{202e}b".to_owned();
        let queries = vec!["gpui list".into(), "gpui\nscroll".into()];
        let tools = [
            looked(Browse::Search { queries }),
            looked(Browse::Open { url: url() }),
            looked(Browse::Find {
                url: "file:///etc/passwd".into(),
                text: "root".into(),
            }),
            looked(Browse::Find {
                url: url(),
                text: "b".into(),
            }),
        ];
        assert_eq!(
            tools[0].line.subject, "gpui list · gpui scroll",
            "in one line"
        );
        assert_eq!(tools[1].line.subject, "https://example.com/a\\u{202e}b");
        assert!(tools[1].page().is_some());
        assert!(tools[0].page().is_none() && tools[2].page().is_none());
        assert!(tools.iter().all(Tool::is_quiet));
        let (text, _) = summary(tools.iter());
        assert_eq!(text, "Searched the web, opened 2 web pages");
    }

    #[test]
    fn a_look_back_says_where() {
        let looks = [
            ("search_runs", json!({"query": "login\ntimeout"})),
            ("search_runs", json!({})),
            ("read_run", json!({"run": "7a", "from": 4})),
            ("read_run", json!({"from": 4})),
        ]
        .map(|(name, arguments)| Tool::new(call(name, arguments)));
        let doing = looks.each_ref().map(|tool| tool.doing().trim().to_owned());
        assert_eq!(
            doing,
            [
                "Searching earlier runs for login timeout",
                "Looking at the latest runs",
                "Reading an earlier run",
                "Looking back in this run",
            ]
        );
        assert_eq!(summary(looks.iter()).0, "Looked back at earlier work");
    }

    #[test]
    fn what_the_agent_does_to_its_subagents_names_them() {
        let mut wrote = Tool::new(call(
            "message_subagent",
            json!({"id": "a", "message": "Hurry"}),
        ));
        assert_eq!(wrote.subagent(), Some("a"));
        wrote.name_subagent("Find the tokens".into());
        assert_eq!(wrote.doing(), "Writing to Find the tokens");
        let mut stopped = Tool::new(call("stop_subagent", json!({"id": "b"})));
        stopped.name_subagent("Check links".into());
        assert_eq!(stopped.doing(), "Stopping Check links");
        let all = Tool::new(call("wait_for_subagents", json!({})));
        assert_eq!(
            (all.doing(), all.subagent()),
            ("Waiting for subagents".into(), None)
        );
        let two = Tool::new(call("wait_for_subagents", json!({"ids": ["a", "b"]})));
        assert_eq!(two.doing(), "Waiting for 2 subagents");
        let mut one = Tool::new(call("wait_for_subagents", json!({"ids": ["a"]})));
        one.name_subagent("Find the tokens".into());
        assert_eq!(one.doing(), "Waiting for Find the tokens");
    }

    #[test]
    fn tabs_go_to_every_fourth_column() {
        assert_eq!(untabbed("\ta\tb"), "    a   b");
        assert_eq!(untabbed("abcd\te"), "abcd    e");
    }

    #[test]
    fn several_calls_are_summed_up() {
        let mut tools: Vec<Tool> = [
            ("read_file", json!({"path": "a"})),
            ("shell", json!({"command": "ls"})),
            ("read_file", json!({"path": "b"})),
            ("mcp__notes__add", json!({})),
            ("view_image", json!({"path": "c.png"})),
        ]
        .map(|(name, arguments)| Tool::new(call(name, arguments)))
        .into();
        tools[1].result = Some((ToolStatus::Error, "".into()));
        let (text, failed) = summary(tools.iter());
        assert_eq!(
            text,
            "Ran 1 command, read 2 files, looked at 1 image, made 1 tool call"
        );
        assert_eq!(failed, 1);
        let told = "[From gratefulagents] The user stopped it: ls\n[over]\nGo on.";
        let stopped = Tool::ended(1, "ls", ToolStatus::Ok, super::STOPPED_BY_USER, told);
        let (text, failed) = summary([&tools[0], &stopped].into_iter());
        assert_eq!((&*text, failed), ("A command ended, read 1 file", 0));
    }
}
