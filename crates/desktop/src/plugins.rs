//! Plugins: what the user gave the agent besides its own tools. The services
//! they connected, the MCP servers they added or a project has, and their
//! skills; and the directory, where one click connects another service.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::connectors::{self, Connector};
use runner_core::mcp::{Server, Servers, Status};
use runner_core::rules::Rule;
use runner_core::skills;
use runner_core::tools::visible;
use service::catalog::{self, Installed};
use service::{McpServer, Service};

use crate::app::{Abort, short};
use crate::cloud::Cloud;
use crate::theme::{self, Spinner, dot};

mod discover;

pub struct UseSkill(pub String);
impl EventEmitter<UseSkill> for PluginsPage {}

/// What the page shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shown {
    All,
    Connectors,
    Skills,
}

impl Shown {
    const EACH: [(Self, &'static str); 3] = [
        (Self::All, "All"),
        (Self::Connectors, "Connectors"),
        (Self::Skills, "Skills"),
    ];
}

/// Opens the page to sign in on.
type Open = Box<dyn FnOnce(String) + Send>;

pub struct PluginsPage {
    service: Service,
    cloud: Cloud,
    /// What the server holds of the setup, while one is set up.
    in_cloud: Option<api::SetupStatus>,
    /// The address of each of the user's web servers, its values in place.
    addresses: std::collections::HashMap<String, String>,
    /// The project whose servers are shown with the user's own.
    folder: Option<PathBuf>,
    /// The active worktree can differ from the project's main folder.
    skill_folder: Option<PathBuf>,
    servers: Vec<McpServer>,
    /// The names of the values the user typed in for `${NAME}`s.
    values: Vec<String>,
    /// The commands that always run outside the sandbox in the project.
    rules: Vec<Rule>,
    /// The servers, started to see how they are.
    checked: Arc<Servers>,
    /// Servers whose tools are shown.
    open: HashSet<String>,
    /// The project server the user is about to trust.
    trusting: Option<String>,
    /// The server or service being signed in to, and the page to do it on.
    signing_in: Option<(String, Option<String>, Task<()>)>,
    /// The user's skills, and the project's.
    skills: Vec<Installed>,
    project_skills: Vec<Installed>,
    discover: discover::Discover,
    /// The skill the user is about to delete.
    removing: Option<PathBuf>,
    search: Entity<InputState>,
    shown: Shown,
    /// Whether the form for a server of the user's own is open.
    adding: bool,
    name: Entity<InputState>,
    target: Entity<InputState>,
    error: Option<SharedString>,
    _checking: Task<()>,
    _following: Task<()>,
}

impl PluginsPage {
    pub fn new(
        service: Service,
        cloud: Cloud,
        folder: Option<PathBuf>,
        skill_folder: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut states = cloud.state();
        let following = cx.spawn(async move |this, cx| {
            loop {
                let state = states.borrow_and_update().clone();
                let held = state.setup.filter(|_| state.server.is_some());
                let shown = this.update(cx, |this, cx| {
                    if this.in_cloud != held {
                        this.in_cloud = held;
                        cx.notify();
                    }
                });
                if shown.is_err() || states.changed().await.is_err() {
                    return;
                }
            }
        });
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Name"));
        let target = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Command to run, or https:// address")
        });
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search"));
        cx.subscribe(&search, |this, _, event, cx| match event {
            InputEvent::Change => this.search_skills(cx),
            InputEvent::PressEnter { .. }
                if this.shown == Shown::Skills && this.search.read(cx).value().contains("://") =>
            {
                this.open_link(cx)
            }
            _ => {}
        })
        .detach();
        let mut page = Self {
            service,
            cloud,
            in_cloud: None,
            addresses: Default::default(),
            folder,
            skill_folder,
            servers: Vec::new(),
            values: Vec::new(),
            rules: Vec::new(),
            checked: Arc::default(),
            open: HashSet::new(),
            trusting: None,
            signing_in: None,
            skills: Vec::new(),
            project_skills: Vec::new(),
            discover: discover::Discover::default(),
            removing: None,
            search,
            shown: Shown::All,
            adding: false,
            name,
            target,
            error: None,
            _checking: Task::ready(()),
            _following: following,
        };
        page.reload(cx);
        page
    }

    /// Read the settings again, and start the servers to see how they are.
    fn reload(&mut self, cx: &mut Context<Self>) {
        match self.service.mcp_servers(self.folder.as_deref()) {
            Ok(servers) => self.servers = servers,
            Err(error) => self.error = Some(format!("{error:#}").into()),
        }
        match self.service.value_names() {
            Ok(values) => self.values = values,
            Err(error) => self.error = Some(format!("{error:#}").into()),
        }
        let values = self.service.values().unwrap_or_default();
        self.addresses = self
            .servers
            .iter()
            .filter(|entry| !entry.project)
            .filter_map(|entry| {
                let (url, _) = runner_core::mcp::address(&entry.server, &values).ok()?;
                Some((entry.name.clone(), url))
            })
            .collect();
        match self
            .folder
            .as_deref()
            .map(|folder| self.service.rules(folder))
        {
            Some(Ok(rules)) => self.rules = rules,
            Some(Err(error)) => self.error = Some(format!("{error:#}").into()),
            None => self.rules = Vec::new(),
        }
        self.reload_skills();
        // The old ones stop as these start.
        self.checked = self.service.check_mcp_servers(self.folder.as_deref());
        let checked = self.checked.clone();
        let ready = tokio::spawn(async move { checked.ready().await });
        self._checking = cx.spawn(async move |this, cx| {
            let _ = ready.await;
            this.update(cx, |_, cx| cx.notify()).ok();
        });
        cx.notify();
    }

    /// Change the settings, then show them as they are now.
    fn change(&mut self, change: anyhow::Result<()>, cx: &mut Context<Self>) {
        self.error = change.err().map(|error| format!("{error:#}").into());
        self.trusting = None;
        self.removing = None;
        self.reload(cx);
    }

    fn add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.name.read(cx).value().trim().to_owned();
        let target = self.target.read(cx).value().trim().to_owned();
        let server = if target.starts_with("https://") || target.starts_with("http://") {
            Some(Server::url(target))
        } else {
            split(&target)
                .split_first()
                .map(|(command, args)| Server::command(command, args.to_vec()))
        };
        let Some(server) = server else {
            self.error = Some("Give a command to run, or the server's address.".into());
            cx.notify();
            return;
        };
        let added = self.service.add_mcp_server(&name, server);
        if added.is_ok() {
            self.adding = false;
            for input in [&self.name, &self.target] {
                input.update(cx, |input, cx| input.set_value("", window, cx));
            }
        }
        self.change(added, cx);
    }

    fn sign_in(&mut self, name: String, server: Server, cx: &mut Context<Self>) {
        let service = self.service.clone();
        let work = move |open: Open| async move { service.sign_in_mcp_server(&server, open).await };
        self.in_browser(name, work, cx);
    }

    /// Sign in to one of the user's web servers for runs in the cloud.
    fn sign_in_for_cloud(&mut self, name: String, server: Server, cx: &mut Context<Self>) {
        let cloud = self.cloud.clone();
        let work = move |open: Open| async move { cloud.sign_in_for_cloud(&server, open).await };
        self.in_browser(name, work, cx);
    }

    /// Where one of the user's own servers stands in the cloud, if a server
    /// is set up: in a line, and what the user can do about it.
    fn render_cloud(&self, entry: &McpServer, cx: &mut Context<Self>) -> Option<AnyElement> {
        let held = self.in_cloud.as_ref().filter(|_| !entry.project)?;
        let McpServer { name, server, .. } = entry;
        let theme = cx.theme();
        let id = |what: &str| SharedString::from(format!("{what}-{name}"));
        let address = self.addresses.get(name);
        let own_key = server
            .headers
            .keys()
            .any(|header| header.eq_ignore_ascii_case("authorization"));
        let signed_in = address.is_some_and(|url| held.signed_in.contains(url));
        let needs = matches!(self.status_of(name), Some(Status::SignIn)) || entry.signed_in;
        let (said, button): (SharedString, Option<Button>) = match () {
            () if server.command.is_some() => (
                "In the cloud: not used, as it is a command on this Mac.".into(),
                None,
            ),
            () if address.is_none() => (
                "In the cloud: not used, as a value its address needs was not typed in.".into(),
                None,
            ),
            () if signed_in => {
                let url = address.cloned().unwrap_or_default();
                let button = Button::new(id("cloud-out"))
                    .small()
                    .ghost()
                    .label("Sign out of the cloud")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let cloud = this.cloud.clone();
                        let url = url.clone();
                        let work = async move { cloud.forget_cloud_sign_in(&url).await };
                        let done = tokio::spawn(work);
                        cx.spawn(async move |this, cx| {
                            let result = done.await.map_err(anyhow::Error::from).flatten();
                            this.update(cx, |this, cx| this.change(result, cx)).ok();
                        })
                        .detach();
                    }));
                ("In the cloud: signed in there too.".into(), Some(button))
            }
            () if needs && !own_key => {
                let (name, server) = (name.clone(), server.clone());
                let button = Button::new(id("cloud-in"))
                    .small()
                    .label("Sign in for the cloud")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.sign_in_for_cloud(name.clone(), server.clone(), cx);
                    }));
                (
                    "In the cloud: needs a sign-in of its own, which your server keeps.".into(),
                    Some(button),
                )
            }
            () => (
                "In the cloud: used too, through your server, which adds its keys.".into(),
                None,
            ),
        };
        Some(
            h_flex()
                .gap_2()
                .pt(px(6.))
                .child(crate::settings::cloud_icon().text_color(theme.muted_foreground))
                .child(theme::note(cx).flex_1().min_w_0().child(said))
                .children(button)
                .into_any_element(),
        )
    }

    fn status_of(&self, name: &str) -> Option<Status> {
        let status = self.checked.status().into_iter();
        status
            .filter(|(started, _)| started == name)
            .map(|(_, status)| status)
            .next()
    }

    /// Sign in to a service in the directory, which adds it.
    fn connect(&mut self, connector: &'static Connector, cx: &mut Context<Self>) {
        let service = self.service.clone();
        let work = move |open: Open| async move { service.connect(connector, open).await };
        self.in_browser(connector.name.to_owned(), work, cx);
    }

    /// Do `work`, which the user finishes in their browser. Any other they
    /// had begun is given up.
    fn in_browser<W>(&mut self, name: String, work: impl FnOnce(Open) -> W, cx: &mut Context<Self>)
    where
        W: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let (sender, mut pages) = tokio::sync::mpsc::unbounded_channel();
        let work = tokio::spawn(work(Box::new(move |page| drop(sender.send(page)))));
        // Giving up must also stop the work and free the port it listens on.
        let stop = Abort(work.abort_handle());
        let task = cx.spawn(async move |this, cx| {
            let _stop = stop;
            while let Some(page) = pages.recv().await {
                this.update(cx, |this, cx| {
                    if page.starts_with("https://") || page.starts_with("http://") {
                        cx.open_url(&page);
                    }
                    if let Some((_, shown, _)) = &mut this.signing_in {
                        *shown = Some(page);
                    }
                    cx.notify();
                })
                .ok();
            }
            let result = match work.await {
                Ok(result) => result,
                Err(error) => Err(error.into()),
            };
            this.update(cx, |this, cx| {
                this.signing_in = None;
                this.change(result, cx);
            })
            .ok();
        });
        self.error = None;
        self.signing_in = Some((name, None, task));
        cx.notify();
    }

    /// What the user does while they sign in to `name`, if they are.
    fn finishing(&self, name: &str, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (_, page, _) = self.signing_in.as_ref().filter(|(of, ..)| of == name)?;
        let page = page.clone();
        Some(
            h_flex()
                .flex_none()
                .gap_2()
                .child(Spinner::new().xsmall())
                .children(page.map(|page| {
                    Button::new(SharedString::from(format!("again-{name}")))
                        .small()
                        .ghost()
                        .label("Open again")
                        .on_click(move |_, _, cx| cx.open_url(&page))
                }))
                .child(
                    Button::new(SharedString::from(format!("cancel-{name}")))
                        .small()
                        .ghost()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.signing_in = None;
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }

    /// A service the user can connect.
    fn render_connector(
        &self,
        connector: &'static Connector,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let finishing = self.finishing(connector.name, cx);
        let about = match finishing {
            Some(_) => "Finish in your browser",
            None => connector.about,
        };
        let action = finishing.unwrap_or_else(|| {
            Button::new(SharedString::from(format!("connect-{}", connector.name)))
                .small()
                .outline()
                .label("Connect")
                .accessibility_label(format!("Connect {}", connector.title))
                .on_click(cx.listener(move |this, _, _, cx| this.connect(connector, cx)))
                .into_any_element()
        });
        let words = words(
            connector.title.into(),
            div()
                .line_clamp(2)
                .text_ellipsis()
                .child(about)
                .into_any_element(),
            format!("Connector · By {}", connector.by),
            cx,
        );
        theme::row(
            logo_tile(connector, cx),
            h_flex().gap_3().child(words).child(action),
            cx,
        )
        .into_any_element()
    }

    fn render_skill(&self, entry: &Installed, project: bool, cx: &mut Context<Self>) -> AnyElement {
        let skills::Skill {
            name,
            description,
            path,
        } = &entry.skill;
        let id = |what: &str| SharedString::from(format!("{what}-skill-{}-{name}", project as u8));
        let page = cx.entity().downgrade();
        let shown = path.clone();
        let item = entry.clone();
        let menu = Button::new(id("more"))
            .small()
            .ghost()
            .icon(IconName::Ellipsis)
            .accessibility_label(format!("More for {name}"))
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                let (page, asked, shown) = (page.clone(), shown.clone(), shown.clone());
                let update = page.clone();
                let item = item.clone();
                menu.item(
                    PopupMenuItem::new("Show in Finder")
                        .on_click(move |_, _, cx| cx.reveal_path(&shown)),
                )
                .when(item.source.is_some(), |menu| {
                    let item = item.clone();
                    menu.item(
                        PopupMenuItem::new("Check for updates…").on_click(move |_, _, cx| {
                            update
                                .update(cx, |this, cx| {
                                    if let Some(source) = item.source.clone() {
                                        this.review(source, Some((item.clone(), project)), cx);
                                    }
                                })
                                .ok();
                        }),
                    )
                })
                .when(!project || item.source.is_some(), |menu| {
                    menu.item(PopupMenuItem::new("Delete…").on_click(move |_, _, cx| {
                        let asked = asked.clone();
                        page.update(cx, |this, cx| {
                            this.removing = Some(asked);
                            cx.notify();
                        })
                        .ok();
                    }))
                })
            });
        let removing = (self.removing.as_ref() == Some(path)).then(|| {
            let name = name.clone();
            let item = entry.clone();
            h_flex()
                .gap_2()
                .pt_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .child(format!("Delete {name} and every file in its folder?")),
                )
                .child(
                    Button::new(id("delete"))
                        .small()
                        .danger()
                        .label("Delete")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let result = if project {
                                let Some(folder) = &this.skill_folder else {
                                    return;
                                };
                                this.service.remove_download(folder, &item)
                            } else {
                                this.service.remove_skill(&name)
                            };
                            this.skill_changed(result, cx);
                        })),
                )
                .child(
                    Button::new(id("keep"))
                        .small()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.removing = None;
                            cx.notify();
                        })),
                )
        });
        let scope = if project { "This project’s" } else { "Yours" };
        let source = entry.source.as_ref().map_or("Skill", |s| s.repo());
        let words = words(
            visible(name).into(),
            div()
                .truncate()
                .child(description.clone())
                .into_any_element(),
            format!(
                "{source} · {scope}{}",
                if entry.enabled { "" } else { " · Off" }
            ),
            cx,
        );
        let item = entry.clone();
        let toggle = Switch::new(id("switch"))
            .checked(entry.enabled)
            .accessibility_label(format!("Enable {name}"))
            .tooltip(match (project, entry.enabled) {
                (true, true) => "Turn off in this project. Adds a .grateful-disabled file.",
                (true, false) => "Turn on in this project. Removes the .grateful-disabled file.",
                (_, true) => "Turn off",
                (_, false) => "Turn on",
            })
            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                let folder = if project {
                    this.skill_folder.as_deref()
                } else {
                    None
                };
                let result = this.service.switch_skill(folder, &item, *on);
                this.skill_changed(result, cx);
            }));
        let use_it = entry.enabled.then(|| {
            let name = name.clone();
            Button::new(id("use"))
                .small()
                .ghost()
                .label("Use in chat")
                .accessibility_label(format!("Use {name} in chat"))
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(UseSkill(name.clone()))))
        });
        theme::row(
            icon_tile(gpui_kit::assets::IconName::BookOpen, cx),
            v_flex()
                .child(
                    h_flex()
                        .gap_2()
                        .child(words)
                        .children(use_it)
                        .child(toggle)
                        .child(menu),
                )
                .children(removing),
            cx,
        )
        .into_any_element()
    }

    fn render_server(&self, entry: &McpServer, cx: &mut Context<Self>) -> AnyElement {
        let finishing = self.finishing(&entry.name, cx).filter(|_| !entry.project);
        let theme = cx.theme();
        let McpServer {
            name,
            server,
            project,
            trusted,
            shadowed,
            signed_in,
        } = entry;
        // A project's server is never shown as the service it claims to be.
        let connector = connectors::of(server).filter(|_| !project);
        let status = self
            .checked
            .status()
            .into_iter()
            .find(|(started, _)| started == name)
            .map(|(_, status)| status)
            .filter(|_| *trusted && !*shadowed && !server.disabled);
        let mark = |color: Hsla| dot(color).into_any_element();
        let (icon, state): (AnyElement, SharedString) = match &status {
            _ if finishing.is_some() => (mark(theme.warning), "Finish in your browser".into()),
            _ if *shadowed => (
                mark(theme.muted_foreground),
                "Not used: yours of the same name starts instead".into(),
            ),
            _ if server.disabled => (mark(theme.muted_foreground), "Off".into()),
            _ if !trusted => (
                mark(theme.warning),
                "Not trusted, so it does not start".into(),
            ),
            None | Some(Status::Starting) => (
                Spinner::new().xsmall().into_any_element(),
                "Starting…".into(),
            ),
            Some(Status::Ready(tools)) => (
                mark(theme.success),
                match tools.len() {
                    1 => "Ready · 1 tool".into(),
                    count => format!("Ready · {count} tools").into(),
                },
            ),
            Some(Status::SignIn) => (mark(theme.warning), "Needs you to sign in".into()),
            Some(Status::Failed(why)) => (
                mark(theme.danger),
                format!("Failed: {}", runner_core::words::quoted(why)).into(),
            ),
        };
        let id = |what: &str| SharedString::from(format!("{what}-{}-{name}", *project as u8));
        let open = self.open.contains(name);
        let tools = match &status {
            Some(Status::Ready(tools)) if !tools.is_empty() => Some(tools.clone()),
            _ => None,
        };
        let title = match connector {
            Some(connector) => connector.title.to_owned(),
            None => visible(name),
        };
        let kind = match connector {
            Some(connector) => format!("Connector · By {}", connector.by),
            None => format!("MCP server · {}", server.describe()),
        };
        let tile = match connector {
            Some(connector) => logo_tile(connector, cx),
            None if server.command.is_some() => {
                icon_tile(gpui_kit::assets::IconName::SquareTerminal, cx)
            }
            None => icon_tile(gpui_kit::assets::IconName::Plug, cx),
        };
        let menu = (!project).then(|| {
            let page = cx.entity().downgrade();
            let (name, server, signed_in) = (name.clone(), server.clone(), *signed_in);
            let remove = match connector {
                Some(_) => "Disconnect",
                None => "Remove",
            };
            Button::new(id("more"))
                .small()
                .ghost()
                .icon(IconName::Ellipsis)
                .accessibility_label(format!("More for {title}"))
                .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                    let (again, removed) = (page.clone(), page.clone());
                    let (name, server) = (name.clone(), server.clone());
                    let gone = name.clone();
                    menu.when(signed_in, |menu| {
                        menu.item(
                            PopupMenuItem::new("Sign in again").on_click(move |_, _, cx| {
                                let (name, server) = (name.clone(), server.clone());
                                again
                                    .update(cx, |this, cx| this.sign_in(name, server, cx))
                                    .ok();
                            }),
                        )
                    })
                    .item(PopupMenuItem::new(remove).on_click(move |_, _, cx| {
                        removed
                            .update(cx, |this, cx| {
                                let result = this.service.remove_mcp_server(&gone);
                                this.change(result, cx);
                            })
                            .ok();
                    }))
                })
        });
        let needs_sign_in = matches!(status, Some(Status::SignIn)) && finishing.is_none();
        let actions =
            h_flex()
                .flex_none()
                .gap_2()
                .children(finishing)
                .when(needs_sign_in, |this| {
                    let (name, server) = (name.clone(), server.clone());
                    this.child(
                        Button::new(id("sign-in"))
                            .small()
                            .primary()
                            .label("Sign in")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.sign_in(name.clone(), server.clone(), cx);
                            })),
                    )
                })
                .when(*project && !trusted, |this| {
                    let name = name.clone();
                    this.child(Button::new(id("trust")).small().label("Trust…").on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.trusting = Some(name.clone());
                            cx.notify();
                        }),
                    ))
                })
                .when(*project && *trusted, |this| {
                    let name = name.clone();
                    this.child(
                        Button::new(id("distrust"))
                            .small()
                            .ghost()
                            .label("Stop trusting")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let Some(folder) = this.folder.clone() else {
                                    return;
                                };
                                let result = this.service.trust_mcp_server(&folder, &name, None);
                                this.change(result, cx);
                            })),
                    )
                })
                .when(!project, |this| {
                    let switched = name.clone();
                    this.child(
                        Switch::new(id("switch"))
                            .checked(!server.disabled)
                            .tooltip(if server.disabled {
                                "Switch on"
                            } else {
                                "Switch off"
                            })
                            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                                let result = this.service.switch_mcp_server(&switched, *on);
                                this.change(result, cx);
                            })),
                    )
                })
                .children(menu);
        let toggle = name.clone();
        let opens = tools.is_some();
        let failed = matches!(status, Some(Status::Failed(_)));
        let about = h_flex()
            .gap(px(6.))
            // What went wrong is shown whole.
            .when(failed, |this| this.items_start())
            .child(
                div()
                    .flex_none()
                    .when(failed, |this| this.mt(px(8.)))
                    .child(icon),
            )
            .child(
                div()
                    .min_w_0()
                    .when(!failed, |this| this.truncate())
                    .child(state),
            )
            .when(opens, |this| {
                let chevron = match open {
                    true => IconName::ChevronDown,
                    false => IconName::ChevronRight,
                };
                this.child(theme::icon(chevron, cx))
            });
        let words = words(title.clone().into(), about.into_any_element(), kind, cx)
            .id(id("row"))
            .m(px(-1.))
            .rounded(theme.radius)
            .border_1()
            .border_color(transparent_black())
            .when(opens, |this| {
                this.role(Role::Button)
                    .aria_label(format!("Tools of {title}"))
                    .aria_expanded(open)
                    .tab_index(0)
                    .cursor_pointer()
                    .focus_visible(|this| this.border_color(theme.ring))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.open.remove(&toggle) {
                            this.open.insert(toggle.clone());
                        }
                        cx.notify();
                    }))
            });
        let header = h_flex().gap_3().child(words).child(actions);

        let trusting = (self.trusting.as_ref() == Some(name)).then(|| {
            let (name, server) = (name.clone(), server.clone());
            let config = server.settings();
            let what = match server.command {
                Some(_) => {
                    "This runs the command below whenever a run in this folder starts. \
                     It runs outside the gratefulagents sandbox, with your permissions, so it can \
                            do anything you can. Trust it only if you trust this project."
                }
                None => {
                    "Runs in this folder will connect to the address below and send it \
                         what the agent asks. Trust it only if you trust this project."
                }
            };
            v_flex()
                .gap(px(10.))
                .pt(px(10.))
                .pb_1()
                .child(div().text_sm().child(what))
                .child(theme::block(id("config"), config.into(), px(440.), cx))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new(id("trust-yes"))
                                .small()
                                .primary()
                                .label("Trust and start it")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let Some(folder) = this.folder.clone() else {
                                        return;
                                    };
                                    let result = this.service.trust_mcp_server(
                                        &folder,
                                        &name,
                                        Some(&server),
                                    );
                                    this.change(result, cx);
                                })),
                        )
                        .child(
                            Button::new(id("trust-no"))
                                .small()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.trusting = None;
                                    cx.notify();
                                })),
                        ),
                )
        });

        let tools = tools.filter(|_| open).map(|tools| {
            v_flex()
                .id(id("tools"))
                .mt(px(10.))
                .max_h(px(320.))
                .overflow_y_scroll()
                .gap(px(10.))
                .children(tools.into_iter().map(|(tool, description)| {
                    v_flex().child(theme::mono(cx).child(tool)).child(
                        theme::note(cx)
                            .text_ellipsis()
                            .line_clamp(2)
                            .child(description),
                    )
                }))
        });
        let cloud = self.render_cloud(entry, cx);
        let rest = v_flex()
            .child(header)
            .children(cloud)
            .children(trusting)
            .children(tools);
        theme::row(tile, rest, cx).into_any_element()
    }
}

/// What a row says: its name, how it is or what it does, and what it is.
fn words(title: SharedString, about: AnyElement, kind: String, cx: &App) -> Div {
    let muted = cx.theme().muted_foreground;
    v_flex()
        .flex_1()
        .min_w_0()
        .gap(px(1.))
        .child(div().truncate().text_sm().font_medium().child(title))
        .child(div().text_sm().text_color(muted).child(about))
        .child(theme::note(cx).truncate().child(kind))
}

impl Render for PluginsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(details) = self.render_review(cx) {
            return details;
        }
        let search = self.search.read(cx).value().trim().to_lowercase();
        let found = |texts: &[&str]| {
            search.is_empty()
                || texts
                    .iter()
                    .any(|text| text.to_lowercase().contains(&search))
        };
        let (connectors, skills) = (self.shown != Shown::Skills, self.shown != Shown::Connectors);
        let mut own: Vec<AnyElement> = Vec::new();
        let mut project: Vec<AnyElement> = Vec::new();
        for entry in self.servers.iter().filter(|_| connectors) {
            let known = connectors::of(&entry.server).filter(|_| !entry.project);
            let (title, about) = known.map_or(("", ""), |one| (one.title, one.about));
            if found(&[&entry.name, title, about, &entry.server.describe()]) {
                let row = self.render_server(entry, cx);
                match entry.project {
                    true => project.push(row),
                    false => own.push(row),
                }
            }
        }
        for (all, theirs) in [(&self.skills, false), (&self.project_skills, true)] {
            for skill in all.iter().filter(|_| skills) {
                if found(&[
                    &skill.skill.name,
                    &skill.skill.description,
                    skill.source.as_ref().map_or("", |s| s.repo()),
                ]) {
                    let row = self.render_skill(skill, theirs, cx);
                    match theirs {
                        true => project.push(row),
                        false => own.push(row),
                    }
                }
            }
        }
        let directory: Vec<AnyElement> = connectors::ALL
            .iter()
            .filter(|one| {
                let have = |entry: &McpServer| !entry.project && one.is(&entry.server);
                connectors
                    && !self.servers.iter().any(have)
                    && found(&[one.title, one.by, one.about])
            })
            .map(|one| self.render_connector(one, cx))
            .collect();

        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let section = |title: SharedString, about: Option<String>| {
            v_flex()
                .gap(px(2.))
                .pb_1()
                .child(div().text_sm().font_semibold().child(title))
                .children(about.map(|about| theme::note(cx).child(about)))
        };
        let nothing = own.is_empty() && project.is_empty() && directory.is_empty();
        let empty: Option<SharedString> = match self.shown {
            Shown::Skills if !search.is_empty() || !project.is_empty() => None,
            _ if !nothing && !(own.is_empty() && search.is_empty()) => None,
            _ if !search.is_empty() => {
                Some("Nothing matches. Any other MCP server can be added with Add server.".into())
            }
            Shown::Skills => {
                Some("No skills yet. Choose one below or ask the agent to make one.".into())
            }
            _ => Some("Nothing yet. Connect a service below, or ask the agent to.".into()),
        };
        let tabs = TabBar::new("shown")
            .segmented()
            .selected_index(
                Shown::EACH
                    .iter()
                    .position(|(shown, _)| *shown == self.shown)
                    .unwrap_or_default(),
            )
            .children(Shown::EACH.map(|(_, label)| Tab::new().label(label)))
            .on_click(cx.listener(|this, index: &usize, window, cx| {
                let next = Shown::EACH[*index].0;
                if (next == Shown::Skills) != (this.shown == Shown::Skills) {
                    // Don't send an existing local plugin query to an external service.
                    this.search.update(cx, |field, cx| {
                        field.set_value("", window, cx);
                        field.set_placeholder(
                            if next == Shown::Skills {
                                "Search skills.sh or paste a skill link"
                            } else {
                                "Search"
                            },
                            window,
                            cx,
                        );
                    });
                    this.adding = false;
                }
                this.shown = next;
                this.search_skills(cx);
            }));
        let toolbar = h_flex()
            .w_full()
            .gap_3()
            .child(
                div().flex_1().child(
                    Input::new(&self.search)
                        .prefix(Icon::new(IconName::Search).small().text_color(muted))
                        .cleanable(true),
                ),
            )
            .child(tabs)
            .when(self.shown == Shown::Skills, |row| {
                row.child(
                    Button::new("skill-link")
                        .outline()
                        .label("Add from URL")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.search.update(cx, |field, cx| field.focus(window, cx));
                            this.open_link(cx);
                        })),
                )
            })
            .when(connectors, |row| {
                row.child(
                    Button::new("add-server")
                        .primary()
                        .label("Add server")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.adding = !this.adding;
                            if this.adding {
                                this.name.update(cx, |name, cx| name.focus(window, cx));
                            }
                            cx.notify();
                        })),
                )
            });
        let form =
            self.adding.then(|| {
                v_flex()
                .gap_3()
                .p_4()
                .rounded(theme.radius_lg)
                .border_1()
                .border_color(theme.border)
                .bg(theme.sidebar)
                .child(div().text_sm().font_semibold().child("Add an MCP server"))
                .child(
                    h_flex()
                        .gap_2()
                        .child(div().w(px(160.)).child(Input::new(&self.name)))
                        .child(div().flex_1().child(Input::new(&self.target)))
                        .child(Button::new("add").primary().label("Add").on_click(cx.listener(
                            |this, _, window, cx| {
                                this.add(window, cx);
                            },
                        )))
                        .child(Button::new("add-no").ghost().label("Cancel").on_click(
                            cx.listener(|this, _, _, cx| {
                                this.adding = false;
                                cx.notify();
                            }),
                        )),
                )
                .child(theme::note(cx).line_height(px(17.)).child(format!(
                    "A command runs outside the gratefulagents sandbox, with your permissions, whenever \
                     a run starts. If it needs a key, ask the agent to set it up instead: you \
                     type the key into a hidden field. Or edit {}, where a value can name a \
                     variable as ${{NAME}}.",
                    short(&self.service.mcp_file())
                )))
            });
        let values = (connectors && search.is_empty() && !self.values.is_empty()).then(|| {
            v_flex()
                .child(section(
                    "Keys you typed in".into(),
                    Some(
                        "Kept for you alone, apart from the settings. Your servers use them as \
                         ${NAME}; the agent never sees them."
                            .into(),
                    ),
                ))
                .children(self.values.iter().map(|name| {
                    let forget = name.clone();
                    h_flex()
                        .w_full()
                        .gap_3()
                        .py(px(6.))
                        .border_b_1()
                        .border_color(theme.border)
                        .child(
                            theme::mono(cx)
                                .flex_1()
                                .min_w_0()
                                .child(format!("${{{}}}", visible(name))),
                        )
                        .child(
                            Button::new(SharedString::from(format!("forget-{name}")))
                                .small()
                                .ghost()
                                .label("Forget")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let forgotten = (forget.clone(), None);
                                    let result = this.service.save_values(&[forgotten]);
                                    this.change(result, cx);
                                })),
                        )
                }))
        });
        let rules = self
            .folder
            .clone()
            .filter(|_| self.shown == Shown::All && search.is_empty() && !self.rules.is_empty());
        let rules = rules.map(|folder| {
            v_flex()
                .child(section(
                    "Commands always allowed".into(),
                    Some(format!(
                        "These run outside the sandbox without asking, in runs in {}.",
                        short(&folder)
                    )),
                ))
                .children(self.rules.iter().enumerate().map(|(number, rule)| {
                    let (folder, gone) = (folder.clone(), rule.clone());
                    h_flex()
                        .w_full()
                        .gap_3()
                        .py(px(6.))
                        .border_b_1()
                        .border_color(theme.border)
                        .child(theme::mono(cx).flex_1().min_w_0().child(rule.shown()))
                        .when(rule.free, |this| {
                            this.child(theme::note(cx).child("No sandbox at all"))
                        })
                        .child(
                            Button::new(("remove-rule", number))
                                .small()
                                .ghost()
                                .label("Remove")
                                .accessibility_label(format!("Remove {}", rule.shown()))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let result = this.service.remove_rule(&folder, &gone);
                                    this.change(result, cx);
                                })),
                        )
                }))
        });
        // Two columns, where there is room beside the sidebar.
        let columns = match window.viewport_size().width > px(960.) {
            true => 2,
            false => 1,
        };
        let error = self.error.clone().map(|error| {
            let close = cx.listener(|this, _, _, cx| {
                this.error = None;
                cx.notify();
            });
            theme::problem("plugins-error", error, close, cx)
        });
        let (page, parts) = theme::page("plugins");
        page.child(
            parts
                .child(theme::heading(
                    "Plugins",
                    match self.in_cloud {
                        _ if self.shown == Shown::Skills => "Skills give the agent instructions for specific tasks. It uses them when they match, or you can type $ in chat to choose one.",
                        Some(_) => {
                            "What the agent can use besides its own tools, in every run on this \
                             Mac and in the cloud. The reviewer checks each call it makes."
                        }
                        None => {
                            "What the agent can use besides its own tools, in every run on this \
                             Mac. The reviewer checks each call it makes."
                        }
                    },
                    cx,
                ))
                .child(
                    v_flex()
                        .gap_3()
                        .child(toolbar)
                        .children(form)
                        .children(error),
                )
                .when(!own.is_empty() || empty.is_some(), |this| {
                    this.child(
                        v_flex()
                            .child(section("Yours".into(), None))
                            .children(
                                empty.map(|empty| {
                                    div().pt_2().text_sm().text_color(muted).child(empty)
                                }),
                            )
                            .children(own),
                    )
                })
                .when(!project.is_empty(), |this| {
                    let folder = if self.shown == Shown::Skills { &self.skill_folder } else { &self.folder };
                    let folder = folder.as_deref().map(short).unwrap_or_default();
                    this.child(
                        v_flex()
                            .child(section(
                                "This project’s".into(),
                                Some(format!("Used only for runs in {folder}")),
                            ))
                            .children(project),
                    )
                })
                .when(self.shown == Shown::Skills, |page| page.child(self.render_discover(cx)))
                .when(!directory.is_empty(), |this| {
                    this.child(
                        v_flex()
                            .child(section(
                                "Connect a service".into(),
                                Some("Sign in on its own page. There is no key to copy.".into()),
                            ))
                            .child(
                                div()
                                    .grid()
                                    .grid_cols(columns)
                                    .gap_x_8()
                                    .children(directory),
                            ),
                    )
                })
                .children(rules)
                .children(values),
        ).into_any_element()
    }
}

/// The logo of each service in the directory, and its color.
const LOGOS: &[(&str, &[u8], u32)] = &[
    (
        "notion",
        include_bytes!("../connectors/notion.svg"),
        0x000000,
    ),
    (
        "linear",
        include_bytes!("../connectors/linear.svg"),
        0x5e6ad2,
    ),
    (
        "atlassian",
        include_bytes!("../connectors/atlassian.svg"),
        0x0052cc,
    ),
    (
        "clickup",
        include_bytes!("../connectors/clickup.svg"),
        0x7b68ee,
    ),
    (
        "cloudflare",
        include_bytes!("../connectors/cloudflare.svg"),
        0xf38020,
    ),
    (
        "sentry",
        include_bytes!("../connectors/sentry.svg"),
        0x362d59,
    ),
];

/// The logo at `path`, as the window's assets have it.
pub fn logo(path: &str) -> Option<&'static [u8]> {
    let name = path.strip_prefix("connectors/")?.strip_suffix(".svg")?;
    let (_, logo, _) = LOGOS.iter().find(|(of, ..)| *of == name)?;
    Some(logo)
}

/// A service's logo, on white as its company shows it, in either theme.
pub fn logo_tile(connector: &Connector, cx: &App) -> AnyElement {
    let color = LOGOS
        .iter()
        .find(|(name, ..)| *name == connector.name)
        .map_or(0x000000, |(_, _, color)| *color);
    theme::tile(cx)
        .bg(white())
        .child(
            svg()
                .path(format!("connectors/{}.svg", connector.name))
                .size(px(20.))
                .text_color(rgb(color)),
        )
        .into_any_element()
}

fn icon_tile(icon: impl Into<Icon>, cx: &App) -> AnyElement {
    let theme = cx.theme();
    theme::tile(cx)
        .bg(theme.muted)
        .child(icon.into().small().text_color(theme.muted_foreground))
        .into_any_element()
}

/// A command line split into words, with quotes keeping spaces in one.
fn split(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    for c in line.chars() {
        match (quote, c) {
            (Some(open), c) if c == open => quote = None,
            (Some(_), c) => word.get_or_insert_default().push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, c) if c.is_whitespace() => words.extend(word.take()),
            (None, c) => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    words
}

#[cfg(test)]
mod tests {
    use super::{connectors, logo};

    #[test]
    fn every_service_has_a_logo() {
        for connector in connectors::ALL {
            let path = format!("connectors/{}.svg", connector.name);
            assert!(
                logo(&path).is_some_and(|logo| logo.starts_with(b"<svg")),
                "{path}"
            );
        }
        assert_eq!(logo("icons/search.svg"), None);
    }
}
