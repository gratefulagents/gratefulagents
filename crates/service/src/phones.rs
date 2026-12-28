//! The runs on this Mac on the user's phone: where its web app ([`remote`])
//! listens, who is let in, and how they find it. Only the process that holds
//! the service lock listens, on a port that no other machine reaches.
//! Tailscale leads there from the user's own devices, wherever those are.
//!
//! Phones that want to be are told what the runs did, unless the user sees it
//! at the app ([`AtApp`]) or on a phone already.

mod place;
mod tailscale;

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result};
use axum::serve::ListenerExt as _;
use remote::Push;
use runner_core::sandbox::REMOTE_PORT;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::sqlite::SqlitePool;
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::db::now;
use crate::{Service, lock};

/// How long a code that lets a phone in is good.
const GOOD_FOR: Duration = Duration::from_secs(10 * 60);
/// How long until a port that was taken is tried again.
const AGAIN: Duration = Duration::from_secs(2);
/// How long a phone in the middle of something may hold up closing.
const CLOSING: Duration = Duration::from_secs(2);

/// How it is with phones on this Mac.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub on: bool,
    /// Where phones find the web app, once Tailscale said so.
    pub address: Option<String>,
    /// What keeps them from it.
    pub problem: Option<Problem>,
    /// Those that are let in, in the order they were.
    pub phones: Vec<Phone>,
}

impl Status {
    /// The address, if a phone that opens it now gets here.
    pub fn ready(&self) -> Option<&str> {
        self.address.as_deref().filter(|_| self.problem.is_none())
    }
}

/// What the user has to see to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    pub text: String,
    /// The page to do it on, if there is one.
    pub link: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct Phone {
    pub id: String,
    pub name: String,
    /// In milliseconds since 1970.
    pub seen_at: i64,
}

/// What lets one phone in, once. The link holds the code, so this is only for
/// the user's eyes.
#[derive(Serialize, Deserialize)]
pub struct Pairing {
    pub link: String,
    /// In milliseconds since 1970.
    pub ends_at: i64,
}

/// Where phones come in.
#[derive(Clone, Debug)]
pub struct Door {
    /// The port on this Mac.
    pub port: u16,
    /// Where Tailscale's program may be.
    pub tailscale: Vec<PathBuf>,
    /// The push services they may be notified through, as
    /// [`remote::SERVICES`] says them.
    pub push: Vec<String>,
}

impl Default for Door {
    fn default() -> Self {
        Self {
            port: REMOTE_PORT,
            tailscale: tailscale::PROGRAMS.map(PathBuf::from).into(),
            push: remote::SERVICES.map(str::to_owned).into(),
        }
    }
}

/// Whether the user is at the app, as the app says every now and then.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AtApp {
    /// Whether it is in front of all else.
    pub in_front: bool,
    /// When they last touched this Mac, in milliseconds since 1970.
    pub touched_at: i64,
}

impl AtApp {
    /// How long they may touch nothing, with the app in front, and still be
    /// there, in milliseconds.
    const THERE: i64 = 60_000;

    /// For how many milliseconds they are taken to be there yet, or 0.
    fn left(&self) -> i64 {
        match self.in_front {
            true => (self.touched_at + Self::THERE - now()).clamp(0, Self::THERE),
            false => 0,
        }
    }

    pub fn is_there(&self) -> bool {
        self.left() > 0
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Request {
    Status,
    Check,
    Switch(bool),
    Pair,
    Cancel,
    Remove(String),
    AtApp(AtApp),
}

impl Service {
    async fn ask_phones<T: DeserializeOwned>(&self, request: Request) -> Result<T> {
        let background = self.0.background.as_ref();
        let background = background.context("phones reach only runs in the background")?;
        Ok(serde_json::from_value(background.phones(request).await?)?)
    }

    /// How it is with phones, as far as that is known.
    pub async fn phones(&self) -> Result<Status> {
        self.ask_phones(Request::Status).await
    }

    /// As [`Service::phones`], once Tailscale was asked to lead here again.
    pub async fn check_phones(&self) -> Result<Status> {
        self.ask_phones(Request::Check).await
    }

    /// Let the phones that were paired in, or none. They stay paired.
    pub async fn switch_phones(&self, on: bool) -> Result<Status> {
        self.ask_phones(Request::Switch(on)).await
    }

    /// A link that lets one more in. Any given before is no longer good.
    pub async fn pair_phone(&self) -> Result<Pairing> {
        self.ask_phones(Request::Pair).await
    }

    /// Have the link given last let nobody in any more.
    pub async fn cancel_pairing(&self) -> Result<Status> {
        self.ask_phones(Request::Cancel).await
    }

    /// Let the phone `id` in no more, and end what it has open.
    pub async fn remove_phone(&self, id: &str) -> Result<Status> {
        self.ask_phones(Request::Remove(id.to_owned())).await
    }

    /// Say whether the user is at the app. Phones are not told what they see
    /// there.
    pub fn at_app(&self, now: AtApp) {
        if let Some(background) = &self.0.background {
            background.at_app(now);
        }
    }

    /// What a run does now, or did or said last, in a line as phones show it.
    pub async fn says(&self, run: &str) -> Option<String> {
        let db = &self.0.db;
        let run = db.run(run).await.ok()??;
        place::gist(&run, db).await
    }
}

#[derive(Default)]
struct State {
    on: AtomicBool,
    /// Why nothing listens, though it is on.
    shut: Mutex<Option<Problem>>,
    /// The address, or why there is none. None until Tailscale was asked.
    address: Mutex<Option<Result<String, Problem>>>,
    code: Mutex<Option<Code>>,
    /// Sent whenever a phone is removed.
    removed: watch::Sender<()>,
    at_app: watch::Sender<AtApp>,
}

impl State {
    /// Let the phone `id` in no more, and end what it has open.
    async fn forget(&self, id: &str, phones: &SqlitePool) -> Result<()> {
        let gone = sqlx::query("DELETE FROM phones WHERE id = $1").bind(id);
        gone.execute(phones).await?;
        self.removed.send_replace(());
        Ok(())
    }
}

struct Code {
    digest: String,
    ends_at: i64,
}

struct Listening {
    stop: CancellationToken,
    task: JoinHandle<()>,
}

impl Listening {
    async fn stop(mut self) {
        self.stop.cancel();
        if tokio::time::timeout(CLOSING, &mut self.task).await.is_err() {
            self.task.abort();
        }
    }
}

pub(crate) struct Manager {
    service: Service,
    door: Door,
    state: Arc<State>,
    push: Arc<Push>,
    listening: tokio::sync::Mutex<Option<Listening>>,
    /// Tailscale is asked one thing at a time. It may take long, which turning
    /// this off must not wait for.
    leading: tokio::sync::Mutex<()>,
}

impl Manager {
    pub(crate) async fn open(service: Service, door: Door) -> Result<Self> {
        let kept = sqlx::query_as("SELECT is_on, push_key FROM phone_settings");
        let kept = kept.fetch_one(service.0.db.pool()).await?;
        let (on, key): (bool, Option<Vec<u8>>) = kept;
        let key = match key {
            Some(key) => key,
            None => {
                let key = Push::new_key();
                sqlx::query("UPDATE phone_settings SET push_key = $1")
                    .bind(&key)
                    .execute(service.0.db.pool())
                    .await?;
                key
            }
        };
        let push = Push::new(&key, door.push.clone())?;
        let manager = Self {
            service,
            door,
            state: Arc::new(State {
                on: AtomicBool::new(on),
                ..State::default()
            }),
            push: Arc::new(push),
            listening: tokio::sync::Mutex::default(),
            leading: tokio::sync::Mutex::default(),
        };
        // Tailscale remembers where it leads by itself.
        if on {
            *manager.listening.lock().await = Some(manager.listen().await);
        }
        Ok(manager)
    }

    pub(crate) fn enabled(&self) -> bool {
        self.state.on.load(Ordering::Relaxed)
    }

    /// Whether phones are being told something just now.
    pub(crate) fn telling(&self) -> bool {
        self.push.is_telling()
    }

    pub(crate) async fn stop(&self) {
        let listening = self.listening.lock().await.take();
        if let Some(listening) = listening {
            listening.stop().await;
        }
    }

    pub(crate) async fn handle(&self, request: Request) -> Result<Value> {
        match request {
            Request::Check if self.enabled() => self.lead().await,
            Request::Status | Request::Check => {}
            Request::Switch(on) => self.switch(on).await?,
            Request::Pair => return Ok(serde_json::to_value(self.pair().await?)?),
            Request::Cancel => *lock(&self.state.code) = None,
            Request::Remove(id) => self.state.forget(&id, self.service.0.db.pool()).await?,
            Request::AtApp(now) => {
                self.state.at_app.send_replace(now);
                return Ok(Value::Null);
            }
        }
        Ok(serde_json::to_value(self.status().await?)?)
    }

    async fn status(&self) -> Result<Status> {
        let phones = sqlx::query_as("SELECT id, name, seen_at FROM phones ORDER BY id");
        let mut status = Status {
            on: self.enabled(),
            phones: phones.fetch_all(self.service.0.db.pool()).await?,
            ..Status::default()
        };
        if status.on {
            match lock(&self.state.address).clone() {
                Some(Ok(address)) => status.address = Some(address),
                Some(Err(problem)) => status.problem = Some(problem),
                None => {}
            }
            let shut = lock(&self.state.shut).clone();
            status.problem = shut.or(status.problem);
        }
        Ok(status)
    }

    async fn switch(&self, on: bool) -> Result<()> {
        {
            let mut listening = self.listening.lock().await;
            sqlx::query("UPDATE phone_settings SET is_on = $1")
                .bind(on)
                .execute(self.service.0.db.pool())
                .await?;
            self.state.on.store(on, Ordering::Relaxed);
            if !on {
                *lock(&self.state.code) = None;
                if let Some(open) = listening.take() {
                    open.stop().await;
                }
            } else if listening.is_none() {
                *listening = Some(self.listen().await);
            }
        }
        self.lead().await;
        Ok(())
    }

    /// Have Tailscale lead here, or no longer, as this is on or off.
    async fn lead(&self) {
        let _one = self.leading.lock().await;
        let Door {
            port, tailscale, ..
        } = &self.door;
        let address = if self.enabled() {
            Some(tailscale::lead(tailscale, *port).await)
        } else {
            tailscale::close(tailscale).await;
            None
        };
        *lock(&self.state.address) = address;
    }

    async fn pair(&self) -> Result<Pairing> {
        let status = self.status().await?;
        let address = status.ready();
        let address = address.context("Your devices can’t reach this Mac yet.")?;
        let code = remote::secret();
        let ends_at = now() + GOOD_FOR.as_millis() as i64;
        *lock(&self.state.code) = Some(Code {
            digest: remote::digest(&code),
            ends_at,
        });
        // What follows `#` is neither sent nor logged with the page.
        Ok(Pairing {
            link: format!("{address}/#pair={code}"),
            ends_at,
        })
    }

    /// Let phones in from now on, and notify them.
    async fn listen(&self) -> Listening {
        let port = self.door.port;
        let bound = TcpListener::bind(("127.0.0.1", port)).await;
        *lock(&self.state.shut) = bound.as_ref().err().map(|error| taken(port, error));
        let stop = CancellationToken::new();
        let place = Arc::new(place::Runs {
            service: self.service.clone(),
            state: self.state.clone(),
            push: self.push.clone(),
            name: computer_name().await,
            stop: stop.clone(),
            gists: Arc::default(),
        });
        Listening {
            stop,
            task: tokio::spawn(async move {
                tokio::select! {
                    () = let_in(place.clone(), port, bound) => {}
                    () = remote::tell(place) => {}
                }
            }),
        }
    }
}

/// Serve the web app until `place` is to stop, once `port` is free.
async fn let_in(place: Arc<place::Runs>, port: u16, mut bound: io::Result<TcpListener>) {
    let stop = place.stop.clone();
    let listener = loop {
        if let Ok(listener) = bound {
            break listener;
        }
        tokio::select! {
            () = stop.cancelled() => return,
            () = tokio::time::sleep(AGAIN) => {}
        }
        bound = TcpListener::bind(("127.0.0.1", port)).await;
    };
    *lock(&place.state.shut) = None;
    // What an agent writes goes out word by word.
    let listener = listener.tap_io(|phone| drop(phone.set_nodelay(true)));
    let serving = axum::serve(listener, remote::router(place));
    // It never fails.
    let _ = serving.with_graceful_shutdown(stop.cancelled_owned()).await;
}

fn taken(port: u16, error: &io::Error) -> Problem {
    let text = match error.kind() {
        io::ErrorKind::AddrInUse => format!(
            "Your devices come in through port {port} of this Mac, which another program uses. If \
             that is another copy of gratefulagents, turn Remote off there."
        ),
        _ => format!("Your devices can’t come in through port {port} of this Mac: {error}"),
    };
    Problem { text, link: None }
}

/// What the user calls this Mac.
async fn computer_name() -> String {
    let mut ask = Command::new("/usr/sbin/scutil");
    let named = ask.args(["--get", "ComputerName"]).output().await;
    let name = named.map(|named| String::from_utf8_lossy(&named.stdout).trim().to_owned());
    let name = name.unwrap_or_default();
    match name.as_str() {
        "" => "Your Mac".into(),
        _ => name,
    }
}

#[cfg(test)]
mod tests {
    use remote::Place as _;
    use rig_core::http_client::DynHttpClient;
    use rig_core::test_utils::SequencedHttpClient;

    use super::*;

    #[tokio::test]
    async fn a_code_is_no_longer_good_once_its_time_is_over() {
        let home = tempfile::tempdir().unwrap();
        let http = DynHttpClient::new(SequencedHttpClient::default());
        let place = place::Runs {
            service: Service::open(home.path(), http).await.unwrap(),
            state: Arc::default(),
            push: Arc::new(Push::new(&Push::new_key(), Vec::new()).unwrap()),
            name: String::new(),
            stop: CancellationToken::new(),
            gists: Arc::default(),
        };
        let code = remote::secret();
        for (ends_at, good) in [(now(), false), (now() + 60_000, true)] {
            *lock(&place.state.code) = Some(Code {
                digest: remote::digest(&code),
                ends_at,
            });
            let paired = place.pair(&code, "iPhone", "digest").await;
            assert_eq!(paired.is_ok(), good);
        }
    }
}
