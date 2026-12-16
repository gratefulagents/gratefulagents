//! The main window: runs on the left, the chosen one on the right.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use api::NewRun as CloudRun;
use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::shimmer::ShimmerText;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _, TitleBar,
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::chatgpt::{SignInMethod, SignInPrompt};
use runner_core::event::said;
use runner_core::picture::{MAX_IMAGES, Message};
use runner_core::sandbox;
use runner_core::{ByProvider, Provider, claude};
use service::{Start, Status};

use crate::cloud::{self, Reach};
use crate::copies::Copies;
use crate::finder::{Chosen, Finder, Goal};
use crate::folders::Folders;
use crate::github::Repos;
use crate::images::{Attached, Given};
use crate::manage::{DeleteRun, Models, RenameRun};
use crate::mention::Mentions;
use crate::notify::Notices;
use crate::panel::{Fit, Panel};
use crate::plugins::PluginsPage;
use crate::repository::{self, Repository};
use crate::review::Review;
use crate::runs::{self, Listed, Place, RunId, Runs};
use crate::settings::{self, CloudSettings};
use crate::subagents::State;
use crate::theme;
use crate::transcript::{Answered, Open, Transcript, Undo};
use crate::usage::Plans;

gpui_kit::actions!([
    NewRun,
    FindRun,
    ToggleSidebar,
    TogglePanel,
    Stop,
    ReadNow,
    Back
]);

/// The keys that work anywhere in the window.
pub fn bind_keys(cx: &mut gpui_kit::App) {
    cx.bind_keys(keys());
}

fn keys() -> [KeyBinding; 8] {
    [
        KeyBinding::new("cmd-n", NewRun, None),
        KeyBinding::new("cmd-k", FindRun, None),
        KeyBinding::new("cmd-b", ToggleSidebar, None),
        KeyBinding::new("cmd-alt-b", TogglePanel, None),
        KeyBinding::new("cmd-.", Stop, None),
        // Text fields have a use of their own for it, which none here needs.
        KeyBinding::new("cmd-.", Stop, Some("Input")),
        // Only if a message waits for the agent: it never stops a run.
        KeyBinding::new("escape", ReadNow, None),
        // Back from a subagent's conversation.
        KeyBinding::new("escape", Back, Some("Panel")),
    ]
}

/// Where a first task could start: what it is called, and what is asked.
const STARTS: [(Extra, &str, &str); 3] = [
    (
        Extra::Compass,
        "Explain how this project works",
        "Look around this project and tell me how it is put together: what each part does, how \
         to build and test it, and where to start reading.",
    ),
    (
        Extra::FlaskConical,
        "Run the tests and fix what fails",
        "Run the tests. For each one that fails, find out why and fix it.",
    ),
    (
        Extra::GitCompare,
        "Review my uncommitted changes",
        "Review the changes I have not committed yet. Look for mistakes, missing tests and \
         anything left behind. Do not change any files.",
    ),
];

/// What images are dropped on: the message box and all that is over it.
const PANE: &str = "pane";

/// What the agent may do, shown under the message box.
const ALLOWS: &str = if sandbox::ENFORCED {
    "Grateful can read your files and change the ones in this folder. A reviewer model decides when it wants to go further."
} else {
    "Grateful can read your files and change the ones in this folder. A reviewer model decides before it runs any command."
};

/// What it may do in a separate copy of the folder.
const IN_A_COPY: &str = if sandbox::ENFORCED {
    "Grateful works in its own copy and leaves your folder as it is. A reviewer model decides when it wants to go further."
} else {
    "Grateful works in its own copy of this folder. A reviewer model decides before it runs any command."
};

/// What the agent does in the cloud, shown under the message box.
const IN_CLOUD: &str = "Grateful works by itself in its own copy of the repository in the cloud. It cannot touch this Mac.";

pub struct App {
    pub(crate) runs: Runs,
    pub(crate) list: Vec<Listed>,
    /// When each run at work started, if that was seen.
    since: HashMap<RunId, Option<Instant>>,
    /// The run being shown, or none while writing a new one.
    pub(crate) shown: Option<Entity<Transcript>>,
    /// The conversation of one of its subagents, when the panel shows it.
    pub(crate) opened: Option<Entity<Transcript>>,
    /// The subagents of the run shown that the user stopped, by their calls,
    /// until they are over.
    pub(crate) stopping: HashSet<String>,
    /// Which rows that stand for many subagents of the run shown were opened.
    pub(crate) unfolded: HashSet<&'static str>,
    /// Where the user writes to the subagent open in the panel, and what they
    /// had half written to others, by their calls.
    pub(crate) subagent_box: Entity<TextareaState>,
    pub(crate) drafts: HashMap<String, String>,
    /// The subagent being renamed, by its call, and its name as it is typed.
    pub(crate) renaming: Option<(String, Entity<InputState>, Subscription)>,
    /// What the run that is shown changed, and whether that is shown in
    /// place of its conversation.
    pub(crate) review: Option<Entity<Review>>,
    pub(crate) reviewing: bool,
    /// What the message last undone said, while it is back in the box.
    pub(crate) undone: Option<String>,
    /// A page, with its name, when one is shown instead.
    pub(crate) page: Option<(&'static str, AnyView)>,
    /// Whether the sidebar is out of the way.
    pub(crate) sidebar_hidden: bool,
    pub(crate) panel: Panel,
    /// Where keys go while the panel is used.
    pub(crate) panel_focus: FocusHandle,
    /// Whether it is shown, as last drawn.
    pub(crate) panel_shown: bool,
    /// Whether all of the plan is shown above the message box, rather than
    /// the step at hand.
    pub(crate) plan_open: bool,
    /// The folders whose runs are not listed, and those with more listed.
    pub(crate) folded: HashSet<SharedString>,
    pub(crate) listed_more: HashMap<SharedString, usize>,
    finder: Option<(Entity<Finder>, Subscription)>,
    focus: FocusHandle,
    /// The model new runs use.
    pub(crate) model: SharedString,
    /// How hard the model of new runs thinks, as last chosen.
    pub(crate) effort: Option<String>,
    pub(crate) models: Models,
    _answers: Option<Subscription>,
    _undo: Option<Subscription>,
    _open: Option<Subscription>,
    /// The folder for the next new run here.
    pub(crate) folder: Option<PathBuf>,
    pub(crate) folders: Folders,
    /// Whether that run works in a copy of the folder.
    pub(crate) copies: Copies,
    /// The repositories the user's GitHub token lists.
    pub(crate) repos: Entity<Repos>,
    /// The app's own folder.
    pub(crate) home: PathBuf,
    /// Where the next new run works, while a server is set up.
    pub(crate) place: Place,
    pub(crate) repository: Entity<Repository>,
    /// The cloud run last asked for, asked for as itself again if its
    /// reply was lost.
    new_in_cloud: Option<CloudRun>,
    /// The server, as last seen.
    pub(crate) cloud: cloud::State,
    /// What became of a message whose reply was lost.
    pub(crate) note: Option<SharedString>,
    /// Finding out whether it arrived, so it is not sent again meanwhile.
    looking: bool,
    pub(crate) composer: Entity<TextareaState>,
    /// The images that go with what is in it.
    pub(crate) attached: Vec<Attached>,
    /// The files and folders the message points at, as it is written.
    pub(crate) mentions: Mentions,
    /// What is known of each plan.
    pub(crate) plans: Plans,
    sign_in: SignIn,
    /// What the user is told of runs while away.
    pub(crate) notices: Notices,
    pub(crate) error: Option<SharedString>,
    /// A message the user was told looks like it holds a secret.
    warned: Option<String>,
    _subscriptions: Vec<Subscription>,
    _runs: Task<()>,
    _cloud: Task<()>,
    _note: Task<()>,
    _clock: Task<()>,
}

enum SignIn {
    Idle,
    Claude {
        pending: claude::SignIn,
        code: Entity<InputState>,
        _input: Subscription,
    },
    /// Dropping the task cancels the browser flow or code exchange.
    Waiting {
        provider: Provider,
        prompt: Option<SignInPrompt>,
        _task: Task<()>,
    },
}

impl App {
    pub fn new(runs: Runs, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let composer = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 10)
                .submit_on_enter(true)
                .placeholder("Describe a task")
        });
        let subscription =
            cx.subscribe_in(
                &composer,
                window,
                |this, _, event, window, cx| match event {
                    InputEvent::PressEnter { shift: false, .. } => this.send(window, cx),
                    InputEvent::Change => {
                        this.mention_typed(cx);
                        cx.notify();
                    }
                    _ => {}
                },
            );
        composer.update(cx, |composer, cx| composer.focus(window, cx));
        let subagent_box = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 6)
                .submit_on_enter(true)
                .placeholder("Message this subagent")
        });
        let to_subagent = cx.subscribe_in(&subagent_box, window, |this, _, event, window, cx| {
            if let InputEvent::PressEnter { shift: false, .. } = event {
                this.message_subagent(window, cx);
            }
        });

        let mut updates = runs.watch();
        let listing = cx.spawn_in(window, async move |this, cx| {
            while let Some(list) = updates.recv().await {
                let shown = this.update_in(cx, |this, window, cx| {
                    this.listed(list, window, cx);
                    if this.folder.is_none() {
                        let last = this.list.iter().find_map(|run| run.folder.clone());
                        this.set_folder(last, cx);
                    }
                });
                if shown.is_err() {
                    return;
                }
            }
        });
        let mut states = runs.cloud().state();
        let cloud = states.borrow_and_update().clone();
        let watching = cx.spawn(async move |this, cx| {
            while states.changed().await.is_ok() {
                let state = states.borrow_and_update().clone();
                if this
                    .update(cx, |this, cx| this.cloud_changed(state, cx))
                    .is_err()
                {
                    return;
                }
            }
        });
        // Times go on while nothing else changes.
        let clock = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if this.update(cx, |this, cx| this.tick(cx)).is_err() {
                    return;
                }
            }
        });
        let home = service::default_home().unwrap_or_default();
        let notices = Notices::new(&home);
        // A notification opens its run.
        let (app, handle) = (cx.entity().downgrade(), window.window_handle());
        cx.on_system_notification_response(move |response, cx| {
            let open = |_: AnyView, window: &mut Window, cx: &mut gpui_kit::App| {
                let opened = |this: &mut Self, cx: &mut Context<Self>| {
                    this.open_notified(&response.tag, window, cx);
                };
                app.update(cx, opened).ok();
            };
            handle.update(cx, open).ok();
        });
        let repos = cx.new(|_| Repos::new(runs.cloud().clone()));
        let repository = cx.new(|cx| {
            let cloud = runs.cloud().clone();
            Repository::new(home.clone(), cloud, repos.clone(), window, cx)
        });
        let subscriptions = vec![
            subscription,
            to_subagent,
            cx.observe(&repos, |_, _, cx| cx.notify()),
            // The user may have been at work in the folder.
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() && this.shown.is_none() {
                    this.read_starts(cx);
                }
                if window.is_window_active() {
                    this.review_changed(true, cx);
                }
                this.looked(window, cx);
            }),
            cx.subscribe_in(
                &repository,
                window,
                |this, _, event, window, cx| match event {
                    repository::Event::Chosen => this.focus_again(window, cx),
                    repository::Event::Token => this.ask_for_token(window, cx),
                },
            ),
        ];
        let mut this = Self {
            runs,
            list: Vec::new(),
            since: HashMap::new(),
            shown: None,
            opened: None,
            stopping: HashSet::new(),
            unfolded: HashSet::new(),
            subagent_box,
            drafts: HashMap::new(),
            renaming: None,
            review: None,
            reviewing: false,
            undone: None,
            page: None,
            sidebar_hidden: false,
            panel: Panel::new(&home),
            panel_focus: cx.focus_handle(),
            panel_shown: false,
            plan_open: false,
            folded: HashSet::new(),
            listed_more: HashMap::new(),
            finder: None,
            focus: cx.focus_handle(),
            model: SharedString::default(),
            effort: None,
            models: Models::default(),
            _answers: None,
            _undo: None,
            _open: None,
            folder: None,
            folders: Folders::new(window, cx),
            copies: Copies::new(window, cx),
            repos,
            home,
            place: Place::Here,
            repository,
            new_in_cloud: None,
            cloud,
            note: None,
            looking: false,
            composer,
            attached: Vec::new(),
            mentions: Mentions::default(),
            plans: Plans::default(),
            sign_in: SignIn::Idle,
            notices,
            error: None,
            warned: None,
            _subscriptions: subscriptions,
            _runs: listing,
            _cloud: watching,
            _note: Task::ready(()),
            _clock: clock,
        };
        this.read_model();
        this.read_models(cx);
        this.read_limits(cx);
        this
    }

    /// Read which model new runs use; the agent changes it when asked to.
    pub(crate) fn read_model(&mut self) {
        let defaults = self.runs.service().defaults().unwrap_or_default();
        self.model = defaults.model().to_owned().into();
        self.effort = defaults.effort;
    }

    fn listed(&mut self, list: Vec<Listed>, window: &mut Window, cx: &mut Context<Self>) {
        let first = self.list.is_empty();
        let at_work = |run: &&Listed| matches!(run.status, Status::Running | Status::Asking);
        self.since = list
            .iter()
            .filter(at_work)
            .map(|run| {
                let before = self.list.iter().find(|before| before.id == run.id);
                // One in the cloud may have been at work before it was seen.
                let seen = match before {
                    Some(_) => true,
                    None => !first && run.id.place == Place::Here,
                };
                let since = match self.since.get(&run.id) {
                    Some(since) => *since,
                    None => seen.then(Instant::now),
                };
                (run.id.clone(), since)
            })
            .collect();
        // One just started may not be listed yet.
        let was_there = self.shown_run(cx).is_some();
        let was_working = self.shown_run(cx).filter(|run| at_work(run));
        let was_working = was_working.map(|run| run.id.clone());
        self.notice(&list, window, cx);
        self.list = list;
        // A turn that ended used some of the plan, or found it used up.
        let ended = self.shown_run(cx).filter(|run| !at_work(run));
        let ended = ended.filter(|run| Some(&run.id) == was_working.as_ref());
        let turn_ended = ended.is_some();
        if let Some(run) = ended {
            self.limits_changed(run.id.place);
            self.read_limits(cx);
        }
        self.review_changed(turn_ended, cx);
        self.run_changed(cx);
        if was_there && self.shown_run(cx).is_none() {
            // It was deleted, here or elsewhere.
            self.turn_to(None, window, cx);
            if self.page.is_none() && self.finder.is_none() {
                self.focus_again(window, cx);
            }
        }
        if let Some(run) = self.shown_run(cx) {
            let place = SharedString::from(run.place());
            if let Some(shown) = &self.shown
                && shown.read(cx).place != place
            {
                shown.update(cx, |shown, _| shown.place = place);
            }
        }
        cx.notify();
    }

    /// Tell the run shown whether it is at work, and what its subagents are
    /// called. Undoing waits for the agent, not for an answer. One not
    /// listed yet was just started.
    fn run_changed(&mut self, cx: &mut Context<Self>) {
        let run = self.shown_run(cx);
        let working = run.is_none_or(|run| run.status == Status::Running);
        let busy = run.is_none_or(at_work);
        let names = run
            .map(|run| run.subagent_names.clone())
            .unwrap_or_default();
        for shown in self.shown.iter().chain(&self.opened) {
            if (shown.read(cx).working, shown.read(cx).at_work) != (working, busy) {
                shown.update(cx, |shown, cx| {
                    shown.working = working;
                    shown.at_work = busy;
                    cx.notify();
                });
            }
        }
        if let Some(shown) = &self.shown {
            shown.update(cx, |shown, _| shown.subagents.name(&names));
        }
    }

    /// Draw again if a time that is shown has changed.
    fn tick(&mut self, cx: &mut Context<Self>) {
        let at_work = self
            .shown_run(cx)
            .is_some_and(|run| run.status == Status::Running);
        let minute = crate::sidebar::now() / 1000 % 60 == 0;
        if at_work && self.reviewing {
            self.review_changed(false, cx);
        }
        if at_work || minute {
            cx.notify();
        }
    }

    fn cloud_changed(&mut self, state: cloud::State, cx: &mut Context<Self>) {
        if state.server.is_none() {
            self.place = Place::Here;
            let shown = self.shown.as_ref().map(|shown| shown.read(cx).run.place);
            if shown == Some(Place::Cloud) {
                self.shown = None;
            }
        }
        if state.server != self.cloud.server || state.github != self.cloud.github {
            self.repos.update(cx, |repos, cx| repos.forget(cx));
        }
        let changed = state.server != self.cloud.server
            || Provider::ALL.into_iter().any(|p| {
                state.accounts[p].signed_in != self.cloud.accounts[p].signed_in
                    || state.accounts[p].login != self.cloud.accounts[p].login
            });
        self.cloud = state;
        if changed {
            self.plans = Plans::default();
            self.read_limits(cx);
            self.read_models(cx);
        }
        cx.notify();
    }

    pub(crate) fn shown_run(&self, cx: &gpui_kit::App) -> Option<&Listed> {
        let id = &self.shown.as_ref()?.read(cx).run;
        self.list.iter().find(|run| run.id == *id)
    }

    pub(crate) fn show(&mut self, run: Option<RunId>, window: &mut Window, cx: &mut Context<Self>) {
        self.page = None;
        self.finder = None;
        self.turn_to(run, window, cx);
        self.read_models(cx);
        self.composer
            .update(cx, |composer, cx| composer.focus(window, cx));
    }

    /// Show `run`, or the start of a new one, where no page is in front.
    fn turn_to(&mut self, run: Option<RunId>, window: &mut Window, cx: &mut Context<Self>) {
        self.shown = run.map(|run| {
            let listed = self.list.iter().find(|listed| listed.id == run);
            let place = listed.map(Listed::place);
            let place = place.unwrap_or_default().into();
            cx.new(|cx| Transcript::new(&self.runs, run, place, None, cx))
        });
        self.opened = None;
        self.stopping.clear();
        self.unfolded.clear();
        self.run_changed(cx);
        // Read now, for what the button over it says.
        self.review = None;
        self.reviewing = false;
        self.review(cx);
        match &self.shown {
            // What it is doing is also said beside the message box.
            Some(shown) => cx
                .observe(shown, |this, shown, cx| {
                    // A subagent that was stopped is over once it says so.
                    let shown = shown.read(cx);
                    let live = |call: &String| {
                        let one = shown.subagents.get(call);
                        let state = one.map(|one| one.state(shown.at_work));
                        matches!(state, Some(State::Working | State::Waiting))
                    };
                    this.stopping.retain(live);
                    // One that was undone is gone.
                    if let Some(call) = this.opened_call(cx)
                        && shown.subagents.get(&call).is_none()
                    {
                        this.opened = None;
                    }
                    cx.notify();
                })
                .detach(),
            None => {
                self.read_model();
                self.read_starts(cx);
            }
        }
        self._answers = self.shown.as_ref().map(|shown| {
            cx.subscribe(shown, |this, shown, event: &Answered, cx| {
                let runs = this.runs.clone();
                let run = shown.read(cx).run.clone();
                let Answered {
                    call_id,
                    answer,
                    values,
                } = event;
                let (call_id, answer, values) = (call_id.clone(), *answer, values.clone());
                let answered =
                    async move { runs.answer_with(&run, &call_id, answer, values).await };
                this.start(answered, cx);
            })
        });
        self._undo = self.shown.as_ref().map(|shown| {
            cx.subscribe_in(shown, window, |this, _, undo: &Undo, window, cx| {
                this.undo_asked(undo, window, cx);
            })
        });
        self._open = self.shown.as_ref().map(|shown| {
            cx.subscribe_in(shown, window, |this, _, Open(call), window, cx| {
                this.open_subagent(call.clone(), window, cx);
            })
        });
        self.undone = None;
        self.error = None;
        self.note = None;
        self.looking = false;
        self._note = Task::ready(());
        self.looked(window, cx);
        let placeholder = if self.shown.is_some() {
            "Send a message"
        } else {
            "Describe a task"
        };
        self.composer.update(cx, |composer, cx| {
            composer.set_placeholder(placeholder, window, cx);
        });
        cx.notify();
    }

    /// Do something in the background, and show it if it fails.
    pub(crate) fn start(
        &mut self,
        work: impl Future<Output = anyhow::Result<()>> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let work = tokio::spawn(work);
        cx.spawn(async move |this, cx| {
            let result = work.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| this.done(result, cx)).ok();
        })
        .detach();
    }

    /// Show a failure, or carry on with what worked.
    pub(crate) fn done<T>(
        &mut self,
        result: anyhow::Result<T>,
        cx: &mut Context<Self>,
    ) -> Option<T> {
        cx.notify();
        match result {
            Ok(value) => {
                self.error = None;
                Some(value)
            }
            Err(error) => {
                self.error = Some(format!("{error:#}").into());
                None
            }
        }
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.composer.read(cx).value().to_string();
        let Some(images) = self.pictures() else {
            return;
        };
        let review = self.review.clone().filter(|_| self.shown.is_some());
        let comments = review
            .as_ref()
            .map_or(0, |review| review.read(cx).comments.len());
        let nothing = text.trim().is_empty() && images.is_empty() && comments == 0;
        if nothing || !self.can_send(cx) || self.looking {
            return;
        }
        // Once, before it goes to the model; sending it again sends it.
        if crate::setup::holds_secret(&text) && self.warned.as_ref() != Some(&text) {
            self.error = Some(crate::setup::SECRET_IN_MESSAGE.into());
            self.warned = Some(text);
            cx.notify();
            return;
        }
        let runs = self.runs.clone();
        let typed = text.clone();
        let text = match &review {
            Some(review) => review.read(cx).message(&text),
            None => text,
        };
        let message = Message { text, images };
        // A message to look for if its reply is lost: the run, what it had
        // saved, and how many of the same were waiting.
        let mut lookout = None;
        let work = match &self.shown {
            Some(shown) => {
                let run = shown.read(cx).run.clone();
                let wanted = said(message.text.trim(), message.images.len());
                let (after, already) = shown.read(cx).seen(&wanted);
                lookout = Some((run.clone(), wanted, after, already));
                shown.update(cx, |shown, cx| shown.scroll_to_end(cx));
                let message = message.clone();
                tokio::spawn(async move {
                    runs.send_message(&run, message).await?;
                    anyhow::Ok(None)
                })
            }
            None if self.place == Place::Cloud => {
                let (repo, branch) = self.repository.read(cx).value();
                let new = Message {
                    text: message.text.trim().into(),
                    ..message.clone()
                };
                let new = runs.new_in_cloud(&repo, &branch, new);
                let Some(new) = self.done(new, cx) else {
                    return;
                };
                let told = |new: &CloudRun| {
                    let new = new.clone();
                    (new.repo, new.branch, new.prompt, new.images, new.model)
                };
                let new = match self.new_in_cloud.take() {
                    Some(before) if told(&before) == told(&new) => before,
                    _ => new,
                };
                if let Err(error) = new.clone().checked() {
                    self.error = Some(error.message.into());
                    cx.notify();
                    return;
                }
                self.new_in_cloud = Some(new.clone());
                tokio::spawn(async move { Ok(Some(runs.create_in_cloud(&new).await?)) })
            }
            // The folder it is for is not there yet.
            None if self.folders.is_cloning() || self.copies.is_making() => return,
            None => {
                let Some(folder) = self.folder.clone() else {
                    self.choose_folder(window, cx);
                    return;
                };
                if let Some(start) = self.copies.chosen().cloned() {
                    self.start_in_copy(folder, start, message, window, cx);
                    return;
                }
                let message = message.clone();
                tokio::spawn(async move { Ok(Some(runs.create_here(&folder, message).await?)) })
            }
        };
        // Cleared now so typing can go on, and given back if sending fails.
        let attached = std::mem::take(&mut self.attached);
        let comments = review.map(|review| {
            let kept = review.update(cx, |review, _| std::mem::take(&mut review.comments));
            (review, kept)
        });
        self.composer
            .update(cx, |composer, cx| composer.set_value("", window, cx));
        cx.spawn_in(window, async move |this, cx| {
            let sent = work.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                let empty = this.composer.read(cx).value().is_empty() && this.attached.is_empty();
                if sent.is_err() && empty {
                    this.attached = attached;
                    this.composer
                        .update(cx, |composer, cx| composer.set_value(typed, window, cx));
                }
                if let Some((review, kept)) = comments.filter(|_| sent.is_err()) {
                    review.update(cx, |review, cx| {
                        review.comments.splice(0..0, kept);
                        cx.notify();
                    });
                }
                match (sent, lookout) {
                    (Err(error), Some(lookout)) if runs::lost(&error) => {
                        this.look_for(lookout, message, window, cx);
                    }
                    (sent, _) => {
                        if let Some(Some(run)) = this.done(sent, cx) {
                            this.new_in_cloud = None;
                            this.show(Some(run), window, cx);
                        }
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    /// Find out whether a message whose reply was lost arrived, rather than
    /// send it twice or lose it. It stays in the message box until known.
    fn look_for(
        &mut self,
        (run, wanted, after, already): (RunId, String, i64, usize),
        message: Message,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.note = Some(
            "No answer came from the server. Finding out whether your message arrived…".into(),
        );
        self.looking = true;
        let runs = self.runs.clone();
        let found = tokio::spawn(async move {
            loop {
                match runs.arrived(&run, &wanted, after, already).await {
                    Ok(arrived) => return arrived,
                    Err(_) => tokio::time::sleep(Duration::from_secs(3)).await,
                }
            }
        });
        self._note = cx.spawn_in(window, async move |this, cx| {
            let Ok(arrived) = found.await else { return };
            this.update_in(cx, |this, window, cx| {
                this.note = None;
                this.looking = false;
                if !arrived {
                    this.note =
                        Some("Your message did not arrive. It is still here to send again.".into());
                } else if this.composer.read(cx).value().trim() == message.text.trim()
                    && this.pictures().as_ref() == Some(&message.images)
                {
                    this.attached.clear();
                    this.composer
                        .update(cx, |composer, cx| composer.set_value("", window, cx));
                }
                cx.notify();
            })
            .ok();
        });
        cx.notify();
    }

    fn switch_place(&mut self, place: Place, cx: &mut Context<Self>) {
        self.place = place;
        if self.place == Place::Cloud {
            let folder = self.folder.clone();
            self.repository
                .update(cx, |repository, cx| repository.offer_from(folder, cx));
            self.repos.update(cx, |repos, cx| repos.refresh(cx));
        }
        self.error = None;
        cx.notify();
    }

    fn show_page(&mut self, title: &'static str, page: AnyView, cx: &mut Context<Self>) {
        self.page = Some((title, page));
        self.finder = None;
        cx.notify();
    }

    pub(crate) fn show_plugins(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let service = self.runs.service().clone();
        let cloud = self.runs.cloud().clone();
        let folder = self.folder.clone();
        let page = cx.new(|cx| PluginsPage::new(service, cloud, folder, window, cx));
        self.show_page("Plugins", page.into(), cx);
    }

    pub(crate) fn show_cloud(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cloud = self.runs.cloud().clone();
        let page = cx.new(|cx| CloudSettings::new(cloud, window, cx));
        self.show_page("Cloud", page.into(), cx);
    }

    /// Show where a GitHub token is given, ready for it.
    pub(crate) fn ask_for_token(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cloud = self.runs.cloud().clone();
        let page = cx.new(|cx| CloudSettings::new(cloud, window, cx));
        page.update(cx, |page, cx| page.open_github(window, cx));
        self.show_page("Cloud", page.into(), cx);
    }

    /// Write a new run for `folder`.
    pub(crate) fn start_in(
        &mut self,
        folder: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_folder(Some(folder), cx);
        self.place = Place::Here;
        self.show(None, window, cx);
    }

    pub(crate) fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_hidden = !self.sidebar_hidden;
        cx.notify();
    }

    /// Find a run by typing, or stop looking.
    pub(crate) fn find_run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.finder.take().is_some() {
            self.focus_again(window, cx);
            return;
        }
        let runs = self.list.clone();
        let finder = cx.new(|cx| Finder::new(runs, window, cx));
        let chosen = cx.subscribe_in(
            &finder,
            window,
            |this, _, Chosen(goal): &Chosen, window, cx| match goal {
                Some(Goal::New) => this.show(None, window, cx),
                Some(Goal::Run(run)) => this.show(Some(run.clone()), window, cx),
                Some(Goal::Plugins) => this.show_plugins(window, cx),
                Some(Goal::Cloud) => this.show_cloud(window, cx),
                None => {
                    this.finder = None;
                    this.focus_again(window, cx);
                }
            },
        );
        self.finder = Some((finder, chosen));
        cx.notify();
    }

    pub(crate) fn focus_again(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.page {
            Some(_) => self.focus.focus(window, cx),
            None => self
                .composer
                .update(cx, |composer, cx| composer.focus(window, cx)),
        }
        cx.notify();
    }

    /// Have the agent of the run that is shown read what the user wrote now,
    /// cutting short what it does. Returns whether there is anything to read.
    pub(crate) fn read_now(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(shown) = self.shown.clone().filter(|_| self.page.is_none()) else {
            return false;
        };
        if !shown.update(cx, Transcript::hurry) {
            return false;
        }
        let (runs, run) = (self.runs.clone(), shown.read(cx).run.clone());
        let work = tokio::spawn(async move { runs.read_now(&run).await });
        cx.spawn(async move |this, cx| {
            let result = work.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                if this.done(result, cx).is_none() {
                    shown.update(cx, Transcript::not_hurried);
                }
            })
            .ok();
        })
        .detach();
        true
    }

    /// Stop the run that is shown, if it is at work, and what it left running.
    pub(crate) fn stop(&mut self, cx: &mut Context<Self>) {
        let run = self.shown_run(cx);
        let run = run.filter(|run| at_work(run) || !run.commands.is_empty());
        if let Some(run) = run.map(|run| run.id.clone()) {
            let runs = self.runs.clone();
            self.start(async move { runs.cancel(&run).await }, cx);
        }
    }

    pub(crate) fn choose_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Work in This Folder".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(chosen) = chosen.await else { return };
            this.update(cx, |this, cx| {
                if let Some(Some(folder)) = this.done(chosen, cx) {
                    this.set_folder(folder.into_iter().next(), cx);
                }
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn accounts(&self) -> ByProvider<bool> {
        ByProvider::new(|p| self.signed_in(p))
    }

    pub(crate) fn signed_in(&self, provider: Provider) -> bool {
        match self.cloud.server {
            Some(_) => self.cloud.accounts[provider].signed_in,
            None => self.runs.service().login(provider).is_signed_in(),
        }
    }

    /// With just one subscription, offer its default for new runs. A saved
    /// run always keeps its original model, including after signing out.
    pub(crate) fn new_model(&self) -> &str {
        self.runs.service().available_model(&self.model)
    }

    fn can_send(&self, cx: &gpui_kit::App) -> bool {
        let model = self
            .shown_run(cx)
            .map_or_else(|| self.new_model(), |run| &run.model);
        matches!(self.sign_in, SignIn::Idle) && self.signed_in(Provider::for_model(model))
    }

    pub(crate) fn add_account(
        &mut self,
        provider: Provider,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.page = None;
        match provider {
            Provider::ChatGpt => self.start_sign_in(SignInMethod::Browser, cx),
            Provider::Claude => self.start_claude(window, cx),
        }
    }

    fn start_claude(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pending) = self.done(claude::SignIn::start(), cx) else {
            return;
        };
        let code = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("Paste code#state")
        });
        let input = cx.subscribe_in(&code, window, |this, _, event, _, cx| match event {
            InputEvent::PressEnter { .. } => this.complete_claude(cx),
            InputEvent::Change => cx.notify(),
            _ => {}
        });
        code.update(cx, |input, cx| input.focus(window, cx));
        cx.open_url(pending.url());
        self.sign_in = SignIn::Claude {
            pending,
            code,
            _input: input,
        };
        cx.notify();
    }

    fn complete_claude(&mut self, cx: &mut Context<Self>) {
        let SignIn::Claude { code, .. } = &self.sign_in else {
            return;
        };
        let pasted = code.read(cx).value().trim().to_owned();
        if pasted.is_empty() {
            return;
        }
        let SignIn::Claude { pending, .. } = std::mem::replace(&mut self.sign_in, SignIn::Idle)
        else {
            return;
        };
        let login = self.runs.service().login(Provider::Claude).clone();
        let work = tokio::spawn(async move { login.complete_claude(pending, &pasted).await });
        self.wait_for_sign_in(Provider::Claude, work, None, cx);
    }

    fn start_sign_in(&mut self, method: SignInMethod, cx: &mut Context<Self>) {
        let login = self.runs.service().login(Provider::ChatGpt).clone();
        let (sender, prompts) = tokio::sync::mpsc::unbounded_channel();
        let work = tokio::spawn(async move {
            let shown = move |prompt| drop(sender.send(prompt));
            login.sign_in(method, shown).await
        });
        self.wait_for_sign_in(Provider::ChatGpt, work, Some(prompts), cx);
    }

    fn wait_for_sign_in(
        &mut self,
        provider: Provider,
        work: tokio::task::JoinHandle<anyhow::Result<()>>,
        prompts: Option<tokio::sync::mpsc::UnboundedReceiver<SignInPrompt>>,
        cx: &mut Context<Self>,
    ) {
        // Giving up must also stop the work and free the port it listens on.
        let stop = Abort(work.abort_handle());
        let task = cx.spawn(async move |this, cx| {
            let _stop = stop;
            if let Some(mut prompts) = prompts {
                while let Some(shown) = prompts.recv().await {
                    this.update(cx, |this, cx| {
                        if let SignIn::Waiting { prompt, .. } = &mut this.sign_in {
                            *prompt = Some(shown);
                        }
                        cx.notify();
                    })
                    .ok();
                }
            }
            let result = work.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                this.done(result, cx);
                this.sign_in = SignIn::Idle;
                this.plans = Plans::default();
                this.read_limits(cx);
                this.read_models(cx);
                // A server set up keeps the sign-in from now on.
                this.runs.cloud().check_now();
            })
            .ok();
        });
        self.error = None;
        self.sign_in = SignIn::Waiting {
            provider,
            prompt: None,
            _task: task,
        };
        cx.notify();
    }

    pub(crate) fn sign_out(&mut self, provider: Provider, cx: &mut Context<Self>) {
        let (login, cloud) = (
            self.runs.service().login(provider).clone(),
            self.runs.cloud().clone(),
        );
        let connected = self.cloud.server.is_some();
        let work = tokio::spawn(async move {
            match connected {
                true => cloud.sign_out(provider).await,
                false => login.sign_out().await.map(drop),
            }
        });
        cx.spawn(async move |this, cx| {
            let result = work.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                this.done(result, cx);
                this.plans = Plans::default();
                this.read_limits(cx);
                this.read_models(cx);
            })
            .ok();
        })
        .detach();
    }

    fn render_sign_in(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let open = |url: &str| {
            let url = url.to_owned();
            Button::new("open-page")
                .primary()
                .label("Open the page")
                .on_click(move |_, _, cx| cx.open_url(&url))
        };
        let cancel = Button::new("cancel")
            .outline()
            .label("Cancel")
            .on_click(cx.listener(|this, _, _, cx| {
                this.sign_in = SignIn::Idle;
                cx.notify();
            }));
        let actions = h_flex().flex_wrap().justify_center().gap_2().pt_2();
        let required = self
            .shown_run(cx)
            .map(|run| Provider::for_model(&run.model));
        let mut paste = None;
        let mut code_shown = None;
        let (title, description, actions): (_, SharedString, _) = match &self.sign_in {
            SignIn::Claude { pending, code, .. } => {
                paste = Some(
                    div()
                        .w_full()
                        .max_w(px(340.))
                        .child(Input::new(code).aria_label("Claude authorization code")),
                );
                let complete = Button::new("complete-claude")
                    .primary()
                    .label("Complete sign-in")
                    .disabled(code.read(cx).value().trim().is_empty())
                    .on_click(cx.listener(|this, _, _, cx| this.complete_claude(cx)));
                let copy = Clipboard::new("copy-claude-link")
                    .accessibility_label("Copy sign-in link")
                    .value(pending.url().to_owned());
                (
                    "Finish signing in to Claude Code",
                    "Approve access in your browser, then paste the full code#state here.".into(),
                    actions
                        .child(complete)
                        .child(open(pending.url()).outline())
                        .child(copy)
                        .child(cancel),
                )
            }
            SignIn::Waiting {
                provider, prompt, ..
            } => match prompt {
                Some(SignInPrompt::Page { url, opened }) => (
                    "Finish signing in",
                    match opened {
                        true => "Continue in your browser, then come back here.".into(),
                        false => "Open the sign-in page to continue.".into(),
                    },
                    actions.child(open(url)).child(cancel),
                ),
                Some(SignInPrompt::Code { url, code }) => {
                    code_shown = Some(SharedString::from(code.clone()));
                    (
                        "Enter this code",
                        format!("Type it at {url}, on any device.").into(),
                        actions.child(open(url)).child(cancel),
                    )
                }
                None => (
                    "Signing in",
                    format!("Contacting {}…", provider.name()).into(),
                    actions.child(cancel),
                ),
            },
            SignIn::Idle => {
                let title = match required {
                    None => "Sign in to start",
                    Some(Provider::Claude) => "This run uses Claude Code",
                    Some(Provider::ChatGpt) => "This run uses ChatGPT",
                };
                let description = match (&self.cloud.server, required) {
                    (Some(_), _) => {
                        "Your server keeps each sign-in for runs here and in the cloud."
                    }
                    (None, Some(_)) => "Sign in to continue this run on this computer.",
                    (None, None) => {
                        "Sign in with either plan. Add the other from Accounts. \
                                     Your sign-ins stay on this computer."
                    }
                };
                let mut actions = actions;
                if required != Some(Provider::Claude) {
                    let browser = Button::new("sign-in")
                        .primary()
                        .label("Sign in with ChatGPT")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.start_sign_in(SignInMethod::Browser, cx)
                        }));
                    let device = Button::new("use-code")
                        .outline()
                        .label("Use a ChatGPT device code")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.start_sign_in(SignInMethod::DeviceCode, cx)
                        }));
                    actions = actions.child(browser).child(device);
                }
                if required != Some(Provider::ChatGpt) {
                    let claude = Button::new("sign-in-claude")
                        .outline()
                        .label("Sign in with Claude Code")
                        .on_click(cx.listener(|this, _, window, cx| this.start_claude(window, cx)));
                    actions = actions.child(claude);
                }
                (title, description.into(), actions)
            }
        };
        let code = code_shown.map(|code| {
            h_flex()
                .gap_2()
                .px_4()
                .py_2()
                .rounded(cx.theme().radius_lg)
                .border_1()
                .border_color(cx.theme().input)
                .child(
                    theme::mono(cx)
                        .text_size(px(22.))
                        .line_height(px(30.))
                        .child(code.clone()),
                )
                .child(
                    Clipboard::new("copy-code")
                        .accessibility_label("Copy the code")
                        .value(code),
                )
        });
        let waiting = matches!(self.sign_in, SignIn::Waiting { .. });
        let alone = self.shown.is_none();
        v_flex()
            .w_full()
            .px_6()
            .items_center()
            .gap_2()
            .when(alone, |this| {
                this.pb(px(48.)).child(theme::mark(px(44.), cx).mb_4())
            })
            .child(
                h_flex()
                    .gap_2()
                    .text_size(if alone { px(20.) } else { px(15.) })
                    .font_semibold()
                    .when(waiting, |this| this.child(Spinner::new().small()))
                    .child(title),
            )
            .child(
                div()
                    .max_w(px(440.))
                    .text_center()
                    .text_sm()
                    .text_color(muted)
                    .child(description),
            )
            .children(code)
            .children(paste)
            .child(actions)
            .into_any_element()
    }

    /// The screen a new run starts from.
    fn render_home(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let in_cloud = self.place == Place::Cloud;
        // The cloud has what was pushed, not what was left uncommitted, and a
        // copy that starts from a branch does not have that either.
        let committed = in_cloud || matches!(self.copies.chosen(), Some(Start::Branch(_)));
        let starts = match committed {
            true => &STARTS[..2],
            false => &STARTS[..],
        };
        let starts = starts.iter().enumerate().map(|(at, (icon, name, task))| {
            v_flex()
                .id(("start", at))
                .role(Role::Button)
                .aria_label(*name)
                .tab_index(0)
                .flex_1()
                .min_w_0()
                .p(px(12.))
                .gap_2()
                .rounded(theme.radius_lg)
                .border_1()
                .border_color(theme.border)
                .bg(theme.sidebar)
                .text_sm()
                .text_color(theme.sidebar_foreground)
                .cursor_pointer()
                .hover(|this| this.border_color(theme.input).text_color(theme.foreground))
                .focus_visible(|this| this.border_color(theme.ring))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.composer.update(cx, |composer, cx| {
                        composer.set_value(*task, window, cx);
                        composer.focus(window, cx);
                    });
                    cx.notify();
                }))
                .child(theme::icon(*icon, cx).small())
                .child(*name)
        });
        let first = self.composer.read(cx).value().is_empty();
        v_flex()
            .id("home")
            .size_full()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .flex_grow_1()
                    .flex_shrink_0()
                    .w_full()
                    .max_w(theme::COLUMN)
                    .mx_auto()
                    .px_6()
                    .pt_4()
                    .pb(px(56.))
                    .justify_center()
                    .items_center()
                    .child(theme::mark(px(44.), cx))
                    .child(
                        div()
                            .pt(px(18.))
                            .pb(px(26.))
                            .text_size(px(20.))
                            .font_semibold()
                            .child("What should get done?"),
                    )
                    // Images need the room in a small window.
                    .when(self.attached.is_empty(), |this| {
                        this.child(
                            h_flex()
                                .w_full()
                                .items_stretch()
                                .gap(px(10.))
                                .pb(px(10.))
                                // Kept in place while typing, so nothing jumps.
                                .when(!first, |this| this.invisible())
                                .children(starts),
                        )
                    })
                    .child(self.render_composer(cx)),
            )
            .into_any_element()
    }

    /// Where a new run works, under the message box.
    fn render_where(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let app = cx.entity().downgrade();
        let connected = self.cloud.server.is_some();
        let place = self.place;
        let (icon, label) = match place {
            Place::Here => (settings::here_icon(), "This Mac"),
            Place::Cloud => (settings::cloud_icon(), "Cloud"),
        };
        let places = repository::quiet("place", icon, cx)
            .label(label)
            .tooltip("Where the run works")
            .dropdown_menu({
                let app = app.clone();
                move |menu, _, _| {
                    let to = |place: Place| {
                        let app = app.clone();
                        move |_: &ClickEvent, window: &mut Window, cx: &mut gpui_kit::App| {
                            app.update(cx, |this, cx| match place {
                                Place::Cloud if !connected => this.show_cloud(window, cx),
                                _ => this.switch_place(place, cx),
                            })
                            .ok();
                        }
                    };
                    let cloud = match connected {
                        true => "Cloud",
                        false => "Set up the cloud…",
                    };
                    menu.item(
                        PopupMenuItem::new("This Mac")
                            .checked(place == Place::Here)
                            .on_click(to(Place::Here)),
                    )
                    .item(
                        PopupMenuItem::new(cloud)
                            .checked(place == Place::Cloud)
                            .on_click(to(Place::Cloud)),
                    )
                }
            });
        let here = match (place, self.render_making(cx)) {
            (Place::Cloud, _) => Vec::new(),
            (Place::Here, Some(making)) => vec![making],
            (Place::Here, None) => {
                let folder = [self.render_folder(cx)].into_iter();
                let cloning = self.folders.is_cloning();
                let copies = (!cloning).then(|| self.render_copies(cx)).flatten();
                folder.chain(copies).collect()
            }
        };
        h_flex()
            .w_full()
            .min_w_0()
            .items_start()
            .flex_wrap()
            .gap_1()
            .child(places)
            .children(here)
            .when(place == Place::Cloud, |this| {
                this.child(div().flex_1().min_w_0().child(self.repository.clone()))
            })
    }

    fn render_composer(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let run = self.shown_run(cx);
        // One that moved away goes on where it went, and takes nothing here.
        if let Some(run) = run.filter(|run| run.status == Status::Moved) {
            let went = match run.id.place {
                Place::Here => {
                    "This run moved to the cloud, and goes on there: find it in the \
                    list with the cloud beside it."
                }
                Place::Cloud => {
                    "This run moved to this Mac, and goes on there: find it in the \
                    list with its folder."
                }
            };
            return theme::notice(
                theme::icon(IconName::Info, cx),
                theme.muted_foreground,
                went,
                cx,
            )
            .py_2()
            .into_any_element();
        }
        let app = cx.entity().downgrade();
        let home = self.shown.is_none();
        let working = run.is_some_and(at_work);
        let in_cloud = match run {
            Some(run) => run.id.place == Place::Cloud,
            None => home && self.place == Place::Cloud,
        };
        let comments = self.review.as_ref().filter(|_| !home);
        let comments = comments.is_some_and(|review| !review.read(cx).comments.is_empty());
        let empty = self.composer.read(cx).value().trim().is_empty()
            && self.attached.is_empty()
            && !comments;
        let reading = self.pictures().is_none();
        let waiting = home && !in_cloud && (self.folders.is_cloning() || self.copies.is_making());
        let in_copy = match run {
            Some(run) => run.worktree.is_some(),
            None => home && self.copies.chosen().is_some(),
        };
        let doing = run
            .filter(|_| working)
            .map(|run| self.render_doing(run, cx));
        let plan = self.render_plan_line(cx).filter(|_| !self.panel_shown);
        let chip = self.render_chip(cx);
        v_flex()
            .w_full()
            .gap_2()
            .children(self.render_notes(cx))
            .children(plan)
            .children(chip)
            .child(
                v_flex()
                    .id("composer")
                    .w_full()
                    .px(px(6.))
                    .pt(px(6.))
                    .pb(px(8.))
                    .gap_1()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.input)
                    .bg(match theme.is_dark() {
                        true => theme.sidebar,
                        false => theme.background,
                    })
                    .in_focus(|this| this.border_color(theme.ring))
                    .cursor_text()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.composer
                            .update(cx, |composer, cx| composer.focus(window, cx));
                    }))
                    .group_drag_over::<ExternalPaths>(PANE, |this| this.border_color(theme.ring))
                    .children(self.render_attached(cx))
                    .child(
                        self.mention_keys(div(), cx)
                            .w_full()
                            .when(home, |this| this.min_h(px(64.)))
                            .child(
                                Textarea::new(&self.composer)
                                    .appearance(false)
                                    .aria_label("Your message")
                                    .on_paste(move |item, _, cx| {
                                        app.update(cx, |this, cx| this.paste(item, cx))
                                            .unwrap_or_default()
                                    }),
                            )
                            .children(self.render_mentions(cx)),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .pl_2()
                            .pr(px(2.))
                            .gap_3()
                            .child(
                                Button::new("add-images")
                                    .ghost()
                                    .small()
                                    .ml(px(-4.))
                                    .icon(theme::icon(Extra::ImagePlus, cx).small())
                                    .accessibility_label("Add images")
                                    .tooltip("Add images, or paste or drop them here")
                                    .disabled(self.attached.len() >= MAX_IMAGES)
                                    .on_click(cx.listener(|this, _, _, cx| this.choose_images(cx))),
                            )
                            .child(div().flex_1().min_w_0().overflow_hidden().children(doing))
                            .child(
                                h_flex()
                                    .flex_none()
                                    .gap_1()
                                    .children(self.render_usage(cx))
                                    .children(self.render_model(cx))
                                    .children(self.render_effort(cx)),
                            )
                            .when(working, |this| {
                                this.child(
                                    Button::new("stop")
                                        .outline()
                                        .small()
                                        .label("Stop")
                                        .tooltip_with_action("Stop the run", &Stop, None)
                                        .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                                )
                            })
                            .child(
                                Button::new("send")
                                    .primary()
                                    .small()
                                    .icon(IconName::ArrowUp)
                                    .accessibility_label("Send")
                                    .tooltip("Send (Return)")
                                    .disabled(empty || reading || self.looking || waiting)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.send(window, cx);
                                    })),
                            ),
                    ),
            )
            .when(home, |this| this.child(self.render_where(cx)))
            .child(
                theme::note(cx)
                    .when(home, |this| this.pl_2())
                    .line_height(px(17.))
                    .child(match in_copy {
                        _ if in_cloud => IN_CLOUD,
                        true => IN_A_COPY,
                        false => ALLOWS,
                    }),
            )
            .into_any_element()
    }

    /// What a run at work is doing, and for how long it has been.
    fn render_doing(&self, run: &Listed, cx: &gpui_kit::App) -> AnyElement {
        if run.asks {
            // Where the words do not fit, they go to a line that is not
            // seen, and the dot says it.
            let line = px(18.);
            let part = || h_flex().flex_none().h(line).whitespace_nowrap();
            return h_flex()
                .h(line)
                .flex_wrap()
                .content_start()
                .gap_x_2()
                .overflow_hidden()
                .text_size(theme::SMALL)
                .child(part().child(theme::dot(cx.theme().warning)))
                .child(part().child("Waiting for your answer"))
                .into_any_element();
        }
        let shown = self.shown.as_ref().map(|shown| shown.read(cx));
        // At work only because a subagent is: the chip says so.
        if shown.is_some_and(|shown| shown.resting() || shown.waits_for_subagents()) {
            return div().into_any_element();
        }
        let doing = shown.map(Transcript::doing);
        let since = self.since.get(&run.id).copied().flatten();
        h_flex()
            .w_full()
            .gap_2()
            .text_size(theme::SMALL)
            .text_color(cx.theme().muted_foreground)
            .child(Spinner::new().xsmall())
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .child(ShimmerText::new(doing.unwrap_or_default()).id("doing")),
            )
            .children(since.map(|since| {
                let since = since.elapsed().as_millis() as i64;
                div().flex_none().child(lasted(since))
            }))
            .into_any_element()
    }

    /// Quiet lines above the message box: a server that does not answer, a
    /// message whose reply was lost, and why a run stopped unexpectedly.
    fn render_notes(&self, cx: &mut Context<Self>) -> Vec<Div> {
        let comments = self.render_comments_note(cx);
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let run = self.shown_run(cx);
        let in_cloud = run.is_some_and(|run| run.id.place == Place::Cloud);
        let mut notes = Vec::new();
        if in_cloud && matches!(self.cloud.reach, Reach::Away(_)) {
            let behind = "The server is not answering. What is shown may be behind; it catches up \
                          by itself.";
            notes.push(theme::notice(settings::cloud_off_icon(), muted, behind, cx));
        }
        notes.extend(comments);
        if let Some(note) = &self.note {
            notes.push(theme::notice(
                Icon::new(IconName::Info),
                muted,
                note.clone(),
                cx,
            ));
        }
        if let Some(model) = self.blind_model(cx).filter(|_| !self.attached.is_empty()) {
            let blind =
                format!("{model} cannot see images. It will only know that they are there.");
            notes.push(theme::notice(Icon::new(Extra::ImageOff), muted, blind, cx));
        }
        let home = self.shown.is_none() && self.place == Place::Here;
        if let Some(shared) = self.shared_folder().filter(|_| home) {
            let sign = Icon::new(IconName::Info);
            notes.push(theme::notice(sign, muted, shared, cx));
        }
        // The panel says so, when it is shown.
        let left = run.filter(|run| !run.commands.is_empty() && !self.panel_shown);
        if let Some(run) = left {
            let left = format!("Still running: {}", run.commands.join(" · "));
            let icon = Icon::new(Extra::SquareTerminal);
            // While the run is at work, its own Stop is there already.
            let stop = (!at_work(run)).then(|| {
                Button::new("stop-commands")
                    .outline()
                    .xsmall()
                    .label("Stop")
                    .accessibility_label("Stop what is still running")
                    .tooltip_with_action("Stop what is still running", &Stop, None)
                    .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
            });
            notes.push(theme::notice(icon, muted, left, cx).children(stop));
        }
        if let Some(run) = run.filter(|run| run.status == Status::Interrupted) {
            let why = match &run.problem {
                Some(problem) => {
                    format!("This run stopped unexpectedly. {problem} Send a message to carry on.")
                }
                None => "This run stopped unexpectedly. Send a message to carry on.".into(),
            };
            notes.push(theme::notice(
                Icon::new(IconName::CircleAlert),
                theme.warning,
                why,
                cx,
            ));
        }
        notes
    }

    fn render_error(&self, cx: &mut Context<Self>) -> Option<Div> {
        let error = self.error.clone()?;
        let close = cx.listener(|this, _, _, cx| {
            this.error = None;
            cx.notify();
        });
        Some(
            div()
                .w_full()
                .max_w(theme::COLUMN)
                .mx_auto()
                .px_6()
                .pb_2()
                .child(theme::problem("error", error, close, cx)),
        )
    }

    /// The row at the top of the window: which run this is, and where.
    fn render_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let run = self.shown_run(cx).filter(|_| self.page.is_none());
        let title = run.map(|run| {
            let changes = self.render_changes_button(cx);
            let alone = changes.is_none();
            let place = SharedString::from(run.source.clone());
            let mark = match run.id.place {
                Place::Here => Icon::new(IconName::Folder),
                Place::Cloud => settings::cloud_icon(),
            };
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_3()
                .text_sm()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_medium()
                        .child(run.title.clone()),
                )
                .child(self.render_run_menu(&run.id, cx))
                .child(
                    h_flex()
                        .id("place")
                        // Gives way before the title does, down to its end.
                        .flex_shrink(1000.)
                        .min_w(px(120.))
                        .gap_1()
                        .text_size(theme::SMALL)
                        .text_color(theme.muted_foreground)
                        .tooltip({
                            let place = place.clone();
                            move |window, cx| Tooltip::new(place.clone()).build(window, cx)
                        })
                        .child(theme::icon(mark, cx))
                        // Its end says which folder it is.
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_ellipsis_start()
                                .child(place),
                        ),
                )
                .children(self.render_copy(run, cx))
                .children(changes)
                .child(
                    self.render_panel_button(self.panel_shown, cx)
                        .flex_none()
                        .when(alone, |this| this.ml_auto()),
                )
        });
        TitleBar::new()
            .h(theme::BAR)
            .bg(theme.background)
            .border_color(match title {
                Some(_) => theme.border,
                None => transparent_black(),
            })
            // Clear of the window's own buttons, which are over this now.
            .pl(if self.sidebar_hidden {
                px(84.)
            } else {
                px(22.)
            })
            .child(
                h_flex()
                    // Never wider than the bar, however long the title.
                    .w_0()
                    .flex_1()
                    .gap_2()
                    .pr_4()
                    .when(self.sidebar_hidden, |this| {
                        this.child(self.render_toggle(cx)).child(
                            Button::new("new-run-here")
                                .ghost()
                                .small()
                                .icon(theme::icon(Extra::SquarePen, cx).small())
                                .accessibility_label("New run")
                                .tooltip_with_action("New run", &NewRun, None)
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.show(None, window, cx)),
                                ),
                        )
                    })
                    .children(title),
            )
    }
}

impl Render for App {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let fit = self.panel_fit(window, cx);
        self.panel_shown = fit.is_some();
        let signed_in = self.can_send(cx);
        let review = self.review.clone().filter(|_| self.reviewing);
        let main = match (&self.page, &self.shown, review) {
            (Some((_, page)), _, _) => page.clone().into_any_element(),
            (None, Some(_), Some(review)) => review.into_any_element(),
            (None, Some(shown), None) => shown.clone().into_any_element(),
            (None, None, _) if signed_in => self.render_home(cx),
            (None, None, _) => self.render_sign_in(cx),
        };
        // Under a run: the message box, or the way to sign in again.
        let below = (self.page.is_none() && self.shown.is_some()).then(|| match signed_in {
            true => div()
                .w_full()
                .max_w(theme::COLUMN)
                .mx_auto()
                .px_6()
                .pt_2()
                .pb_4()
                .child(self.render_composer(cx)),
            false => div()
                .w_full()
                .py_6()
                .border_t_1()
                .border_color(cx.theme().border)
                .child(self.render_sign_in(cx)),
        });
        let writing = self.page.is_none() && signed_in;
        let managed = self.shown_run(cx).filter(|_| self.page.is_none());
        let managed = managed.map(|run| run.id.clone());
        let chat = (fit != Some(Fit::Instead)).then(|| {
            v_flex()
                .h_full()
                .flex_1()
                .min_w_0()
                .when(writing, |this| {
                    this.group(PANE)
                        .on_drag_move(|drag: &DragMoveEvent<ExternalPaths>, window, cx| {
                            // After typing, GPUI takes nothing to be under
                            // the mouse until it moves, and would drop the
                            // files nowhere.
                            if window.last_input_was_keyboard() {
                                let moved = PlatformInput::MouseMove(drag.event.clone());
                                window.defer(cx, |window, cx| {
                                    window.dispatch_event(moved, cx);
                                });
                            }
                        })
                        .on_drop(cx.listener(|this, files: &ExternalPaths, _, cx| {
                            let files = files.paths().iter().cloned();
                            this.attach(files.map(Given::File).collect(), cx);
                        }))
                })
                .child(v_flex().flex_1().min_h_0().justify_center().child(main))
                .children(self.render_error(cx))
                .children(below)
        });
        let root = h_flex()
            .size_full()
            .relative()
            .items_stretch()
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &NewRun, window, cx| this.show(None, window, cx)))
            .on_action(cx.listener(|this, _: &FindRun, window, cx| this.find_run(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| this.toggle_sidebar(cx)))
            .on_action(
                cx.listener(|this, _: &TogglePanel, window, cx| this.toggle_panel(window, cx)),
            )
            .on_action(cx.listener(|this, _: &Stop, _, cx| this.stop(cx)))
            .on_action(cx.listener(|this, _: &ReadNow, _, cx| {
                if !this.read_now(cx) {
                    cx.propagate();
                }
            }))
            // Only with a run to do it to, so the menu bar offers it only then.
            .when_some(managed, |this, run| {
                let named = run.clone();
                this.on_action(cx.listener(move |this, _: &RenameRun, window, cx| {
                    this.ask_name(named.clone(), window, cx)
                }))
                .on_action(cx.listener(
                    move |this, _: &DeleteRun, window, cx| this.ask_delete(run.clone(), window, cx),
                ))
            })
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.render_sidebar(window, cx))
            .child(
                v_flex()
                    .h_full()
                    .flex_1()
                    .min_w_0()
                    .child(self.render_bar(cx))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_h_0()
                            .items_stretch()
                            .children(chat)
                            .children(fit.map(|fit| self.render_panel(fit, cx))),
                    ),
            )
            .children(self.finder.as_ref().map(|(finder, _)| finder.clone()));
        self.resize_panel(root, cx)
    }
}

pub(crate) fn at_work(run: &Listed) -> bool {
    matches!(run.status, Status::Running | Status::Asking)
}

/// How long something took, to the second, from its milliseconds.
pub(crate) fn lasted(milliseconds: i64) -> String {
    let seconds = milliseconds.max(0) / 1000;
    match seconds / 60 {
        0 => format!("{seconds}s"),
        minutes @ 1..60 => format!("{minutes}m {:02}s", seconds % 60),
        minutes => format!("{}h {:02}m", minutes / 60, minutes % 60),
    }
}

/// A folder's own name.
pub(crate) fn folder_name(folder: &Path) -> String {
    match folder.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => short(folder),
    }
}

/// `path` with the home folder as `~`.
pub(crate) fn short(path: &Path) -> String {
    std::env::home_dir()
        .and_then(|home| Some(format!("~/{}", path.strip_prefix(home).ok()?.display())))
        .unwrap_or_else(|| path.display().to_string())
}

/// The end of a path, which tells folders apart, in about `most` letters.
pub(crate) fn end_of(path: &str, most: usize) -> String {
    if path.chars().count() <= most {
        return path.to_owned();
    }
    let starts = path.char_indices().filter(|(_, letter)| *letter == '/');
    let mut ends = starts.map(|(at, _)| &path[at..]);
    let end = ends.find(|end| end.chars().count() < most);
    // One long name is shown whole.
    format!(
        "…{}",
        end.or(path.rfind('/').map(|at| &path[at..]))
            .unwrap_or(path)
    )
}

pub(crate) struct Abort(pub(crate) tokio::task::AbortHandle);

impl Drop for Abort {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::Action;

    use super::{Back, ReadNow, end_of, keys, lasted};

    #[test]
    fn escape_never_stops_a_run() {
        let escape = keys().into_iter().filter(|key| {
            let typed = key
                .keystrokes()
                .iter()
                .map(|typed| typed.inner().key.as_str());
            typed.eq(["escape"])
        });
        let actions: Vec<_> = escape.map(|key| key.action().name()).collect();
        assert_eq!(actions, [&ReadNow as &dyn Action, &Back].map(Action::name));
    }

    #[test]
    fn how_long_it_took_is_short() {
        let said = |seconds: i64| lasted(seconds * 1000 + 400);
        assert_eq!(
            [said(7), said(65), said(3600), said(5000), lasted(-5)],
            ["7s", "1m 05s", "1h 00m", "1h 23m", "0s"]
        );
    }

    #[test]
    fn a_long_path_is_told_by_its_end() {
        assert_eq!(end_of("~/code/almanac", 20), "~/code/almanac");
        assert_eq!(
            end_of("/private/tmp/work/almanac", 20),
            "…/tmp/work/almanac"
        );
        assert_eq!(
            end_of("~/a-very-long-name-of-a-folder", 20),
            "…/a-very-long-name-of-a-folder"
        );
    }
}
