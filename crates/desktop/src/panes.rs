//! Several runs on the screen at once, for those who like to have them side by
//! side as in a terminal: each in a pane of its own, with its name and how it
//! is, its conversation, and a line to write to it. One of them is in use: the
//! rest of the app calls that run shown, and the keys go to it. Off unless the
//! user turns it on in Settings.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui_kit::assets::IconName as Extra;
use gpui_kit::base::{ElementExt as _, TextSelection};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use serde::{Deserialize, Serialize};
use service::Status;

use crate::app::{App, PANE, at_work, find_mouse, lasted};
use crate::images::Given;
use crate::layout::{Layout, Line, Way};
use crate::manage::run_menu;
use crate::review::Review;
use crate::runs::{Listed, Place, RunId};
use crate::settings;
use crate::sidebar::{ago, copy_mark, now, signs, status_mark, status_words};
use crate::theme;
use crate::tool::{self, LANE};
use crate::transcript::Transcript;

gpui_kit::actions!([
    SplitRight, SplitDown, GoLeft, GoRight, GoUp, GoDown, NextPane, Zoom, ClosePane, NextAsking,
    ShowAll
]);

/// How long the runs that were on the screen have to be listed after the app
/// opens, before it goes on without those that are not.
const PATIENCE: Duration = Duration::from_secs(3);
/// How high the row with a pane's name is.
const HEAD: Pixels = px(32.);
/// How wide a pane is at least to say beside its name what its run changed.
const COUNTS: Pixels = px(340.);
/// How wide the window is at least for words on the buttons for panes beside
/// the name of a run.
const WORDS: Pixels = px(1000.);
/// How far from the sides of a pane all in it starts. Its name, what is said
/// in it and what is written to it then start in one line, after their signs.
pub const SIDE: Pixels = px(14.);
/// The round buttons beside what is written.
const DISC: Pixels = px(22.);
/// How far beside a line it can be taken hold of.
const HOLD: Pixels = px(3.);
/// How many runs a pane for a new one offers to show instead.
const FEW: usize = 6;
const NO_ROOM: &str = "There is no room for another pane. Make the window larger, or close one.";

/// Where tmux's keys work, if the user wants them: not in a terminal, where
/// they are for what runs in it, which can be tmux itself.
const CTRL_B: &str = "ctrl_b && !Terminal";

/// What the keys do, as Settings lists them: the app's own, and tmux's.
const KEYS: [(&str, &str, &str); 7] = [
    ("Split to the right", "⌘D", "⌃B %"),
    ("Split downwards", "⇧⌘D", "⌃B \""),
    ("Go to the pane beside it", "⌥⌘ arrows", "⌃B arrows"),
    ("Go to the next pane", "", "⌃B o"),
    ("Go to the next run that needs you", "⌘J", ""),
    ("Zoom in on the pane, or back", "⇧⌘⏎", "⌃B z"),
    ("Close the pane", "⌘W", "⌃B x"),
];

/// The panes, as the user left them.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Panes {
    /// Whether the user wants them, and tmux's keys for them.
    pub on: bool,
    pub ctrl_b: bool,
    pub layout: Layout,
    /// What was used of what they show, the last one last.
    used: Vec<Option<RunId>>,
    /// Whether the one in use has all the room for now.
    zoomed: bool,
    /// The runs in the other panes.
    #[serde(skip)]
    others: HashMap<RunId, Other>,
    /// Whether the last click only went to another pane.
    #[serde(skip)]
    picked: bool,
    /// How they were when the app was closed, until their runs are listed.
    #[serde(skip)]
    before: Option<Box<Panes>>,
    #[serde(skip)]
    file: PathBuf,
}

/// The run in a pane that is not in use, ready for when it is.
struct Other {
    shown: Entity<Transcript>,
    review: Entity<Review>,
    /// The messages that wait for its agent are drawn with the window.
    _changed: Subscription,
}

impl Other {
    fn new(shown: Entity<Transcript>, review: Entity<Review>, cx: &mut Context<App>) -> Self {
        let _changed = cx.observe(&shown, |_, _, cx| cx.notify());
        Self {
            shown,
            review,
            _changed,
        }
    }
}

impl Panes {
    /// As they were left in the app's folder `home`.
    pub fn new(home: &Path) -> Self {
        let file = home.join("panes.json");
        let kept = std::fs::read(&file).unwrap_or_default();
        let kept: Self = serde_json::from_slice(&kept).unwrap_or_default();
        let (on, ctrl_b) = (kept.on, kept.ctrl_b);
        let several = on && kept.layout.count() > 1;
        Self {
            on,
            ctrl_b,
            before: several.then(|| Box::new(kept)),
            file,
            ..Self::default()
        }
    }

    fn keep(&self) -> std::io::Result<()> {
        std::fs::write(&self.file, serde_json::to_vec(self)?)
    }

    /// Whether they are beside each other, rather than one or none.
    fn split(&self) -> bool {
        self.layout.count() > 1 && !self.zoomed
    }

    /// The conversations in the panes that are not in use.
    pub fn others(&self) -> impl Iterator<Item = &Entity<Transcript>> {
        self.others.values().map(|other| &other.shown)
    }

    /// Where to go from the pane of `run` when it is closed: to the one used
    /// before it.
    fn before(&self, run: &Option<RunId>) -> Option<Option<RunId>> {
        let other = |shown: &&Option<RunId>| *shown != run && self.layout.has(shown);
        let used = self.used.iter().rev().find(other);
        used.or_else(|| self.layout.runs().find(other)).cloned()
    }
}

/// The keys, which do something only while panes are on.
pub fn bind_keys(cx: &mut gpui_kit::App) {
    // Text fields have a use of their own for some of them.
    fn bind<A: Action + Clone>(place: &str, keys: &'static str, action: A) -> [KeyBinding; 2] {
        [place, &format!("{place} > Input")]
            .map(|place| KeyBinding::new(keys, action.clone(), Some(place)))
    }
    let tmux = [
        bind(CTRL_B, "ctrl-b %", SplitRight),
        bind(CTRL_B, "ctrl-b \"", SplitDown),
        bind(CTRL_B, "ctrl-b left", GoLeft),
        bind(CTRL_B, "ctrl-b right", GoRight),
        bind(CTRL_B, "ctrl-b up", GoUp),
        bind(CTRL_B, "ctrl-b down", GoDown),
        bind(CTRL_B, "ctrl-b o", NextPane),
        bind(CTRL_B, "ctrl-b z", Zoom),
        bind(CTRL_B, "ctrl-b x", ClosePane),
    ];
    // The last ones are those the app says.
    let own = [
        bind("Panes", "cmd-d", SplitRight),
        bind("Panes", "cmd-shift-d", SplitDown),
        bind("Panes", "cmd-alt-left", GoLeft),
        bind("Panes", "cmd-alt-right", GoRight),
        bind("Panes", "cmd-alt-up", GoUp),
        bind("Panes", "cmd-alt-down", GoDown),
        bind("Panes", "cmd-shift-enter", Zoom),
        bind("Panes", "cmd-w", ClosePane),
        bind("Panes", "cmd-j", NextAsking),
    ];
    cx.bind_keys(tmux.into_iter().chain(own).flatten());
}

/// What the menu bar has to do with panes, while they are on.
pub fn menu() -> [MenuItem; 13] {
    [
        MenuItem::separator(),
        MenuItem::action("Split Right", SplitRight),
        MenuItem::action("Split Down", SplitDown),
        MenuItem::action("Show All at Work", ShowAll),
        MenuItem::separator(),
        MenuItem::action("Go to the Next That Needs You", NextAsking),
        MenuItem::action("Go Left", GoLeft),
        MenuItem::action("Go Right", GoRight),
        MenuItem::action("Go Up", GoUp),
        MenuItem::action("Go Down", GoDown),
        MenuItem::separator(),
        MenuItem::action("Zoom In or Out", Zoom),
        MenuItem::action("Close Pane", ClosePane),
    ]
}

impl App {
    /// Whether several panes are drawn. A sign-in that goes on takes all the
    /// room, to say what to do.
    pub(crate) fn split(&self) -> bool {
        self.panes.split() && self.page.is_none() && !self.signing_in()
    }

    fn listed_run(&self, run: &Option<RunId>) -> Option<&Listed> {
        let run = run.as_ref()?;
        self.list.iter().find(|listed| listed.id == *run)
    }

    /// The room that all panes have together.
    fn room(&self, window: &Window) -> Size<Pixels> {
        let inside = self.inside(window).size;
        size(inside.width, inside.height - theme::BAR)
    }

    /// Whether the buttons for panes in the bar have words on them.
    fn wordy(&self, window: &Window) -> bool {
        self.split() || self.shown.is_none() || window.viewport_size().width >= WORDS
    }

    /// Turn panes and tmux's keys for them on or off, from now on. The run in
    /// use stays on the screen.
    fn switch_panes(&mut self, on: bool, ctrl_b: bool, cx: &mut Context<Self>) {
        self.panes.on = on;
        self.panes.ctrl_b = ctrl_b;
        self.panes.before = None;
        if !on {
            self.panes.layout = Layout::one(self.unsent.here());
        }
        self.fill_panes(cx);
        let kept = self.panes.keep().map_err(anyhow::Error::from);
        self.done(kept, cx);
        crate::menus(on, cx);
    }

    /// Have them in the menu bar if they are on, and wait for the runs that
    /// were in them when the app was closed.
    pub(crate) fn open_panes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        crate::menus(self.panes.on, cx);
        if self.panes.before.is_some() {
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(PATIENCE).await;
                this.update_in(cx, |this, window, cx| this.restore_panes(true, window, cx))
                    .ok();
            })
            .detach();
        }
    }

    /// Show the panes that were there when the app was closed, once all of
    /// their runs are listed, or `now` those that are. Not if the user has
    /// begun something else.
    pub(crate) fn restore_panes(&mut self, now: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(before) = self.panes.before.take() else {
            return;
        };
        let gone = before.layout.runs().filter(|run| run.is_some());
        let gone = gone.filter(|run| self.listed_run(run).is_none());
        let gone: Vec<Option<RunId>> = gone.cloned().collect();
        if !now && !gone.is_empty() {
            self.panes.before = Some(before);
            return;
        }
        let writing = !self.composer.read(cx).value().is_empty() || !self.attached.is_empty();
        if writing || self.page.is_some() || self.finder.is_some() {
            return;
        }
        let Panes {
            mut layout,
            used,
            zoomed,
            ..
        } = *before;
        gone.iter().for_each(|run| layout.close(run));
        if layout.count() < 2 {
            return;
        }
        let last = used.iter().rev().find(|run| layout.has(run));
        let last = last.or(layout.runs().next()).cloned().flatten();
        self.panes.layout = layout;
        self.panes.used = used;
        self.panes.zoomed = zoomed;
        self.show(last, window, cx);
    }

    /// Go from the pane of `left` to that of `run`, or have it show `run` if
    /// none does. Returns the conversation of `run` and what it changed, if
    /// it was on the screen already.
    pub(crate) fn turn_panes(
        &mut self,
        left: &Option<RunId>,
        run: &Option<RunId>,
        cx: &mut Context<Self>,
    ) -> Option<(Entity<Transcript>, Entity<Review>)> {
        let panes = &mut self.panes;
        panes.before = None;
        panes.layout.turn(left, run.clone());
        panes
            .used
            .retain(|used| used != run && panes.layout.has(used));
        panes.used.push(run.clone());
        let stays = panes.on && panes.layout.has(left);
        if let (Some(shown), Some(review)) = (self.shown.take(), self.review.take())
            && let Some(left) = left.as_ref().filter(|_| stays)
            && shown.read(cx).run == *left
        {
            let other = Other::new(shown, review, cx);
            self.panes.others.insert(left.clone(), other);
        }
        let ready = self.panes.others.remove(run.as_ref()?)?;
        Some((ready.shown, ready.review))
    }

    /// Have ready what each pane shows, and nothing else, now that there are
    /// others or another one is in use.
    pub(crate) fn fill_panes(&mut self, cx: &mut Context<Self>) {
        let here = self.unsent.here();
        let others = self.panes.layout.runs().filter(|run| **run != here);
        let others: Vec<RunId> = others.flatten().cloned().collect();
        self.panes.others.retain(|run, _| others.contains(run));
        for run in others {
            if !self.panes.others.contains_key(&run) {
                let shown = self.new_transcript(run.clone(), cx);
                let review = self.new_review(run.clone(), cx);
                let other = Other::new(shown, review, cx);
                self.panes.others.insert(run, other);
            }
        }
        self.panes.zoomed &= self.panes.layout.count() > 1;
        let split = self.panes.split();
        self.reviewing &= !split;
        self.note.take_if(|note| *note == NO_ROOM);
        if let Some(shown) = &self.shown {
            shown.update(cx, |shown, cx| shown.arrange(split, false, cx));
        }
        for shown in self.panes.others() {
            shown.update(cx, |shown, cx| shown.arrange(split, true, cx));
        }
        self.run_changed(cx);
        if self.panes.on {
            // Only how the window is arranged: if it is not kept, it opens
            // with one pane.
            let _ = self.panes.keep();
        }
        cx.notify();
    }

    /// What was shown of `from` and written to it is for `to`, which it
    /// became.
    pub(crate) fn follow(&mut self, from: Option<RunId>, to: RunId) {
        self.panes.layout.turn(&from, Some(to.clone()));
        for used in self.panes.used.iter_mut().filter(|used| **used == from) {
            *used = Some(to.clone());
        }
        if let Some(from) = &from {
            self.panes.others.remove(from);
        }
        self.unsent.follow(from, to);
    }

    /// See what the runs in the other panes changed, as `list` says that they
    /// are done.
    pub(crate) fn others_changed(&self, list: &[Listed], cx: &mut Context<Self>) {
        for (id, other) in &self.panes.others {
            let of = |run: &&Listed| run.id == *id;
            let was_working = self.list.iter().find(of).is_some_and(at_work);
            let run = list.iter().find(of);
            other.review.update(cx, |review, cx| {
                if let Some(run) = run {
                    review.title.clone_from(&run.title);
                }
                review.working = run.is_some_and(at_work);
                if was_working && !review.working {
                    review.read_again(cx);
                }
            });
        }
    }

    /// Have the times in the other panes go on. Returns whether there is one
    /// beside the name of any pane that does.
    pub(crate) fn others_tick(&self, cx: &mut Context<Self>) -> bool {
        if !self.split() {
            return false;
        }
        let working = |id: &RunId| self.list.iter().any(|run| run.id == *id && at_work(run));
        for (id, other) in &self.panes.others {
            if working(id) {
                other.shown.update(cx, |_, cx| cx.notify());
            }
        }
        self.panes.layout.runs().flatten().any(working)
    }

    /// Write a new run.
    pub(crate) fn new_run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_with_others(None, window, cx);
    }

    /// Show `run`, or the start of a new one. If there are several panes it
    /// gets one of its own, while there is room, and else that in use.
    fn show_with_others(
        &mut self,
        run: Option<RunId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.panes.layout.count() > 1 && !self.panes.layout.has(&run) {
            let room = self.room(window);
            self.panes.layout.add(run.clone(), room);
        }
        self.show(run, window, cx);
    }

    /// Show `run` in a pane beside what is on the screen.
    pub(crate) fn open_beside(&mut self, run: RunId, window: &mut Window, cx: &mut Context<Self>) {
        let (run, room) = (Some(run), self.room(window));
        if !self.panes.layout.has(&run) && !self.panes.layout.add(run.clone(), room) {
            return self.no_room(cx);
        }
        self.panes.zoomed = false;
        self.show(run, window, cx);
    }

    /// Have a pane for a new run to the right of the one in use, or under it.
    /// If there is one already, go there.
    fn split_pane(&mut self, way: Way, window: &mut Window, cx: &mut Context<Self>) {
        if !self.panes.layout.has(&None) {
            let (here, room) = (self.unsent.here(), self.room(window));
            let layout = &mut self.panes.layout;
            let fits = match way {
                Way::Right if layout.right(&here, None, room.width) => true,
                // Hiding the sidebar can make enough.
                Way::Right
                    if layout.right(&here, None, theme::inside(window, px(0.)).size.width) =>
                {
                    self.sidebar_hidden = true;
                    true
                }
                _ => layout.under(&here, None, room.height),
            };
            if !fits {
                return self.no_room(cx);
            }
            // It is likely for the folder of the run beside it, or for none
            // like that.
            let beside = self.shown_run(cx);
            let beside = beside.filter(|run| run.id.place == Place::Here);
            let folder = beside.map(|run| run.folder.clone());
            if let Some(folder) = folder
                && self.unsent.said(&None).is_empty()
            {
                self.place = Place::Here;
                self.for_project = None;
                self.set_folder(folder, cx);
            }
        }
        self.panes.zoomed = false;
        self.show(None, window, cx);
    }

    fn no_room(&mut self, cx: &mut Context<Self>) {
        self.note = Some(NO_ROOM.into());
        cx.notify();
    }

    /// The runs that work or wait for the user and are not on the screen,
    /// those that wait first.
    fn unseen(&self) -> Vec<RunId> {
        let runs = self.list.iter().filter(|run| at_work(run));
        let mut runs: Vec<&Listed> = runs.collect();
        runs.sort_by_key(|run| !run.asks);
        let runs = runs.into_iter().map(|run| Some(run.id.clone()));
        let unseen = runs.filter(|run| !self.panes.layout.has(run));
        unseen.flatten().collect()
    }

    /// Show each run at work in a pane, as far as there is room.
    fn show_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut unseen = self.unseen().into_iter();
        // The start of a new run gives way if nothing is written there.
        let blank = self.composer.read(cx).value().trim().is_empty() && self.attached.is_empty();
        if blank
            && self.panes.layout.count() == 1
            && self.shown.is_none()
            && let Some(first) = unseen.next()
        {
            self.turn_to(Some(first), window, cx);
        }
        let room = self.room(window);
        let layout = &mut self.panes.layout;
        let left = unseen.filter(|run| !layout.add(Some(run.clone()), room));
        self.note = match left.count() {
            0 => None,
            1 => Some("There is no room for 1 more run at work. It is in the list.".into()),
            left => {
                let why =
                    format!("There is no room for {left} more runs at work. They are in the list.");
                Some(why.into())
            }
        };
        self.page = None;
        self.finder = None;
        self.panes.zoomed = false;
        self.fill_panes(cx);
        self.focus_again(window, cx);
    }

    /// The runs that wait for the user, those on the screen first, in the
    /// order of their panes.
    fn asking(&self) -> Vec<Option<RunId>> {
        let layout = &self.panes.layout;
        let listed = self.list.iter().map(|run| Some(run.id.clone()));
        let unseen = listed.filter(|run| !layout.has(run));
        let runs = layout.runs().cloned().chain(unseen);
        runs.filter(|run| self.listed_run(run).is_some_and(|run| run.asks))
            .collect()
    }

    /// Go to the next run that waits for the user. From a page, that can be
    /// the one in use behind it.
    fn next_asking(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (asking, here) = (self.asking(), self.unsent.here());
        let at = asking.iter().position(|run| *run == here);
        let at = at.filter(|_| self.page.is_none());
        let next = at.map_or(0, |at| (at + 1) % asking.len());
        if let Some(run) = asking.into_iter().nth(next) {
            self.show_with_others(run, window, cx);
        }
    }

    fn go(&mut self, way: Way, window: &mut Window, cx: &mut Context<Self>) {
        let (here, room) = (self.unsent.here(), self.room(window));
        let there = self.panes.layout.toward(&here, way, &self.panes.used, room);
        if let Some(run) = there {
            self.show(run, window, cx);
        }
    }

    fn go_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = self.panes.layout.next(&self.unsent.here()).cloned();
        self.show(next.flatten(), window, cx);
    }

    /// Give the pane in use all the room, if it is beside others.
    pub(crate) fn zoom_in(&mut self, cx: &mut Context<Self>) {
        if self.panes.split() {
            self.panes.zoomed = true;
            self.fill_panes(cx);
        }
    }

    fn toggle_zoom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.panes.zoomed {
            true => {
                self.panes.zoomed = false;
                self.fill_panes(cx);
            }
            false => self.zoom_in(cx),
        }
        self.focus_again(window, cx);
    }

    /// Take the pane of `run` away. Its run goes on. The only pane is for a
    /// new run then.
    pub(crate) fn close_pane(
        &mut self,
        run: &Option<RunId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if *run != self.unsent.here() {
            self.panes.layout.close(run);
            return self.fill_panes(cx);
        }
        let before = self.panes.before(run).flatten();
        self.panes.layout.close(run);
        self.panes.zoomed = false;
        self.turn_to(before, window, cx);
    }

    /// Go to the pane of `run`, which was clicked.
    fn pick(&mut self, run: &Option<RunId>, window: &mut Window, cx: &mut Context<Self>) {
        if *run != self.unsent.here() {
            self.show(run.clone(), window, cx);
            self.panes.picked = true;
        } else {
            self.focus_again(window, cx);
        }
    }

    /// Have what is typed go to the run in use after a click in its
    /// conversation, unless that selected text to copy or went to a field.
    fn type_on(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut fields = window.context_stack().into_iter();
        let field = fields.any(|place| place.contains("Input"));
        if !field && !window.has_active_dialog(cx) && !TextSelection::has_selection(window, cx) {
            self.focus_again(window, cx);
        }
    }

    /// What the keys and the menu bar do with panes, wherever they can.
    pub(crate) fn pane_actions(&self, root: Div, cx: &mut Context<Self>) -> Div {
        if !self.panes.on {
            return root;
        }
        let several = self.page.is_none() && self.panes.layout.count() > 1;
        let here = self.unsent.here();
        let elsewhere = |run: &Option<RunId>| self.page.is_some() || *run != here;
        root.key_context(match self.panes.ctrl_b {
            true => "Panes ctrl_b",
            false => "Panes",
        })
        .on_action(cx.listener(|this, _: &SplitRight, window, cx| {
            this.split_pane(Way::Right, window, cx);
        }))
        .on_action(cx.listener(|this, _: &SplitDown, window, cx| {
            this.split_pane(Way::Down, window, cx);
        }))
        .when(!self.unseen().is_empty(), |root| {
            root.on_action(cx.listener(|this, _: &ShowAll, window, cx| this.show_all(window, cx)))
        })
        .when(self.asking().iter().any(elsewhere), |root| {
            root.on_action(cx.listener(|this, _: &NextAsking, window, cx| {
                this.next_asking(window, cx);
            }))
        })
        .when(several, |root| {
            root.on_action(cx.listener(|this, _: &GoLeft, window, cx| {
                this.go(Way::Left, window, cx);
            }))
            .on_action(cx.listener(|this, _: &GoRight, window, cx| {
                this.go(Way::Right, window, cx);
            }))
            .on_action(cx.listener(|this, _: &GoUp, window, cx| this.go(Way::Up, window, cx)))
            .on_action(cx.listener(|this, _: &GoDown, window, cx| {
                this.go(Way::Down, window, cx);
            }))
            .on_action(cx.listener(|this, _: &NextPane, window, cx| this.go_next(window, cx)))
            .on_action(cx.listener(|this, _: &Zoom, window, cx| this.toggle_zoom(window, cx)))
            .on_action(cx.listener(|this, _: &ClosePane, window, cx| {
                this.close_pane(&this.unsent.here(), window, cx);
                this.focus_again(window, cx);
            }))
        })
        .on_drag_move(
            cx.listener(|this, moved: &DragMoveEvent<Line>, window, cx| {
                let (line, room) = (*moved.drag(cx), this.room(window));
                let top = this.inside(window).origin + point(px(0.), theme::BAR);
                let at = moved.event.position - top;
                this.panes.layout.drag(line, at, room);
                cx.notify();
            }),
        )
        .on_drop(cx.listener(|this, _: &Line, _, cx| this.fill_panes(cx)))
    }
}

/// A box at `place` in what holds all of them.
fn placed(place: Bounds<Pixels>) -> Div {
    div()
        .absolute()
        .left(place.left())
        .top(place.top())
        .w(place.size.width)
        .h(place.size.height)
}

/// The start of the menu on a run in the list: a pane of its own.
pub fn beside_menu(menu: PopupMenu, app: &WeakEntity<App>, run: &RunId) -> PopupMenu {
    let (app, run) = (app.clone(), run.clone());
    let open = PopupMenuItem::new("Open beside").on_click(move |_, window, cx| {
        app.update(cx, |this, cx| this.open_beside(run.clone(), window, cx))
            .ok();
    });
    menu.item(open).separator()
}

/// What the pane of a run is called, or that for a new one.
fn title(run: Option<&Listed>) -> SharedString {
    run.map_or("New run".into(), |run| run.title.clone().into())
}

/// How the panes are drawn.
impl App {
    pub(crate) fn render_panes(
        &self,
        signed_in: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let room = self.room(window);
        let places = self.panes.layout.places(room);
        let lines = self.panes.layout.lines(room);
        let panes = places.iter().map(|(run, place)| {
            // Those at the lower corners of the sheet are as round there.
            let low = place.bottom() > room.height - px(1.);
            let round = |there: bool| match low && there {
                true => theme.radius_lg - px(1.),
                false => px(0.),
            };
            let corners = (
                round(place.left() < px(1.)),
                round(place.right() > room.width - px(1.)),
            );
            self.render_pane(run, *place, corners, signed_in, cx)
        });
        let panes: Vec<AnyElement> = panes.collect();
        let holds = lines.iter().enumerate().map(|(at, (line, place))| {
            let (beside, cursor) = match line {
                Line::Beside(_) => (point(HOLD, px(0.)), CursorStyle::ResizeColumn),
                Line::Under(..) => (point(px(0.), HOLD), CursorStyle::ResizeRow),
            };
            let hold = Bounds::from_corners(place.origin - beside, place.bottom_right() + beside);
            placed(hold)
                .id(("line", at))
                .cursor(cursor)
                .on_drag(*line, |_, _, _, cx| cx.new(|_| Empty))
        });
        div()
            .relative()
            .size_full()
            .overflow_hidden()
            .on_drag_move(find_mouse)
            .children(panes)
            .children(
                lines
                    .iter()
                    .map(|(_, place)| placed(*place).bg(theme.border)),
            )
            .children(holds)
            .into_any_element()
    }

    /// The pane of `run`. The one in use is on the sheet with its name lit,
    /// and the others are on the desk. `corners` is how round it is at its
    /// lower left and right.
    fn render_pane(
        &self,
        run: &Option<RunId>,
        place: Bounds<Pixels>,
        corners: (Pixels, Pixels),
        signed_in: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let here = *run == self.unsent.here();
        let listed = self.listed_run(run);
        let other = run.as_ref().and_then(|run| self.panes.others.get(run));
        let shown = match here {
            true => self.shown.as_ref(),
            false => other.map(|other| &other.shown),
        };
        let content = match shown.cloned() {
            // Drawn again only for what is new in it.
            Some(shown) if !here => {
                let full = StyleRefinement::default().size_full();
                shown.cached(full).into_any_element()
            }
            Some(shown) => shown.into_any_element(),
            None => self.render_new(here, cx),
        };
        let title = title(listed);
        let how = listed.and_then(status_words);
        let label = how.map_or(title.clone(), |how| format!("{title}, {how}").into());
        let id = match run {
            Some(run) => format!("pane-{}", run.id),
            None => "pane-new".into(),
        };
        let content = div()
            .id("content")
            .flex_1()
            .min_h_0()
            .when(here && run.is_some(), |this| {
                this.on_click(cx.listener(|this, _, window, cx| this.type_on(window, cx)))
            })
            .child(content);
        let queue = shown.and_then(|shown| self.render_queue(shown, cx));
        let notes = match here {
            true => self.render_notes(cx),
            false => Vec::new(),
        };
        let problem = here.then(|| self.render_error(cx)).flatten();
        let below = v_flex()
            // Too much of it loses its start, not the end being written.
            .min_h_0()
            .justify_end()
            .overflow_hidden()
            .children(problem.map(|problem| problem.px(SIDE)))
            .when(!notes.is_empty(), |this| {
                this.child(v_flex().px(SIDE).py_2().gap_2().children(notes))
            })
            .children(queue)
            .child(
                self.render_line(run, here, signed_in, cx)
                    .rounded_bl(corners.0)
                    .rounded_br(corners.1),
            );
        let body = v_flex()
            .id("body")
            .relative()
            .flex_1()
            .min_h_0()
            .child(content.contain_text_selection("text"))
            .child(below);
        let body = match here {
            true => body
                .group(PANE)
                .on_drop(cx.listener(|this, files: &ExternalPaths, _, cx| {
                    let files = files.paths().iter().cloned();
                    this.attach(files.map(Given::File).collect(), cx);
                }))
                .capture_any_mouse_down(cx.listener(|this, down: &MouseDownEvent, _, cx| {
                    // The rest of a double click that came here with the
                    // first must not press anything.
                    match this.panes.picked && down.click_count > 1 {
                        true => cx.stop_propagation(),
                        false => this.panes.picked = false,
                    }
                })),
            false => body.child(self.render_cover(run, &title, cx)),
        };
        placed(place)
            .id(SharedString::from(id))
            .role(Role::Group)
            .aria_label(label)
            .flex()
            .flex_col()
            .overflow_hidden()
            .rounded_bl(corners.0)
            .rounded_br(corners.1)
            .when(!here, |this| this.bg(cx.theme().sidebar))
            .child(self.render_head(run, here, place.size.width, cx))
            .child(body)
            .test_support()
            .into_any_element()
    }

    /// What lies over a pane that is not in use: a click on anything in it
    /// only goes there.
    fn render_cover(
        &self,
        run: &Option<RunId>,
        title: &SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (clicked, dropped) = (run.clone(), run.clone());
        div()
            .id("cover")
            .role(Role::Button)
            .aria_label(format!("Go to {title}"))
            .absolute()
            .inset_0()
            .block_mouse_except_scroll()
            .on_any_mouse_down(cx.listener(move |this, _, window, cx| {
                this.pick(&clicked, window, cx);
                cx.stop_propagation();
            }))
            // It is gone by then, but a screen reader presses only what has one.
            .on_click(|_, _, _| {})
            .on_drop(cx.listener(move |this, files: &ExternalPaths, window, cx| {
                this.show(dropped.clone(), window, cx);
                let files = files.paths().iter().cloned();
                this.attach(files.map(Given::File).collect(), cx);
            }))
            .test_support()
    }

    /// The name of a pane, with how its run is, what it changed and for how
    /// long it has worked, and what can be done with it. One that waits for
    /// the user while they are in another is seen from across the room.
    fn render_head(
        &self,
        run: &Option<RunId>,
        here: bool,
        wide: Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let listed = self.listed_run(run);
        let asks = listed.is_some_and(|run| run.asks);
        let moved = listed.is_some_and(|run| run.status == Status::Moved);
        let mark = listed.filter(|_| !moved);
        let mark = match mark.and_then(|run| status_mark(run, cx)) {
            None if run.is_none() => Some(theme::icon(Extra::SquarePen, cx).into_any_element()),
            mark => mark,
        };
        let left = listed.filter(|run| !run.commands.is_empty()).map(|run| {
            let words = SharedString::from(format!("Still running: {}", run.commands.join(" · ")));
            div()
                .id("left-running")
                .flex_none()
                .tooltip(move |window, cx| Tooltip::new(words.clone()).build(window, cx))
                .child(theme::icon(Extra::SquareTerminal, cx))
        });
        let review = match here {
            true => self.review.as_ref(),
            false => {
                let other = run.as_ref().and_then(|run| self.panes.others.get(run));
                other.map(|other| &other.review)
            }
        };
        let lines = review.and_then(|review| review.read(cx).lines());
        let lines = lines.filter(|lines| *lines != (0, 0) && wide >= COUNTS);
        let time = listed.map(|run| match run.status {
            Status::Moved => "moved".to_owned(),
            _ if at_work(run) => {
                let since = self.since.get(&run.id).copied().flatten();
                let since = since.map(|since| lasted(since.elapsed().as_millis() as i64));
                since.unwrap_or_default()
            }
            _ => ago(run.updated_at, now()),
        });
        let (picked, zoomed, closed) = (run.clone(), run.clone(), run.clone());
        let button = |id: &'static str, icon: Icon| {
            Button::new(id)
                .ghost()
                .xsmall()
                .size(px(22.))
                .icon(theme::icon(icon, cx))
        };
        let zoom = button("zoom", Icon::new(Extra::Maximize2))
            .accessibility_label("Zoom in on this pane")
            .tooltip_with_action("Zoom in", &Zoom, Some("Panes"))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.pick(&zoomed, window, cx);
                this.zoom_in(cx);
            }));
        let close = button("close", Icon::new(IconName::Close))
            .accessibility_label("Close this pane")
            .tooltip_with_action("Close; the run goes on", &ClosePane, Some("Panes"))
            .on_click(cx.listener(move |this, click: &ClickEvent, window, cx| {
                // Another one can be there by the second click of two.
                if click.click_count() == 1 {
                    this.close_pane(&closed, window, cx);
                    this.focus_again(window, cx);
                }
            }));
        // Seen from across the room.
        let time = time.map(|time| match asks {
            true => theme::chip("Needs you", theme.warning_foreground, cx)
                .bg(theme.warning)
                .font_medium(),
            false => theme::note(cx).flex_none().child(time),
        });
        let does = h_flex()
            .flex_none()
            // Their signs, and not their edges, end where all else does.
            .mr(px(-5.))
            // A click on these is not one on the name.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .when(wide >= COUNTS, |this| this.child(zoom))
            .child(close);
        let (app, managed) = (cx.entity().downgrade(), run.clone());
        let fixed = listed.is_some_and(|run| run.plain || run.coordinator);
        h_flex()
            .id("head")
            .flex_none()
            .w_full()
            .h(HEAD)
            .px(SIDE)
            .gap(px(8.))
            .map(|this| match (here, asks) {
                (true, _) => this.bg(theme.accent),
                (false, true) => this.bg(theme.warning.opacity(0.1)),
                (false, false) => this,
            })
            .text_sm()
            .text_color(match here || asks {
                true => theme.foreground,
                false => theme.sidebar_foreground,
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    this.pick(&picked, window, cx);
                    cx.stop_propagation();
                }),
            )
            .on_click(cx.listener(|this, click: &ClickEvent, _, cx| {
                if click.click_count() == 2 {
                    this.zoom_in(cx);
                }
            }))
            .child(tool::mark(mark.unwrap_or_else(|| Empty.into_any_element())))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .map(|this| match here {
                        true => this.font_semibold(),
                        false => this.font_medium(),
                    })
                    .child(title(listed)),
            )
            .when(
                run.as_ref().is_some_and(|run| run.place == Place::Cloud),
                |this| this.child(settings::cloud_mark(cx)),
            )
            .when(listed.is_some_and(|run| run.worktree.is_some()), |this| {
                this.child(copy_mark(cx))
            })
            .children(left)
            .child(div().flex_1())
            .children(lines.map(|(added, removed)| tool::counts(added, removed, cx)))
            .children(time)
            .child(does)
            .context_menu(move |menu, _, _| {
                let to = |act: fn(&mut App, &Option<RunId>, &mut Window, &mut Context<App>)| {
                    let (app, run) = (app.clone(), managed.clone());
                    move |_: &ClickEvent, window: &mut Window, cx: &mut gpui_kit::App| {
                        app.update(cx, |this, cx| act(this, &run, window, cx)).ok();
                    }
                };
                let menu = menu
                    .item(
                        PopupMenuItem::new("Zoom").on_click(to(|this, run, window, cx| {
                            this.pick(run, window, cx);
                            this.zoom_in(cx);
                        })),
                    )
                    .item(PopupMenuItem::new("Close the pane").on_click(to(App::close_pane)));
                match &managed {
                    Some(run) => run_menu(menu.separator(), &app, run, fixed),
                    None => menu,
                }
            })
            .into_any_element()
    }

    /// What is in a pane for a new run: where that is to work, and the runs
    /// that can be shown there instead.
    fn render_new(&self, here: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let now = now();
        let unseen = |run: &&Listed| !self.panes.layout.has(&Some(run.id.clone()));
        let runs = self.list.iter().filter(unseen).take(FEW).map(|run| {
            let id = run.id.clone();
            h_flex()
                .id(SharedString::from(format!("show-{}", run.id.id)))
                .role(Role::Button)
                .aria_label(format!("Show {} here", run.title))
                .when(here, |this| this.tab_index(0))
                .w_full()
                .h(px(28.))
                .px(px(7.))
                .gap(px(8.))
                .rounded(theme.radius)
                .border_1()
                .border_color(transparent_black())
                .text_sm()
                .text_color(theme.sidebar_foreground)
                .hover(|this| this.bg(theme.list_hover).text_color(theme.foreground))
                .focus_visible(|this| this.border_color(theme.ring))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.show(Some(id.clone()), window, cx);
                }))
                .child(div().flex_1().min_w_0().truncate().child(run.title.clone()))
                .child(signs(run, now, cx))
                .test_support()
        });
        let runs: Vec<_> = runs.collect();
        // What it uses is chosen beside the message box, which others have.
        let model = here.then(|| [self.render_model(cx), self.render_effort(cx)]);
        div()
            .id("new")
            .size_full()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .w_full()
                    .px(SIDE - px(8.))
                    .py(px(16.))
                    .gap(px(4.))
                    .child(
                        div()
                            .px(px(8.))
                            .pb(px(4.))
                            .text_size(px(15.))
                            .line_height(px(22.))
                            .font_semibold()
                            .child("What should get done?"),
                    )
                    .child(self.render_where(cx))
                    .child(
                        h_flex()
                            .min_h(px(24.))
                            .children(model.into_iter().flatten().flatten()),
                    )
                    .when(!runs.is_empty(), |this| {
                        let or = theme::label("Or show one here", cx);
                        this.child(or.px(px(8.)).pt(px(12.)).pb(px(2.)))
                            .children(runs)
                    }),
            )
            .into_any_element()
    }

    /// The end of the pane of `run`: a line to write to it. If it is not in
    /// use, that has what waits there to be sent.
    fn render_line(
        &self,
        run: &Option<RunId>,
        here: bool,
        signed_in: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = cx.theme().clone();
        let listed = self.listed_run(run);
        let line = v_flex()
            .flex_none()
            .w_full()
            .min_h(px(36.))
            .justify_center()
            .border_t_1()
            .border_color(theme.border)
            .when(here, |this| this.bg(theme.group_box));
        let note = |words: &'static str| {
            h_flex()
                .px(SIDE)
                .gap_3()
                .child(theme::note(cx).flex_1().min_w_0().child(words))
        };
        if let Some(run) = listed.filter(|run| run.status == Status::Moved) {
            return line.child(note(match run.id.place {
                Place::Here => "This run goes on in the cloud.",
                Place::Cloud => "This run goes on on this Mac.",
            }));
        }
        if here && !signed_in {
            let sign_in = Button::new("sign-in-here")
                .outline()
                .xsmall()
                .label("Sign in")
                .on_click(cx.listener(|this, _, _, cx| this.zoom_in(cx)));
            let why = match run {
                Some(_) => "Sign in to go on with this run.",
                None => "Sign in to start.",
            };
            return line.child(note(why).child(sign_in));
        }
        let working = listed.is_some_and(at_work);
        let (field, buttons) = match here {
            true => {
                let stop = working.then(|| self.stop_button(DISC, cx).xsmall());
                let send = self.send_button(DISC, cx).xsmall();
                let buttons = h_flex();
                #[cfg(target_os = "macos")]
                let buttons = buttons.children(self.share_button(true, cx));
                (self.render_field(cx), buttons.children(stop).child(send))
            }
            false => {
                let draft = self.unsent.said(run);
                let (color, words) = match (draft.trim().is_empty(), run) {
                    (false, _) => (theme.sidebar_foreground, draft),
                    (true, Some(_)) => (theme.muted_foreground, "Send a message".into()),
                    (true, None) => (theme.muted_foreground, "Describe a task".into()),
                };
                // Set as the field does it, so that nothing moves in a click.
                let field = div()
                    .px(px(10.))
                    .py(px(8.))
                    .text_sm()
                    .line_height(rems(1.25))
                    .text_color(color)
                    .line_clamp(10)
                    .child(words);
                let room = |_| div().size(DISC);
                (
                    field,
                    h_flex().children((0..1 + usize::from(working)).map(room)),
                )
            }
        };
        let attached = here.then(|| self.render_attached(cx)).flatten();
        #[cfg(target_os = "macos")]
        let line = line.children(here.then(|| self.share_options(cx)).flatten());
        line.when(here, |this| {
            this.group_drag_over::<ExternalPaths>(PANE, |this| this.bg(theme.accent))
        })
        .when(here && listed.is_some_and(|r| r.coordinator), |line| {
            line.child(h_flex().pl(SIDE).children(self.render_model(cx)))
        })
        // In line with the text under them.
        .children(attached.map(|images| images.pl(SIDE + LANE).pt(px(8.))))
        .child(
            h_flex()
                .w_full()
                .pl(SIDE)
                .pr(px(8.))
                .items_end()
                .child(
                    div()
                        .flex_none()
                        .self_start()
                        // The field keeps its text this far from its own edge.
                        .w(LANE - px(10.))
                        .pt(px(8.))
                        .text_sm()
                        .line_height(rems(1.25))
                        .text_color(match here {
                            true => theme.foreground,
                            false => theme.muted_foreground,
                        })
                        .child("›"),
                )
                .child(div().flex_1().min_w_0().child(field))
                .child(buttons.flex_none().h(px(34.)).gap(px(6.))),
        )
    }

    /// The start of the bar over several panes: how many runs are at work,
    /// and how many of them need the user. Over one of them alone, the way
    /// back to all.
    pub(crate) fn render_panes_start(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if self.split() {
            let working = self.list.iter().filter(|run| at_work(run) && !run.asks);
            let working = match working.count() {
                0 => "Nothing at work".to_owned(),
                count => format!("{count} at work"),
            };
            let working = theme::note(cx).text_size(px(13.)).child(working);
            let start = h_flex().flex_none().gap_2().child(working);
            return Some(start.children(self.render_asking(window, cx)));
        }
        let several = self.panes.layout.count();
        if several < 2 || self.page.is_some() {
            return None;
        }
        let (wordy, words) = (self.wordy(window), format!("Back to {several} panes"));
        let back = Button::new("back-to-panes")
            .ghost()
            .small()
            .icon(theme::icon(Extra::Minimize2, cx))
            .accessibility_label(words.clone())
            .when(wordy, |button| button.label(words))
            .text_color(cx.theme().muted_foreground)
            .tooltip_with_action("Back to all panes", &Zoom, Some("Panes"))
            .on_click(cx.listener(|this, _, window, cx| this.toggle_zoom(window, cx)));
        // Its sign is in line with what the bar starts with otherwise.
        let before = match (self.sidebar_hidden, wordy) {
            (true, _) => px(0.),
            (false, true) => px(-8.),
            (false, false) => px(-5.),
        };
        Some(h_flex().flex_none().ml(before).child(back))
    }

    /// The end of the bar while panes are on: ways to more of them. It is
    /// `short` beside the name of a run, where it also says if others need
    /// the user.
    pub(crate) fn render_panes_end(
        &self,
        short: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if !self.panes.on || self.page.is_some() {
            return None;
        }
        let asking = (!self.split()).then(|| self.render_asking(window, cx));
        let all = (!self.unseen().is_empty()).then(|| {
            let what = "Show all at work";
            Button::new("show-all")
                .ghost()
                .small()
                .icon(theme::icon(Extra::LayoutGrid, cx).small())
                .accessibility_label(what)
                .map(|button| match short {
                    true => button.tooltip(what),
                    false => button
                        .label(what)
                        .text_color(cx.theme().muted_foreground)
                        .tooltip("Give each run at work a pane"),
                })
                .on_click(cx.listener(|this, _, window, cx| this.show_all(window, cx)))
        });
        let split = Button::new("split")
            .ghost()
            .small()
            .icon(theme::icon(Extra::Columns2, cx).small())
            .accessibility_label("Split to the right")
            .tooltip_with_action("Split to the right", &SplitRight, Some("Panes"))
            .on_click(cx.listener(|this, _, window, cx| this.split_pane(Way::Right, window, cx)));
        let end = h_flex().flex_none().gap_1().children(asking.flatten());
        Some(end.children(all).child(split))
    }

    /// How many runs wait for the user, which goes to the next of them. Over
    /// a run alone, those beside it.
    fn render_asking(&self, window: &Window, cx: &mut Context<Self>) -> Option<Button> {
        let (split, here) = (self.split(), self.unsent.here());
        let asking = self.asking();
        let count = asking.iter().filter(|run| split || **run != here).count();
        let words = match count {
            0 => return None,
            1 => "1 needs you".to_owned(),
            count => format!("{count} need you"),
        };
        let wordy = self.wordy(window);
        let theme = cx.theme();
        let key = Kbd::binding_for_action(&NextAsking, Some("Panes"), window).filter(|_| wordy);
        let key = key.map(|key| theme::note(cx).child(key.appearance(false)));
        Some(
            Button::new("needs-you")
                .ghost()
                .small()
                .accessibility_label(words.clone())
                .tooltip_with_action(
                    "Go to the next run that waits for you",
                    &NextAsking,
                    Some("Panes"),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .text_size(px(13.))
                        .text_color(theme.warning)
                        .child(theme::dot(theme.warning))
                        .child(match wordy {
                            true => words,
                            false => count.to_string(),
                        })
                        .children(key),
                )
                .on_click(cx.listener(|this, _, window, cx| this.next_asking(window, cx))),
        )
    }

    /// What the Settings window has on panes: whether the user wants them,
    /// and their keys.
    pub(crate) fn render_panes_settings(&self, cx: &mut Context<Self>) -> Div {
        let (on, ctrl_b) = (self.panes.on, self.panes.ctrl_b);
        let row = |name: &'static str, about: &'static str, switch: Switch| {
            settings::row()
                .gap(px(16.))
                .child(settings::words(name, about, cx))
                .child(switch.small().accessibility_label(name))
        };
        let wanted = row(
            "Show runs side by side",
            "Split the window with ⌘D, or with the button at its top right. Each pane has the \
             conversation of a run and a line to write to it. Closing one never stops its run.",
            Switch::new("panes-on")
                .checked(on)
                .on_click(cx.listener(|this, on: &bool, _, cx| {
                    this.switch_panes(*on, this.panes.ctrl_b, cx);
                })),
        );
        let tmux = row(
            "Use the keys of tmux too",
            "Press ⌃B and then one more key. ⌃B no longer moves the cursor back while you write. \
             In a terminal it still goes to the shell, so tmux itself works there.",
            Switch::new("panes-ctrl-b")
                .checked(ctrl_b)
                .on_click(cx.listener(|this, ctrl_b: &bool, _, cx| {
                    this.switch_panes(true, *ctrl_b, cx);
                })),
        );
        let keys = KEYS
            .into_iter()
            .filter(|(_, own, _)| ctrl_b || !own.is_empty());
        let keys = keys.map(|(what, own, tmux)| {
            // One after the other, in tmux's.
            let keys = |keys: &[&'static str]| {
                let keys = keys.iter().filter(|key| !key.is_empty());
                let keys = keys.map(|key| Kbd::label(*key).outline().text_size(theme::SMALL));
                h_flex()
                    .flex_none()
                    .w(px(92.))
                    .justify_end()
                    .gap(px(4.))
                    .children(keys)
            };
            let tmux: Vec<&str> = tmux.split(' ').collect();
            h_flex()
                .min_h(px(36.))
                .gap(px(12.))
                .px(px(14.))
                .text_sm()
                .child(div().flex_1().min_w_0().child(what))
                .child(keys(&[own]))
                .when(ctrl_b, |this| this.child(keys(&tmux)))
        });
        let mouse = "⌘-click a run in the list to open it beside the others. Drag the line \
                     between two panes to make one larger, and double-click the name of one to \
                     zoom in on it.";
        settings::pane(
            "Panes",
            "See several runs at once, and go from one to the other with a click or a key.",
            None,
            cx,
        )
        .child(settings::rows(
            [wanted].into_iter().chain(on.then_some(tmux)),
            cx,
        ))
        .when(on, |this| {
            this.child(
                v_flex()
                    .gap(px(8.))
                    .child(theme::label("Keys", cx))
                    .child(settings::rows(keys, cx)),
            )
            .child(theme::note(cx).line_height(px(17.)).child(mouse))
        })
    }
}
