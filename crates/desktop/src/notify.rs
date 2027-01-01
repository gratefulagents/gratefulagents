//! Telling the user when a run finishes, fails or needs an answer while the
//! app is not in front, here or in the cloud: a count on the Dock icon, which
//! bounces once, and a notification that opens the run.
//!
//! macOS posts notifications only for an app in a bundle, with an identity of
//! its own. The app as `cargo run` starts it has none, so GPUI leaves them out
//! and it gets the count and the bounce alone.
//!
//! Their phone hears it from the background process, which is told here
//! whether they are at the app, as they need not hear it twice.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use api::News;
use gpui_kit::{App, Context, SystemNotification, Window};
use service::phones::AtApp;
use service::{Service, Status};

use crate::runs::{Listed, Place, RunId};
use crate::sidebar::now;

/// To how many milliseconds it is known when the user last touched this Mac.
const EXACT: i64 = 100;

/// What the user has been told and has not looked at yet.
pub struct Notices {
    /// Where turning them off is kept.
    file: PathBuf,
    pub on: bool,
    /// How each run was when last listed, and whether it asked the user
    /// something.
    seen: HashMap<RunId, (api::Status, bool)>,
    /// The runs with news the user has not looked at, oldest first.
    unseen: Vec<RunId>,
    /// Those their phone shows as new.
    unread: HashSet<RunId>,
    /// Whether they are at the app, as last said.
    said: AtApp,
}

impl Notices {
    pub fn new(home: &Path) -> Self {
        let file = home.join("notifications");
        let off = std::fs::read_to_string(&file).is_ok_and(|said| said.trim() == "off");
        Self {
            file,
            on: !off,
            seen: HashMap::new(),
            unseen: Vec::new(),
            unread: HashSet::new(),
            said: AtApp::default(),
        }
    }

    /// The runs in `list` that the user is to hear about now, if they are
    /// `away` from the app, and what of each. The end of one that `reports` is
    /// for the conversation that gave it work, and they hear of that.
    pub fn listed<'a>(
        &mut self,
        list: &'a [Listed],
        away: bool,
        reports: impl Fn(&Listed) -> bool,
    ) -> Vec<(&'a Listed, News)> {
        let unread = list.iter().filter(|run| run.unread);
        self.unread = unread.map(|run| run.id.clone()).collect();
        let mut news = Vec::new();
        for run in list {
            let now = (run.status.into(), run.asks);
            let before = self.seen.insert(run.id.clone(), now);
            let what = before.and_then(|before| News::of(before, now));
            let what = what.filter(|what| !what.is_reported() || !reports(run));
            if let Some(what) = what.filter(|_| self.on && away) {
                self.unseen.retain(|id| *id != run.id);
                self.unseen.push(run.id.clone());
                news.push((run, what));
            }
        }
        // Those at work again or gone are no news.
        let stale = |id: &RunId| {
            let now = list.iter().find(|run| run.id == *id);
            now.is_none_or(|run| run.status == Status::Running && !run.asks)
        };
        self.unseen.retain(|id| !stale(id));
        self.seen
            .retain(|id, _| list.iter().any(|run| run.id == *id));
        news
    }

    /// The user looked at `run`.
    pub fn looked_at(&mut self, run: &RunId) {
        self.unseen.retain(|id| id != run);
    }

    /// How many runs have news the user has not looked at.
    pub fn count(&self) -> usize {
        self.unseen.len()
    }

    /// Turn them on or off, from now on.
    pub fn switch(&mut self) -> std::io::Result<()> {
        self.on = !self.on;
        self.unseen.clear();
        let said = if self.on { "on" } else { "off" };
        std::fs::write(&self.file, said)
    }

    /// The run a notification is about.
    pub fn run_of(&self, tag: &str) -> Option<RunId> {
        self.seen.keys().find(|id| tag_of(id) == tag).cloned()
    }
}

fn tag_of(run: &RunId) -> String {
    match run.place {
        Place::Here => format!("here:{}", run.id),
        Place::Cloud => format!("cloud:{}", run.id),
    }
}

/// Whether to say how it is `now`, after `said` was said.
fn differs(said: AtApp, now: AtApp) -> bool {
    said.in_front != now.in_front || now.touched_at - said.touched_at > EXACT
}

impl crate::app::App {
    /// Tell the user what is new in `list`, if they are away, and count it on
    /// the Dock.
    pub(crate) fn notice(&mut self, list: &[Listed], window: &Window, cx: &mut App) {
        let away = !window.is_window_active();
        let projects = &self.projects;
        let reports = |run: &Listed| {
            let lead = projects
                .conversation_of(run, list)
                .filter(|_| run.delegated);
            lead.is_some_and(|lead| api::Status::from(lead.status).goes_on())
        };
        for (run, news) in self.notices.listed(list, away, reports) {
            window.request_attention();
            tell(run, news, self.runs.service(), cx);
        }
        self.looked(window, cx);
    }

    /// The user sees the run shown, and those in panes beside it, if they
    /// look at the app at all.
    pub(crate) fn looked(&mut self, window: &Window, cx: &App) {
        if window.is_window_active() {
            for run in self.shown_runs(cx) {
                self.notices.looked_at(&run);
            }
        }
        badge(self.notices.count());
    }

    /// The run shown, and those in panes beside it.
    fn shown_runs(&self, cx: &App) -> Vec<RunId> {
        let shown = self.shown.iter().map(|shown| shown.read(cx).run.clone());
        let beside = self.panes.layout.runs().flatten().cloned();
        shown.chain(beside.filter(|_| self.split())).collect()
    }

    /// Say whether the user is at the app, if that is new, and what they see
    /// there that their phone shows as new.
    pub(crate) fn at_app(&mut self, window: &Window, cx: &App) {
        let in_front = window.is_window_active() && has_screen();
        let said = &mut self.notices.said;
        // What they do elsewhere is of no use to anyone.
        if !in_front && !said.in_front {
            return;
        }
        let now = AtApp {
            in_front,
            touched_at: now() - untouched().as_millis() as i64,
        };
        if differs(*said, now) {
            *said = now;
            self.runs.service().at_app(now);
        }
        if now.is_there() {
            for run in self.shown_runs(cx) {
                if self.notices.unread.remove(&run) {
                    let service = self.runs.service().clone();
                    tokio::spawn(async move { service.saw(&run.id).await });
                }
            }
        }
    }

    /// Show the run the notification `tag` is about.
    pub(crate) fn open_notified(&mut self, tag: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(run) = self.notices.run_of(tag) {
            self.show(Some(run), window, cx);
        }
    }

    /// Turn notifications on or off, from now on.
    pub(crate) fn switch_notices(&mut self, cx: &mut Context<Self>) {
        let switched = self.notices.switch().map_err(anyhow::Error::from);
        badge(self.notices.count());
        self.done(switched, cx);
    }
}

/// Tell the user `news` of `run`, with what it says to that if it is here.
fn tell(run: &Listed, news: News, service: &Service, cx: &App) {
    let (id, title, service) = (run.id.clone(), run.title.clone(), service.clone());
    let tag = tag_of(&id);
    let says = tokio::spawn(async move {
        match id.place {
            Place::Here => service.says(&id.id).await,
            Place::Cloud => None,
        }
    });
    cx.spawn(async move |cx| {
        let says = says.await.ok().flatten();
        cx.update(|cx| {
            cx.show_system_notification(SystemNotification {
                tag: tag.into(),
                title: title.into(),
                body: news.told(says.as_deref()).into(),
                actions: Vec::new(),
            });
        });
    })
    .detach();
}

/// Even when started without an app bundle, as with `cargo run`.
#[cfg(target_os = "macos")]
pub fn dock_icon(png: &[u8]) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    let main = MainThreadMarker::new().expect("GPUI starts on the main thread");
    if let Some(icon) = NSImage::initWithData(main.alloc(), &NSData::with_bytes(png)) {
        let app = NSApplication::sharedApplication(main);
        // SAFETY: the image is non-null and this is the main thread.
        unsafe { app.setApplicationIconImage(Some(&icon)) };
    }
}

/// Show `count` on the app's Dock icon, or nothing for none.
#[cfg(target_os = "macos")]
pub fn badge(count: usize) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;
    use objc2_foundation::NSString;

    if let Some(main) = MainThreadMarker::new() {
        let tile = NSApplication::sharedApplication(main).dockTile();
        let label = (count > 0).then(|| NSString::from_str(&count.to_string()));
        tile.setBadgeLabel(label.as_deref());
    }
}

#[cfg(not(target_os = "macos"))]
pub fn badge(_count: usize) {}

/// Whether this Mac's screen and keys are this user's now, rather than those of
/// another who is signed in as well.
#[cfg(target_os = "macos")]
pub(crate) fn has_screen() -> bool {
    use std::os::unix::fs::MetadataExt as _;

    unsafe extern "C" {
        fn getuid() -> u32;
    }
    // SAFETY: getuid cannot fail.
    let own = unsafe { getuid() };
    // The system gives this to whoever that is.
    std::fs::metadata("/dev/console").is_ok_and(|console| console.uid() == own)
}

#[cfg(not(target_os = "macos"))]
fn has_screen() -> bool {
    true
}

/// For how long the user has touched neither keys, mouse nor trackpad.
#[cfg(target_os = "macos")]
fn untouched() -> Duration {
    const HARDWARE: i32 = 1;
    const ANYTHING: u32 = u32::MAX;
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(source: i32, event: u32) -> f64;
    }
    // SAFETY: it takes two numbers, each of which it knows.
    let seconds = unsafe { CGEventSourceSecondsSinceLastEventType(HARDWARE, ANYTHING) };
    Duration::try_from_secs_f64(seconds).unwrap_or_default()
}

#[cfg(not(target_os = "macos"))]
fn untouched() -> Duration {
    Duration::ZERO
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(id: &str, place: Place, status: Status) -> Listed {
        Listed {
            id: RunId {
                place,
                id: id.into(),
            },
            title: id.into(),
            source: String::new(),
            plain: false,
            folder: None,
            repository: None,
            coordinator: false,
            project: None,
            delegated: false,
            workspace: None,
            worktree: None,
            model: String::new(),
            effort: None,
            status,
            asks: status == Status::Asking,
            problem: None,
            commands: Vec::new(),
            subagent_names: Default::default(),
            unread: false,
            updated_at: 0,
        }
    }

    fn told(notices: &mut Notices, list: &[Listed], away: bool) -> Vec<(String, News)> {
        let news = notices.listed(list, away, |run| run.delegated);
        news.into_iter()
            .map(|(run, news)| (run.title.clone(), news))
            .collect()
    }

    #[test]
    fn the_user_hears_of_what_ended_while_they_were_away() {
        let home = tempfile::tempdir().unwrap();
        let mut notices = Notices::new(home.path());
        let at_work = [
            run("a", Place::Here, Status::Running),
            run("b", Place::Cloud, Status::Running),
            run("c", Place::Here, Status::Running),
            run("d", Place::Here, Status::Running),
            run("e", Place::Here, Status::Done),
        ];
        assert!(told(&mut notices, &at_work, true).is_empty(), "nothing new");
        let ended = [
            run("a", Place::Here, Status::Done),
            run("b", Place::Cloud, Status::Asking),
            run("c", Place::Here, Status::Failed),
            // The user stopped it.
            run("d", Place::Here, Status::Stopped),
            run("e", Place::Here, Status::Done),
        ];
        let news = told(&mut notices, &ended, true);
        let expected = [
            ("a".to_owned(), News::Done),
            ("b".to_owned(), News::Asks),
            ("c".to_owned(), News::Failed),
        ];
        assert_eq!(news, expected);
        assert_eq!(notices.count(), 3);
        assert!(told(&mut notices, &ended, true).is_empty(), "told once");

        // Looked at, or at work again: no longer counted.
        notices.looked_at(&ended[0].id);
        let again = [
            run("b", Place::Cloud, Status::Running),
            run("c", Place::Here, Status::Failed),
        ];
        told(&mut notices, &again, true);
        assert_eq!(notices.count(), 1);
        assert_eq!(notices.run_of("here:c"), Some(again[1].id.clone()));

        // One that asks while its subagents work is news once: not again as
        // it goes idle, nor once it was answered.
        let asks = Listed {
            asks: true,
            ..run("b", Place::Cloud, Status::Running)
        };
        let asks = [asks, again[1].clone()];
        let expected = [("b".to_owned(), News::Asks)];
        assert_eq!(told(&mut notices, &asks, true), expected);
        assert_eq!(notices.count(), 2);
        let idle = [run("b", Place::Cloud, Status::Asking), again[1].clone()];
        assert!(told(&mut notices, &idle, true).is_empty());
        assert_eq!(notices.count(), 2);
        assert!(told(&mut notices, &again, true).is_empty());
        assert_eq!(notices.count(), 1);

        // Nobody is told while they look, or once it is off, even later.
        let asked = [run("b", Place::Cloud, Status::Asking)];
        assert!(told(&mut notices, &asked, false).is_empty());
        notices.switch().unwrap();
        assert_eq!(notices.count(), 0);
        let mut later = Notices::new(home.path());
        assert!(!later.on);
        told(&mut later, &again, true);
        assert!(told(&mut later, &asked, true).is_empty());
    }

    #[test]
    fn a_worker_of_a_conversation_is_news_only_when_it_asks_or_was_cut_off() {
        let home = tempfile::tempdir().unwrap();
        let mut notices = Notices::new(home.path());
        let worker = |status| {
            [Listed {
                delegated: true,
                ..run("a", Place::Here, status)
            }]
        };
        for (now, news) in [
            (Status::Done, None),
            (Status::Failed, None),
            (Status::Asking, Some(News::Asks)),
            (Status::Interrupted, Some(News::Interrupted)),
        ] {
            told(&mut notices, &worker(Status::Running), true);
            let heard = told(&mut notices, &worker(now), true);
            assert_eq!(heard.first().map(|(_, news)| *news), news, "{now:?}");
        }
    }

    #[test]
    fn it_is_said_that_the_user_is_here_when_that_is_new() {
        let at = |in_front, touched_at| AtApp {
            in_front,
            touched_at,
        };
        for (now, new) in [
            (at(true, 10_003), false),
            (at(true, 11_000), true),
            (at(false, 10_000), true),
        ] {
            assert_eq!(differs(at(true, 10_000), now), new, "{now:?}");
        }
    }
}
