//! Project membership changes only on the user's say-so. The sidebar needs the
//! names and locations even when a project has no runs yet.

use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use api::automation::Target;
use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::*;
use runner_core::project::{Listing, MAX_WORKSPACES, Organize, Project, Workspace};
use service::McpServer;

use super::{Address, Main, Page, called, context, location, same, source, target, told};
use crate::runs::{Listed, Place};
use crate::{settings, theme};

pub(super) fn workspace(target: &Target) -> Workspace {
    match target {
        Target::Repository { repo, branch } => Workspace {
            location: repo.clone(),
            branch: branch.clone(),
        },
        Target::Folder { folder } | Target::Worktree { folder, .. } => Workspace {
            location: folder.clone(),
            branch: String::new(),
        },
        Target::Empty | Target::InProject { .. } | Target::Project { .. } => {
            unreachable!("no workspace without a folder or repository")
        }
    }
}

#[derive(Default)]
pub(crate) struct Catalog {
    here: Vec<Listing>,
    cloud: Vec<Listing>,
    folders: HashMap<PathBuf, usize>,
    repositories: HashMap<String, usize>,
    local_read: Option<Task<()>>,
    cloud_read: Option<Task<()>>,
}

impl Catalog {
    pub fn clear_cloud(&mut self) {
        self.cloud_read = None;
        self.cloud.clear();
        self.repositories.clear();
    }

    pub fn at(&self, place: Place) -> &[Listing] {
        match place {
            Place::Here => &self.here,
            Place::Cloud => &self.cloud,
        }
    }

    pub fn find(&self, place: Place, id: &str) -> Option<&Listing> {
        self.at(place).iter().find(|project| project.id == id)
    }

    /// The project `run` is in: the one it was started for, or else that of
    /// its folder or repository.
    pub fn for_run(&self, run: &Listed) -> Option<&Listing> {
        let place = run.id.place;
        if let Some(id) = &run.project {
            return self.find(place, id);
        }
        let at = match place {
            Place::Here => self.folders.get(run.folder.as_ref()?),
            Place::Cloud => {
                let (repo, _) = run.repository.as_ref()?;
                self.repositories.get(&api::repository(repo))
            }
        };
        self.at(place).get(*at?)
    }

    /// The conversation of the project `run` is in, if `list` has it.
    pub fn conversation_of<'a>(&self, run: &Listed, list: &'a [Listed]) -> Option<&'a Listed> {
        let project = &self.for_run(run)?.id;
        list.iter().find(|lead| {
            lead.coordinator
                && lead.id.place == run.id.place
                && self.for_run(lead).is_some_and(|own| own.id == *project)
        })
    }

    /// What a conversation speaks for, which is no folder in particular.
    pub fn conversation(&self, run: &Listed) -> Option<String> {
        let project = self.for_run(run).filter(|_| run.coordinator)?;
        let (name, n) = (project.title(), project.workspaces.len());
        Some(match (n, run.id.place) {
            (0 | 1, _) => name,
            (_, Place::Here) => format!("{name} · {n} folders"),
            (_, Place::Cloud) => format!("{name} · {n} repositories"),
        })
    }

    // Index on changes, not once per run every time the sidebar is drawn.
    pub(crate) fn replace(&mut self, place: Place, list: Vec<Listing>) {
        let members = list
            .iter()
            .enumerate()
            .flat_map(|(at, project)| project.workspaces.iter().map(move |w| (&w.location, at)));
        match place {
            Place::Here => {
                self.folders = members.map(|(path, at)| (path.into(), at)).collect();
                self.here = list;
            }
            Place::Cloud => {
                self.repositories = members
                    .map(|(url, at)| (api::repository(url), at))
                    .collect();
                self.cloud = list;
            }
        }
    }

    fn forget(&mut self, place: Place, id: &str) {
        let mut list = self.at(place).to_vec();
        list.retain(|project| project.id != id);
        self.replace(place, list);
    }
}

impl Main {
    fn remember_project(&mut self, place: Place, listing: Listing, cx: &mut Context<Self>) {
        let mut list = self.projects.at(place).to_vec();
        match list.iter_mut().find(|known| known.id == listing.id) {
            Some(known) if *known == listing => return,
            Some(known) => *known = listing,
            None => list.insert(0, listing),
        }
        self.projects.replace(place, list);
        self.read_again(place, cx);
    }

    /// The project is deleted, and with it what was half written for it.
    fn forget_project(&mut self, place: Place, id: &str, cx: &mut Context<Self>) {
        let key = self.project_key(place, id);
        self.projects.forget(place, id);
        self.read_again(place, cx);
        context::forget(&key, cx);
        self.schedule_drafts.remove(&key);
        if let Err(error) = self.project_models.forget(&key) {
            self.error = Some(format!("{error:#}").into());
        }
        if self.open_project(cx) == Some(key) {
            self.page = None;
        }
        cx.notify();
    }

    /// Restart an earlier read so it neither undoes an edit nor loses the
    /// other projects if it was the first list after launch.
    fn read_again(&mut self, place: Place, cx: &mut Context<Self>) {
        let pending = match place {
            Place::Here => self.projects.local_read.is_some(),
            Place::Cloud => self.projects.cloud_read.is_some(),
        };
        if pending {
            self.read_projects(cx);
        }
    }

    pub(crate) fn read_projects(&mut self, cx: &mut Context<Self>) {
        let service = self.runs.service().clone();
        let local = tokio::spawn(async move { service.projects().await });
        self.projects.local_read = Some(cx.spawn(async move |this, cx| {
            let result = local.await;
            this.update(cx, |this, cx| {
                this.projects.local_read = None;
                if let Ok(Ok(list)) = result {
                    this.projects.replace(Place::Here, list);
                    cx.notify();
                }
            })
            .ok();
        }));
        // Never let a slow or older server hold up the Mac sidebar.
        if let Some(client) = self.cloud.client() {
            let cloud = tokio::spawn(async move { client.projects().await });
            self.projects.cloud_read = Some(cx.spawn(async move |this, cx| {
                let result = cloud.await;
                this.update(cx, |this, cx| {
                    this.projects.cloud_read = None;
                    if let Ok(Ok(list)) = result {
                        this.projects.replace(Place::Cloud, list);
                        cx.notify();
                    }
                })
                .ok();
            }));
        }
    }

    pub(crate) fn new_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let first = Cell::new(true);
        let main = cx.weak_entity();
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Project name"));
        let name = input.clone();
        let server = self.cloud.server.clone();
        let create = cx.new(|cx| {
            cx.subscribe_in(
                &name,
                window,
                |this: &mut New, _, event, window, cx| match event {
                    InputEvent::PressEnter { .. } => this.create(window, cx),
                    InputEvent::Change => {
                        this.error = None;
                        cx.notify();
                    }
                    _ => {}
                },
            )
            .detach();
            New {
                main,
                name,
                server,
                place: Place::Here,
                busy: false,
                error: None,
            }
        });
        window.open_dialog(cx, move |dialog, window, cx| {
            if first.replace(false) {
                input.update(cx, |input, cx| input.focus(window, cx));
            }
            dialog
                .title("New project")
                .w(px(420.))
                .child(create.clone())
        });
    }
}

struct New {
    main: WeakEntity<Main>,
    name: Entity<InputState>,
    server: Option<String>,
    place: Place,
    busy: bool,
    error: Option<SharedString>,
}

impl New {
    fn create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.name.read(cx).value().trim().to_owned();
        if self.busy || name.is_empty() {
            return;
        }
        let Some(main) = self.main.upgrade() else {
            return;
        };
        let app = main.read(cx);
        let service = app.runs.service().clone();
        let place = self.place;
        let client = app
            .cloud
            .client()
            .filter(|_| app.cloud.server == self.server);
        let change = Organize::Create {
            name,
            workspace: None,
        };
        self.busy = true;
        self.error = None;
        cx.notify();
        let creating = tokio::spawn(async move {
            match place {
                Place::Here => service.organize_project(&change).await,
                Place::Cloud => {
                    let client =
                        client.ok_or_else(|| anyhow::anyhow!("Reconnect to your server first."))?;
                    told(client.organize_project(&change).await)
                }
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = creating.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(project) => {
                        window.close_dialog(cx);
                        let Some(listing) = project.listing() else {
                            return;
                        };
                        this.main
                            .update(cx, |app, cx| {
                                if place == Place::Here || app.cloud.server == this.server {
                                    app.remember_project(place, listing.clone(), cx);
                                    app.show_named_project(place, &listing, window, cx);
                                }
                            })
                            .ok();
                    }
                    Err(error) => this.error = Some(format!("{error:#}").into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

impl Render for New {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let name = Input::new(&self.name)
            .aria_label("Project name")
            .disabled(self.busy);
        let mut form = v_flex().gap_3().child(name);
        if self.server.is_some() {
            let tabs = TabBar::new("new-project-place")
                .segmented()
                .selected_index(usize::from(self.place == Place::Cloud))
                .children(["This Mac", "Cloud"].map(|name| {
                    Tab::new()
                        .label(name)
                        .aria_label(format!("New project: {name}"))
                        .disabled(self.busy)
                }))
                .on_click(cx.listener(|this, at: &usize, _, cx| {
                    this.place = if *at == 0 { Place::Here } else { Place::Cloud };
                    this.error = None;
                    cx.notify();
                }));
            form = form.child(h_flex().child(tabs));
        }
        let note = match (self.place, &self.server) {
            (Place::Cloud, Some(server)) => {
                format!("Save on {server}. You can add repositories next.")
            }
            _ => "Save on this Mac. You can add folders next.".into(),
        };
        let cancel = Button::new("cancel-project")
            .outline()
            .label("Cancel")
            .disabled(self.busy)
            .on_click(|_, window, cx| window.close_dialog(cx));
        let create = Button::new("create-project")
            .primary()
            .label("Create project")
            .loading(self.busy)
            .disabled(self.busy || self.name.read(cx).value().trim().is_empty())
            .on_click(cx.listener(|this, _, window, cx| this.create(window, cx)));
        form.child(theme::note(cx).child(note))
            .children(
                self.error
                    .clone()
                    .map(|error| theme::note(cx).text_color(cx.theme().danger).child(error)),
            )
            .child(h_flex().gap_2().justify_end().child(cancel).child(create))
    }
}

pub(super) struct Edit {
    name: Entity<InputState>,
    location: Entity<InputState>,
    branch: Entity<InputState>,
    /// Keep the typed path until the user confirms the selection.
    folders: Vec<Workspace>,
    folder_error: Option<SharedString>,
    add: FocusHandle,
    pub(super) removing: Option<Workspace>,
    /// The user's MCP servers, or why they couldn't be read.
    pub(super) servers: Result<Vec<McpServer>, SharedString>,
}

impl Edit {
    pub fn new(name: &str, place: Place, window: &mut Window, cx: &mut Context<Page>) -> Self {
        let mut field = |value: &str, hint: &'static str| {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(hint)
                    .default_value(value.to_owned())
            });
            cx.subscribe(&input, |page, field, event, cx| {
                if matches!(event, InputEvent::Change) {
                    page.error = None;
                    if field == page.workspaces.location {
                        page.workspaces.folder_error = None;
                    }
                    cx.notify();
                }
            })
            .detach();
            input
        };
        Self {
            name: field(name, "Project name"),
            location: field(
                "",
                if place == Place::Cloud {
                    "https://github.com/owner/repository"
                } else {
                    "Choose folders or enter a path"
                },
            ),
            branch: field("main", "Branch"),
            folders: Vec::new(),
            folder_error: None,
            add: cx.focus_handle().tab_stop(true),
            removing: None,
            servers: Ok(Vec::new()),
        }
    }
}

fn choose_folders(cx: &App) -> impl Future<Output = Result<Option<Vec<PathBuf>>>> + use<> {
    let chosen = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: true,
        prompt: Some("Choose".into()),
    });
    async move { chosen.await?.context("Couldn’t choose folders") }
}

/// None means the picker closed without replacing what the user had.
fn selection(paths: Option<Vec<PathBuf>>, current: &[Workspace]) -> Result<Option<Vec<Workspace>>> {
    let Some(paths) = paths.filter(|paths| !paths.is_empty()) else {
        return Ok(None);
    };
    let mut folders: Vec<Workspace> = Vec::new();
    for (at, path) in paths.into_iter().enumerate() {
        if current
            .iter()
            .chain(&folders)
            .any(|w| Path::new(&w.location) == path)
        {
            continue;
        }
        let location = path.into_os_string().into_string().map_err(|_| {
            anyhow::anyhow!("A folder name isn’t valid text. Choose other folders.")
        })?;
        let folder = Workspace {
            location,
            branch: String::new(),
        };
        // A single-line field must not turn a picked name into a different path.
        folder
            .check()
            .with_context(|| format!("Folder {}", at + 1))?;
        folders.push(folder);
        ensure!(
            current.len() + folders.len() <= MAX_WORKSPACES,
            "Choose fewer folders. A project can have up to {MAX_WORKSPACES} workspaces, and this one has {}.",
            current.len()
        );
    }
    ensure!(
        !folders.is_empty(),
        "The selected folders are already in this project."
    );
    Ok(Some(folders))
}

// A batch is local to this Mac, not part of the server protocol.
enum Change {
    Project(Organize),
    Folders { id: String, folders: Vec<Workspace> },
}

impl Page {
    /// Upgrade provisional folder keys once, taking the drafts along.
    pub(super) fn apply_listing(
        &mut self,
        project: &Project,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(listing) = project.listing() else {
            return;
        };
        // Servers predating workspace management only support run-based reads.
        if listing.workspaces.is_empty() && listing.name.is_empty() {
            return;
        }
        let place = self.store.place;
        self.store.address = Address::Project(listing.id.clone());
        if !listing.name.is_empty() && listing.name != self.name {
            self.name.clone_from(&listing.name);
            self.workspaces.name.update(cx, |field, cx| {
                field.set_value(self.name.clone(), window, cx)
            });
        }
        let targets: Vec<_> = listing
            .workspaces
            .iter()
            .map(|w| target(w, place))
            .collect();
        self.targets = targets;
        if let Some(schedules) = &self.schedules {
            schedules.update(cx, |page, cx| page.for_project(self.scope(), cx));
        }
        self.main
            .update(cx, |main, cx| {
                let key = main.project_key(place, &listing.id);
                if key != self.key {
                    context::rekey(&self.key, &key, cx);
                    if let Err(error) = main.project_models.rekey(&self.key, &key) {
                        main.error = Some(format!("{error:#}").into());
                    }
                    if let Some(page) = main.schedule_drafts.remove(&self.key) {
                        main.schedule_drafts.insert(key.clone(), page);
                    }
                    self.key = key;
                }
                main.remember_project(place, listing, cx);
                cx.notify();
            })
            .ok();
    }

    pub(super) fn organize(
        &mut self,
        change: Organize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.change_project(Change::Project(change), window, cx);
    }

    fn change_project(&mut self, change: Change, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.error = None;
        let adding = matches!(
            change,
            Change::Folders { .. } | Change::Project(Organize::Attach { .. })
        );
        let local_add = adding && !self.in_cloud();
        if local_add {
            self.workspaces.folder_error = None;
        }
        self.workspaces.removing = None;
        cx.notify();
        let (store, main) = (self.store.clone(), self.main.clone());
        let deleted = match &change {
            Change::Project(Organize::Delete { id }) => Some((store.place, id.clone())),
            _ => None,
        };
        let writing = tokio::spawn(async move {
            let result = match change {
                Change::Project(change) => store.organize(&change).await,
                Change::Folders { id, folders } => {
                    store.service.attach_folders(&id, &folders).await
                }
            };
            let refused = match result {
                Ok(project) => return (Some(project), None),
                Err(error) => error,
            };
            // It can be about what was changed elsewhere since.
            (store.read().await.ok(), Some(refused))
        });
        cx.spawn_in(window, async move |this, cx| {
            let written = writing.await;
            let (now, refused) = written.unwrap_or_else(|error| (None, Some(error.into())));
            if let (Some((place, id)), None) = (&deleted, &refused) {
                // It closes this page, which can't be in use meanwhile.
                main.update(cx, |main, cx| main.forget_project(*place, id, cx))
                    .ok();
                return;
            }
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                if let Some(project) = now {
                    this.apply_listing(&project, window, cx);
                    // Don't replace the editor's base version: the notes could
                    // have been edited on another device in the meantime.
                    if let Some(old) = &mut this.project {
                        old.id = project.id;
                        old.name = project.name;
                        old.workspaces = project.workspaces;
                        old.coordinator = project.coordinator;
                        old.archived = project.archived;
                        old.servers = project.servers;
                    }
                }
                if let Some(error) = refused {
                    if local_add {
                        this.workspaces.folder_error =
                            Some(format!("No folders were added. {error:#}").into());
                    } else {
                        this.error = Some(format!("{error:#}").into());
                    }
                } else if adding {
                    this.workspaces.folders.clear();
                    this.workspaces
                        .location
                        .update(cx, |field, cx| field.set_value("", window, cx));
                    this.workspaces
                        .branch
                        .update(cx, |field, cx| field.set_value("main", window, cx));
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chosen = choose_folders(cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = chosen.await;
            this.update_in(cx, |this, window, cx| {
                let Some(project) = &this.project else { return };
                let edit = &mut this.workspaces;
                match result.and_then(|paths| selection(paths, &project.workspaces)) {
                    Ok(None) => return,
                    Err(error) => edit.folder_error = Some(format!("{error:#}").into()),
                    Ok(Some(folders)) => {
                        edit.folder_error = None;
                        if let [folder] = folders.as_slice() {
                            edit.location.update(cx, |input, cx| {
                                input.set_value(folder.location.clone(), window, cx);
                            });
                        } else {
                            edit.folders = folders;
                            edit.add.focus(window, cx);
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Write a new run in one of the project's workspaces or, with
    /// [`Target::Empty`], one that has none of them but is in the project.
    pub(super) fn new_in(&self, target: &Target, window: &mut Window, cx: &mut Context<Self>) {
        let place = self.store.place;
        let id = self.project.as_ref().and_then(|p| p.id.clone());
        let id = id.filter(|_| *target == Target::Empty);
        let Workspace { location, branch } = match target {
            Target::Empty => Workspace::default(),
            target => workspace(target),
        };
        self.main
            .update(cx, |app, cx| {
                match place {
                    Place::Here => {
                        let folder = (!location.is_empty()).then(|| PathBuf::from(location));
                        app.start_in(folder, window, cx);
                    }
                    Place::Cloud => {
                        app.repository
                            .update(cx, |picker, cx| picker.use_project(location, branch, cx));
                        app.place = Place::Cloud;
                        app.new_run(window, cx);
                        app.read_limits(cx);
                    }
                }
                app.for_project = id.map(|id| (place, id));
            })
            .ok();
    }

    /// What a workspace of this project is.
    fn kind(&self) -> &'static str {
        match self.in_cloud() {
            true => "repository",
            false => "folder",
        }
    }

    pub(super) fn workspaces(&self, app: &Main, cx: &Context<Self>) -> Div {
        let Some(project) = &self.project else {
            return div();
        };
        let (title, about) = match self.in_cloud() {
            true => (
                "Repositories",
                "All branches share the brief, the decisions and the project conversation. New \
                 runs start from the branch named here.",
            ),
            false => (
                "Folders on this Mac",
                "They share the brief, the decisions and the project conversation. Runs it starts \
                 need a Git commit to copy. Each run keeps its own permissions.",
            ),
        };
        let rows = self.targets.iter().enumerate().map(|(at, member)| {
            // The conversation is the project's, wherever it began.
            let there = |run: &&Listed| {
                run.id.place == self.store.place
                    && !run.coordinator
                    && location(run).is_some_and(|t| same(member, &t))
            };
            let count = app.list.iter().filter(there).count();
            self.workspace_row(member, count, at, cx)
        });
        let list = (!self.targets.is_empty()).then(|| {
            settings::section(title, about, None, cx)
                .child(settings::rows(rows, cx))
                .children(project.id.as_ref().map(|_| self.no_workspace_row(cx)))
        });
        let parts = v_flex().gap(px(32.));
        // Only a project with a name can have more of them.
        match project.id.as_ref().filter(|_| !project.name.is_empty()) {
            Some(id) => parts
                .children(list)
                .child(self.add_workspace(id, cx))
                .child(self.project_name(project, cx))
                .child(self.slack(app, id, cx))
                .child(self.servers(project, cx))
                .child(self.put_away(app, project, cx)),
            None => parts.child(self.project_name(project, cx)).children(list),
        }
    }

    fn project_name(&self, project: &Project, cx: &Context<Self>) -> Div {
        let field = &self.workspaces.name;
        let name = field.read(cx).value().trim().to_owned();
        let first = project.name.is_empty();
        let same = !first && name == self.name;
        let change = match project.id.clone() {
            None => Organize::Create {
                name: name.clone(),
                workspace: self.targets.first().map(workspace),
            },
            Some(id) => Organize::Rename {
                id,
                name: name.clone(),
            },
        };
        let save = Button::new("rename-project")
            .outline()
            .label(if first { "Save name" } else { "Rename" })
            .disabled(self.busy || name.is_empty() || same)
            .on_click(
                cx.listener(move |this, _, window, cx| this.organize(change.clone(), window, cx)),
            );
        let about = match first {
            true => "Save a name to group more workspaces with these runs.",
            false => "",
        };
        let field = Input::new(field)
            .aria_label("Project name")
            .disabled(self.busy);
        settings::section("Project name", about, None, cx).child(
            h_flex()
                .gap(px(8.))
                .child(div().flex_1().min_w_0().child(field))
                .child(save),
        )
    }

    /// Some work is for the project but needs none of its files.
    fn no_workspace_row(&self, cx: &Context<Self>) -> Div {
        let words = if self.in_cloud() {
            "New run without a repository"
        } else {
            "New run without a folder"
        };
        h_flex().mx(px(-8.)).child(
            Button::new("run-without-workspace")
                .small()
                .ghost()
                .icon(theme::icon(IconName::Plus, cx))
                .text_color(cx.theme().muted_foreground)
                .label(words)
                .tooltip("It works in an empty folder and still reads the brief and decisions")
                .disabled(self.busy)
                .on_click(
                    cx.listener(|this, _, window, cx| this.new_in(&Target::Empty, window, cx)),
                ),
        )
    }

    fn workspace_row(&self, member: &Target, count: usize, at: usize, cx: &Context<Self>) -> Div {
        let name = called(member);
        let path = source(member);
        let workspace = workspace(member);
        let id = self.project.as_ref().and_then(|p| p.id.clone());
        let icon = match self.in_cloud() {
            true => Extra::FolderGit2,
            false => Extra::Folder,
        };
        let row = settings::row().child(settings::lane(theme::icon(icon, cx)));
        if let Some(id) = &id
            && self.workspaces.removing.as_ref() == Some(&workspace)
        {
            let about = match self.in_cloud() {
                true => "The repository itself stays as it is.",
                false => "Its files stay where they are.",
            };
            let change = Organize::Detach {
                id: id.clone(),
                workspace,
            };
            let keep = Button::new("keep-workspace")
                .small()
                .ghost()
                .label("Cancel")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.workspaces.removing = None;
                    cx.notify();
                }));
            let remove = Button::new("confirm-remove-workspace")
                .small()
                .danger()
                .label("Remove")
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.organize(change.clone(), window, cx)
                }));
            return row
                .child(settings::words(
                    format!("Remove {name} from this project?"),
                    about,
                    cx,
                ))
                .child(settings::buttons().child(keep).child(remove));
        }
        let path = crate::app::end_of(&path, 60);
        let place = match member {
            Target::Repository { branch, .. } => format!("{path}, from {branch}"),
            _ => path,
        };
        let words = settings::words(name.clone(), "", cx).child(
            theme::note(cx)
                .line_height(px(17.))
                .truncate()
                .child(place.clone()),
        );
        let runs = theme::note(cx).flex_none().child(match count {
            0 => "No runs".into(),
            1 => "1 run".into(),
            _ => format!("{count} runs"),
        });
        let target = member.clone();
        let new = Button::new(("run-in-workspace", at))
            .small()
            .outline()
            .label("New run")
            .accessibility_label(format!("New run in {name}"))
            .disabled(self.busy)
            .on_click(cx.listener(move |this, _, window, cx| this.new_in(&target, window, cx)));
        let remove = id.map(|_| {
            Button::new(("remove-workspace", at))
                .small()
                .ghost()
                .icon(theme::icon(IconName::Close, cx))
                .accessibility_label(format!("Remove {name} from the project"))
                .tooltip(match count {
                    0 => "Remove from the project. Nothing in it is deleted.",
                    _ => "It can be removed once it has no runs",
                })
                .disabled(self.busy || count != 0)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.workspaces.removing = Some(workspace.clone());
                    cx.notify();
                }))
        });
        row.child(words)
            .child(runs)
            .child(settings::buttons().child(new).children(remove))
    }

    fn add_workspace(&self, id: &str, cx: &Context<Self>) -> Div {
        let what = self.kind();
        let fields = &self.workspaces;
        let problem = fields.folder_error.clone().map(|error| {
            theme::problem(
                "folder-error",
                error,
                cx.listener(|this, _, _, cx| {
                    this.workspaces.folder_error = None;
                    cx.notify();
                }),
                cx,
            )
        });
        if !fields.folders.is_empty() {
            return self.selected_folders(id, cx).children(problem);
        }
        if self.targets.len() >= MAX_WORKSPACES {
            return theme::note(cx).children(problem).child(format!(
                "A project can have {MAX_WORKSPACES} workspaces, and this one has them all."
            ));
        }
        let cloud = self.in_cloud();
        let location = fields.location.read(cx).value().to_string();
        let branch = match cloud {
            true => fields.branch.read(cx).value().trim().to_owned(),
            false => String::new(),
        };
        let disabled = self.busy || location.is_empty() || cloud && branch.is_empty();
        let change = Organize::Attach {
            id: id.into(),
            workspace: Workspace { location, branch },
        };
        let add = Button::new("attach-workspace")
            .primary()
            .label(format!("Add {what}"))
            .disabled(disabled)
            .on_click(
                cx.listener(move |this, _, window, cx| this.organize(change.clone(), window, cx)),
            );
        let input = Input::new(&fields.location).disabled(self.busy);
        let row = h_flex().flex_wrap().items_end().gap(px(8.));
        let row = match cloud {
            true => {
                let branch = Input::new(&fields.branch)
                    .aria_label("Worker branch")
                    .disabled(self.busy);
                let input = input.aria_label("Repository address");
                let address = settings::field("Address").child(input);
                row.child(div().flex_1().min_w(px(200.)).child(address))
                    .child(
                        div()
                            .flex_none()
                            .w(px(120.))
                            .child(settings::field("Branch").child(branch)),
                    )
            }
            false => {
                let browse = Button::new("browse-workspace")
                    .ghost()
                    .small()
                    .icon(theme::icon(IconName::FolderOpen, cx))
                    .accessibility_label("Choose folders…")
                    .tooltip("Choose one or more folders…")
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, window, cx| this.browse(window, cx)));
                let input = input.aria_label("Folder path").suffix(browse);
                row.child(div().flex_1().min_w(px(200.)).child(input))
            }
        };
        settings::section(
            format!("Add a {what}"),
            format!(
                "Runs that are already in it join this project. A {what} with runs can’t be \
                 removed."
            ),
            None,
            cx,
        )
        .child(row.child(add))
        .children(problem)
    }

    fn selected_folders(&self, id: &str, cx: &Context<Self>) -> Div {
        let folders = &self.workspaces.folders;
        let rows = folders.iter().map(|folder| {
            let path = folder.location.clone();
            let remove = Button::new(format!("unselect-{path}"))
                .small()
                .ghost()
                .icon(theme::icon(IconName::Close, cx))
                .accessibility_label(format!("Remove {path} from the selection"))
                .tooltip("Remove from the selection")
                .disabled(self.busy)
                .on_click(cx.listener(move |this, _, window, cx| {
                    let edit = &mut this.workspaces;
                    edit.folders.retain(|w| w.location != path);
                    edit.folder_error = None;
                    if edit.folders.is_empty() {
                        edit.location
                            .update(cx, |input, cx| input.focus(window, cx));
                    }
                    cx.notify();
                }));
            settings::row()
                .child(settings::lane(theme::icon(Extra::Folder, cx)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .child(crate::app::short(Path::new(&folder.location))),
                )
                .child(remove)
        });
        let cancel = Button::new("cancel-folders")
            .outline()
            .label("Cancel")
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| {
                let edit = &mut this.workspaces;
                edit.folders.clear();
                edit.folder_error = None;
                edit.location
                    .update(cx, |input, cx| input.focus(window, cx));
                cx.notify();
            }));
        let id = id.to_owned();
        let add = Button::new("attach-workspace")
            .track_focus(&self.workspaces.add)
            .primary()
            .label(match folders.len() {
                1 => "Add folder".into(),
                n => format!("Add {n} folders"),
            })
            .disabled(self.busy)
            .on_click(cx.listener(move |this, _, window, cx| {
                let change = Change::Folders {
                    id: id.clone(),
                    folders: this.workspaces.folders.clone(),
                };
                this.change_project(change, window, cx);
            }));
        settings::section(
            "Add folders",
            "Existing runs in these folders join this project. Folders with runs can’t be removed.",
            None,
            cx,
        )
        .child(settings::rows(rows, cx))
        .child(h_flex().gap_2().justify_end().child(cancel).child(add))
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_WORKSPACES, Workspace, selection};

    fn folder(path: &str) -> Workspace {
        Workspace {
            location: path.into(),
            branch: String::new(),
        }
    }

    #[cfg(feature = "driver")]
    #[gpui_kit::test]
    async fn the_picker_accepts_several_directories_or_cancel(cx: &mut gpui_kit::TestAppContext) {
        let chosen = cx.update(|cx| super::choose_folders(cx));
        cx.simulate_path_prompt_response(|options| {
            assert!(options.multiple && options.directories && !options.files);
            Some(vec!["/web".into(), "/api".into()])
        });
        let picked = selection(chosen.await.unwrap(), &[]).unwrap().unwrap();
        assert_eq!(picked, [folder("/web"), folder("/api")]);

        let again = cx.update(|cx| super::choose_folders(cx));
        cx.simulate_path_prompt_response(|_| None);
        assert!(selection(again.await.unwrap(), &[]).unwrap().is_none());
    }

    #[test]
    fn cancelling_or_choosing_nothing_leaves_the_path_alone() {
        for cancelled in [None, Some(Vec::new())] {
            assert_eq!(selection(cancelled, &[]).unwrap(), None);
        }
    }

    #[test]
    fn the_selection_keeps_each_new_folder_once_in_picker_order() {
        let current = [folder("/old")];
        let paths = ["/z", "/old/", "/other/z", "/z/.", "/a b"];
        let picked = selection(Some(paths.map(Into::into).into()), &current)
            .unwrap()
            .unwrap();
        assert_eq!(picked, [folder("/z"), folder("/other/z"), folder("/a b")]);
        assert!(selection(Some(vec!["/old".into()]), &current).is_err());
        assert!(selection(Some(vec!["/web\napi".into()]), &current).is_err());
    }

    #[test]
    fn the_last_space_fits_one_new_folder_but_never_part_of_a_selection() {
        let current: Vec<_> = (1..MAX_WORKSPACES)
            .map(|n| folder(&format!("/{n}")))
            .collect();
        let one = selection(Some(vec!["/one".into()]), &current).unwrap();
        assert_eq!(one, Some(vec![folder("/one")]));
        let again = vec!["/1".into(), "/one".into(), "/one/".into()];
        assert_eq!(selection(Some(again), &current).unwrap(), one);
        let too_many = vec!["/one".into(), "/two".into()];
        let error = selection(Some(too_many), &current).unwrap_err();
        assert!(error.to_string().contains(&MAX_WORKSPACES.to_string()));
    }
}
