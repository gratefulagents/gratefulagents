//! One call of a tool: a quiet line that says what it did, and opens to show
//! the rest of it.

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::diff::{Diff, DiffHunkSeparator, DiffState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::text::{TextView, TextViewStyle};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::event::{Answer, Answerer, Browse, Call, Ended, Image, ToolStatus};
use runner_core::model::is_web;
use runner_core::plan;
use runner_core::tools::visible;
use runner_core::words::{self, Kind, Line, State};
use slack_kit::preview::Preview;

use crate::patch::{self, FilePatch, What};
use crate::preview::Page;
use crate::question::Question;
use crate::theme::{self, Spinner};
use crate::transcript::{Open, Transcript};

/// How much of a long output is shown at first.
const LINES: usize = 12;
/// How wide the column of marks is that all the agent did starts with, and how
/// far in its words start after it.
const MARK: Pixels = px(16.);
pub const LANE: Pixels = px(24.);
/// How high a patch to one file or a message can be before it scrolls.
const DETAIL: Pixels = px(380.);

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
    /// The destination and formatted body, separate from the exact arguments.
    slack: Option<(SharedString, SharedString)>,
    line: Line,
    /// What the agent says its command is for.
    about: Option<SharedString>,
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

/// A `sign` in the middle of the column of marks.
pub fn mark(sign: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_none()
        .w(MARK)
        .justify_center()
        .child(sign)
}

/// Words on as many lines as they take, with their sign in that column, beside
/// the first line.
pub fn marked(sign: Icon, color: Hsla, words: Div) -> Div {
    h_flex()
        .w_full()
        .items_start()
        .gap(LANE - MARK)
        .child(
            mark(sign.xsmall().text_color(color))
                .h(px(20.))
                .items_center(),
        )
        .child(words.flex_1().min_w_0())
}

/// One line of what the agent did, to click on. What is under the mouse or
/// the keys reaches a little past the text, so that the text itself stays in
/// line with all else.
pub fn row(id: impl Into<SharedString>, cx: &App) -> Stateful<Div> {
    let theme = cx.theme();
    h_flex()
        .id(id.into())
        .group("row")
        .role(Role::Button)
        .tab_index(0)
        .h(px(26.))
        .mx(px(-7.))
        .px(px(6.))
        .gap(LANE - MARK)
        .rounded(theme.radius)
        .border_1()
        .border_color(transparent_black())
        .text_sm()
        .text_color(theme.muted_foreground)
        .hover(|row| row.bg(theme.list_hover))
        .focus_visible(|row| row.border_color(theme.ring))
}

/// That there is more to such a line, said after its words while the mouse is
/// on it or it is `open`.
pub fn opens(open: bool, cx: &App) -> Div {
    div()
        .flex_none()
        .when(!open, |this| {
            this.invisible().group_hover("row", |this| this.visible())
        })
        .child(theme::icon(chevron(open), cx))
}

impl Tool {
    pub fn new(call: Call) -> Self {
        let files = (call.name == "apply_patch")
            .then(|| patch::files(&words::argument(&call, "patch")))
            .flatten();
        let line = Line::of(&call);
        let about = words::quoted(&words::argument(&call, "description"));
        Self {
            slack: Preview::of(&call).map(|p| (p.title.into(), p.html.into())),
            about: (line.kind == Kind::Run && !about.is_empty()).then(|| about.into()),
            line,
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
            slack: None,
            line: Line::browsed(step),
            about: None,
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

    /// A run that was given work ended, in the event numbered `seq`.
    pub fn reported(seq: i64, run: &Ended, text: &str) -> Self {
        let (line, said) = Line::reported(run, text);
        Self::notice(format!("report-{seq}"), line, ToolStatus::Ok, said)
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
            slack: None,
            line,
            about: None,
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

    /// What was shown or sent stays in view even when other calls fold up.
    pub fn stays(&self) -> bool {
        self.html.is_some() || self.slack.is_some() || self.call.id.starts_with("report-")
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
        let state = match (status, turn) {
            (None, Turn::Next) => State::Next,
            (None, Turn::Now) => State::Now,
            (None, Turn::Never) => State::Interrupted,
            (Some(_), _) if refused => State::Refused,
            (Some(status), _) => State::of(kind, status),
        };
        let (verb, note) = self.line.told(state);
        // What did not happen is only said as that.
        let about = self.about.clone().filter(|_| state != State::Refused);
        let note = match state {
            State::Left if about.is_some() => Some("left running"),
            _ => note,
        };
        let mut label = format!("{verb} {subject}").trim_end().to_owned();
        if let Some(about) = &about {
            label = format!("{about}: {label}");
        }
        if let Some(note) = note {
            label.push_str(&format!(", {note}"));
        }
        let sign = |icon: Icon, color| icon.xsmall().text_color(color).into_any_element();
        let sign = match state {
            State::Next => sign(Icon::new(Extra::Clock), muted),
            State::Now => Spinner::new().xsmall().into_any_element(),
            State::Done | State::Left => sign(icon(kind), muted),
            State::Failed => sign(Icon::new(IconName::CircleX), theme.danger),
            State::Refused => sign(Icon::new(Extra::Ban), muted),
            State::Interrupted => sign(Icon::new(Extra::CircleStop), muted),
        };
        // What it does now is what matters now.
        let bright = match state {
            State::Now => theme.foreground,
            _ => theme.sidebar_foreground,
        };
        let id = self.call.id.clone();
        let subagent = self.subagent().map(str::to_owned);
        let line = row(format!("tool-{id}"), cx)
            .aria_label(label)
            .aria_expanded(open)
            .on_click(cx.listener(move |this, _, _, cx| match &subagent {
                // What it was about is that subagent's to show.
                Some(call) => cx.emit(Open(call.clone())),
                None => this.toggle(&id, cx),
            }))
            .child(mark(sign))
            .map(|line| match about {
                // With the command itself always beside it: that is what ran,
                // whatever the agent says of it.
                Some(about) => line
                    .when(state == State::Next, |line| {
                        line.child(div().flex_none().child("Up next:"))
                    })
                    .child(
                        div()
                            .flex_none()
                            .max_w(relative(0.6))
                            .truncate()
                            .text_color(bright)
                            .child(about),
                    )
                    .child(theme::mono(cx).min_w_0().truncate().child(subject)),
                None => {
                    let line = line.child(div().flex_none().child(verb));
                    match self.file() {
                        Some(path) => line.child(file(path, bright, cx)),
                        None => line.child(
                            match kind.is_code() && kind != Kind::Web {
                                true => theme::mono(cx),
                                // It reads on from the verb.
                                false => div().ml(px(-3.)),
                            }
                            .min_w_0()
                            .truncate()
                            .text_color(bright)
                            .child(subject),
                        ),
                    }
                }
            })
            .children(match self.files.as_deref() {
                Some([file]) => file.what.told().map(|how| theme::chip(how, muted, cx)),
                _ => None,
            })
            .children(note.map(|note| {
                let color = match state {
                    State::Failed => theme.danger,
                    _ => muted,
                };
                theme::chip(note, color, cx)
            }))
            .child(opens(open, cx))
            .child(div().flex_1())
            .children(self.files.as_deref().map(|files| {
                let sum = |of: fn(&FilePatch) -> usize| files.iter().map(of).sum();
                counts(sum(|file| file.added), sum(|file| file.removed), cx)
            }));
        let steps = match status {
            Some(ToolStatus::Ok) if open => self.steps(cx),
            _ => None,
        };
        // A diff already shows what changed, and the steps what the plan is.
        let shown = steps.is_some() || self.files.is_some() && status == Some(ToolStatus::Ok);
        v_flex()
            .child(line)
            .children(
                self.slack(DETAIL, cx)
                    .map(|message| div().pl(LANE).py_1().child(message)),
            )
            .children(self.answer.as_ref().map(|answer| said(answer, open, cx)))
            .when(open, |this| {
                this.child(
                    v_flex()
                        .pl(LANE)
                        .pt_1()
                        .pb(px(10.))
                        .gap_2()
                        .children(self.changes(DETAIL, cx))
                        .children(steps)
                        .children((!shown).then(|| self.render_text(whole, cx)).flatten())
                        .children(self.line.page().map(|page| {
                            let page = page.clone();
                            h_flex().child(
                                Button::new(SharedString::from(format!("page-{}", self.call.id)))
                                    .outline()
                                    .xsmall()
                                    .label("Open in the browser")
                                    .on_click(move |_, _, cx| cx.open_url(&page)),
                            )
                        })),
                )
            })
            .into_any_element()
    }

    /// The same preview before and after permission is given. Only web links
    /// can open, as in the agent's replies.
    pub fn slack(&self, height: Pixels, cx: &Context<Transcript>) -> Option<AnyElement> {
        let (title, html) = self.slack.as_ref()?;
        if let Some(ask) = &self.question
            && (!ask.secrets.is_empty() || self.line.detail.as_deref() != Some(&ask.scope))
        {
            return None;
        }
        let theme = cx.theme();
        let id = self.call.id.clone();
        let toggle = self.question.as_ref().map(|ask| {
            let id = id.clone();
            let label = if ask.show_arguments {
                "Show preview"
            } else {
                "Show arguments"
            };
            Button::new("arguments")
                .ghost()
                .xsmall()
                .label(label)
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_arguments(&id, cx)))
        });
        let header = h_flex()
            .gap_2()
            .px_3()
            .pt_2()
            .child(theme::note(cx).flex_1().min_w_0().child(title.clone()))
            .children(toggle);
        let content = match self.question.as_ref().filter(|ask| ask.show_arguments) {
            Some(ask) => theme::Whole {
                height,
                ..crate::question::exactly(&self.call, ask.scope.clone())
            }
            .into_any_element(),
            None => div()
                .w_full()
                .min_w_0()
                .px_3()
                .pt_1()
                .pb_2()
                .line_height(rems(1.4))
                .child(
                    TextView::html("body", html.clone())
                        .selectable(true)
                        .link(|link, _| is_web(&link.url).then(|| link.clone()))
                        .style(TextViewStyle::default().paragraph_gap(rems(0.5))),
                )
                .max_h(height)
                .overflow_y_scrollbar()
                .id("message")
                .into_any_element(),
        };
        Some(
            v_flex()
                .id(SharedString::from(format!("slack-preview-{id}")))
                .role(Role::Group)
                .aria_label(title.clone())
                .w_full()
                .rounded(theme.radius)
                .bg(theme.group_box)
                .child(header)
                .child(content)
                .test_support()
                .into_any_element(),
        )
    }

    /// The one file it is about, if it is about one.
    fn file(&self) -> Option<&str> {
        match (self.call.name.as_str(), self.files.as_deref()) {
            (_, Some([file])) => Some(&file.path),
            ("read_file" | "view_image", _) => Some(&self.line.subject),
            _ => None,
        }
    }

    /// The steps of the plan it set, each with how far it is.
    fn steps(&self, cx: &App) -> Option<Div> {
        let theme = cx.theme();
        let (quiet, ink) = (theme.muted_foreground, theme.foreground);
        let steps = plan::of(&self.call)?.into_iter().map(|step| {
            let (sign, color) = match step.status {
                plan::Status::Completed => (Icon::new(IconName::Check), quiet),
                plan::Status::InProgress => (Icon::new(Extra::CircleDot), ink),
                plan::Status::Pending => (Icon::new(Extra::Circle), quiet),
            };
            let words = div().text_sm().line_height(px(20.)).text_color(color);
            marked(sign, color, words.child(visible(&step.step)))
        });
        let id = format!("copy-plan-{}", self.call.id);
        let copy = copy(id, "Copy the plan", self.detail()?);
        Some(
            h_flex()
                .w_full()
                .items_start()
                .gap_2()
                .child(v_flex().flex_1().min_w_0().gap(px(4.)).children(steps))
                .child(copy.flex_none().mr(px(7.))),
        )
    }

    /// What it was given, and what came of it under that, in one box as in a
    /// terminal.
    fn render_text(&self, whole: bool, cx: &Context<Transcript>) -> Option<AnyElement> {
        let theme = cx.theme();
        let id = &self.call.id;
        // Its line may say only some of it. If that says what a command is
        // for, all of the command is here.
        let given = self.detail().filter(|_| self.files.is_none());
        let given = given.or_else(|| {
            let about = self.about.is_some();
            about.then(|| (&self.line.subject).into())
        });
        // Older hosted searches have no output.
        let output = self.result.as_ref().map(|(_, output)| output);
        let output = output.filter(|output| !output.is_empty());
        if given.is_none() && output.is_none() {
            let over = self.result.is_some();
            return over.then(|| theme::note(cx).child("No output").into_any_element());
        }
        let output = output.map(|output| {
            let from_end = !matches!(
                self.line.kind,
                Kind::Read | Kind::Web | Kind::Page | Kind::Past
            );
            render_output(id, output, from_end, whole, cx).text_color(theme.sidebar_foreground)
        });
        let both = given.is_some();
        let given = given.map(|given| part(format!("detail-{id}"), given.clone(), given, cx));
        let output = output.map(|output| {
            output.when(both, |output| {
                output.border_t_1().border_color(theme.border)
            })
        });
        let text = theme::framed(cx).children(given).children(output);
        Some(text.into_any_element())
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
            .my(px(6.))
            .h(px(40.))
            .px(px(14.))
            .gap(LANE - MARK)
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.group_box)
            .text_sm()
            .hover(|this| this.bg(theme.list_hover))
            .focus_visible(|this| this.border_color(theme.ring))
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(Open(id.clone()))))
            .child(mark(theme::icon(Extra::AppWindow, cx)))
            .child(
                div()
                    .flex_none()
                    .max_w(relative(0.6))
                    .truncate()
                    .font_medium()
                    .child(title),
            )
            .children(
                self.detail()
                    .map(|path| file(&path, theme.muted_foreground, cx)),
            )
            .child(div().flex_1())
            .child(theme::note(cx).flex_none().child("Open"))
            .test_support()
            .into_any_element()
    }

    /// The files its patch changes, if it can be shown as a diff.
    pub fn patched(&self) -> Option<&[FilePatch]> {
        self.files.as_deref()
    }

    /// What its patch changes, every line of it, with those of each file at
    /// most `height` high.
    pub fn changes(&self, height: Pixels, cx: &App) -> Option<AnyElement> {
        let theme = cx.theme();
        let files = self.files.as_ref()?.iter().zip(&self.diffs);
        let diffs = files.map(|(file, diff)| {
            let moved = match &file.what {
                What::Moved(to) => Some(theme::mono(cx).min_w_0().child(path(to, cx))),
                _ => None,
            };
            let how = file.what.told();
            let header = h_flex()
                .w_full()
                .min_h(px(32.))
                .px(px(12.))
                .py(px(6.))
                .gap_2()
                .child(theme::mono(cx).min_w_0().child(path(&file.path, cx)))
                .children(how.map(|how| theme::chip(how, theme.muted_foreground, cx)))
                .children(moved)
                .child(div().flex_1())
                .child(counts(file.added, file.removed, cx));
            FileBox {
                header,
                diff: diff.clone(),
                places: file.places,
                height,
            }
        });
        Some(v_flex().w_full().gap_2().children(diffs).into_any_element())
    }

    /// All it would do, as the agent wrote it, when there is no diff of it.
    pub fn detail(&self) -> Option<SharedString> {
        self.line.detail.as_ref().map(Into::into)
    }
}

/// `path` on one line. Its folder gives way first, from its start, so that
/// what it is called stays there.
fn file(path: &str, bright: Hsla, cx: &App) -> Div {
    let (folder, name) = path.split_at(path.rfind('/').map_or(0, |at| at + 1));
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
                    .child(folder.to_owned()),
            )
        })
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(bright)
                .child(name.to_owned()),
        )
}

/// All of `path`, on as many lines as it takes: the user may be about to
/// allow it.
fn path(path: &SharedString, cx: &App) -> StyledText {
    let folder = 0..path.rfind('/').map_or(0, |at| at + 1);
    let quiet = HighlightStyle::color(cx.theme().muted_foreground);
    StyledText::new(path.clone()).with_highlights([(folder, quiet)])
}

/// What a patch does to one file: a header, and its lines in a box as high as
/// they need, until that is more than `height`.
#[derive(IntoElement)]
struct FileBox {
    header: Div,
    diff: Option<Entity<DiffState>>,
    places: usize,
    height: Pixels,
}

impl RenderOnce for FileBox {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut unseen = None;
        let lines = self.diff.map(|diff| {
            // The width its rows were counted at, and how many there are.
            let counted = window.use_keyed_state(("rows", diff.entity_id()), cx, |_, cx| {
                let lines = diff.read(cx).files().iter();
                (px(0.), lines.map(|file| file.source_lines().count()).sum())
            });
            let rows: usize = counted.read(cx).1;
            let height = diff_text(window, cx).1 * rows as f32 + px(self.places as f32 * 4. + 2.);
            unseen = (height > self.height).then(|| theme::more(rows, cx));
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
                .h(height.min(self.height))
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
        let border = cx.theme().border;
        v_flex()
            .w_full()
            .gap(px(6.))
            .child(
                theme::framed(cx)
                    .child(self.header)
                    .children(lines.map(|lines| {
                        // Clear of the corners, which GPUI does not cut out of it.
                        div()
                            .py(px(4.))
                            .border_t_1()
                            .border_color(border)
                            .child(lines)
                    })),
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

pub fn chevron(open: bool) -> IconName {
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
    let refused = *answer == Answer::No;
    theme::note(cx)
        .w_full()
        .pl(LANE)
        .pb(px(6.))
        .line_height(px(17.))
        .when(!open && !refused, |this| this.truncate())
        .child(words::answered(*by, *answer, reason.as_deref()))
}

/// A part of a box of text, with a button that copies `all` of it. On one
/// line, that is in the middle beside it.
fn part(id: String, text: SharedString, all: SharedString, cx: &App) -> Div {
    div()
        .relative()
        .w_full()
        .child(theme::lines(
            SharedString::from(id.clone()),
            text,
            px(440.),
            px(38.),
            |_, _| {},
            cx,
        ))
        .child(div().absolute().top(px(6.)).right(px(6.)).child(copy(
            format!("copy-{id}"),
            "Copy",
            all,
        )))
}

/// A quiet button that copies `text`, called `label`.
pub fn copy(id: impl Into<SharedString>, label: &'static str, text: SharedString) -> Div {
    // The button draws its sign as bright as text, and takes no color.
    div().opacity(0.6).child(
        Clipboard::new(id.into())
            .small()
            .tooltip(label)
            .accessibility_label(label)
            .value(text),
    )
}

/// What came of a call. The end of a command's output matters most, and the
/// start of a file.
fn render_output(
    id: &str,
    output: &SharedString,
    from_end: bool,
    whole: bool,
    cx: &Context<Transcript>,
) -> Div {
    let lines: Vec<&str> = output.lines().collect();
    let more = lines.len().saturating_sub(LINES);
    let part = |text: SharedString| part(format!("output-{id}"), text, output.clone(), cx);
    // A few more lines are not worth a click.
    if whole || more < 4 {
        return part(output.clone());
    }
    let (shown, label) = match from_end {
        true => (&lines[more..], format!("Show {more} earlier lines")),
        false => (&lines[..LINES], format!("Show {more} more lines")),
    };
    let wanted = id.to_owned();
    // In line with the text.
    let all = h_flex().pl(px(8.)).child(
        Button::new(SharedString::from(format!("whole-{id}")))
            .ghost()
            .xsmall()
            .text_color(cx.theme().muted_foreground)
            .label(label)
            .on_click(cx.listener(move |this, _, _, cx| this.show_whole(&wanted, cx))),
    );
    let shown = part(shown.join("\n").into());
    match from_end {
        true => v_flex().w_full().child(all.pt(px(7.))).child(shown),
        false => v_flex().w_full().child(shown).child(all.pb(px(7.))),
    }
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
