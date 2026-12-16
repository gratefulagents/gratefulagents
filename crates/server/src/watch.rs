//! How changes reach watchers on every copy. Each change sends a NOTIFY when
//! it commits; every copy listens, and passes it on to its own watchers,
//! which then read what changed. Whenever the listening connection is lost,
//! every watcher reads again.

use std::future::Future;
use std::time::Duration;

use api::{Code, Error, Result, Run, Runner, Update};
use runner_core::event::{Event, Live, said};
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgListener, PgPoolOptions};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, mpsc};
use tracing::warn;
use uuid::Uuid;

use crate::{PgServer, db, run_id, runs};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Signal {
    /// What the run has saved changed.
    Run(Uuid),
    /// Its live text changed.
    Live(Uuid),
    /// It has a runner to start or stop.
    Launch(Uuid),
    /// Anything may have changed: nobody was listening for a while.
    All,
}

/// How often each copy notifies itself, to know its listener still hears.
const PING: Duration = Duration::from_secs(10);
/// How long a listener may hear nothing before it counts as lost.
const SILENCE: Duration = Duration::from_secs(30);

/// Pass on what every copy notifies until the server stops.
pub(crate) async fn listen(server: PgServer, options: PgConnectOptions) {
    let closing = server.0.closing.clone();
    let mut wait = Duration::from_millis(100);
    loop {
        // A pool of its own each time, so a connection that hangs as it
        // goes takes nothing from the next.
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .max_lifetime(None)
            .idle_timeout(None)
            .connect_lazy_with(options.clone());
        let connect = async {
            let mut listener = PgListener::connect_with(&pool).await?;
            listener.listen("grateful").await?;
            Ok::<_, sqlx::Error>(listener)
        };
        let connected = tokio::select! {
            () = closing.cancelled() => return,
            connected = connect => connected,
        };
        let mut listener = match connected {
            Ok(listener) => listener,
            Err(error) => {
                warn!(%error, "could not listen for changes");
                tokio::select! {
                    () = closing.cancelled() => return,
                    () = tokio::time::sleep(wait) => {}
                }
                wait = (wait * 2).min(Duration::from_secs(5));
                continue;
            }
        };
        wait = Duration::from_millis(100);
        // What changed while nobody listened.
        let _ = server.0.signals.send(Signal::All);
        loop {
            let next = tokio::select! {
                () = closing.cancelled() => return,
                next = tokio::time::timeout(SILENCE, listener.try_recv()) => next,
            };
            match next {
                Ok(Ok(Some(notification))) => pass(&server, notification.payload()),
                // Already listening again on a new connection.
                Ok(Ok(None)) => {
                    warn!("lost the connection listening for changes");
                    let _ = server.0.signals.send(Signal::All);
                }
                Ok(Err(error)) => {
                    warn!(%error, "listening for changes failed");
                    break;
                }
                Err(_) => {
                    warn!("heard nothing for {SILENCE:?} while listening for changes");
                    break;
                }
            }
        }
    }
}

fn pass(server: &PgServer, payload: &str) {
    let signal = match payload.split_once(' ') {
        Some(("run", run)) => run.parse().map(Signal::Run),
        Some(("live", run)) => run.parse().map(Signal::Live),
        Some(("launch", run)) => run.parse().map(Signal::Launch),
        // A ping, which only shows the listener still hears.
        _ => return,
    };
    if let Ok(signal) = signal {
        // Fails only when nothing on this copy is waiting.
        let _ = server.0.signals.send(signal);
    }
}

/// Notify every copy now and then, so a listener that hears nothing knows
/// it is lost.
pub(crate) async fn ping(server: PgServer) {
    let mut every = tokio::time::interval(PING);
    loop {
        tokio::select! {
            () = server.0.closing.cancelled() => return,
            _ = every.tick() => {}
        }
        let _ = sqlx::query("SELECT pg_notify('grateful', 'ping')")
            .execute(&server.0.pool)
            .await;
    }
}

/// Wait for a signal that `cares` about, or a broadcast missed: true. False
/// once `closed` ends or the server stops.
async fn changed(
    server: &PgServer,
    signals: &mut broadcast::Receiver<Signal>,
    closed: impl Future<Output = ()>,
    cares: impl Fn(Signal) -> bool,
) -> bool {
    let mut closed = std::pin::pin!(closed);
    loop {
        tokio::select! {
            () = server.0.closing.cancelled() => return false,
            () = &mut closed => return false,
            signal = signals.recv() => match signal {
                Ok(signal) if signal == Signal::All || cares(signal) => return true,
                Ok(_) => {}
                Err(RecvError::Lagged(_)) => return true,
                Err(RecvError::Closed) => return false,
            },
        }
    }
}

/// The runs now, and again whenever one changes, until the receiver is
/// dropped or the database fails.
pub(crate) fn runs(server: &PgServer) -> mpsc::Receiver<Vec<Run>> {
    let (sender, receiver) = mpsc::channel(8);
    let mut signals = server.0.signals.subscribe();
    let server = server.clone();
    tokio::spawn(async move {
        let mut sent = None;
        loop {
            let Ok(runs) = runs::list(&server.0.pool).await else {
                return;
            };
            if sent.as_ref() != Some(&runs) {
                if sender.send(runs.clone()).await.is_err() {
                    return;
                }
                sent = Some(runs);
            }
            let cares = |signal| matches!(signal, Signal::Run(_));
            if !changed(&server, &mut signals, sender.closed(), cares).await {
                return;
            }
        }
    });
    receiver
}

/// Follow `run` from just after the event numbered `after`, as
/// `service::Service::watch_run` does, until the receiver is dropped or the
/// database fails. The watcher's client picks up from where it got to.
pub(crate) fn run(server: &PgServer, run: Uuid, after: i64) -> mpsc::Receiver<Update> {
    let (sender, receiver) = mpsc::channel(256);
    let signals = server.0.signals.subscribe();
    tokio::spawn(follow(server.clone(), run, after, signals, sender));
    receiver
}

async fn follow(
    server: PgServer,
    run: Uuid,
    mut after: i64,
    mut signals: broadcast::Receiver<Signal>,
    sender: mpsc::Sender<Update>,
) {
    let mut waiting = None;
    // Which reply was shown, by what it follows and how often it restarted,
    // and how much of it.
    let mut shown: Option<(i64, i64, usize)> = None;
    loop {
        let Ok(seen) = look(&server.0.pool, run, after).await else {
            return;
        };
        let mut updates = Vec::new();
        for (seq, event) in seen.events {
            updates.push(Update::Saved { seq, event });
            after = seq;
        }
        if waiting.as_ref() != Some(&seen.waiting) {
            updates.push(Update::Waiting(seen.waiting.clone()));
            waiting = Some(seen.waiting);
        }
        if let Some(reply) = seen.reply.filter(|reply| reply.follows == after) {
            let text = |from: usize| Update::Live(Live::Text(reply.text[from..].to_owned()));
            match shown {
                Some((of, restarts, len))
                    if of == after
                        && restarts == reply.restarts
                        && reply.text.is_char_boundary(len) =>
                {
                    if reply.text.len() > len {
                        updates.push(text(len));
                    }
                }
                Some((of, ..)) if of == after => {
                    updates.push(Update::Live(Live::Restart));
                    if !reply.text.is_empty() {
                        updates.push(text(0));
                    }
                }
                // The reply so far, always, when the watch starts.
                None => updates.push(text(0)),
                Some(_) if !reply.text.is_empty() => updates.push(text(0)),
                Some(_) => {}
            }
            shown = Some((after, reply.restarts, reply.text.len()));
        }
        for update in updates {
            if sender.send(update).await.is_err() {
                return;
            }
        }
        let cares = |signal| matches!(signal, Signal::Run(id) | Signal::Live(id) if id == run);
        if !changed(&server, &mut signals, sender.closed(), cares).await {
            return;
        }
    }
}

/// What a watcher reads of a run, all as of one moment.
struct Seen {
    events: Vec<(i64, Event)>,
    waiting: Vec<String>,
    reply: Option<Reply>,
}

struct Reply {
    follows: i64,
    restarts: i64,
    text: String,
}

async fn look(pool: &PgPool, run: Uuid, after: i64) -> Result<Seen> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await
        .map_err(db)?;
    // A deleted run's watches end.
    runs::read(&mut *tx, run).await?;
    let events = runs::events_after(&mut tx, run, after).await?;
    let waiting = runs::inputs(&mut tx, run)
        .await?
        .into_iter()
        .filter_map(|input| match input {
            Event::User { text, images } => Some(said(&text, images.len())),
            _ => None,
        })
        .collect();
    let reply: Option<(i64, i64, String)> =
        sqlx::query_as("SELECT follows, restarts, text FROM replies WHERE run_id = $1")
            .bind(run)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
    Ok(Seen {
        events,
        waiting,
        reply: reply.map(|(follows, restarts, text)| Reply {
            follows,
            restarts,
            text,
        }),
    })
}

/// Return once the user has asked `runner` to stop, or with
/// [`Code::Replaced`] once it is not in charge.
pub(crate) async fn stopped(server: &PgServer, runner: &Runner) -> Result<()> {
    let id = run_id(&runner.run)?;
    let mut signals = server.0.signals.subscribe();
    loop {
        let state = runs::read(&server.0.pool, id).await?;
        state.leads(runner)?;
        if state.stop {
            return Ok(());
        }
        let cares = |signal| signal == Signal::Run(id);
        if !changed(server, &mut signals, std::future::pending(), cares).await {
            // The runner asks again, of another copy.
            return Err(Error::new(Code::Unavailable, "The server is stopping."));
        }
    }
}

/// Return once `runner`'s run has work for it, or with [`Code::Replaced`]
/// once it is to go. Until then, what the user does next is for `runner`.
pub(crate) async fn next(server: &PgServer, runner: &Runner) -> Result<()> {
    let id = run_id(&runner.run)?;
    let mut signals = server.0.signals.subscribe();
    loop {
        let left = match runs::next(server, runner, server.0.idle).await? {
            runs::Next::Work => return Ok(()),
            runs::Next::Wait(left) => left,
        };
        let cares = |signal| signal == Signal::Run(id);
        let changed = changed(server, &mut signals, std::future::pending(), cares);
        if matches!(tokio::time::timeout(left, changed).await, Ok(false)) {
            // The runner asks again, of another copy.
            return Err(Error::new(Code::Unavailable, "The server is stopping."));
        }
    }
}
