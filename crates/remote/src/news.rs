//! Telling the phones that want to hear it what the runs did.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use api::{Code, Status, news};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{Instant, sleep};

use crate::push::{KEPT, Notification};
use crate::{Place, Run};

/// How long until something that failed is tried again, at first and at most.
const AGAIN: Duration = Duration::from_secs(2);
const AT_MOST: Duration = Duration::from_secs(5 * 60);

/// Tell the phones of `place` what its runs do, for as long as this is polled.
pub async fn tell<P: Place>(place: Arc<P>) {
    let mut known: HashMap<String, (Status, bool)> = HashMap::new();
    // What is being told, by the run it is about.
    let mut telling: HashMap<String, AbortHandle> = HashMap::new();
    let mut tasks = JoinSet::new();
    loop {
        if let Ok(mut runs) = place.watch_runs().await {
            while let Some(runs) = runs.recv().await {
                let before = std::mem::take(&mut known);
                for run in runs {
                    let now = (run.status, run.asks);
                    let last = before.get(&run.id).copied();
                    known.insert(run.id.clone(), now);
                    let words = |(status, asks): (Status, bool)| status.words(asks);
                    if last.map(words) == Some(words(now)) {
                        continue;
                    }
                    // What it was before is no news any more.
                    if let Some(old) = telling.remove(&run.id) {
                        old.abort();
                    }
                    if let Some(what) = last.and_then(|last| news(last, now)) {
                        let id = run.id.clone();
                        telling.insert(id, tasks.spawn(about(place.clone(), run, what)));
                    }
                }
                telling.retain(|id, task| {
                    let there = known.contains_key(id);
                    if !there {
                        task.abort();
                    }
                    there && !task.is_finished()
                });
                while tasks.try_join_next().is_some() {}
            }
        }
        sleep(AGAIN).await;
    }
}

/// Tell each phone that wants to hear it `what` the run did, unless the user
/// saw that already. One that cannot be told yet is told once it can be.
async fn about<P: Place>(place: Arc<P>, run: Run, what: &'static str) {
    let mut telling = Some(place.push().telling());
    if place.seen().await {
        return;
    }
    let what = Notification {
        title: &run.title,
        body: what,
        run: Some(&run.id),
    };
    let since = Instant::now();
    let mut wait = AGAIN;
    let mut done = HashSet::new();
    loop {
        let phones = place.subscribed().await;
        let mut left = phones.is_err();
        for (phone, to) in phones.unwrap_or_default() {
            if done.contains(&phone) {
                continue;
            }
            match place.push().send(&to, &what).await {
                Err(error) if error.code.is_transient() => {
                    left = true;
                    continue;
                }
                Err(error) if error.code == Code::NotFound => {
                    // It says so again if it wants to hear more.
                    let _ = place.subscribe(&phone, None).await;
                }
                Err(error) => eprintln!("A device was not notified: {error}"),
                Ok(()) => {}
            }
            done.insert(phone);
        }
        if !left || since.elapsed() > KEPT {
            return;
        }
        // This can go on for a day.
        telling.take();
        sleep(wait).await;
        wait = (wait * 2).min(AT_MOST);
    }
}
