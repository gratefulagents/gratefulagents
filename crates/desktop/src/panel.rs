//! The panel at the right of a run: where the run stands, without reading its
//! conversation. It is a column of short sections, what the user looks for
//! first at the top, each there only while it has something to say. Or it has
//! one of the run's subagents or commands, opened from there or from the
//! conversation, or a [page](crate::preview) its agent made. What is over stays
//! with them until the user's next message, and from then on in one row near
//! the end, which opens to show each. The panel is there or it is not: it never
//! lies over the conversation, and it remembers being closed and how wide it
//! was made. A run's [terminals](crate::terminal) are tabs of it.

use std::path::{Path, PathBuf};

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{self, Input, InputEvent, InputState, Textarea};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::component::{Disableable as _, Selectable as _, StyledExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::plan;
use runner_core::tools::visible;

use crate::app::{App, Back, TogglePanel, folder_name, lasted};
use crate::commands::{self, Output, Ran, how};
use crate::folders::folder_icon;
use crate::preview::{Page, Preview};
use crate::review::{self, FILE};
use crate::runs::{Listed, Place, RunId};
use crate::subagents::{self, State, Subagent, Told};
use crate::transcript::Transcript;
use crate::usage::tokens;
use crate::{pulls, settings, theme, tool};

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
/// How many of the files that changed are listed before they are looked at.
const FILES: usize = 8;
/// How many of those that are over the panel lists at most, the last ones.
const FINISHED_MOST: usize = 100;
/// The column of marks that every row starts with, and the room between that
/// and the words.
const MARK: Pixels = px(14.);
const GAP: Pixels = px(10.);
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

/// Where the panel goes if it and the conversation have `room` together, when
/// it is to be `width` wide: narrower if that leaves the conversation its
/// least, down to its own least.
pub fn fit(room: f32, width: f32) -> Fit {
    let room = room - CHAT;
    match room >= LEAST {
        true => Fit::Beside(width.min(room)),
        false => Fit::Instead,
    }
}

/// Whether opening the panel hides the sidebar: when there is too little
/// `room` for it beside the conversation, but enough `without`.
fn hides_sidebar(room: f32, without: f32, width: f32) -> bool {
    fit(room, width) == Fit::Instead && fit(without, width) != Fit::Instead
}

/// Whether it opens by itself until the user says: only where the
/// conversation keeps all its width beside it, so nothing moves.
fn by_itself(room: f32, width: f32) -> bool {
    room - width >= f32::from(theme::COLUMN)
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
        let room = self.inside(window).size.width.into();
        let (now, turn) = (crate::sidebar::now(), shown.subagents.turn());
        let live = shown.pulls.told.shown().next().is_some()
            || !shown.subagents.shown(shown.at_work).is_empty()
            || plan_left(shown.plan()).is_some()
            || !run.commands.is_empty()
            || !shown.subagents.finished(shown.at_work).is_empty()
            || !shown.commands.shown(&shown.left, turn, now).is_empty()
            || !shown.commands.finished(&shown.left, turn, now).is_empty();
        let width = self.panel.widths[self.width_at(cx)];
        let wanted = self.panel.chosen.unwrap_or(live && by_itself(room, width));
        let wanted = wanted || self.shown_terminal(cx).is_some() || self.preview.is_some();
        wanted.then(|| fit(room, width))
    }

    /// Whether the panel tells how the run goes now, which a terminal in it
    /// or a page does not.
    pub(crate) fn panel_tells(&self, cx: &gpui_kit::App) -> bool {
        self.panel_shown && self.shown_terminal(cx).is_none() && self.preview.is_none()
    }

    /// Whether it shows its sections, rather than what was opened from them.
    pub(crate) fn panel_lists(&self, cx: &gpui_kit::App) -> bool {
        self.panel_tells(cx) && self.opened.is_none() && self.output.is_none()
    }

    /// Which of its widths the panel has now: the same one for all tabs, which
    /// stay under the mouse so.
    fn width_at(&self, cx: &gpui_kit::App) -> usize {
        usize::from(self.terminals(cx).is_some() || self.preview.is_some())
    }

    /// The inside of the sheet, which has the room the sidebar leaves.
    pub(crate) fn inside(&self, window: &Window) -> Bounds<Pixels> {
        let sidebar = match self.sidebar_hidden {
            true => px(0.),
            false => theme::SIDEBAR,
        };
        theme::inside(window, sidebar)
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

    /// Hide it if it is in the place of what the user wants to see, as in a
    /// small window. Says whether it was.
    pub(crate) fn uncover(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let covered = self.panel_fit(window, cx) == Some(Fit::Instead);
        if covered {
            self.toggle_panel(window, cx);
        }
        covered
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
        let room = |sidebar| theme::inside(window, sidebar).size.width.into();
        let width = self.panel.widths[self.width_at(cx)];
        if !self.sidebar_hidden && hides_sidebar(room(theme::SIDEBAR), room(px(0.)), width) {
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
        let room = self.inside(window).size.width.into();
        let free = self.page.is_none()
            && !self.split()
            && fit(room, self.panel.widths[1]) != Fit::Instead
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
            .map(|this| match fit {
                Fit::Beside(width) => this
                    .flex_none()
                    .w(px(width))
                    .border_l_1()
                    .border_color(theme.border),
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
                let inside = this.inside(window);
                let most = f32::from(inside.size.width) - CHAT;
                let width = f32::from(inside.right() - moved.event.position.x);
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
            .px_6()
            .pt(px(10.))
            .pb(px(24.))
            .gap(px(22.))
            .children(self.render_plan_section(cx))
            .children(self.render_helpers(run, cx))
            .children(self.render_commands(cx))
            .children(self.render_changed(run, cx))
            .children(self.render_pulls(cx))
            .children(self.render_finished(cx))
            .child(self.render_environment(run, cx))
            .into_any_element()
    }

    /// Where the run works.
    fn render_environment(&self, run: &Listed, cx: &mut Context<Self>) -> Div {
        let (place, icon) = match run.id.place {
            Place::Here => ("This Mac", settings::here_icon()),
            Place::Cloud => ("Cloud", settings::cloud_icon()),
        };
        let section = section("Where it works", None, cx);
        if let Some(project) = self.projects.conversation(run) {
            return section.child(item(icon, place, cx).mt(px(2.))).child(item(
                Icon::new(IconName::Folder),
                project,
                cx,
            ));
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
        let sign = match run.plain {
            true => folder_icon(None),
            false => Icon::new(IconName::Folder),
        };
        section
            .child(item(icon, place, cx).mt(px(2.)))
            .child(item(sign, folder, cx))
            .children(branch.map(|branch| item(Icon::new(Extra::GitBranch), branch, cx)))
    }

    /// What the run changed: how much, where that stands, and each file.
    fn render_changed(&self, run: &Listed, cx: &mut Context<Self>) -> Option<Div> {
        if run.plain || run.coordinator {
            return None;
        }
        let review = self.review.as_ref()?.read(cx);
        let (count, lines) = (review.files().len(), review.lines());
        let words: SharedString = match &review.read {
            None => "Looking at what changed…".into(),
            Some(Err(_)) => "What changed could not be read".into(),
            Some(Ok(_)) if count == 0 && review.working => "Nothing changed yet".into(),
            Some(Ok(_)) if count == 0 => "Nothing changed".into(),
            Some(Ok(_)) => review::how_many(count).into(),
        };
        let told = review.stands().filter(|_| count > 0);
        let label = match &told {
            Some(told) => format!("{words}. {told}").into(),
            None => words.clone(),
        };
        let reviewing = self.reviewing;
        let more = (!reviewing && count > FILES + 1).then_some(count);
        let files = (count > 1 || reviewing && count > 0).then(|| {
            let most = match more {
                Some(_) => FILES,
                None => usize::MAX,
            };
            let files = review.render_files(reviewing, most, cx);
            // They stand under how many they are, and go along with the lines.
            files
                .ml(MARK + GAP - px(8.))
                .mr(px(-8.))
                .when(reviewing, |this| {
                    this.max_h(FILE * 12.5)
                        .overflow_y_scroll()
                        .track_scroll(&review.scroll)
                })
        });
        let counts = lines.map(|(added, removed)| tool::counts(added, removed, cx));
        let theme = cx.theme();
        let all =
            row("panel-changes", label, cx)
                .aria_selected(reviewing)
                .on_click(cx.listener(|this, _, window, cx| this.toggle_review(window, cx)))
                .child(lane(theme::icon(Extra::FileDiff, cx)))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().truncate().child(words))
                        .children(told.map(|told| {
                            theme::note(cx).line_height(px(18.)).truncate().child(told)
                        })),
                )
                .child(
                    theme::icon(IconName::ChevronRight, cx)
                        .flex_none()
                        .mt(px(4.)),
                )
                .test_support();
        let more = more.map(|count| {
            div()
                .id("panel-all-files")
                .role(Role::Button)
                .tab_index(0)
                .ml(MARK + GAP - px(8.))
                .mr(px(-8.))
                .h(FILE)
                .px(px(7.))
                .flex()
                .items_center()
                .rounded(theme.radius)
                .border_1()
                .border_color(transparent_black())
                .text_size(theme::SMALL)
                .text_color(theme.muted_foreground)
                .hover(|this| this.bg(theme.list_hover))
                .focus_visible(|this| this.border_color(theme.ring))
                .on_click(cx.listener(|this, _, window, cx| this.toggle_review(window, cx)))
                .child(format!("Show all {count} files"))
        });
        let counts = counts.map(IntoElement::into_any_element);
        Some(
            section("Changes", counts, cx)
                .child(all)
                .children(files)
                .children(more),
        )
    }

    /// The pull requests of the run: that of its branch, and those its agents
    /// opened. One that is both is there once.
    fn render_pulls(&self, cx: &gpui_kit::App) -> Option<Div> {
        let pulls = &self.shown.as_ref()?.read(cx).pulls;
        let created: Vec<_> = pulls.told.shown().collect();
        let own = self.review.as_ref().and_then(|one| one.read(cx).pull());
        let is_own = |one: &pulls::Created| {
            let own = own.as_ref();
            own.filter(|(repo, pulled)| one.is(repo, pulled.pull.number))
                .map(|(_, pulled)| *pulled)
        };
        let mut rows = Vec::new();
        if let Some((repo, pulled)) = &own
            && !created.iter().any(|one| is_own(one).is_some())
        {
            let (number, title) = (pulled.pull.number, &pulled.pull.title);
            rows.push(pulls::row(repo, number, title, Some(pulled), cx));
        }
        for one in created {
            let details = pulls.details(one).or(is_own(one));
            rows.push(pulls::row(&one.repo, one.number, &one.title, details, cx));
        }
        let (title, count) = match rows.len() {
            0 => return None,
            1 => ("Pull request", None),
            many => ("Pull requests", Some(many.to_string().into_any_element())),
        };
        Some(section(title, count, cx).child(pulls::card(rows, cx)))
    }

    fn render_plan_section(&self, cx: &mut Context<Self>) -> Option<Div> {
        let steps = self.shown.as_ref()?.read(cx).plan_now()?;
        let counted = format!("{} of {}", done(steps), steps.len());
        let counted = Some(counted.into_any_element());
        Some(section("Plan", counted, cx).child(way(steps, cx).pt(px(5.))))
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
        Some(section("Subagents", Some(aside.into_any_element()), cx).children(rows))
    }

    /// One row for many subagents that stand alike, which opens to show each.
    fn render_folded(
        &self,
        key: &'static str,
        state: State,
        said: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        row(key, format!("{said}, show each"), cx)
            .text_color(cx.theme().muted_foreground)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.unfolded.insert(key);
                cx.notify();
            }))
            .child(lane(subagents::glyph(&state, cx)))
            .child(div().flex_1().min_w_0().truncate().child(said))
            .child(theme::icon(chevron(false), cx).flex_none().mt(px(4.)))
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

    /// One subagent: what it is called, and under that what it does now or
    /// came to, and for how long. Every row has as many lines, whatever it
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
        let stop = (live && !stopping).then(|| self.render_stop(&one.call, &one.name, false, cx));
        let name = div().child(SharedString::from(one.name.clone()));
        let model = model.map(|(line, _)| line);
        let call = one.call.clone();
        let id = SharedString::from(format!("subagent-{}", one.call));
        let row = row(id, label, cx)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_subagent(call.clone(), window, cx);
            }))
            .child(lane(subagents::glyph(&state, cx)))
            .child(lines((name, live), stop, &told, model, took, cx))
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
    /// is called `name`. It says so in a word where that is `open`.
    fn render_stop(&self, call: &str, name: &str, open: bool, cx: &mut Context<Self>) -> Button {
        let call = call.to_owned();
        let square = div()
            .flex_none()
            .size(px(8.))
            .rounded(px(2.))
            .bg(cx.theme().muted_foreground);
        let stop = Button::new(SharedString::from(format!("stop-{call}")))
            .xsmall()
            .accessibility_label(format!("Stop {name}"))
            .tooltip("Stop it alone; the others go on")
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.stop_one(call.clone(), cx);
            }));
        match open {
            true => stop.outline().label("Stop"),
            false => stop.ghost().compact().child(square),
        }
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
                .mr(px(-5.))
                .label("Stop all")
                .accessibility_label("Stop all commands that are still running")
                .on_click(cx.listener(|this, _, _, cx| this.stop_commands(cx)))
        });
        let counted = (running > 0).then(|| format!("{running} running"));
        let aside = h_flex().gap(px(6.)).children(counted).children(stop);
        let rows = these
            .iter()
            .map(|(ran, state)| self.render_command_row(ran, state, now, cx));
        let rows: Vec<AnyElement> = rows.collect();
        Some(section("Commands", Some(aside.into_any_element()), cx).children(rows))
    }

    /// One command: what it does or runs, and under that how it stands and for
    /// how long it ran.
    fn render_command_row(
        &self,
        ran: &Ran,
        state: &State,
        now: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let live = *state == State::Working;
        let stopping = live && self.stopping.contains(&ran.call);
        let told = match stopping {
            true => stopping_told(),
            false => commands::told(ran, state),
        };
        let took = ran.took(state, now).map(lasted);
        let mut label = format!("{}, {}", ran.called(), told.plain());
        if let Some(took) = &took {
            label.push_str(&format!(", {took}"));
        }
        let stop =
            (live && !stopping).then(|| self.render_stop(&ran.call, ran.called(), false, cx));
        let name = match &ran.name {
            Some(name) => div().child(SharedString::from(name.clone())),
            None => theme::mono(cx).child(SharedString::from(ran.line.clone())),
        };
        let call = ran.call.clone();
        let id = SharedString::from(format!("command-{}", ran.call));
        row(id, label, cx)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_command(call.clone(), window, cx);
            }))
            .child(lane(sign(state, cx)))
            .child(lines((name, live), stop, &told, None, took, cx))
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
        let head = h_flex()
            .id(FINISHED)
            .role(Role::Button)
            .aria_label(format!("Finished, {count}"))
            .aria_expanded(open)
            .tab_index(0)
            .h(px(24.))
            .mx(px(-8.))
            .px(px(7.))
            .gap(px(6.))
            .rounded(theme.radius)
            .border_1()
            .border_color(transparent_black())
            .hover(|this| this.bg(theme.list_hover))
            .focus_visible(|this| this.border_color(theme.ring))
            .on_click(cx.listener(|this, _, _, cx| {
                if !this.unfolded.remove(FINISHED) {
                    this.unfolded.insert(FINISHED);
                }
                cx.notify();
            }))
            .child(theme::label("Finished", cx))
            .child(theme::icon(chevron(open), cx))
            .child(div().flex_1())
            .child(theme::note(cx).child(count.to_string()))
            .test_support();
        let rows: Vec<AnyElement> = these
            .into_iter()
            .map(|(_, one)| match one {
                Over::Plan(steps) => self.render_finished_plan(&steps, cx),
                Over::Command(ran, state) => {
                    let line = theme::mono(cx)
                        .min_w_0()
                        .truncate()
                        .text_color(cx.theme().muted_foreground)
                        .child(SharedString::from(ran.line.clone()));
                    let called = ran.name.clone().map(SharedString::from).map(|name| {
                        let name = div().flex_none().max_w(relative(0.6)).child(name);
                        name.truncate()
                    });
                    let name = h_flex().gap(px(8.)).children(called).child(line);
                    let words = ended(&state, ran.took(&state, now));
                    let call = ran.call.clone();
                    let id = SharedString::from(format!("command-{}", ran.call));
                    over_row(id, Extra::SquareTerminal, name, ran.called(), words, cx)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_command(call.clone(), window, cx);
                        }))
                        .test_support()
                        .into_any_element()
                }
                Over::Subagent(one) => {
                    let name = div().truncate().child(SharedString::from(one.name.clone()));
                    let words = ended(&one.state(at_work), one.took(now, at_work));
                    let call = one.call.clone();
                    let id = SharedString::from(format!("subagent-{}", one.call));
                    over_row(id, Extra::Bot, name, &one.name, words, cx)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_subagent(call.clone(), window, cx);
                        }))
                        .test_support()
                        .into_any_element()
                }
            })
            .collect();
        let older = (older > 0).then(|| {
            let note = theme::note(cx).pl(MARK + GAP).py_1();
            note.child(format!("And {older} older ones"))
        });
        Some(v_flex().child(head).children(rows).children(older))
    }

    /// A plan that is done, which opens to show its steps.
    fn render_finished_plan(&self, steps: &[plan::Step], cx: &mut Context<Self>) -> AnyElement {
        let open = self.unfolded.contains(PLAN);
        let name = h_flex()
            .gap(px(6.))
            .child("Plan")
            .child(theme::icon(chevron(open), cx));
        let counted = (format!("{0} of {0}", steps.len()).into(), false);
        let row = over_row(PLAN.into(), Extra::ListTodo, name, "Plan", counted, cx)
            .aria_expanded(open)
            .on_click(cx.listener(|this, _, _, cx| {
                if !this.unfolded.remove(PLAN) {
                    this.unfolded.insert(PLAN);
                }
                cx.notify();
            }))
            .test_support();
        let steps = open.then(|| way(steps, cx).pl(MARK + GAP).pt(px(2.)).pb(px(6.)));
        v_flex().child(row).children(steps).into_any_element()
    }

    /// What one command is and printed, under what it is called and how it
    /// stands.
    fn render_output(&self, output: &Entity<Output>, cx: &mut Context<Self>) -> AnyElement {
        let now = crate::sidebar::now();
        let found = self.shown.as_ref().and_then(|shown| {
            let (ran, state) = shown.read(cx).command(&output.read(cx).call)?;
            Some((ran.clone(), state))
        });
        let header = found.map(|(ran, state)| {
            let live = state == State::Working;
            let stopping = live && self.stopping.contains(&ran.call);
            let told = match stopping {
                true => stopping_told(),
                false => how(&state),
            };
            let stop =
                (live && !stopping).then(|| self.render_stop(&ran.call, ran.called(), true, cx));
            let took = ran.took(&state, now).map(lasted);
            let name = ran.name.clone().unwrap_or("Command".into());
            let name = SharedString::from(name);
            let name = div().truncate().font_semibold().child(name);
            let sign = sign(&state, cx);
            self.render_opened_top(name.into_any_element(), stop, sign, &told, took, cx)
        });
        v_flex()
            .size_full()
            .children(header)
            .child(output.clone())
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
            .h(px(44.))
            .px_6()
            .gap(GAP)
            .border_b_1()
            .border_color(theme.border)
            .text_sm()
            .child(lane(theme::icon(Extra::AppWindow, cx)))
            .child(div().min_w_0().truncate().font_semibold().child(title))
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
                    .mr(px(-4.))
                    .gap(px(2.))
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
            .icon(theme::icon(IconName::ChevronLeft, cx))
            .accessibility_label("Back to the panel")
            .tooltip_with_action("Back to the panel", &Back, None)
            .on_click(cx.listener(|this, _, window, cx| this.back(window, cx)))
    }

    /// The top of what is open in the panel: the way back and its `name`, and
    /// under that how it stands and for how long.
    fn render_opened_top(
        &self,
        name: AnyElement,
        stop: Option<Button>,
        sign: AnyElement,
        told: &Told,
        took: Option<String>,
        cx: &mut Context<Self>,
    ) -> Div {
        v_flex()
            .flex_none()
            .px_6()
            .pt(px(10.))
            .pb(px(12.))
            .text_sm()
            .child(
                h_flex()
                    .h(px(24.))
                    .gap(GAP)
                    .child(lane(self.render_back(cx)))
                    .child(div().flex_1().min_w_0().child(name))
                    .children(stop),
            )
            .child(
                h_flex()
                    .h(px(20.))
                    .gap(GAP)
                    .text_size(theme::SMALL)
                    .child(lane(sign))
                    .child(subagents::told(told, cx).flex_1())
                    .children(took.map(|took| theme::note(cx).flex_none().child(took))),
            )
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
            let stop =
                (live && !stopping).then(|| self.render_stop(&one.call, &one.name, true, cx));
            let name = self.render_name(&one, cx);
            let model = self
                .shown_run(cx)
                .and_then(|run| self.helper_model(run, &one, true, cx));
            let took = one.took(crate::sidebar::now(), at_work).map(lasted);
            // What it used so far, beside what it works with.
            let steps = match one.steps() {
                0 => None,
                1 => Some("1 step".to_owned()),
                steps => Some(format!("{steps} steps")),
            };
            let read = (one.tokens > 0).then(|| format!("{} tokens", tokens(one.tokens)));
            let used: Vec<String> = [steps, read].into_iter().flatten().collect();
            let used = (!used.is_empty()).then(|| used.join(" · "));
            let apart = (model.is_some() && used.is_some()).then_some("·");
            let more = (model.is_some() || used.is_some()).then(|| {
                theme::note(cx)
                    .flex()
                    .items_center()
                    .h(px(18.))
                    .pl(MARK + GAP)
                    .gap_1()
                    .children(model.map(|(line, spoken)| {
                        line.id("subagent-model")
                            .role(Role::Label)
                            .aria_value(spoken)
                    }))
                    .children(apart)
                    .children(used.map(|used| div().flex_none().child(used)))
            });
            let sign = subagents::glyph(&state, cx);
            self.render_opened_top(name, stop, sign, &told, took, cx)
                .children(more)
                .border_b_1()
                .border_color(cx.theme().border)
        });
        let name = self.opened_subagent(cx).map(|one| one.name.clone());
        let empty = self.subagent_box.read(cx).value().trim().is_empty();
        let blocked = self.message_blocked(cx);
        let theme = cx.theme();
        let send = Button::new("send-to-subagent")
            .primary()
            .xsmall()
            .icon(IconName::ArrowUp)
            .accessibility_label(match &name {
                Some(name) => format!("Send to {name}"),
                None => "Send".into(),
            })
            .tooltip("Send (Return)")
            .disabled(empty || blocked.is_some())
            .on_click(cx.listener(|this, _, window, cx| this.message_subagent(window, cx)));
        let write = div()
            .id("subagent-box")
            .relative()
            .child(
                Textarea::new(&self.subagent_box)
                    .aria_label("Message this subagent")
                    .pr(px(28.))
                    .rounded(theme.radius_lg)
                    .bg(theme.popover),
            )
            .child(div().absolute().bottom(px(8.)).right(px(8.)).child(send));
        v_flex()
            .size_full()
            .children(header)
            .child(div().flex_1().min_h_0().child(opened.clone()))
            .child(
                v_flex()
                    .flex_none()
                    .px_6()
                    .pt(px(8.))
                    .pb(px(16.))
                    .gap(px(6.))
                    .children(blocked.map(|why| theme::note(cx).child(why)))
                    .child(write),
            )
            .into_any_element()
    }

    /// The name of the subagent open, which a double click or, with the keys
    /// on it, Return renames in its place: then Return keeps the new name, and
    /// Esc keeps the old one.
    fn render_name(&self, one: &Subagent, cx: &mut Context<Self>) -> AnyElement {
        if let Some((_, field, _)) = self
            .renaming
            .as_ref()
            .filter(|(call, ..)| *call == one.call)
        {
            return div()
                .capture_action(cx.listener(|this, _: &input::Escape, window, cx| {
                    this.renaming = None;
                    this.panel_focus.focus(window, cx);
                    cx.stop_propagation();
                    cx.notify();
                }))
                .child(Input::new(field).xsmall().aria_label("Name"))
                .into_any_element();
        }
        let theme = cx.theme();
        div()
            .id("subagent-name")
            .role(Role::Button)
            .aria_label(format!("Rename {}", one.name))
            .tab_index(0)
            .mx(px(-4.))
            .px(px(3.))
            .rounded(theme.radius)
            .border_1()
            .border_color(transparent_black())
            .focus_visible(|this| this.border_color(theme.ring))
            .truncate()
            .font_semibold()
            .cursor_text()
            .tooltip(|window, cx| Tooltip::new("Double-click to rename").build(window, cx))
            .on_click(cx.listener(|this, click: &ClickEvent, window, cx| {
                if click.click_count() == 2 || matches!(click, ClickEvent::Keyboard(_)) {
                    this.start_renaming(window, cx);
                }
            }))
            .child(SharedString::from(one.name.clone()))
            .test_support()
            .into_any_element()
    }

    /// Over the message box while subagents work: how many, which opens the
    /// panel at its list, unless that is there. It is at the end of the plan's
    /// line if there is one.
    pub(crate) fn render_chip(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let planned = plan_left(self.shown.as_ref()?.read(cx).plan()).is_some();
        if self.panel_lists(cx) || planned && !self.panel_tells(cx) {
            return None;
        }
        let chip = self.render_at_work(cx)?;
        Some(h_flex().child(chip).into_any_element())
    }

    fn render_at_work(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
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
            .flex_none()
            .h(px(24.))
            .px(px(8.))
            .rounded(theme.radius)
            .border_1()
            .border_color(transparent_black())
            .bg(theme.blue_light)
            .text_color(theme.blue)
            .text_size(theme::SMALL)
            .font_medium()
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
        Some(chip.into_any_element())
    }

    /// The agent's plan while some of it is left, above the message box:
    /// the step at hand, opening to show every step.
    pub(crate) fn render_plan_line(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let steps = plan_left(self.shown.as_ref()?.read(cx).plan())?.to_vec();
        let open = self.plan_open;
        let mut each = steps.iter();
        let now = each.find(|step| step.status == plan::Status::InProgress);
        let now = now.map(|step| visible(&step.step));
        let counted = format!("Plan, {} of {} done", done(&steps), steps.len());
        let label = match &now {
            Some(now) => format!("{counted}. Now: {now}"),
            None => counted.clone(),
        };
        let working = self.render_at_work(cx);
        let theme = cx.theme();
        let head = h_flex()
            .id("plan")
            .role(Role::Button)
            .aria_label(label)
            .aria_expanded(open)
            .tab_index(0)
            .min_w_0()
            .h(px(24.))
            .ml(px(-7.))
            .px(px(6.))
            .gap(px(8.))
            .rounded(theme.radius)
            .border_1()
            .border_color(transparent_black())
            .text_size(theme::SMALL)
            .text_color(theme.muted_foreground)
            .hover(|this| this.bg(theme.list_hover))
            .focus_visible(|this| this.border_color(theme.ring))
            .on_click(cx.listener(|this, _, _, cx| {
                this.plan_open = !this.plan_open;
                cx.notify();
            }))
            .child(theme::icon(Extra::ListTodo, cx).flex_none())
            .child(div().flex_none().child(counted))
            .children(now.filter(|_| !open).map(|now| {
                let now = div().min_w_0().truncate().child(now);
                now.text_color(theme.foreground)
            }))
            .child(theme::icon(chevron(open), cx).flex_none())
            .test_support();
        let line = h_flex().gap(px(12.)).justify_between().child(head);
        let steps = open.then(|| {
            let all = div().id("plan-steps").px(px(12.)).py(px(10.));
            let all = all.max_h(px(220.)).overflow_y_scroll();
            theme::card(cx).child(all.child(way(&steps, cx)))
        });
        let plan = v_flex().gap(px(6.)).child(line.children(working));
        Some(plan.children(steps).into_any_element())
    }
}

/// What is over, in the list of all that is.
enum Over {
    Subagent(Subagent),
    Command(Ran, State),
    Plan(Vec<plan::Step>),
}

/// What stands at the end of the row of one that is over, and whether that is
/// bad: how long it took, or that it did not end by itself.
fn ended(state: &State, took: Option<i64>) -> (SharedString, bool) {
    match state {
        State::Working | State::Waiting | State::Done => {
            (took.map(lasted).unwrap_or_default().into(), false)
        }
        State::Failed(_) => ("Failed".into(), true),
        // Why is said where it is open.
        State::Ended(how) if &**how == "Ended" => ("Ended".into(), false),
        State::Ended(_) => ("Stopped".into(), false),
    }
}

/// A row of one line for what is over, `spoken` aloud: what it is, and how
/// that [`ended`].
fn over_row(
    id: SharedString,
    icon: Extra,
    name: Div,
    spoken: &str,
    (words, bad): (SharedString, bool),
    cx: &gpui_kit::App,
) -> Stateful<Div> {
    let theme = cx.theme();
    let color = match bad {
        true => theme.danger,
        false => theme.muted_foreground,
    };
    let end = div().flex_none().text_size(theme::SMALL).text_color(color);
    row(id, format!("{spoken}, {words}"), cx)
        .child(lane(theme::icon(icon, cx)))
        .child(div().flex_1().min_w_0().child(name))
        .child(end.child(words))
}

/// What the row of one being stopped says, between the click and its end.
fn stopping_told() -> Told {
    Told {
        words: "Stopping…".into(),
        code: None,
        failed: false,
    }
}

/// The sign of how a command stands. One left running is on, which is no work
/// to wait for.
fn sign(state: &State, cx: &gpui_kit::App) -> AnyElement {
    match state {
        State::Working => theme::dot(cx.theme().foreground).into_any_element(),
        state => subagents::glyph(state, cx),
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

/// How many of `steps` are done.
fn done(steps: &[plan::Step]) -> usize {
    let done = |step: &&plan::Step| step.status == plan::Status::Completed;
    steps.iter().filter(done).count()
}

/// The steps of a plan, one under the other on a line, which is brighter as
/// far as they are done.
fn way(steps: &[plan::Step], cx: &gpui_kit::App) -> Div {
    let theme = cx.theme();
    let (ink, quiet) = (theme.foreground, theme.muted_foreground);
    let last = steps.len().saturating_sub(1);
    let rows = steps.iter().enumerate().map(|(at, step)| {
        let (mark, color, on) = match step.status {
            plan::Status::Completed => {
                let mark = theme::icon(IconName::Check, cx);
                (mark, quiet, quiet.opacity(0.5))
            }
            plan::Status::InProgress => {
                let mark = theme::icon(Extra::CircleDot, cx);
                (mark.text_color(ink), ink, theme.border)
            }
            plan::Status::Pending => (theme::icon(Extra::Circle, cx), quiet, theme.border),
        };
        let line = (at < last).then(|| {
            div()
                .absolute()
                .left(MARK / 2. - px(0.5))
                .top(px(18.))
                .bottom(px(-2.))
                .w_px()
                .bg(on)
        });
        div()
            .relative()
            .flex()
            .items_start()
            .gap(GAP)
            .when(at < last, |this| this.pb(px(6.)))
            .text_color(color)
            .children(line)
            .child(lane(mark))
            .child(div().flex_1().min_w_0().child(visible(&step.step)))
    });
    v_flex().text_sm().line_height(px(20.)).children(rows)
}

/// A section of the panel: what it is called, and at the right what it counts.
fn section(title: &'static str, aside: Option<AnyElement>, cx: &gpui_kit::App) -> Div {
    v_flex().child(
        h_flex()
            .h(px(24.))
            .mb(px(2.))
            .gap(px(12.))
            .justify_between()
            .child(theme::label(title, cx))
            .children(aside.map(|aside| theme::note(cx).flex_none().child(aside))),
    )
}

/// A line of a section that only tells: an icon, and what it says.
fn item(icon: impl Into<Icon>, text: impl Into<SharedString>, cx: &gpui_kit::App) -> Div {
    h_flex()
        .h(px(26.))
        .gap(GAP)
        .text_sm()
        .text_color(cx.theme().sidebar_foreground)
        .child(lane(theme::icon(icon, cx)))
        .child(div().flex_1().min_w_0().truncate().child(text.into()))
}

/// A row that opens what it stands for, `label` saying it aloud.
fn row(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    cx: &gpui_kit::App,
) -> Stateful<Div> {
    let theme = cx.theme();
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label.into())
        .tab_index(0)
        .flex()
        .items_start()
        .mx(px(-8.))
        .px(px(7.))
        .py(px(4.))
        .gap(GAP)
        .rounded(theme.radius)
        .border_1()
        .border_color(transparent_black())
        .text_sm()
        .line_height(px(20.))
        .text_color(theme.sidebar_foreground)
        .hover(|this| this.bg(theme.list_hover))
        .focus_visible(|this| this.border_color(theme.ring))
}

/// Where the mark of a row is: in the middle of its first line.
fn lane(mark: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .w(MARK)
        .h(px(20.))
        .child(mark)
}

/// What a row says of one that works, or did since the last message: what it
/// is called, brighter while it is `live`, with `stop` as long as it can be
/// stopped alone. Under that is how it stands, with which model if that is
/// worth saying, and for how long.
fn lines(
    (name, live): (Div, bool),
    stop: Option<Button>,
    told: &Told,
    model: Option<Div>,
    took: Option<String>,
    cx: &gpui_kit::App,
) -> Div {
    let took = took.map(|took| div().flex_none().min_w(px(36.)).text_right().child(took));
    v_flex()
        .flex_1()
        .min_w_0()
        .child(
            h_flex()
                .h(px(20.))
                .gap(px(8.))
                .when(live, |this| this.text_color(cx.theme().foreground))
                .child(name.flex_1().min_w_0().truncate())
                .children(stop.map(|stop| div().flex_none().mr(px(-5.)).child(stop))),
        )
        .child(
            theme::note(cx)
                .flex()
                .items_center()
                .h(px(18.))
                .line_height(px(18.))
                .gap(px(8.))
                .child(subagents::told(told, cx).flex_1())
                .children(model.map(|model| model.flex_none().max_w(relative(0.45))))
                .children(took),
        )
}

/// The sign that something opens in its place, and whether it is.
pub(crate) fn chevron(open: bool) -> IconName {
    match open {
        true => IconName::ChevronDown,
        false => IconName::ChevronRight,
    }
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
        assert_eq!(fit(1182., 400.), Fit::Beside(400.));
        assert!(by_itself(1182., 400.));
        // As the window opens: beside it, but not by itself.
        assert_eq!(fit(922., 400.), Fit::Beside(400.));
        assert!(!by_itself(922., 400.));
        // Narrower than asked, down to its least.
        assert_eq!(fit(842., 440.), Fit::Beside(382.));
        // No room beside the sidebar: opening it hides that.
        assert_eq!(fit(742., 400.), Fit::Instead);
        assert_eq!(fit(982., 400.), Fit::Beside(400.));
        assert!(hides_sidebar(742., 982., 400.));
        assert!(!hides_sidebar(922., 1162., 400.), "there is room");
        // The smallest window: it takes the conversation's place.
        assert_eq!(fit(702., 400.), Fit::Instead);
        let hides = hides_sidebar(462., 702., 400.);
        assert!(!hides, "that would not make room");
    }
}
