//! The repositories the user's GitHub token lists, to choose from.

use std::time::{Duration, Instant};

use gpui_kit::{Context, SharedString, Task};
use runner_core::github::{self, Api, Repo};

use crate::app::Abort;
use crate::cloud::Cloud;

/// How many pages of a hundred are read at most.
const PAGES: usize = 30;
/// How long a list is taken to be all there are.
const FRESH: Duration = Duration::from_secs(20);

pub struct Repos {
    cloud: Cloud,
    /// The last pushed to first. While they are read again, as they were.
    pub list: Vec<Repo>,
    /// Whether there is a token to read them with, once that is known.
    pub token: Option<bool>,
    /// Whether there are more than were read.
    pub cut: bool,
    /// Why they could not be read, if that failed last time.
    pub problem: Option<SharedString>,
    read: Option<Instant>,
    reading: Option<Task<()>>,
}

/// How reading them ended.
struct Read {
    token: bool,
    cut: bool,
}

impl Repos {
    pub fn new(cloud: Cloud) -> Self {
        Self {
            cloud,
            list: Vec::new(),
            token: None,
            cut: false,
            problem: None,
            read: None,
            reading: None,
        }
    }

    pub fn is_reading(&self) -> bool {
        self.reading.is_some()
    }

    /// Forget what was read: the token may be another.
    pub fn forget(&mut self, cx: &mut Context<Self>) {
        *self = Self::new(self.cloud.clone());
        cx.notify();
    }

    /// Read them, unless that was just done.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let fresh = self.read.is_some_and(|read| read.elapsed() < FRESH);
        if self.reading.is_none() && !fresh {
            self.read_again(cx);
        }
    }

    pub fn read_again(&mut self, cx: &mut Context<Self>) {
        let (sender, mut pages) = tokio::sync::mpsc::unbounded_channel();
        let cloud = self.cloud.clone();
        let work = tokio::spawn(async move {
            let Some(github) = cloud.borrow_github().await? else {
                return anyhow::Ok(Read {
                    token: false,
                    cut: false,
                });
            };
            let api = Api::new(github::API)?;
            let mut more = true;
            for page in 1..=PAGES {
                let repos;
                (repos, more) = api.repos(&github.token, page).await?;
                if sender.send(repos).is_err() || !more {
                    break;
                }
            }
            Ok(Read {
                token: true,
                cut: more,
            })
        });
        let stop = Abort(work.abort_handle());
        self.reading = Some(cx.spawn(async move |this, cx| {
            let _stop = stop;
            let mut all: Vec<Repo> = Vec::new();
            let mut first = None;
            while let Some(page) = pages.recv().await {
                // One pushed to meanwhile moves the others a place on.
                let new = page.into_iter().filter(|repo| !all.contains(repo));
                let new: Vec<Repo> = new.collect();
                all.extend(new);
                let shown = this.update(cx, |this, cx| {
                    if *first.get_or_insert(this.list.is_empty()) {
                        this.list = all.clone();
                        this.token = Some(true);
                        cx.notify();
                    }
                });
                if shown.is_err() {
                    return;
                }
            }
            let read = work.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                this.reading = None;
                match read {
                    Ok(Read { token, cut }) => {
                        this.list = all;
                        this.token = Some(token);
                        this.cut = cut;
                        this.problem = None;
                        this.read = Some(Instant::now());
                    }
                    Err(error) => this.problem = Some(format!("{error:#}").into()),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }
}
