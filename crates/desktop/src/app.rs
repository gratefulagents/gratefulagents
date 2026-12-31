//! The main window: runs on the left, the chosen one on the right.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use api::NewRun as CloudRun;
use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::input::{
    InlineToken, Input, InputEvent, InputState, Textarea, TextareaState,
};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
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
use runner_core::{Provider, claude};
use service::{Start, Status};

use crate::cloud::{self, Reach};
use crate::commands::Output;
use crate::copies::Copies;
use crate::drafts::Drafts;
use crate::finder::{Chosen, Finder, Goal};
use crate::folders::Folders;
use crate::github::Repos;
use crate::images::{Attached, Given};
use crate::light::Light;
use crate::manage::{DeleteRun, Models, RenameRun};
use crate::mention::Mentions;
use crate::notify::Notices;
use crate::panel::{Fit, Panel};
use crate::panel::{Opened, PanelView};
use crate::panes::{self, Panes};
use crate::plugins::{PluginsPage, UseSkill};
use crate::preview::Preview;
use crate::repository::{self, Repository};
use crate::review::Review;
use crate::runs::{self, Listed, Place, RunId, Runs};
use crate::settings::{self, CloudSettings};
use crate::subagents::State;
use crate::terminal::Terminals;
use crate::theme::{self, Spinner};
use crate::transcript::{Answered, Open, Showed, Transcript, Undo};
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
pub(crate) const PANE: &str = "pane";

/// The corners of the message box, and the round buttons in one of them.
const ROUND: Pixels = px(14.);
const DISC: Pixels = px(28.);

/// What the agent may do, shown under the message box.
const ALLOWS: &str = if sandbox::ENFORCED {
    "gratefulagents can read your files and change the ones in this folder. A reviewer model decides when it wants to go further."
} else {
    "gratefulagents can read your files and change the ones in this folder. A reviewer model decides before it runs any command."
};

/// What it may do in a separate copy of the folder.
const IN_A_COPY: &str = if sandbox::ENFORCED {
    "gratefulagents works in its own copy and leaves your folder as it is. A reviewer model decides when it wants to go further."
} else {
    "gratefulagents works in its own copy of this folder. A reviewer model decides before it runs any command."
};

/// What it may do when the user chose no folder.
const WITHOUT_FOLDER: &str = if sandbox::ENFORCED {
    "gratefulagents can read your files and works in a folder of its own. A reviewer model decides when it wants to go further."
} else {
    "gratefulagents can read your files and works in a folder of its own. A reviewer model decides before it runs any command."
};

/// What the agent does in the cloud, shown under the message box.
const IN_CLOUD: &str = "gratefulagents works by itself in its own copy of the repository in the cloud. It cannot touch this Mac.";

pub struct App {
    pub(crate) runs: Runs,
    pub(crate) list: Vec<Listed>,
    pub(crate) projects: crate::projects::Catalog,
    pub(crate) project_models: crate::projects::DraftModels,
    /// Coordinator choices waiting for confirmation in the run list.
    pub(crate) switching: HashMap<RunId, String>,
    /// When each run at work started, if that was seen.
    pub(crate) since: HashMap<RunId, Option<Instant>>,
    /// The run being shown, or none while writing a new one.
    pub(crate) shown: Option<Entity<Transcript>>,
    /// It and the runs beside it, if the user wants several on the screen.
    pub(crate) panes: Panes,
    /// The conversation of one of its subagents, when the panel shows it.
    pub(crate) opened: Option<Entity<Transcript>>,
    /// What one of its commands printed, when the panel shows that.
    pub(crate) output: Option<Entity<Output>>,
    /// The page of its agent's that is open, over either of those.
    pub(crate) preview: Option<Entity<Preview>>,
    /// The view of the page shown last, and for how many frames it outlasts it.
    pub(crate) leaving: Option<(NativeView, u8)>,
    /// The subagents of the run shown that the user stopped, by their calls,
    /// until they are over.
    pub(crate) stopping: HashSet<String>,
    /// Which rows that stand for many subagents of the run shown were opened.
    pub(crate) unfolded: HashSet<&'static str>,
    /// How the panel was left in each run shown before, and what of that is
    /// to open again once the run shown has it.
    pub(crate) views: HashMap<RunId, PanelView>,
    pub(crate) restore: Option<Opened>,
    /// The terminals the user opened beside each run.
    pub(crate) terminals: HashMap<RunId, Terminals>,
    /// Where the user writes to the subagent open in the panel, and what they
    /// had half written to others, by their run and call.
    pub(crate) subagent_box: Entity<TextareaState>,
    pub(crate) drafts: HashMap<(RunId, String), String>,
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
    /// Keep unfinished automation forms, including invalid schedules, until closed or saved.
    pub(crate) schedule_drafts: HashMap<String, Entity<crate::automations::Page>>,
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
    /// The light round the window and the message box.
    light: Light,
    /// The folders whose runs are not listed, and those with more listed.
    pub(crate) folded: HashSet<SharedString>,
    pub(crate) listed_more: HashMap<SharedString, usize>,
    pub(crate) finder: Option<(Entity<Finder>, Subscription)>,
    focus: FocusHandle,
    /// The model new runs use.
    pub(crate) model: SharedString,
    /// How hard the model of new runs thinks, as last chosen.
    pub(crate) effort: Option<String>,
    pub(crate) models: Entity<Models>,
    _changed: Option<Subscription>,
    _answers: Option<Subscription>,
    _undo: Option<Subscription>,
    _decision: Option<Subscription>,
    _open: Option<Subscription>,
    _showed: Option<Subscription>,
    /// The folder for the next new run here, or none for one without.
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
    /// What is half written to the other runs.
    pub(crate) unsent: Drafts,
    /// The files, folders and skills the message points at, as it is written.
    pub(crate) mentions: Mentions,
    /// What is known of each plan.
    pub(crate) plans: Plans,
    pub(crate) settings: crate::accounts::Settings,
    #[cfg(target_os = "macos")]
    pub(crate) share: Option<crate::computer::Share>,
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
            // Whether the last run here was seen, which the next one is like
            // until the user chooses.
            let mut seen = false;
            while let Some(list) = updates.recv().await {
                let shown = this.update_in(cx, |this, window, cx| {
                    this.listed(list, window, cx);
                    let last = this.list.iter().find(|run| run.id.place == Place::Here);
                    let last = last.filter(|_| !seen).map(|run| run.folder.clone());
                    if let Some(folder) = last {
                        seen = true;
                        if this.folder.is_none() {
                            this.set_folder(folder, cx);
                        }
                    }
                });
                if shown.is_err() {
                    return;
                }
            }
        });
        let mut states = runs.cloud().state();
        let cloud = states.borrow_and_update().clone();
        let watching = cx.spawn_in(window, async move |this, cx| {
            while states.changed().await.is_ok() {
                let state = states.borrow_and_update().clone();
                if this
                    .update_in(cx, |this, window, cx| this.cloud_changed(state, window, cx))
                    .is_err()
                {
                    return;
                }
            }
        });
        // Times go on while nothing else changes, and the user comes and goes.
        let clock = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let tick = |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
                    this.at_app(window, cx);
                    this.tick(cx);
                };
                if this.update_in(cx, tick).is_err() {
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
        let models = cx.new(|_| Models::new(runs.clone()));
        let subscriptions = vec![
            subscription,
            to_subagent,
            cx.observe(&models, |_, _, cx| cx.notify()),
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
                this.at_app(window, cx);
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
        #[cfg(target_os = "macos")]
        cx.set_global(crate::computer::Limit(runs.service().computer_use()));
        let mut this = Self {
            runs,
            list: Vec::new(),
            projects: Default::default(),
            project_models: crate::projects::DraftModels::open(&home),
            switching: HashMap::new(),
            since: HashMap::new(),
            shown: None,
            panes: Panes::new(&home),
            opened: None,
            output: None,
            preview: None,
            leaving: None,
            stopping: HashSet::new(),
            unfolded: HashSet::new(),
            views: HashMap::new(),
            restore: None,
            terminals: HashMap::new(),
            subagent_box,
            drafts: HashMap::new(),
            renaming: None,
            review: None,
            reviewing: false,
            undone: None,
            page: None,
            schedule_drafts: HashMap::new(),
            sidebar_hidden: false,
            panel: Panel::new(&home),
            panel_focus: cx.focus_handle(),
            panel_shown: false,
            plan_open: false,
            light: Light::default(),
            folded: HashSet::new(),
            listed_more: HashMap::new(),
            finder: None,
            focus: cx.focus_handle(),
            model: SharedString::default(),
            effort: None,
            models,
            _changed: None,
            _answers: None,
            _undo: None,
            _decision: None,
            _open: None,
            _showed: None,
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
            unsent: Drafts::default(),
            mentions: Mentions::default(),
            plans: Plans::default(),
            settings: crate::accounts::Settings::default(),
            #[cfg(target_os = "macos")]
            share: None,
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
        this.read_projects(cx);
        this.read_model();
        this.read_models(cx);
        this.read_limits(cx);
        this.open_panes(window, cx);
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
        let there = |list: &[Listed], id: &RunId| list.iter().any(|run| run.id == *id);
        let on_screen = self.panes.layout.runs().flatten();
        let gone = on_screen.filter(|run| there(&self.list, run) && !there(&list, run));
        let gone: Vec<RunId> = gone.cloned().collect();
        let provider = self
            .shown_run(cx)
            .map(|run| Provider::for_model(&run.model));
        let was_working = self.shown_run(cx).filter(|run| at_work(run));
        let was_working = was_working.map(|run| run.id.clone());
        self.notice(&list, window, cx);
        self.others_changed(&list, cx);
        self.switching
            .retain(|id, model| list.iter().any(|run| run.id == *id && run.model != *model));
        self.list = list;
        // Those of a run that was deleted end with it.
        let list = &self.list;
        self.terminals
            .retain(|run, _| list.iter().any(|listed| listed.id == *run));
        // A turn that ended used some of the plan, or found it used up.
        let ended = self.shown_run(cx).filter(|run| !at_work(run));
        let ended = ended.filter(|run| Some(&run.id) == was_working.as_ref());
        let turn_ended = ended.is_some();
        if let Some(run) = ended {
            self.limits_changed(run.id.place);
        }
        if turn_ended
            || self
                .shown_run(cx)
                .is_some_and(|run| Some(Provider::for_model(&run.model)) != provider)
        {
            self.read_limits(cx);
        }
        self.review_changed(turn_ended, cx);
        self.run_changed(cx);
        for gone in gone {
            // It was deleted, here or elsewhere.
            let run = Some(gone.clone());
            let used = self.unsent.here() == run;
            self.close_pane(&run, window, cx);
            self.unsent.forget(gone);
            if used && self.page.is_none() && self.finder.is_none() {
                self.focus_again(window, cx);
            }
        }
        self.restore_panes(false, window, cx);
        cx.notify();
    }

    /// Tell each run on the screen whether it is at work, where, and what its
    /// subagents are called. Undoing waits for the agent, not for an answer.
    /// One not listed yet was just started.
    pub(crate) fn run_changed(&mut self, cx: &mut Context<Self>) {
        let shown = self.shown.iter().chain(self.panes.others());
        for shown in shown.chain(&self.opened) {
            let id = &shown.read(cx).run;
            let run = self.list.iter().find(|run| run.id == *id);
            let working = run.is_none_or(|run| run.status == Status::Running);
            let busy = run.is_none_or(at_work);
            if (shown.read(cx).working, shown.read(cx).at_work) != (working, busy) {
                shown.update(cx, |shown, cx| {
                    shown.working = working;
                    shown.at_work = busy;
                    cx.notify();
                });
            }
            if shown.read(cx).of.is_some() {
                continue;
            }
            let names = run.map(|run| run.subagent_names.clone());
            let left = run.map(|run| run.commands.clone()).unwrap_or_default();
            let place = run.map(|run| (SharedString::from(run.place()), run.plain));
            shown.update(cx, |shown, cx| {
                shown.subagents.name(&names.unwrap_or_default());
                let place = place.unwrap_or_else(|| (shown.place.clone(), shown.plain));
                if (&shown.left, &shown.place, shown.plain) != (&left, &place.0, place.1) {
                    shown.left = left;
                    (shown.place, shown.plain) = place;
                    cx.notify();
                }
            });
        }
    }

    /// Draw again if a time that is shown has changed.
    fn tick(&mut self, cx: &mut Context<Self>) {
        if self.panel_tells(cx) && self.opened.is_none() && self.output.is_none() {
            self.refresh_pulls(cx);
        }
        let at_work = self
            .shown_run(cx)
            .is_some_and(|run| run.status == Status::Running);
        let minute = crate::sidebar::now() / 1000 % 60 == 0;
        if minute {
            self.read_projects(cx);
        }
        if at_work && self.reviewing {
            self.review_changed(false, cx);
        }
        let goes_on = self
            .shown_run(cx)
            .is_some_and(|run| !run.commands.is_empty());
        let beside = self.others_tick(cx);
        if at_work || beside || minute || goes_on && self.panel_tells(cx) {
            cx.notify();
        }
    }

    fn cloud_changed(&mut self, state: cloud::State, window: &mut Window, cx: &mut Context<Self>) {
        let server_changed = state.server != self.cloud.server;
        if server_changed || state.github != self.cloud.github {
            self.repos.update(cx, |repos, cx| repos.forget(cx));
        }
        let changed = server_changed
            || Provider::ALL
                .into_iter()
                .any(|p| state.accounts[p] != self.cloud.accounts[p]);
        self.cloud = state;
        if server_changed {
            self.switching.retain(|id, _| id.place == Place::Here);
            self.projects.clear_cloud();
            self.read_projects(cx);
            // Never submit an open form to a different server.
            self.schedule_drafts
                .retain(|_, page| !page.read(cx).in_cloud());
            if let Some((_, page)) = &self.page
                && (page
                    .clone()
                    .downcast::<crate::automations::Page>()
                    .is_ok_and(|p| p.read(cx).in_cloud())
                    || page
                        .clone()
                        .downcast::<crate::projects::Page>()
                        .is_ok_and(|p| p.read(cx).in_cloud()))
            {
                self.page = None;
            }
            self.new_in_cloud = None;
            if self.cloud.server.is_none() {
                self.place = Place::Here;
            }
            // The server state and the list arrive separately. Even if this
            // comes first, put each cloud run's draft and panel away with it.
            let on_screen = self.panes.layout.runs().flatten();
            let in_cloud = on_screen.filter(|run| run.place == Place::Cloud);
            for run in in_cloud.cloned().collect::<Vec<_>>() {
                self.close_pane(&Some(run), window, cx);
            }
        }
        if changed {
            self.accounts_changed(cx);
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
    pub(crate) fn turn_to(
        &mut self,
        run: Option<RunId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mentions = Mentions::default();
        #[cfg(target_os = "macos")]
        {
            self.share = None;
        }
        let left = self.unsent.here();
        let comments = self.turn_drafts(run.clone(), window, cx);
        self.keep_view(cx);
        let view = run.as_ref().and_then(|run| self.views.remove(run));
        let ready = self.turn_panes(&left, &run, cx);
        let (shown, review) = ready.unzip();
        self.shown = shown.or_else(|| run.map(|run| self.new_transcript(run, cx)));
        self.opened = None;
        self.output = None;
        self.preview = None;
        self.renaming = None;
        self.stopping.clear();
        let view = view.unwrap_or_default();
        self.unfolded = view.unfolded;
        self.restore = view.open;
        self.fill_panes(cx);
        // Read now, for what the button over it says.
        self.review = review;
        self.reviewing = false;
        self.review(cx);
        self.add_comments(comments, cx);
        // What it is doing is also said beside the message box.
        self._changed = self.shown.as_ref().map(|shown| {
            cx.observe_in(shown, window, |this, shown, window, cx| {
                this.open_again(&shown, window, cx);
                // A subagent that was stopped is over once it says so.
                let shown = shown.read(cx);
                let live = |call: &String| {
                    let one = shown.subagents.get(call);
                    let state = one.map(|one| one.state(shown.at_work));
                    let ran = shown.command(call).map(|(_, state)| state);
                    matches!(state.or(ran), Some(State::Working | State::Waiting))
                };
                this.stopping.retain(live);
                // One that was undone is gone.
                if let Some(call) = this.opened_call(cx)
                    && shown.subagents.get(&call).is_none()
                {
                    this.opened = None;
                }
                if let Some(output) = &this.output
                    && shown.command(&output.read(cx).call).is_none()
                {
                    this.output = None;
                }
                if let Some(preview) = &this.preview
                    && shown.page(&preview.read(cx).page.call).is_none()
                {
                    this.preview = None;
                }
                cx.notify();
            })
        });
        match self.shown.clone() {
            // One that was on the screen already has its events.
            Some(shown) => self.open_again(&shown, window, cx),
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
                    window,
                } = event;
                if window.is_some() {
                    #[cfg(target_os = "macos")]
                    if run.place == Place::Here
                        && let Some((call, seq, control)) = window.clone()
                    {
                        let service = runs.service().clone();
                        this.start(
                            crate::mac_window::answer(service, run.id, call, seq, control),
                            cx,
                        );
                    }
                    return;
                }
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
        self._decision = self.shown.as_ref().map(|shown| {
            cx.subscribe_in(
                shown,
                window,
                |this, shown, decision: &crate::transcript::SaveDecision, window, cx| {
                    let run = shown.read(cx).run.clone();
                    this.show_project(&run, Some(decision.0.to_string()), window, cx);
                },
            )
        });
        self._open = self.shown.as_ref().map(|shown| {
            cx.subscribe_in(
                shown,
                window,
                |this, shown, Open(call), window, cx| match shown.read(cx).page(call) {
                    Some(page) => this.open_preview(page, window, cx),
                    None => this.open_subagent(call.clone(), window, cx),
                },
            )
        });
        self._showed = self.shown.as_ref().map(|shown| {
            cx.subscribe_in(shown, window, |this, shown, Showed(call), window, cx| {
                if let Some(page) = shown.read(cx).page(call) {
                    this.showed(page, window, cx);
                }
            })
        });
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
        self.read_limits(cx);
        cx.notify();
    }

    pub(crate) fn new_transcript(&self, run: RunId, cx: &mut Context<Self>) -> Entity<Transcript> {
        let listed = self.list.iter().find(|listed| listed.id == run);
        let place = listed.map(Listed::place);
        let place = place.unwrap_or_default().into();
        cx.new(|cx| Transcript::new(&self.runs, run, place, None, cx))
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

    pub(crate) fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
        #[cfg(target_os = "macos")]
        if self.share.is_some() && !self.window_ready(&message, window, cx) {
            return;
        }
        // A message to look for if its reply is lost: the run, what it had
        // saved, and how many of the same were waiting.
        let mut lookout = None;
        let work = match &self.shown {
            #[cfg(target_os = "macos")]
            _ if self.share.is_some() || self.automatic_desktop(cx) => {
                self.send_window(message.clone(), cx)
            }
            Some(shown) => {
                let run = shown.read(cx).run.clone();
                let wanted = said(message.text.trim(), message.images.len());
                let (after, already) = shown.read(cx).seen(&wanted);
                lookout = Some((run.clone(), wanted, after, already));
                shown.update(cx, |shown, cx| shown.sent(cx));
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
                let new = retry(self.new_in_cloud.take(), new);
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
                let folder = self.folder.clone();
                let start = self.copies.chosen().cloned();
                if let Some((folder, start)) = folder.clone().zip(start) {
                    self.start_in_copy(folder, start, message, window, cx);
                    return;
                }
                let message = message.clone();
                tokio::spawn(async move {
                    let run = runs.create_here(folder.as_deref(), message).await?;
                    Ok(Some(run))
                })
            }
        };
        // Cleared now so typing can go on, and given back if sending fails.
        let written_to = self.unsent.here();
        self.note = None;
        let attached = std::mem::take(&mut self.attached);
        let comments = review
            .map(|review| review.update(cx, |review, _| std::mem::take(&mut review.comments)));
        self.composer
            .update(cx, |composer, cx| composer.set_value("", window, cx));
        cx.spawn_in(window, async move |this, cx| {
            let sent = work.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                if sent.is_err() {
                    let comments = comments.unwrap_or_default();
                    this.give_back(written_to, typed, attached, comments, window, cx);
                }
                match (sent, lookout) {
                    (Err(error), Some(lookout)) if runs::lost(&error) => {
                        this.look_for(lookout, message, window, cx);
                    }
                    (sent, _) => {
                        if let Some(Some(run)) = this.done(sent, cx) {
                            this.new_in_cloud = None;
                            this.show_started(run, window, cx);
                        }
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    /// Show `run`, which just started, unless the user went on to something
    /// else. What they wrote meanwhile is for it.
    pub(crate) fn show_started(&mut self, run: RunId, window: &mut Window, cx: &mut Context<Self>) {
        if self.shown.is_none() && self.page.is_none() {
            self.follow(None, run.clone());
            self.show(Some(run), window, cx);
        } else if self.unsent.here().is_some() && self.panes.layout.has(&None) {
            // They went on to the pane beside it.
            self.follow(None, run);
            self.fill_panes(cx);
        }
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
        let written_to = Some(run.clone());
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
                } else {
                    this.was_sent(written_to, &message, window, cx);
                }
                cx.notify();
            })
            .ok();
        });
        cx.notify();
    }

    fn switch_place(&mut self, place: Place, cx: &mut Context<Self>) {
        #[cfg(target_os = "macos")]
        {
            self.share = None;
        }
        self.place = place;
        self.read_limits(cx);
        if self.place == Place::Cloud {
            let folder = self.folder.clone();
            self.repository
                .update(cx, |repository, cx| repository.offer_from(folder, cx));
            self.repos.update(cx, |repos, cx| repos.refresh(cx));
        }
        self.error = None;
        cx.notify();
    }

    pub(crate) fn show_page(&mut self, title: &'static str, page: AnyView, cx: &mut Context<Self>) {
        #[cfg(target_os = "macos")]
        {
            self.share = None;
        }
        self.page = Some((title, page));
        self.finder = None;
        cx.notify();
    }

    pub(crate) fn show_automations(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .page
            .as_ref()
            .is_some_and(|(title, _)| *title == "Automations")
        {
            return;
        }
        let app = cx.entity();
        let page = cx.new(|cx| crate::automations::Page::new(&app, self.place, window, cx));
        cx.subscribe_in(&page, window, |this, _, run: &RunId, window, cx| {
            this.show(Some(run.clone()), window, cx);
        })
        .detach();
        self.show_page("Automations", page.into(), cx);
    }

    pub(crate) fn show_plugins(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let service = self.runs.service().clone();
        let cloud = self.runs.cloud().clone();
        let folder = self.folder.clone();
        let skill_folder = self.skill_workspace(cx);
        let page = cx.new(|cx| PluginsPage::new(service, cloud, folder, skill_folder, window, cx));
        cx.subscribe_in(
            &page,
            window,
            |this, _, UseSkill(name): &UseSkill, window, cx| {
                this.page = None;
                if this.panel_fit(window, cx) == Some(Fit::Instead) {
                    this.toggle_panel(window, cx);
                }
                this.insert_skill(name, window, cx);
            },
        )
        .detach();
        self.show_page("Plugins", page.into(), cx);
    }

    pub(crate) fn insert_mention(
        &mut self,
        range: Range<usize>,
        token: InlineToken,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mentions.clear();
        self.composer.update(cx, |composer, cx| {
            let (before, after) = spacing(&composer.value(), &range);
            let range = if before {
                composer.insert(" ", window, cx);
                let at = composer.cursor();
                at..at
            } else {
                range
            };
            if composer
                .replace_range_with_token(range, token, window, cx)
                .is_ok()
            {
                if after {
                    composer.insert(" ", window, cx);
                } else if composer.value()[composer.cursor()..].starts_with(' ') {
                    let at = composer.cursor() + 1;
                    composer.set_selected_range(at..at, cx);
                }
            }
            composer.focus(window, cx);
        });
        cx.notify();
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

    /// Write a new run for `folder`, or one without.
    pub(crate) fn start_in(
        &mut self,
        folder: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_folder(folder, cx);
        self.place = Place::Here;
        self.new_run(window, cx);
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
                Some(Goal::New) => this.new_run(window, cx),
                Some(Goal::Claude) => this.import_claude(window, cx),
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

    /// Stop the agent of the run shown if it is at work, or if it rests, what
    /// it left running.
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

    pub(crate) fn accounts_changed(&mut self, cx: &mut Context<Self>) {
        self.plans = Plans::default();
        self.models
            .update(cx, |models, _| *models = Models::new(self.runs.clone()));
        self.read_limits(cx);
        self.read_models(cx);
        self.read_accounts(false, cx);
        cx.notify();
    }

    pub(crate) fn signing_in(&self) -> bool {
        !matches!(self.sign_in, SignIn::Idle)
    }

    pub(crate) fn signed_in(&self, provider: Provider) -> bool {
        self.runs.service().signed_in(provider)
    }

    pub(crate) fn can_use(&self, place: Place, provider: Provider) -> bool {
        match place {
            Place::Here => self.signed_in(provider),
            Place::Cloud => self.cloud.accounts[provider].on_server(),
        }
    }

    /// Fall back to an available subscription for new runs only. A saved
    /// run always keeps its original model, including after signing out.
    pub(crate) fn new_model(&self) -> &str {
        if self.place == Place::Cloud
            && let Some(model) = self.cloud.model_for_cloud(&self.model)
        {
            return model;
        }
        self.runs.service().available_model(&self.model)
    }

    /// A just-started run may not be listed yet. Never use the new-run
    /// default as a guess at its subscription or image support.
    pub(crate) fn selection(&self, cx: &gpui_kit::App) -> Option<(Place, &str)> {
        match self.shown_run(cx) {
            Some(run) => Some((run.id.place, &run.model)),
            None if self.shown.is_none() => Some((self.place, self.new_model())),
            None => None,
        }
    }

    pub(crate) fn can_send(&self, cx: &gpui_kit::App) -> bool {
        matches!(self.sign_in, SignIn::Idle)
            && self
                .selection(cx)
                .is_some_and(|(place, model)| self.can_use(place, Provider::for_model(model)))
            && self.shown_run(cx).is_none_or(|run| {
                run.status != Status::Moved
                    && (!run.coordinator || self.conversation_issue(run, cx).is_none())
            })
    }

    /// Whether there is something to send, and nothing it has to wait for.
    pub(crate) fn sends(&self, cx: &gpui_kit::App) -> bool {
        #[cfg(target_os = "macos")]
        if matches!(self.share, Some(crate::computer::Share::Picking { .. })) {
            return false;
        }
        let home = self.shown.is_none();
        let comments = self.review.as_ref().filter(|_| !home);
        let comments = comments.is_some_and(|review| !review.read(cx).comments.is_empty());
        let empty = self.composer.read(cx).value().trim().is_empty()
            && self.attached.is_empty()
            && !comments;
        let reading = self.pictures().is_none();
        let making = home
            && self.place == Place::Here
            && (self.folders.is_cloning() || self.copies.is_making());
        !(empty || reading || self.looking || making) && self.can_send(cx)
    }

    pub(crate) fn add_account(
        &mut self,
        provider: Provider,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match provider {
            Provider::ChatGpt => self.start_sign_in(provider, SignInMethod::Browser, cx),
            Provider::Claude => self.start_claude(window, cx),
            Provider::Copilot => self.start_sign_in(provider, SignInMethod::DeviceCode, cx),
        }
    }

    fn start_claude(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.page = None;
        self.error = None;
        let Some(pending) = self.done(claude::SignIn::start(), cx) else {
            return;
        };
        let code = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("Paste code#state or the callback URL")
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

    pub(crate) fn start_sign_in(
        &mut self,
        provider: Provider,
        method: SignInMethod,
        cx: &mut Context<Self>,
    ) {
        self.page = None;
        self.settings.problem[provider] = None;
        let login = self.runs.service().login(provider).clone();
        let (sender, prompts) = tokio::sync::mpsc::unbounded_channel();
        let work = tokio::spawn(async move {
            let shown = move |prompt| drop(sender.send(prompt));
            login.sign_in(method, shown).await
        });
        self.wait_for_sign_in(provider, work, Some(prompts), cx);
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
                this.accounts_changed(cx);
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
                paste = Some(div().w_full().max_w(px(340.)).child(
                    Input::new(code).aria_label("Claude authorization code or callback URL"),
                ));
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
                    "Approve access in your browser. Paste the full code (including # and everything after it) or the callback URL.".into(),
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
                    Some(Provider::Copilot) => "This run uses GitHub Copilot",
                };
                let description = match (&self.cloud.server, required) {
                    (Some(_), _) => {
                        "Your server keeps each sign-in for runs here and in the cloud."
                    }
                    (None, Some(_)) => "Sign in to continue this run on this computer.",
                    (None, None) => {
                        "Choose a subscription. You can add more in Settings. \
                         Your sign-ins stay on this computer."
                    }
                };
                let mut actions = actions;
                for provider in Provider::ALL {
                    if required.is_some_and(|p| p != provider) {
                        continue;
                    }
                    let button = match provider {
                        Provider::ChatGpt => Button::new("sign-in").primary(),
                        Provider::Claude => Button::new("sign-in-claude").outline(),
                        Provider::Copilot => Button::new("sign-in-copilot").outline(),
                    };
                    let button = button
                        .label(format!("Sign in with {}", provider.name()))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.add_account(provider, window, cx)
                        }));
                    actions = actions.child(button);
                    if provider == Provider::ChatGpt {
                        let device = Button::new("use-code")
                            .outline()
                            .label("Use a ChatGPT device code")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.start_sign_in(provider, SignInMethod::DeviceCode, cx)
                            }));
                        actions = actions.child(device);
                    }
                }
                // A different subscription is an explicit choice, never a
                // silent change to an existing conversation.
                if let Some(run) = self.shown_run(cx)
                    && Provider::ALL
                        .into_iter()
                        .any(|p| self.can_use(run.id.place, p))
                {
                    actions = actions.children(self.render_model(cx));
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
                this.pb(px(48.)).child(theme::logo(px(44.)).mb_4())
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
        let plain = !in_cloud && self.folder.is_none();
        // They are about a project. Someone new is asked for one.
        let offered = !plain || self.list.is_empty();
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
                    if plain {
                        this.choose_folder(window, cx);
                    }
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
                    .child(theme::logo(px(44.)))
                    .child(
                        div()
                            .pt(px(18.))
                            .pb(px(26.))
                            .text_size(px(20.))
                            .font_semibold()
                            .child("What should get done?"),
                    )
                    // Images need the room in a small window.
                    .when(offered && self.attached.is_empty(), |this| {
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
    pub(crate) fn render_where(&self, cx: &mut Context<Self>) -> Div {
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
            .when(place == Place::Here, |this| {
                this.child(div().flex_1()).child(
                    Button::new("import-claude")
                        .ghost()
                        .small()
                        .icon(Extra::FileInput)
                        .label(crate::import::LABEL)
                        .text_color(cx.theme().muted_foreground)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.import_claude(window, cx)),
                        ),
                )
            })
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
        let home = self.shown.is_none();
        let working = run.is_some_and(at_work);
        let in_cloud = match run {
            Some(run) => run.id.place == Place::Cloud,
            None => home && self.place == Place::Cloud,
        };
        let in_copy = match run {
            Some(run) => run.worktree.is_some(),
            None => home && self.copies.chosen().is_some(),
        };
        let plain = match run {
            Some(run) => run.plain,
            None => home && !in_cloud && self.folder.is_none(),
        };
        let doing = run
            .filter(|_| working)
            .map(|run| self.render_doing(run, cx));
        #[cfg(target_os = "macos")]
        let (share, access) = (
            self.share_button(working || self.panel_shown, cx),
            self.share_options(cx),
        );
        #[cfg(not(target_os = "macos"))]
        let (share, access): (Option<Button>, Option<Div>) = (None, None);
        let edge = match run.is_some_and(|run| run.asks) {
            true => theme.warning.opacity(0.5),
            false => theme.input,
        };
        let plan = self.render_plan_line(cx).filter(|_| !self.panel_tells(cx));
        let chip = self.render_chip(cx);
        let queue = self.shown.as_ref();
        let queue = queue.and_then(|shown| self.render_queue(shown, cx));
        v_flex()
            .w_full()
            .gap_2()
            .children(self.render_notes(cx))
            .children(plan)
            .children(chip)
            // Up against the box.
            .children(queue.map(|queue| queue.mb(px(-8.))))
            .child(
                div()
                    .id("composer")
                    .relative()
                    .w_full()
                    .p(px(1.))
                    .rounded(ROUND)
                    .bg(edge)
                    .cursor_text()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.composer
                            .update(cx, |composer, cx| composer.focus(window, cx));
                    }))
                    .group_drag_over::<ExternalPaths>(PANE, |this| this.bg(theme.ring))
                    .children(self.light.round(1., px(36.)).map(|light| {
                        // GPUI cuts it off in a square. This covers what is
                        // left outside the round corners, and only that.
                        let over = px(7.);
                        let corners = div()
                            .absolute()
                            .inset(-over)
                            .rounded(ROUND + over)
                            .border(over)
                            .border_color(theme.background);
                        let cut = div().absolute().inset_0().overflow_hidden();
                        cut.child(light).child(corners)
                    }))
                    .child(
                        v_flex()
                            .relative()
                            .p(px(8.))
                            .gap(px(6.))
                            .rounded(ROUND - px(1.))
                            .bg(match theme.is_dark() {
                                true => theme.sidebar,
                                false => theme.background,
                            })
                            .children(self.render_attached(cx))
                            .children(access)
                            .child(self.render_field(cx).when(home, |this| this.min_h(px(64.))))
                            .child(
                                h_flex()
                                    .w_full()
                                    .pl_2()
                                    .gap_2()
                                    .child(
                                        Button::new("add-images")
                                            .ghost()
                                            .small()
                                            .ml(px(-4.))
                                            .icon(theme::icon(Extra::ImagePlus, cx).small())
                                            .accessibility_label("Add images")
                                            .tooltip("Add images, or paste or drop them here")
                                            .disabled(self.attached.len() >= MAX_IMAGES)
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.choose_images(cx)
                                                }),
                                            ),
                                    )
                                    .children(share)
                                    .child(
                                        div().flex_1().min_w_0().overflow_hidden().children(doing),
                                    )
                                    .child(
                                        h_flex()
                                            .flex_none()
                                            .when(run.is_some_and(|r| r.coordinator), |row| {
                                                row.min_w_0().flex_shrink(1.).flex_wrap().justify_end()
                                            })
                                            .children(self.render_usage(cx))
                                            .children(self.render_model(cx))
                                            .children(self.render_effort(cx)),
                                    )
                                    .children(working.then(|| self.stop_button(DISC, cx)))
                                    .child(self.send_button(DISC, cx)),
                            ),
                    ),
            )
            .when(home, |this| this.child(self.render_where(cx)))
            .child(
                theme::note(cx)
                    .when(home, |this| this.pl_2())
                    .line_height(px(17.))
                    .child(match in_copy {
                        _ if run.is_some_and(|r| r.coordinator) => "The reviewer checks requests to start, message or stop runs and asks you when needed. Only workers can change files.",
                        _ if in_cloud && plain => "gratefulagents works in a folder of its own in the cloud. It cannot touch this Mac.",
                        _ if in_cloud => IN_CLOUD,
                        true => IN_A_COPY,
                        false if plain => WITHOUT_FOLDER,
                        false => ALLOWS,
                    }),
            )
            .into_any_element()
    }

    /// Where the message is typed, with the list over it to point at files or
    /// skills from.
    pub(crate) fn render_field(&self, cx: &mut Context<Self>) -> Div {
        let app = cx.entity().downgrade();
        let field = Textarea::new(&self.composer)
            .appearance(false)
            .aria_label("Your message")
            .on_paste(move |item, _, cx| {
                app.update(cx, |this, cx| this.paste(item, cx))
                    .unwrap_or_default()
            });
        self.mention_keys(div(), cx)
            .w_full()
            .child(field)
            .children(self.render_mentions(cx))
    }

    /// The round button that stops the agent of the run shown, `wide` across.
    pub(crate) fn stop_button(&self, wide: Pixels, cx: &mut Context<Self>) -> Button {
        let square = div()
            .size((wide / 3.).floor())
            .rounded(px(2.))
            .bg(cx.theme().foreground);
        Button::new("stop")
            .outline()
            .size(wide)
            .p_0()
            .rounded(wide / 2.)
            .accessibility_label("Stop")
            .tooltip_with_action(
                "Stop the agent; commands it left running go on",
                &Stop,
                None,
            )
            .child(square)
            .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
    }

    /// The round button that sends what is in the message box, `wide` across.
    pub(crate) fn send_button(&self, wide: Pixels, cx: &mut Context<Self>) -> Button {
        Button::new("send")
            .primary()
            .size(wide)
            .p_0()
            .rounded(wide / 2.)
            .icon(IconName::ArrowUp)
            .accessibility_label("Send")
            .tooltip("Send (Return)")
            .disabled(!self.sends(cx))
            .on_click(cx.listener(|this, _, window, cx| this.send(window, cx)))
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
                .text_size(px(13.))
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
            .text_size(px(13.))
            .text_color(cx.theme().muted_foreground)
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(cx.theme().sidebar_foreground)
                    .child(doing.unwrap_or_default()),
            )
            .children(since.map(|since| {
                let since = since.elapsed().as_millis() as i64;
                div().flex_none().child(lasted(since))
            }))
            .into_any_element()
    }

    /// The color of the light, which is on while the run that is shown works:
    /// blue as long as only its subagents do.
    fn light_color(&self, cx: &gpui_kit::App) -> Option<Hsla> {
        let alone = self.page.is_none() && !self.split();
        let run = self.shown_run(cx).filter(|_| alone)?;
        if run.status != Status::Running || run.asks {
            return None;
        }
        let shown = self.shown.as_ref()?.read(cx);
        let rests = shown.resting() || shown.waits_for_subagents();
        let mut subagents = shown.subagents.shown(true).into_iter();
        let helped = subagents.any(|one| one.state(true) == State::Working);
        Some(match rests && helped {
            true => cx.theme().blue,
            false => cx.theme().foreground,
        })
    }

    /// Quiet lines above the message box: a server that does not answer, a
    /// message whose reply was lost, and why a run stopped unexpectedly.
    pub(crate) fn render_notes(&self, cx: &mut Context<Self>) -> Vec<Div> {
        let comments = self.render_comments_note(cx);
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let run = self.shown_run(cx);
        let in_cloud = self
            .selection(cx)
            .filter(|(place, _)| *place == Place::Cloud)
            .map(|(_, model)| Provider::for_model(model));
        let mut notes = Vec::new();
        if let Some(issue) = run
            .filter(|run| run.coordinator)
            .and_then(|run| self.conversation_issue(run, cx))
        {
            notes.push(theme::notice(Icon::new(IconName::Info), muted, issue, cx));
        } else if let Some(provider) = in_cloud
            && !self.can_use(Place::Cloud, provider)
        {
            let name = provider.name();
            let why = match self.cloud.accounts[provider].sharing {
                crate::share::Sharing::Unsupported => {
                    format!("Update the server to use {name} in the cloud.")
                }
                _ => format!(
                    "The server needs a {name} sign-in. Check Cloud settings before sending."
                ),
            };
            notes.push(theme::notice(
                settings::cloud_off_icon(),
                theme.warning,
                why,
                cx,
            ));
        } else if in_cloud.is_some() && matches!(self.cloud.reach, Reach::Away(_)) {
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
        // The panel says so, when it is shown, and a pane beside its name.
        let said = self.panel_tells(cx) || self.split();
        let left = run.filter(|run| !run.commands.is_empty() && !said);
        if let Some(run) = left {
            let left = format!("Still running: {}", run.commands.join(" · "));
            let icon = Icon::new(Extra::SquareTerminal);
            let stop = Button::new("stop-commands")
                .outline()
                .xsmall()
                .label("Stop")
                .accessibility_label("Stop what is still running")
                .tooltip("Stop what is still running")
                .on_click(cx.listener(|this, _, _, cx| this.stop_commands(cx)));
            notes.push(theme::notice(icon, muted, left, cx).child(stop));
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

    pub(crate) fn render_error(&self, cx: &mut Context<Self>) -> Option<Div> {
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
    fn render_bar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let split = self.split();
        let run = self.shown_run(cx).filter(|_| self.page.is_none() && !split);
        let title = run.map(|run| {
            let changes = (!run.plain && !run.coordinator).then(|| self.render_changes_button(cx));
            let changes = changes.flatten();
            let alone = changes.is_none();
            let place = self
                .projects
                .conversation(run)
                .unwrap_or_else(|| run.source.clone());
            let place = SharedString::from(place);
            // With panes the bar has more to hold, so little is left of it.
            let least = match self.panes.on {
                true => px(28.),
                false => px(120.),
            };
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
                .child(self.render_run_menu(run, cx))
                .when(run.coordinator, |bar| {
                    let id = run.id.clone();
                    bar.child(
                        Button::new("back-to-project")
                            .ghost()
                            .small()
                            .flex_shrink(1000.)
                            .min_w(least)
                            .icon(theme::icon(mark.clone(), cx))
                            .accessibility_label(format!("Return to project: {place}"))
                            .tooltip("Open project overview")
                            .child(theme::note(cx).min_w_0().truncate().child(place.clone()))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.show_project(&id, None, window, cx)
                            })),
                    )
                })
                .children((!run.plain && !run.coordinator).then(|| {
                    h_flex()
                        .id("place")
                        // Gives way before the title does, down to its end.
                        .flex_shrink(1000.)
                        .min_w(least)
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
                        )
                }))
                .children(self.render_copy(run, cx))
                .children(changes)
                .child(
                    h_flex()
                        .flex_none()
                        .gap_1()
                        .when(alone, |this| this.ml_auto())
                        .children(self.render_panes_end(true, window, cx))
                        .children(self.render_terminal_button(cx))
                        .child(self.render_panel_button(self.panel_shown, cx)),
                )
        });
        let end = match title {
            Some(_) => None,
            None => self.render_panes_end(false, window, cx),
        };
        TitleBar::new()
            .h(theme::BAR)
            .bg(theme.background)
            .border_color(match split || title.is_some() {
                true => theme.border,
                false => transparent_black(),
            })
            // Clear of the window's own buttons, which are over this now.
            .pl(match self.sidebar_hidden {
                true => px(84.),
                false if split => panes::SIDE,
                false => px(22.),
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
                                    cx.listener(|this, _, window, cx| this.new_run(window, cx)),
                                ),
                        )
                    })
                    .children(self.render_panes_start(window, cx))
                    .children(title)
                    .children(end.map(|end| end.ml_auto())),
            )
    }
}

impl Render for App {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // A panel filling a small window must not hide a sign-in in progress.
        let idle = matches!(self.sign_in, SignIn::Idle);
        let split = self.split();
        let fit = self
            .panel_fit(window, cx)
            .filter(|fit| idle || *fit != Fit::Instead);
        self.panel_shown = fit.is_some();
        let leaving = self.render_leaving(window, cx);
        self.light.turn(self.light_color(cx), window, cx);
        // Keep the place picker available with a local-only sign-in. The
        // cloud cannot take a message until the server has that sign-in too.
        let moved = self
            .shown_run(cx)
            .is_some_and(|run| run.status == Status::Moved);
        let signed_in = idle
            && (moved
                // Keep the coordinator's picker visible after a sign-out.
                || self.shown_run(cx).is_some_and(|run| run.coordinator)
                || self.selection(cx).is_none_or(|(place, model)| {
                    let provider = Provider::for_model(model);
                    self.signed_in(provider) || self.can_use(place, provider)
                }));
        let review = self.review.clone().filter(|_| self.reviewing);
        let main = match (&self.page, &self.shown, review) {
            _ if split => self.render_panes(signed_in, window, cx),
            (Some((_, page)), _, _) => page.clone().into_any_element(),
            (None, Some(_), Some(review)) => review.into_any_element(),
            (None, Some(shown), None) => shown.clone().into_any_element(),
            (None, None, _) if signed_in => self.render_home(cx),
            (None, None, _) => self.render_sign_in(cx),
        };
        // Under a run: the message box, or the way to sign in again.
        let below = self.page.is_none() && self.shown.is_some() && !split;
        let below = below.then(|| match signed_in {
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
        let writing = self.page.is_none() && signed_in && !moved;
        let managed = self.shown_run(cx).filter(|_| self.page.is_none());
        let managed = managed.map(|run| run.id.clone());
        let chat = (fit != Some(Fit::Instead)).then(|| {
            v_flex()
                .h_full()
                .flex_1()
                .min_w_0()
                .when(writing && !split, |this| {
                    this.group(PANE)
                        .on_drag_move(find_mouse)
                        .on_drop(cx.listener(|this, files: &ExternalPaths, _, cx| {
                            let files = files.paths().iter().cloned();
                            this.attach(files.map(Given::File).collect(), cx);
                        }))
                })
                // The app's keys work without the message box too, such as the
                // one for Settings while signed out.
                .when(self.page.is_none() && !writing, |this| {
                    this.track_focus(&self.composer.focus_handle(cx))
                })
                .child(v_flex().flex_1().min_h_0().justify_center().child(main))
                .children((!split).then(|| self.render_error(cx)).flatten())
                .children(below)
        });
        // On white it is a shade, which takes less to be seen.
        let bright = match cx.theme().is_dark() {
            true => 0.4,
            false => 0.2,
        };
        let root = h_flex()
            .size_full()
            .relative()
            .items_stretch()
            .track_focus(&self.focus)
            .on_action(
                cx.listener(|this, _: &crate::accounts::OpenSettings, window, cx| {
                    this.open_settings(window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &NewRun, window, cx| this.new_run(window, cx)))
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
            .children(leaving)
            .child(self.render_sidebar(window, cx))
            .child(
                v_flex()
                    .h_full()
                    .flex_1()
                    .min_w_0()
                    .child(self.render_bar(window, cx))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_h_0()
                            .items_stretch()
                            .children(chat)
                            .children(fit.map(|fit| self.render_panel(fit, cx))),
                    ),
            )
            .children(self.light.round(bright, px(56.)))
            .children(self.finder.as_ref().map(|(finder, _)| finder.clone()));
        let root = self.resize_panel(root, cx);
        let root = self.hear_terminal_keys(root, cx);
        self.pane_actions(root, cx)
    }
}

pub(crate) fn at_work(run: &Listed) -> bool {
    matches!(run.status, Status::Running | Status::Asking)
}

/// After typing, GPUI takes nothing to be under the mouse until it moves, and
/// would drop files nowhere.
pub(crate) fn find_mouse(
    drag: &DragMoveEvent<ExternalPaths>,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) {
    if window.last_input_was_keyboard() {
        let moved = PlatformInput::MouseMove(drag.event.clone());
        window.defer(cx, |window, cx| {
            window.dispatch_event(moved, cx);
        });
    }
}

/// Plugins inserts at the caret. A typed @ or $ already starts a word.
fn spacing(text: &str, range: &Range<usize>) -> (bool, bool) {
    let before = range.is_empty()
        && text[..range.start]
            .chars()
            .next_back()
            .is_some_and(|c| !c.is_whitespace());
    let after = !text[range.end..].starts_with(char::is_whitespace);
    (before, after)
}

/// Reuse a lost request's id only if nothing else changed, including effort.
fn retry(before: Option<CloudRun>, mut new: CloudRun) -> CloudRun {
    if let Some(before) = before {
        let id = std::mem::replace(&mut new.id, before.id.clone());
        if new != before {
            new.id = id;
        }
    }
    new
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

    use super::{Back, CloudRun, ReadNow, end_of, keys, lasted, retry, spacing};

    #[test]
    fn a_skill_fits_between_the_words_of_a_draft() {
        assert_eq!(spacing("", &(0..0)), (false, true));
        assert_eq!(spacing("Do", &(2..2)), (true, true));
        assert_eq!(spacing("Do this", &(2..2)), (true, false));
        assert_eq!(spacing("Do this", &(3..3)), (false, true));
        assert_eq!(spacing("é\n now", &(3..3)), (false, false));
        assert_eq!(spacing("($re now", &(1..4)), (false, false));
    }

    #[test]
    fn changing_the_plan_or_effort_is_not_a_retry() {
        let first = CloudRun::new("https://example.com/r", "main", "Look", "claude-test");
        let mut next = CloudRun::new(&first.repo, &first.branch, &first.prompt, &first.model);
        assert_eq!(retry(Some(first.clone()), next.clone()), first);
        next.effort = Some("low".into());
        assert_eq!(retry(Some(first.clone()), next.clone()), next);
        next.effort = None;
        next.model = "gpt-test".into();
        assert_eq!(retry(Some(first), next.clone()), next);
    }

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
