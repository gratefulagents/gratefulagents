//! Commands, which may go on running while the agent does something else.
//!
//! One that is not done when the model stops waiting for it is kept in its
//! run's [`Commands`], between turns too. It ends by itself, when the agent
//! or the user stops it, or when the `Commands` are dropped, as a run is
//! deleted or the app quits. If the app is killed and drops nothing, the
//! command's [`Keeper`] sees that it is gone and stops it.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
use nix::libc;
use nix::pty::{Winsize, openpty};
use nix::sys::signal::{SigHandler, Signal, signal};
use tokio::io::unix::AsyncFd;
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::event::{self, Event, ToolStatus};
use crate::tools::{Group, Reach, visible};

/// How many commands a run may leave running at once.
const MOST: usize = 8;
/// A command is stopped well within this, unless the system is stuck.
const STOPPED: Duration = Duration::from_secs(5);
/// How much a command may print, as all of it goes to the disk.
const MAX_OUTPUT: u64 = 1 << 30;
/// How much of its output the model sees at once: the start, and more of the
/// end, where errors usually are.
pub(crate) const HEAD: usize = 4 * 1024;
pub(crate) const TAIL: usize = 12 * 1024;
/// How long something typed into a command may take to arrive.
const TYPING: Duration = Duration::from_secs(5);
/// How long what a command started may take to end with it, so that it does
/// not count as left behind. On a busy computer even `sleep 0.02` can take
/// far longer than it says.
const ENDING: Duration = Duration::from_secs(1);
/// How much of a command's output the user sees at once: its end.
const SHOWN: u64 = 64 * 1024;
/// Collect a burst before waking the agent, then leave time between batches.
const BATCH: Duration = Duration::from_millis(500);
const QUIET: Duration = Duration::from_secs(5);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The commands of one run that its agents left running, and those that ended
/// without one having read how. An exit or a monitor's output can wake the
/// agent between turns. The run's own agent has them all, and a
/// subagent those it left itself, though it can reach any.
#[derive(Default)]
pub struct Commands {
    all: Arc<All>,
    /// The subagent that has these.
    subagent: Option<String>,
    pub(crate) connection: Connection,
}

/// Check what a new command will inherit, even if macOS disconnected the
/// helper since its last check. Only a local helper has a session to lose.
#[derive(Clone, Default)]
pub struct Connection(Arc<OnceLock<fn() -> bool>>);

impl Connection {
    pub fn watch(&self, lost: fn() -> bool) {
        let _ = self.0.set(lost);
    }

    pub fn lost(&self) -> bool {
        self.0.get().is_some_and(|lost| lost())
    }
}

struct All {
    left: Mutex<Vec<Left>>,
    running: watch::Sender<Vec<String>>,
    news: watch::Sender<()>,
}

struct Left {
    session: Arc<Session>,
    /// Who left it, if not the run's own agent.
    subagent: Option<String>,
    /// Whether its agent was told that it ended.
    told: bool,
    /// End of the last complete line in a batch awaiting delivery.
    through: Option<u64>,
}

pub(crate) enum News {
    Output(Arc<Session>, u64),
    Ended(Arc<Session>),
}

impl Left {
    /// A stop never wakes the agent, even if a batch is waiting.
    fn is_news(&self) -> bool {
        !self.told
            && !self.session.was_stopped()
            && (self.through.is_some() || self.session.ending().is_some())
    }

    /// Whether the user stopped it alone and its agent does not know.
    fn is_the_users(&self) -> bool {
        !self.told && self.session.is_the_users() && self.session.ending().is_some()
    }
}

impl Default for All {
    fn default() -> Self {
        Self {
            left: Mutex::default(),
            running: watch::channel(Vec::new()).0,
            news: watch::channel(()).0,
        }
    }
}

impl Commands {
    pub fn local(connection: Connection) -> Self {
        Self {
            connection,
            ..Self::default()
        }
    }

    /// Those still running, each in a line for the user, now and as it changes.
    pub fn watch(&self) -> watch::Receiver<Vec<String>> {
        self.all.running.subscribe()
    }

    /// Whether these are a subagent's, not the run's own agent's.
    pub(crate) fn are_a_subagents(&self) -> bool {
        self.subagent.is_some()
    }

    /// Those of the subagent `id`.
    pub(crate) fn of(&self, id: &str) -> Self {
        Self {
            all: self.all.clone(),
            subagent: Some(id.to_owned()),
            connection: self.connection.clone(),
        }
    }

    /// Stop them, and wait until they are.
    pub async fn stop(&self) {
        let ours = self.ours();
        ours.iter().for_each(|session| session.stop.cancel());
        for session in ours {
            session.wait(STOPPED).await;
        }
    }

    /// Stop the one that goes on as `session` alone, as the user asks, and wait
    /// until it is. False if there is none, or it is over.
    pub async fn stop_one(&self, session: u32) -> bool {
        let Some(session) = self.get(session).filter(|one| one.ending().is_none()) else {
            return false;
        };
        session.by_user.store(true, Ordering::Relaxed);
        session.stop().await;
        true
    }

    /// Those still running, by their sessions, each in a line.
    pub(crate) fn running(&self) -> Vec<(u32, String)> {
        let ours = self.ours().into_iter();
        ours.filter(|session| session.ending().is_none())
            .map(|session| (session.id, line(&session.command)))
            .collect()
    }

    fn ours(&self) -> Vec<Arc<Session>> {
        lock(&self.all.left)
            .iter()
            .filter(|left| self.subagent.is_none() || left.subagent == self.subagent)
            .map(|left| left.session.clone())
            .collect()
    }

    /// Separate from the list shown to the user: new lines don't change it.
    pub fn notifications(&self) -> watch::Receiver<()> {
        self.all.news.subscribe()
    }

    /// Wait for an exit or monitor output that hasn't been delivered yet.
    pub async fn news(&self) {
        let mut news = self.notifications();
        while !self.has_news() {
            let _ = news.changed().await;
        }
    }

    /// Let this agent end a passive wait, not another agent's wait or review.
    pub(crate) async fn monitor_news(&self) {
        let mut news = self.notifications();
        let ours =
            |one: &Left| one.subagent == self.subagent && one.session.is_monitor() && one.is_news();
        while !lock(&self.all.left).iter().any(ours) {
            let _ = news.changed().await;
        }
    }

    pub fn has_news(&self) -> bool {
        lock(&self.all.left).iter().any(Left::is_news)
    }

    /// Wake nobody for those that `events` no longer tell of, as the user undid
    /// that.
    pub fn forget_undone(&self, events: &[Event]) {
        let known: Vec<_> = left_by_all(events).map(|(id, _)| id).collect();
        let mut left = lock(&self.all.left);
        let unknown = left
            .iter_mut()
            .filter(|left| !known.contains(&left.session.id));
        unknown.for_each(|left| left.told = true);
    }

    /// The run's own agent also hears of a subagent's commands once that
    /// subagent is no longer at work. An exit takes any pending batch with it.
    pub(crate) fn take_news(&self, at_work: impl Fn(&str) -> bool) -> Vec<News> {
        let mut news = Vec::new();
        lock(&self.all.left).retain_mut(|left| {
            let ours = left.subagent == self.subagent
                || self.subagent.is_none() && !left.subagent.as_deref().is_some_and(&at_work);
            if !ours || !(left.is_news() || left.is_the_users()) {
                return true;
            }
            if left.session.ending().is_some() {
                news.push(News::Ended(left.session.clone()));
                return false;
            }
            if let Some(end) = left.through.take() {
                news.push(News::Output(left.session.clone(), end));
            }
            true
        });
        news
    }

    pub(crate) fn get(&self, id: u32) -> Option<Arc<Session>> {
        let left = lock(&self.all.left);
        let found = left.iter().find(|left| left.session.id == id);
        found.map(|left| left.session.clone())
    }

    /// Let `session` go on by itself. False if too many do already.
    pub(crate) fn leave(&self, session: Arc<Session>) -> bool {
        let mut ended = session.ended.clone();
        let id = session.id;
        let lines = session.lines.clone();
        {
            let mut left = lock(&self.all.left);
            let going = left.iter().filter(|left| left.session.ending().is_none());
            if going.count() >= MOST {
                return false;
            }
            // Nobody asked after the oldest one that ended.
            if left.len() >= 2 * MOST
                && let Some(old) = left.iter().position(|left| left.session.ending().is_some())
            {
                left.remove(old);
            }
            left.push(Left {
                session,
                subagent: self.subagent.clone(),
                told: false,
                through: None,
            });
        }
        self.all.look();
        let all = Arc::downgrade(&self.all);
        tokio::spawn(async move {
            if let Some(mut lines) = lines {
                let batches = async {
                    while lines.changed().await.is_ok() {
                        tokio::time::sleep(BATCH).await;
                        let end = *lines.borrow_and_update();
                        let Some(all) = all.upgrade() else { return };
                        all.batch(id, end);
                        drop(all);
                        tokio::time::sleep(QUIET).await;
                    }
                };
                tokio::select! {
                    _ = ended.wait_for(Option::is_some) => {}
                    () = batches => {}
                }
            }
            let _ = ended.wait_for(Option::is_some).await;
            if let Some(all) = all.upgrade() {
                all.look();
                all.news.send_replace(());
            }
        });
        true
    }

    pub(crate) fn forget(&self, id: u32) {
        lock(&self.all.left).retain(|left| left.session.id != id);
        self.all.look();
    }

    fn told(&self, id: u32) {
        let mut left = lock(&self.all.left);
        let told = left.iter_mut().filter(|left| left.session.id == id);
        told.for_each(|left| left.told = true);
    }

    /// What the model has to know before it goes on: which commands that it
    /// left running, by `events`, no longer are. It is not saved, as it is
    /// worked out anew each time.
    pub(crate) fn note(&self, events: &[Event]) -> Option<String> {
        let over: Vec<String> = left_running(events)
            .into_iter()
            .filter_map(|(id, command)| {
                let session = self.get(id);
                // The monitor's exit carries its last output. Don't acknowledge
                // it here if it ended during preparation of this request.
                if session.as_ref().is_some_and(|one| one.is_monitor()) {
                    return None;
                }
                let what = match session.map(|session| session.ending()) {
                    Some(None) => return None,
                    Some(Some(ending)) => {
                        self.told(id);
                        format!("{}; write_stdin returns its last output", ending.how)
                    }
                    None => "gone because gratefulagents exited or the user stopped it".into(),
                };
                Some(format!("\n- session_id {id}, {}: {what}", line(&command)))
            })
            .collect();
        (!over.is_empty()).then(|| {
            format!(
                "[From gratefulagents, not the user] These commands are no longer running:{}",
                over.concat()
            )
        })
    }
}

impl All {
    fn batch(&self, id: u32, end: u64) {
        let mut left = lock(&self.left);
        if let Some(one) = left.iter_mut().find(|one| one.session.id == id)
            && !one.told
            && !one.session.was_stopped()
            && one.through.replace(end).is_none()
        {
            self.news.send_replace(());
        }
    }

    /// Tell those who watch what is running now.
    fn look(&self) {
        let left = lock(&self.left);
        let now = left.iter().filter(|left| left.session.ending().is_none());
        let now: Vec<String> = now.map(|left| line(&left.session.command)).collect();
        self.running.send_if_modified(|shown| {
            let changed = *shown != now;
            *shown = now;
            changed
        });
    }
}

/// `command` in one line, as the user and the model are shown it.
pub fn line(command: &str) -> String {
    const MAX: usize = 100;
    let mut lines = command.trim().lines();
    let first = lines.next().unwrap_or_default();
    let mut line: String = visible(first).chars().take(MAX).collect();
    if lines.next().is_some() || first.chars().count() > MAX {
        line.push('…');
    }
    line
}

/// The session a result tells of, if the command was still running.
pub fn session_of(output: &str) -> Option<u32> {
    let (_, id) = output.rsplit_once("session_id ")?;
    let digits = id.find(|c: char| !c.is_ascii_digit()).unwrap_or(id.len());
    id[..digits].parse().ok()
}

/// How a command ended that the user stopped.
pub const STOPPED_BY_USER: &str = "stopped by the user";

/// How the model is told that a command it left running is over.
pub(crate) fn over(id: u32, how: &str) -> String {
    format!("session_id {id} is over: {how}")
}

/// What the conversation of `events` says once the user stopped those it left
/// `running`, as [`Commands::watch`] shows them, between turns. In one, their
/// agent says so.
pub fn stopped_by_user(events: &[Event], running: &[String]) -> Vec<Event> {
    // What was undone can come back only while nothing follows it.
    if event::redoable(events).is_some() {
        return Vec::new();
    }
    let mut known = left_running(&event::kept(events));
    let stopped = running.iter().map(|command| {
        // One that a subagent left is not among them.
        let found = known.iter().position(|(_, one)| line(one) == *command);
        stopped(found.map(|at| known.remove(at).0), command.clone())
    });
    stopped.collect()
}

/// What the conversation of `events` says once the user stopped the one that
/// went on as `session` alone, between turns. In one, its agent says so.
pub fn stopped_one(events: &[Event], session: u32) -> Vec<Event> {
    if event::redoable(events).is_some() || says_over(events, session) {
        return Vec::new();
    }
    let kept = event::kept(events);
    let found = left_by_all(&kept).find(|(id, _)| *id == session);
    let told = found.map(|(id, command)| stopped(Some(id), line(&command)));
    told.into_iter().collect()
}

/// Commands in the run's own conversation and those of its subagents.
fn left_by_all(kept: &[Event]) -> impl Iterator<Item = (u32, String)> {
    let of = move |subagent: &str| {
        let inner = kept.iter().filter_map(|event| match event {
            Event::Subagent { call_id, event, .. } if call_id == subagent => Some(event.as_ref()),
            _ => None,
        });
        left_running(inner)
    };
    let calls = kept.iter().filter_map(|event| match event {
        Event::Subagent { call_id, .. } => Some(call_id.as_str()),
        _ => None,
    });
    let subagents: std::collections::BTreeSet<&str> = calls.collect();
    left_running(kept)
        .into_iter()
        .chain(subagents.into_iter().flat_map(of))
}

/// The user stopped `command`, a line of it, which went on as `session`.
pub(crate) fn stopped(session: Option<u32>, command: String) -> Event {
    let over = match session {
        Some(id) => over(id, STOPPED_BY_USER),
        None => format!("over: {STOPPED_BY_USER}"),
    };
    Event::CommandEnded {
        status: ToolStatus::Interrupted,
        how: STOPPED_BY_USER.into(),
        text: format!(
            "[From gratefulagents, not the user] The user stopped a command that was left running: \
             {command}\n[{over}]\nStart it again only if what they ask for needs it."
        ),
        command,
    }
}

/// What a subagent is told once its `command`, which went on as `session`, was
/// stopped with it.
pub(crate) fn stopped_along(session: u32, command: String) -> Event {
    let how = "stopped with its subagent";
    Event::CommandEnded {
        status: ToolStatus::Interrupted,
        how: how.into(),
        text: format!(
            "[From gratefulagents, not the user] A command you left running was stopped as you were: \
             {command}\n[{}]\nStart it again only if you still need it.",
            over(session, how)
        ),
        command,
    }
}

/// Whether the conversation of `events` says already that `session` is over.
pub(crate) fn says_over(events: &[Event], session: u32) -> bool {
    let over = over(session, "");
    events.iter().any(|event| match event {
        Event::CommandEnded { text, .. } => text.contains(&over),
        _ => false,
    })
}

/// How the command that went on as a session ended, if what its agent was
/// told in `text` says so.
pub fn ended_in(text: &str) -> Option<(u32, &str)> {
    // The last that says so, as the command may print the like.
    let (before, how) = text.rsplit_once(" is over: ")?;
    let (_, id) = before.rsplit_once("session_id ")?;
    let how = how.split([']', '\n']).next()?;
    Some((id.parse().ok()?, how))
}

/// The commands that are running as far as `events` tell, by their sessions.
pub(crate) fn left_running<'a>(events: impl IntoIterator<Item = &'a Event>) -> Vec<(u32, String)> {
    let mut left: Vec<(u32, String)> = Vec::new();
    let mut calls = &[][..];
    for event in events {
        match event {
            Event::Assistant { calls: new, .. } => calls = new,
            Event::ToolResult {
                call_id,
                status,
                output,
                ..
            } => {
                let Some(call) = calls.iter().find(|call| call.id == *call_id) else {
                    continue;
                };
                let about = &call.arguments;
                match (call.name.as_str(), status) {
                    ("shell" | "monitor", ToolStatus::Running) => {
                        let command = about["command"].as_str().unwrap_or_default();
                        left.extend(session_of(output).map(|id| (id, command.to_owned())));
                    }
                    ("write_stdin", _) => {
                        left.retain(|(id, _)| !output.contains(&over(*id, "")));
                    }
                    _ => {}
                }
            }
            Event::CommandEnded { text, .. } => {
                left.retain(|(id, _)| !text.contains(&over(*id, "")));
            }
            _ => {}
        }
    }
    left
}

/// How a command ended.
#[derive(Clone)]
pub(crate) struct Ending {
    pub(crate) status: ToolStatus,
    pub(crate) how: String,
    /// Whether something it had left in the background was stopped with it.
    pub(crate) cut: bool,
}

impl Ending {
    pub(crate) fn failed(how: &str) -> Self {
        Self {
            status: ToolStatus::Error,
            how: how.into(),
            cut: false,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Mode {
    Plain,
    Terminal,
    Monitor(Duration),
}

/// A command, running or ended. Dropping it stops all it started.
pub(crate) struct Session {
    pub(crate) id: u32,
    pub(crate) command: String,
    /// How far it was allowed to reach.
    pub(crate) reach: Reach,
    /// Where everything it prints goes.
    output: PathBuf,
    /// How much of that the model has seen.
    seen: Mutex<u64>,
    /// A later turn may have different secrets from those the command inherited.
    hidden: Vec<(String, String)>,
    /// Only monitors report complete stdout lines while still running.
    lines: Option<watch::Receiver<u64>>,
    /// The terminal it runs in, if it asked for one.
    terminal: Option<Arc<AsyncFd<OwnedFd>>>,
    process: Arc<Process>,
    stop: CancellationToken,
    /// Whether the user stopped it alone.
    by_user: AtomicBool,
    ended: watch::Receiver<Option<Ending>>,
}

impl Session {
    /// Start `shell`, which runs `command`.
    pub(crate) fn start(
        mut shell: Command,
        command: &str,
        mode: Mode,
        reach: Reach,
        output: PathBuf,
        hidden: Vec<(String, String)>,
    ) -> Result<Self> {
        let file = File::create(&output)?;
        shell.kill_on_drop(true);
        let mut monitor = None;
        let terminal = match mode {
            Mode::Terminal => Some(Arc::new(in_terminal(&mut shell)?)),
            Mode::Monitor(limit) => {
                let errors = output.with_extension("stderr");
                shell
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(File::create(&errors)?)
                    .process_group(0);
                monitor = Some((limit, errors));
                None
            }
            Mode::Plain => {
                // Straight to the file. That keeps all of it, and a process
                // left behind cannot hold us up by keeping a pipe open.
                shell
                    .stdin(Stdio::null())
                    .stdout(file.try_clone()?)
                    .stderr(file.try_clone()?)
                    .process_group(0);
                None
            }
        };
        let mut child = shell.spawn().context("could not start a shell")?;
        // It holds the command's end of the terminal open.
        drop(shell);
        let process = Arc::new(Process::of(&child)?);
        let mut lines = None;
        let copied = if let Some(stdout) = child.stdout.take() {
            let (tell, read) = watch::channel(0);
            lines = Some(read);
            Some(tokio::spawn(copy_lines(stdout, file, tell)))
        } else {
            terminal
                .clone()
                .map(|terminal| tokio::spawn(copy(terminal, file)))
        };
        let (tell, ended) = watch::channel(None);
        let session = Self {
            id: new_id(),
            command: command.into(),
            reach,
            seen: Mutex::default(),
            hidden,
            lines,
            process: process.clone(),
            stop: CancellationToken::new(),
            by_user: AtomicBool::new(false),
            ended,
            output: output.clone(),
            terminal,
        };
        let stop = session.stop.clone();
        tokio::spawn(async move {
            let mut ending = follow(child, &process, &stop, &output, monitor).await;
            // Also what it left in the background.
            ending.cut = process.clear().await;
            if let Some(mut copied) = copied
                && tokio::time::timeout(Duration::from_secs(1), &mut copied)
                    .await
                    .is_err()
            {
                copied.abort();
            }
            tell.send_replace(Some(ending));
        });
        Ok(session)
    }

    pub(crate) fn ending(&self) -> Option<Ending> {
        let mut ending = self.ended.borrow().clone()?;
        if self.is_the_users() {
            ending.status = ToolStatus::Interrupted;
            ending.how = STOPPED_BY_USER.into();
        }
        Some(ending)
    }

    /// Wait until it ends, but no longer than `limit`.
    pub(crate) async fn wait(&self, limit: Duration) -> Option<Ending> {
        let mut ended = self.ended.clone();
        let _ = tokio::time::timeout(limit, ended.wait_for(Option::is_some)).await;
        self.ending()
    }

    /// Whether the user stopped it alone.
    pub(crate) fn is_the_users(&self) -> bool {
        self.by_user.load(Ordering::Relaxed)
    }

    /// Whether it was stopped, rather than ended by itself.
    pub(crate) fn was_stopped(&self) -> bool {
        self.stop.is_cancelled()
    }

    pub(crate) fn has_terminal(&self) -> bool {
        self.terminal.is_some()
    }

    pub(crate) fn is_monitor(&self) -> bool {
        self.lines.is_some()
    }

    /// Stop it and all it started.
    pub(crate) async fn stop(&self) -> Option<Ending> {
        self.stop.cancel();
        self.wait(STOPPED).await
    }

    /// Type `text` into its terminal.
    pub(crate) async fn send(&self, text: &str) -> Result<()> {
        let Some(terminal) = &self.terminal else {
            bail!("this command was not started with tty, so nothing can be typed into it");
        };
        let mut rest = text.as_bytes();
        let typing = async {
            while !rest.is_empty() {
                let mut ready = terminal.writable().await?;
                match ready.try_io(|terminal| Ok(nix::unistd::write(terminal, rest)?)) {
                    Ok(written) => rest = &rest[written?..],
                    Err(_) => continue,
                }
            }
            std::io::Result::Ok(())
        };
        tokio::time::timeout(TYPING, typing)
            .await
            .context("the command does not read what is typed into it")??;
        Ok(())
    }

    /// What it printed since the model last looked, through a monitor's last
    /// complete line or, on exit, to the end including diagnostics.
    pub(crate) fn news(&self, through: Option<u64>) -> Result<String> {
        let over = through.is_none() && self.ending().is_some();
        let mut seen = lock(&self.seen);
        let mut file = File::open(&self.output)?;
        let (mut text, end) = excerpt(&mut file, *seen, through, over, &self.hidden, &self.output)?;
        if over && self.is_monitor() {
            let path = self.output.with_extension("stderr");
            let mut file = File::open(&path)?;
            let (errors, _) = excerpt(&mut file, 0, None, true, &self.hidden, &path)?;
            if !errors.is_empty() {
                text.push_str(&format!("\n[stderr]\n{errors}"));
            }
        }
        *seen = end;
        Ok(match self.has_terminal() {
            true => text.replace("\r\n", "\n"),
            false => text,
        })
    }

    pub(crate) fn output(&self) -> &Path {
        &self.output
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.process.stop();
    }
}

/// A number no other command has: one from before the app was last started
/// must not pass for one of now.
fn new_id() -> u32 {
    static NEXT: LazyLock<AtomicU32> = LazyLock::new(|| {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        AtomicU32::new(10_000 + (now.unwrap_or_default().as_secs() % 1_000_000) as u32)
    });
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Wait until `child` ends, stopping it if it has to.
async fn follow(
    mut child: Child,
    process: &Process,
    stop: &CancellationToken,
    output: &Path,
    monitor: Option<(Duration, PathBuf)>,
) -> Ending {
    let deadline = async {
        match &monitor {
            Some((limit, _)) => tokio::time::sleep(*limit).await,
            None => std::future::pending().await,
        }
    };
    let size = |path: &Path| std::fs::metadata(path).map_or(0, |file| file.len());
    let too_much = async {
        let errors = || monitor.as_ref().map_or(0, |(_, path)| size(path));
        while size(output).saturating_add(errors()) <= MAX_OUTPUT {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    };
    let (status, how) = tokio::select! {
        biased;
        exit = child.wait() => match exit {
            Ok(exit) if exit.success() => (ToolStatus::Ok, exit.to_string()),
            Ok(exit) => (ToolStatus::Error, exit.to_string()),
            Err(error) => (ToolStatus::Error, error.to_string()),
        },
        () = stop.cancelled() => {
            let _ = process.stop().await;
            let _ = tokio::time::timeout(STOPPED, child.wait()).await;
            (ToolStatus::Ok, "stopped".into())
        }
        () = deadline => {
            // Not a user stop: the agent needs one final notice.
            let _ = process.stop().await;
            let _ = tokio::time::timeout(STOPPED, child.wait()).await;
            (ToolStatus::Ok, "monitor reached its time limit".into())
        }
        () = too_much => {
            let _ = process.stop().await;
            let mut room = MAX_OUTPUT;
            for path in std::iter::once(output).chain(monitor.iter().map(|(_, path)| path.as_path())) {
                let len = size(path);
                if len > room && let Ok(file) = File::options().write(true).open(path) {
                    let _ = file.set_len(room);
                }
                room = room.saturating_sub(len);
            }
            (ToolStatus::Error, "stopped, as it printed more than 1 GB".into())
        }
    };
    Ending {
        status,
        how,
        cut: false,
    }
}

/// What stops a command. None once that is under way or the command ended:
/// its number may then become another's.
struct Process(Mutex<Option<(Group, Keeper)>>);

impl Process {
    fn of(child: &Child) -> Result<Self> {
        let group = Group::of(child);
        let keeper = Keeper::of(&group).context("could not watch over the command")?;
        Ok(Self(Mutex::new(Some((group, keeper)))))
    }

    /// Have the keeper stop it and all it started. That goes on by itself;
    /// what is returned says when it is done.
    fn stop(&self) -> oneshot::Receiver<()> {
        let (done, stopped) = oneshot::channel();
        if let Some((group, mut keeper)) = lock(&self.0).take() {
            drop(keeper.0.stdin.take());
            std::thread::spawn(move || {
                let _ = keeper.0.wait();
                drop(group);
                let _ = done.send(());
            });
        }
        stopped
    }

    /// Kill what is left of it now that it has ended, and say whether anything
    /// was.
    async fn clear(&self) -> bool {
        let Some((group, keeper)) = lock(&self.0).take() else {
            return false;
        };
        let ends = async || {
            let since = Instant::now();
            while group.is_there() && since.elapsed() < ENDING {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            !group.is_there()
        };
        let left = !ends().await;
        if left {
            group.signal(Signal::SIGKILL);
            ends().await;
        }
        drop((group, keeper));
        left
    }
}

/// A process of its own that stops a command once its pipe from the app is
/// closed, which it also is when the app is gone, however that came. Some
/// commands start others in process groups of their own, as browsers are for
/// tests, so it looks for all that descend from the command. It asks them
/// to end, and half a second later kills what is left.
struct Keeper(std::process::Child);

impl Keeper {
    fn of(group: &Group) -> std::io::Result<Self> {
        // `kill -s`, as dash does not take `--` after `kill -TERM`.
        const WATCH: &str = r#"read -r gone
            all=$(ps -A -o pid= -o ppid= -o pgid= | awk -v top="$1" '
                { parent[$1] = $2; group[$1] = $3 }
                END { for (one in parent) {
                    for (up = one; up + 0 > 1 && up != top;) up = parent[up]
                    if (up == top || group[one] == top) print one
                } }')
            kill -s TERM -- "-$1" $all
            sleep 0.5
            kill -s KILL -- "-$1" $all"#;
        std::process::Command::new("/bin/sh")
            .args(["-c", WATCH, "keeper", &group.to_string()])
            .env("PATH", "/usr/bin:/bin")
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // What is typed at the app, such as Ctrl-C, is not for it.
            .process_group(0)
            .spawn()
            .map(Self)
    }
}

impl Drop for Keeper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Have `shell` run in a new terminal. Returns the other end of it.
fn in_terminal(shell: &mut Command) -> Result<AsyncFd<OwnedFd>> {
    let size = Winsize {
        ws_row: 24,
        ws_col: 120,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let ends = openpty(Some(&size), None).context("could not open a terminal")?;
    for end in [&ends.master, &ends.slave] {
        fcntl(end, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    }
    fcntl(&ends.master, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
    shell
        .stdin(ends.slave.try_clone()?)
        .stdout(ends.slave.try_clone()?)
        .stderr(ends.slave);
    let own = || {
        // Its own session, and so its own process group, with that terminal.
        nix::unistd::setsid()?;
        // What the terminal sends, even if the app was started to ignore it.
        for sent in [Signal::SIGINT, Signal::SIGQUIT, Signal::SIGHUP] {
            // SAFETY: it sets no handler of ours.
            unsafe { signal(sent, SigHandler::SigDfl) }?;
        }
        // SAFETY: it sets the terminal of this process, and takes no memory.
        match unsafe { libc::ioctl(0, libc::TIOCSCTTY as _, 0) } {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        }
    };
    // SAFETY: between fork and exec it makes only the system calls above.
    unsafe { shell.pre_exec(own) };
    // SAFETY: it owns what it listens to, so that is open for as long.
    Ok(unsafe { AsyncFd::register(ends.master) }?)
}

/// Keep only a byte offset in memory, even for a line that never ends.
async fn copy_lines(mut stdout: ChildStdout, mut file: File, lines: watch::Sender<u64>) {
    use tokio::io::AsyncReadExt;

    let mut written = 0;
    let mut buffer = [0; 8192];
    while let Ok(n) = stdout.read(&mut buffer).await {
        if n == 0 || file.write_all(&buffer[..n]).is_err() {
            return;
        }
        if let Some(last) = buffer[..n].iter().rposition(|&byte| byte == b'\n') {
            lines.send_replace(written + last as u64 + 1);
        }
        written += n as u64;
    }
}

/// Copy what comes out of `terminal` to `file` until all who had it are gone.
async fn copy(terminal: Arc<AsyncFd<OwnedFd>>, mut file: File) {
    let mut buffer = [0; 8192];
    while let Ok(mut ready) = terminal.readable().await {
        match ready.try_io(|terminal| Ok(nix::unistd::read(terminal, &mut buffer)?)) {
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Ok(Ok(0) | Err(_)) => return,
            Ok(Ok(read)) => {
                if file.write_all(&buffer[..read]).is_err() {
                    return;
                }
            }
            Err(_) => {}
        }
    }
}

/// What to hide of the values `named`: each whole, and each line of 16
/// characters or more of one of several lines, so that it is hidden too
/// where it shows a line at a time, as with line numbers or a terminal's.
pub fn to_hide(named: impl IntoIterator<Item = (String, String)>) -> Vec<(String, String)> {
    let mut hidden = Vec::new();
    for (name, value) in named {
        let lines: Vec<String> = match value.contains('\n') {
            true => value
                .lines()
                .map(|line| line.trim_end_matches('\r').trim().to_owned())
                .filter(|line| line.chars().count() >= 16)
                .collect(),
            false => Vec::new(),
        };
        hidden.push((name.clone(), value));
        hidden.extend(lines.into_iter().map(|line| (name.clone(), line)));
    }
    hidden
}

/// `text` with each value in `hidden` written as `[its name]`, the longest
/// first, as one may hold another.
pub fn hide(text: &str, hidden: &[(String, String)]) -> String {
    let mut hidden: Vec<&(String, String)> = hidden
        .iter()
        .filter(|(_, value)| !value.is_empty())
        .collect();
    hidden.sort_by_key(|(_, value)| std::cmp::Reverse(value.len()));
    let mut text = text.to_owned();
    for (name, value) in hidden {
        text = text.replace(value.as_str(), &format!("[{name}]"));
    }
    text
}

/// What `file` holds from `from` on, as the model sees it, and where that
/// ends. Only what is shown of it is read. No part of a value in `hidden`
/// shows, wherever the output is cut; if more may come, unless it is `over`,
/// what looks like the start of one waits for the rest.
fn excerpt(
    file: &mut File,
    from: u64,
    through: Option<u64>,
    over: bool,
    hidden: &[(String, String)],
    path: &Path,
) -> Result<(String, u64)> {
    let secrets: Vec<&[u8]> = hidden.iter().map(|(_, value)| value.as_bytes()).collect();
    let longest = secrets.iter().map(|secret| secret.len()).max().unwrap_or(0);
    let mut read = |from: u64, to: u64| -> Result<Vec<u8>> {
        let mut part = Vec::new();
        file.seek(SeekFrom::Start(from))?;
        (&mut *file).take(to - from).read_to_end(&mut part)?;
        Ok(part)
    };
    let length = std::fs::metadata(path)?.len();
    let mut end = through.unwrap_or(length).min(length).max(from);
    if !over {
        let last = end.saturating_sub(longest.max(4) as u64).max(from);
        let tail = read(last, end)?;
        let waits = secrets.iter().map(|secret| unfinished(&tail, secret));
        end -= waits.max().unwrap_or_else(|| unfinished(&tail, b"")) as u64;
    }
    let text = |part: &[u8]| hide(&String::from_utf8_lossy(part), hidden);
    let length = end - from;
    if length <= (HEAD + TAIL) as u64 {
        return Ok((text(&read(from, end)?).trim_end().to_owned(), end));
    }
    // A little more than is shown, to see a value that lies across the cut.
    let head = read(from, (from + (HEAD + longest) as u64).min(end))?;
    let starts = secrets
        .iter()
        .filter_map(|secret| across(&head, HEAD, secret));
    let head = &head[..starts.map(|(start, _)| start).min().unwrap_or(HEAD)];
    let more = longest.min((length - TAIL as u64) as usize);
    let tail = read(end - (TAIL + more) as u64, end)?;
    let ends = secrets
        .iter()
        .filter_map(|secret| across(&tail, more, secret));
    let tail = &tail[ends.map(|(_, end)| end).max().unwrap_or(more)..];
    let left_out = length - (head.len() + tail.len()) as u64;
    let shown = format!(
        "{}\n[… {left_out} bytes left out; all of it is in {} …]\n{}",
        text(head),
        path.display(),
        text(tail).trim_end(),
    );
    Ok((shown, end))
}

/// The end of what the command of the call `call_id` printed so far, for the
/// user, without any of the values in `hidden`. None if that is not kept in
/// the folder `outputs`.
pub fn printed(
    outputs: &Path,
    call_id: &str,
    hidden: &[(String, String)],
) -> Result<Option<String>> {
    let path = outputs.join(format!("{}.log", crate::tools::file_name(call_id)));
    let mut file = match File::open(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        file => file?,
    };
    let longest = hidden.iter().map(|(_, value)| value.len()).max();
    let length = file.metadata()?.len();
    let from = length.saturating_sub(SHOWN + longest.unwrap_or_default() as u64);
    file.seek(SeekFrom::Start(from))?;
    let mut end = Vec::new();
    file.take(length - from).read_to_end(&mut end)?;
    let text = hide(&String::from_utf8_lossy(&end), hidden);
    // From a whole line on, which also drops a value that was cut.
    let text = match from {
        0 => text.as_str(),
        _ => text.split_once('\n').map_or("", |(_, rest)| rest),
    };
    Ok(Some(text.trim_end().to_owned()))
}

/// Where the `secret` in `part` starts and ends that lies across `cut`.
fn across(part: &[u8], cut: usize, secret: &[u8]) -> Option<(usize, usize)> {
    let first = (cut + 1).saturating_sub(secret.len());
    (first..cut)
        .find(|start| part[*start..].starts_with(secret))
        .map(|start| (start, start + secret.len()))
        .filter(|_| !secret.is_empty())
}

/// How many bytes at the end of `part` may be the start of `secret`, or of a
/// letter, that is not all there yet.
fn unfinished(part: &[u8], secret: &[u8]) -> usize {
    // Fewer than four give nothing away, and end many a word.
    let secret = (4..secret.len())
        .rev()
        .find(|length| part.ends_with(&secret[..*length]));
    let letter = || {
        (1..=part.len().min(3)).find(|length| {
            let first = part[part.len() - length];
            first >= 0xc0 && first.leading_ones() as usize > *length
        })
    };
    secret.or_else(letter).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use nix::sys::signal::kill;
    use nix::unistd::Pid;
    use serde_json::json;

    use super::*;
    use crate::event::Call;
    use crate::github::GitHub;

    fn github() -> GitHub {
        GitHub {
            token: "github_pat_secret".into(),
            login: "octocat".into(),
            id: 1,
            site: crate::github::SITE.into(),
        }
    }

    fn hidden() -> Vec<(String, String)> {
        vec![("GitHub token".into(), github().token)]
    }

    fn start(dir: &Path, command: &str, tty: bool) -> Arc<Session> {
        let mut shell = Command::new("/bin/sh");
        shell.args(["-c", command]).current_dir(dir);
        let output = dir.join(format!("{}.log", new_id()));
        let mode = if tty { Mode::Terminal } else { Mode::Plain };
        Arc::new(Session::start(shell, command, mode, Reach::Sandbox, output, hidden()).unwrap())
    }

    /// What `session` printed, once it has printed `what`.
    async fn until(session: &Session, what: &str) -> String {
        let mut all = String::new();
        for _ in 0..100 {
            all.push_str(&session.news(None).unwrap());
            if all.contains(what) {
                return all;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{what:?} never came: {all:?}");
    }

    #[tokio::test]
    async fn no_part_of_the_token_shows_wherever_the_output_is_cut() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        let token = github().token;
        let cuts = [HEAD, 3 * HEAD + TAIL];
        for shift in 0..token.len() + 2 {
            let mut text = vec![b'x'; 3 * HEAD + 2 * TAIL];
            for cut in cuts {
                let at = cut - token.len() - 1 + shift;
                text[at..at + token.len()].copy_from_slice(token.as_bytes());
            }
            std::fs::write(&path, &text).unwrap();
            let mut file = File::open(&path).unwrap();
            let (shown, end) = excerpt(&mut file, 0, None, true, &hidden(), &path).unwrap();
            assert_eq!(end, text.len() as u64);
            assert!(shown.len() < HEAD + TAIL + 200);
            let shown = shown.replace("[GitHub token]", "").replace('x', "");
            let (before, after) = shown.split_once("\n[… ").unwrap();
            let after = after.rsplit_once(" …]\n").unwrap().1;
            assert_eq!((before, after), ("", ""), "at {shift}");
        }
    }

    #[test]
    fn a_long_secret_across_both_cuts_stays_inside_the_monitor_batch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        let key = "s".repeat(HEAD + TAIL);
        let batch = format!("first\n{key}\nlast\n");
        let end = batch.len() as u64;
        std::fs::write(&path, batch + "not yet").unwrap();
        let mut file = File::open(&path).unwrap();
        let hidden = [("key".into(), key)];
        let (shown, seen) = excerpt(&mut file, 0, Some(end), false, &hidden, &path).unwrap();
        assert_eq!(seen, end);
        assert!(shown.starts_with("first\n") && shown.ends_with("\nlast"));
        assert!(!shown.contains("ssss"));
    }

    #[test]
    fn half_a_token_waits_for_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        let look = |text: &str, from, over| {
            std::fs::write(&path, text).unwrap();
            let mut file = File::open(&path).unwrap();
            excerpt(&mut file, from, None, over, &hidden(), &path).unwrap()
        };
        let (shown, seen) = look("is github_pat_se", 0, false);
        assert_eq!((shown.as_str(), seen), ("is", 3));
        let (shown, seen) = look("is github_pat_secret!", seen, false);
        assert_eq!((shown.as_str(), seen), ("[GitHub token]!", 21));
        // Nothing more comes, so there is nothing to wait for.
        assert_eq!(look("is github_pat_se", 0, true).0, "is github_pat_se");
        assert_eq!(look("a dog", 0, false).0, "a dog");
        assert_eq!(unfinished("né".as_bytes().split_last().unwrap().1, b""), 1);
        assert_eq!(unfinished("né".as_bytes(), b""), 0);
    }

    #[tokio::test]
    async fn a_terminal_takes_what_is_typed() {
        let dir = tempfile::tempdir().unwrap();
        let command = "test -t 0 && test -t 1 && printf 'name? '; read -r name; \
             echo \"hello $name\"; sleep 60";
        let session = start(dir.path(), command, true);
        assert!(until(&session, "name?").await.ends_with("name?"));
        session.send("ada\n").await.unwrap();
        assert!(until(&session, "hello").await.contains("ada\nhello ada"));
        assert!(session.ending().is_none());
        // As Ctrl-C does in any terminal.
        session.send("\u{3}").await.unwrap();
        let ending = session.wait(Duration::from_secs(5)).await.unwrap();
        assert!(ending.how.contains("signal: 2"), "{}", ending.how);

        let session = start(dir.path(), "cat", false);
        assert!(session.send("x").await.is_err());
        let ending = session.wait(Duration::from_secs(5)).await.unwrap();
        assert_eq!(ending.status, ToolStatus::Ok);
    }

    #[tokio::test]
    async fn stopping_asks_first_and_then_kills_everything() {
        let dir = tempfile::tempdir().unwrap();
        let polite = start(
            dir.path(),
            "trap 'echo bye; exit' TERM; echo up; while :; do sleep 0.1; done",
            false,
        );
        until(&polite, "up").await;
        assert_eq!(polite.stop().await.unwrap().how, "stopped");
        assert!(polite.news(None).unwrap().ends_with("bye"));

        for tty in [false, true] {
            let deaf = start(dir.path(), DEAF, tty);
            let all = three(&deaf).await;
            let started = Instant::now();
            assert_eq!(deaf.stop().await.unwrap().how, "stopped");
            gone(&all).await;
            assert!(started.elapsed() < Duration::from_millis(1500));
        }
    }

    /// It, its child and one of that in a process group of its own all
    /// ignore being asked to stop. Each prints its number.
    const DEAF: &str = r#"trap '' TERM HUP; echo $$; sleep 60 & echo $!
        perl -MPOSIX -e '$| = 1; POSIX::setsid(); print "$$\n"; sleep 60' & wait"#;

    /// The processes of [`DEAF`].
    async fn three(session: &Session) -> Vec<Pid> {
        let mut all = String::new();
        while all.split_whitespace().count() < 3 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            all.push_str(&session.news(None).unwrap());
            all.push(' ');
        }
        let all = all.split_whitespace();
        all.map(|id| Pid::from_raw(id.parse().unwrap())).collect()
    }

    /// Wait until none of `all` is there any more.
    async fn gone(all: &[Pid]) {
        let started = Instant::now();
        while all.iter().any(|one| kill(*one, None).is_ok()) {
            assert!(started.elapsed() < Duration::from_secs(5), "{all:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn a_command_ends_with_the_app_even_if_that_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        for tty in [false, true] {
            let session = start(dir.path(), DEAF, tty);
            let all = three(&session).await;
            // A killed app closes the pipe but can't run Process::clear and
            // kill the keeper while it is still stopping detached children.
            let (_group, mut keeper) = lock(&session.process.0).take().unwrap();
            drop(keeper.0.stdin.take());
            gone(&all).await;
        }
    }

    #[tokio::test]
    async fn only_so_many_go_on_and_all_end_with_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let commands = Commands::default();
        let mut shown = commands.watch();
        let sleep = || start(dir.path(), "sleep 60\n# and wait", false);
        for _ in 0..MOST {
            assert!(commands.leave(sleep()));
        }
        assert!(!commands.leave(sleep()));
        assert_eq!(*shown.borrow_and_update(), vec!["sleep 60…"; MOST]);

        let first = lock(&commands.all.left)[0].session.clone();
        first.stop().await;
        shown.changed().await.unwrap();
        assert_eq!(shown.borrow_and_update().len(), MOST - 1);
        assert!(commands.leave(sleep()), "there is room again");

        let room = lock(&commands.all.left)[1].session.id;
        commands.forget(room);
        let last = start(dir.path(), DEAF, false);
        let all = three(&last).await;
        assert!(commands.leave(last));
        drop(commands);
        gone(&all).await;
    }

    #[tokio::test]
    async fn the_user_stops_one_command_and_the_others_go_on() {
        let dir = tempfile::tempdir().unwrap();
        let commands = Commands::default();
        let of_a_subagent = commands.of("helper");
        let sleep = || start(dir.path(), "exec sleep 300", false);
        let (one, two) = (sleep(), sleep());
        assert!(commands.leave(one.clone()));
        assert!(of_a_subagent.leave(two.clone()));
        assert!(commands.stop_one(one.id).await);
        assert!(one.ending().is_some() && two.ending().is_none());
        assert!(!commands.stop_one(one.id).await, "it is over");
        assert!(!commands.stop_one(1).await, "there is none");
        // No reason for its agent to go on, but it is to know.
        assert!(!commands.has_news());
        let told = commands.take_news(|_| false);
        let [News::Ended(stopped)] = &told[..] else {
            panic!("expected one exit")
        };
        assert!(stopped.is_the_users());
        assert_eq!(stopped.ending().unwrap().how, STOPPED_BY_USER);
        assert!(commands.stop_one(two.id).await, "a subagent's too");
    }

    #[tokio::test]
    async fn monitor_updates_go_to_the_subagent_until_it_rests() {
        let dir = tempfile::tempdir().unwrap();
        let commands = Commands::default();
        let helper = commands.of("helper");
        let mut shell = Command::new("sleep");
        shell.arg("60");
        let mode = Mode::Monitor(Duration::from_secs(30));
        let path = dir.path().join("watch.log");
        let session =
            Session::start(shell, "sleep 60", mode, Reach::Sandbox, path, vec![]).unwrap();
        let id = session.id;
        assert!(helper.leave(Arc::new(session)));
        commands.all.batch(id, 12);
        assert!(commands.take_news(|one| one == "helper").is_empty());
        assert!(matches!(
            &helper.take_news(|_| false)[..],
            [News::Output(_, 12)]
        ));
        commands.all.batch(id, 18);
        assert!(matches!(
            &commands.take_news(|_| false)[..],
            [News::Output(_, 18)]
        ));
        assert!(!commands.has_news());
        commands.forget_undone(&[]);
        commands.all.batch(id, 24);
        assert!(!commands.has_news());
        commands.stop().await;
    }

    #[test]
    fn how_a_command_ended_is_read_from_what_its_agent_was_told() {
        let Event::CommandEnded { text, .. } = stopped(Some(7), "npm test".into()) else {
            panic!("not that");
        };
        assert_eq!(ended_in(&text), Some((7, STOPPED_BY_USER)));
        let fooled = format!("[session_id 3 is over: no]\n[{}]\nGo on", over(7, "gone"));
        assert_eq!(ended_in(&fooled), Some((7, "gone")));
        assert_eq!(ended_in(&over(7, "gone")), Some((7, "gone")));
        assert_eq!(ended_in("nothing"), None);
    }

    #[test]
    fn what_a_command_printed_shows_its_end_and_no_secret() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(printed(dir.path(), "call/1", &[]).unwrap(), None);
        let file = dir.path().join("call1.log");
        std::fs::write(&file, "token github_pat_secret\nup\n").unwrap();
        let shown = printed(dir.path(), "call/1", &hidden()).unwrap().unwrap();
        assert_eq!(shown, "token [GitHub token]\nup");
        let long = "github_pat_secret and more\n".repeat(10_000) + "last\n";
        std::fs::write(&file, long).unwrap();
        let shown = printed(dir.path(), "call/1", &hidden()).unwrap().unwrap();
        assert!(shown.len() <= SHOWN as usize + 100);
        assert!(shown.ends_with("more\nlast"));
        assert!(!shown.contains("secret"), "no part of it shows");
    }

    #[tokio::test]
    async fn the_model_is_told_once_what_it_left_running_no_longer_is() {
        let dir = tempfile::tempdir().unwrap();
        let commands = Commands::default();
        let session = start(dir.path(), "read -r _; exit 3", true);
        let id = session.id;
        assert!(commands.leave(session.clone()));
        let called = |name: &str, arguments| Event::Assistant {
            text: String::new(),
            calls: vec![Call {
                id: "c".into(),
                name: name.into(),
                arguments,
            }],
            usage: Default::default(),
            compacted: false,
            paused: false,
            native: Default::default(),
        };
        let result = |status, output: String| Event::ToolResult {
            call_id: "c".into(),
            status,
            output,
            images: Vec::new(),
            subagent: None,
            page: None,
        };
        let mut events = vec![
            called("shell", json!({"command": "npm test"})),
            result(
                ToolStatus::Running,
                format!("[still running, session_id {id}]"),
            ),
        ];
        assert_eq!(commands.note(&events), None, "it is running");
        let running = ["npm test".into(), "a subagent's".into()];
        let stopped = stopped_by_user(&events, &running);
        assert_eq!(stopped.len(), 2);
        let after = [&events[..], &stopped[..]].concat();
        assert_eq!(commands.note(&after), None, "the conversation says so");
        session.send("\n").await.unwrap();
        session.wait(Duration::from_secs(5)).await;
        let note = commands.note(&events).unwrap();
        assert!(
            note.contains(&format!("{id}, npm test: exit status: 3")),
            "{note}"
        );
        // As after a crash: nothing of it is left.
        let note = Commands::default().note(&events).unwrap();
        assert!(note.contains("npm test: gone"), "{note}");

        events.push(called("write_stdin", json!({"session_id": id})));
        events.push(result(ToolStatus::Error, "The user said no.".into()));
        assert!(commands.note(&events).is_some(), "it has not read that");
        events.push(called("write_stdin", json!({"session_id": id})));
        events.push(result(ToolStatus::Error, over(id, "exit status: 3")));
        assert_eq!(commands.note(&events), None, "it has read that");
    }
}
