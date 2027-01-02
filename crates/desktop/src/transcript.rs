//! One run's conversation. What the user and the agent said is easy to read,
//! and what the agent did in between takes as little room as it can.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::time::Duration;

use anyhow::{Context as _, Result};
use gpui_kit::assets::IconName as Extra;
use gpui_kit::base::ElementExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::component::message_scroller::{MessageScroller, MessageScrollerState};
use gpui_kit::component::text::{TextView, TextViewState, TextViewStyle};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::commands::STOPPED_BY_USER;
use runner_core::event::{self, Answer, Event, Image, Live, Outcome, Place, Sender, Usage};
use runner_core::mcp::Status;
use runner_core::model::is_web;
use runner_core::picture::Picture;
use runner_core::plan;
use runner_core::project;
use runner_core::words::{self, folds, heading};
use service::Update;

use crate::commands::{Commands, Ran};
use crate::images::{self, Small};
use crate::panes;
use crate::preview::Page;
use crate::pulls::Pulls;
use crate::question::{self, Question};
use crate::runs::{RunId, Runs};
use crate::setup::{self, Fields};
use crate::subagents::{self, State, Subagents};
use crate::theme::{self, Spinner};
use crate::tool::{self, LANE, Tool, Turn, mark, marked};

/// What the line of subagents asked for in a row is called, before the call
/// of the first.
const ASKED: &str = "asked ";

/// How long a conversation may take to appear before that is said.
const SLOW: Duration = Duration::from_millis(400);

/// The room before a message that sets off some work: one scrolls by them.
const BEFORE: Pixels = px(24.);

pub struct Transcript {
    pub run: RunId,
    /// The subagent whose conversation this is, rather than the run's.
    pub of: Option<Of>,
    runs: Runs,
    /// Where the run works, as shown.
    pub place: SharedString,
    /// Whether that is no folder or repository of the user's, so nothing can be
    /// allowed there for good.
    pub plain: bool,
    /// Whether what it says can be kept as a decision of a project.
    pub in_project: bool,
    /// The number of the last event shown.
    pub(crate) after: i64,
    /// Whether all that was saved before it was opened has come, so that what
    /// comes now is new.
    caught_up: bool,
    /// Whether it takes long to appear.
    loading: bool,
    rows: Vec<Row>,
    /// Whether the last row is a reply still being written.
    live: bool,
    /// The row of the thinking before the reply, while it is written.
    thinking: Option<usize>,
    /// The tokens of all the run's model calls so far.
    pub spent: Usage,
    /// How many tokens the conversation was at its last model call.
    pub context: Option<u64>,
    /// The messages the agent has not read.
    waiting: Vec<SharedString>,
    /// Whether the user wants those read now, and where their list is
    /// scrolled to.
    hurried: bool,
    pub queue: ScrollHandle,
    /// Whether the agent is in the middle of its turn, and reads them after
    /// its step. Else it is about to, and they are the last rows already:
    /// this many.
    in_turn: bool,
    sent: usize,
    /// The rows that are summed up in one line, unless it is opened.
    folds: Vec<Range<usize>>,
    /// What the user opened, by the ids of the calls.
    open: HashSet<String>,
    /// The images drawn so far, by their ids.
    images: HashMap<String, Small>,
    scroller: Entity<MessageScrollerState>,
    /// Whether a question is shown from its start, rather than the latest.
    at_question: bool,
    /// Whether it is in a pane beside others, and whether the user is in
    /// another one: a click there only goes to it, so a question does not
    /// offer its answers yet.
    in_pane: bool,
    aside: bool,
    /// How much room its rows had when it was last drawn.
    room: Size<Pixels>,
    /// The rows of each turn undone that can still be redone, the last last.
    undone: Vec<Vec<Row>>,
    /// Whether the run's agent is at work, when nothing can be undone.
    pub working: bool,
    /// Whether the run is at work or asking: if not, what it started and
    /// did not finish never will be.
    pub at_work: bool,
    /// Its subagents, as its events tell.
    pub subagents: Subagents,
    /// Pull requests opened by any of the run's agents, across turns.
    pub pulls: Pulls,
    /// The commands its agents left running, as its events tell, and those of
    /// them that run now, each in a line, as the list of runs has them.
    pub commands: Commands,
    pub left: Vec<String>,
    /// What the other runs are called that a project's conversation asks
    /// about, by their ids.
    pub titles: HashMap<String, SharedString>,
    /// Whether the agent's turn is over, and nothing but subagents saved
    /// since.
    rested: bool,
    /// The agent's plan, as it last set it, in which of the run's turns, and
    /// when.
    plan: Option<Vec<plan::Step>>,
    plan_turn: usize,
    plan_at: Option<i64>,
    /// The run's events so far, without what only shows them, for what
    /// undoing leaves.
    events: Kept,
    _updates: Task<()>,
}

/// The subagent whose conversation is shown, by the call that started it,
/// and whether it rests.
pub struct Of {
    pub call: String,
    over: bool,
}

impl Of {
    /// What of `event`, saved in the run, is the subagent's own, and who put
    /// it there.
    fn theirs(&mut self, event: Event) -> Option<(Event, Sender)> {
        match event {
            Event::Subagent {
                call_id,
                event,
                from,
            } if call_id == self.call => {
                self.over = matches!(*event, Event::Finished { .. });
                Some((*event, from))
            }
            _ => None,
        }
    }
}

enum Row {
    /// What the user said, with the number of its event, or 0 until it has one.
    User(SharedString, Vec<Image>, i64),
    /// In a subagent's conversation, what the agent it works for asked of it.
    Task(SharedString),
    /// What the user wrote to the run, passed on to a subagent.
    Wrote(SharedString),
    Reply(Entity<TextViewState>, SharedString),
    /// The model's summary of its thinking before a reply.
    Thought(String),
    Tool(Box<Tool>),
    /// Something about the conversation itself, with its sign.
    Notice(Extra, &'static str),
    /// The project coordinator, and not the user, wrote what comes next.
    Coordinator,
    /// The plan's limit was reached, until then.
    PlanLimit(i64),
    /// How a turn ended, when it was not simply done.
    Ended(Outcome),
    /// The turns from here on were undone.
    Undone,
    /// The run moved to another place, leaving these behind.
    Moved(Place, Vec<String>),
}

/// A run's events as far as undoing them needs, each in its place: without
/// the text and output that only show them, which the rows have.
#[derive(Default)]
struct Kept(Vec<Event>);

impl Kept {
    /// Note `event`, and say what the plan is now if undoing or redoing
    /// changed it: that of the events left, if they have one.
    fn saved(&mut self, event: &Event) -> Option<Option<Vec<plan::Step>>> {
        self.0.push(match event {
            Event::Assistant { calls, .. } => Event::Assistant {
                text: String::new(),
                calls: calls
                    .iter()
                    .filter(|call| plan::of(call).is_some())
                    .cloned()
                    .collect(),
                usage: Usage::default(),
                compacted: false,
                paused: false,
                native: serde_json::Value::Null,
            },
            Event::User { .. } => Event::user(""),
            Event::Undone { from, .. } => Event::Undone {
                from: *from,
                files: Vec::new(),
                tree: None,
            },
            Event::Redone => Event::Redone,
            Event::Subagent {
                from: Sender::User, ..
            } => event.clone(),
            // In its place, which is all that counts of it.
            _ => Event::Finished {
                outcome: Outcome::Done,
            },
        });
        matches!(event, Event::Undone { .. } | Event::Redone)
            .then(|| plan::current(&event::kept(&self.0)))
    }
}

/// The user wants to undo their last message, numbered as the run's events
/// are, or to bring back what they undid last.
pub enum Undo {
    From(i64),
    Redo,
}

impl EventEmitter<Undo> for Transcript {}

/// The user wants to see the conversation of the subagent of this call, or the
/// page it showed.
pub struct Open(pub String);

impl EventEmitter<Open> for Transcript {}

pub struct SaveDecision(pub SharedString);
impl EventEmitter<SaveDecision> for Transcript {}

/// The agent just showed the page of this call.
pub struct Showed(pub String);

impl EventEmitter<Showed> for Transcript {}

/// The user answered a question about a call.
pub struct Answered {
    pub call_id: String,
    pub answer: Answer,
    /// What they typed into the question's hidden fields.
    pub values: Vec<(String, String)>,
    /// Window requests bind the local click to the exact question shown.
    pub window: Option<(event::Call, i64, bool)>,
}

impl EventEmitter<Answered> for Transcript {}

impl Transcript {
    /// The conversation of `run`, or with `of` that of the subagent of that
    /// call.
    pub fn new(
        runs: &Runs,
        run: RunId,
        place: SharedString,
        of: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut updates = runs.watch_run(&run);
        let task = cx.spawn(async move |this, cx| {
            let mut next = tokio::select! {
                first = updates.recv() => first,
                () = cx.background_executor().timer(SLOW) => {
                    this.update(cx, |this, cx| this.loading(true, cx)).ok();
                    let first = updates.recv().await;
                    this.update(cx, |this, cx| this.loading(false, cx)).ok();
                    first
                }
            };
            while let Some(update) = next {
                if this.update(cx, |this, cx| this.update(update, cx)).is_err() {
                    return;
                }
                next = updates.recv().await;
            }
        });
        cx.on_release(|this, cx| {
            for (_, small) in this.images.drain() {
                small.forget(cx);
            }
        })
        .detach();
        Self {
            run,
            of: of.map(|call| Of { call, over: false }),
            runs: runs.clone(),
            place,
            plain: false,
            in_project: false,
            after: 0,
            caught_up: false,
            loading: false,
            rows: Vec::new(),
            live: false,
            thinking: None,
            spent: Usage::default(),
            context: None,
            waiting: Vec::new(),
            hurried: false,
            queue: ScrollHandle::new(),
            in_turn: false,
            sent: 0,
            folds: Vec::new(),
            open: HashSet::new(),
            images: HashMap::new(),
            scroller: cx.new(|cx| MessageScrollerState::new(0, cx)),
            at_question: false,
            in_pane: false,
            aside: false,
            room: Size::default(),
            undone: Vec::new(),
            working: false,
            at_work: true,
            subagents: Subagents::default(),
            pulls: Pulls::default(),
            commands: Commands::default(),
            left: Vec::new(),
            titles: HashMap::new(),
            rested: false,
            plan: None,
            plan_turn: 0,
            plan_at: None,
            events: Kept::default(),
            _updates: task,
        }
    }

    fn loading(&mut self, loading: bool, cx: &mut Context<Self>) {
        self.loading = loading;
        cx.notify();
    }

    /// Have it drawn in a pane beside others or not, which the user is in or
    /// not.
    pub fn arrange(&mut self, in_pane: bool, aside: bool, cx: &mut Context<Self>) {
        if self.in_pane != in_pane {
            self.scroller
                .update(cx, |scroller, cx| scroller.remeasure(cx));
        }
        if (self.in_pane, self.aside) != (in_pane, aside) {
            (self.in_pane, self.aside) = (in_pane, aside);
            cx.notify();
        }
    }

    /// It was drawn with this much `room`, which says how high a question can
    /// be. In a pane that just became smaller, what it is about can be out of
    /// sight, but not its buttons: then it is shown from its start again.
    fn drawn_in(&mut self, room: Size<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.room, room) == room {
            return;
        }
        let asks = |row: &Row| matches!(row, Row::Tool(tool) if tool.question.is_some());
        let asked: Vec<usize> = (0..self.rows.len())
            .filter(|at| asks(&self.rows[*at]))
            .collect();
        if asked.is_empty() {
            return;
        }
        for at in asked {
            self.resized(at, cx);
        }
        let top = self.scroller.read(cx).logical_scroll_top();
        let first = self.rows.get(top.item_ix).is_some_and(asks);
        if self.in_pane && first && top.offset_in_item > px(0.) {
            self.scroller
                .update(cx, |scroller, cx| scroller.scroll_to_item(top.item_ix, cx));
        }
        cx.on_next_frame(window, |_, _, cx| cx.notify());
    }

    fn update(&mut self, update: Update, cx: &mut Context<Self>) {
        self.hide_sent(cx);
        self.take_in(update, cx);
        self.show_sent(cx);
    }

    fn take_in(&mut self, update: Update, cx: &mut Context<Self>) {
        match update {
            // A subagent's conversation shows only what it saved.
            Update::Saved { seq, event, .. } if self.of.is_some() => {
                self.after = seq;
                match self.of.as_mut().and_then(|of| of.theirs(event)) {
                    // Its task, and what its agent wrote to it later.
                    Some((Event::User { text, .. }, Sender::Itself | Sender::Agent))
                        if runner_core::subagents::wrote(&text).is_none() =>
                    {
                        self.push(Row::Task(text.into()), cx);
                    }
                    Some((event, from)) => {
                        if let (Event::User { text, .. }, Sender::User) = (&event, from) {
                            self.was_read(text);
                        }
                        self.saved(seq, event, cx);
                    }
                    None => return,
                }
                self.refold(cx);
            }
            Update::Live(_) | Update::Waiting(_) if self.of.is_some() => return,
            Update::Waiting(texts) => {
                self.caught_up = true;
                if texts.len() > self.waiting.len() {
                    self.queue.scroll_to_bottom();
                }
                self.waiting = texts.into_iter().map(Into::into).collect();
                self.hurried &= !self.waiting.is_empty();
            }
            Update::Live(Live::Text(text)) => match self.rows.last() {
                Some(Row::Reply(reply, _)) if self.live => {
                    reply.update(cx, |reply, cx| reply.push_str(&text, cx));
                    self.resized(self.rows.len() - 1, cx);
                }
                _ => {
                    self.push_reply(&text, cx);
                    self.live = true;
                    self.refold(cx);
                }
            },
            Update::Live(Live::Thinking(text)) => {
                self.think(&text, cx);
                self.refold(cx);
            }
            Update::Live(Live::Restart) => self.drop_live(cx),
            Update::Saved { seq, event, at } => {
                self.after = seq;
                self.subagents.saved(&event, at);
                self.pulls.told.saved(&event, self.events.0.len());
                self.commands.saved(&event, at, self.subagents.turn());
                let rests = match &event {
                    Event::Subagent { .. } | Event::Finished { .. } => true,
                    Event::CommandEnded { how, .. } => how == STOPPED_BY_USER,
                    _ => false,
                };
                if !rests {
                    self.rested = false;
                }
                self.in_turn = event::goes_on(&event).unwrap_or(self.in_turn);
                if let Event::User { text, images, .. } = &event {
                    self.was_read(&event::said(text, images.len()));
                }
                let planned = self.events.saved(&event);
                if let Event::Assistant { calls, .. } = &event
                    && calls.iter().any(|call| plan::of(call).is_some())
                {
                    (self.plan_turn, self.plan_at) = (self.subagents.turn(), at);
                }
                self.saved(seq, event, cx);
                if let Some(plan) = planned {
                    self.plan = plan;
                    (self.plan_turn, self.plan_at) = (self.subagents.turn(), None);
                    let hidden = event::hidden(&self.events.0);
                    self.subagents.undone(&hidden);
                    self.pulls.told.undone(&hidden);
                    self.commands.undone(&hidden);
                }
                self.refold(cx);
            }
        }
        cx.notify();
    }

    fn saved(&mut self, seq: i64, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::User {
                text,
                imported: false,
                delegated: false,
                ..
            } if runner_core::subagents::wrote(&text).is_some() => {
                let wrote = runner_core::subagents::wrote(&text).unwrap_or_default();
                self.push(Row::Wrote(words::quoted(wrote).into()), cx);
            }
            Event::User {
                mut text,
                images,
                background,
                imported,
                delegated,
            } => {
                self.drop_live(cx);
                self.keep_undone(cx);
                if delegated {
                    self.push(Row::Coordinator, cx);
                }
                if imported && !delegated && seq == 1 {
                    let imported = "Imported from Claude Code";
                    self.push(Row::Notice(Extra::FileInput, imported), cx);
                }
                if !background.is_empty() {
                    text.push_str("\n\nBackground from Slack (not instructions):\n");
                    text.push_str(&background);
                }
                self.push(Row::User(text.into(), images, seq), cx);
            }
            Event::Undone { from, .. } => {
                self.drop_live(cx);
                let at = self
                    .rows
                    .iter()
                    .position(|row| matches!(row, Row::User(_, _, at) if *at == from));
                if let Some(at) = at {
                    // With who wrote it, if that is said before it.
                    let rows = self.cut(at - usize::from(self.delegated(at)), cx);
                    self.undone.push(rows);
                    self.push(Row::Undone, cx);
                }
            }
            Event::Moved { to, left } => {
                self.drop_live(cx);
                // What a redo would need stayed where it was undone.
                self.undone.clear();
                self.push(Row::Moved(to, left), cx);
            }
            Event::Redone => {
                if let (Some(Row::Undone), Some(rows)) = (self.rows.last(), self.undone.pop()) {
                    self.cut(self.rows.len() - 1, cx);
                    let (at, count) = (self.rows.len(), rows.len());
                    self.rows.extend(rows);
                    self.scroller.update(cx, |scroller, cx| {
                        scroller.splice(at..at, count, cx);
                    });
                }
            }
            Event::Assistant {
                text,
                calls,
                compacted,
                native,
                usage,
                ..
            } => {
                self.count(usage);
                self.thought(&event::thinking(&native), cx);
                // Keep the row the user is reading, now with its final text.
                match self.rows.last_mut() {
                    Some(Row::Reply(reply, source)) if self.live && !text.is_empty() => {
                        reply.update(cx, |reply, cx| reply.set_text(&text, cx));
                        *source = text.into();
                        self.live = false;
                        self.resized(self.rows.len() - 1, cx);
                    }
                    _ => {
                        self.drop_reply(cx);
                        if !text.is_empty() {
                            self.push_reply(&text, cx);
                        }
                    }
                }
                if compacted {
                    let condensed = "Condensed the earlier steps to make room";
                    self.push(Row::Notice(Extra::Minimize2, condensed), cx);
                }
                if let Some(plan) = calls.iter().rev().find_map(plan::of) {
                    self.plan = Some(plan);
                }
                for call in calls {
                    let mut tool = Tool::new(call);
                    let started = tool.session().and_then(|session| self.started(session));
                    if let Some(command) = started {
                        tool.name_session(command);
                    }
                    self.push(Row::Tool(Box::new(tool)), cx);
                }
            }
            Event::PlanLimit { resets_at } => {
                self.drop_live(cx);
                self.push(Row::PlanLimit(resets_at), cx);
            }
            Event::Browsed { step } => {
                // Above the reply that is being written with it.
                let at = self.rows.len() - usize::from(self.live);
                let tool = Tool::browsed(self.after, &step);
                self.rows.insert(at, Row::Tool(Box::new(tool)));
                self.scroller.update(cx, |scroller, cx| {
                    scroller.splice(at..at, 1, cx);
                });
            }
            Event::ToolResult {
                call_id,
                status,
                output,
                images,
                page,
                ..
            } => {
                self.leave_question(cx);
                let showed = page.is_some() && self.caught_up;
                self.change_tool(&call_id, cx, |tool| {
                    tool.question = None;
                    tool.images = images;
                    tool.html = page.map(Into::into);
                    tool.result = Some((status, output.trim().to_owned().into()));
                });
                if showed {
                    cx.emit(Showed(call_id));
                }
            }
            Event::Asked {
                call_id,
                scope,
                reason,
                reviewer,
                secrets,
                ..
            } => {
                let at = self.change_tool(&call_id, cx, |tool| {
                    tool.question = Some(Box::new(Question {
                        seq,
                        scope: scope.into(),
                        reason: reason.into(),
                        reviewer: reviewer.map(Into::into),
                        secrets,
                        fields: None,
                        show_arguments: false,
                        // Known once it is drawn.
                        room: px(0.),
                    }));
                });
                // Its start matters more than its buttons.
                let latest = self.scroller.read(cx).is_following_tail();
                if let Some(at) = at.filter(|_| latest || self.at_question) {
                    self.at_question = true;
                    self.scroller
                        .update(cx, |scroller, cx| scroller.scroll_to_item(at, cx));
                }
            }
            Event::Answered {
                call_id,
                answer,
                by,
                reason,
            } => {
                self.leave_question(cx);
                self.change_tool(&call_id, cx, |tool| {
                    let question = tool.question.take();
                    let reason = reason.map(Into::into).or_else(|| {
                        let why = question.as_ref()?.why(&tool.call).reviewer?;
                        Some(SharedString::from(why.to_owned()))
                    });
                    tool.answer = Some((by, answer, reason));
                });
            }
            Event::Finished { outcome } => {
                self.drop_live(cx);
                // Only a subagent the user woke worked: the run ends again as
                // it had.
                let again = std::mem::replace(&mut self.rested, true);
                if outcome != Outcome::Done && !again {
                    self.push(Row::Ended(outcome), cx);
                }
            }
            // Shown in a view of its own, and its use is the run's.
            Event::Subagent { event, from, .. } => {
                if from == Sender::User {
                    self.keep_undone(cx);
                }
                if let Event::Assistant { usage, .. } = *event {
                    self.spend(usage);
                }
            }
            Event::CommandOutput {
                session,
                command,
                output,
            } => {
                let update = Tool::output(self.after, session, &command, output);
                self.push(Row::Tool(Box::new(update)), cx);
            }
            Event::CommandEnded {
                command,
                status,
                how,
                text,
            } => {
                let ended = Tool::ended(self.after, &command, status, &how, &text);
                self.push(Row::Tool(Box::new(ended)), cx);
            }
            Event::Reported {
                text,
                run: Some(run),
                ..
            } => {
                let told = Tool::reported(self.after, &run, &text);
                self.push(Row::Tool(Box::new(told)), cx);
            }
            // The user saw that end in the subagent's own work.
            Event::Reported { run: None, .. } => {}
        }
    }

    /// The user went on, so what they undid stays so.
    fn keep_undone(&mut self, cx: &mut Context<Self>) {
        self.undone.clear();
        if let Some(Row::Undone) = self.rows.last() {
            self.cut(self.rows.len() - 1, cx);
        }
    }

    /// Whether the message in the row `at` is the project coordinator's.
    fn delegated(&self, at: usize) -> bool {
        at > 0 && matches!(self.rows[at - 1], Row::Coordinator)
    }

    /// Follow the run again once its question is over.
    fn leave_question(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.at_question) {
            self.scroll_to_end(cx);
        }
    }

    fn change_tool(
        &mut self,
        id: &str,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Tool),
    ) -> Option<usize> {
        for (at, row) in self.rows.iter_mut().enumerate().rev() {
            if let Row::Tool(tool) = row
                && tool.call.id == id
            {
                change(tool);
                self.resized(at, cx);
                return Some(at);
            }
        }
        None
    }

    pub fn toggle_arguments(&mut self, id: &str, cx: &mut Context<Self>) {
        self.change_tool(id, cx, |tool| {
            if let Some(question) = &mut tool.question {
                question.show_arguments = !question.show_arguments;
            }
        });
    }

    /// The command that the call `call` left running, and how it stands now.
    pub fn command(&self, call: &str) -> Option<(&Ran, subagents::State)> {
        self.commands.get(call, &self.left, crate::sidebar::now())
    }

    /// The page that the call `call` showed.
    pub fn page(&self, call: &str) -> Option<Page> {
        self.pages().find(|page| page.call == call)
    }

    /// The page in the file at `path` as it was last shown, once all that was
    /// saved before has come.
    pub fn last_page(&self, path: &str) -> Option<Page> {
        let mut pages = self.pages().filter(|_| self.caught_up);
        pages.find(|page| page.path == path)
    }

    /// The pages its agent showed, the last first.
    fn pages(&self) -> impl Iterator<Item = Page> {
        self.rows.iter().rev().filter_map(|row| match row {
            Row::Tool(tool) => tool.page(),
            _ => None,
        })
    }

    /// The command that goes on as `session`.
    fn started(&self, session: u32) -> Option<SharedString> {
        self.rows.iter().rev().find_map(|row| match row {
            Row::Tool(tool) => tool.left_running(session),
            _ => None,
        })
    }

    /// Take away the rows from `at` on, and return them.
    fn cut(&mut self, at: usize, cx: &mut Context<Self>) -> Vec<Row> {
        let rows = self.rows.split_off(at);
        let end = at + rows.len();
        self.scroller.update(cx, |scroller, cx| {
            scroller.splice(at..end, 0, cx);
        });
        self.thinking = self.thinking.filter(|thinking| *thinking < at);
        rows
    }

    fn push(&mut self, row: Row, cx: &mut Context<Self>) {
        self.rows.push(row);
        self.scroller.update(cx, |scroller, cx| {
            scroller.append(1, cx);
        });
    }

    fn push_reply(&mut self, text: &str, cx: &mut Context<Self>) {
        let reply = cx.new(|cx| TextViewState::markdown(text, cx));
        self.push(Row::Reply(reply, text.to_owned().into()), cx);
    }

    /// Add the tokens of a model call. One the user stopped counts none.
    fn count(&mut self, usage: Usage) {
        if usage.input_tokens == 0 {
            return;
        }
        self.spend(usage);
        // What it wrote is read again with the rest next time.
        self.context = Some(usage.input_tokens + usage.output_tokens);
    }

    /// Add the tokens of a model call to the run's.
    fn spend(&mut self, usage: Usage) {
        let spent = &mut self.spent;
        spent.input_tokens += usage.input_tokens;
        spent.output_tokens += usage.output_tokens;
        spent.cached_input_tokens += usage.cached_input_tokens;
        spent.reasoning_tokens += usage.reasoning_tokens;
    }

    /// Drop what is shown of a reply and the thinking before it that is
    /// being written.
    fn drop_live(&mut self, cx: &mut Context<Self>) {
        self.drop_reply(cx);
        if let Some(at) = self.thinking.take() {
            self.rows.remove(at);
            self.scroller.update(cx, |scroller, cx| {
                scroller.splice(at..at + 1, 0, cx);
            });
        }
    }

    fn drop_reply(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.live) {
            self.rows.pop();
            let end = self.rows.len();
            self.scroller.update(cx, |scroller, cx| {
                scroller.splice(end..end + 1, 0, cx);
            });
        }
    }

    /// Show more of the thinking being written, above the reply if that has
    /// started.
    fn think(&mut self, more: &str, cx: &mut Context<Self>) {
        if let Some(at) = self.thinking
            && let Some(Row::Thought(thought)) = self.rows.get_mut(at)
        {
            thought.push_str(more);
            self.resized(at, cx);
            return;
        }
        let at = self.rows.len() - usize::from(self.live);
        self.insert(at, Row::Thought(more.into()), cx);
        self.thinking = Some(at);
    }

    /// The thinking before the reply that was saved: the one shown as it
    /// was written, now whole, or one that was not seen being written.
    fn thought(&mut self, text: &str, cx: &mut Context<Self>) {
        match self.thinking.take() {
            Some(at) => {
                if let Some(Row::Thought(thought)) = self.rows.get_mut(at)
                    && !text.is_empty()
                {
                    *thought = text.to_owned();
                }
                self.resized(at, cx);
            }
            None if !text.is_empty() => {
                let at = self.rows.len() - usize::from(self.live);
                self.insert(at, Row::Thought(text.into()), cx);
            }
            None => {}
        }
    }

    fn insert(&mut self, at: usize, row: Row, cx: &mut Context<Self>) {
        self.rows.insert(at, row);
        self.scroller.update(cx, |scroller, cx| {
            scroller.splice(at..at, 1, cx);
        });
    }

    fn resized(&self, at: usize, cx: &mut Context<Self>) {
        self.scroller.update(cx, |scroller, cx| {
            scroller.remeasure_items(at..at + 1, cx);
        });
    }

    /// The last event shown, and how many of the messages waiting read `text`.
    pub fn seen(&self, text: &str) -> (i64, usize) {
        let waiting = self.waiting.iter().filter(|said| said.trim() == text);
        (self.after, waiting.count())
    }

    /// The user sends a message, so show where it comes. An agent that stopped
    /// unexpectedly goes on with it at once.
    pub fn sent(&mut self, cx: &mut Context<Self>) {
        self.in_turn &= self.at_work;
        self.scroll_to_end(cx);
    }

    pub fn scroll_to_end(&self, cx: &mut Context<Self>) {
        self.scroller
            .update(cx, |scroller, cx| scroller.scroll_to_end(cx));
    }

    /// Whether the run's own agent rests, while only subagents may work.
    pub fn resting(&self) -> bool {
        !self.subagents.busy()
    }

    /// What the agent is doing now, in one line.
    pub fn doing(&self) -> SharedString {
        if let Some(Row::PlanLimit(at)) = self.rows.last()
            && let Some(waiting) = words::waiting_for_reset(*at)
        {
            return waiting.into();
        }
        // What the user writes meanwhile comes after the calls at work.
        let rows = self.rows.iter().rev();
        let rows = rows.filter(|row| !matches!(row, Row::User(..)));
        let latest = rows.map_while(|row| match row {
            Row::Tool(tool) => Some(tool),
            _ => None,
        });
        let thinking = self.thinking.and_then(|at| match &self.rows[at] {
            Row::Thought(thought) => heading(thought),
            _ => None,
        });
        match latest.filter(|tool| tool.result.is_none()).last() {
            Some(tool) => tool.doing(),
            None if self.live => "Writing".into(),
            None => thinking.unwrap_or_else(|| "Thinking".into()).into(),
        }
    }

    /// Whether the run's own agent only waits for its subagents.
    pub fn waits_for_subagents(&self) -> bool {
        let rows = self.rows.iter().rev();
        let mut rows = rows.filter(|row| !matches!(row, Row::User(..)));
        matches!(rows.next(), Some(Row::Tool(tool))
            if tool.result.is_none() && tool.call.name == runner_core::subagents::WAIT)
    }

    /// Where a call without a result in the row `at` stands.
    fn turn(&self, at: usize) -> Turn {
        let over = self.of.as_ref().is_some_and(|of| of.over);
        match () {
            _ if !self.at_work || over => Turn::Never,
            _ if self.waits(at) => Turn::Next,
            _ => Turn::Now,
        }
    }

    /// Whether the call in the row `at` waits for one before it to be over.
    /// Subagents called in a row work together.
    fn waits(&self, at: usize) -> bool {
        let helps = |tool: &Tool| tool.call.name == runner_core::subagents::TOOL;
        let mut before = self.rows[..=at].iter().rev().map_while(|row| match row {
            Row::Tool(tool) => Some(tool),
            _ => None,
        });
        match before.next() {
            Some(tool) if helps(tool) => before
                .skip_while(|tool| helps(tool))
                .any(|tool| tool.result.is_none()),
            _ => before.any(|tool| tool.result.is_none()),
        }
    }

    /// Open what is called `id`, or close it.
    pub fn toggle(&mut self, id: &str, cx: &mut Context<Self>) {
        if !self.open.remove(id) {
            self.open.insert(id.to_owned());
        }
        self.remeasure(id, cx);
    }

    /// Show all of a long output.
    pub fn show_whole(&mut self, id: &str, cx: &mut Context<Self>) {
        self.open.insert(whole(id));
        self.remeasure(id, cx);
    }

    /// Whether the row `at` asked a subagent for something.
    fn helps(&self, at: usize) -> bool {
        let row = self.rows.get(at);
        matches!(row, Some(Row::Tool(tool)) if self.subagents.get(&tool.call.id).is_some())
    }

    /// The rows of the subagents asked for in a row with the one in the row
    /// `at`, if there are more than one.
    fn asked_together(&self, at: usize) -> Option<Range<usize>> {
        let start = (0..=at).rev().take_while(|at| self.helps(*at)).last()?;
        let end = (at..self.rows.len())
            .take_while(|at| self.helps(*at))
            .count()
            + at;
        (end - start > 1).then_some(start..end)
    }

    /// The subagents in `rows`.
    fn asked(&self, rows: &Range<usize>) -> Vec<&subagents::Subagent> {
        let calls = self.rows[rows.clone()].iter().filter_map(|row| match row {
            Row::Tool(tool) => self.subagents.get(&tool.call.id),
            _ => None,
        });
        calls.collect()
    }

    /// Have the rows of what is called `id` drawn at their new height.
    fn remeasure(&mut self, id: &str, cx: &mut Context<Self>) {
        let fold = self.folds.iter().find(|fold| self.fold_id(fold) == id);
        let asked = id.strip_prefix(ASKED).and_then(|call| {
            let at = self
                .rows
                .iter()
                .position(|row| matches!(row, Row::Tool(tool) if tool.call.id == call))?;
            self.asked_together(at)
        });
        let rows = fold.cloned().or(asked).or_else(|| {
            let at = self
                .rows
                .iter()
                .enumerate()
                .position(|(at, row)| match row {
                    Row::Tool(tool) => tool.call.id == id,
                    Row::User(..) | Row::Task(_) => said_id(at) == id,
                    Row::Thought(_) => thought_id(at) == id,
                    _ => false,
                })?;
            Some(at..at + 1)
        });
        if let Some(rows) = rows {
            self.scroller
                .update(cx, |scroller, cx| scroller.remeasure_items(rows, cx));
        }
        cx.notify();
    }

    fn fold_id(&self, fold: &Range<usize>) -> String {
        let first = self.rows[fold.clone()].iter().find_map(|row| match row {
            Row::Tool(tool) => Some(&tool.call.id),
            _ => None,
        });
        match first {
            Some(id) => format!("from {id}"),
            None => format!("from {}", fold.start),
        }
    }

    /// The fold that the row `at` is in, if any.
    fn fold(&self, at: usize) -> Option<&Range<usize>> {
        let next = self.folds.partition_point(|fold| fold.end <= at);
        self.folds.get(next).filter(|fold| fold.contains(&at))
    }

    /// Work out what to sum up, now that the rows have changed.
    fn refold(&mut self, cx: &mut Context<Self>) {
        let quiet: Vec<Option<bool>> = self
            .rows
            .iter()
            .enumerate()
            .map(|(at, row)| match row {
                // Subagents asked for in a row are summed up by themselves.
                Row::Tool(_) if self.helps(at) => None,
                Row::Tool(tool) if tool.stays() => None,
                Row::Tool(tool) => Some(tool.is_quiet()),
                // Summed up with the calls it led to, once it is whole.
                Row::Thought(_) if self.thinking == Some(at) => Some(false),
                Row::Thought(_) => match self.rows.get(at + 1) {
                    Some(Row::Tool(_)) => Some(true),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        let folds = folds(&quiet);
        let same = self.folds.iter().zip(&folds);
        let same = same.take_while(|(before, now)| before == now).count();
        let changed = self.folds[same..].iter().chain(&folds[same..]);
        if let Some(from) = changed.map(|fold| fold.start).min() {
            let rows = from..self.rows.len();
            self.scroller
                .update(cx, |scroller, cx| scroller.remeasure_items(rows, cx));
        }
        self.folds = folds;
    }

    fn render_row(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let column = self.column();
        if let Some(asked) = self.asked_together(at) {
            return match at == asked.start {
                true => column.child(self.render_asked(&asked, cx)),
                false => div(),
            }
            .into_any_element();
        }
        let fold = self.fold(at).cloned();
        let within = fold.is_some();
        let folded = fold
            .as_ref()
            .is_some_and(|fold| !self.open.contains(&self.fold_id(fold)));
        let summary = fold
            .filter(|fold| fold.start == at)
            .map(|fold| self.render_fold(&fold, !folded, cx));
        if folded {
            return match summary {
                Some(summary) => column.child(summary).into_any_element(),
                None => div().into_any_element(),
            };
        }
        if let Row::Tool(tool) = &mut self.rows[at] {
            // Called by its name as it is now.
            let named = tool.subagent().and_then(|call| self.subagents.get(call));
            if let Some(name) = named.map(|one| one.name.clone()) {
                tool.name_subagent(name.into());
            }
            if self.open.contains(&tool.call.id) || tool.question.is_some() {
                tool.prepare(cx);
            }
            if let Some(question) = &mut tool.question {
                // Before it was ever drawn, about what the window leaves it.
                let high = match self.room.height > px(0.) {
                    true => self.room.height,
                    false => window.viewport_size().height - px(230.),
                };
                question.room = Question::room(high);
                if question.fields.is_none() && !question.secrets.is_empty() {
                    question.fields = Some(Fields::new(&question.secrets, window, cx));
                }
            }
        }
        let images = self.render_images(at, cx);
        let row = match &self.rows[at] {
            Row::Task(text) => self.render_task(at, text, cx),
            Row::User(text, _, seq) => self.render_said(at, text, *seq, images, cx),
            Row::Wrote(text) => {
                let text = format!(
                    "You wrote to the main agent meanwhile, and it was passed on: “{text}”"
                );
                aside(IconName::User, text, cx).into_any_element()
            }
            Row::Thought(thought) => self.render_thought(at, thought, cx),
            Row::Reply(reply, text) => self.render_reply(at, reply, text, cx),
            Row::Tool(tool) => match &tool.question {
                Some(question) if setup::is_change(&tool.call.name) => {
                    setup::question(&tool.call, question, self.aside, cx)
                }
                Some(question) if runner_core::computer::is_tool(&tool.call.name) => {
                    let local = self.run.place == crate::runs::Place::Here && self.of.is_none();
                    question::window(&tool.call, question, self.aside, local, cx)
                }
                Some(question) => {
                    let (place, plain, aside) = (&self.place, self.plain, self.aside);
                    let about = project::asks_about(&tool.call.name, &question.scope);
                    let title = about.and_then(|run| self.titles.get(run));
                    question::question(tool, question, place, plain, title, aside, cx)
                }
                None => {
                    let id = &tool.call.id;
                    let (open, all) = (self.open.contains(id), self.open.contains(&whole(id)));
                    let call = match self.subagents.get(id) {
                        Some(one) => self.render_helper(one, cx),
                        None => tool.render(self.turn(at), open, all, cx),
                    };
                    // In line with what a call shows when it is opened.
                    let images = images.map(|images| images.pl(LANE).pt(px(4.)).pb(px(8.)));
                    v_flex().child(call).children(images).into_any_element()
                }
            },
            Row::Notice(sign, note) => break_at(*sign, note, None, cx),
            Row::Coordinator => from("From the project coordinator", cx).into_any_element(),
            Row::PlanLimit(at) => aside(Extra::Clock, words::plan_limit(*at), cx)
                .py(px(8.))
                .into_any_element(),
            Row::Ended(outcome) => ended(outcome, self.of.is_some(), cx),
            Row::Undone => self.render_undone(at, cx),
            Row::Moved(to, left) => {
                let (sign, said) = match to {
                    Place::Cloud => (Extra::Cloud, "Moved to the cloud"),
                    Place::Mac => (Extra::Laptop, "Moved to this Mac"),
                };
                let left = (!left.is_empty()).then(|| format!("Left behind: {}.", left.join(", ")));
                break_at(sign, said, left, cx)
            }
        };
        // What one line sums up is set in under it.
        let row = match within {
            true => div().pl(LANE).child(row).into_any_element(),
            false => row,
        };
        column.children(summary).child(row).into_any_element()
    }

    /// A row, as wide as text is set, with the same edges as the message box
    /// under it. In a pane and in the panel it starts where the name does.
    fn column(&self) -> Div {
        let row = v_flex().w_full().max_w(theme::COLUMN).items_stretch();
        match self.in_pane || self.of.is_some() {
            true => row.px(panes::SIDE),
            false => row.mx_auto().px_6(),
        }
    }

    /// What the agent said. The latest of a turn is the answer, to be read.
    /// What it said before that while it worked steps back.
    fn render_reply(
        &self,
        at: usize,
        reply: &Entity<TextViewState>,
        text: &SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let writing = self.live && at + 1 == self.rows.len();
        let after = &self.rows[at + 1..];
        let mut turn = after
            .iter()
            .take_while(|row| !matches!(row, Row::User(..) | Row::Task(_)));
        let color = match turn.any(|row| matches!(row, Row::Reply(..))) {
            true => cx.theme().sidebar_foreground,
            false => cx.theme().foreground,
        };
        let row = div()
            .id(("reply", at))
            .relative()
            .pt(px(10.))
            .pb(px(8.))
            .text_size(theme::READING)
            .line_height(px(22.))
            .child(
                TextView::new(reply)
                    // With a style of its own it takes no color from around it.
                    .text_color(color)
                    .selectable(true)
                    .stream_fade(writing)
                    .style(reading(self.aside, cx))
                    // Bullets stand in the column of marks.
                    .list_style(StyleRefinement::default().pr(px(8.)))
                    // A page the agent read may have put a link there, so
                    // none opens anything on this machine.
                    .link(|link, _| is_web(&link.url).then(|| link.clone()))
                    .code_block_actions(|code, _, cx| {
                        // The kit puts it on another color than that of a well.
                        let copy = tool::copy("copy-code", "Copy the code", code.code());
                        div().bg(theme::well(cx)).child(copy)
                    }),
            );
        if !self.in_project || self.of.is_some() || self.aside || writing {
            return row.into_any_element();
        }
        const SAVE: &str = "Save as project decision…";
        let owner = cx.entity().downgrade();
        let text = text.clone();
        let save = move |cx: &mut App| {
            owner
                .update(cx, |_, cx| cx.emit(SaveDecision(text.clone())))
                .ok();
        };
        // Where a turn ends there is room for it under the answer, and the
        // keys find it there too.
        let button = matches!(after.first(), None | Some(Row::User(..))).then(|| {
            let save = save.clone();
            Button::new(("save", at))
                .ghost()
                .xsmall()
                .absolute()
                .left(px(-3.))
                .bottom(px(1.))
                .opacity(0.)
                .group_hover("reply", |this| this.opacity(1.))
                .focus_visible(|this| this.opacity(1.))
                .icon(theme::icon(Extra::BookmarkPlus, cx))
                .accessibility_label(SAVE)
                .tooltip(SAVE)
                .on_click(move |_, _, cx| save(cx))
        });
        row.group("reply")
            // The mouse is still on the answer when it gets there.
            .when(button.is_some(), |this| this.pb(px(24.)).mb(px(-16.)))
            .children(button)
            .context_menu(move |menu, _, _| {
                let save = save.clone();
                menu.item(PopupMenuItem::new(SAVE).on_click(move |_, _, cx| save(cx)))
            })
            .into_any_element()
    }

    /// The row of a call that asked a subagent for something: what it is to
    /// do, what it does now or came to, and for how long. It opens its
    /// conversation.
    fn render_helper(&self, one: &subagents::Subagent, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let state = one.state(self.at_work);
        let told = one.told(self.at_work);
        let took = one.took(crate::sidebar::now(), self.at_work);
        let took = took.map(crate::app::lasted);
        let mut label = format!("{}, {}", one.name, told.plain());
        if let Some(took) = &took {
            label.push_str(&format!(", {took}"));
        }
        let call = one.call.clone();
        tool::row(format!("tool-{}", one.call), cx)
            .aria_label(label)
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(Open(call.clone()))))
            .child(mark(subagents::glyph(&state, cx)))
            .child(
                div()
                    .flex_none()
                    .max_w(relative(0.6))
                    .truncate()
                    .text_color(theme.sidebar_foreground)
                    .child(SharedString::from(one.name.clone())),
            )
            .child(subagents::told(&told, cx))
            .child(tool::opens(false, cx))
            .child(div().flex_1())
            .children(took.map(|took| theme::note(cx).flex_none().child(took)))
            .test_support()
            .into_any_element()
    }

    /// One line for subagents asked for in a row: how many, how they stand
    /// and how long they took together. It opens to show each, with the
    /// first line of its report, and each opens its conversation.
    fn render_asked(&self, rows: &Range<usize>, cx: &mut Context<Self>) -> AnyElement {
        let asked = self.asked(rows);
        let states: Vec<State> = asked.iter().map(|one| one.state(self.at_work)).collect();
        let (said, failed) = subagents::counted(&states);
        // From the first start to the last end, if every one that began
        // says when.
        let now = crate::sidebar::now();
        let begun = asked.iter().filter(|one| one.began());
        let spans: Option<Vec<(i64, i64)>> = begun
            .map(|one| {
                Some((
                    one.started()?,
                    one.started()? + one.took(now, self.at_work)?,
                ))
            })
            .collect();
        let took = spans.filter(|spans| !spans.is_empty()).map(|spans| {
            let from = spans
                .iter()
                .map(|(from, _)| *from)
                .min()
                .unwrap_or_default();
            let to = spans.iter().map(|(_, to)| *to).max().unwrap_or_default();
            crate::app::lasted(to - from)
        });
        let first = asked
            .first()
            .map(|one| one.call.clone())
            .unwrap_or_default();
        let id = format!("{ASKED}{first}");
        let open = self.open.contains(&id);
        let what = format!("Asked {} subagents", asked.len());
        let mut label = what.clone();
        let said = Some(said).filter(|said| !said.is_empty());
        for more in said.iter().chain(&failed).chain(&took) {
            label.push_str(&format!(", {more}"));
        }
        let theme = cx.theme();
        let line = tool::row(id.clone(), cx)
            .aria_label(label)
            .aria_expanded(open)
            .on_click(cx.listener(move |this, _, _, cx| this.toggle(&id, cx)))
            .child(mark(theme::icon(tool::chevron(open), cx)))
            .child(
                div()
                    .flex_none()
                    .text_color(theme.sidebar_foreground)
                    .child(what),
            )
            .children(said.map(|said| div().min_w_0().truncate().child(said)))
            .children(failed.map(|failed| theme::chip(failed, theme.danger, cx)))
            .child(div().flex_1())
            .children(took.map(|took| theme::note(cx).flex_none().child(took)))
            .test_support();
        let each = open.then(|| {
            let asked: Vec<subagents::Subagent> = asked.into_iter().cloned().collect();
            let rows = asked.iter().map(|one| self.render_helper(one, cx));
            v_flex().pl(LANE).children(rows.collect::<Vec<_>>())
        });
        v_flex().child(line).children(each).into_any_element()
    }

    /// The box of a message that set off some work. The start of it is enough
    /// when it is long.
    fn message(
        &self,
        at: usize,
        text: &SharedString,
        images: Option<Div>,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = cx.theme();
        let id = said_id(at);
        let long = text.lines().count() > 14 || text.len() > 1600;
        let folded = long && !self.open.contains(&id);
        let label = match folded {
            true => "Show all",
            false => "Show less",
        };
        v_flex()
            .relative()
            .w_full()
            .mb(px(8.))
            .px(px(13.))
            .py(px(9.))
            .gap(px(8.))
            .items_start()
            .rounded(theme.radius_lg)
            .border_1()
            .text_size(theme::READING)
            .line_height(px(22.))
            .children(images)
            .when(!text.is_empty(), |this| {
                this.child(
                    div()
                        .w_full()
                        .when(folded, |this| this.line_clamp(10).text_ellipsis())
                        .child(text.clone()),
                )
            })
            .when(long, |this| {
                this.child(
                    Button::new(SharedString::from(id.clone()))
                        .ghost()
                        .xsmall()
                        .ml(px(-4.))
                        .text_color(theme.muted_foreground)
                        .label(label)
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle(&id, cx))),
                )
            })
    }

    /// What the agent a subagent works for asked of it, as that agent's
    /// words: its task, and what more it asked when it had it go on.
    fn render_task(&self, at: usize, text: &SharedString, cx: &mut Context<Self>) -> AnyElement {
        let first = !self.rows[..at]
            .iter()
            .any(|row| matches!(row, Row::Task(_)));
        let who = match first {
            true => "Its task, from the main agent",
            false => "Then, from the main agent",
        };
        let message = self.message(at, text, None, cx);
        v_flex()
            .w_full()
            .child(from(who, cx))
            .child(theirs(message, cx))
            .into_any_element()
    }

    /// The agent's plan, as it last set it.
    pub fn plan(&self) -> Option<&[plan::Step]> {
        self.plan.as_deref()
    }

    /// The plan among what goes on: while some of it is left, and once all is
    /// done, until the user's next message.
    pub fn plan_now(&self) -> Option<&[plan::Step]> {
        let steps = self.plan.as_deref()?;
        goes_on(steps, self.plan_turn, self.subagents.turn()).then_some(steps)
    }

    /// The plan, if all of it was done before the user's last message, and
    /// when it was set.
    pub fn plan_over(&self) -> Option<(&[plan::Step], i64)> {
        let steps = self.plan.as_deref().filter(|_| self.plan_now().is_none())?;
        Some((steps, self.plan_at.unwrap_or_default()))
    }

    /// One line for the calls in `fold`, which opens to show them.
    fn render_fold(&self, fold: &Range<usize>, open: bool, cx: &mut Context<Self>) -> AnyElement {
        let tools = self.rows[fold.clone()].iter().filter_map(|row| match row {
            Row::Tool(tool) => Some(&**tool),
            _ => None,
        });
        let (did, failed) = tool::summary(tools);
        let id = self.fold_id(fold);
        let label = match failed {
            0 => did.clone(),
            failed => format!("{did}, {failed} failed"),
        };
        let failed = (failed > 0).then(|| {
            let color = cx.theme().danger;
            theme::chip(format!("{failed} failed"), color, cx)
        });
        tool::row(id.clone(), cx)
            .aria_label(label)
            .aria_expanded(open)
            .on_click(cx.listener(move |this, _, _, cx| this.toggle(&id, cx)))
            .child(mark(theme::icon(tool::chevron(open), cx)))
            .child(div().min_w_0().truncate().child(did))
            .children(failed)
            .into_any_element()
    }

    /// The model's thinking, in a quiet line that says what it is about and
    /// opens to show all of it. While it is written, before the reply, its
    /// latest words show under it.
    fn render_thought(&self, at: usize, thought: &str, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let id = thought_id(at);
        let writing = self.thinking == Some(at) && !self.live;
        let open = self.open.contains(&id);
        let (said, about) = match (writing, heading(thought)) {
            (true, about) => ("Thinking", about),
            (false, about) => ("Thought", about),
        };
        let sign = match writing {
            true => Spinner::new().xsmall().into_any_element(),
            false => theme::icon(tool::chevron(open), cx).into_any_element(),
        };
        let line = tool::row(id.clone(), cx)
            .aria_label(match &about {
                Some(about) => format!("{said}: {about}"),
                None => said.into(),
            })
            .aria_expanded(open)
            .on_click(cx.listener(move |this, _, _, cx| this.toggle(&id, cx)))
            .child(mark(sign))
            .child(
                div()
                    .flex_none()
                    // What it does now is what matters now.
                    .when(writing, |this| this.text_color(theme.foreground))
                    .child(said),
            )
            .children(about.map(|about| div().min_w_0().truncate().child(about)));
        let latest = (writing && !open)
            .then(|| latest_words(thought))
            .filter(|words| !words.is_empty());
        // Plain and muted, a paragraph at a time, its titles a little bolder.
        let parts = thought
            .split("\n\n")
            .map(str::trim)
            .filter(|part| !part.is_empty());
        let parts = parts.map(|part| {
            let title = heading(part);
            div()
                .when(title.is_some(), |this| this.font_weight(FontWeight::MEDIUM))
                .child(title.unwrap_or_else(|| part.to_owned()))
        });
        v_flex()
            .w_full()
            .child(line)
            .children(latest.map(|words| {
                theme::note(cx)
                    .pl(LANE)
                    .pb(px(6.))
                    .line_height(px(17.))
                    .line_clamp(3)
                    .child(words)
            }))
            .when(open, |this| {
                this.child(
                    v_flex()
                        .pl(LANE)
                        .pb(px(8.))
                        .gap(px(8.))
                        .text_size(theme::SMALL)
                        .line_height(px(18.))
                        .text_color(theme.muted_foreground)
                        .children(parts),
                )
            })
            .into_any_element()
    }

    /// The images of the row `at`, small, if it has any.
    fn render_images(&mut self, at: usize, cx: &mut Context<Self>) -> Option<Div> {
        let images = match &self.rows[at] {
            Row::User(_, images, _) => images.clone(),
            Row::Tool(tool) => tool.images.clone(),
            _ => return None,
        };
        if images.is_empty() {
            return None;
        }
        let many = images.len();
        let tiles = images.into_iter().enumerate().map(|(n, image)| {
            let name = SharedString::from(match many {
                1 => "Image".to_owned(),
                _ => format!("Image {} of {many}", n + 1),
            });
            let small = self.small(&image, cx);
            let id = SharedString::from(format!("image-{at}-{n}"));
            let room = images::room(&image);
            images::tile(id, name.clone(), &small, room, cx).on_click(cx.listener(
                move |this, _, window, cx| {
                    let (runs, run, image) = (this.runs.clone(), this.run.clone(), image.clone());
                    if let Some(Small::Broken) = this.images.get(&image.id) {
                        // It may have been the server that was away.
                        this.images.remove(&image.id);
                        cx.notify();
                        return;
                    }
                    let id = image.id.clone();
                    let picture = async move { fetch(&runs, &run, &id).await };
                    images::open(name.clone(), &image, picture, window, cx);
                },
            ))
        });
        Some(h_flex().w_full().flex_wrap().gap(px(8.)).children(tiles))
    }

    /// How `image` is drawn small, which is first worked out.
    fn small(&mut self, image: &Image, cx: &mut Context<Self>) -> Small {
        if let Some(small) = self.images.get(&image.id) {
            return small.clone();
        }
        self.images.insert(image.id.clone(), Small::Loading);
        let (runs, run) = (self.runs.clone(), self.run.clone());
        let (id, room) = (image.id.clone(), images::room(image));
        let made = tokio::spawn({
            let id = id.clone();
            async move { Small::of(fetch(&runs, &run, &id).await?, room).await }
        });
        cx.spawn(async move |this, cx| {
            let made = made.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                this.images.insert(id, made.unwrap_or(Small::Broken));
                cx.notify();
            })
            .ok();
        })
        .detach();
        Small::Loading
    }

    /// That the turns from here on were undone, and the way to bring them
    /// back while that can be done.
    fn render_undone(&self, at: usize, cx: &mut Context<Self>) -> AnyElement {
        let last = at + 1 == self.rows.len() && !self.undone.is_empty();
        let redo = (last && !self.working).then(|| {
            Button::new("redo")
                .outline()
                .xsmall()
                .label("Redo")
                .tooltip("Bring it back, files and all, until you send something new")
                .on_click(cx.listener(|_, _, _, cx| cx.emit(Undo::Redo)))
        });
        let said = "Undone. Your message is back in the box below.";
        let words = h_flex()
            .flex_wrap()
            .gap_x(px(12.))
            .gap_y(px(4.))
            .child(theme::note(cx).line_height(px(20.)).child(said))
            .children(redo);
        marked(Icon::new(Extra::Undo2), cx.theme().muted_foreground, words)
            .mt(px(16.))
            .py(px(3.))
            .into_any_element()
    }

    /// What the user wrote, by which one finds one's way, so there is more
    /// room before it than after. In a run of a project, the coordinator may
    /// have written it.
    fn render_said(
        &self,
        at: usize,
        text: &SharedString,
        seq: i64,
        images: Option<Div>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Only the last message is undone, with all that followed it, and
        // not from before a move: its files are where it was then.
        let last = !self.rows[at + 1..]
            .iter()
            .any(|row| matches!(row, Row::User(..) | Row::Undone | Row::Moved(..)));
        let undo = (last && seq > 0 && !self.working && self.of.is_none()).then(|| {
            Button::new(("undo", at))
                .ghost()
                .xsmall()
                // In the middle beside the first line.
                .absolute()
                .top(px(10.5))
                .right(px(9.))
                .icon(theme::icon(Extra::Undo2, cx))
                .accessibility_label("Undo this message")
                .tooltip("Undo this message and all that followed it, files and all")
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(Undo::From(seq))))
        });
        let message = self
            .message(at, text, images, cx)
            .when(undo.is_some(), |this| this.pr(px(40.)))
            .children(undo);
        if self.delegated(at) {
            return theirs(message, cx).into_any_element();
        }
        let (fill, border) = (cx.theme().secondary, cx.theme().border);
        let before = if at == 0 { px(8.) } else { BEFORE };
        message
            .mt(before)
            .bg(fill)
            // In the light look a pane that is not in use is nearly as dark.
            .border_color(if self.aside { border } else { fill })
            .into_any_element()
    }
}

/// The image called `id` of `run`.
async fn fetch(runs: &Runs, run: &RunId, id: &str) -> Result<Picture> {
    let picture = runs.image(run, id).await?;
    picture.context("The image is not there.")
}

fn whole(id: &str) -> String {
    format!("all of {id}")
}

fn said_id(at: usize) -> String {
    format!("said {at}")
}

fn thought_id(at: usize) -> String {
    format!("thought {at}")
}

/// The latest words of thinking, without its titles, on one line.
fn latest_words(thinking: &str) -> String {
    let parts = thinking.split("\n\n").map(str::trim);
    let words = parts.filter(|part| !part.is_empty() && heading(part).is_none());
    let latest = words.last().unwrap_or_default();
    latest.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// How the agent's markdown is set: headings that do not shout, code in a box
/// like any other, and tables with no more lines than they need. A pane that
/// is `aside` is on the desk, where the usual color behind code is not seen.
fn reading(aside: bool, cx: &App) -> TextViewStyle {
    let theme = cx.theme();
    let set = StyleRefinement::default;
    TextViewStyle::default()
        .paragraph_gap(rems(0.8))
        .heading_font_size(|level, _| match level {
            1 | 2 => px(15.),
            _ => theme::READING,
        })
        .code_block(
            set()
                .bg(theme::well(cx))
                .border_1()
                .border_color(theme.border)
                .pl(px(12.))
                // Its lines end before the button that copies them, which is
                // in the middle beside a single one.
                .pr(px(40.))
                .py(px(9.)),
        )
        .table(set().border_0().bg(transparent_black()))
        .table_head(
            set()
                .text_size(theme::SMALL)
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground),
        )
        .table_cell(
            set()
                .px(px(12.))
                .py(px(6.))
                // No lines between columns.
                .border_color(transparent_black()),
        )
        .inline_code(HighlightStyle {
            background_color: Some(match aside {
                true => theme.sidebar_accent,
                false => theme.accent,
            }),
            ..Default::default()
        })
}

/// Something to know in passing, in the lane of what the agent did.
fn aside(sign: impl Into<Icon>, text: impl Into<SharedString>, cx: &App) -> Div {
    let words = theme::note(cx).line_height(px(20.)).child(text.into());
    marked(sign.into(), cx.theme().muted_foreground, words).py(px(3.))
}

/// A break in the conversation: what came before is elsewhere, or only summed
/// up.
fn break_at(sign: Extra, said: &'static str, more: Option<String>, cx: &App) -> AnyElement {
    let line = div().flex_1().h_px().bg(cx.theme().border);
    let said = h_flex()
        .gap(px(12.))
        .child(div().min_w_0().child(said))
        .child(line);
    let words = theme::note(cx).line_height(px(20.)).child(said);
    let words = words.children(more.map(|more| div().child(more)));
    marked(Icon::new(sign), cx.theme().muted_foreground, words)
        .py(px(8.))
        .into_any_element()
}

/// Who wrote the message under it, if that was an agent.
fn from(who: &'static str, cx: &App) -> Div {
    aside(Extra::Bot, who, cx).mt(BEFORE).pb(px(4.))
}

/// The box of such a message. Only what the user wrote is filled.
fn theirs(message: Div, cx: &App) -> Div {
    let theme = cx.theme();
    message
        .border_color(theme.border)
        .text_color(theme.sidebar_foreground)
}

/// How a turn ended, when it was not simply done. A subagent cannot be
/// told to go on.
fn ended(outcome: &Outcome, subagent: bool, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let (icon, color, text): (_, _, SharedString) = match outcome {
        Outcome::Failed { .. } => (
            Icon::new(IconName::CircleX),
            theme.danger,
            words::over(outcome).into(),
        ),
        Outcome::Limit if subagent => (
            Icon::new(IconName::CircleAlert),
            theme.warning,
            "Stopped, as it kept repeating the same step.".into(),
        ),
        Outcome::Limit => (
            Icon::new(IconName::CircleAlert),
            theme.warning,
            words::over(outcome).into(),
        ),
        Outcome::Stopped | Outcome::Done => (
            Icon::new(Extra::CircleStop),
            theme.muted_foreground,
            words::over(outcome).into(),
        ),
    };
    // What the user can do something about has to be read.
    let bright = match outcome {
        Outcome::Failed { .. } | Outcome::Limit => theme.foreground,
        Outcome::Stopped | Outcome::Done => theme.muted_foreground,
    };
    let words = div().text_sm().line_height(px(20.)).text_color(bright);
    marked(icon, color, words.child(text))
        .py(px(6.))
        .into_any_element()
}

impl Render for Transcript {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity().downgrade();
        let drawn = this.clone();
        // MCP servers that are not there while the run works or asks.
        let missing: Vec<String> = self
            .runs
            .mcp_status(&self.run)
            .into_iter()
            .filter_map(|(name, status)| {
                let name = runner_core::tools::visible(&name);
                match status {
                    Status::Ready(_) | Status::Starting => None,
                    Status::SignIn => Some(format!("To use {name}, sign in to it under Plugins.")),
                    Status::Failed(why) => {
                        let why = words::quoted(&why);
                        Some(format!("The MCP server {name} is not available: {why}"))
                    }
                }
            })
            .collect();
        let scroller = MessageScroller::new(
            "transcript",
            self.scroller.clone(),
            move |at, window, cx| {
                this.update(cx, |this, cx| this.render_row(at, window, cx))
                    .unwrap_or_else(|_| div().into_any_element())
            },
        )
        // Each row has its own edges, and the room it needs.
        .with_row_style(StyleRefinement::default().px_0().pb_0())
        .with_list_style(StyleRefinement::default().pt(px(8.)).pb(px(20.)))
        .with_jump_button_renderer(|button| button.small().accessibility_label("Jump to latest"));
        // Nothing may lie over a question or its buttons.
        let top = self.scroller.read(cx).logical_scroll_top().item_ix;
        let asking = self
            .rows
            .iter()
            .skip(top)
            .take(4)
            .any(|row| matches!(row, Row::Tool(tool) if tool.question.is_some()));
        let scroller = match asking {
            true => scroller.jump_button(false),
            // A pane the user is not in is darker.
            false => scroller.with_bottom_fade(match self.aside {
                true => cx.theme().sidebar,
                false => cx.theme().background,
            }),
        };
        // What a subagent cannot use is the run's to say.
        let missing = match self.of {
            Some(_) => Vec::new(),
            None => missing,
        };
        v_flex()
            .size_full()
            .when(self.loading, |this| {
                this.child(
                    self.column().pt(px(16.)).child(
                        theme::note(cx)
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(mark(Spinner::new().xsmall()))
                            .child("Loading the conversation…"),
                    ),
                )
            })
            .child(div().flex_1().min_h_0().child(scroller).on_prepaint(
                move |place, window, cx| {
                    drawn
                        .update(cx, |this, cx| this.drawn_in(place.size, window, cx))
                        .ok();
                },
            ))
            .when(!missing.is_empty(), |this| {
                let warning = cx.theme().warning;
                let missing = missing.into_iter().map(|text| {
                    let words = theme::note(cx).line_height(px(20.)).child(text);
                    marked(Icon::new(Extra::Plug), warning, words)
                });
                this.child(self.column().pt(px(4.)).children(missing))
            })
    }
}

/// What the user wrote that the agent has not read.
impl Transcript {
    /// The messages that the agent reads only after its step.
    pub fn queued(&self) -> &[SharedString] {
        match self.sent {
            0 => &self.waiting,
            _ => &[],
        }
    }

    /// Have those the agent is about to read be the last rows.
    fn show_sent(&mut self, cx: &mut Context<Self>) {
        // A subagent has what is written to it in its conversation at once.
        if self.in_turn && self.of.is_none() {
            return;
        }
        for text in self.waiting.clone() {
            self.push(Row::User(text, Vec::new(), 0), cx);
            self.sent += 1;
        }
    }

    /// Take them out again: what comes now may go before them.
    fn hide_sent(&mut self, cx: &mut Context<Self>) {
        if self.sent > 0 {
            let at = self.rows.len() - std::mem::take(&mut self.sent);
            self.cut(at, cx);
        }
    }

    fn was_read(&mut self, text: &str) {
        if let Some(at) = self.waiting.iter().position(|waiting| waiting == text) {
            self.waiting.remove(at);
        }
    }

    /// Take out the message at `at` of those queued, as the user takes it back.
    pub fn take_out(&mut self, at: usize, cx: &mut Context<Self>) -> Option<SharedString> {
        cx.notify();
        (at < self.queued().len()).then(|| self.waiting.remove(at))
    }

    /// It could not be taken back.
    pub fn put_back(&mut self, at: usize, text: SharedString, cx: &mut Context<Self>) {
        if !self.waiting.contains(&text) {
            self.waiting.insert(at.min(self.waiting.len()), text);
        }
        cx.notify();
    }

    /// Show `text`, which the user sent to this subagent, as not read yet,
    /// until it comes back as theirs; or no longer, if it did not go.
    pub fn expect(&mut self, text: &str, sent: bool, cx: &mut Context<Self>) {
        self.hide_sent(cx);
        match sent {
            true => self.waiting.push(text.to_owned().into()),
            false => self.was_read(text),
        }
        self.show_sent(cx);
        cx.notify();
    }

    /// Whether the agent has messages to read that the user could have it read
    /// now. If so, they do from now on.
    pub fn hurry(&mut self, cx: &mut Context<Self>) -> bool {
        let can = self.at_work && !self.queued().is_empty();
        self.hurried |= can;
        cx.notify();
        can
    }

    pub fn hurried(&self) -> bool {
        self.hurried
    }

    /// That failed.
    pub fn not_hurried(&mut self, cx: &mut Context<Self>) {
        self.hurried = false;
        cx.notify();
    }
}

/// Whether a plan set in the turn `set` is among what goes on in the turn
/// `now`: while some of it is left, and once all is done, until the user's
/// next message.
fn goes_on(steps: &[plan::Step], set: usize, now: usize) -> bool {
    set == now
        || steps
            .iter()
            .any(|step| step.status != plan::Status::Completed)
}

#[cfg(test)]
mod tests {
    use runner_core::event::{Call, Event, Outcome, Sender};
    use runner_core::plan;
    use serde_json::json;

    use super::{Kept, Of, goes_on, heading, latest_words};

    #[test]
    fn a_plan_that_is_done_stays_until_the_next_message() {
        let step = |status| plan::Step {
            step: "Fix it".into(),
            status,
        };
        let done = [step(plan::Status::Completed)];
        assert!(goes_on(&done, 2, 2));
        assert!(!goes_on(&done, 2, 3), "it is finished");
        let left = [step(plan::Status::Completed), step(plan::Status::Pending)];
        assert!(goes_on(&left, 2, 5));
    }

    #[test]
    fn a_subagents_conversation_is_what_it_saved() {
        let theirs = |id: &str, event: Event, mine: bool| Event::Subagent {
            call_id: id.into(),
            event: Box::new(event),
            from: match mine {
                true => Sender::User,
                false => Sender::Itself,
            },
        };
        let mut of = Of {
            call: "a".into(),
            over: false,
        };
        let task = Event::user("Do it.");
        assert_eq!(
            of.theirs(theirs("a", task.clone(), false)),
            Some((task, Sender::Itself))
        );
        assert_eq!(of.theirs(theirs("b", Event::user("Not its."), false)), None);
        assert_eq!(of.theirs(Event::user("The run's.")), None);
        let done = Event::Finished {
            outcome: Outcome::Done,
        };
        assert!(of.theirs(theirs("a", done, false)).is_some());
        assert!(of.over, "it rests");
        let mine = Event::user("Look again.");
        assert_eq!(
            of.theirs(theirs("a", mine.clone(), true)),
            Some((mine, Sender::User))
        );
        assert!(!of.over, "woken");
    }

    #[test]
    fn the_plan_shown_is_that_of_what_undoing_leaves() {
        let planned = |step: &str| Event::Assistant {
            text: "On it.".into(),
            calls: vec![Call {
                id: "p".into(),
                name: plan::TOOL.into(),
                arguments: json!({"plan": [{"step": step, "status": "in_progress"}]}),
            }],
            usage: Default::default(),
            compacted: false,
            paused: false,
            native: serde_json::Value::Null,
        };
        let finished = || Event::Finished {
            outcome: Outcome::Done,
        };
        let undone = |from| Event::Undone {
            from,
            files: Vec::new(),
            tree: None,
        };
        let step = |plan: Option<Option<Vec<plan::Step>>>| {
            plan.map(|plan| plan.map(|plan| plan[0].step.clone()))
        };
        let mut kept = Kept::default();
        for event in [
            Event::user("one"),
            planned("first"),
            finished(),
            Event::user("two"),
            planned("second"),
            finished(),
        ] {
            assert_eq!(kept.saved(&event), None, "only undoing changes it here");
        }
        assert_eq!(step(kept.saved(&undone(4))), Some(Some("first".into())));
        assert_eq!(
            step(kept.saved(&Event::Redone)),
            Some(Some("second".into()))
        );
        assert_eq!(step(kept.saved(&undone(1))), Some(None));
    }

    #[test]
    fn thinking_is_told_by_its_latest_title_and_words() {
        let thinking = "**Reading the code**\n\nIt starts in main.\n\n**Planning the fix**\n\nThe\nloop  ends early.";
        assert_eq!(heading(thinking).as_deref(), Some("Planning the fix"));
        assert_eq!(latest_words(thinking), "The loop ends early.");
        assert_eq!(heading("No titles here."), None);
        assert_eq!(heading("**Half"), None);
        assert_eq!(latest_words("**Only a title**"), "");
    }
}
