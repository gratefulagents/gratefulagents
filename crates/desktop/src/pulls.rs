//! What GitHub says of the pull requests a run opened, which
//! [`runner_core::told`] finds.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use gpui_kit::{Context, Task};
use runner_core::github::{self, Api, PullState};
use runner_core::told::pulls::{self, Created};

use crate::app::{Abort, App};
use crate::git;
use crate::runs::Place;
use crate::ship::Pulled;

#[derive(Default)]
pub struct Pulls {
    pub told: pulls::Pulls,
    /// What was last read of each, by its address.
    read: HashMap<String, Read>,
    reading: Option<Task<()>>,
}

struct Read {
    details: Option<Pulled>,
    again: Instant,
}

impl Pulls {
    pub fn details(&self, one: &Created) -> Option<&Pulled> {
        self.read.get(&one.url())?.details.as_ref()
    }
}

impl Pulled {
    pub fn state(&self) -> &'static str {
        match self.pull.state {
            PullState::Closed if self.pull.merged => "Merged",
            PullState::Closed => "Closed",
            PullState::Open if self.pull.draft => "Draft",
            PullState::Open => "Open",
        }
    }
}

impl App {
    /// Only while the overview of this run is on screen. A link works even
    /// when there is no checkout, no access to GitHub, or no network.
    pub(crate) fn refresh_pulls(&self, cx: &mut Context<Self>) {
        let (Some(shown), Some(run)) = (&self.shown, self.shown_run(cx)) else {
            return;
        };
        let pulls = &shown.read(cx).pulls;
        if pulls.reading.is_some() {
            return;
        }
        let now = Instant::now();
        let due = pulls.told.shown().find(|one| {
            let read = pulls.read.get(&one.url());
            let merged = |read: &Read| read.details.as_ref().is_some_and(|d| d.pull.merged);
            read.is_none_or(|read| read.again <= now && !merged(read))
        });
        let Some(one) = due else { return };
        let (repo, number, url) = (one.repo.clone(), one.number, one.url());
        let (home, folder) = (self.home.clone(), run.folder.clone());
        let cloud = self.runs.cloud().clone();
        let id = run.id.clone();
        let read = tokio::spawn(async move {
            // Never use a URL from the chat as a request or spend the user's
            // token on a repository other than the one they chose.
            let remote = match id.place {
                Place::Here => git::remote(&folder?, &home).await?,
                Place::Cloud => cloud
                    .runs()
                    .borrow()
                    .iter()
                    .find(|r| r.id == id.id)?
                    .repo
                    .clone(),
            };
            if !git::key(&remote).eq_ignore_ascii_case(&format!("github.com/{repo}")) {
                return None;
            }
            let github = cloud.borrow_github().await.ok().flatten();
            let token = github.as_ref().map_or("", |g| g.token.as_str());
            let api = Api::new(github::API).ok()?;
            let pull = api.pull(token, &repo, number).await.ok()?;
            let details = Pulled::read(&api, token, &repo, pull).await;
            Some((details, !token.is_empty()))
        });
        let stop = Abort(read.abort_handle());
        shown.update(cx, |shown, cx| {
            shown.pulls.reading = Some(cx.spawn(async move |this, cx| {
                let _stop = stop;
                let result = read.await.ok().flatten();
                this.update(cx, |this, cx| {
                    this.pulls.reading = None;
                    let fast =
                        matches!(&result, Some((d, true)) if d.pull.state == PullState::Open);
                    let wait = Duration::from_secs(if fast { 45 } else { 300 });
                    let read = Read {
                        details: result.map(|(details, _)| details),
                        again: Instant::now() + wait,
                    };
                    this.pulls.read.insert(url, read);
                    cx.notify();
                })
                .ok();
            }));
        });
    }
}
