//! One call of a tool: a quiet line that says what it did, and opens to show
//! the rest of it.

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::diff::{Diff, DiffHunkSeparator, DiffState};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::event::{Answer, Answerer, Browse, Call, Image, ToolStatus};
use runner_core::words::{self, Kind, Line, State};

use crate::patch::{self, FilePatch, What};
use crate::preview::Page;
use crate::question::Question;
use crate::theme::{self, Spinner};
use crate::transcript::{Open, Transcript};

/// How much of a long output is shown at first.
const LINES: usize = 12;

pub struct Tool {
    pub call: Call,
    pub question: Option<Box<Question>>,
    /// Who allowed it or not, and why.
    pub answer: Option<(Answerer, Answer, Option<SharedString>)>,
    pub result: Option<(ToolStatus, SharedString)>,
    /// The images that came of it.
    pub images: Vec<Image>,
    /// All of the page it showed.
    pub html: Option<SharedString>,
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

/// The sign of what a call does.
fn icon(kind: Kind) -> Icon {
    match kind {
        Kind::Run | Kind::Return | Kind::End => Icon::new(Extra::SquareTerminal),
        Kind::Read => Icon::new(IconName::FileText),
        Kind::See => Icon::new(Extra::Image),
        Kind::Edit => Icon::new(Extra::Pencil),
        Kind::Find => Icon::new(IconName::Search),
        Kind::Show => Icon::new(Extra::AppWindow),
        Kind::Web | Kind::Page => Icon::new(Extra::Globe),
        Kind::Past => Icon::new(Extra::RotateCcwClock),
        Kind::Look | Kind::Set => Icon::new(IconName::Settings2),
        Kind::Use => Icon::new(Extra::Plug),
        Kind::Hand => Icon::new(Extra::Bot),
        Kind::Tell => Icon::new(Extra::MessageSquareText),
        Kind::Wait => Icon::new(Extra::Clock),
        Kind::Halt => Icon::new(Extra::CircleStop),
        Kind::Plan => Icon::new(Extra::ListTodo),
    }
}

/// What several calls did, in a few words, and how many of them failed.
pub fn summary<'a>(tools: impl Iterator<Item = &'a Tool>) -> (String, usize) {
    words::summary(tools.map(|tool| {
        let failed = matches!(tool.result, Some((ToolStatus::Error, _)));
        (&tool.line, failed)
    }))
}

impl Tool {
    pub fn new(call: Call) -> Self {
        let files = (call.name == "apply_patch")
            .then(|| patch::files(&words::argument(&call, "patch")))
            .flatten();
        Self {
            line: Line::of(&call),
            call,
            question: None,
            answer: None,
            result: None,
            images: Vec::new(),
            html: None,
            files,
            diffs: Vec::new(),
        }
    }

    /// What the model did on the web, in the event numbered `seq`. It is over
    /// by the time we hear of it.
    pub fn browsed(seq: i64, step: &Browse) -> Self {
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
            html: None,
            line: Line::browsed(step),
            files: None,
            diffs: Vec::new(),
        }
    }

    /// A command that was left running ended after the agent's turn, with the
    /// `text` the agent was told, in the event numbered `seq`.
    pub fn ended(seq: i64, command: &str, status: ToolStatus, how: &str, text: &str) -> Self {
        let (line, status, output) = Line::ended(command, status, how, text);
        Self::notice(format!("ended-{seq}"), line, status, output)
    }

    pub fn output(seq: i64, session: u32, command: &str, output: String) -> Self {
        Self::notice(
            format!("output-{seq}"),
            Line::output(session, command),
            ToolStatus::Ok,
            output,
        )
    }

    fn notice(id: String, line: Line, status: ToolStatus, output: String) -> Self {
        Self {
            call: Call {
                id,
                name: "write_stdin".into(),
                arguments: Default::default(),
            },
            question: None,
            answer: None,
            result: Some((status, output.into())),
            images: Vec::new(),
            html: None,
            line,
            files: None,
            diffs: Vec::new(),
        }
    }

    /// Which command left running it is about.
    pub fn session(&self) -> Option<u32> {
        self.line.session
    }

    /// Say which command that is.
    pub fn name_session(&mut self, command: SharedString) {
        self.line.subject = command.into();
    }

    /// Its command, if that went on as `session`.
    pub fn left_running(&self, session: u32) -> Option<SharedString> {
        let (status, output) = self.result.as_ref()?;
        let left = self.line.left_running(*status, output, session);
        left.then(|| (&self.line.subject).into())
    }

    /// The subagent it is about, if one: the one it writes to or stops, or
    /// waits for alone.
    pub fn subagent(&self) -> Option<&str> {
        self.line.subagent.as_deref()
    }

    /// Say which subagent it is about, by its name.
    pub fn name_subagent(&mut self, name: SharedString) {
        self.line.subject = name.into();
    }

    /// The page it showed, to open.
    pub fn page(&self) -> Option<Page> {
        Some(Page {
            call: self.call.id.clone(),
            title: (&self.line.subject).into(),
            path: self.detail().unwrap_or_default(),
            html: self.html.clone()?,
        })
    }

    /// Whether it is over and needs nobody to look at it.
    pub fn is_quiet(&self) -> bool {
        let refused = matches!(self.answer, Some((_, Answer::No, _)));
        self.result.is_some() && self.question.is_none() && !refused
    }

    /// What it is doing now, in one line.
    pub fn doing(&self) -> SharedString {
        self.line.doing().into()
    }

    /// What it is doing now in fewer words: the verb, and what it is done to,
    /// files by their names only, with whether that is code.
    pub fn briefly(&self) -> (SharedString, SharedString, bool) {
        let (verb, subject) = self.line.briefly();
        (verb.into(), subject.into(), self.line.kind.is_code())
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
        if self.html.is_some() {
            return self.render_page(cx);
        }
        let theme = cx.theme();
        let kind = self.line.kind;
        let subject = SharedString::from(&self.line.subject);
        let muted = theme.muted_foreground;
        let status = self.result.as_ref().map(|(status, _)| *status);
        let refused = matches!(self.answer, Some((_, Answer::No, _)));
        let mark = |icon: Icon, color| icon.xsmall().text_color(color).into_any_element();
        let state = match (status, turn) {
            (None, Turn::Next) => State::Next,
            (None, Turn::Now) => State::Now,
            (None, Turn::Never) => State::Interrupted,
            (Some(_), _) if refused => State::Refused,
            (Some(status), _) => State::of(kind, status),
        };
        let (verb, note) = self.line.told(state);
        let verb = SharedString::from(verb);
        let icon = match state {
            State::Next => mark(Icon::new(Extra::Clock), muted),
            State::Now => Spinner::new().xsmall().into_any_element(),
            State::Done | State::Left => mark(icon(kind), muted),
            State::Failed => mark(Icon::new(IconName::CircleX), theme.danger),
            State::Refused => mark(Icon::new(Extra::Ban), theme.warning),
            State::Interrupted => mark(Icon::new(IconName::CircleAlert), theme.warning),
        };
        let label = [&verb, " ", &subject, " ", note.unwrap_or_default()].concat();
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
                match kind.is_code() {
                    true => theme::mono(cx),
                    false => div(),
                }
                .min_w_0()
                .truncate()
                .text_color(theme.sidebar_foreground)
                .child(subject),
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
                            this.children(self.detail().map(|detail| {
                                let id = format!("detail-{}", self.call.id);
                                text_box(id, detail, cx)
                            }))
                        })
                        .children(self.line.page().map(|page| {
                            let page = page.clone();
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

    /// The page it showed, which opens beside the conversation.
    fn render_page(&self, cx: &Context<Transcript>) -> AnyElement {
        let theme = cx.theme();
        let title = SharedString::from(&self.line.subject);
        let id = self.call.id.clone();
        h_flex()
            .id(SharedString::from(format!("tool-{id}")))
            .role(Role::Button)
            .aria_label(format!("Open {title}"))
            .tab_index(0)
            .my_1()
            .h(px(38.))
            .px(px(12.))
            .gap(px(10.))
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .text_sm()
            .cursor_pointer()
            .hover(|this| this.bg(theme.list_hover))
            .focus_visible(|this| this.border_color(theme.ring))
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(Open(id.clone()))))
            .child(theme::icon(Extra::AppWindow, cx))
            .child(div().flex_1().min_w_0().truncate().child(title))
            .child(theme::note(cx).flex_none().child("Open"))
            .test_support()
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
        self.line.detail.as_ref().map(Into::into)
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
    let said = words::answered(*by, *answer, reason.as_deref());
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use runner_core::event::{Call, ToolStatus};

    use super::{Tool, untabbed};

    fn call(name: &str, arguments: serde_json::Value) -> Call {
        Call {
            id: name.into(),
            name: name.into(),
            arguments,
        }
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
        let mut back = Tool::new(call("write_stdin", json!({"session_id": 3})));
        back.name_session(started.left_running(back.session().unwrap()).unwrap());
        assert_eq!(back.doing(), "Waiting for npm run dev");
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
    }

    #[test]
    fn tabs_go_to_every_fourth_column() {
        assert_eq!(untabbed("\ta\tb"), "    a   b");
        assert_eq!(untabbed("abcd\te"), "abcd    e");
    }
}
