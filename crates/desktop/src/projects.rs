//! A project can start empty, or with an existing group of runs. Only starting
//! a run in a workspace changes the new-run default.

mod context;
mod manage;
mod models;
mod overview;
mod servers;
mod workspaces;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result};
use api::automation::Target;
use api::slack::{Connection as SlackConnection, Status as SlackStatus};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::InputEvent;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::project::{Listing, Notes, Organize, Project, Workspace};
use service::Service;
use tokio::task::JoinHandle;

use crate::app::App as Main;
use crate::runs::{Listed, Place, RunId};
use crate::{automations, settings, setup, theme};

use context::{Editor, Field};
pub(crate) use models::DraftModels;
pub(crate) use workspaces::Catalog;

const OVERVIEW: usize = 0;
const CONTEXT: usize = 1;
const AUTOMATIONS: usize = 2;
const WORKSPACES: usize = 3;

fn location(run: &Listed) -> Option<Target> {
    match run.id.place {
        Place::Here => Some(Target::Worktree {
            folder: run.folder.as_ref()?.to_str()?.to_owned(),
            branch: "HEAD".into(),
        }),
        Place::Cloud => {
            let (repo, branch) = run.repository.clone()?;
            Some(Target::Repository { repo, branch })
        }
    }
}

fn target(workspace: &Workspace, place: Place) -> Target {
    match place {
        Place::Here => Target::Worktree {
            folder: workspace.location.clone(),
            branch: "HEAD".into(),
        },
        Place::Cloud => Target::Repository {
            repo: workspace.location.clone(),
            branch: workspace.branch.clone(),
        },
    }
}

pub(crate) fn source(target: &Target) -> String {
    match target {
        Target::Repository { repo, .. } => {
            api::repository(repo).trim_start_matches("https://").into()
        }
        Target::Folder { folder } | Target::Worktree { folder, .. } => {
            crate::app::short(Path::new(folder))
        }
        Target::Empty | Target::InProject { .. } | Target::Project { .. } => String::new(),
    }
}

/// The same without where it is, which is how the user calls it.
fn called(target: &Target) -> String {
    let source = source(target);
    source.rsplit('/').next().unwrap_or(&source).to_owned()
}

/// An automation can work directly in the folder or in its own copy.
pub(crate) fn same(a: &Target, b: &Target) -> bool {
    match (a, b) {
        (Target::Repository { repo: a, .. }, Target::Repository { repo: b, .. }) => {
            api::repository(a) == api::repository(b)
        }
        (
            Target::Folder { folder: a } | Target::Worktree { folder: a, .. },
            Target::Folder { folder: b } | Target::Worktree { folder: b, .. },
        ) => Path::new(a) == Path::new(b),
        _ => a.project().is_some() && a.project() == b.project(),
    }
}

/// A folder that hasn't been saved as a project yet is opened through a run.
#[derive(Clone, PartialEq, Eq)]
enum Address {
    Run(String),
    Project(String),
}

#[derive(Clone)]
struct Store {
    place: Place,
    address: Address,
    service: Service,
    client: Option<api::Client>,
}

impl Store {
    fn server(&self) -> Result<&api::Client> {
        self.client
            .as_ref()
            .context("Connect to your server to open this project.")
    }

    async fn read(&self) -> Result<Project> {
        match (&self.address, self.place) {
            (Address::Run(id), Place::Here) => self.service.project(id).await,
            (Address::Run(id), Place::Cloud) => told(self.server()?.project(id).await),
            (Address::Project(id), Place::Here) => self.service.project_by_id(id).await,
            (Address::Project(id), Place::Cloud) => told(self.server()?.project_by_id(id).await),
        }
    }

    async fn write(&self, version: i64, notes: &Notes) -> Result<Project> {
        match (&self.address, self.place) {
            (Address::Run(id), Place::Here) => self.service.save_project(id, version, notes).await,
            (Address::Run(id), Place::Cloud) => {
                told(self.server()?.save_project(id, version, notes).await)
            }
            (Address::Project(id), Place::Here) => {
                self.service.save_project_by_id(id, version, notes).await
            }
            (Address::Project(id), Place::Cloud) => {
                told(self.server()?.save_project_by_id(id, version, notes).await)
            }
        }
    }

    async fn organize(&self, change: &Organize) -> Result<Project> {
        match self.place {
            Place::Here => self.service.organize_project(change).await,
            Place::Cloud => told(self.server()?.organize_project(change).await),
        }
    }

    async fn slack(&self, project: &str) -> Result<SlackStatus> {
        match self.place {
            Place::Here => Ok(self.service.slack(Some(project)).await?),
            Place::Cloud => Ok(self.server()?.slack(Some(project)).await?),
        }
    }

    async fn slack_connections(&self) -> Result<Option<Vec<SlackConnection>>> {
        match self.place {
            Place::Here => Ok(self.service.slack_connections().await?),
            Place::Cloud => match self.server()?.slack_connections().await {
                Err(error) if error.code == api::Code::NotFound => Ok(None),
                other => Ok(other.map(Some)?),
            },
        }
    }
}

fn told(result: Result<Project, api::Error>) -> Result<Project> {
    match result {
        Err(error) if error.code == api::Code::NotFound => anyhow::bail!(
            "Your server doesn’t know this project. The run may have been deleted, or the \
             server needs an update."
        ),
        other => Ok(other?),
    }
}

/// Cached Slack state for this project, read quietly in the background.
#[derive(Default)]
struct SlackInfo {
    /// `None` while the first read is still in flight.
    status: Option<SlackStatus>,
    /// All connections at this destination, used to offer moving an existing app.
    all: Option<Vec<SlackConnection>>,
    error: Option<SharedString>,
    reading: Option<Task<()>>,
}

pub(crate) struct Page {
    main: WeakEntity<Main>,
    store: Store,
    targets: Vec<Target>,
    name: String,
    workspaces: workspaces::Edit,
    /// What the user's unsaved edits are kept under.
    key: String,
    focus: FocusHandle,
    tab: usize,
    scroll: ScrollHandle,
    project: Option<Project>,
    editor: Option<Editor>,
    /// A reply to save as a decision, until there is an editor for it.
    reply: Option<(String, String)>,
    prompt: Field,
    /// A message that looked like it held a key, said once.
    warned: Option<String>,
    busy: bool,
    starting: bool,
    /// Why the project wasn't read or saved.
    error: Option<SharedString>,
    /// Why the conversation didn't start.
    refused: Option<SharedString>,
    /// What happened to the user's edits.
    notice: Option<SharedString>,
    saved: bool,
    discarding: bool,
    all_finished: bool,
    schedules: Option<Entity<automations::Page>>,
    // When the run changes, its last diff is no longer a reason to review it.
    changes: HashMap<String, (i64, Option<overview::Changes>)>,
    checking: Option<Task<()>>,
    slack: SlackInfo,
    _watching_slack: Task<()>,
}

struct Open {
    run: RunId,
    review: bool,
}
impl EventEmitter<Open> for Page {}

impl Main {
    pub(crate) fn open_project(&self, cx: &App) -> Option<String> {
        let (_, page) = self.page.as_ref()?;
        let page = page.clone().downcast::<Page>().ok()?;
        Some(page.read(cx).key.clone())
    }

    pub(crate) fn project_key(&self, place: Place, key: &str) -> String {
        match place {
            Place::Here => format!("here {key}"),
            Place::Cloud => format!("{} {key}", self.cloud.server.as_deref().unwrap_or("")),
        }
    }

    pub(crate) fn show_named_project(
        &mut self,
        place: Place,
        listing: &Listing,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.project_page(place, listing.clone(), None, window, cx);
    }

    pub(crate) fn show_project(
        &mut self,
        id: &RunId,
        reply: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(run) = self.list.iter().find(|run| run.id == *id) else {
            return;
        };
        let listing = match (self.projects.for_run(run), &run.project, location(run)) {
            (Some(listing), ..) => listing.clone(),
            // The projects aren't read yet.
            (None, Some(id), _) => Listing {
                id: id.clone(),
                ..Listing::default()
            },
            (None, None, Some(target)) => Listing {
                workspaces: vec![workspaces::workspace(&target)],
                ..Listing::default()
            },
            (None, None, None) => return,
        };
        self.project_page(id.place, listing, Some((id.id.clone(), reply)), window, cx);
    }

    fn project_page(
        &mut self,
        place: Place,
        listing: Listing,
        run: Option<(String, Option<String>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let targets: Vec<_> = listing
            .workspaces
            .iter()
            .map(|w| target(w, place))
            .collect();
        let first = targets.first().map(source).unwrap_or_default();
        let name = listing.title();
        let (address, key) = if listing.id.is_empty() {
            let Some((run, _)) = run.as_ref() else { return };
            (Address::Run(run.clone()), self.project_key(place, &first))
        } else {
            (
                Address::Project(listing.id.clone()),
                self.project_key(place, &listing.id),
            )
        };
        let reply = run.and_then(|(id, text)| text.map(|text| (id, text)));
        let store = Store {
            address,
            place,
            service: self.runs.service().clone(),
            client: self.cloud.client(),
        };
        self.read_models(cx);
        let main = cx.entity();
        let page = cx.new(|cx| {
            let focus = cx.focus_handle();
            focus.focus(window, cx);
            cx.observe(&main, |this: &mut Page, _, cx| {
                if this.tab == OVERVIEW {
                    this.check_changes(false, cx);
                }
                cx.notify();
            })
            .detach();
            let left = context::left(&key, cx).unwrap_or_default();
            let prompt = context::field(
                &left.prompt,
                "What should happen next in this project?",
                (2, 8),
                window,
                cx,
            );
            // Enter sends it, as in every run.
            prompt.update(cx, |input, cx| input.set_submit_on_enter(true, cx));
            cx.subscribe_in(
                &prompt,
                window,
                |this: &mut Page, _, event, window, cx| match event {
                    InputEvent::Change => {
                        this.refused = None;
                        this.warned = None;
                    }
                    InputEvent::PressEnter { shift: false, .. } => this.start(window, cx),
                    _ => {}
                },
            )
            .detach();
            let watching_slack = cx.spawn_in(window, async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(5)).await;
                    let alive = this.update_in(cx, |this, window, cx| {
                        this.read_slack(window, cx);
                    });
                    if alive.is_err() {
                        break;
                    }
                }
            });
            let mut page = Page {
                main: main.downgrade(),
                store,
                targets,
                workspaces: workspaces::Edit::new(&name, place, window, cx),
                name,
                key,
                focus,
                tab: if reply.is_some() { CONTEXT } else { OVERVIEW },
                scroll: ScrollHandle::new(),
                project: None,
                editor: None,
                reply,
                prompt,
                warned: None,
                busy: false,
                starting: false,
                error: None,
                refused: None,
                notice: None,
                saved: false,
                discarding: false,
                all_finished: false,
                schedules: None,
                changes: HashMap::new(),
                checking: None,
                slack: SlackInfo::default(),
                _watching_slack: watching_slack,
            };
            page.open(window, cx);
            page
        });
        cx.subscribe_in(&page, window, |this, _, open: &Open, window, cx| {
            this.show(Some(open.run.clone()), window, cx);
            if open.review {
                this.toggle_review(window, cx);
            }
        })
        .detach();
        self.show_page("Project", page.into(), cx);
    }
}

impl Page {
    pub(crate) fn in_cloud(&self) -> bool {
        self.store.place == Place::Cloud
    }

    /// By the project it was started for, or else its folder or repository.
    fn contains(&self, run: &Listed) -> bool {
        let member = match (&run.project, &self.store.address) {
            (Some(project), Address::Project(own)) => project == own,
            (Some(_), Address::Run(_)) => false,
            (None, _) => {
                location(run).is_some_and(|t| self.targets.iter().any(|member| same(&t, member)))
            }
        };
        member && run.id.place == self.store.place
    }

    /// What its automations can be for: its folders or repositories, and its
    /// conversation.
    fn scope(&self) -> Vec<Target> {
        let mut scope = self.targets.clone();
        if let Address::Project(project) = &self.store.address {
            let project = project.clone();
            scope.push(Target::Project { project });
        }
        scope
    }

    fn select(&mut self, tab: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab == tab {
            return;
        }
        self.tab = tab;
        self.workspaces.removing = None;
        self.discarding = false;
        self.scroll.set_offset(Point::default());
        self.focus.focus(window, cx);
        if tab == OVERVIEW {
            self.check_changes(false, cx);
        }
        if tab == WORKSPACES {
            self.read_servers();
            self.read_slack(window, cx);
        }
        if tab == AUTOMATIONS
            && self.schedules.is_none()
            && let Some(main) = self.main.upgrade()
        {
            let draft = main.read(cx).schedule_drafts.get(&self.key).cloned();
            let schedules = draft.unwrap_or_else(|| {
                cx.new(|cx| automations::Page::new(&main, self.store.place, window, cx))
            });
            schedules.update(cx, |page, cx| page.for_project(self.scope(), cx));
            cx.subscribe(&schedules, |_, _, run: &RunId, cx| {
                cx.emit(Open {
                    run: run.clone(),
                    review: false,
                })
            })
            .detach();
            // Keep only dirty forms alive when the user visits another page.
            cx.observe(&schedules, |this, page, cx| {
                let dirty = page.read(cx).unsaved(cx);
                this.main
                    .update(cx, |main, _| {
                        if dirty {
                            main.schedule_drafts.insert(this.key.clone(), page);
                        } else {
                            main.schedule_drafts.remove(&this.key);
                        }
                    })
                    .ok();
                cx.notify();
            })
            .detach();
            self.schedules = Some(schedules);
        }
        cx.notify();
    }

    /// Read the project, and put what the user left unsaved back into it.
    fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();
        let store = self.store.clone();
        let reading = tokio::spawn(async move { store.read().await });
        cx.spawn_in(window, async move |this, cx| {
            let result = reading.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(project) => this.opened(project, window, cx),
                    Err(error) => this.error = Some(format!("{error:#}").into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn opened(&mut self, project: Project, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_listing(&project, window, cx);
        let left = context::left(&self.key, cx);
        if let Some(draft) = &left
            && !draft.prompt.is_empty()
            && self.prompt.read(cx).value().is_empty()
        {
            self.prompt.update(cx, |field, cx| {
                field.set_value(draft.prompt.clone(), window, cx)
            });
        }
        let left = left.filter(|left| left.notes != left.base);
        let (notes, other) = match &left {
            Some(left) => context::merge(&left.base, &left.notes, &project.notes),
            None => (project.notes.clone(), None),
        };
        self.notice = left.filter(|_| notes != project.notes).map(|left| {
            if left.base == project.notes {
                "These are your edits from before. They aren’t saved yet.".into()
            } else {
                "These are your edits from before, with what was saved since. They aren’t \
                 saved yet."
                    .into()
            }
        });
        let mut editor = Editor::new(&notes, other, window, cx);
        if let Some((run, reply)) = self.reply.take() {
            let text = editor.decide(&reply, Some(run), None, window, cx);
            text.update(cx, |input, cx| input.focus(window, cx));
            self.notice = Some(
                "The reply is now a decision below. Cut it down to what was decided, then save."
                    .into(),
            );
        }
        self.editor = Some(editor);
        self.project = Some(project);
        self.touched(cx);
        if self.tab == OVERVIEW {
            self.check_changes(false, cx);
        }
        self.read_slack(window, cx);
    }

    /// Refresh the live Slack connection info for this project without blocking the page.
    pub(crate) fn read_slack(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project_id) = self.project.as_ref().and_then(|p| p.id.clone()) else {
            return;
        };
        if self.slack.reading.is_some() {
            return;
        }
        let store = self.store.clone();
        let work = tokio::spawn(async move {
            let status = store.slack(&project_id).await?;
            let all = store.slack_connections().await.ok().flatten();
            Ok::<_, anyhow::Error>((status, all))
        });
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = work.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                this.slack.reading = None;
                match result {
                    Ok((status, all)) => {
                        this.slack.status = Some(status);
                        this.slack.all = all;
                        this.slack.error = None;
                    }
                    Err(error) => {
                        this.slack.error = Some(format!("{error:#}").into());
                    }
                }
                cx.notify();
            })
            .ok();
        });
        self.slack.reading = Some(task);
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let (Some(project), Some(editor)) = (&self.project, &mut self.editor) else {
            return;
        };
        let mine = editor.notes(cx);
        if mine == project.notes {
            return;
        }
        let mine = context::dated(mine, &project.notes);
        if let Err(error) = mine.check() {
            editor.checked = true;
            self.error = Some(error.to_string().into());
            cx.notify();
            return;
        }
        let (version, base) = (project.version, project.notes.clone());
        self.busy = true;
        self.discarding = false;
        self.error = None;
        cx.notify();
        let store = self.store.clone();
        let notes = mine.clone();
        let writing = tokio::spawn(async move {
            let error = match store.write(version, &notes).await {
                // An older server keeps it without the days and names.
                Ok(project) => return Ok((project, true)),
                Err(error) => error,
            };
            // Someone else saved first, or the answer to this save was lost.
            match store.read().await {
                Ok(project) if project.version != version => {
                    let saved = project.notes == notes;
                    Ok((project, saved))
                }
                _ => Err(error),
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = writing.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok((project, true)) => {
                        this.apply_listing(&project, window, cx);
                        if let Some(editor) = &mut this.editor {
                            editor.settle(&project.notes, window, cx);
                        }
                        this.notice = (project.notes.labels != mine.labels).then(|| {
                            "Your server left out the names of your references, as it is older \
                             than this app. Update it, then add them again."
                                .into()
                        });
                        this.project = Some(project);
                        this.saved = true;
                        this.touched(cx);
                    }
                    Ok((project, false)) => {
                        this.apply_listing(&project, window, cx);
                        let (notes, other) = context::merge(&base, &mine, &project.notes);
                        this.editor = Some(Editor::new(&notes, other, window, cx));
                        this.project = Some(project);
                        this.notice = Some(
                            "This project was changed elsewhere while you were writing. Your \
                             edits and the other ones are both below. Check them, then save."
                                .into(),
                        );
                        this.scroll.set_offset(Point::default());
                        this.touched(cx);
                    }
                    Err(error) => this.error = Some(format!("{error:#}").into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn discard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project) = self.project.as_ref().filter(|_| !self.busy) else {
            return;
        };
        let notes = project.notes.clone();
        self.editor = Some(Editor::new(&notes, None, window, cx));
        self.discarding = false;
        self.notice = None;
        self.focus.focus(window, cx);
        self.touched(cx);
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.prompt.read(cx).value().trim().to_owned();
        if self.busy || self.project.is_none() || text.is_empty() {
            return;
        }
        let Some(main) = self.main.upgrade() else {
            return;
        };
        let app = main.read(cx);
        let (model, issue) = self.first_model(app, cx);
        if issue.is_some() {
            cx.notify();
            return;
        }
        // Once, before it goes to the model; sending it again sends it.
        if setup::holds_secret(&text) && self.warned.as_ref() != Some(&text) {
            self.refused = Some(setup::SECRET_IN_MESSAGE.into());
            self.warned = Some(text);
            cx.notify();
            return;
        }
        let creating = match self.create(app, model, text) {
            Ok(creating) => creating,
            Err(error) => {
                self.refused = Some(format!("{error:#}").into());
                cx.notify();
                return;
            }
        };
        let place = self.store.place;
        self.busy = true;
        self.starting = true;
        self.refused = None;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = creating.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                this.starting = false;
                match result {
                    Ok(id) => {
                        this.forget_model(cx);
                        this.prompt
                            .update(cx, |input, cx| input.set_value("", window, cx));
                        this.touched(cx);
                        cx.emit(Open {
                            run: RunId { place, id },
                            review: false,
                        });
                    }
                    Err(error) => this.refused = Some(format!("{error:#}").into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn create(&self, app: &Main, model: &str, text: String) -> Result<JoinHandle<Result<String>>> {
        let project = match &self.store.address {
            Address::Project(id) => Some(id.clone()),
            Address::Run(_) => None,
        };
        let first = self.targets.first().map(workspaces::workspace);
        match self.store.place {
            Place::Here => {
                let (runs, model) = (app.runs.clone(), model.to_owned());
                let folder = first.map(|first| PathBuf::from(first.location));
                Ok(tokio::spawn(async move {
                    runs.coordinate_here(project.as_deref(), folder.as_deref(), &model, &text)
                        .await
                }))
            }
            Place::Cloud => {
                let client = self.store.server()?.clone();
                let first = first.unwrap_or_default();
                let (repo, branch) = (&first.location, &first.branch);
                let new = app
                    .runs
                    .cloud_request(repo, branch, text.into(), Some(model))?;
                Ok(tokio::spawn(async move {
                    let run = match project {
                        Some(id) => client.create_project_coordinator(&id, &new).await?,
                        None => client.create_coordinator(&new).await?,
                    };
                    Ok(run.id)
                }))
            }
        }
    }

    /// What the project works on, in a few words.
    fn about(&self) -> String {
        let (place, more) = match self.in_cloud() {
            true => ("in the cloud", "repositories"),
            false => ("on this Mac", "folders"),
        };
        let about = match self.targets.as_slice() {
            [] => format!("No {more} yet"),
            [one] if self.in_cloud() => format!("{}, {place}", source(one)),
            [one] => source(one),
            [one, other] => format!("{} and {} {place}", called(one), called(other)),
            [one, rest @ ..] => {
                format!("{} and {} other {more} {place}", called(one), rest.len())
            }
        };
        match self.project.as_ref().is_some_and(|p| p.archived) {
            true => format!("Archived · {about}"),
            false => about,
        }
    }

    /// Starts a run: at once if there is only one workspace, and else in the
    /// one that is chosen from a menu.
    fn new_run(&self, cx: &Context<Self>) -> AnyElement {
        let new = Button::new("project-new-run")
            .small()
            .outline()
            .icon(theme::icon(IconName::Plus, cx))
            .label("New run")
            .accessibility_label(format!("Start a run in {}", self.name))
            .disabled(self.project.is_none());
        match self.targets.as_slice() {
            [] | [_] => new
                .on_click(cx.listener(|this, _, window, cx| {
                    let only = this.targets.first().cloned().unwrap_or(Target::Empty);
                    this.new_in(&only, window, cx);
                }))
                .into_any_element(),
            many => {
                let (page, many) = (cx.weak_entity(), many.to_vec());
                new.dropdown_caret(true)
                    .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
                        for target in &many {
                            let (page, target) = (page.clone(), target.clone());
                            let item = PopupMenuItem::new(called(&target));
                            menu = menu.item(item.on_click(move |_, window, cx| {
                                page.update(cx, |page, cx| page.new_in(&target, window, cx))
                                    .ok();
                            }));
                        }
                        menu
                    })
                    .into_any_element()
            }
        }
    }

    fn tabs(&self, app: &Main, cx: &Context<Self>) -> TabBar {
        let theme = cx.theme();
        let waiting = self.waiting(app);
        let dirty = self.dirty(cx);
        let drafting = app.schedule_drafts.contains_key(&self.key);
        // What a page holds is also said where that page can't be seen.
        let tabs = [
            (
                "Overview",
                (waiting > 0 && self.tab != OVERVIEW).then_some(theme.warning),
                match waiting {
                    0 => String::new(),
                    1 => ", 1 run needs you".into(),
                    _ => format!(", {waiting} runs need you"),
                },
            ),
            (
                "Context",
                dirty.then_some(theme.foreground),
                if dirty { ", unsaved changes" } else { "" }.into(),
            ),
            (
                "Automations",
                drafting.then_some(theme.foreground),
                if drafting { ", unsaved changes" } else { "" }.into(),
            ),
            ("Workspaces", None, String::new()),
        ];
        TabBar::new("project-tabs")
            .underline()
            .selected_index(self.tab)
            .children(tabs.map(|(name, mark, spoken)| {
                Tab::new()
                    .label(name)
                    .aria_label(format!("Project: {name}{spoken}"))
                    .disabled(self.project.is_none())
                    // It stands in the room before the next name, and the tab
                    // is no wider with it, so that none of them moves.
                    .when_some(mark, |tab, color| {
                        tab.mr(px(-9.75)).suffix(theme::dot(color))
                    })
            }))
            .on_click(cx.listener(|this, at: &usize, window, cx| this.select(*at, window, cx)))
    }

    fn slack_badge(&self, cx: &Context<Self>) -> Option<Button> {
        let id = self.project.as_ref()?.id.clone()?;
        if self.project.as_ref().is_some_and(|p| p.name.is_empty()) {
            return None;
        }
        let status = self.slack.status.as_ref()?;
        let place = self.store.place;
        let archived = self.project.as_ref().is_some_and(|p| p.archived);
        let theme = cx.theme();
        match &status.config {
            Some(config) => {
                let (dot, state) = if archived {
                    (theme.muted_foreground, "Paused")
                } else if status.needs_tokens {
                    (theme.warning, "Needs tokens")
                } else if status.connected {
                    (theme.success, "Connected")
                } else {
                    (theme.muted_foreground, "Connecting…")
                };
                let ws = if status.workspace.is_empty() {
                    config.team.as_str()
                } else {
                    status.workspace.as_str()
                };
                let label: SharedString = if ws.is_empty() {
                    "Slack".into()
                } else {
                    format!("Slack · {ws}").into()
                };
                let tip: SharedString = format!("Project Slack ({state}) — click to manage").into();
                Some(
                    Button::new("project-header-slack")
                        .small()
                        .ghost()
                        .text_color(theme.muted_foreground)
                        .child(h_flex().gap(px(6.)).child(theme::dot(dot)).child(label))
                        .accessibility_label(format!(
                            "Slack: {state}. Manage Slack for {}",
                            self.name
                        ))
                        .tooltip(tip)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let action = crate::slack::OpenSlack::Show(place, id.clone());
                            this.main
                                .update(cx, |main, cx| main.slack_settings(action, window, cx))
                                .ok();
                        })),
                )
            }
            None => Some(
                Button::new("project-header-slack")
                    .small()
                    .ghost()
                    .text_color(theme.muted_foreground)
                    .icon(theme::icon(gpui_kit::assets::IconName::Plug, cx))
                    .label("Add Slack")
                    .accessibility_label(format!("Connect Slack for {}", self.name))
                    .tooltip("Connect a dedicated Slack app for this project")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let action = crate::slack::OpenSlack::Connect(place, id.clone());
                        this.main
                            .update(cx, |main, cx| main.slack_settings(action, window, cx))
                            .ok();
                    })),
            ),
        }
    }

    fn heading(&self, app: &Main, cx: &Context<Self>) -> Div {
        let about = div()
            .truncate()
            .text_sm()
            .line_height(px(20.))
            .text_color(cx.theme().muted_foreground)
            .child(self.about());
        let actions = h_flex()
            .flex_none()
            .gap(px(6.))
            .children(self.slack_badge(cx))
            .child(self.new_run(cx))
            .into_any_element();
        let title = settings::title(self.name.clone(), "", Some(actions), cx).child(about);
        v_flex()
            .flex_none()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                settings::column()
                    .gap(px(10.))
                    .child(title)
                    // The line under them is that of the heading.
                    .child(h_flex().mb(px(-1.)).child(self.tabs(app, cx))),
            )
    }

    /// What went wrong, where the user was when it did.
    fn problem(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let error = self.error.clone()?;
        Some(theme::problem(
            "project-error",
            error,
            cx.listener(|this, _, _, cx| {
                this.error = None;
                cx.notify();
            }),
            cx,
        ))
    }

    /// The project before it is read, or why it wasn't.
    fn unread(&self, cx: &Context<Self>) -> Div {
        let Some(error) = self.error.clone() else {
            return v_flex().child(theme::note(cx).child("Opening the project…"));
        };
        v_flex()
            .gap(px(12.))
            .child(theme::notice(
                Icon::new(IconName::CircleAlert),
                cx.theme().danger,
                error,
                cx,
            ))
            .child(
                h_flex().child(
                    Button::new("retry-project")
                        .small()
                        .outline()
                        .label("Try again")
                        .on_click(cx.listener(|this, _, window, cx| this.open(window, cx))),
                ),
            )
    }
}

impl Render for Page {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(main) = self.main.upgrade() else {
            return div();
        };
        let app = main.read(cx);
        let editing = self.tab == CONTEXT && self.editor.is_some();
        let body = match (self.tab, &self.schedules) {
            (AUTOMATIONS, Some(schedules)) => div()
                .size_full()
                .child(schedules.clone())
                .into_any_element(),
            _ => {
                let parts = settings::column()
                    .pt(px(24.))
                    .pb(px(40.))
                    .gap(px(28.))
                    .when(self.project.is_none(), |parts| parts.child(self.unread(cx)))
                    .when(self.project.is_some() && !editing, |parts| {
                        parts.children(self.problem(cx))
                    })
                    .child(match self.tab {
                        _ if self.project.is_none() => div(),
                        CONTEXT => self.context(app, cx),
                        WORKSPACES => self.workspaces(app, cx),
                        _ => self.overview(app, cx),
                    });
                settings::scroll("project-content", &self.scroll, parts).into_any_element()
            }
        };
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let keys = &event.keystroke;
                if this.tab == CONTEXT && keys.modifiers.secondary(cx) && keys.key == "s" {
                    cx.stop_propagation();
                    this.save(window, cx);
                }
            }))
            .child(self.heading(app, cx))
            .child(div().min_h_0().flex_1().child(body))
            .when(editing, |page| {
                let bar = v_flex()
                    .gap(px(8.))
                    .children(self.problem(cx))
                    .child(self.save_bar(cx));
                page.child(settings::footer(bar, cx))
            })
    }
}

#[cfg(test)]
mod tests {
    use api::automation::Target;

    use super::same;

    #[test]
    fn copies_and_branches_belong_to_the_same_workspace() {
        let folder = |folder: &str| Target::Folder {
            folder: folder.into(),
        };
        let copy = |folder: &str| Target::Worktree {
            folder: folder.into(),
            branch: "HEAD".into(),
        };
        let repo = |repo: &str, branch: &str| Target::Repository {
            repo: repo.into(),
            branch: branch.into(),
        };
        let site = "https://github.com/you/site";
        assert!(same(&folder("/code/site"), &copy("/code/site/")));
        assert!(!same(&folder("/code/site"), &copy("/old/site")));
        assert!(same(&repo(site, "main"), &repo(site, "next")));
        assert!(!same(
            &repo(site, "main"),
            &repo("https://github.com/me/site", "main")
        ));
        assert!(!same(&folder(site), &repo(site, "main")));
    }
}
