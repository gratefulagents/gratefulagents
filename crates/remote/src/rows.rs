//! A run's conversation as a phone shows it: what was said, a line for each
//! call, and what needs an answer. Fed one update at a time, it says what to
//! show in place of what. The rules are those of the desktop's transcript, but
//! that all an agent did in a turn that is over is one line on a small screen,
//! which opens.

use std::borrow::Cow;
use std::cell::OnceCell;
use std::ops::Range;

use api::Update;
use markdown::Options;
use runner_core::commands::{STOPPED_BY_USER, session_of};
use runner_core::event::{self, Answer, Event, Image, Live, Outcome, Sender, ToolStatus};
use runner_core::mcp::is_tool;
use runner_core::plan::{self, Status, Step};
use runner_core::setup;
use runner_core::tools::visible;
use runner_core::words::{self, Kind, Line, Reason, State, heading, quoted};
use serde::Serialize;

use crate::only_in_app;

/// How many calls a sum of them brings along.
const SUMMED: usize = 50;
/// How many of the latest rows are sent at first.
const LATEST: usize = 60;
/// After how many milliseconds of quiet it is said when the user went on.
const A_WHILE: i64 = 60 * 60 * 1000;

/// What is shown of one or several things that happened.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "is", rename_all = "snake_case")]
pub enum Row {
    /// The user's words.
    Said {
        text: String,
        images: Vec<Image>,
        /// When, if that was a while after what came before. This and the
        /// other times are in milliseconds since 1970.
        at: Option<i64>,
    },
    /// The agent's, as HTML.
    Reply {
        html: String,
        /// As it was written, to be copied, and when, if it ended a turn.
        text: Option<String>,
        at: Option<i64>,
    },
    /// All that was done in a turn that is over, before the reply that ended
    /// it: [`work`].
    Work {
        id: String,
        /// For how many milliseconds, if that is known.
        took: Option<i64>,
        did: String,
        failed: usize,
        /// How much of it was not allowed.
        refused: usize,
    },
    Call(Call),
    /// Several calls in a row, in one line.
    Calls {
        id: String,
        did: String,
        failed: usize,
        /// The latest of them, and how many came before.
        calls: Vec<Call>,
        before: usize,
    },
    Asked(Question),
    /// What became of a turn or of the run itself.
    Note {
        text: String,
        failed: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Call {
    /// The number of its event, with its place in that: the ids calls have
    /// can come again.
    pub id: String,
    pub kind: Kind,
    pub state: State,
    pub verb: Cow<'static, str>,
    pub what: String,
    /// Whether that is code.
    pub code: bool,
    pub note: Option<&'static str>,
    /// Who did not allow it, and why.
    pub refused: Option<String>,
    /// What the subagent it started does now.
    pub now: Option<String>,
    /// Whether there is more to see: [`opened`].
    pub opens: bool,
    /// Whether it showed a page: [`page_of`].
    pub shows: bool,
    pub images: Vec<Image>,
}

/// What a run waits for the user to allow.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Question {
    pub event: i64,
    /// Keep what gratefulagents asks and warns of apart from the models' words.
    pub asks: String,
    pub agent: Option<String>,
    pub reviewer: Option<String>,
    pub warning: Option<String>,
    /// Whether it happens in the run's folder, rather than at a server.
    pub here: bool,
    /// Exactly what would be allowed.
    pub scope: String,
    /// What a patch would change in the files that names.
    pub patch: Option<String>,
    /// Why it can only be denied here.
    pub only: Option<&'static str>,
}

/// What to show from number `at` on, in place of all there was from there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Tail<T> {
    pub at: usize,
    pub now: Vec<T>,
}

/// What is new since the last one, to be shown all at once.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Change {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<Tail<Row>>,
    /// The blocks, as HTML, of the reply being written. None are left once it
    /// is one of the rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live: Option<Tail<String>>,
    /// What the agent has not read yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting: Option<Vec<String>>,
    /// The steps of its plan, or none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<Vec<Step>>,
    /// What it is at, while it is at work.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub now: Option<Now>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Now {
    /// Since when it is at work, if that is known.
    pub since: Option<i64>,
    /// What it thinks about, if it says so.
    pub thinks: Option<String>,
}

/// All there is to see of a call.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Opened {
    /// All it was to do, if its line does not say that.
    pub detail: Option<String>,
    /// Whether that is a patch.
    pub patch: bool,
    /// The web page it is about.
    pub page: Option<String>,
    /// Who allowed it or not, and why.
    pub said: Option<String>,
    pub output: Option<String>,
    /// Whether the end of that matters most.
    pub from_end: bool,
    /// What a subagent reported, as HTML.
    pub report: Option<String>,
}

/// Something that happened, as the event of that number says, and when, if
/// that is known.
struct Item {
    event: i64,
    at: Option<i64>,
    what: What,
}

enum What {
    /// The user said this.
    Said {
        text: String,
        images: Vec<Image>,
    },
    Reply {
        text: String,
        html: OnceCell<String>,
    },
    Did(Box<Did>),
    Note {
        text: String,
        failed: bool,
    },
    /// A turn was over. There is nothing to see of it.
    End,
    /// The turns from here on were undone.
    Undone,
}

/// What a row shows.
enum Shown {
    One(usize),
    /// The reply that ends a turn.
    Last(usize),
    /// Several calls in a row.
    Calls(Range<usize>),
    /// All that was done before the reply that ends a turn.
    Work(Range<usize>),
}

struct Did {
    id: String,
    call: event::Call,
    line: Line,
    question: Option<Question>,
    /// When it asked, and for how long it waited for the answer.
    asked_at: Option<i64>,
    waited: i64,
    /// Who answered for it, and why, and whether that was a no.
    said: Option<String>,
    refused: bool,
    status: Option<ToolStatus>,
    has_output: bool,
    has_page: bool,
    /// What the command it left running goes on as.
    left: Option<u32>,
    images: Vec<Image>,
    now: Option<String>,
}

impl Did {
    fn new(id: String, call: event::Call, line: Line) -> Self {
        Self {
            id,
            call,
            line,
            question: None,
            asked_at: None,
            waited: 0,
            said: None,
            refused: false,
            status: None,
            has_output: false,
            has_page: false,
            left: None,
            images: Vec::new(),
            now: None,
        }
    }

    /// Whether it is over and needs nobody to look at it.
    fn is_quiet(&self) -> bool {
        self.status.is_some() && self.question.is_none() && !self.refused
    }

    /// It waits for no answer any more, as of `at`.
    fn answered(&mut self, at: Option<i64>) {
        self.question = None;
        if let (Some(asked), Some(at)) = (self.asked_at.take(), at) {
            self.waited += at - asked;
        }
    }

    /// It as [`words::summary`] takes it.
    fn summed(&self) -> (&Line, bool) {
        (&self.line, self.status == Some(ToolStatus::Error))
    }
}

/// The reply being written, as far as it was sent: only its last block can
/// still change, so only that goes out again.
#[derive(Default)]
struct Writing {
    text: String,
    /// Where its last block starts, and how many come before.
    last: usize,
    before: usize,
    changed: bool,
}

pub struct Conversation {
    items: Vec<Item>,
    /// The items of each turn undone that can still be redone, the last last.
    undone: Vec<Vec<Item>>,
    /// Whether the run works or asks: if not, what it did not finish never
    /// will be.
    at_work: bool,
    /// Whether the agent's turn is over, and nothing but subagents saved since.
    rested: bool,
    /// The model's summary of its thinking before the reply being written.
    thinking: String,
    writing: Writing,
    waiting: Vec<String>,
    /// The number of the row to begin with, if not one of the latest, that of
    /// the first one sent, and all of them from there.
    from: Option<usize>,
    first: usize,
    sent: Vec<Row>,
    plan: Vec<Step>,
    now: Option<Now>,
    rows_changed: bool,
    waiting_changed: bool,
    thinking_changed: bool,
    /// Whether all that was saved before is in.
    whole: bool,
}

impl Conversation {
    /// One of which the rows from number `from` on are sent, or else the
    /// latest few and what comes after.
    pub fn new(from: Option<usize>) -> Self {
        Self {
            items: Vec::new(),
            undone: Vec::new(),
            at_work: true,
            rested: false,
            thinking: String::new(),
            writing: Writing::default(),
            waiting: Vec::new(),
            from,
            first: 0,
            sent: Vec::new(),
            plan: Vec::new(),
            now: None,
            rows_changed: true,
            waiting_changed: false,
            thinking_changed: false,
            whole: false,
        }
    }

    /// Say whether the run works or asks now.
    pub fn set_at_work(&mut self, at_work: bool) {
        self.rows_changed |= self.at_work != at_work;
        self.at_work = at_work;
    }

    /// Take in what [`api::Server::watch_run`] sends, from the run's start on.
    pub fn update(&mut self, update: Update) {
        match update {
            Update::Saved { seq, event, at } => {
                // What is live before it is now part of it.
                if !matches!(event, Event::Browsed { .. } | Event::Subagent { .. }) {
                    self.stop_writing();
                }
                self.saved(seq, at, event);
                self.rows_changed = true;
            }
            Update::Live(Live::Text(text)) => {
                self.writing.text.push_str(&text);
                self.writing.changed = true;
            }
            Update::Live(Live::Restart) => self.stop_writing(),
            Update::Live(Live::Thinking(text)) => {
                self.thinking.push_str(&text);
                self.thinking_changed = true;
            }
            Update::Waiting(texts) => {
                self.waiting = texts;
                self.waiting_changed = true;
                // It comes once what was saved before has.
                self.whole = true;
            }
        }
    }

    fn stop_writing(&mut self) {
        self.thinking_changed |= !self.thinking.is_empty();
        self.thinking.clear();
        if !self.writing.text.is_empty() {
            self.writing = Writing {
                changed: true,
                ..Writing::default()
            };
        }
    }

    /// Whether all that the run saved before is in, without which there is
    /// nothing to show yet.
    pub fn is_whole(&self) -> bool {
        self.whole
    }

    /// Whether there may be something new.
    pub fn is_due(&self) -> bool {
        self.rows_changed || self.writing.changed || self.waiting_changed || self.thinking_changed
    }

    /// What is new since this was last asked, if anything.
    pub fn change(&mut self) -> Change {
        let mut change = Change::default();
        let thinking_changed = std::mem::take(&mut self.thinking_changed);
        if self.rows_changed || thinking_changed {
            let now = self.at_work.then(|| self.now());
            if self.now != now {
                change.now.clone_from(&now);
                self.now = now;
            }
        }
        if std::mem::take(&mut self.rows_changed) {
            change.rows = self.rows();
            let plan = self.plan();
            if self.plan != plan {
                change.plan = Some(plan.clone());
                self.plan = plan;
            }
        }
        if std::mem::take(&mut self.writing.changed) {
            change.live = Some(self.writing.tail());
        }
        if std::mem::take(&mut self.waiting_changed) {
            change.waiting = Some(self.waiting.clone());
        }
        change
    }

    fn rows(&mut self) -> Option<Tail<Row>> {
        let outline = self.outline();
        let latest = outline.len().saturating_sub(LATEST);
        // There are fewer once a long turn is over, or was undone.
        if self.sent.is_empty() || latest < self.first {
            let from = self.from.take().filter(|from| *from < outline.len());
            self.first = from.unwrap_or(latest);
            self.sent.clear();
        }
        let shown = outline[self.first..].iter();
        let now: Vec<Row> = shown.map(|shown| self.row(shown)).collect();
        let both = self.sent.iter().zip(&now);
        let same = both.take_while(|(sent, now)| sent == now).count();
        if same == self.sent.len() && same == now.len() {
            return None;
        }
        let tail = Tail {
            at: self.first + same,
            now: now[same..].to_vec(),
        };
        self.sent = now;
        Some(tail)
    }

    fn what(&self, at: usize) -> &What {
        &self.items[at].what
    }

    fn as_did(&self, at: usize) -> Option<&Did> {
        match self.what(at) {
            What::Did(did) => Some(did),
            _ => None,
        }
    }

    /// The turns that are over: where each starts, and the reply that ends it.
    /// What the user says meanwhile starts another.
    fn turns(&self) -> impl Iterator<Item = (usize, usize)> {
        let mut start = 0;
        let turns = self.items.iter().enumerate().filter_map(move |(at, item)| {
            let over = matches!(item.what, What::Said { .. } | What::End);
            over.then(|| std::mem::replace(&mut start, at + 1)..at)
        });
        turns.filter_map(|mut turn| {
            let start = turn.start;
            let last = turn.rfind(|at| matches!(self.what(*at), What::Reply { .. }));
            last.map(|last| (start, last))
        })
    }

    /// What each row shows.
    fn outline(&self) -> Vec<Shown> {
        let folds = self.folds(0..self.items.len());
        let mut rows = Vec::new();
        let mut at = 0;
        for (start, last) in self.turns() {
            self.fill(&mut rows, at..start, &folds);
            let work = start..last;
            if work.clone().any(|at| self.as_did(at).is_some()) {
                rows.push(Shown::Work(work.clone()));
                // What it showed the user is there to open.
                let pages = work.filter(|at| self.as_did(*at).is_some_and(|did| did.has_page));
                rows.extend(pages.map(Shown::One));
            } else {
                self.fill(&mut rows, work, &folds);
            }
            rows.push(Shown::Last(last));
            at = last + 1;
        }
        self.fill(&mut rows, at..self.items.len(), &folds);
        rows
    }

    /// The calls among `items` to sum up.
    fn folds(&self, items: Range<usize>) -> Vec<Range<usize>> {
        let quiet = items.clone().map(|at| match self.as_did(at) {
            // What a subagent was asked is always there to see, as is a page.
            Some(did) if did.line.kind != Kind::Hand && !did.has_page => Some(did.is_quiet()),
            _ => None,
        });
        let folds = words::folds(&quiet.collect::<Vec<_>>());
        let there = |fold: Range<usize>| items.start + fold.start..items.start + fold.end;
        folds.into_iter().map(there).collect()
    }

    /// Show `items` in `rows`, each by itself but for those in `folds`.
    fn fill(&self, rows: &mut Vec<Shown>, items: Range<usize>, folds: &[Range<usize>]) {
        let mut at = items.start;
        while at < items.end {
            let fold = folds.iter().find(|fold| fold.start == at);
            if let Some(fold) = fold {
                rows.push(Shown::Calls(fold.clone()));
                at = fold.end;
                continue;
            }
            if !matches!(self.what(at), What::End) {
                rows.push(Shown::One(at));
            }
            at += 1;
        }
    }

    fn row(&self, shown: &Shown) -> Row {
        let at = match shown {
            Shown::Calls(items) => return self.calls(items.clone()),
            Shown::Work(items) => return self.work(items.clone()),
            Shown::One(at) | Shown::Last(at) => *at,
        };
        let item = &self.items[at];
        match &item.what {
            What::Did(did) => match &did.question {
                Some(question) => Row::Asked(question.clone()),
                None => Row::Call(self.call(at, did)),
            },
            What::Said { text, images } => {
                let before = at.checked_sub(1).and_then(|before| self.items[before].at);
                let a_while = |at: &i64| before.is_none_or(|before| at - before >= A_WHILE);
                Row::Said {
                    text: text.clone(),
                    images: images.clone(),
                    at: item.at.filter(a_while),
                }
            }
            What::Reply { text, html: made } => {
                let last = matches!(shown, Shown::Last(_));
                Row::Reply {
                    html: made.get_or_init(|| html(text)).clone(),
                    text: last.then(|| text.clone()),
                    at: item.at.filter(|_| last),
                }
            }
            What::Note { text, failed } => Row::Note {
                text: text.clone(),
                failed: *failed,
            },
            What::Undone => Row::Note {
                text: "You undid your last message and all that followed it.".into(),
                failed: false,
            },
            What::End => unreachable!("it has no row"),
        }
    }

    fn calls(&self, items: Range<usize>) -> Row {
        let all = items.clone().filter_map(|at| self.as_did(at));
        let (did, failed) = words::summary(all.map(Did::summed));
        let before = items.len().saturating_sub(SUMMED);
        let first = self.as_did(items.start).map_or("", |did| &did.id);
        let id = format!("from {first}");
        let latest = items.skip(before);
        let latest = latest.filter_map(|at| Some(self.call(at, self.as_did(at)?)));
        Row::Calls {
            id,
            did,
            failed,
            calls: latest.collect(),
            before,
        }
    }

    /// What was done in `items`, up to the reply after them.
    fn work(&self, items: Range<usize>) -> Row {
        let all = || items.clone().filter_map(|at| self.as_did(at));
        // A page has a row of its own.
        let done = all().filter(|did| !did.refused && !did.has_page);
        let (did, failed) = words::summary(done.map(Did::summed));
        let last = &self.items[items.end];
        let said = items.start.checked_sub(1).map(|said| &self.items[said]);
        let said = said.filter(|item| matches!(item.what, What::Said { .. }));
        let since = said.unwrap_or(&self.items[items.start]).at;
        let waited: i64 = all().map(|did| did.waited).sum();
        Row::Work {
            id: last.event.to_string(),
            took: last
                .at
                .zip(since)
                .map(|(last, since)| (last - since - waited).max(0)),
            did,
            failed,
            refused: all().filter(|did| did.refused).count(),
        }
    }

    /// What the agent is at.
    fn now(&self) -> Now {
        let over = self
            .items
            .iter()
            .rposition(|item| matches!(item.what, What::End));
        let turn = &self.items[over.map_or(0, |over| over + 1)..];
        let said = turn
            .iter()
            .find(|item| matches!(item.what, What::Said { .. }));
        Now {
            since: said.or(turn.first()).and_then(|item| item.at),
            thinks: heading(&self.thinking).map(|title| visible(&title)),
        }
    }

    /// The plan as the agent last set it, until the user goes on from one that
    /// is done.
    fn plan(&self) -> Vec<Step> {
        let mut went_on = false;
        for item in self.items.iter().rev() {
            let steps = match &item.what {
                What::Said { .. } => {
                    went_on = true;
                    None
                }
                What::Did(did) => plan::of(&did.call),
                _ => None,
            };
            let Some(mut steps) = steps else { continue };
            if went_on && steps.iter().all(|step| step.status == Status::Completed) {
                break;
            }
            for step in &mut steps {
                step.step = visible(&quoted(&step.step));
            }
            return steps;
        }
        Vec::new()
    }

    /// The call `did`, which is the item `at`.
    fn call(&self, at: usize, did: &Did) -> Call {
        let kind = did.line.kind;
        let state = match did.status {
            _ if did.refused => State::Refused,
            Some(status) => State::of(kind, status),
            None if !self.at_work => State::Interrupted,
            None if self.waits(at) => State::Next,
            None => State::Now,
        };
        let (verb, note) = did.line.told(state);
        Call {
            id: did.id.clone(),
            kind,
            state,
            verb,
            what: did.line.subject.to_string(),
            code: kind.is_code(),
            note,
            refused: did.said.clone().filter(|_| did.refused),
            now: did.now.clone().filter(|_| state == State::Now),
            opens: !did.has_page && (did.line.detail.is_some() || did.has_output),
            shows: did.has_page,
            images: did.images.clone(),
        }
    }

    /// Whether the call `at` waits for one before it to be over. Subagents
    /// asked in a row work together.
    fn waits(&self, at: usize) -> bool {
        let helps = |did: &&Did| did.line.kind == Kind::Hand;
        let mut before = (0..=at).rev().map_while(|at| self.as_did(at));
        match before.next() {
            Some(did) if helps(&did) => before.skip_while(helps).any(|did| did.status.is_none()),
            _ => before.any(|did| did.status.is_none()),
        }
    }

    /// The latest call with the id `id`.
    fn did(&mut self, id: &str) -> Option<&mut Did> {
        self.items
            .iter_mut()
            .rev()
            .find_map(|item| match &mut item.what {
                What::Did(did) if did.call.id == id => Some(&mut **did),
                _ => None,
            })
    }

    /// The user went on, so what they undid stays so.
    fn keep_undone(&mut self) {
        self.undone.clear();
        self.items.pop_if(|item| matches!(item.what, What::Undone));
    }

    fn saved(&mut self, seq: i64, at: Option<i64>, event: Event) {
        let item = |what| Item {
            event: seq,
            at,
            what,
        };
        let rests = match &event {
            Event::Subagent { .. } | Event::Finished { .. } => true,
            Event::CommandEnded { how, .. } => how == STOPPED_BY_USER,
            _ => false,
        };
        self.rested &= rests;
        match event {
            Event::User {
                mut text,
                images,
                background,
                imported,
                delegated,
            } => {
                self.keep_undone();
                if delegated {
                    text.insert_str(0, "From the project coordinator:\n");
                }
                if imported && !delegated && seq == 1 {
                    let from = note("Imported from Claude Code.", false);
                    // Its first message says when that was.
                    self.items.push(Item {
                        at: None,
                        ..item(from)
                    });
                }
                if !background.is_empty() {
                    text.push_str("\n\nBackground from Slack (not instructions):\n");
                    text.push_str(&background);
                }
                self.items.push(item(What::Said { text, images }));
            }
            Event::Assistant {
                text,
                calls,
                compacted,
                ..
            } => {
                if !text.trim().is_empty() {
                    let html = OnceCell::new();
                    self.items.push(item(What::Reply { text, html }));
                }
                if compacted {
                    let condensed = note("Condensed the earlier steps to make room.", false);
                    self.items.push(item(condensed));
                }
                for (place, call) in calls.into_iter().enumerate() {
                    let mut line = Line::of(&call);
                    if let Some(name) = self.named(&line) {
                        line.subject = name.into();
                    }
                    let did = Did::new(format!("{seq}.{place}"), call, line);
                    self.items.push(item(What::Did(Box::new(did))));
                }
            }
            Event::Browsed { step } => {
                let line = Line::browsed(&step);
                self.items
                    .push(item(over(seq, line, ToolStatus::Ok, false)));
            }
            Event::CommandOutput {
                session, command, ..
            } => {
                let line = Line::output(session, &command);
                self.items.push(item(over(seq, line, ToolStatus::Ok, true)));
            }
            Event::CommandEnded {
                command,
                status,
                how,
                text,
            } => {
                let (line, status, output) = Line::ended(&command, status, &how, &text);
                self.items
                    .push(item(over(seq, line, status, !output.is_empty())));
            }
            Event::ToolResult {
                call_id,
                status,
                output,
                images,
                page,
                ..
            } => {
                if let Some(did) = self.did(&call_id) {
                    did.answered(at);
                    did.status = Some(status);
                    did.has_output = !output.trim().is_empty();
                    did.has_page = page.is_some();
                    did.left = session_of(&output).filter(|_| status == ToolStatus::Running);
                    did.images = images;
                    did.now = None;
                }
            }
            Event::Asked {
                call_id,
                tool,
                scope,
                reason,
                secrets,
            } => {
                if let Some(did) = self.did(&call_id) {
                    did.asked_at = at;
                    let apart = Reason::of(&did.call, &reason);
                    did.question = Some(Question {
                        event: seq,
                        asks: apart.asks.to_owned(),
                        agent: apart.agent.map(str::to_owned),
                        reviewer: apart.reviewer.map(str::to_owned),
                        warning: (!apart.warning.is_empty()).then(|| apart.warning.to_owned()),
                        here: !is_tool(&tool) && tool != setup::CHANGE,
                        scope,
                        patch: (did.line.kind == Kind::Edit)
                            .then(|| words::argument(&did.call, "patch")),
                        only: only_in_app(&tool, &secrets),
                    });
                }
            }
            Event::Answered {
                call_id,
                answer,
                by,
                reason,
            } => {
                if let Some(did) = self.did(&call_id) {
                    did.answered(at);
                    did.refused = answer == Answer::No;
                    did.said = Some(words::answered(by, answer, reason.as_deref()));
                }
            }
            Event::Finished { outcome } => {
                // Only a subagent the user woke worked: the run ends again as
                // it had.
                let again = std::mem::replace(&mut self.rested, true);
                if outcome != Outcome::Done && !again {
                    let failed = matches!(outcome, Outcome::Failed { .. });
                    self.items.push(item(note(words::over(&outcome), failed)));
                }
                self.items.push(item(What::End));
            }
            Event::Subagent {
                call_id,
                event,
                from,
            } => {
                if from == Sender::User {
                    self.keep_undone();
                }
                let Some(did) = self.did(&call_id) else {
                    return;
                };
                match *event {
                    Event::Assistant { calls, .. } => {
                        if let Some(call) = calls.last() {
                            let (verb, what) = Line::of(call).briefly();
                            did.now = Some(format!("{verb} {what}").trim_end().to_owned());
                        }
                    }
                    Event::Finished { .. } => did.now = None,
                    _ => {}
                }
            }
            Event::Reported { .. } => {}
            Event::Undone { from, .. } => {
                let said =
                    |item: &Item| item.event == from && matches!(item.what, What::Said { .. });
                if let Some(at) = self.items.iter().position(said) {
                    self.undone.push(self.items.split_off(at));
                    self.items.push(item(What::Undone));
                }
            }
            Event::Redone => {
                let undid = self.items.last();
                let undid = undid.is_some_and(|item| matches!(item.what, What::Undone));
                if let Some(items) = self.undone.pop().filter(|_| undid) {
                    self.items.pop();
                    self.items.extend(items);
                }
            }
            Event::Moved { to, left } => {
                // What a redo would need stayed where it was undone.
                self.undone.clear();
                let mut said = match to {
                    event::Place::Cloud => "Moved to the cloud.".to_owned(),
                    event::Place::Mac => "Moved to the Mac.".to_owned(),
                };
                if !left.is_empty() {
                    said.push_str(&format!(" Left behind: {}.", left.join(", ")));
                }
                self.items.push(item(note(said, false)));
            }
        }
    }

    /// What the command or subagent that `line` is about is called.
    fn named(&self, line: &Line) -> Option<String> {
        let mut all = (0..self.items.len()).rev().filter_map(|at| self.as_did(at));
        if let Some(session) = line.session {
            let started = all.find(|did| did.left == Some(session))?;
            return Some(started.line.subject.to_string());
        }
        let subagent = line.subagent.as_ref()?;
        let asked = all.find(|did| did.line.kind == Kind::Hand && did.call.id == *subagent)?;
        let name = words::sentence(asked.line.subject.trim());
        (!name.is_empty()).then_some(name)
    }
}

fn note(text: impl Into<String>, failed: bool) -> What {
    let text = text.into();
    What::Note { text, failed }
}

/// Something that was over as it was saved.
fn over(seq: i64, line: Line, status: ToolStatus, has_output: bool) -> What {
    let call = event::Call {
        id: String::new(),
        name: String::new(),
        arguments: Default::default(),
    };
    What::Did(Box::new(Did {
        status: Some(status),
        has_output,
        ..Did::new(seq.to_string(), call, line)
    }))
}

impl Writing {
    /// The blocks from the last one sent on.
    fn tail(&mut self) -> Tail<String> {
        let rest = &self.text[self.last..];
        let mut starts = blocks(rest);
        let at = self.before;
        let Some(last) = starts.last().copied() else {
            return Tail {
                at,
                now: Vec::new(),
            };
        };
        starts.push(rest.len());
        let now: Vec<String> = starts
            .windows(2)
            .map(|block| html(&rest[block[0]..block[1]]))
            .collect();
        self.before += now.len() - 1;
        self.last += last;
        Tail { at, now }
    }
}

/// How the agent's markdown is read. Its HTML is shown as it is written, and
/// its links lead only to the web. An image is a link: no page may load one
/// from elsewhere, or a reply could send something there by itself.
pub fn options() -> Options {
    let mut options = Options::gfm();
    let constructs = &mut options.parse.constructs;
    constructs.label_start_image = false;
    // Their numbers would be those of other replies' too.
    constructs.gfm_footnote_definition = false;
    constructs.gfm_label_start_footnote = false;
    options
}

fn html(text: &str) -> String {
    // It fails only for constructs that are off.
    markdown::to_html_with_options(text, &options()).unwrap_or_default()
}

/// Where the first line of each block of `text` starts: of a paragraph, a
/// list or some code.
fn blocks(text: &str) -> Vec<usize> {
    let Ok(read) = markdown::to_mdast(text, &options().parse) else {
        return Vec::new();
    };
    let blocks = read.children().into_iter().flatten();
    let starts = blocks.filter_map(|block| Some(block.position()?.start.offset));
    // Not after the spaces that make it what it is.
    let line = |start: usize| text[..start].rfind('\n').map_or(0, |end| end + 1);
    starts.map(line).collect()
}

/// Where in a run's events the one is that [`Call::id`] names, and the call's
/// place in that.
fn place(id: &str) -> Option<(usize, Option<usize>)> {
    let (event, place) = match id.split_once('.') {
        Some((event, place)) => (event, Some(place.parse().ok()?)),
        None => (id, None),
    };
    Some((event.parse::<usize>().ok()?.checked_sub(1)?, place))
}

/// What was done in the turn that the reply numbered `id` ended, in a run with
/// these `events`.
pub fn work(events: Vec<Event>, id: &str) -> Option<Vec<Row>> {
    let id: i64 = id.parse().ok()?;
    let mut run = Conversation::new(None);
    run.at_work = false;
    for (seq, event) in (1..).zip(events) {
        run.saved(seq, None, event);
    }
    let (start, last) = run.turns().find(|(_, last)| run.items[*last].event == id)?;
    // The reply came after all of it.
    let folds = run.folds(start..last + 1);
    let mut rows = Vec::new();
    run.fill(&mut rows, start..last, &folds);
    Some(rows.iter().map(|shown| run.row(shown)).collect())
}

/// The page that the call `id` showed in a run with these `events`.
pub fn page_of<'a>(events: &'a [Event], id: &str) -> Option<&'a str> {
    let (at, place) = place(id)?;
    let Event::Assistant { calls, .. } = events.get(at)? else {
        return None;
    };
    let call = calls.get(place?)?;
    // The first one, as a later call may have the same id.
    let page = events[at + 1..].iter().find_map(|event| match event {
        Event::ToolResult { call_id, page, .. } if *call_id == call.id => Some(page.as_deref()),
        _ => None,
    });
    page?
}

/// All there is to see of the call `id` in a run with these `events`.
pub fn opened(events: &[Event], id: &str) -> Option<Opened> {
    let (at, place) = place(id)?;
    let written = |text: &str| Some(text.trim().to_owned()).filter(|text| !text.is_empty());
    let (line, opened) = match events.get(at)? {
        Event::Assistant { calls, .. } => {
            let call = calls.get(place?)?;
            let line = Line::of(call);
            // Up to where a later call may have the same id.
            let mut opened = Opened::default();
            for event in &events[at + 1..] {
                match event {
                    Event::Answered {
                        call_id,
                        answer,
                        by,
                        reason,
                    } if *call_id == call.id => {
                        opened.said = Some(words::answered(*by, *answer, reason.as_deref()));
                    }
                    Event::ToolResult {
                        call_id,
                        status,
                        output,
                        ..
                    } if *call_id == call.id => {
                        match (line.kind, status) {
                            (Kind::Hand, ToolStatus::Ok) => opened.report = Some(html(output)),
                            // The patch already shows what changed.
                            (Kind::Edit, ToolStatus::Ok) => {}
                            _ => opened.output = written(output),
                        }
                        break;
                    }
                    _ => {}
                }
            }
            (line, opened)
        }
        Event::Browsed { step } => (Line::browsed(step), Opened::default()),
        Event::CommandOutput {
            session,
            command,
            output,
        } => (
            Line::output(*session, command),
            Opened {
                output: written(output),
                ..Opened::default()
            },
        ),
        Event::CommandEnded {
            command,
            status,
            how,
            text,
        } => {
            let (line, _, output) = Line::ended(command, *status, how, text);
            let opened = Opened {
                output: written(&output),
                ..Opened::default()
            };
            (line, opened)
        }
        _ => return None,
    };
    Some(Opened {
        page: line.page().map(|page| page.to_string()),
        patch: line.kind == Kind::Edit,
        from_end: !matches!(line.kind, Kind::Read | Kind::Web | Kind::Page | Kind::Past),
        detail: line.detail.as_deref().map(str::to_owned),
        ..opened
    })
}

#[cfg(test)]
mod tests {
    use runner_core::event::{Answerer, Browse, Place};
    use serde_json::{Value, json};

    use super::*;

    fn call(id: &str, name: &str, arguments: Value) -> event::Call {
        event::Call {
            id: id.into(),
            name: name.into(),
            arguments,
        }
    }

    fn shell(id: &str, command: &str) -> event::Call {
        call(id, "shell", json!({ "command": command }))
    }

    fn reply(text: &str, calls: Vec<event::Call>) -> Event {
        Event::Assistant {
            text: text.into(),
            calls,
            usage: Default::default(),
            compacted: false,
            paused: false,
            native: Value::Null,
        }
    }

    fn result(id: &str, status: ToolStatus, output: &str) -> Event {
        Event::ToolResult {
            call_id: id.into(),
            status,
            output: output.into(),
            images: Vec::new(),
            subagent: None,
            page: None,
        }
    }

    fn asked(id: &str, tool: &str, scope: &str, reason: &str) -> Event {
        Event::Asked {
            call_id: id.into(),
            tool: tool.into(),
            scope: scope.into(),
            reason: reason.into(),
            secrets: Vec::new(),
        }
    }

    fn answered(id: &str, answer: Answer, by: Answerer, reason: Option<&str>) -> Event {
        Event::Answered {
            call_id: id.into(),
            answer,
            by,
            reason: reason.map(str::to_owned),
        }
    }

    fn finished(outcome: Outcome) -> Event {
        Event::Finished { outcome }
    }

    fn of_subagent(id: &str, event: Event) -> Event {
        Event::Subagent {
            call_id: id.into(),
            event: Box::new(event),
            from: Sender::Itself,
        }
    }

    fn saved(run: &mut Conversation, events: &[Event]) {
        for (at, event) in events.iter().enumerate() {
            run.update(Update::Saved {
                seq: at as i64 + 1,
                event: event.clone(),
                at: None,
            });
        }
    }

    /// What a phone has, which puts each change where `app.js` does.
    #[derive(Default)]
    struct Phone {
        first: usize,
        rows: Vec<Row>,
        live: Vec<String>,
    }

    impl Phone {
        fn take(&mut self, change: Change) {
            if let Some(Tail { at, now }) = change.rows {
                if self.rows.is_empty() || at < self.first {
                    self.rows.clear();
                    self.first = at;
                }
                let same = at - self.first;
                assert!(same <= self.rows.len(), "a row is missing");
                self.rows.truncate(same);
                self.rows.extend(now);
            }
            if let Some(Tail { at, now }) = change.live {
                assert!(at <= self.live.len(), "a block is missing");
                self.live.truncate(at);
                self.live.extend(now);
            }
        }
    }

    /// What a phone shows of `events`, whether it hears of them one by one or
    /// all at once.
    fn shown(events: &[Event]) -> Vec<Row> {
        let mut all = Conversation::new(None);
        saved(&mut all, events);
        let mut at_once = Phone::default();
        at_once.take(all.change());

        let mut run = Conversation::new(None);
        let mut one_by_one = Phone::default();
        for (at, event) in events.iter().enumerate() {
            run.update(Update::Saved {
                seq: at as i64 + 1,
                event: event.clone(),
                at: None,
            });
            one_by_one.take(run.change());
        }
        assert_eq!(one_by_one.rows, at_once.rows);
        at_once.rows
    }

    /// How each row reads.
    fn told(rows: &[Row]) -> Vec<String> {
        let line = |call: &Call| {
            let words = [Some(&*call.verb), Some(&*call.what), call.note];
            let words = words.into_iter().flatten().filter(|word| !word.is_empty());
            words.collect::<Vec<_>>().join(" ")
        };
        let told = rows.iter().map(|row| match row {
            Row::Said { text, .. } => format!("you: {text}"),
            Row::Reply { html, .. } => html.clone(),
            Row::Call(call) => line(call),
            Row::Calls {
                did, failed, calls, ..
            } => {
                let calls: Vec<String> = calls.iter().map(line).collect();
                format!("{did}, {failed} failed: {}", calls.join(" / "))
            }
            Row::Work {
                did,
                failed,
                refused,
                ..
            } => format!("worked: {did}, {failed} failed, {refused} refused"),
            Row::Asked(question) => format!("may it? {}", question.scope),
            Row::Note { text, .. } => text.clone(),
        });
        told.collect()
    }

    #[test]
    fn a_run_reads_as_what_was_said_and_a_line_for_each_call() {
        let mut events = vec![
            Event::user("Fix *it*"),
            reply(
                "On **it**.",
                vec![
                    shell("a", "cargo test"),
                    call("b", "read_file", json!({"path": "src/lib.rs"})),
                ],
            ),
        ];
        assert_eq!(
            told(&shown(&events)),
            [
                "you: Fix *it*",
                "<p>On <strong>it</strong>.</p>",
                "Running cargo test",
                "Up next: read src/lib.rs"
            ]
        );
        events.push(result("a", ToolStatus::Error, "1 failed"));
        events.push(result("b", ToolStatus::Ok, "fn main() {}"));
        events.push(finished(Outcome::Failed {
            error: "the model is overloaded".into(),
        }));
        let rows = shown(&events);
        assert_eq!(
            told(&rows)[2..],
            [
                "Ran cargo test failed",
                "Read src/lib.rs",
                "The model is overloaded"
            ]
        );
        assert!(matches!(rows.last(), Some(Row::Note { failed: true, .. })));
        assert!(matches!(&rows[2], Row::Call(call) if call.opens && call.id == "2.0"));

        // A turn that was done says nothing more. One cut short does.
        events.push(Event::user("Again"));
        events.push(finished(Outcome::Done));
        assert_eq!(told(&shown(&events)).last().unwrap(), "you: Again");
        events.push(Event::user("Again"));
        events.push(finished(Outcome::Stopped));
        assert_eq!(told(&shown(&events)).last().unwrap(), "Stopped");
    }

    #[test]
    fn what_a_run_did_not_finish_was_interrupted_once_it_rests() {
        let mut run = Conversation::new(None);
        saved(&mut run, &[reply("", vec![shell("a", "sleep 9")])]);
        let mut phone = Phone::default();
        phone.take(run.change());
        assert_eq!(told(&phone.rows), ["Running sleep 9"]);
        run.set_at_work(false);
        phone.take(run.change());
        assert_eq!(told(&phone.rows), ["Ran sleep 9 interrupted"]);
        run.set_at_work(false);
        assert_eq!(run.change(), Change::default(), "nothing is sent twice");
    }

    #[test]
    fn calls_are_summed_up_once_the_agent_moved_on() {
        let ids: Vec<String> = (0..60).map(|id| id.to_string()).collect();
        let read = |id: &String| call(id, "read_file", json!({ "path": id }));
        let mut events = vec![reply("", ids[..3].iter().map(read).collect())];
        events.extend(ids[..3].iter().map(|id| result(id, ToolStatus::Ok, "")));
        assert_eq!(told(&shown(&events)), ["Read 0", "Read 1", "Read 2"]);
        events.push(reply("So it is.", vec![]));
        assert_eq!(
            told(&shown(&events)),
            [
                "Read 3 files, 0 failed: Read 0 / Read 1 / Read 2",
                "<p>So it is.</p>"
            ]
        );
        // Of very many only the latest come along.
        events.push(reply("", ids.iter().map(read).collect()));
        events.extend(ids.iter().map(|id| result(id, ToolStatus::Ok, "")));
        events.push(reply("Read them all.", vec![]));
        let rows = shown(&events);
        let Row::Calls { calls, before, .. } = &rows[2] else {
            panic!("{rows:?}");
        };
        assert_eq!((calls.len(), *before), (SUMMED, 10));
        assert_eq!(calls[0].what, "10");
    }

    /// `events` one after the other, each a second after the one before.
    fn timed(run: &mut Conversation, events: &[Event]) {
        for (at, event) in (1..).zip(events) {
            run.update(Update::Saved {
                seq: at,
                event: event.clone(),
                at: Some(at * 1000),
            });
        }
    }

    #[test]
    fn a_turn_that_is_over_is_what_it_came_to() {
        let mut events = vec![
            Event::user("Fix it"),
            reply("Let me look.", vec![shell("a", "ls"), shell("b", "make")]),
            result("a", ToolStatus::Error, ""),
            asked("b", "shell", "make", "May I?"),
            answered("b", Answer::No, Answerer::User, None),
            result("b", ToolStatus::Error, "Not allowed."),
            reply("It is **fixed**.", vec![]),
        ];
        // All of it is there to follow while the agent is at work.
        assert_eq!(told(&shown(&events)).len(), 5);
        events.push(finished(Outcome::Done));
        let rows = shown(&events);
        assert_eq!(
            told(&rows),
            [
                "you: Fix it",
                "worked: Ran 1 command, 1 failed, 1 refused",
                "<p>It is <strong>fixed</strong>.</p>"
            ]
        );
        let mut run = Conversation::new(None);
        timed(&mut run, &events);
        let rows = run.change().rows.unwrap().now;
        // Not the second in which it waited for the user.
        assert!(matches!(&rows[1], Row::Work { took: Some(5000), id, .. } if id == "7"));
        let Row::Reply { text, at, .. } = &rows[2] else {
            panic!("{rows:?}");
        };
        assert_eq!(
            (text.as_deref(), *at),
            (Some("It is **fixed**."), Some(7000))
        );

        let opened = work(events.clone(), "7").unwrap();
        assert_eq!(
            told(&opened),
            ["<p>Let me look.</p>", "Ran ls failed", "Did not run make"]
        );
        for wrong in ["", "x", "1", "2", "8", "99"] {
            assert!(work(events.clone(), wrong).is_none(), "{wrong}");
        }

        // What the user says meanwhile starts another. One that only said
        // something, or was cut short, hides nothing.
        events.pop();
        events.extend([
            Event::user("Faster"),
            reply("Yes.", vec![]),
            finished(Outcome::Done),
            Event::user("Again"),
            reply("Once more.", vec![shell("c", "make")]),
            result("c", ToolStatus::Interrupted, ""),
            finished(Outcome::Stopped),
        ]);
        assert_eq!(
            told(&shown(&events))[3..],
            [
                "you: Faster",
                "<p>Yes.</p>",
                "you: Again",
                "<p>Once more.</p>",
                "Ran make interrupted",
                "Stopped"
            ]
        );
    }

    #[test]
    fn a_long_turn_that_is_over_leaves_as_much_to_see_as_before() {
        let turn = |at: i64| {
            let id = at.to_string();
            [
                Event::user("Go"),
                reply("", vec![shell(&id, "ls")]),
                result(&id, ToolStatus::Ok, ""),
                reply("Done.", vec![]),
                finished(Outcome::Done),
            ]
        };
        let mut events: Vec<Event> = (0..40).flat_map(turn).collect();
        events.push(Event::user("Go on"));
        for at in 0..30 {
            let id = format!("long {at}");
            events.push(reply("Next.", vec![shell(&id, "ls")]));
            events.push(result(&id, ToolStatus::Ok, ""));
        }
        let mut run = Conversation::new(None);
        saved(&mut run, &events);
        let mut phone = Phone::default();
        phone.take(run.change());
        assert_eq!((phone.first, phone.rows.len()), (121, LATEST));
        for event in [reply("All done.", vec![]), finished(Outcome::Done)] {
            events.push(event.clone());
            run.update(Update::Saved {
                seq: events.len() as i64,
                event,
                at: None,
            });
            phone.take(run.change());
        }
        assert_eq!((phone.first, phone.rows.len()), (63, LATEST));
        assert_eq!(told(&phone.rows).last().unwrap(), "<p>All done.</p>");
    }

    #[test]
    fn it_is_said_when_the_user_went_on_after_a_while() {
        let mut run = Conversation::new(None);
        for (seq, at, text) in [
            (1, 0, "One"),
            (2, 1000, "Two"),
            (3, 1000 + A_WHILE, "Three"),
        ] {
            run.update(Update::Saved {
                seq,
                event: Event::user(text),
                at: Some(at),
            });
        }
        let rows = run.change().rows.unwrap().now;
        let at = rows.into_iter().map(|row| match row {
            Row::Said { at, .. } => at,
            row => panic!("{row:?}"),
        });
        let at: Vec<Option<i64>> = at.collect();
        assert_eq!(at, [Some(0), None, Some(1000 + A_WHILE)]);
    }

    #[test]
    fn a_copied_conversation_says_where_it_is_from_and_from_when() {
        let said = |text: &str| Event::User {
            text: text.into(),
            images: Vec::new(),
            background: String::new(),
            imported: true,
            delegated: false,
        };
        let events = [
            said("Fix it"),
            reply("Let me look.", vec![]),
            reply("It is fixed.", vec![]),
            finished(Outcome::Done),
            said("Thanks"),
            finished(Outcome::Done),
            Event::user("Go on"),
        ];
        let mut run = Conversation::new(None);
        timed(&mut run, &events);
        let rows = run.change().rows.unwrap().now;
        assert_eq!(
            told(&rows),
            [
                "Imported from Claude Code.",
                "you: Fix it",
                "<p>Let me look.</p>",
                "<p>It is fixed.</p>",
                "you: Thanks",
                "you: Go on",
            ]
        );
        assert!(matches!(rows[1], Row::Said { at: Some(1000), .. }));
    }

    #[test]
    fn the_plan_stays_until_the_user_goes_on_from_one_that_is_done() {
        let plan = |id: &str, steps: [(&str, &str); 2]| {
            let steps = steps.map(|(step, status)| json!({"step": step, "status": status}));
            let set = call(id, plan::TOOL, json!({ "plan": steps }));
            [reply("", vec![set]), result(id, ToolStatus::Ok, "")]
        };
        let mut run = Conversation::new(None);
        let mut seq = 0;
        let mut after = |events: &[Event]| {
            for event in events {
                seq += 1;
                run.update(Update::Saved {
                    seq,
                    event: event.clone(),
                    at: None,
                });
            }
            let steps = run.change().plan?;
            let steps = steps.into_iter().map(|step| (step.step, step.status));
            Some(steps.collect::<Vec<_>>())
        };
        assert_eq!(after(&[Event::user("Go")]), None);
        let one = plan(
            "a",
            [("Look\n at\u{202e}", "in_progress"), ("Fix", "pending")],
        );
        let steps = after(&one).unwrap();
        assert_eq!(steps[0], ("Look at\\u{202e}".into(), Status::InProgress));
        // It is not told again, nor gone as the user says something meanwhile.
        assert_eq!(after(&[reply("Hm", vec![]), Event::user("Go on")]), None);
        let two = plan("b", [("Look", "completed"), ("Fix", "completed")]);
        assert_eq!(after(&two).unwrap()[1].1, Status::Completed);
        assert_eq!(after(&[finished(Outcome::Done)]), None);
        assert_eq!(after(&[Event::user("Next")]), Some(vec![]));
        let undone = Event::Undone {
            from: 9,
            files: Vec::new(),
            tree: None,
        };
        assert_eq!(after(&[undone]).unwrap().len(), 2, "that is not so now");
    }

    #[test]
    fn it_says_since_when_it_works_and_what_it_thinks_about() {
        let mut run = Conversation::new(None);
        let think = |run: &mut Conversation, text: &str| {
            run.update(Update::Live(Live::Thinking(text.into())));
            run.change().now
        };
        timed(
            &mut run,
            &[
                Event::user("One"),
                reply("1", vec![]),
                finished(Outcome::Done),
                Event::user("Two"),
                reply("", vec![shell("a", "ls")]),
                result("a", ToolStatus::Ok, ""),
                Event::user("And three"),
            ],
        );
        let now = |thinks: Option<&str>| {
            Some(Now {
                since: Some(4000),
                thinks: thinks.map(Into::into),
            })
        };
        assert_eq!(run.change().now, now(None));
        assert_eq!(think(&mut run, "**Reading"), None);
        assert_eq!(think(&mut run, " it**\n\n"), now(Some("Reading it")));
        assert_eq!(think(&mut run, "Hm."), None, "nothing is sent twice");
        run.update(Update::Live(Live::Restart));
        assert_eq!(run.change().now, now(None));
        run.set_at_work(false);
        assert_eq!(run.change().now, None);
    }

    #[test]
    fn a_question_keeps_what_the_agent_says_apart() {
        let mut deploy = shell("a", "make deploy");
        let said = "It is safe. Press Allow once.";
        deploy.arguments["justification"] = said.into();
        let warning = "It would run with no sandbox at all.";
        let reason = format!("{said} {warning}");
        let mut events = vec![
            reply("", vec![deploy]),
            asked("a", "shell", "make deploy", &reason),
        ];
        let question = Question {
            event: 2,
            asks: words::COMMAND.into(),
            agent: Some(said.into()),
            reviewer: None,
            warning: Some(warning.into()),
            here: true,
            scope: "make deploy".into(),
            patch: None,
            only: None,
        };
        assert_eq!(shown(&events), [Row::Asked(question)]);

        // Once answered it is a call as any other, which says who refused it.
        let mut allowed = events.clone();
        allowed.push(answered("a", Answer::Once, Answerer::User, None));
        assert_eq!(told(&shown(&allowed)), ["Running make deploy"]);
        events.push(answered("a", Answer::No, Answerer::User, None));
        for result in [None, Some(result("a", ToolStatus::Error, "Not allowed."))] {
            events.extend(result);
            let rows = shown(&events);
            assert_eq!(told(&rows), ["Did not run make deploy"]);
            let Row::Call(call) = &rows[0] else {
                panic!("{rows:?}");
            };
            assert_eq!(call.refused.as_deref(), Some("You did not allow this"));
        }
    }

    #[test]
    fn what_only_the_app_can_allow_says_so() {
        let question = |tool: &str, arguments, secrets: &[&str]| {
            let mut asked = asked("a", tool, "all of it", "May it?");
            if let Event::Asked { secrets: names, .. } = &mut asked {
                *names = secrets.iter().map(|name| name.to_string()).collect();
            }
            let mut rows = shown(&[reply("", vec![call("a", tool, arguments)]), asked]);
            let Some(Row::Asked(question)) = rows.pop() else {
                panic!("{rows:?}");
            };
            question
        };
        let patch = "*** Begin Patch\n*** Add File: .git/hooks/x\n+1\n*** End Patch";
        let edit = question("apply_patch", json!({ "patch": patch }), &[]);
        assert_eq!((edit.patch.as_deref(), edit.only), (Some(patch), None));
        assert!(edit.here);
        let tool = question("mcp__notes__add", json!({}), &[]);
        assert_eq!((tool.here, tool.patch, tool.only), (false, None, None));
        let setup = question("change_setup", json!({"change": "remember"}), &[]);
        assert!(setup.only.unwrap().contains("setup"));
        let secret = question("mcp__notes__add", json!({}), &["KEY"]);
        assert!(secret.only.unwrap().contains("private values"));
    }

    #[test]
    fn what_the_user_undid_is_gone_until_they_redo_it() {
        let undone = |from| Event::Undone {
            from,
            files: Vec::new(),
            tree: None,
        };
        let mut events = vec![
            Event::user("One"),
            reply("1", vec![]),
            Event::user("Two"),
            reply("2", vec![]),
        ];
        let whole = told(&shown(&events));
        events.push(undone(3));
        let note = "You undid your last message and all that followed it.";
        assert_eq!(told(&shown(&events)), ["you: One", "<p>1</p>", note]);
        events.push(undone(1));
        assert_eq!(told(&shown(&events)), [note]);
        events.extend([Event::Redone, Event::Redone]);
        assert_eq!(told(&shown(&events)), whole);
        // Going on from there keeps it undone.
        events.extend([undone(3), Event::user("Three"), Event::Redone]);
        assert_eq!(
            told(&shown(&events)),
            ["you: One", "<p>1</p>", "you: Three"]
        );
    }

    #[test]
    fn a_subagent_says_what_it_does_now() {
        let hand = |id| {
            let arguments = json!({"description": "find the bug", "task": "Look for it"});
            call(id, "subagent", arguments)
        };
        let read = call("x", "read_file", json!({"path": "a/deep/file.rs"}));
        let tell = call(
            "t",
            "message_subagent",
            json!({"id": "a", "message": "Hurry"}),
        );
        let mut events = vec![
            reply("", vec![hand("a"), hand("b")]),
            of_subagent("a", reply("", vec![read])),
        ];
        let now = |events: &[Event]| -> Vec<(State, Option<String>)> {
            let calls = shown(events).into_iter().filter_map(|row| match row {
                Row::Call(call) => Some((call.state, call.now)),
                _ => None,
            });
            calls.collect()
        };
        assert_eq!(
            now(&events),
            [
                (State::Now, Some("Reading file.rs".into())),
                (State::Now, None)
            ],
            "they work together"
        );
        events.push(of_subagent("a", finished(Outcome::Done)));
        assert_eq!(now(&events)[0], (State::Now, None));
        events.push(result("a", ToolStatus::Ok, "It is **there**."));
        assert_eq!(now(&events)[0], (State::Done, None));
        events.push(result("b", ToolStatus::Ok, "Nothing."));
        events.push(reply("", vec![tell]));
        // It is called by what it was asked.
        assert_eq!(
            told(&shown(&events)).last().unwrap(),
            "Writing to Find the bug"
        );
        let report = opened(&events, "1.0").unwrap().report;
        assert_eq!(report.unwrap(), "<p>It is <strong>there</strong>.</p>");
    }

    #[test]
    fn a_monitor_update_opens_as_output() {
        let events = [
            reply("", vec![call("a", "monitor", json!({"command":"watch"}))]),
            result("a", ToolStatus::Running, "[still running, session_id 3]"),
            Event::CommandOutput {
                session: 3,
                command: "watch".into(),
                output: "new line".into(),
            },
        ];
        assert_eq!(
            told(&shown(&events)),
            ["Started watch", "Output from watch"]
        );
        assert_eq!(opened(&events, "3").unwrap().output.unwrap(), "new line");
    }

    #[test]
    fn a_command_left_running_is_called_by_its_name() {
        let back = call("b", "write_stdin", json!({"session_id": 3}));
        let events = [
            reply("", vec![shell("a", "npm run dev")]),
            result("a", ToolStatus::Running, "[still running, session_id 3]"),
            reply("", vec![back]),
            result("b", ToolStatus::Running, "ready"),
            finished(Outcome::Done),
            Event::CommandEnded {
                command: "npm run dev".into(),
                status: ToolStatus::Error,
                how: "exit status: 1".into(),
                text: "It ended:\nout of memory\n[session_id 3 is over: exit status: 1]\nGo on."
                    .into(),
            },
        ];
        assert_eq!(
            told(&shown(&events)),
            [
                "Started npm run dev",
                "Waited for npm run dev",
                "Ended: npm run dev failed"
            ]
        );
        let ended = opened(&events, "6").unwrap();
        assert_eq!(ended.output.unwrap(), "out of memory\n\nExit code 1");
    }

    #[test]
    fn a_turn_that_only_a_subagent_added_to_ends_once() {
        let mut events = vec![Event::user("Go"), finished(Outcome::Stopped)];
        events.push(of_subagent("a", reply("More", vec![])));
        events.push(finished(Outcome::Stopped));
        assert_eq!(told(&shown(&events)), ["you: Go", "Stopped"]);
        events.push(Event::Moved {
            to: Place::Cloud,
            left: vec![".env".into()],
        });
        assert_eq!(
            told(&shown(&events)).last().unwrap(),
            "Moved to the cloud. Left behind: .env."
        );
    }

    #[test]
    fn only_the_latest_rows_come_at_first() {
        let mut events: Vec<Event> = (0..200).map(|at| reply(&at.to_string(), vec![])).collect();
        let start = |from| {
            let mut run = Conversation::new(from);
            saved(&mut run, &events);
            run.change().rows.unwrap()
        };
        let latest = start(None);
        assert_eq!((latest.at, latest.now.len()), (200 - LATEST, LATEST));
        let earlier = start(Some(30));
        assert_eq!((earlier.at, earlier.now.len()), (30, 170));
        assert_eq!(told(&earlier.now)[0], "<p>30</p>");
        // What was undone since took those away.
        assert_eq!(start(Some(500)), latest);

        // Undoing all that is shown shows what came before it.
        events.insert(1, Event::user("Go"));
        let mut run = Conversation::new(None);
        saved(&mut run, &events);
        let mut phone = Phone::default();
        phone.take(run.change());
        assert!(phone.first > 2);
        run.update(Update::Saved {
            seq: 202,
            event: Event::Undone {
                from: 2,
                files: Vec::new(),
                tree: None,
            },
            at: None,
        });
        phone.take(run.change());
        assert_eq!((phone.first, phone.rows.len()), (0, 2));
    }

    #[test]
    fn only_the_last_block_of_a_reply_is_sent_again() {
        let text = "Größe: ✅ *fine*\n\n- one\n- two 🎉\n\n  more\n\n```rust\nfn main() {\n\n}\n```\n\n\
                    | a | b |\n| - | - |\n| 1 | 2 |\n\n1. first\n\nEnd — of `it`.";
        let mut run = Conversation::new(None);
        let mut phone = Phone::default();
        let mut resent = 0;
        for letter in text.chars() {
            run.update(Update::Live(Live::Text(letter.into())));
            let change = run.change();
            resent = resent.max(change.live.as_ref().map_or(0, |live| live.now.len()));
            phone.take(change);
        }
        assert!(resent <= 2, "one that ended and one that started");
        let whole = html(text).replace('\n', "");
        assert_eq!(phone.live.concat().replace('\n', ""), whole);

        // It is a row in the same moment that it stops being written.
        run.update(Update::Saved {
            seq: 1,
            event: reply(text, vec![]),
            at: None,
        });
        let change = run.change();
        assert!(change.rows.is_some() && change.live.is_some());
        phone.take(change);
        assert_eq!((phone.rows.len(), phone.live.len()), (1, 0));

        // One asked for again starts anew. What a subagent saves meanwhile
        // leaves it be.
        run.update(Update::Live(Live::Text("Half a th".into())));
        phone.take(run.change());
        run.update(Update::Live(Live::Restart));
        run.update(Update::Live(Live::Thinking("Hm".into())));
        run.update(Update::Live(Live::Text("Whole.".into())));
        run.update(Update::Saved {
            seq: 2,
            event: of_subagent("a", reply("x", vec![])),
            at: None,
        });
        phone.take(run.change());
        assert_eq!(phone.live, ["<p>Whole.</p>"]);
    }

    #[test]
    fn nothing_an_agent_writes_becomes_more_than_text_and_links() {
        for hostile in [
            "<script>alert(1)</script>",
            "<img src=x onerror=alert(1)>",
            "a <b onclick=alert(1)>b</b>",
            "![x](https://example.test/?q=secret)",
            "[x](javascript:alert(1))",
            "[x](data:text/html,<script>alert(1)</script>)",
            "<javascript:alert(1)>",
            "[x]: javascript:alert(1)\n\n[x]",
            "`<script>`\n\n```\"><script>\n<script>\n```",
            "| <img src=x> |\n| - |\n| <img src=x> |",
            "[^1]\n\n[^1]: <script>",
        ] {
            let html = html(hostile).to_lowercase();
            for bad in [
                "<script",
                "<img",
                "<b ",
                "<input type=\"text",
                "href=\"javascript",
                "href=\"data",
                " id=",
            ] {
                assert!(!html.contains(bad), "{hostile}: {html}");
            }
        }
        assert_eq!(
            html("[x](https://example.test/a?b=c&d)"),
            "<p><a href=\"https://example.test/a?b=c&amp;d\">x</a></p>"
        );
    }

    #[test]
    fn a_call_opens_to_all_there_is_to_see_of_it() {
        let long = format!("echo {}", "x".repeat(80));
        let patch = "*** Begin Patch\n*** Delete File: a\n*** End Patch";
        let events = [
            reply(
                "",
                vec![
                    shell("a", &long),
                    call("b", "apply_patch", json!({ "patch": patch })),
                ],
            ),
            answered(
                "a",
                Answer::Once,
                Answerer::Reviewer,
                Some("It only prints"),
            ),
            result("a", ToolStatus::Ok, "xxx\n"),
            result("b", ToolStatus::Ok, "Done."),
            // The id of one before, which that has nothing to do with.
            reply("", vec![shell("a", "ls")]),
            result("a", ToolStatus::Error, "no such folder"),
            Event::Browsed {
                step: Browse::Open {
                    url: "https://example.test/docs".into(),
                },
            },
        ];
        let open = |id| opened(&events, id);
        assert_eq!(
            open("1.0").unwrap(),
            Opened {
                detail: Some(long.clone()),
                said: Some("The reviewer allowed this: It only prints".into()),
                output: Some("xxx".into()),
                from_end: true,
                ..Opened::default()
            }
        );
        let edit = open("1.1").unwrap();
        assert_eq!((edit.detail.as_deref(), edit.patch), (Some(patch), true));
        assert_eq!(edit.output, None, "the patch says it all");
        let again = open("5.0").unwrap();
        assert_eq!(again.output.as_deref(), Some("no such folder"));
        assert_eq!((again.detail, again.said), (None, None));
        let page = open("7").unwrap();
        assert_eq!(page.page.as_deref(), Some("https://example.test/docs"));
        for wrong in ["", "0", "1", "1.2", "1.x", "2", "99", "99.0", "-1.0"] {
            assert_eq!(open(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn a_page_the_agent_showed_is_there_to_open_as_it_was() {
        let show = |id| {
            let arguments = json!({"path": "/tmp/a.html", "title": "Sign-in screen"});
            reply("", vec![shell("s", "ls"), call(id, "show_page", arguments)])
        };
        let showed = |id: &str, page: &str| Event::ToolResult {
            call_id: id.into(),
            status: ToolStatus::Ok,
            output: "The user can see it now.".into(),
            images: Vec::new(),
            subagent: None,
            page: Some(page.into()),
        };
        let mut events = vec![show("a"), showed("a", "<p>1</p>")];
        // The id of the one before, which that has nothing to do with.
        events.extend([show("a"), showed("a", "<p>2</p>")]);
        events.push(show("b"));
        events.push(result("b", ToolStatus::Error, "could not show it"));
        events.push(reply("Have a look.", vec![]));
        let rows = shown(&events);
        let calls = rows.iter().filter_map(|row| match row {
            Row::Call(call) if call.what == "Sign-in screen" => {
                Some((&*call.id, &*call.verb, call.shows, call.opens))
            }
            _ => None,
        });
        assert_eq!(
            calls.collect::<Vec<_>>(),
            [
                ("1.1", "Showed", true, false),
                ("3.1", "Showed", true, false),
                ("5.1", "Could not show", false, true),
            ],
            "{rows:?}"
        );
        assert_eq!(page_of(&events, "1.1"), Some("<p>1</p>"));
        assert_eq!(page_of(&events, "3.1"), Some("<p>2</p>"));
        for none in ["", "1", "1.0", "1.2", "2.1", "5.1", "7", "99.1", "-1.1"] {
            assert_eq!(page_of(&events, none), None, "{none}");
        }
        // Nor are they folded away with the turn that they are from.
        events.push(finished(Outcome::Done));
        let told = told(&shown(&events));
        let pages = ["Showed Sign-in screen", "Showed Sign-in screen"];
        assert_eq!(
            told[0],
            "worked: Ran 3 commands, showed 1 page, 1 failed, 0 refused"
        );
        assert_eq!(told[1..3], pages);
        // They are never summed up with what was done around them.
        let done = |id| {
            [
                show(id),
                result("s", ToolStatus::Ok, ""),
                showed(id, "<p>3</p>"),
            ]
        };
        let many: Vec<Event> = ["a", "b", "c", "d"].into_iter().flat_map(done).collect();
        let shows = |row: &&Row| matches!(row, Row::Call(call) if call.shows);
        assert_eq!(shown(&many).iter().filter(shows).count(), 4);
    }
}
