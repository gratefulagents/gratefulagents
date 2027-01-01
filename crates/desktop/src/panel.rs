//! The panel at the right of a run: a column of short sections on what goes
//! on beside its conversation, each there only while it has something to
//! say, or one of its subagents or commands, opened from there or from the
//! conversation, or a [page](crate::preview) its agent made. What is over stays
//! with them until the user's next message, and from then on in one row at the
//! end, which opens to show each. The panel is there or it is not: it never
//! lies over the conversation, and it remembers being closed and how wide it
//! was made. A run's [terminals](crate::terminal) are tabs of it.

use std::path::{Path, PathBuf};

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{self, Input, InputEvent, InputState, Textarea};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::component::{Disableable as _, Selectable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::plan;
use runner_core::tools::visible;

use crate::app::{App, Back, TogglePanel, folder_name, lasted};
use crate::commands::{Output, Ran};
use crate::folders::folder_icon;
use crate::preview::{Page, Preview};
use crate::runs::{Listed, Place, RunId};
use crate::subagents::{self, Look, Mark, State, Subagent};
use crate::transcript::Transcript;
use crate::usage::tokens;
use crate::{settings, theme};

/// How wide the panel is at first, and the least it is.
const WIDTH: f32 = 400.;
const LEAST: f32 = 320.;
/// How wide it is at first beside a run with terminals: the 80 columns that
/// programs count on, and the room beside them. A page has use for it too.
const WIDE: f32 = 648.;
/// The least the conversation keeps beside it.
const CHAT: f32 = 460.;
/// With more subagents than this, those done and those waiting are a row
/// each, until it is opened.
const MANY: usize = 6;
/// How many of those that are over the panel lists at most, the last ones.
const FINISHED_MOST: usize = 100;
const FINISHED: &str = "finished";
const PLAN: &str = "finished-plan";
const DONE: &str = "folded-done";
const WAITING: &str = "folded-waiting";

/// What was open in the panel of a run, by the call it came from, or a page by
/// its file: it is opened again as it was last shown.
#[derive(Clone)]
pub enum Opened {
    Subagent(String),
    Command(String),
    Page(SharedString),
}

/// How the user left the panel of a run: what was open, and which rows that
/// stand for many.
#[derive(Default)]
pub struct PanelView {
    pub open: Option<Opened>,
    pub unfolded: std::collections::HashSet<&'static str>,
}

/// Whether the panel is wanted, and how wide, as the user left it.
pub struct Panel {
    /// Whether the user wants it, once they have said so.
    chosen: Option<bool>,
    /// How wide it is, and how wide with a page or beside a run with terminals.
    widths: [f32; 2],
    file: PathBuf,
}

impl Panel {
    /// As it was left in the app's folder `home`.
    pub fn new(home: &Path) -> Self {
        let file = home.join("panel");
        let kept = std::fs::read_to_string(&file).unwrap_or_default();
        let mut words = kept.split_whitespace();
        let chosen = match words.next() {
            Some("open") => Some(true),
            Some("closed") => Some(false),
            _ => None,
        };
        let widths = [WIDTH, WIDE].map(|first| {
            let width = words.next().and_then(|width| width.parse().ok());
            let width = width.filter(|width: &f32| *width >= LEAST);
            width.unwrap_or(first)
        });
        Self {
            chosen,
            widths,
            file,
        }
    }

    fn keep(&self) {
        let chosen = match self.chosen {
            Some(true) => "open",
            Some(false) => "closed",
            None => "unsaid",
        };
        let [width, terminal] = self.widths.map(f32::round);
        // Only a preference: if it is not kept, the panel is as at first.
        let _ = std::fs::write(&self.file, format!("{chosen} {width} {terminal}"));
    }
}

/// Where the panel goes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fit {
    /// Beside the conversation, this wide.
    Beside(f32),
    /// In the conversation's place, which has no room beside it.
    Instead,
}

/// Where the panel goes in a window `window` wide, beside a sidebar
/// `sidebar` wide, when it is to be `width` wide: narrower if that leaves the
/// conversation its least, down to its own least.
pub fn fit(window: f32, sidebar: f32, width: f32) -> Fit {
    let room = window - sidebar - CHAT;
    match room >= LEAST {
        true => Fit::Beside(width.min(room)),
        false => Fit::Instead,
    }
}

/// Whether opening the panel hides the sidebar: when only that makes room
/// for it beside the conversation.
fn hides_sidebar(window: f32, width: f32) -> bool {
    let without = fit(window, 0., width);
    fit(window, f32::from(theme::SIDEBAR), width) == Fit::Instead && without != Fit::Instead
}

/// Whether it opens by itself until the user says: only where the
/// conversation keeps all its width beside it, so nothing moves.
fn by_itself(window: f32, sidebar: f32, width: f32) -> bool {
    window - sidebar - width >= f32::from(theme::COLUMN)
}

/// The edge of the panel, dragged to make it wider or narrower.
struct Edge;

impl App {
    /// Where the panel goes now, if it is shown.
    pub(crate) fn panel_fit(&self, window: &Window, cx: &gpui_kit::App) -> Option<Fit> {
        // Beside several panes there is no room for it.
        let alone = self.page.is_none() && !self.split();
        let run = self.shown_run(cx).filter(|_| alone)?;
        let shown = self.shown.as_ref()?.read(cx);
        let window = f32::from(window.viewport_size().width);
        let sidebar = self.sidebar_width();
        let (now, turn) = (crate::sidebar::now(), shown.subagents.turn());
        let live = shown.pulls.told.shown().next().is_some()
            || !shown.subagents.shown(shown.at_work).is_empty()
            || plan_left(shown.plan()).is_some()
            || !run.commands.is_empty()
            || !shown.subagents.finished(shown.at_work).is_empty()
            || !shown.commands.shown(&shown.left, turn, now).is_empty()
            || !shown.commands.finished(&shown.left, turn, now).is_empty();
        let width = self.panel.widths[self.width_at(cx)];
        let wanted = self
            .panel
            .chosen
            .unwrap_or(live && by_itself(window, sidebar, width));
        let wanted = wanted || self.shown_terminal(cx).is_some() || self.preview.is_some();
        wanted.then(|| fit(window, sidebar, width))
    }

    /// Whether the panel tells how the run goes now, which a terminal in it
    /// or a page does not.
    pub(crate) fn panel_tells(&self, cx: &gpui_kit::App) -> bool {
        self.panel_shown && self.shown_terminal(cx).is_none() && self.preview.is_none()
    }

    /// Which of its widths the panel has now: the same one for all tabs, which
    /// stay under the mouse so.
    fn width_at(&self, cx: &gpui_kit::App) -> usize {
        usize::from(self.terminals(cx).is_some() || self.preview.is_some())
    }

    pub(crate) fn sidebar_width(&self) -> f32 {
        match self.sidebar_hidden {
            true => 0.,
            false => f32::from(theme::SIDEBAR),
        }
    }

    pub(crate) fn toggle_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let shown = self.panel_fit(window, cx).is_some();
        let page = shown && self.close_preview(window, cx);
        match shown {
            // It was only there for the page: they said nothing of the rest.
            true if page && self.panel_fit(window, cx).is_none() => {}
            true => {
                self.panel.chosen = Some(false);
                self.panel.keep();
                self.keep_draft(cx);
                self.opened = None;
                self.output = None;
                self.hide_terminal(window, cx);
                cx.notify();
            }
            false => self.open_panel(window, cx),
        }
        self.restore = None;
    }

    /// Open it at its sections, or at what of them is open.
    pub(crate) fn open_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.zoom_in(cx);
        if self.panel.chosen != Some(true) {
            self.panel.chosen = Some(true);
            self.panel.keep();
        }
        self.hide_terminal(window, cx);
        self.make_room(window, cx);
        cx.notify();
    }

    /// Hide the sidebar, if only that makes room for the panel.
    pub(crate) fn make_room(&mut self, window: &Window, cx: &gpui_kit::App) {
        let width = f32::from(window.viewport_size().width);
        if !self.sidebar_hidden && hides_sidebar(width, self.panel.widths[self.width_at(cx)]) {
            self.sidebar_hidden = true;
        }
    }

    /// Show the conversation of the subagent of `call` in the panel.
    pub(crate) fn open_subagent(
        &mut self,
        call: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_subagent(call, window, cx);
        self.open_panel(window, cx);
        // Where Esc is heard.
        self.panel_focus.focus(window, cx);
    }

    /// Have the panel show the conversation of the subagent of `call`, if it
    /// is shown.
    fn show_subagent(&mut self, call: String, window: &mut Window, cx: &mut Context<Self>) {
        self.restore = None;
        let Some(shown) = self.shown.as_ref().map(|shown| shown.read(cx)) else {
            return;
        };
        let (run, place, plain) = (shown.run.clone(), shown.place.clone(), shown.plain);
        let (working, at_work) = (shown.working, shown.at_work);
        let opened = cx.new(|cx| {
            let mut opened =
                Transcript::new(&self.runs, run.clone(), place, Some(call.clone()), cx);
            (opened.working, opened.at_work) = (working, at_work);
            opened.plain = plain;
            opened
        });
        cx.observe(&opened, |_, _, cx| cx.notify()).detach();
        self.keep_draft(cx);
        let draft = self.drafts.remove(&(run, call)).unwrap_or_default();
        self.subagent_box
            .update(cx, |field, cx| field.set_value(draft, window, cx));
        self.renaming = None;
        self.opened = Some(opened);
        self.output = None;
        self.preview = None;
    }

    /// Show what the command of `call` printed in the panel.
    fn open_command(&mut self, call: String, window: &mut Window, cx: &mut Context<Self>) {
        self.show_command(call, cx);
        self.open_panel(window, cx);
        self.panel_focus.focus(window, cx);
    }

    /// Have the panel show what the command of `call` printed, if it is shown.
    fn show_command(&mut self, call: String, cx: &mut Context<Self>) {
        self.restore = None;
        let Some(shown) = self.shown.clone() else {
            return;
        };
        self.keep_draft(cx);
        self.renaming = None;
        self.opened = None;
        self.preview = None;
        self.output = Some(cx.new(|cx| Output::new(&self.runs, shown, call, cx)));
    }

    /// Open `page`, as the user asked.
    pub(crate) fn open_preview(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        self.show_preview(page, window, cx);
        self.zoom_in(cx);
        self.hide_terminal(window, cx);
        self.make_room(window, cx);
        self.panel_focus.focus(window, cx);
    }

    /// The agent showed `page`. It opens by itself where that takes nothing
    /// from the user: neither the conversation, nor what they are at in the
    /// panel. One that is open already changes where it is.
    pub(crate) fn showed(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        let open = self.preview.as_ref();
        let same = open.is_some_and(|open| open.read(cx).page.path == page.path);
        let wide = f32::from(window.viewport_size().width);
        let free = self.page.is_none()
            && !self.split()
            && fit(wide, self.sidebar_width(), self.panel.widths[1]) != Fit::Instead
            && !self.panel_focus.contains_focused(window, cx);
        if free {
            self.hide_terminal(window, cx);
        }
        if free || same {
            self.show_preview(page, window, cx);
        }
    }

    /// Have the panel show `page` over what else it has, which is there again
    /// once the page is closed.
    fn show_preview(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        self.restore = None;
        match &self.preview {
            Some(open) => open.update(cx, |open, cx| open.turn_to(page, cx)),
            None => self.preview = Some(cx.new(|cx| Preview::new(page, window, cx))),
        }
        cx.notify();
    }

    /// Close the page, if one is open: the panel is as it was without it, which
    /// can be not there. Returns whether one was.
    fn close_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.preview.take().is_none() {
            return false;
        }
        if self.panel_focus.contains_focused(window, cx) {
            match self.opened.is_some() || self.output.is_some() {
                true => self.panel_focus.focus(window, cx),
                false => self.focus_again(window, cx),
            }
        }
        cx.notify();
        true
    }

    /// Keep how the panel of the run shown is, for when it is shown again.
    pub(crate) fn keep_view(&mut self, cx: &mut Context<Self>) {
        self.keep_draft(cx);
        let Some(run) = self.shown.as_ref().map(|shown| shown.read(cx).run.clone()) else {
            return;
        };
        let open = match (&self.preview, self.opened_call(cx), &self.output) {
            (Some(open), ..) => Some(Opened::Page(open.read(cx).page.path.clone())),
            (None, Some(call), _) => Some(Opened::Subagent(call)),
            (None, None, Some(output)) => Some(Opened::Command(output.read(cx).call.clone())),
            (None, None, None) => self.restore.take(),
        };
        let unfolded = std::mem::take(&mut self.unfolded);
        self.views.insert(run, PanelView { open, unfolded });
    }

    /// Open again what was open in the panel of the run `shown`, as soon as
    /// it has it: it reads its events anew. Not beside other panes, where
    /// there is no panel.
    pub(crate) fn open_again(
        &mut self,
        shown: &Entity<Transcript>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let there = match &self.restore {
            _ if self.split() => false,
            Some(Opened::Subagent(call)) => shown.read(cx).subagents.get(call).is_some(),
            Some(Opened::Command(call)) => shown.read(cx).command(call).is_some(),
            Some(Opened::Page(path)) => shown.read(cx).last_page(path).is_some(),
            None => false,
        };
        match self.restore.take_if(|_| there) {
            Some(Opened::Subagent(call)) => self.show_subagent(call, window, cx),
            Some(Opened::Command(call)) => self.show_command(call, cx),
            Some(Opened::Page(path)) => {
                if let Some(page) = shown.read(cx).last_page(&path) {
                    self.show_preview(page, window, cx);
                }
            }
            None => {}
        }
    }

    /// Stop each command the run shown left running, and let its agent go on.
    pub(crate) fn stop_commands(&mut self, cx: &mut Context<Self>) {
        let Some(shown) = self.shown.as_ref().map(|shown| shown.read(cx)) else {
            return;
        };
        let (now, turn) = (crate::sidebar::now(), shown.subagents.turn());
        let running = shown.commands.shown(&shown.left, turn, now).into_iter();
        let running = running.filter(|(_, state)| *state == State::Working);
        let calls: Vec<String> = running.map(|(ran, _)| ran.call.clone()).collect();
        // Those the conversation does not know of, as from an old version, end
        // only with the run's Stop, once it rests.
        if calls.is_empty() {
            return self.stop(cx);
        }
        for call in calls {
            self.stop_one(call, cx);
        }
    }

    /// Back to the panel's sections, or from a page to what was there before.
    pub(crate) fn back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.close_preview(window, cx) {
            return;
        }
        self.keep_draft(cx);
        self.renaming = None;
        self.restore = None;
        let output = self.output.take().is_some();
        if self.opened.take().is_some() || output {
            self.panel_focus.focus(window, cx);
            cx.notify();
        }
    }

    /// The call of the subagent whose conversation is open.
    pub(crate) fn opened_call(&self, cx: &gpui_kit::App) -> Option<String> {
        let of = self.opened.as_ref()?.read(cx).of.as_ref()?;
        Some(of.call.clone())
    }

    /// A call id belongs to one conversation, not to the account or server.
    fn draft_key(&self, cx: &gpui_kit::App) -> Option<(RunId, String)> {
        let opened = self.opened.as_ref()?.read(cx);
        Some((opened.run.clone(), opened.of.as_ref()?.call.clone()))
    }

    /// Keep what the user had half written to the subagent open, for when
    /// it is open again.
    fn keep_draft(&mut self, cx: &gpui_kit::App) {
        let Some(key) = self.draft_key(cx) else {
            return;
        };
        let draft = self.subagent_box.read(cx).value().to_string();
        if !draft.trim().is_empty() {
            self.drafts.insert(key, draft);
        }
    }

    fn message_blocked(&self, cx: &gpui_kit::App) -> Option<SharedString> {
        let (Some(run), Some(one)) = (self.shown_run(cx), self.opened_subagent(cx)) else {
            return Some("Waiting for this subagent’s conversation.".into());
        };
        if run.status == service::Status::Moved {
            return Some("This run has moved.".into());
        }
        let provider = one.provider(&run.model);
        if !self.can_use(run.id.place, provider) {
            let name = provider.name();
            return Some(format!("Sign in to {name} to message this subagent.").into());
        }
        self.signing_in()
            .then(|| "Finish signing in to message this subagent.".into())
    }

    /// Send what is in the box to the subagent open, which shows it as not
    /// read yet until it comes back as the user's. If it does not go, it is
    /// back in the box.
    pub(crate) fn message_subagent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.subagent_box.read(cx).value().trim().to_owned();
        let (Some(opened), Some(key)) = (self.opened.clone(), self.draft_key(cx)) else {
            return;
        };
        if text.is_empty() || self.message_blocked(cx).is_some() {
            return;
        }
        opened.update(cx, |opened, cx| opened.expect(&text, true, cx));
        self.subagent_box
            .update(cx, |field, cx| field.set_value("", window, cx));
        let runs = self.runs.clone();
        let sent = tokio::spawn({
            let ((run, call), text) = (key.clone(), text.clone());
            async move { runs.message_subagent(&run, &call, &text).await }
        });
        cx.spawn_in(window, async move |this, cx| {
            let sent = sent.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                if sent.is_err() {
                    opened.update(cx, |opened, cx| opened.expect(&text, false, cx));
                    if this.draft_key(cx).as_ref() != Some(&key) {
                        this.drafts.entry(key).or_insert(text);
                    } else if this.subagent_box.read(cx).value().is_empty() {
                        this.subagent_box
                            .update(cx, |field, cx| field.set_value(text, window, cx));
                    }
                }
                this.done(sent, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Have the user type a new name for the subagent open, in its place.
    fn start_renaming(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(one) = self.opened_subagent(cx) else {
            return;
        };
        let (call, name) = (one.call.clone(), one.name.to_string());
        let field = cx.new(|cx| InputState::new(window, cx).default_value(name));
        field.update(cx, |field, cx| {
            field.focus(window, cx);
            field.select_all(window, cx);
        });
        let typed = cx.subscribe_in(&field, window, |this, _, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                this.keep_name(window, cx);
            }
        });
        self.renaming = Some((call, field, typed));
        cx.notify();
    }

    /// Give the subagent the name typed: an empty one brings back what its
    /// agent called it.
    fn keep_name(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((call, field, _)) = self.renaming.take() else {
            return;
        };
        let Some(run) = self.shown.as_ref().map(|shown| shown.read(cx).run.clone()) else {
            return;
        };
        let name = field.read(cx).value().trim().to_owned();
        let now = self.opened_subagent(cx).map(|one| one.name.clone());
        if now.is_none_or(|now| *now != *name) {
            let runs = self.runs.clone();
            self.start(
                async move { runs.rename_subagent(&run, &call, &name).await },
                cx,
            );
        }
        self.panel_focus.focus(window, cx);
    }

    /// The subagent whose conversation is open, as the run's events tell.
    fn opened_subagent<'a>(&'a self, cx: &'a gpui_kit::App) -> Option<&'a Subagent> {
        let of = self.opened.as_ref()?.read(cx).of.as_ref()?;
        let shown = self.shown.as_ref()?.read(cx);
        shown.subagents.get(&of.call)
    }

    /// The button over a run that shows the panel, or hides it.
    pub(crate) fn render_panel_button(&self, shown: bool, cx: &mut Context<Self>) -> Button {
        let label = match shown {
            true => "Hide the panel",
            false => "Show the panel",
        };
        Button::new("toggle-panel")
            .ghost()
            .small()
            .selected(shown)
            .icon(theme::icon(IconName::PanelRight, cx).small())
            .accessibility_label(label)
            .tooltip_with_action(label, &TogglePanel, None)
            .on_click(cx.listener(|this, _, window, cx| this.toggle_panel(window, cx)))
    }

    /// The panel, which `fit` says where to put.
    pub(crate) fn render_panel(&self, fit: Fit, cx: &mut Context<Self>) -> AnyElement {
        let terminal = self.shown_terminal(cx).cloned();
        let body = match (terminal, &self.preview, &self.opened, &self.output) {
            (Some(terminal), ..) => terminal.into_any_element(),
            (None, Some(preview), ..) => self.render_preview(preview, cx),
            (None, None, Some(opened), _) => self.render_opened(opened, cx),
            (None, None, None, Some(output)) => self.render_output(output, cx),
            (None, None, None, None) => self.render_sections(cx),
        };
        let tabs = self.render_tabs(cx);
        let theme = cx.theme();
        let edge = div()
            .id("panel-edge")
            .absolute()
            .top_0()
            .bottom_0()
            .left(px(-3.))
            .w(px(6.))
            .cursor(CursorStyle::ResizeColumn)
            // A page would have the mouse there otherwise.
            .block_mouse_except_scroll()
            // The user goes on typing where they did.
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .on_drag(Edge, |_, _, _, cx| cx.new(|_| Empty));
        v_flex()
            .id("panel")
            .track_focus(&self.panel_focus)
            .key_context("Panel")
            .on_action(cx.listener(|this, _: &Back, window, cx| this.back(window, cx)))
            .relative()
            .h_full()
            .border_l_1()
            .border_color(theme.border)
            .bg(theme.background)
            .map(|this| match fit {
                Fit::Beside(width) => this.flex_none().w(px(width)),
                Fit::Instead => this.flex_1().min_w_0(),
            })
            .children(tabs)
            .child(div().w_full().flex_1().min_h_0().child(body))
            .when(matches!(fit, Fit::Beside(_)), |this| this.child(edge))
            .into_any_element()
    }

    /// What follows the edge of the panel as it is dragged, and keeps it.
    pub(crate) fn resize_panel(&self, root: Div, cx: &mut Context<Self>) -> Div {
        root.on_drag_move(
            cx.listener(|this, moved: &DragMoveEvent<Edge>, window, cx| {
                let window = f32::from(window.viewport_size().width);
                let most = window - this.sidebar_width() - CHAT;
                let width = window - f32::from(moved.event.position.x);
                let at = this.width_at(cx);
                this.panel.widths[at] = width.min(most).max(LEAST);
                cx.notify();
            }),
        )
        .on_drop(cx.listener(|this, _: &Edge, _, _| this.panel.keep()))
    }

    fn render_sections(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(run) = self.shown_run(cx) else {
            return div().into_any_element();
        };
        v_flex()
            .id("panel-sections")
            .size_full()
            .overflow_y_scroll()
            .child(self.render_environment(run, cx))
            .children(self.render_pulls(cx))
            .children(self.render_plan_section(cx))
            .children(self.render_helpers(run, cx))
            .children(self.render_commands(cx))
            .children(self.render_finished(cx))
            .into_any_element()
    }

    /// Where the run works, and what it changed.
    fn render_environment(&self, run: &Listed, cx: &mut Context<Self>) -> Div {
        let (place, icon) = match run.id.place {
            Place::Here => ("This Mac", settings::here_icon()),
            Place::Cloud => ("Cloud", settings::cloud_icon()),
        };
        if let Some(project) = self.projects.conversation(run) {
            return section(None, None, cx)
                .child(item(theme::icon(icon, cx), place, cx))
                .child(item(theme::icon(IconName::Folder, cx), project, cx));
        }
        // A cloud run's source is its repository and branch.
        let (folder, branch) = match run.id.place {
            Place::Cloud => match run.source.split_once(" · ") {
                Some((repo, branch)) => (repo.to_owned(), Some(branch.to_owned())),
                None => (run.source.clone(), None),
            },
            Place::Here => {
                let folder = run.folder.as_deref().map(folder_name);
                let branch = run.worktree.as_ref().map(|copy| match &copy.branch {
                    Some(branch) => branch.clone(),
                    None => format!("from {}", copy.from),
                });
                (folder.unwrap_or_else(|| run.source.clone()), branch)
            }
        };
        let lines = self
            .review
            .as_ref()
            .and_then(|review| review.read(cx).lines());
        let counts = match lines {
            Some((0, 0)) | None => theme::note(cx).child("none").into_any_element(),
            Some((added, removed)) => crate::tool::counts(added, removed, cx).into_any_element(),
        };
        let changes = item(theme::icon(Extra::FileDiff, cx), "Changes", cx)
            .id("panel-changes")
            .role(Role::Button)
            .aria_label("Show what the run changed")
            .tab_index(0)
            .cursor_pointer()
            .hover(|this| this.bg(cx.theme().list_hover))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_review(cx)))
            .child(counts);
        let sign = match run.plain {
            true => folder_icon(None),
            false => Icon::new(IconName::Folder),
        };
        section(None, None, cx)
            .child(item(theme::icon(icon, cx), place, cx))
            .child(item(theme::icon(sign, cx), folder, cx))
            .children(branch.map(|branch| item(theme::icon(Extra::GitBranch, cx), branch, cx)))
            .children((!run.plain && !run.coordinator).then_some(changes))
    }

    fn render_pulls(&self, cx: &gpui_kit::App) -> Option<Div> {
        let read = &self.shown.as_ref()?.read(cx).pulls;
        let mut pulls = read.told.shown().peekable();
        pulls.peek()?;
        let theme = cx.theme();
        let rows = pulls.map(|one| {
            let url = one.url();
            let details = read.details(one);
            let title = details.map_or_else(|| one.title.clone(), |d| visible(&d.pull.title));
            let state = details.map(|d| d.state());
            let checks = details.and_then(|d| d.checks);
            let mut label = format!("Open {} #{} on GitHub", one.repo, one.number);
            if !title.is_empty() {
                label.push_str(&format!(": {title}"));
            }
            if let Some(state) = state {
                label.push_str(&format!(", {state}"));
            }
            if let Some(checks) = checks {
                label.push_str(&format!(", {}", crate::ship::checked(checks)));
            }
            let about = h_flex()
                .pl(px(24.))
                .gap_2()
                .text_size(theme::SMALL)
                .text_color(theme.muted_foreground)
                .child(div().flex_1().min_w_0().truncate().child(one.repo.clone()))
                .children(state)
                .children(checks.map(|checks| {
                    let (words, color) = if checks.failed > 0 {
                        (format!("{} failed", checks.failed), theme.danger)
                    } else if checks.running > 0 {
                        (format!("{} running", checks.running), theme.warning)
                    } else if checks.passed > 0 {
                        (format!("{} passed", checks.passed), theme.success)
                    } else {
                        ("No checks".into(), theme.muted_foreground)
                    };
                    div().flex_none().text_color(color).child(words)
                }));
            let named = !title.is_empty();
            let name = if named { title } else { one.repo.clone() };
            v_flex()
                .id(SharedString::from(format!(
                    "pull-{}-{}",
                    one.repo, one.number
                )))
                .role(Role::Link)
                .aria_label(label.clone())
                .tab_index(0)
                .mx(px(-8.))
                .px(px(8.))
                .py_1()
                .rounded(theme.radius_lg)
                .border_1()
                .border_color(transparent_black())
                .cursor_pointer()
                .hover(|this| this.bg(theme.list_hover))
                .focus_visible(|this| this.border_color(theme.ring))
                .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
                .on_click(move |_, _, cx| cx.open_url(&url))
                .child(
                    h_flex()
                        .items_start()
                        .text_size(px(13.))
                        .line_height(px(19.))
                        .gap(px(10.))
                        .child(
                            div()
                                .pt(px(3.))
                                .child(theme::icon(Extra::GitPullRequest, cx)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .line_clamp(2)
                                .text_ellipsis()
                                .child(format!("#{}  {name}", one.number)),
                        )
                        .child(
                            div()
                                .pt(px(3.))
                                .child(theme::icon(IconName::ExternalLink, cx).xsmall()),
                        ),
                )
                .when(named || state.is_some(), |row| row.child(about))
                .test_support()
        });
        Some(section(Some("Pull requests"), None, cx).children(rows))
    }

    fn render_plan_section(&self, cx: &mut Context<Self>) -> Option<Div> {
        let steps = self.shown.as_ref()?.read(cx).plan_now()?.to_vec();
        let done = steps
            .iter()
            .filter(|step| step.status == plan::Status::Completed);
        let counted = format!("{} of {}", done.count(), steps.len());
        let theme = cx.theme();
        let rows = steps.iter().map(|step| {
            let (mark, color) = match step.status {
                plan::Status::Completed => {
                    (theme::icon(IconName::Check, cx), theme.muted_foreground)
                }
                plan::Status::InProgress => (
                    Icon::new(Extra::CircleDot)
                        .xsmall()
                        .text_color(theme.foreground),
                    theme.foreground,
                ),
                plan::Status::Pending => (theme::icon(Extra::Circle, cx), theme.sidebar_foreground),
            };
            item(mark, visible(&step.step), cx).text_color(color)
        });
        Some(section(Some("Plan"), Some(counted.into_any_element()), cx).children(rows))
    }

    /// The subagents of this turn, in the order they were asked for.
    fn render_helpers(&self, run: &Listed, cx: &mut Context<Self>) -> Option<Div> {
        let shown = self.shown.as_ref()?.read(cx);
        let at_work = shown.at_work;
        // Taken out, as their rows need the window's context.
        let these: Vec<Subagent> = shown
            .subagents
            .shown(at_work)
            .into_iter()
            .cloned()
            .collect();
        if these.is_empty() {
            return None;
        }
        let states: Vec<State> = these.iter().map(|one| one.state(at_work)).collect();
        let (said, failed) = subagents::counted(&states);
        let apart = (!said.is_empty() && failed.is_some()).then_some("·");
        let danger = cx.theme().danger;
        let aside = h_flex()
            .gap_1()
            .child(said)
            .children(apart)
            .children(failed.map(|failed| div().text_color(danger).child(failed)));
        // With many, those done and those waiting are a row each until it
        // is opened. Those that failed or ended otherwise never are.
        let many = these.len() > MANY;
        let folded = |state: &State| match state {
            State::Done => many && !self.unfolded.contains(DONE),
            State::Waiting => many && !self.unfolded.contains(WAITING),
            _ => false,
        };
        let now = crate::sidebar::now();
        let mut rows = Vec::new();
        let done = states
            .iter()
            .filter(|state| **state == State::Done && folded(state));
        if let count @ 1.. = done.count() {
            rows.push(self.render_folded(DONE, State::Done, format!("{count} done"), cx));
        }
        for (one, state) in these.iter().zip(&states) {
            if !folded(state) {
                rows.push(self.render_helper_row(run, one, at_work, now, cx));
            }
        }
        let waiting = states
            .iter()
            .filter(|state| **state == State::Waiting && folded(state));
        if let count @ 1.. = waiting.count() {
            let said = format!("{count} waiting to start");
            rows.push(self.render_folded(WAITING, State::Waiting, said, cx));
        }
        Some(section(Some("Subagents"), Some(aside.into_any_element()), cx).children(rows))
    }

    /// One row for many subagents that stand alike, which opens to show each.
    fn render_folded(
        &self,
        key: &'static str,
        state: State,
        said: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        h_flex()
            .id(key)
            .role(Role::Button)
            .aria_label(format!("{said}, show each"))
            .tab_index(0)
            .h(px(30.))
            .mx(px(-8.))
            .px(px(8.))
            .gap(px(10.))
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(transparent_black())
            .text_size(px(13.))
            .text_color(theme.sidebar_foreground)
            .cursor_pointer()
            .hover(|this| this.bg(theme.list_hover))
            .focus_visible(|this| this.border_color(theme.ring))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.unfolded.insert(key);
                cx.notify();
            }))
            .child(subagents::glyph(&state, cx))
            .child(div().flex_1().min_w_0().truncate().child(said))
            .child(theme::icon(IconName::ChevronRight, cx))
            .test_support()
            .into_any_element()
    }

    /// Both the run's choice and the names in the menu can change after it
    /// starts. Its row says it only if it differs from the run's, but the
    /// subagent open `always`.
    fn helper_model(
        &self,
        run: &Listed,
        one: &Subagent,
        always: bool,
        cx: &gpui_kit::App,
    ) -> Option<(Div, String)> {
        let choice = match always {
            true => one.chosen()?,
            false => one.choice(&run.model, run.effort.as_deref())?,
        };
        let (name, level, spoken) = self.models.read(cx).at(run.id.place).subagent(choice);
        let line = theme::note(cx)
            .flex()
            .items_center()
            .min_w_0()
            .gap_1()
            .child(div().min_w_0().truncate().child(name))
            .child(
                div()
                    .flex_none()
                    .whitespace_nowrap()
                    .child(format!("· {level}")),
            );
        Some((line, spoken))
    }

    /// One subagent: its job, what it does now or came to, how long it took,
    /// and its steps as they went. Every row has as many lines, whatever it
    /// does, so none moves when one ends.
    fn render_helper_row(
        &self,
        run: &Listed,
        one: &Subagent,
        at_work: bool,
        now: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let state = one.state(at_work);
        let live = matches!(state, State::Working | State::Waiting);
        let stopping = live && self.stopping.contains(&one.call);
        let told = match stopping {
            true => stopping_told(),
            false => one.told(at_work),
        };
        let took = one.took(now, at_work).map(lasted);
        let model = self.helper_model(run, one, false, cx);
        let mut label = format!("{}, {}", one.name, told.plain());
        if let Some(took) = &took {
            label.push_str(&format!(", {took}"));
        }
        if let Some((_, spoken)) = &model {
            label.push_str(&format!(", {spoken}"));
        }
        let call = one.call.clone();
        let marks = one.strip(now, at_work);
        // Its time turns into Stop under the mouse.
        let stop = (live && !stopping).then(|| {
            self.render_stop(&one.call, &one.name, "Stop", cx)
                .absolute()
                .top(px(-3.))
                .right_0()
                .invisible()
                .group_hover("subagent", |this| this.visible())
        });
        let time = div()
            .relative()
            .flex_none()
            .min_w(px(40.))
            .flex()
            .justify_end()
            .children(took.map(|took| {
                theme::note(cx)
                    .when(stop.is_some(), |this| {
                        this.group_hover("subagent", |this| this.invisible())
                    })
                    .child(took)
            }))
            .children(stop);
        let theme = cx.theme();
        let row = v_flex()
            .id(SharedString::from(format!("subagent-{}", one.call)))
            .group("subagent")
            .role(Role::Button)
            .aria_label(label)
            .tab_index(0)
            .mx(px(-8.))
            .px(px(8.))
            .pt(px(6.))
            .pb(px(5.))
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(transparent_black())
            .cursor_pointer()
            .hover(|this| this.bg(theme.list_hover))
            .focus_visible(|this| this.border_color(theme.ring))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_subagent(call.clone(), window, cx);
            }))
            .child(
                h_flex()
                    .gap(px(10.))
                    .text_size(px(13.))
                    .child(subagents::glyph(&state, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(match live {
                                true => theme.foreground,
                                false => theme.sidebar_foreground,
                            })
                            .child(SharedString::from(one.name.clone())),
                    )
                    .child(time),
            )
            .child(
                subagents::told(&told, cx)
                    .pl(px(24.))
                    .text_size(theme::SMALL)
                    .line_height(px(18.))
                    .children(
                        model.map(|(line, _)| line.ml_auto().flex_none().max_w(relative(0.55))),
                    ),
            )
            .child(
                div()
                    .pl(px(24.))
                    .child(strip(&marks, state != State::Waiting, cx)),
            )
            .test_support();
        let (app, call) = (cx.entity().downgrade(), one.call.clone());
        div()
            .child(row)
            .context_menu(move |menu, _, _| {
                let (app, call) = (app.clone(), call.clone());
                menu.item(PopupMenuItem::new("Rename").on_click(move |_, window, cx| {
                    app.update(cx, |this, cx| {
                        this.open_subagent(call.clone(), window, cx);
                        this.start_renaming(window, cx);
                    })
                    .ok();
                }))
            })
            .into_any_element()
    }

    /// The button that stops the subagent or command of `call` alone, which
    /// is called `name` and says so in `words`.
    fn render_stop(
        &self,
        call: &str,
        name: &str,
        words: &'static str,
        cx: &mut Context<Self>,
    ) -> Button {
        let call = call.to_owned();
        Button::new(SharedString::from(format!("stop-{call}")))
            .outline()
            .xsmall()
            .label(words)
            .accessibility_label(format!("Stop {name}"))
            .tooltip("Stop it alone; the others go on")
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.stop_one(call.clone(), cx);
            }))
    }

    /// Stop the subagent or command of `call` alone. Until it says it stopped,
    /// its row says it is stopping; if it could not be asked, it is as it was.
    fn stop_one(&mut self, call: String, cx: &mut Context<Self>) {
        let Some(shown) = self.shown.as_ref().map(|shown| shown.read(cx)) else {
            return;
        };
        let run = shown.run.clone();
        let session = shown.command(&call).map(|(ran, _)| ran.session);
        self.stopping.insert(call.clone());
        let runs = self.runs.clone();
        let asked = tokio::spawn({
            let call = call.clone();
            async move {
                match session {
                    Some(session) => runs.stop_command(&run, session).await,
                    None => runs.stop_subagent(&run, &call).await,
                }
            }
        });
        cx.spawn(async move |this, cx| {
            let asked = asked.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                if asked.is_err() {
                    this.stopping.remove(&call);
                }
                this.done(asked, cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// The commands the run left running, which go on by themselves, and those
    /// of them that ended since the user's last message.
    fn render_commands(&self, cx: &mut Context<Self>) -> Option<Div> {
        let shown = self.shown.as_ref()?.read(cx);
        let (now, turn) = (crate::sidebar::now(), shown.subagents.turn());
        let these = shown.commands.shown(&shown.left, turn, now);
        // Taken out, as their rows need the window's context.
        let these: Vec<(Ran, State)> = these
            .into_iter()
            .map(|(ran, state)| (ran.clone(), state))
            .collect();
        if these.is_empty() {
            return None;
        }
        let running = these.iter().filter(|(_, state)| *state == State::Working);
        let running = running.count();
        // One has a Stop of its own.
        let stop = (running > 1).then(|| {
            Button::new("panel-stop-commands")
                .ghost()
                .xsmall()
                .label("Stop all")
                .accessibility_label("Stop all commands that are still running")
                .on_click(cx.listener(|this, _, _, cx| this.stop_commands(cx)))
        });
        let counted = (running > 0).then(|| format!("{running} running"));
        let aside = h_flex().gap_2().children(counted).children(stop);
        let rows = these
            .iter()
            .map(|(ran, state)| self.render_command_row(ran, state, now, cx));
        let rows: Vec<AnyElement> = rows.collect();
        Some(section(Some("Commands"), Some(aside.into_any_element()), cx).children(rows))
    }

    /// One command: what it runs, and for how long it does or how it ended.
    fn render_command_row(
        &self,
        ran: &Ran,
        state: &State,
        now: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let live = *state == State::Working;
        let stopping = live && self.stopping.contains(&ran.call);
        let icon = theme::icon(Extra::SquareTerminal, cx)
            .when(live, |icon| icon.text_color(cx.theme().sidebar_foreground));
        let theme = cx.theme();
        let line = theme::mono(cx)
            .min_w_0()
            .truncate()
            .when(!live || ran.name.is_some(), |this| {
                this.text_color(theme.muted_foreground)
            })
            .child(SharedString::from(ran.line.clone()));
        // What its agent said it does is no proof of it, so the command shows
        // beside it.
        let name = h_flex()
            .min_w_0()
            .gap_2()
            .children(ran.name.clone().map(|name| {
                div()
                    .min_w_0()
                    .flex_shrink_0()
                    .max_w(relative(0.7))
                    .truncate()
                    .when(!live, |this| this.text_color(theme.muted_foreground))
                    .child(SharedString::from(name))
            }))
            .child(line);
        let stop =
            (live && !stopping).then(|| self.render_stop(&ran.call, ran.called(), "Stop", cx));
        let aside = match stopping {
            true => Aside::plain("Stopping…"),
            false => Aside::of(state, ran.took(state, now)),
        };
        let call = ran.call.clone();
        over_row(
            SharedString::from(format!("command-{}", ran.call)),
            icon,
            name,
            ran.called(),
            aside,
            stop,
            cx,
        )
        .on_click(cx.listener(move |this, _, window, cx| {
            this.open_command(call.clone(), window, cx);
        }))
        .test_support()
        .into_any_element()
    }

    /// All that is over since an earlier message of the user's, the latest
    /// first, in one row until it is opened.
    fn render_finished(&self, cx: &mut Context<Self>) -> Option<Div> {
        let shown = self.shown.as_ref()?.read(cx);
        let (now, turn, at_work) = (crate::sidebar::now(), shown.subagents.turn(), shown.at_work);
        let subagents = shown.subagents.finished(at_work);
        let commands = shown.commands.finished(&shown.left, turn, now);
        let plan = shown.plan_over();
        let count = subagents.len() + commands.len() + usize::from(plan.is_some());
        if count == 0 {
            return None;
        }
        let open = self.unfolded.contains(FINISHED);
        let mut these: Vec<(i64, Over)> = Vec::new();
        if open {
            let subagents = subagents.into_iter().map(|one| {
                let last = one.ended().or(one.started()).unwrap_or_default();
                (last, Over::Subagent(one.clone()))
            });
            these.extend(subagents);
            let commands = commands.into_iter();
            these.extend(
                commands.map(|(ran, state)| (ran.last(), Over::Command(ran.clone(), state))),
            );
            if let Some((steps, at)) = plan {
                these.push((at, Over::Plan(steps.to_vec())));
            }
            these.sort_by_key(|(last, _)| std::cmp::Reverse(*last));
        }
        let older = these.len().saturating_sub(FINISHED_MOST);
        these.truncate(FINISHED_MOST);
        let theme = cx.theme();
        let chevron = match open {
            true => IconName::ChevronDown,
            false => IconName::ChevronRight,
        };
        let head = h_flex()
            .id(FINISHED)
            .role(Role::Button)
            .aria_label(format!("Finished, {count}"))
            .aria_expanded(open)
            .tab_index(0)
            .h(px(26.))
            .mx(px(-8.))
            .px(px(8.))
            .gap(px(6.))
            .rounded(theme.radius)
            .border_1()
            .border_color(transparent_black())
            .text_size(theme::SMALL)
            .text_color(theme.muted_foreground)
            .cursor_pointer()
            .hover(|this| this.bg(theme.list_hover))
            .focus_visible(|this| this.border_color(theme.ring))
            .on_click(cx.listener(|this, _, _, cx| {
                if !this.unfolded.remove(FINISHED) {
                    this.unfolded.insert(FINISHED);
                }
                cx.notify();
            }))
            .child("Finished")
            .child(count.to_string())
            .child(theme::icon(chevron, cx))
            .test_support();
        let rows: Vec<AnyElement> = these
            .into_iter()
            .map(|(_, one)| match one {
                Over::Command(ran, state) => self.render_command_row(&ran, &state, now, cx),
                Over::Plan(steps) => self.render_finished_plan(&steps, cx),
                Over::Subagent(one) => {
                    let name = div()
                        .min_w_0()
                        .truncate()
                        .text_color(cx.theme().muted_foreground)
                        .child(SharedString::from(one.name.clone()));
                    let aside = Aside::of(&one.state(at_work), one.took(now, at_work));
                    let call = one.call.clone();
                    over_row(
                        SharedString::from(format!("subagent-{}", one.call)),
                        theme::icon(Extra::Bot, cx),
                        name,
                        &one.name,
                        aside,
                        None,
                        cx,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_subagent(call.clone(), window, cx);
                    }))
                    .test_support()
                    .into_any_element()
                }
            })
            .collect();
        let older = (older > 0).then(|| {
            let note = theme::note(cx)
                .py_1()
                .child(format!("And {older} older ones"));
            note.into_any_element()
        });
        Some(
            section(None, None, cx)
                .child(head)
                .children(rows)
                .children(older),
        )
    }

    /// A plan that is done, which opens to show its steps.
    fn render_finished_plan(&self, steps: &[plan::Step], cx: &mut Context<Self>) -> AnyElement {
        let open = self.unfolded.contains(PLAN);
        let name = div()
            .min_w_0()
            .truncate()
            .text_color(cx.theme().muted_foreground)
            .child("Plan");
        let counted = format!("{0} of {0}", steps.len());
        let row = over_row(
            PLAN.into(),
            theme::icon(Extra::ListTodo, cx),
            name,
            "Plan",
            Aside::plain(counted),
            None,
            cx,
        )
        .aria_expanded(open)
        .on_click(cx.listener(|this, _, _, cx| {
            if !this.unfolded.remove(PLAN) {
                this.unfolded.insert(PLAN);
            }
            cx.notify();
        }))
        .test_support();
        let muted = cx.theme().muted_foreground;
        let steps = open.then(|| {
            v_flex().pl(px(24.)).children(steps.iter().map(|step| {
                item(theme::icon(IconName::Check, cx), visible(&step.step), cx).text_color(muted)
            }))
        });
        v_flex().child(row).children(steps).into_any_element()
    }

    /// What one command printed, under the command and how it stands.
    fn render_output(&self, output: &Entity<Output>, cx: &mut Context<Self>) -> AnyElement {
        let now = crate::sidebar::now();
        let found = self.shown.as_ref().and_then(|shown| {
            let (ran, state) = shown.read(cx).command(&output.read(cx).call)?;
            Some((ran.clone(), state))
        });
        let header = found.map(|(ran, state)| {
            let live = state == State::Working;
            let stopping = live && self.stopping.contains(&ran.call);
            let (words, failed) = match &state {
                _ if stopping => ("Stopping…".into(), false),
                State::Working | State::Waiting => ("Running".into(), false),
                State::Done => ("Done, exit code 0".into(), false),
                State::Failed(how) => (how.clone(), true),
                State::Ended(how) => (how.clone(), false),
            };
            let stop =
                (live && !stopping).then(|| self.render_stop(&ran.call, ran.called(), "Stop", cx));
            let took = ran.took(&state, now).map(lasted);
            let theme = cx.theme();
            let words = h_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .text_color(theme.muted_foreground)
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .when(failed, |this| this.text_color(theme.danger))
                        .child(SharedString::from(words)),
                )
                .children(took.map(|took| div().flex_none().child(format!("· {took}"))));
            v_flex()
                .flex_none()
                .px(px(14.))
                .pt(px(8.))
                .pb(px(10.))
                .gap(px(6.))
                .border_b_1()
                .border_color(theme.border)
                .child(
                    h_flex()
                        .gap_2()
                        .h(px(24.))
                        .text_size(px(13.))
                        .child(self.render_back(cx))
                        .child(subagents::glyph(&state, cx))
                        .child(words)
                        .children(stop),
                )
                .children(ran.name.clone().map(|name| {
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(SharedString::from(name))
                }))
                .child(
                    theme::mono(cx)
                        .id("opened-command")
                        .max_h(px(132.))
                        .overflow_y_scroll()
                        .child(SharedString::from(ran.command.clone())),
                )
        });
        v_flex()
            .size_full()
            .children(header)
            .child(div().flex_1().min_h_0().child(output.clone()))
            .into_any_element()
    }

    /// The page that is open, under what it is called.
    fn render_preview(&self, preview: &Entity<Preview>, cx: &mut Context<Self>) -> AnyElement {
        let Page { title, path, .. } = preview.read(cx).page.clone();
        let theme = cx.theme();
        let button = |id: &'static str, icon: Icon, label: &'static str| {
            Button::new(id)
                .ghost()
                .xsmall()
                .icon(icon)
                .accessibility_label(label)
        };
        let again = button(
            "page-again",
            theme::icon(IconName::RefreshCw, cx),
            "Start the page again",
        )
        .tooltip("Start it again")
        .on_click({
            let preview = preview.clone();
            move |_, _, cx| preview.read(cx).start()
        });
        let browser = button(
            "page-browser",
            theme::icon(IconName::ExternalLink, cx),
            "Open the page in the browser",
        )
        .tooltip("Open it in the browser")
        .on_click(cx.listener(|this, _, _, cx| this.preview_in_browser(cx)));
        let close = button(
            "page-close",
            theme::icon(IconName::Close, cx),
            "Close the page",
        )
        .tooltip_with_action("Close it", &Back, None)
        .on_click(cx.listener(|this, _, window, cx| this.back(window, cx)));
        let header = h_flex()
            .flex_none()
            .h(px(40.))
            .pl(px(14.))
            .pr(px(8.))
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .text_size(px(13.))
            .child(theme::icon(Extra::AppWindow, cx))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::MEDIUM)
                    .child(title),
            )
            .child(
                theme::note(cx)
                    .flex_1()
                    // Gives way before the title does, down to its end.
                    .flex_shrink(1000.)
                    .min_w(px(28.))
                    .truncate()
                    .text_ellipsis_start()
                    .child(path),
            )
            .child(
                h_flex()
                    .flex_none()
                    .child(again)
                    .child(browser)
                    .child(close),
            );
        v_flex()
            .size_full()
            .child(header)
            .child(div().flex_1().min_h_0().child(preview.clone()))
            .into_any_element()
    }

    /// The button that leads back to the panel's sections.
    fn render_back(&self, cx: &mut Context<Self>) -> Button {
        Button::new("panel-back")
            .ghost()
            .xsmall()
            .ml(px(-6.))
            .icon(theme::icon(IconName::ChevronLeft, cx))
            .accessibility_label("Back to the panel")
            .tooltip_with_action("Back to the panel", &Back, None)
            .on_click(cx.listener(|this, _, window, cx| this.back(window, cx)))
    }

    /// One subagent's conversation, under its name and how it stands.
    fn render_opened(&self, opened: &Entity<Transcript>, cx: &mut Context<Self>) -> AnyElement {
        let at_work = self
            .shown
            .as_ref()
            .is_some_and(|shown| shown.read(cx).at_work);
        let one = self.opened_subagent(cx).cloned();
        let header = one.map(|one| {
            let state = one.state(at_work);
            let live = matches!(state, State::Working | State::Waiting);
            let stopping = live && self.stopping.contains(&one.call);
            let told = match stopping {
                true => stopping_told(),
                false => one.told(at_work),
            };
            let stop = (live && !stopping)
                .then(|| self.render_stop(&one.call, &one.name, "Stop this one", cx));
            let name = self.render_name(&one, cx);
            let model = self
                .shown_run(cx)
                .and_then(|run| self.helper_model(run, &one, true, cx));
            let back = self.render_back(cx);
            let theme = cx.theme();
            let took = one.took(crate::sidebar::now(), at_work).map(lasted);
            let mut more = String::new();
            match one.steps() {
                0 => {}
                1 => more.push_str(" · 1 step"),
                steps => more.push_str(&format!(" · {steps} steps")),
            }
            if one.tokens > 0 {
                more.push_str(&format!(" · {} tokens", tokens(one.tokens)));
            }
            v_flex()
                .flex_none()
                .px(px(14.))
                .pt(px(8.))
                .pb(px(9.))
                .gap(px(2.))
                .border_b_1()
                .border_color(theme.border)
                .child(
                    h_flex()
                        .gap_2()
                        .text_size(px(13.))
                        .child(back)
                        .child(subagents::glyph(&state, cx))
                        .child(name)
                        .children(took.map(|took| theme::note(cx).flex_none().child(took)))
                        .children(stop),
                )
                .child(
                    h_flex()
                        .pl(px(46.))
                        .min_w_0()
                        .text_size(theme::SMALL)
                        .text_color(theme.muted_foreground)
                        .child(subagents::told(&told, cx))
                        .child(div().flex_none().child(more)),
                )
                .children(model.map(|(line, spoken)| {
                    line.id("subagent-model")
                        .role(Role::Label)
                        .aria_value(spoken)
                        .pl(px(46.))
                }))
        });
        let name = self.opened_subagent(cx).map(|one| one.name.clone());
        let empty = self.subagent_box.read(cx).value().trim().is_empty();
        let blocked = self.message_blocked(cx);
        let theme = cx.theme();
        let write = h_flex()
            .id("subagent-box")
            .flex_none()
            .mx(px(12.))
            .mt(px(6.))
            .mb(px(12.))
            .pl(px(10.))
            .pr(px(5.))
            .py(px(5.))
            .gap_2()
            .items_end()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.input)
            .bg(match theme.is_dark() {
                true => theme.sidebar,
                false => theme.background,
            })
            .in_focus(|this| this.border_color(theme.ring))
            .text_size(px(13.))
            .child(
                div().flex_1().min_w_0().py(px(2.)).child(
                    Textarea::new(&self.subagent_box)
                        .appearance(false)
                        .aria_label("Message this subagent"),
                ),
            )
            .child(
                Button::new("send-to-subagent")
                    .primary()
                    .xsmall()
                    .icon(IconName::ArrowUp)
                    .accessibility_label(match &name {
                        Some(name) => format!("Send to {name}"),
                        None => "Send".into(),
                    })
                    .tooltip("Send (Return)")
                    .disabled(empty || blocked.is_some())
                    .on_click(cx.listener(|this, _, window, cx| this.message_subagent(window, cx))),
            );
        v_flex()
            .size_full()
            .children(header)
            .child(div().flex_1().min_h_0().child(opened.clone()))
            .children(blocked.map(|why| theme::note(cx).px_3().child(why)))
            .child(write)
            .into_any_element()
    }

    /// The name of the subagent open, which a double click renames in its
    /// place: Return keeps the new name, Esc keeps the old one.
    fn render_name(&self, one: &Subagent, cx: &mut Context<Self>) -> AnyElement {
        if let Some((_, field, _)) = self
            .renaming
            .as_ref()
            .filter(|(call, ..)| *call == one.call)
        {
            return div()
                .flex_1()
                .min_w_0()
                .capture_action(cx.listener(|this, _: &input::Escape, window, cx| {
                    this.renaming = None;
                    this.panel_focus.focus(window, cx);
                    cx.stop_propagation();
                    cx.notify();
                }))
                .child(Input::new(field).xsmall().aria_label("Name"))
                .into_any_element();
        }
        div()
            .id("subagent-name")
            .flex_1()
            .min_w_0()
            .truncate()
            .font_weight(FontWeight::MEDIUM)
            .cursor_text()
            .tooltip(|window, cx| Tooltip::new("Double-click to rename").build(window, cx))
            .on_click(cx.listener(|this, click: &ClickEvent, window, cx| {
                if click.click_count() == 2 {
                    this.start_renaming(window, cx);
                }
            }))
            .child(SharedString::from(one.name.clone()))
            .test_support()
            .into_any_element()
    }

    /// Over the message box while subagents work: how many, which opens the
    /// panel at its list.
    pub(crate) fn render_chip(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let shown = self.shown.as_ref()?.read(cx);
        let at_work = shown.at_work;
        let these = shown.subagents.shown(at_work);
        let live: Vec<(State, SharedString)> = these
            .iter()
            .map(|one| (one.state(at_work), one.name.clone().into()))
            .filter(|(state, _)| matches!(state, State::Working | State::Waiting))
            .collect();
        let working = live.iter().filter(|(state, _)| *state == State::Working);
        let working = working.count();
        let said = subagents::at_work(working, live.len() - working)?;
        let names: Vec<&str> = live.iter().map(|(_, name)| &**name).collect();
        let names = SharedString::from(names.join("\n"));
        let theme = cx.theme();
        let chip = h_flex()
            .id("subagents-chip")
            .role(Role::Button)
            .aria_label(format!("{said}: {}", names.replace('\n', ", ")))
            .tab_index(0)
            .h(px(24.))
            .px(px(9.))
            .rounded(px(6.))
            .border_1()
            .border_color(transparent_black())
            .bg(theme.blue_light)
            .text_color(theme.blue)
            .text_size(px(13.))
            .cursor_pointer()
            .hover(|this| this.border_color(theme.blue.opacity(0.35)))
            .focus_visible(|this| this.border_color(theme.ring))
            .tooltip(move |window, cx| Tooltip::new(names.clone()).build(window, cx))
            .on_click(cx.listener(|this, _, window, cx| {
                this.preview = None;
                this.back(window, cx);
                this.open_panel(window, cx);
            }))
            .child(said)
            .test_support();
        Some(h_flex().child(chip).into_any_element())
    }

    /// The agent's plan while some of it is left, above the message box:
    /// the step at hand, opening to show every step.
    pub(crate) fn render_plan_line(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let steps = plan_left(self.shown.as_ref()?.read(cx).plan())?.to_vec();
        let done = steps
            .iter()
            .filter(|step| step.status == plan::Status::Completed);
        let done = done.count();
        let theme = cx.theme();
        let open = self.plan_open;
        let now = steps
            .iter()
            .find(|step| step.status == plan::Status::InProgress)
            .filter(|_| !open);
        let counted = format!("Plan, {done} of {} done", steps.len());
        let chevron = match open {
            true => IconName::ChevronDown,
            false => IconName::ChevronRight,
        };
        let head = h_flex()
            .id("plan")
            .role(Role::Button)
            .aria_label(counted.clone())
            .aria_expanded(open)
            .tab_index(0)
            .h(px(24.))
            .mx(px(-7.))
            .px(px(6.))
            .gap_2()
            .rounded(theme.radius)
            .text_size(theme::SMALL)
            .text_color(theme.muted_foreground)
            .cursor_pointer()
            .hover(|row| row.bg(theme.list_hover))
            .on_click(cx.listener(|this, _, _, cx| {
                this.plan_open = !this.plan_open;
                cx.notify();
            }))
            .child(theme::icon(Extra::ListTodo, cx))
            .child(div().flex_none().child(counted))
            .children(now.map(|step| {
                let step = visible(&step.step);
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(theme.foreground)
                    .child(step)
            }))
            .child(div().flex_1())
            .child(theme::icon(chevron, cx));
        let mark = |status| match status {
            plan::Status::Completed => theme::icon(IconName::CircleCheck, cx),
            plan::Status::InProgress => Icon::new(Extra::CircleDot)
                .xsmall()
                .text_color(theme.foreground),
            plan::Status::Pending => theme::icon(Extra::Circle, cx),
        };
        let steps = open.then(|| {
            v_flex()
                .pl(px(1.))
                .pb_1()
                .children(steps.iter().map(|step| {
                    let text = visible(&step.step);
                    h_flex()
                        .gap_2()
                        .items_start()
                        .py(px(2.))
                        .text_size(theme::SMALL)
                        .line_height(px(17.))
                        .text_color(match step.status {
                            plan::Status::InProgress => theme.foreground,
                            _ => theme.muted_foreground,
                        })
                        .child(div().flex_none().mt(px(2.)).child(mark(step.status)))
                        .child(div().min_w_0().child(text))
                }))
        });
        Some(v_flex().child(head).children(steps).into_any_element())
    }
}

/// What is over, in the list of all that is.
enum Over {
    Subagent(Subagent),
    Command(Ran, State),
    Plan(Vec<plan::Step>),
}

/// What stands at the end of the row of one that may be over: how long it
/// took, or that it did not end well.
struct Aside {
    words: SharedString,
    failed: bool,
}

impl Aside {
    fn plain(words: impl Into<SharedString>) -> Self {
        let words = words.into();
        Self {
            words,
            failed: false,
        }
    }

    fn of(state: &State, took: Option<i64>) -> Self {
        let took = || took.map(lasted).unwrap_or_default();
        match state {
            State::Working | State::Waiting | State::Done => Self::plain(took()),
            State::Failed(_) => Self {
                words: "Failed".into(),
                failed: true,
            },
            // Why is said where it is open.
            State::Ended(how) if &**how == "Ended" => Self::plain("Ended"),
            State::Ended(_) => Self::plain("Stopped"),
        }
    }
}

/// A row of one line that opens what it stands for, `spoken` aloud: what it
/// is, and `aside`, which turns into `stop` under the mouse.
fn over_row(
    id: SharedString,
    icon: Icon,
    name: Div,
    spoken: &str,
    aside: Aside,
    stop: Option<Button>,
    cx: &gpui_kit::App,
) -> Stateful<Div> {
    let theme = cx.theme();
    let label = format!("{spoken}, {}", aside.words);
    let color = match aside.failed {
        true => theme.danger,
        false => theme.muted_foreground,
    };
    let stops = stop.is_some();
    let words = div()
        .text_size(theme::SMALL)
        .text_color(color)
        .when(stops, |this| {
            this.group_hover("over", |this| this.invisible())
        })
        .child(aside.words);
    let stop = stop.map(|stop| {
        stop.absolute()
            .top(px(-3.))
            .right_0()
            .invisible()
            .group_hover("over", |this| this.visible())
    });
    h_flex()
        .id(id)
        .group("over")
        .role(Role::Button)
        .aria_label(label)
        .tab_index(0)
        .h(px(28.))
        .mx(px(-8.))
        .px(px(8.))
        .gap(px(10.))
        .rounded(theme.radius)
        .border_1()
        .border_color(transparent_black())
        .text_size(px(13.))
        .cursor_pointer()
        .hover(|this| this.bg(theme.list_hover))
        .focus_visible(|this| this.border_color(theme.ring))
        .child(
            div()
                .flex()
                .flex_none()
                .w(px(14.))
                .justify_center()
                .child(icon),
        )
        .child(div().flex_1().min_w_0().child(name))
        .child(
            div()
                .relative()
                .flex()
                .flex_none()
                .min_w(px(40.))
                .justify_end()
                .child(words)
                .children(stop),
        )
}

/// What the row of one being stopped says, between the click and its end.
fn stopping_told() -> subagents::Told {
    subagents::Told {
        words: "Stopping…".into(),
        code: None,
        failed: false,
    }
}

/// The plan, while some of it is left.
fn plan_left(steps: Option<&[plan::Step]>) -> Option<&[plan::Step]> {
    let steps = steps?;
    let left = steps
        .iter()
        .any(|step| step.status != plan::Status::Completed);
    left.then_some(steps)
}

/// A section of the panel, with a title and what it counts.
fn section(title: Option<&'static str>, aside: Option<AnyElement>, cx: &gpui_kit::App) -> Div {
    let theme = cx.theme();
    v_flex()
        .px(px(18.))
        .pt(px(12.))
        .pb(px(10.))
        .border_b_1()
        .border_color(theme.border)
        .children(title.map(|title| {
            h_flex()
                .h(px(24.))
                .mb(px(2.))
                .justify_between()
                .text_size(theme::SMALL)
                .text_color(theme.muted_foreground)
                .child(title)
                .children(aside)
        }))
}

/// A line of a section: an icon, and what it says.
fn item(
    icon: impl IntoElement,
    text: impl Into<SharedString>,
    cx: &gpui_kit::App,
) -> Stateful<Div> {
    let theme = cx.theme();
    let text: SharedString = text.into();
    h_flex()
        .id(SharedString::from(format!("item-{text}")))
        .h(px(27.))
        .mx(px(-8.))
        .px(px(8.))
        .gap(px(10.))
        .rounded(theme.radius)
        .text_size(px(13.))
        .text_color(theme.sidebar_foreground)
        .child(
            div()
                .flex()
                .flex_none()
                .w(px(14.))
                .justify_center()
                .child(icon),
        )
        .when(!text.is_empty(), |this| {
            this.child(div().flex_1().min_w_0().truncate().child(text))
        })
}

/// A subagent's steps as they went over time: grey, the one at work white
/// and those that failed a muted red, over a hairline. Kept as high when
/// there are none yet.
fn strip(marks: &[Mark], line: bool, cx: &gpui_kit::App) -> Div {
    let theme = cx.theme();
    let marks = marks.iter().map(|mark| {
        let color = match mark.how {
            Look::Over => theme.muted_foreground.opacity(0.5),
            Look::Now => theme.foreground,
            Look::Failed => theme.danger.opacity(0.55),
        };
        div()
            .absolute()
            .top(px(3.))
            .h(px(4.))
            .min_w(px(2.))
            .rounded(px(2.))
            .left(relative(mark.from))
            .w(relative(mark.width))
            .bg(color)
    });
    div()
        .relative()
        .w_full()
        .h(px(10.))
        .mt(px(2.))
        .when(line, |this| {
            this.child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px(4.5))
                    .h_px()
                    .bg(theme.border),
            )
        })
        .children(marks)
}

#[cfg(test)]
mod tests {
    use super::{Fit, Panel, WIDE, WIDTH, by_itself, fit, hides_sidebar};

    #[test]
    fn the_panel_is_as_it_was_left() {
        let home = tempfile::tempdir().unwrap();
        let read = |kept: &str| {
            std::fs::write(home.path().join("panel"), kept).unwrap();
            let panel = Panel::new(home.path());
            (panel.chosen, panel.widths)
        };
        assert_eq!(read(""), (None, [WIDTH, WIDE]));
        // As it was kept before there were terminals.
        assert_eq!(read("open 440"), (Some(true), [440., WIDE]));
        assert_eq!(read("closed 440 700"), (Some(false), [440., 700.]));
        // Too narrow, or no width at all.
        assert_eq!(read("unsaid 10 wide"), (None, [WIDTH, WIDE]));
        let mut panel = Panel::new(home.path());
        (panel.chosen, panel.widths) = (Some(true), [410.4, 720.]);
        panel.keep();
        let panel = Panel::new(home.path());
        assert_eq!((panel.chosen, panel.widths), (Some(true), [410., 720.]));
    }

    #[test]
    fn the_panel_takes_only_the_room_the_conversation_can_spare() {
        // Wide: all of it, and the conversation keeps its whole width.
        assert_eq!(fit(1440., 248., 400.), Fit::Beside(400.));
        assert!(by_itself(1440., 248., 400.));
        // As the window opens: beside it, but not by itself.
        assert_eq!(fit(1180., 248., 400.), Fit::Beside(400.));
        assert!(!by_itself(1180., 248., 400.));
        // Narrower than asked, down to its least.
        assert_eq!(fit(1100., 248., 440.), Fit::Beside(392.));
        // No room beside the sidebar: opening it hides that.
        assert_eq!(fit(1000., 248., 400.), Fit::Instead);
        assert!(hides_sidebar(1000., 400.));
        assert_eq!(fit(1000., 0., 400.), Fit::Beside(400.));
        assert!(!hides_sidebar(1180., 400.), "there is room");
        // The smallest window: it takes the conversation's place.
        assert_eq!(fit(720., 0., 400.), Fit::Instead);
        assert!(!hides_sidebar(720., 400.), "that would not make room");
    }
}
