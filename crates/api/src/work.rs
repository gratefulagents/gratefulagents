//! The user's own work on a cloud run's files and commands, such as seeing
//! what the run changed and taking some of it back. Only the run's runner can
//! reach them, so the server passes each request on to it, and its answer back,
//! keeping neither. A runner asks for the next one as long as it lives, also
//! between turns; once it is gone, nothing can be done until the user's next
//! message brings another.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use runner_core::changes::{Changed, Changes};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, oneshot};

use crate::{Code, Error, Result, STOP_POLL};

/// How long the server waits for a runner to do the work.
pub const WORK_TIME: Duration = Duration::from_secs(60);

/// What the user asks of a run's files and commands.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Work {
    /// All the run changed, from where it started to now.
    Changes,
    /// Take `file`, as the user saw it, back to how it was when the run
    /// started, or with `part` only that part of it. Nothing changes if the
    /// file is not as they saw it any more.
    TakeBack { file: Changed, part: Option<usize> },
    /// Pack the run's files to move them to the Mac.
    Pack,
    /// Stop the command that goes on as `session` alone.
    StopCommand { session: u32 },
    /// The end of what the command of the call `call_id` printed so far.
    Printed { call_id: String },
}

impl Work {
    /// The command it stops, if it stops one. The conversation is then to say
    /// so, as [`runner_core::commands::stopped_one`] has it.
    pub fn stops(&self) -> Option<u32> {
        match self {
            Self::StopCommand { session } => Some(*session),
            _ => None,
        }
    }
}

/// What came of [`Work`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Worked {
    Changes {
        changes: Changes,
    },
    Packed {
        pack: runner_core::pack::Pack,
    },
    /// None if what it printed is not kept.
    Printed {
        text: Option<String>,
    },
    Done,
    /// Why it could not be done, for the user.
    Failed {
        why: String,
    },
}

impl Worked {
    /// What came of it, as an error if it failed.
    pub fn into_result(self) -> Result<Self> {
        match self {
            Self::Failed { why } => Err(Error::new(Code::BadRequest, why)),
            worked => Ok(worked),
        }
    }
}

/// Work for a runner, numbered so its answer finds the request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asked {
    pub id: u64,
    pub work: Work,
}

/// A runner's answer to [`Asked`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Did {
    pub id: u64,
    pub worked: Worked,
}

/// The reply to a runner asking for work: none if nothing came in time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextAsked {
    pub asked: Option<Asked>,
}

/// Where the work of each run waits for its runner. A server has one.
#[derive(Default)]
pub struct Relay(Mutex<HashMap<String, Desk>>);

#[derive(Default)]
struct Desk {
    asked: VecDeque<Asked>,
    waiting: HashMap<u64, oneshot::Sender<Worked>>,
    /// When a runner last asked for work, or is asking now.
    polled: Option<Instant>,
    came: Arc<Notify>,
    next_id: u64,
}

impl Relay {
    fn desk<T>(&self, run: &str, with: impl FnOnce(&mut Desk) -> T) -> T {
        let mut desks = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        with(desks.entry(run.to_owned()).or_default())
    }

    /// Have the runner of `run` do `work`, and say what came of it.
    pub async fn ask(&self, run: &str, work: Work) -> Result<Worked> {
        let (sent, came) = oneshot::channel();
        let asked = self.desk(run, |desk| {
            // One asks again at least this often while it lives.
            let alive = desk
                .polled
                .is_some_and(|at| at.elapsed() < STOP_POLL + Duration::from_secs(15));
            if !alive {
                return None;
            }
            desk.next_id += 1;
            let id = desk.next_id;
            desk.asked.push_back(Asked { id, work });
            desk.waiting.insert(id, sent);
            desk.came.notify_waiters();
            Some(id)
        });
        let Some(id) = asked else {
            return Err(Error::new(
                Code::Unavailable,
                "The run’s machine in the cloud has stopped, as it waited long for you. Send a \
                 message to start it again, then look once more.",
            ));
        };
        match tokio::time::timeout(WORK_TIME, came).await {
            Ok(Ok(worked)) => Ok(worked),
            _ => {
                self.desk(run, |desk| {
                    desk.asked.retain(|asked| asked.id != id);
                    desk.waiting.remove(&id);
                });
                Err(Error::new(
                    Code::Unavailable,
                    "The run’s machine in the cloud did not answer in time. Look again in a \
                     moment to see what was done.",
                ))
            }
        }
    }

    /// The next work for the runner of `run`, waiting up to `wait` for it.
    pub async fn next(&self, run: &str, wait: Duration) -> Option<Asked> {
        let until = Instant::now() + wait;
        loop {
            let (asked, came) = self.desk(run, |desk| {
                desk.polled = Some(Instant::now());
                (desk.asked.pop_front(), desk.came.clone())
            });
            if asked.is_some() {
                return asked;
            }
            let notified = came.notified();
            tokio::pin!(notified);
            // Anything asked between looking and listening is seen now.
            notified.as_mut().enable();
            if let Some(asked) = self.desk(run, |desk| desk.asked.pop_front()) {
                return Some(asked);
            }
            let left = until.saturating_duration_since(Instant::now());
            if tokio::time::timeout(left, notified).await.is_err() {
                self.desk(run, |desk| desk.polled = Some(Instant::now()));
                return None;
            }
        }
    }

    /// Pass the runner's answer on to whoever asked.
    pub fn answer(&self, run: &str, did: Did) {
        let waiting = self.desk(run, |desk| desk.waiting.remove(&did.id));
        if let Some(waiting) = waiting {
            let _ = waiting.send(did.worked);
        }
    }

    /// Forget all of `run`, which is gone.
    pub fn forget(&self, run: &str) {
        let mut desks = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        desks.remove(run);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn work_goes_to_the_runner_and_its_answer_back() {
        let relay = Arc::new(Relay::default());
        // Nobody to do it.
        let away = relay.ask("r1", Work::Changes).await.unwrap_err();
        assert!(away.message.contains("has stopped"), "{away:?}");
        assert_eq!(relay.next("r1", Duration::from_millis(10)).await, None);

        let runner = {
            let relay = relay.clone();
            tokio::spawn(async move {
                let asked = relay.next("r1", Duration::from_secs(5)).await.unwrap();
                assert_eq!(asked.work, Work::Changes);
                relay.answer(
                    "r1",
                    Did {
                        id: asked.id,
                        worked: Worked::Done,
                    },
                );
            })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(relay.ask("r1", Work::Changes).await.unwrap(), Worked::Done);
        runner.await.unwrap();
        // Another run's runner sees none of it.
        assert_eq!(relay.next("r2", Duration::from_millis(10)).await, None);
    }
}
