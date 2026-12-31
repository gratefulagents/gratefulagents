//! Managing runs: what each is called, the model it uses, and deleting it.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _, h_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::model::{self, Level, ModelChoice, level_name};
use runner_core::setup::Defaults;
use runner_core::subagents::Choice;
use runner_core::tools::visible;
use runner_core::{ByProvider, Provider, claude, copilot};
use service::{Status, Unsaved};

use crate::app::{Abort, App};
use crate::runs::{Listed, Place, RunId, Runs};
use crate::theme;

gpui_kit::actions!([RenameRun, DeleteRun]);

/// The composer and Slack settings observe the same menus.
pub struct Models {
    runs: Runs,
    here: Menu,
    cloud: Option<Menu>,
}

#[derive(Default)]
pub(crate) struct Menu {
    list: Vec<ModelChoice>,
    /// Local capability hints aren't evidence that an account offers a model.
    hints: ByProvider<bool>,
    /// Why they could not be read, if that failed last time.
    problem: Option<SharedString>,
    reading: Option<Task<()>>,
}

impl Models {
    pub(crate) fn new(runs: Runs) -> Self {
        Self {
            runs,
            here: Menu::default(),
            cloud: None,
        }
    }

    pub(crate) fn at(&self, place: Place) -> &Menu {
        match place {
            Place::Here => &self.here,
            Place::Cloud => self.cloud.as_ref().unwrap_or(&self.here),
        }
    }

    pub(crate) fn reload(&mut self, refresh: bool, cx: &mut Context<Self>) {
        let state = self.runs.cloud().state().borrow().clone();
        let here = ByProvider::new(|p| self.runs.service().signed_in(p));
        self.load(Place::Here, here, refresh, cx);
        if state.separate_models() {
            let cloud = ByProvider::new(|p| state.accounts[p].on_server());
            self.load(Place::Cloud, cloud, refresh, cx);
        } else {
            self.cloud = None;
        }
        cx.notify();
    }

    fn menu(&mut self, place: Place) -> &mut Menu {
        match place {
            Place::Here => &mut self.here,
            Place::Cloud => self.cloud.get_or_insert_default(),
        }
    }

    fn load(
        &mut self,
        place: Place,
        accounts: ByProvider<bool>,
        refresh: bool,
        cx: &mut Context<Self>,
    ) {
        let runs = self.runs.clone();
        let menu = self.menu(place);
        if !accounts.any() {
            *menu = Menu::default();
            return;
        }
        if menu.reading.is_some() {
            return;
        }
        menu.fallbacks(&accounts);
        let available = accounts.clone();
        let read = tokio::spawn(async move { runs.models(place, &available, refresh).await });
        let stop = Abort(read.abort_handle());
        menu.reading = Some(cx.spawn(async move |this, cx| {
            let _stop = stop;
            let read = read.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                let menu = this.menu(place);
                menu.reading = None;
                menu.problem = match read {
                    Ok(list) => {
                        menu.list = list;
                        menu.hints = ByProvider::default();
                        // A partial list still works. Offer a retry for the missing plan.
                        Provider::ALL
                            .into_iter()
                            .find(|&p| accounts[p] && !menu.has(p))
                            .map(|p| format!("{}’s model list is unavailable.", p.name()).into())
                    }
                    Err(_) => {
                        menu.hints = accounts.clone();
                        Some("Could not refresh the model list.".into())
                    }
                };
                menu.fallbacks(&accounts);
                cx.notify();
            })
            .ok();
        }));
    }
}

impl Menu {
    pub(crate) fn choice(&self, model: &str) -> Option<&ModelChoice> {
        self.list.iter().find(|choice| choice.id == model)
    }

    /// Unlike an ordinary run, the coordinator must not offer a removed model
    /// just because it was selected last time.
    fn offered<'a>(
        &'a self,
        accounts: &'a ByProvider<bool>,
    ) -> impl Iterator<Item = &'a ModelChoice> {
        self.list.iter().filter(move |m| {
            let provider = Provider::for_model(&m.id);
            accounts[provider] && !self.hints[provider]
        })
    }

    fn coordinator_issue(
        &self,
        place: Place,
        signed_in: bool,
        model: &str,
        saved: bool,
    ) -> Option<&'static str> {
        if !signed_in {
            return Some(match place {
                Place::Here => "Sign in to this provider in Settings or choose another model.",
                Place::Cloud if model.is_empty() => "Sign in under Cloud to start a conversation.",
                Place::Cloud => {
                    "Sign in to this provider in Cloud settings or choose another model."
                }
            });
        }
        if saved && (self.hints[Provider::for_model(model)] || self.choice(model).is_none()) {
            return Some(if self.reading.is_some() {
                "Checking whether this model is available…"
            } else {
                "This model is unavailable. Refresh the model list or choose another model."
            });
        }
        None
    }

    fn has(&self, provider: Provider) -> bool {
        self.list
            .iter()
            .any(|choice| Provider::for_model(&choice.id) == provider)
    }

    /// Keep model capabilities available while a list is loading or incomplete.
    fn fallbacks(&mut self, accounts: &ByProvider<bool>) {
        if accounts.claude && !self.has(Provider::Claude) {
            self.hints.claude = true;
            self.list.extend(claude::models());
        }
        if accounts.copilot && !self.has(Provider::Copilot) {
            self.hints.copilot = true;
            self.list.extend(copilot::models());
        }
    }

    /// Do not mistake missing image information for a model known not to see.
    fn blind(&self, model: &str) -> Option<SharedString> {
        let choice = self.choice(model).filter(|choice| !choice.images)?;
        Some(choice.name.clone().into())
    }

    /// What the user knows `model` by.
    pub(crate) fn name(&self, model: &str) -> SharedString {
        let known = self.choice(model);
        known.map_or(model, |choice| &choice.name).to_owned().into()
    }

    /// A subagent's model and level, and how they are read aloud.
    pub(crate) fn subagent(&self, choice: &Choice) -> (SharedString, String, String) {
        let name = self.name(&choice.model);
        let effort = choice.effort.as_deref();
        let level = effort.map_or("Default".into(), level_name);
        let spoken = format!("Model: {name}, thinking: {level}");
        (name, level, spoken)
    }

    /// The level `model` is to think at when `wanted` was the last one chosen.
    pub(crate) fn effort(&self, model: &str, wanted: Option<&str>) -> Option<String> {
        model::effort_for(&self.list, model, wanted)
    }
}

pub(crate) fn model_menu(
    menu: PopupMenu,
    models: &Entity<Models>,
    place: Place,
    available: &ByProvider<bool>,
    now: &str,
    cx: &gpui_kit::App,
    choose: impl Fn(String, &mut Window, &mut gpui_kit::App) + Clone + 'static,
) -> PopupMenu {
    let listed = models.read(cx).at(place);
    let choices = model::choices(&listed.list, available, now);
    model_items(menu, models, listed, available.any(), now, &choices, choose)
}

fn model_items<'a>(
    menu: PopupMenu,
    models: &Entity<Models>,
    listed: &Menu,
    signed_in: bool,
    now: &str,
    choices: impl IntoIterator<Item = &'a ModelChoice>,
    choose: impl Fn(String, &mut Window, &mut gpui_kit::App) + Clone + 'static,
) -> PopupMenu {
    let mut menu = menu
        .accessibility_label("Model")
        .min_w(px(280.))
        .max_w(px(560.))
        .scrollable(true);
    let mut last = None;
    for choice in choices {
        let provider = Provider::for_model(&choice.id);
        if last != Some(provider) {
            menu = menu.label(provider.name());
            last = Some(provider);
        }
        let choose = choose.clone();
        let id = choice.id.clone();
        menu = menu.item(
            model_item(choice)
                .checked(choice.id == now)
                .on_click(move |_, window, cx| choose(id.clone(), window, cx)),
        );
    }
    menu = menu.separator();
    if !signed_in {
        return menu.label("Sign in to list models.");
    }
    if listed.reading.is_some() {
        return menu.label("Checking for models…");
    }
    if let Some(problem) = &listed.problem {
        menu = menu.label(problem.clone());
    }
    let models = models.clone();
    menu.item(
        PopupMenuItem::new("Refresh models").on_click(move |_, _, cx| {
            models.update(cx, |models, cx| models.reload(true, cx));
        }),
    )
}

pub(crate) fn effort_menu(
    mut menu: PopupMenu,
    choice: Option<&ModelChoice>,
    now: Option<&str>,
    allow_default: bool,
    choose: impl Fn(Option<String>, &mut Window, &mut gpui_kit::App) + Clone + 'static,
) -> PopupMenu {
    menu = menu
        .accessibility_label("Reasoning effort")
        .min_w(px(240.))
        .max_w(px(480.))
        .scrollable(true);
    if allow_default {
        let choose = choose.clone();
        menu = menu.item(
            PopupMenuItem::new("Model default")
                .checked(now.is_none())
                .on_click(move |_, window, cx| choose(None, window, cx)),
        );
    }
    let Some(choice) = choice else {
        return menu.label("Refresh the model list to check for levels.");
    };
    if choice.levels.is_empty() {
        return menu.label("This model has no reasoning levels.");
    }
    let now = if allow_default {
        now
    } else {
        now.or_else(|| choice.usual_effort())
    };
    for level in &choice.levels {
        let choose = choose.clone();
        let effort = level.effort.clone();
        menu = menu.item(
            level_item(level)
                .checked(now == Some(&effort))
                .on_click(move |_, window, cx| choose(Some(effort.clone()), window, cx)),
        );
    }
    menu
}

/// Only runs with a checkout can move.
pub fn run_menu(menu: PopupMenu, app: &WeakEntity<App>, run: &RunId, fixed: bool) -> PopupMenu {
    let ask = |ask: fn(&mut App, RunId, &mut Window, &mut Context<App>)| {
        let (app, run) = (app.clone(), run.clone());
        move |_: &ClickEvent, window: &mut Window, cx: &mut gpui_kit::App| {
            app.update(cx, |this, cx| ask(this, run.clone(), window, cx))
                .ok();
        }
    };
    let moving = match run.place {
        _ if fixed => None,
        Place::Here => Some("Move to the cloud…"),
        Place::Cloud => Some("Move to this Mac…"),
    };
    let moving = moving.map(|to| PopupMenuItem::new(to).on_click(ask(App::ask_move)));
    menu.item(PopupMenuItem::new("Rename…").on_click(ask(App::ask_name)))
        .when_some(moving, PopupMenu::item)
        .item(
            PopupMenuItem::new("Delete…")
                .danger()
                .on_click(ask(App::ask_delete)),
        )
}

/// What is lost with `run`, and what is not. For one that works in a folder
/// made for it, `unsaved` is what is only there, or why nobody can tell, once
/// that is known.
fn what_goes(run: &Listed, unsaved: Option<&anyhow::Result<Unsaved>>) -> String {
    let mut words = match run.id.place {
        Place::Here if let Some(worktree) = &run.worktree => {
            // What matters most comes first, by itself.
            let found = match unsaved {
                None => "Looking for work in the copy that would be lost…".into(),
                Some(Err(error)) => format!(
                    "Nobody can tell whether there is work in the copy that would be lost: \
                     {error:#}."
                ),
                Some(Ok(unsaved)) => what_is_lost(unsaved, worktree.branch.as_deref()),
            };
            format!(
                "{found}\n\n“{}”, its conversation and its copy of {} will be deleted for good. \
                 Your own files stay as they are.",
                run.title, run.source
            )
        }
        Place::Here if run.plain => {
            let found = match unsaved {
                None => "Looking for files that would be lost…".into(),
                Some(Err(error)) => {
                    format!(
                        "Nobody can tell whether there are files that would be lost: {error:#}."
                    )
                }
                Some(Ok(unsaved)) if unsaved.is_empty() => {
                    "There are no files that would be lost.".into()
                }
                Some(Ok(unsaved)) => format!(
                    "These files would be lost: {}. To keep them, cancel and move them elsewhere \
                     first.",
                    few(&unsaved.files)
                ),
            };
            format!(
                "{found}\n\n“{}”, its conversation and the folder made for it will be deleted for \
                 good. Your own files stay as they are.",
                run.title
            )
        }
        Place::Here => format!(
            "“{}” and its conversation will be deleted for good. The files in {} stay as they are.",
            run.title, run.source
        ),
        Place::Cloud if run.plain => format!(
            "“{}”, its conversation and all files in its cloud folder will be deleted for good.",
            run.title
        ),
        Place::Cloud => format!(
            "“{}”, its conversation and its copy of the repository will be deleted for good. Work \
             that was not pushed is lost.",
            run.title
        ),
    };
    if run.status == Status::Running {
        words.push_str(" It is still at work, and will be stopped.");
    } else if !run.commands.is_empty() {
        words.push_str(" The commands it left running will be stopped.");
    }
    words
}

/// The first few of `names`, and how many more there are.
fn few(names: &[String]) -> String {
    let shown = names.iter().take(3).map(|name| visible(name));
    let shown = shown.collect::<Vec<_>>().join(", ");
    match names.len().saturating_sub(3) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

/// What would be lost with a copy that has `unsaved` in it.
fn what_is_lost(unsaved: &Unsaved, branch: Option<&str>) -> String {
    let count = |many: usize, one: &str| match many {
        1 => format!("1 {one}"),
        _ => format!("{many} {one}s"),
    };
    let mut lost = Vec::new();
    if !unsaved.files.is_empty() {
        let (files, names) = (unsaved.files.len(), few(&unsaved.files));
        lost.push(format!(
            "{} not committed ({names})",
            count(files, "change")
        ));
    }
    if unsaved.commits > 0 {
        lost.push(format!("{} on no branch", count(unsaved.commits, "commit")));
    }
    let mut words = match (lost.is_empty(), branch) {
        (true, Some(branch)) => format!("Its work is on the branch {branch}, which stays."),
        (true, None) => "There is no work in the copy that would be lost.".into(),
        (false, _) => format!(
            "This work would be lost: {}. To keep it, cancel and put it on a branch first.",
            lost.join(", and ")
        ),
    };
    if !unsaved.ignored.is_empty() {
        let names = few(&unsaved.ignored);
        words.push_str(&format!(" What Git ignores goes too: {names}."));
    }
    words
}

/// Ask for a line of text, with `text` to start from, and tell `done` what it
/// is once the user agrees to it with `ok`.
pub fn ask_text(
    title: &'static str,
    about: Option<SharedString>,
    ok: &'static str,
    text: String,
    done: impl Fn(String, &mut gpui_kit::App) + 'static,
    window: &mut Window,
    cx: &mut Context<App>,
) {
    let input = cx.new(|cx| InputState::new(window, cx).default_value(text));
    let first = Cell::new(true);
    let done = Rc::new(done);
    window.open_dialog(cx, move |dialog, window, cx| {
        if first.replace(false) {
            input.update(cx, |input, cx| {
                input.focus(window, cx);
                input.select_all(window, cx);
            });
        }
        let (done, typed) = (done.clone(), input.clone());
        dialog
            .title(title)
            .w(px(420.))
            .children(
                about
                    .clone()
                    .map(|about| theme::note(cx).pb_2().child(about)),
            )
            .child(Input::new(&input).aria_label("Name"))
            .footer(
                // Each as wide as its words, as when asking to delete.
                DialogFooter::new()
                    .child(div().flex_none().child(
                        DialogClose::new().trigger(|button| button.outline().label("Cancel")),
                    ))
                    .child(div().flex_none().child(
                        DialogAction::new().child(Button::new("agree").primary().label(ok)),
                    )),
            )
            .on_ok(move |_, _, cx| {
                let text = typed.read(cx).value().trim().to_owned();
                if text.is_empty() {
                    return false;
                }
                done(text, cx);
                true
            })
    });
}

impl App {
    /// Read which models there are to choose from.
    pub(crate) fn read_models(&mut self, cx: &mut Context<Self>) {
        self.models
            .update(cx, |models, cx| models.reload(false, cx));
    }

    /// The name of the model in use, if it is known not to see images.
    pub(crate) fn blind_model(&self, cx: &gpui_kit::App) -> Option<SharedString> {
        let (place, model) = self.selection(cx)?;
        self.models.read(cx).at(place).blind(model)
    }

    pub(crate) fn coordinator_issue(
        &self,
        place: Place,
        model: &str,
        saved: bool,
        cx: &gpui_kit::App,
    ) -> Option<&'static str> {
        let signed_in = self.can_use(place, Provider::for_model(model));
        self.models
            .read(cx)
            .at(place)
            .coordinator_issue(place, signed_in, model, saved)
    }

    pub(crate) fn coordinator_picker(
        &self,
        place: Place,
        model: &str,
        busy: bool,
        cx: &gpui_kit::App,
        choose: impl Fn(String, &mut gpui_kit::App) + Clone + 'static,
    ) -> AnyElement {
        let models = self.models.clone();
        let now = model.to_owned();
        let provider = Provider::for_model(model).name();
        let name = models.read(cx).at(place).name(model);
        let label = if model.is_empty() {
            "Choose a model".into()
        } else {
            format!("{provider} · {name}")
        };
        let available = ByProvider::new(|p| self.can_use(place, p));
        Button::new("coordinator-model")
            .ghost()
            .small()
            .text_color(cx.theme().muted_foreground)
            .accessibility_label(format!("Coordinator model: {label}"))
            .tooltip(format!("Project conversation: {label}"))
            .max_w(rems(18.))
            .label(label)
            .dropdown_caret(true)
            .disabled(busy)
            .dropdown_menu_with_anchor(Anchor::BottomLeft, move |menu, _, cx| {
                let listed = models.read(cx).at(place);
                let choose = choose.clone();
                model_items(
                    menu.label("For this project conversation"),
                    &models,
                    listed,
                    available.any(),
                    &now,
                    listed.offered(&available),
                    move |id, _, cx| choose(id, cx),
                )
            })
            .into_any_element()
    }

    pub(crate) fn conversation_picker(
        &self,
        run: &Listed,
        app: WeakEntity<Self>,
        cx: &gpui_kit::App,
    ) -> AnyElement {
        let id = run.id.clone();
        let pending = self.switching.get(&id);
        self.coordinator_picker(
            id.place,
            pending.unwrap_or(&run.model),
            // A queued message would still be read by the active turn's
            // model. Don't promise a switch until the next turn can start.
            pending.is_some() || run.status == Status::Running,
            cx,
            move |model, cx| {
                app.update(cx, |this, cx| {
                    this.choose_model(Some(id.clone()), model, cx)
                })
                .ok();
            },
        )
    }

    pub(crate) fn conversation_issue(
        &self,
        run: &Listed,
        cx: &gpui_kit::App,
    ) -> Option<&'static str> {
        if self.switching.contains_key(&run.id) {
            return Some("Switching models…");
        }
        self.coordinator_issue(run.id.place, &run.model, true, cx)
    }

    /// The model in use, and the others to choose from: for the run that is
    /// shown, or for new ones.
    pub(crate) fn render_model(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (place, now) = self.selection(cx)?;
        let run = self.shown_run(cx);
        if let Some(run) = run.filter(|run| run.coordinator) {
            return Some(self.conversation_picker(run, cx.weak_entity(), cx));
        }
        let now = now.to_owned();
        let about = match run.map(|run| run.status) {
            None => "For new runs",
            Some(Status::Running) => "For this run, after what it does now",
            Some(Status::Asking) => "For this run, once you answer",
            Some(_) => "For this run, from your next message",
        };
        let tooltip = match run {
            Some(_) => "The model this run uses",
            None => "The model new runs use",
        };
        let run = run.map(|run| run.id.clone());
        let models = self.models.clone();
        let name = models.read(cx).at(place).name(&now);
        let app = cx.entity().downgrade();
        let available = ByProvider::new(|p| self.can_use(place, p));
        let button = Button::new("model")
            .ghost()
            .small()
            .text_color(cx.theme().muted_foreground)
            .label(name.clone())
            .accessibility_label(format!("Model: {name}"))
            .dropdown_caret(true)
            .tooltip(tooltip)
            .dropdown_menu_with_anchor(Anchor::BottomRight, move |menu, _, cx| {
                let (app, run) = (app.clone(), run.clone());
                model_menu(
                    menu.label(about),
                    &models,
                    place,
                    &available,
                    &now,
                    cx,
                    move |id, _, cx| {
                        app.update(cx, |this, cx| this.choose_model(run.clone(), id, cx))
                            .ok();
                    },
                )
            });
        Some(div().flex_none().child(button).into_any_element())
    }

    /// Have the run, or new runs if there is none, use `model`. A run keeps
    /// its level of thinking if the model has it, and otherwise takes the
    /// model's own. For new runs the level chosen last stays chosen, for the
    /// models that have it.
    fn choose_model(&mut self, run: Option<RunId>, model: String, cx: &mut Context<Self>) {
        let runs = self.runs.clone();
        let listed = run
            .as_ref()
            .and_then(|run| self.list.iter().find(|listed| listed.id == *run));
        match run {
            Some(run) => {
                let now = listed.and_then(|listed| listed.effort.clone());
                let effort = self
                    .models
                    .read(cx)
                    .at(run.place)
                    .effort(&model, now.as_deref());
                let effort = effort.filter(|effort| Some(effort) != now.as_ref());
                if let Some(lead) = listed.filter(|listed| listed.coordinator) {
                    if lead.status == Status::Running
                        || self.switching.contains_key(&run)
                        || lead.model == model
                    {
                        return;
                    }
                    self.switch_coordinator(run, model, effort, cx);
                } else {
                    self.start(
                        async move { runs.set_model(&run, &model, effort.as_deref()).await },
                        cx,
                    );
                }
            }
            None => {
                let chosen = runs.service().defaults().map(|defaults| Defaults {
                    model: Some(model),
                    ..defaults
                });
                let saved = chosen.and_then(|chosen| runs.service().set_defaults(&chosen));
                if self.done(saved, cx).is_some() {
                    self.read_model();
                    self.read_limits(cx);
                }
            }
        }
    }

    fn switch_coordinator(
        &mut self,
        run: RunId,
        model: String,
        effort: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(issue) = self.coordinator_issue(run.place, &model, true, cx) {
            self.error = Some(issue.into());
            cx.notify();
            return;
        }
        // A list update can arrive on either side of the write response.
        // Only a matching listing confirms which model the composer can send to.
        self.switching.insert(run.clone(), model.clone());
        cx.notify();
        let runs = self.runs.clone();
        let (id, choice) = (run.clone(), model.clone());
        let set =
            tokio::spawn(async move { runs.set_model(&id, &choice, effort.as_deref()).await });
        cx.spawn(async move |this, cx| {
            if let Err(error) = set.await.map_err(anyhow::Error::from).flatten() {
                this.update(cx, |this, cx| {
                    if this.switching.get(&run) == Some(&model) {
                        this.switching.remove(&run);
                        this.error = Some(
                            format!("Couldn’t change the coordinator model. {error:#}").into(),
                        );
                        cx.notify();
                    }
                })
                .ok();
            }
        })
        .detach();
    }

    /// How hard the model thinks, and the other levels it has: for the run
    /// that is shown, or for new ones. Nothing for a model that has no
    /// levels to choose from.
    pub(crate) fn render_effort(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let run = self.shown_run(cx);
        if run.is_some_and(|r| self.switching.contains_key(&r.id)) {
            return None;
        }
        let (place, model) = self.selection(cx)?;
        let models = self.models.clone();
        let listed = models.read(cx).at(place);
        let wanted = run.map_or(&self.effort, |run| &run.effort);
        let now = listed.effort(model, wanted.as_deref());
        let choice = listed.choice(model);
        if choice.is_some_and(|choice| choice.levels.is_empty()) {
            return None;
        }
        // With no explicit effort, show only a default the provider lists.
        let shown = now.as_deref().or_else(|| choice?.usual_effort());
        let label = shown.map_or("Default".into(), level_name);
        let about = match run.map(|run| run.status) {
            None => "How hard new runs think",
            Some(Status::Running) => "How hard this run thinks, after what it does now",
            Some(Status::Asking) => "How hard this run thinks, once you answer",
            Some(_) => "How hard this run thinks, from your next message",
        };
        let model = model.to_owned();
        let run = run.map(|run| run.id.clone());
        let app = cx.entity().downgrade();
        let button = Button::new("effort")
            .ghost()
            .small()
            .text_color(cx.theme().muted_foreground)
            .label(label.clone())
            .accessibility_label(format!("Thinking: {label}"))
            .dropdown_caret(true)
            .tooltip("How hard the model thinks")
            .dropdown_menu_with_anchor(Anchor::BottomRight, move |menu, _, cx| {
                let (app, run) = (app.clone(), run.clone());
                let choice = models.read(cx).at(place).choice(&model);
                let menu = effort_menu(
                    menu.label(about),
                    choice,
                    now.as_deref(),
                    run.is_none(),
                    move |effort, _, cx| {
                        app.update(cx, |this, cx| this.choose_effort(run.clone(), effort, cx))
                            .ok();
                    },
                );
                if choice.is_some() {
                    return menu;
                }
                let models = models.clone();
                menu.item(
                    PopupMenuItem::new("Refresh models").on_click(move |_, _, cx| {
                        models.update(cx, |models, cx| models.reload(true, cx));
                    }),
                )
            });
        Some(div().flex_none().child(button).into_any_element())
    }

    /// Have the run, or new runs if there is none, think as hard as `effort`
    /// says.
    fn choose_effort(
        &mut self,
        run: Option<RunId>,
        effort: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let runs = self.runs.clone();
        match run {
            Some(run) => {
                if let Some(effort) = effort {
                    self.start(async move { runs.set_effort(&run, &effort).await }, cx);
                }
            }
            None => {
                let chosen = runs
                    .service()
                    .defaults()
                    .map(|defaults| Defaults { effort, ..defaults });
                let saved = chosen.and_then(|chosen| runs.service().set_defaults(&chosen));
                if self.done(saved, cx).is_some() {
                    self.read_model();
                }
            }
        }
    }

    /// Ask what the run should be called.
    pub(crate) fn ask_name(&mut self, run: RunId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(title) = self.title(&run) else {
            return;
        };
        let app = cx.entity().downgrade();
        let rename = move |name: String, cx: &mut gpui_kit::App| {
            let run = run.clone();
            app.update(cx, |this, cx| {
                let runs = this.runs.clone();
                this.start(async move { runs.rename(&run, &name).await }, cx);
            })
            .ok();
        };
        self.focus_again(window, cx);
        ask_text("Rename this run", None, "Rename", title, rename, window, cx);
    }

    /// Delete the run once the user confirms it.
    pub(crate) fn ask_delete(&mut self, run: RunId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(listed) = self.list.iter().find(|listed| listed.id == run) else {
            return;
        };
        // What the user is told, and whether that is that work may be lost. If
        // not, it is looked at again, as the run can have gone on since.
        let told = Rc::new(RefCell::new((what_goes(listed, None), false)));
        if listed.worktree.is_some() || (listed.id.place == Place::Here && listed.plain) {
            let (listed, told) = (listed.clone(), told.clone());
            let (service, id) = (self.runs.service().clone(), run.id.clone());
            let unsaved = tokio::spawn(async move { service.unsaved(&id).await });
            cx.spawn_in(window, async move |_, cx| {
                let unsaved = unsaved.await.map_err(anyhow::Error::from).flatten();
                let none = unsaved.as_ref().is_ok_and(Unsaved::is_empty);
                *told.borrow_mut() = (what_goes(&listed, Some(&unsaved)), !none);
                cx.update(|window, _| window.refresh()).ok();
            })
            .detach();
        }
        let app = cx.entity().downgrade();
        // Where the keys go again after the question.
        self.focus_again(window, cx);
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let (app, run, told) = (app.clone(), run.clone(), told.clone());
            let words = SharedString::from(told.borrow().0.clone());
            dialog
                .title("Delete this run?")
                .description(words)
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .on_ok(move |_, _, cx| {
                    let (run, knows) = (run.clone(), told.borrow().1);
                    app.update(cx, |this, cx| {
                        let runs = this.runs.clone();
                        this.start(async move { runs.delete(&run, knows).await }, cx);
                    })
                    .ok();
                    true
                })
        });
    }

    /// Say what moving `run` to the other place does, and do it if the user
    /// wants to.
    pub(crate) fn ask_move(&mut self, run: RunId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(listed) = self.list.iter().find(|listed| listed.id == run) else {
            return;
        };
        let mut words = match run.place {
            Place::Here => format!(
                "“{}” goes on in the cloud, with its conversation and its files: its commits, \
                 and what is not committed. What Git ignores, such as installed packages and \
                 builds, stays here, and so do files that may hold secrets, such as .env. It \
                 ends here once the cloud has it. {}",
                listed.title,
                match listed.worktree {
                    Some(_) => "Its copy stays until you delete the run.",
                    None => "Your folder stays as it is.",
                }
            ),
            Place::Cloud => format!(
                "“{}” goes on on this Mac, in a copy of your clone of its repository, with its \
                 conversation and its files: its commits, and what is not committed. What Git \
                 ignores and files that may hold secrets stay in the cloud. If its machine there \
                 stopped, it is started to pack the files, which can take a few minutes. It ends \
                 in the cloud once it is here.",
                listed.title
            ),
        };
        words.push_str(
            " Sign-ins and tokens do not move: each place has its own. Messages from before the \
             move cannot be undone after it.",
        );
        if !listed.commands.is_empty() {
            words.push_str(" The commands it left running stop.");
        }
        let (title, ok) = match run.place {
            Place::Here => ("Move this run to the cloud?", "Move to the cloud"),
            Place::Cloud => ("Move this run to this Mac?", "Move here"),
        };
        let words = SharedString::from(words);
        let app = cx.entity().downgrade();
        self.focus_again(window, cx);
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let (app, run) = (app.clone(), run.clone());
            dialog
                .title(title)
                .description(words.clone())
                .ok_text(ok)
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    app.update(cx, |this, cx| this.move_run(run.clone(), window, cx))
                        .ok();
                    true
                })
        });
    }

    fn move_run(&mut self, run: RunId, window: &mut Window, cx: &mut Context<Self>) {
        let runs = self.runs.clone();
        self.note = Some(match run.place {
            Place::Here => "Moving the run to the cloud…".into(),
            Place::Cloud => "Moving the run to this Mac…".into(),
        });
        cx.notify();
        let from = run.clone();
        let moved = tokio::spawn(async move {
            match run.place {
                Place::Here => runs.move_to_cloud(&run).await,
                Place::Cloud => runs.move_to_mac(&run).await,
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let moved = moved.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                this.note = None;
                if let Some(there) = this.done(moved, cx) {
                    this.follow(Some(from), there.clone());
                    this.show(Some(there), window, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn title(&self, run: &RunId) -> Option<String> {
        let listed = self.list.iter().find(|listed| listed.id == *run);
        listed.map(|listed| listed.title.clone())
    }

    /// The menu beside the name of the run that is shown.
    pub(crate) fn render_run_menu(&self, run: &Listed, cx: &mut Context<Self>) -> AnyElement {
        let fixed = run.plain || run.coordinator;
        let (app, run) = (cx.entity().downgrade(), run.id.clone());
        let button = Button::new("run-menu")
            .ghost()
            .small()
            .icon(theme::icon(IconName::Ellipsis, cx))
            .accessibility_label("Rename or delete this run")
            .tooltip("Rename or delete")
            .dropdown_menu(move |menu, _, _| run_menu(menu, &app, &run, fixed));
        div().flex_none().child(button).into_any_element()
    }
}

/// A level of thinking in the menu: its name, and what it is for.
fn level_item(level: &Level) -> PopupMenuItem {
    let name = SharedString::from(level_name(&level.effort));
    let about = SharedString::from(level.about.clone());
    let said = match about.is_empty() {
        true => name.clone(),
        false => format!("{name}. {about}").into(),
    };
    PopupMenuItem::element(move |_, cx| {
        h_flex()
            .w_full()
            .gap_4()
            .justify_between()
            .child(div().flex_none().child(name.clone()))
            .child(theme::note(cx).min_w_0().truncate().child(about.clone()))
    })
    .accessibility_label(said)
}

/// A model in the menu: its name, and what it is for.
fn model_item(choice: &ModelChoice) -> PopupMenuItem {
    let name = SharedString::from(choice.name.clone());
    let about = if choice.name != choice.id
        && (choice.about.is_empty() || Provider::for_model(&choice.id) != Provider::ChatGpt)
    {
        SharedString::from(choice.id.clone())
    } else {
        SharedString::from(choice.about.clone())
    };
    let said = match about.is_empty() {
        true => name.clone(),
        false => format!("{name}. {about}").into(),
    };
    PopupMenuItem::element(move |_, cx| {
        // On one line, so that all of them are seen at once.
        h_flex()
            .w_full()
            .gap_4()
            .justify_between()
            .child(div().flex_none().child(name.clone()))
            .child(theme::note(cx).min_w_0().truncate().child(about.clone()))
    })
    .accessibility_label(said)
}

#[cfg(test)]
mod tests {
    use runner_core::{ByProvider, Provider, claude};
    use service::{Unsaved, Worktree};

    use super::{Choice, Listed, Menu, ModelChoice, Place, RunId, Status, what_goes};

    #[test]
    fn coordinator_only_offers_signed_in_models_and_never_replaces_a_saved_choice() {
        let mut menu = Menu::default();
        for id in ["gpt-test", "claude-test", "copilot/gpt-test"] {
            menu.list.push(ModelChoice {
                id: id.into(),
                ..Default::default()
            });
        }
        let here = ByProvider::new(|p| p != Provider::Claude);
        let cloud = ByProvider::new(|p| p == Provider::Claude);
        let ids = |accounts: &ByProvider<bool>| {
            menu.offered(accounts)
                .map(|m| m.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&here), ["gpt-test", "copilot/gpt-test"]);
        assert_eq!(ids(&cloud), ["claude-test"]);
        assert!(ids(&ByProvider::default()).is_empty());
        assert!(
            menu.coordinator_issue(Place::Cloud, true, "claude-test", true)
                .is_none()
        );
        assert!(
            menu.coordinator_issue(Place::Here, false, "claude-test", true)
                .is_some()
        );
        assert!(
            menu.coordinator_issue(Place::Cloud, false, "gpt-test", false)
                .is_some()
        );
        assert!(
            menu.coordinator_issue(Place::Here, true, "custom", false)
                .is_none()
        );
        menu.list.remove(0);
        assert!(
            menu.coordinator_issue(Place::Here, true, "gpt-test", true)
                .is_some()
        );
        assert!(
            menu.coordinator_issue(Place::Here, true, "copilot/gpt-test", true)
                .is_none()
        );
        assert_eq!(menu.offered(&here).next().unwrap().id, "copilot/gpt-test");
    }

    #[test]
    fn copilot_alone_offers_its_default_before_the_list_arrives() {
        let accounts = ByProvider::new(|p| p == Provider::Copilot);
        let mut menu = Menu::default();
        menu.fallbacks(&accounts);
        assert!(menu.choice(Provider::Copilot.default_model()).is_some());
        assert!(menu.offered(&accounts).next().is_none());
        assert!(
            menu.coordinator_issue(Place::Here, true, Provider::Copilot.default_model(), true)
                .is_some()
        );
        assert!(!menu.has(Provider::ChatGpt));
        assert!(!menu.has(Provider::Claude));

        let count = menu.list.len();
        menu.fallbacks(&accounts);
        assert_eq!(menu.list.len(), count);
    }

    #[test]
    fn only_a_model_known_not_to_see_images_is_said_to_be_blind() {
        let mut models = Menu {
            list: claude::models(),
            ..Menu::default()
        };
        assert_eq!(models.blind("gpt-test"), None, "not known yet");
        models.list.push(ModelChoice {
            id: "gpt-test".into(),
            name: "Text only".into(),
            images: false,
            ..ModelChoice::default()
        });
        assert_eq!(models.blind("gpt-test").as_deref(), Some("Text only"));
        assert_eq!(models.blind(claude::DEFAULT_MODEL), None);
    }

    #[test]
    fn the_panel_names_the_model_and_level_in_text_and_aloud() {
        let mut choice = Choice {
            model: "kite-1".into(),
            effort: Some("xhigh".into()),
        };
        let mut models = Menu::default();
        let (name, level, _) = models.subagent(&choice);
        assert_eq!(name.as_ref(), "kite-1");
        assert_eq!(level, "Extra high");
        let long = "Little Kite with a name far too long to fit in the panel";
        models.list.push(ModelChoice {
            id: choice.model.clone(),
            name: long.into(),
            default_level: Some("low".into()),
            ..ModelChoice::default()
        });
        let (name, level, spoken) = models.subagent(&choice);
        assert_eq!(name.as_ref(), long);
        assert_eq!(level, "Extra high");
        assert_eq!(spoken, format!("Model: {long}, thinking: Extra high"));
        choice.effort = None;
        assert_eq!(models.subagent(&choice).1, "Default");
    }

    #[test]
    fn a_question_before_deleting_says_what_is_lost() {
        let mut run = Listed {
            id: RunId {
                place: Place::Here,
                id: "1".into(),
            },
            title: "Fix it".into(),
            source: "~/web".into(),
            plain: false,
            folder: Some("/code/web".into()),
            repository: None,
            coordinator: false,
            workspace: None,
            worktree: None,
            model: "gpt-test".into(),
            effort: None,
            status: Status::Done,
            asks: false,
            problem: None,
            commands: Vec::new(),
            subagent_names: Default::default(),
            unread: false,
            updated_at: 0,
        };
        let here = what_goes(&run, None);
        assert!(here.contains("“Fix it”"), "{here}");
        assert!(here.contains("files in ~/web stay"), "{here}");
        assert!(!here.contains("still at work"), "{here}");

        run.worktree = Some(Worktree {
            folder: "/code/web".into(),
            root: "/copies/1/web".into(),
            from: "main".into(),
            start: "0".repeat(40),
            changes: false,
            empty: Vec::new(),
            branch: Some("fix".into()),
        });
        let mut unsaved = Unsaved::default();
        let saved = what_goes(&run, Some(&Ok(unsaved.clone())));
        assert!(saved.contains("on the branch fix, which stays"), "{saved}");
        let changed = ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs"];
        unsaved.files = changed.map(String::from).into();
        unsaved.commits = 1;
        unsaved.ignored = vec!["target/".into()];
        let lost = what_goes(&run, Some(&Ok(unsaved)));
        for words in [
            "lost: 5 changes not committed (a.rs, b.rs, c.rs and 2 more), and 1 commit on no",
            "What Git ignores goes too: target/.",
            "Your own files stay",
        ] {
            assert!(lost.contains(words), "{lost}");
        }
        let unknown = what_goes(&run, Some(&Err(anyhow::anyhow!("no such repository"))));
        assert!(unknown.contains("Nobody can tell"), "{unknown}");
        assert!(unknown.contains("no such repository"), "{unknown}");

        run.worktree = None;
        run.commands = vec!["npm run dev".into()];
        let left = what_goes(&run, None);
        assert!(left.contains("commands it left running"), "{left}");

        run.folder = None;
        run.plain = true;
        let mut unsaved = Unsaved::default();
        let none = what_goes(&run, Some(&Ok(unsaved.clone())));
        assert!(none.contains("no files that would be lost"), "{none}");
        unsaved.files = vec!["note.txt".into(), "out/".into()];
        let lost = what_goes(&run, Some(&Ok(unsaved)));
        assert!(lost.contains("be lost: note.txt, out/."), "{lost}");
        assert!(lost.contains("Your own files stay"), "{lost}");

        run.id.place = Place::Cloud;
        assert!(what_goes(&run, None).contains("all files in its cloud folder"));
        run.plain = false;
        run.status = Status::Running;
        let cloud = what_goes(&run, None);
        assert!(cloud.contains("not pushed is lost"), "{cloud}");
        assert!(cloud.contains("still at work"), "{cloud}");
    }
}
