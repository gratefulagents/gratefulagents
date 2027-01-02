//! Telling the phones that want to hear it what the runs did, unless the user
//! sees it anyway, and keeping in mind which was told what.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use api::{Code, News, Status};
use serde::Serialize;
use tokio::sync::watch;
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{Instant, sleep, timeout};

use crate::push::{KEPT, Notification};
use crate::{Place, Run};

/// How long until something that failed is tried again, at first and at most.
const AGAIN: Duration = Duration::from_secs(2);
const AT_MOST: Duration = Duration::from_secs(5 * 60);
/// How long a page that is open gets to say that it shows what is new, and the
/// user then to touch it.
const SHOWS: Duration = Duration::from_secs(2);
const TOUCHES: Duration = Duration::from_secs(20);
/// How long a notification may be on its way.
const ARRIVES: Duration = Duration::from_secs(3);

/// Tell the phones of `place` what its runs do, for as long as this is polled.
pub async fn tell<P: Place>(place: Arc<P>) {
    let mut known: HashMap<String, (Status, bool)> = HashMap::new();
    // What is being told, by the run it is about.
    let mut telling: HashMap<String, AbortHandle> = HashMap::new();
    let mut tasks = JoinSet::new();
    loop {
        if let Ok(mut runs) = place.watch_runs().await {
            while let Some(runs) = runs.recv().await {
                place.push().heard.listed(&runs);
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
                    if let Some(news) = last.and_then(|last| run.news(last)) {
                        let id = run.id.clone();
                        telling.insert(id, tasks.spawn(about(place.clone(), run, news)));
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

/// Tell each phone that wants to hear it the `news` of a run, unless the user
/// saw that already. One that cannot be told yet is told once it can be.
async fn about<P: Place>(place: Arc<P>, run: Run, news: News) {
    let push = place.push();
    let mut telling = Some(push.telling());
    // Either may take a while to know.
    tokio::select! {
        true = place.seen() => return,
        true = push.heard.is_seen(&run.id) => return,
        else => {}
    }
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
            // They may have looked at it meanwhile, or answered.
            if !push.heard.is_news(&run.id) {
                return;
            }
            if let Some(body) = to.wants.told(news, run.says.as_deref()) {
                let what = Notification {
                    title: &run.title,
                    body: &body,
                    run: Some(&run.id),
                };
                match push.send(&to, &what).await {
                    Err(error) if error.code.is_transient() => {
                        left = true;
                        continue;
                    }
                    Err(error) if error.code == Code::NotFound => {
                        // It says so again if it wants to hear more.
                        let _ = place.subscribe(&phone, None).await;
                    }
                    Err(error) => eprintln!("A device was not notified: {error}"),
                    Ok(()) => push.heard.told(&phone, &run.id),
                }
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

/// What there is to hear of the runs, and who heard or saw it. It is kept in
/// memory alone: without it a phone is told once more than it needs, and a tap
/// on a notification may open the list instead of the run.
#[derive(Default)]
pub(crate) struct Heard {
    /// The runs with something new, which ask or ended unread.
    news: Mutex<Vec<String>>,
    /// Those that a page which is open says it shows, and whether the user is
    /// there to see it.
    shown: watch::Sender<HashMap<String, bool>>,
    /// Shared with the pages that are open.
    open: Arc<()>,
    /// Which phone was told of which run, and when.
    told: Mutex<HashMap<(String, String), Instant>>,
}

/// The runs a phone was told of, but shows no notification of any more: they
/// were tapped or swiped away.
#[derive(Default, Serialize)]
pub(crate) struct Gone {
    runs: Vec<String>,
    /// Whether another may still be on its way.
    more: bool,
}

impl Heard {
    /// Take in how the runs are now. What was shown or told of one that has
    /// nothing new any more is over.
    fn listed(&self, runs: &[Run]) {
        let news = runs.iter().filter(|run| run.asks || run.unread);
        let news: Vec<String> = news.map(|run| run.id.clone()).collect();
        self.shown.send_if_modified(|shown| {
            shown.retain(|run, _| news.contains(run));
            false
        });
        lock(&self.told).retain(|(_, run), _| news.contains(run));
        *lock(&self.news) = news;
    }

    /// The runs with something new.
    pub fn news(&self) -> Vec<String> {
        lock(&self.news).clone()
    }

    /// Whether `run` has something new that the user has not seen on a page.
    fn is_news(&self, run: &str) -> bool {
        let is_seen = self.shown.borrow().get(run) == Some(&true);
        !is_seen && lock(&self.news).iter().any(|news| news == run)
    }

    /// A page is open for as long as this is kept.
    pub fn open(&self) -> Arc<()> {
        self.open.clone()
    }

    /// A page shows what is new about `run`, which the user has `seen` if they
    /// are there.
    pub fn show(&self, run: String, seen: bool) {
        self.shown
            .send_modify(|shown| *shown.entry(run).or_default() |= seen);
    }

    /// Whether the user sees what is new about `run` on a page. Returns once
    /// that is known.
    async fn is_seen(&self, run: &str) -> bool {
        if Arc::strong_count(&self.open) == 1 {
            return false;
        }
        let mut shown = self.shown.subscribe();
        // A phone that was locked looks as if its page were still open.
        let shows = shown.wait_for(|shown| shown.contains_key(run));
        if timeout(SHOWS, shows).await.is_err() {
            return false;
        }
        let seen = shown.wait_for(|shown| shown.get(run) == Some(&true));
        timeout(TOUCHES, seen).await.is_ok()
    }

    fn told(&self, phone: &str, run: &str) {
        lock(&self.told).insert((phone.into(), run.into()), Instant::now());
    }

    /// The user opened `run` on `phone`, which takes away what was said of it.
    pub fn opened(&self, phone: &str, run: &str) {
        lock(&self.told).remove(&(phone.to_owned(), run.to_owned()));
    }

    /// Which of the notifications `phone` got are gone, if it shows those of
    /// the runs `there`. Each is said once.
    pub fn gone(&self, phone: &str, there: &[String]) -> Gone {
        let mut gone = Gone::default();
        lock(&self.told).retain(|(to, run), at| {
            if to != phone || there.contains(run) {
                return true;
            }
            let arrives = at.elapsed() < ARRIVES;
            gone.more |= arrives;
            if !arrives {
                gone.runs.push(run.clone());
            }
            arrives
        });
        gone
    }
}

fn lock<T>(kept: &Mutex<T>) -> MutexGuard<'_, T> {
    kept.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use tokio::time::sleep_until;

    use super::*;

    fn run(id: &str) -> Run {
        Run {
            id: id.into(),
            title: String::new(),
            project: String::new(),
            folder: String::new(),
            status: Status::Done,
            asks: false,
            unread: true,
            says: None,
            model: String::new(),
            effort: None,
            updated_at: 0,
            commands: Vec::new(),
            subagents: Default::default(),
            reports: false,
        }
    }

    #[test]
    fn how_a_run_ended_that_reports_is_told_by_its_conversation() {
        let news = |reports, status| {
            let asks = status == Status::Asking;
            let now = Run {
                status,
                asks,
                reports,
                ..run("a")
            };
            now.news((Status::Running, false))
        };
        for (status, own, reported) in [
            (Status::Done, Some(News::Done), None),
            (Status::Failed, Some(News::Failed), None),
            (Status::Asking, Some(News::Asks), Some(News::Asks)),
            (
                Status::Interrupted,
                Some(News::Interrupted),
                Some(News::Interrupted),
            ),
            (Status::Stopped, None, None),
        ] {
            assert_eq!(news(false, status), own, "{status:?}");
            assert_eq!(news(true, status), reported, "{status:?}");
        }
    }

    /// Whether the user sees what is new about a run on a page that is open,
    /// which says it shows that and whether they saw it after so many seconds.
    /// And how many it takes to know.
    async fn seen(says: &[(u64, bool)]) -> (bool, u64) {
        let heard = Heard::default();
        let _page = heard.open();
        let since = Instant::now();
        let page = async {
            for (after, seen) in says {
                sleep_until(since + Duration::from_secs(*after)).await;
                heard.show("a".into(), *seen);
            }
            std::future::pending().await
        };
        let seen = tokio::select! {
            seen = heard.is_seen("a") => seen,
            seen = page => seen,
        };
        (seen, since.elapsed().as_secs())
    }

    #[tokio::test(start_paused = true)]
    async fn what_a_page_shows_is_seen_once_the_user_touches_it() {
        for (says, expected) in [
            (&[(1, true)][..], (true, 1)),
            (&[(1, false), (15, true)], (true, 15)),
            // It lies on a table.
            (&[(1, false)], (false, 21)),
            // It was locked, and may be opened again.
            (&[], (false, 2)),
            (&[(3, true)], (false, 2)),
        ] {
            assert_eq!(seen(says).await, expected, "{says:?}");
        }
        assert!(!Heard::default().is_seen("a").await, "none is open");
    }

    #[tokio::test(start_paused = true)]
    async fn a_phone_finds_out_which_of_its_notifications_are_gone() {
        let heard = Heard::default();
        let runs = ["a", "b", "c"].map(run);
        heard.listed(&runs);
        for run in ["a", "b", "c"] {
            heard.told("iPhone", run);
            heard.told("iPad", run);
        }
        let gone = |there: &[&str]| {
            let there: Vec<String> = there.iter().map(|run| run.to_string()).collect();
            let Gone { runs, more } = heard.gone("iPhone", &there);
            (runs, more)
        };
        // They may still arrive.
        assert_eq!(gone(&["a"]), (vec![], true));
        sleep(ARRIVES).await;
        heard.opened("iPhone", "b");
        assert_eq!(gone(&["a"]), (vec!["c".into()], false));
        assert_eq!(gone(&["a"]), (vec![], false), "it is said once");
        // It was read, so nobody wants to get to it any more.
        heard.listed(&runs[1..]);
        assert_eq!(gone(&[]), (vec![], false));
    }
}
