//! The repository and branch a new run in the cloud starts from. The folder
//! chosen for runs here offers its own, if the cloud can use them, and says
//! what it has that the cloud cannot see.

use std::path::PathBuf;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::*;

use crate::git::{self, Origin};

pub struct Repository {
    home: PathBuf,
    repo: Entity<InputState>,
    branch: Entity<InputState>,
    /// The folder last asked about, and what it offers.
    folder: Option<PathBuf>,
    offered: Option<Origin>,
    _checking: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl Repository {
    pub fn new(home: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let repo = cx.new(|cx| {
            InputState::new(window, cx).placeholder("https://github.com/owner/repository")
        });
        let branch = cx.new(|cx| InputState::new(window, cx).placeholder("Branch"));
        let changed = |input: &Entity<InputState>, cx: &mut Context<Self>| {
            cx.subscribe(input, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            })
        };
        let subscriptions = vec![changed(&repo, cx), changed(&branch, cx)];
        Self {
            home,
            repo,
            branch,
            folder: None,
            offered: None,
            _checking: Task::ready(()),
            _subscriptions: subscriptions,
        }
    }

    /// The repository and branch given, trimmed.
    pub fn value(&self, cx: &App) -> (String, String) {
        let value = |input: &Entity<InputState>| input.read(cx).value().trim().to_owned();
        (value(&self.repo), value(&self.branch))
    }

    /// Offer what `folder` has, unless something else was typed.
    pub fn offer_from(
        &mut self,
        folder: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if folder == self.folder {
            return;
        }
        self.folder = folder.clone();
        let Some(folder) = folder else { return };
        let home = self.home.clone();
        let found = tokio::spawn(async move { git::origin(&folder, &home).await });
        self._checking = cx.spawn_in(window, async move |this, cx| {
            let Ok(offered) = found.await else { return };
            this.update_in(cx, |this, window, cx| this.offered(offered, window, cx))
                .ok();
        });
    }

    fn offered(&mut self, offered: Option<Origin>, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.value(cx);
        let before = self.offered.as_ref();
        let untouched = typed == (String::new(), String::new())
            || before.is_some_and(|before| typed == (before.repo.clone(), before.branch.clone()));
        if untouched {
            let (repo, branch) = offered
                .as_ref()
                .map(|offered| (offered.repo.clone(), offered.branch.clone()))
                .unwrap_or_default();
            self.repo
                .update(cx, |input, cx| input.set_value(repo, window, cx));
            self.branch
                .update(cx, |input, cx| input.set_value(branch, window, cx));
        }
        self.offered = offered;
        cx.notify();
    }
}

impl Render for Repository {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        // Said only of what the folder offered, as it offered it.
        let unseen = self.offered.as_ref().and_then(|offered| {
            let same = self.value(cx) == (offered.repo.clone(), offered.branch.clone());
            offered.unseen.clone().filter(|_| same)
        });
        v_flex()
            .w_full()
            .gap_1()
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.repo).small()))
                    .child(
                        Icon::new(gpui_kit::assets::IconName::GitBranch)
                            .small()
                            .text_color(theme.muted_foreground),
                    )
                    .child(div().w(px(160.)).child(Input::new(&self.branch).small())),
            )
            .children(unseen.map(|unseen| {
                h_flex()
                    .gap_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .xsmall()
                            .text_color(theme.warning),
                    )
                    .child(unseen)
            }))
    }
}
