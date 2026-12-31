//! Project membership changes only on the user's say-so. The sidebar needs the
//! names and locations even when a project has no runs yet.

use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;

use api::automation::Target;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _, WindowExt as _,
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::project::{Listing, MAX_WORKSPACES, Organize, Project, Workspace};

use super::{Address, Main, Page, WORKSPACES, context, location, same, source, target, told};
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
        Target::Empty => unreachable!("no workspace without a folder or repository"),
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

    pub fn for_run(&self, run: &Listed) -> Option<&Listing> {
        match run.id.place {
            Place::Here => self.here.get(*self.folders.get(run.folder.as_ref()?)?),
            Place::Cloud => {
                let (repo, _) = run.repository.as_ref()?;
                self.cloud
                    .get(*self.repositories.get(&api::repository(repo))?)
            }
        }
    }

    /// The coordinator's first folder is just where it was started. It
    /// speaks for the whole project, not that folder alone.
    pub fn conversation(&self, run: &Listed) -> Option<String> {
        if !run.coordinator {
            return None;
        }
        let project = self.for_run(run)?;
        let n = project.workspaces.len();
        match (n, run.id.place) {
            (0 | 1, _) if project.name.is_empty() => None,
            (0 | 1, _) => Some(project.name.clone()),
            (_, Place::Here) => Some(format!("{} · {n} folders", project.name)),
            (_, Place::Cloud) => Some(format!("{} · {n} repositories", project.name)),
        }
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
}

impl Main {
    fn remember_project(&mut self, place: Place, listing: Listing, cx: &mut Context<Self>) {
        let (list, pending) = match place {
            Place::Here => (&mut self.projects.here, self.projects.local_read.is_some()),
            Place::Cloud => (&mut self.projects.cloud, self.projects.cloud_read.is_some()),
        };
        if let Some(old) = list.iter_mut().find(|p| p.id == listing.id) {
            if old == &listing {
                return;
            }
            *old = listing;
        } else {
            list.insert(0, listing);
        }
        let list = std::mem::take(list);
        self.projects.replace(place, list);
        // Restart an earlier read so it neither undoes this edit nor loses
        // the other projects if it was the first list after launch.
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
    pub(super) removing: Option<Workspace>,
}

impl Edit {
    pub fn new(name: &str, place: Place, window: &mut Window, cx: &mut Context<Page>) -> Self {
        let mut field = |value: &str, hint: &'static str| {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(hint)
                    .default_value(value.to_owned())
            });
            cx.subscribe(&input, |page, _, event, cx| {
                if matches!(event, InputEvent::Change) {
                    page.error = None;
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
                    "Choose a folder or enter its path"
                },
            ),
            branch: field("main", "Branch"),
            removing: None,
        }
    }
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
        if self.targets != targets {
            self.targets = targets;
            if let Some(schedules) = &self.schedules {
                schedules.update(cx, |page, cx| page.for_project(self.targets.clone(), cx));
            }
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

    fn organize(&mut self, change: Organize, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.error = None;
        self.workspaces.removing = None;
        cx.notify();
        let store = self.store.clone();
        let adding = matches!(change, Organize::Attach { .. });
        let writing = tokio::spawn(async move { store.organize(&change).await });
        cx.spawn_in(window, async move |this, cx| {
            let result = writing.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(project) => {
                        this.apply_listing(&project, window, cx);
                        // Don't replace the editor's base version: the notes could
                        // have been edited on another device in the meantime.
                        if let Some(old) = &mut this.project {
                            old.id = project.id;
                            old.name = project.name;
                            old.workspaces = project.workspaces;
                            old.coordinator = project.coordinator;
                        }
                        if adding {
                            this.workspaces
                                .location
                                .update(cx, |field, cx| field.set_value("", window, cx));
                            this.workspaces
                                .branch
                                .update(cx, |field, cx| field.set_value("main", window, cx));
                        }
                    }
                    Err(error) => this.error = Some(format!("{error:#}").into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose Folder".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = chosen.await
                && let Some(path) = paths.first()
            {
                this.update_in(cx, |this, window, cx| {
                    this.workspaces.location.update(cx, |input, cx| {
                        input.set_value(path.to_string_lossy().into_owned(), window, cx);
                    });
                })
                .ok();
            }
        })
        .detach();
    }

    pub(super) fn new_in(&self, target: &Target, window: &mut Window, cx: &mut Context<Self>) {
        self.main
            .update(cx, |app, cx| match target {
                Target::Worktree { folder, .. } | Target::Folder { folder } => {
                    app.start_in(Some(PathBuf::from(folder)), window, cx);
                }
                Target::Repository { repo, branch } => {
                    app.repository.update(cx, |picker, cx| {
                        picker.use_project(repo.clone(), branch.clone(), cx)
                    });
                    app.place = Place::Cloud;
                    app.new_run(window, cx);
                    app.read_limits(cx);
                }
                Target::Empty => {}
            })
            .ok();
    }

    pub(super) fn no_workspaces(&self, cx: &Context<Self>) -> Div {
        let (what, button) = if self.in_cloud() {
            ("repository", "Add repository")
        } else {
            ("folder", "Add folder")
        };
        let add = Button::new("first-workspace")
            .primary()
            .small()
            .label(button)
            .on_click(cx.listener(|this, _, window, cx| this.select(WORKSPACES, window, cx)));
        let note = format!(
            "You can write the brief in Context now. Add a {what} to start a conversation, runs or automations."
        );
        v_flex()
            .gap_2()
            .child(
                div()
                    .font_semibold()
                    .text_sm()
                    .child(format!("Add the first {what}")),
            )
            .child(theme::note(cx).child(note))
            .child(h_flex().child(add))
    }

    pub(super) fn workspaces(&self, app: &Main, cx: &Context<Self>) -> Div {
        let Some(project) = &self.project else {
            return div();
        };
        let input = &self.workspaces;
        let name = input.name.read(cx).value().trim().to_owned();
        let changed = name != self.name || project.name.is_empty();
        let needs_name = project.name.is_empty();
        let name_action = match project.id.clone() {
            None => Organize::Create {
                name: name.clone(),
                workspace: self.targets.first().map(workspace),
            },
            Some(id) => Organize::Rename {
                id,
                name: name.clone(),
            },
        };
        let mut body = v_flex().gap_5().child(
            v_flex()
                .gap_1p5()
                .child(div().text_sm().font_semibold().child("Project name"))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            div().min_w_0().flex_1().child(
                                Input::new(&input.name)
                                    .aria_label("Project name")
                                    .disabled(self.busy),
                            ),
                        )
                        .child(
                            Button::new("rename-project")
                                .small()
                                .outline()
                                .label(if needs_name { "Save name" } else { "Rename" })
                                .disabled(self.busy || name.is_empty() || !changed)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.organize(name_action.clone(), window, cx)
                                })),
                        ),
                )
                .when(needs_name, |row| {
                    row.child(
                        theme::note(cx)
                            .child("Save a name to group more workspaces with these runs."),
                    )
                }),
        );
        let cloud = self.in_cloud();
        let title = if cloud {
            "Repositories"
        } else {
            "Folders on this Mac"
        };
        let note = if cloud {
            "All branches share the brief, decisions and project conversation. Choose the branch new workers start from."
        } else {
            "Folders share the brief, decisions and project conversation. Each run keeps its own permissions. New workers need a Git commit to copy."
        };
        let mut rows = v_flex()
            .gap_1()
            .child(div().text_sm().font_semibold().child(title))
            .child(theme::note(cx).child(note));
        for (at, member) in self.targets.iter().enumerate() {
            let count = app
                .list
                .iter()
                .filter(|run| {
                    run.id.place == self.store.place
                        && location(run).is_some_and(|t| same(member, &t))
                })
                .count();
            rows = rows.child(self.workspace_row(member, count, at, cx));
        }
        body = body.child(rows);
        if let Some(id) = &project.id
            && !needs_name
        {
            if self.targets.len() < MAX_WORKSPACES {
                body = body.child(self.add_workspace(id, cx));
            } else {
                body = body.child(
                    theme::note(cx)
                        .child(format!("This project has all {MAX_WORKSPACES} workspaces.")),
                );
            }
        }
        body
    }

    fn workspace_row(&self, member: &Target, count: usize, at: usize, cx: &Context<Self>) -> Div {
        let path = source(member);
        let name = path.rsplit('/').next().unwrap_or(&path).to_owned();
        let description = match member {
            Target::Repository { branch, .. } => format!("{path} · {branch}"),
            _ => path,
        };
        let target = member.clone();
        let workspace = workspace(member);
        let id = self.project.as_ref().and_then(|p| p.id.clone());
        let removing = self.workspaces.removing.as_ref() == Some(&workspace);
        let mut row = h_flex()
            .w_full()
            .py_2()
            .gap_2()
            .when(at > 0, |row| {
                row.border_t_1().border_color(cx.theme().border)
            })
            .child(if self.in_cloud() {
                theme::icon(settings::cloud_icon(), cx)
            } else {
                theme::icon(IconName::Folder, cx)
            })
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .font_medium()
                                    .child(name.clone()),
                            )
                            .child(theme::note(cx).flex_none().child(match count {
                                1 => "1 run".into(),
                                _ => format!("{count} runs"),
                            })),
                    )
                    .child(
                        theme::note(cx)
                            .truncate()
                            .child(crate::app::end_of(&description, 60)),
                    ),
            );
        if removing && let Some(id) = id {
            let change = Organize::Detach { id, workspace };
            return row
                .child(
                    Button::new("keep-workspace")
                        .small()
                        .ghost()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.workspaces.removing = None;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("confirm-remove-workspace")
                        .small()
                        .danger()
                        .label("Remove")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.organize(change.clone(), window, cx)
                        })),
                );
        }
        row = row.child(
            Button::new(("run-in-workspace", at))
                .small()
                .outline()
                .label("New run")
                .accessibility_label(format!("New run in {name}"))
                .tooltip(description)
                .disabled(self.busy)
                .on_click(cx.listener(move |this, _, window, cx| this.new_in(&target, window, cx))),
        );
        if id.is_some() {
            row = row.child(
                Button::new(("remove-workspace", at))
                    .small()
                    .ghost()
                    .icon(IconName::Close)
                    .accessibility_label(format!("Remove {name} from the project"))
                    .tooltip(if count == 0 {
                        "Remove from the project without deleting files"
                    } else {
                        "Only workspaces without runs can be removed"
                    })
                    .disabled(self.busy || count != 0)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.workspaces.removing = Some(workspace.clone());
                        cx.notify();
                    })),
            );
        }
        row
    }

    fn add_workspace(&self, id: &str, cx: &Context<Self>) -> Div {
        let cloud = self.in_cloud();
        let fields = &self.workspaces;
        let location = fields.location.read(cx).value().to_string();
        let branch = if cloud {
            fields.branch.read(cx).value().trim().to_owned()
        } else {
            String::new()
        };
        let disabled = self.busy || location.is_empty() || cloud && branch.is_empty();
        let change = Organize::Attach {
            id: id.into(),
            workspace: Workspace { location, branch },
        };
        let label = if cloud {
            "Add repository"
        } else {
            "Add folder"
        };
        let input = Input::new(&fields.location).disabled(self.busy);
        let input = if cloud {
            input.aria_label("Repository address")
        } else {
            input.aria_label("Folder path").suffix(
                Button::new("browse-workspace")
                    .ghost()
                    .small()
                    .icon(IconName::FolderOpen)
                    .accessibility_label("Choose folder")
                    .tooltip("Choose folder")
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, window, cx| this.browse(window, cx))),
            )
        };
        let title = if cloud {
            "Repository address and branch"
        } else {
            "Folder path"
        };
        let row = h_flex()
            .gap_2()
            .flex_wrap()
            .child(div().min_w(px(173.)).flex_1().child(input))
            .when(cloud, |row| {
                let branch = Input::new(&fields.branch)
                    .aria_label("Worker branch")
                    .disabled(self.busy);
                row.child(div().w(px(104.)).child(branch))
            });
        let add = Button::new("attach-workspace")
            .small()
            .primary()
            .icon(IconName::Plus)
            .label(label)
            .disabled(disabled)
            .on_click(
                cx.listener(move |this, _, window, cx| this.organize(change.clone(), window, cx)),
            );
        let note = "Existing runs will join this project. You can remove a workspace only while it has no runs.";
        v_flex()
            .gap_2()
            .child(div().text_sm().font_semibold().child(title))
            .child(row)
            .child(theme::note(cx).child(note))
            .child(h_flex().justify_end().child(add))
    }
}
