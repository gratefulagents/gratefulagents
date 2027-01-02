//! Plugins: what the user gave the agent besides its own tools. The services
//! they connected, the MCP servers they added or a project has, and their
//! skills; and the directory, where one click connects another service.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _,
    WindowExt as _, h_flex, v_flex,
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
use crate::settings;
use crate::theme::{self, Spinner};

mod accounts;
mod discover;

/// The room a row's logo takes, before its words.
const LOGO: Pixels = px(28.);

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

/// Whether one of the user's own servers is there for runs in the cloud too.
#[derive(Clone, Copy, PartialEq, Eq)]
enum InCloud {
    Command,
    NoValue,
    SignIn,
    SignedIn,
    Used,
}

impl InCloud {
    /// After how many tools it has.
    fn brief(self) -> &'static str {
        match self {
            Self::Command => "on this Mac only",
            Self::NoValue | Self::SignIn => "not in the cloud yet",
            Self::SignedIn | Self::Used => "also in the cloud",
        }
    }

    fn about(self) -> &'static str {
        match self {
            Self::Command => "Not used there, as it is a command on this Mac.",
            Self::NoValue => "Not used there, as a value its address needs was not typed in.",
            Self::SignIn => "It needs a sign-in of its own there, which your server keeps.",
            Self::SignedIn => "Signed in there too.",
            Self::Used => "Used there too, through your server, which adds its keys.",
        }
    }
}

/// Opens the page to sign in on.
type Open = Box<dyn FnOnce(String) + Send>;

pub struct PluginsPage {
    service: Service,
    cloud: Cloud,
    focus: FocusHandle,
    scroll: ScrollHandle,
    /// What the server holds of the setup, while one is set up.
    in_cloud: Option<api::SetupStatus>,
    /// The address of each of the user's web servers, its values in place.
    addresses: HashMap<String, String>,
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
    /// The end of the log of each that failed.
    logs: HashMap<String, SharedString>,
    /// Servers whose details are shown, and whether each is a project's.
    open: HashSet<(bool, String)>,
    /// The project server the user is about to trust.
    trusting: Option<String>,
    /// The server or service being signed in to, and the page to do it on.
    signing_in: Option<(String, Option<String>, Task<()>)>,
    another: Option<accounts::Another>,
    /// The user's skills, and the project's.
    skills: Vec<Installed>,
    project_skills: Vec<Installed>,
    discover: discover::Discover,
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
        let focus = cx.focus_handle();
        focus.focus(window, cx);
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
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("database"));
        let target = cx.new(|cx| {
            InputState::new(window, cx).placeholder("npx -y my-server, or https://example.com/mcp")
        });
        for input in [&name, &target] {
            cx.subscribe_in(input, window, |this, _, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.add(window, cx);
                }
            })
            .detach();
        }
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
            focus,
            scroll: ScrollHandle::new(),
            in_cloud: None,
            addresses: HashMap::new(),
            folder,
            skill_folder,
            servers: Vec::new(),
            values: Vec::new(),
            rules: Vec::new(),
            checked: Arc::default(),
            logs: HashMap::new(),
            open: HashSet::new(),
            trusting: None,
            signing_in: None,
            another: None,
            skills: Vec::new(),
            project_skills: Vec::new(),
            discover: discover::Discover::default(),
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
        self.logs.clear();
        // Each is shown as soon as it is ready, also while another is not.
        let (sender, mut ready) = tokio::sync::mpsc::unbounded_channel();
        for (name, _) in self.checked.status() {
            let (checked, sender) = (self.checked.clone(), sender.clone());
            tokio::spawn(async move {
                let log = checked.started(&name).await.and_then(|(_, log)| log);
                drop(sender.send((name, log)));
            });
        }
        drop(sender);
        self._checking = cx.spawn(async move |this, cx| {
            while let Some((name, log)) = ready.recv().await {
                let shown = this.update(cx, |this, cx| {
                    this.logs.extend(log.map(|log| (name, log.into())));
                    cx.notify();
                });
                if shown.is_err() {
                    return;
                }
            }
        });
        cx.notify();
    }

    /// Change the settings, then show them as they are now.
    fn change(&mut self, change: anyhow::Result<()>, cx: &mut Context<Self>) {
        self.error = change.err().map(|error| format!("{error:#}").into());
        self.trusting = None;
        self.reload(cx);
    }

    fn open_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.adding = true;
        self.scroll.set_offset(Point::default());
        self.name.update(cx, |name, cx| name.focus(window, cx));
        cx.notify();
    }

    fn close_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.adding = false;
        self.error = None;
        self.focus.focus(window, cx);
        cx.notify();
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
            self.close_form(window, cx);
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

    fn sign_out_of_cloud(&mut self, url: String, cx: &mut Context<Self>) {
        let cloud = self.cloud.clone();
        let done = tokio::spawn(async move { cloud.forget_cloud_sign_in(&url).await });
        cx.spawn(async move |this, cx| {
            let result = done.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| this.change(result, cx)).ok();
        })
        .detach();
    }

    /// How one of the user's own servers is in the cloud, if a server is set
    /// up there.
    fn in_cloud(&self, entry: &McpServer, status: Option<&Status>) -> Option<InCloud> {
        let held = self.in_cloud.as_ref().filter(|_| !entry.project)?;
        let server = &entry.server;
        if server.command.is_some() {
            return Some(InCloud::Command);
        }
        let Some(address) = self.addresses.get(&entry.name) else {
            return Some(InCloud::NoValue);
        };
        let own_key = server
            .headers
            .keys()
            .any(|header| header.eq_ignore_ascii_case("authorization"));
        let needs = matches!(status, Some(Status::SignIn)) || entry.signed_in;
        Some(match () {
            () if held.signed_in.contains(address) => InCloud::SignedIn,
            () if needs && !own_key => InCloud::SignIn,
            () => InCloud::Used,
        })
    }

    fn status_of(&self, name: &str) -> Option<Status> {
        let mut status = self.checked.status().into_iter();
        status.find_map(|(started, status)| (started == name).then_some(status))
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
    fn finishing(&self, name: &str, cx: &Context<Self>) -> Option<Div> {
        let (_, page, _) = self.signing_in.as_ref().filter(|(of, ..)| of == name)?;
        let again = page.clone().map(|page| {
            Button::new(SharedString::from(format!("again-{name}")))
                .small()
                .outline()
                .label("Open again")
                .on_click(move |_, _, cx| cx.open_url(&page))
        });
        let cancel = Button::new(SharedString::from(format!("cancel-{name}")))
            .small()
            .ghost()
            .label("Cancel")
            .on_click(cx.listener(|this, _, _, cx| {
                this.signing_in = None;
                cx.notify();
            }));
        Some(h_flex().gap(px(4.)).children(again).child(cancel))
    }

    /// Ask before something is gone for good.
    fn ask(
        &self,
        title: String,
        about: &'static str,
        yes: &'static str,
        work: impl Fn(&mut Self, &mut Context<Self>) + Clone + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Where the keys go again after the question.
        self.focus.focus(window, cx);
        let (page, title) = (cx.weak_entity(), SharedString::from(title));
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let (page, work) = (page.clone(), work.clone());
            dialog
                .title(title.clone())
                .description(about)
                .ok_text(yes)
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .on_ok(move |_, _, cx| {
                    page.update(cx, |page, cx| work(page, cx)).ok();
                    true
                })
        });
    }

    /// A service the user can connect.
    fn render_connector(&self, connector: &'static Connector, cx: &Context<Self>) -> Div {
        let finishing = self.finishing(connector.name, cx);
        let about = match finishing {
            Some(_) => waits("Finish in your browser"),
            None => div().child(connector.about),
        };
        let connect = || {
            Button::new(SharedString::from(format!("connect-{}", connector.name)))
                .small()
                .outline()
                .label("Connect")
                .accessibility_label(format!("Connect {}", connector.title))
                .on_click(cx.listener(move |this, _, _, cx| this.connect(connector, cx)))
        };
        let action = finishing.unwrap_or_else(|| div().child(connect()));
        settings::row()
            .child(logo_tile(connector, cx))
            .child(words(connector.title, [], about, cx))
            .child(action.flex_none())
    }

    fn render_skill(&self, entry: &Installed, project: bool, cx: &Context<Self>) -> Div {
        let skills::Skill {
            name,
            description,
            path,
        } = &entry.skill;
        let id = |what: &str| SharedString::from(format!("{what}-skill-{}-{name}", project as u8));
        let (page, item, shown) = (cx.weak_entity(), entry.clone(), path.clone());
        let menu = Button::new(id("more"))
            .small()
            .ghost()
            .icon(theme::icon(IconName::Ellipsis, cx))
            .accessibility_label(format!("More for {name}"))
            .tooltip("More")
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                let (update, delete) = (page.clone(), page.clone());
                let (new, gone, shown) = (item.clone(), item.clone(), shown.clone());
                menu.item(
                    PopupMenuItem::new("Show in Finder")
                        .on_click(move |_, _, cx| cx.reveal_path(&shown)),
                )
                .when_some(item.source.clone(), |menu, source| {
                    menu.item(
                        PopupMenuItem::new("Check for updates…").on_click(move |_, _, cx| {
                            let (source, old) = (source.clone(), Some((new.clone(), project)));
                            update
                                .update(cx, |this, cx| this.review(source, old, cx))
                                .ok();
                        }),
                    )
                })
                .when(!project || item.source.is_some(), |menu| {
                    menu.separator()
                        .item(PopupMenuItem::new("Delete…").danger().on_click(
                            move |_, window, cx| {
                                let gone = gone.clone();
                                delete
                                    .update(cx, |this, cx| {
                                        this.ask_delete(gone, project, window, cx)
                                    })
                                    .ok();
                            },
                        ))
                })
            });
        let item = entry.clone();
        let toggle = Switch::new(id("switch"))
            .small()
            .checked(entry.enabled)
            .accessibility_label(format!("Enable {name}"))
            .tooltip(match (project, entry.enabled) {
                (true, true) => "Turn off in this project. Adds a .grateful-disabled file.",
                (true, false) => "Turn on in this project. Removes the .grateful-disabled file.",
                (_, true) => "Turn off",
                (_, false) => "Turn on",
            })
            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                let folder = this.skill_folder.as_deref().filter(|_| project);
                let result = this.service.switch_skill(folder, &item, *on);
                this.skill_changed(result, cx);
            }));
        let use_it = entry.enabled.then(|| {
            let name = name.clone();
            Button::new(id("use"))
                .small()
                .ghost()
                .text_color(cx.theme().muted_foreground)
                .label("Use in chat")
                .accessibility_label(format!("Use {name} in chat"))
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(UseSkill(name.clone()))))
        });
        let from = entry.source.as_ref();
        let from = from.map(|source| beside(source.repo().to_owned(), cx).into_any_element());
        let off = (!entry.enabled).then(|| state("Off", cx));
        let about = div().truncate().child(description.clone());
        settings::row()
            .child(icon_tile(Extra::BookOpen, cx))
            .child(words(visible(name), from.into_iter().chain(off), about, cx))
            .child(
                settings::buttons()
                    .gap(px(8.))
                    .children(use_it)
                    .child(toggle)
                    .child(menu),
            )
    }

    fn ask_delete(
        &mut self,
        item: Installed,
        project: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title = format!("Delete {}?", visible(&item.skill.name));
        let about = "Its folder is deleted from this Mac, with every file in it.";
        let work = move |this: &mut Self, cx: &mut Context<Self>| {
            let result = match (project, &this.skill_folder) {
                (false, _) => this.service.remove_skill(&item.skill.name),
                (true, Some(folder)) => this.service.remove_download(folder, &item),
                (true, None) => return,
            };
            this.skill_changed(result, cx);
        };
        self.ask(title, about, "Delete skill", work, window, cx);
    }

    /// How a server is, under its name.
    fn state(
        &self,
        entry: &McpServer,
        status: Option<&Status>,
        cloud: Option<InCloud>,
        cx: &App,
    ) -> Div {
        let theme = cx.theme();
        let line = |text: String| div().truncate().child(text);
        match status {
            _ if entry.shadowed => line("Yours of the same name starts instead".into()),
            _ if entry.server.disabled => line(match connectors::of(&entry.server) {
                Some(connector) if !entry.project => connector.about.into(),
                _ => entry.server.describe(),
            }),
            _ if !entry.trusted => line("It does not start until you trust it".into()),
            None | Some(Status::Starting) => waits("Starting…"),
            Some(Status::Ready(tools)) => {
                let tools = match tools.len() {
                    1 => "1 tool".into(),
                    many => format!("{many} tools"),
                };
                line(match cloud {
                    Some(cloud) => format!("{tools}, {}", cloud.brief()),
                    None => tools,
                })
            }
            Some(Status::SignIn) => h_flex()
                .gap(px(6.))
                .child(theme::dot(theme.warning))
                .child("Needs you to sign in"),
            // What went wrong is shown whole.
            Some(Status::Failed(why)) => {
                const SAID: &str = "Not working.";
                let head = HighlightStyle {
                    color: Some(theme.danger),
                    font_weight: Some(FontWeight::MEDIUM),
                    ..Default::default()
                };
                let (why, _) = failure(&entry.name, why);
                let text = StyledText::new(format!("{SAID} {why}"))
                    .with_highlights([(0..SAID.len(), head)]);
                div().text_color(theme.foreground).child(text)
            }
        }
    }

    fn render_server(&self, entry: &McpServer, cx: &Context<Self>) -> Div {
        let McpServer {
            name,
            server,
            project,
            trusted,
            shadowed,
            signed_in,
        } = entry;
        let project = *project;
        let id = |what: &str| SharedString::from(format!("{what}-{}-{name}", project as u8));
        // A project's server is never shown as the service it claims to be.
        let connector = connectors::of(server).filter(|_| !project);
        let title = connector.map_or_else(|| visible(name), |one| one.title_of(server));
        let tile = match connector {
            Some(connector) => logo_tile(connector, cx),
            None if server.command.is_some() => icon_tile(Extra::SquareTerminal, cx),
            None => icon_tile(Extra::Plug, cx),
        };
        let starts = *trusted && !shadowed && !server.disabled;
        let status = self.status_of(name).filter(|_| starts);
        let cloud = self.in_cloud(entry, status.as_ref());
        let finishing = self.finishing(name, cx).filter(|_| !project);
        let at = (project, name.clone());
        let open = self.open.contains(&at);

        let chevron = match open {
            true => IconName::ChevronDown,
            false => IconName::ChevronRight,
        };
        let word = match () {
            () if *shadowed => Some("Not used"),
            () if server.disabled => Some("Off"),
            () if !trusted => Some("Not trusted"),
            () => None,
        };
        let about = match finishing {
            Some(_) => waits("Finish in your browser"),
            None => self.state(entry, status.as_ref(), cloud, cx),
        };
        let said = words(
            title.clone(),
            word.map(|word| state(word, cx))
                .into_iter()
                .chain([theme::icon(chevron, cx).into_any_element()]),
            about,
            cx,
        );

        let needs_sign_in = matches!(status, Some(Status::SignIn)) && finishing.is_none();
        let sign_in = needs_sign_in.then(|| {
            let (name, server) = (name.clone(), server.clone());
            Button::new(id("sign-in"))
                .small()
                .outline()
                .label("Sign in")
                .accessibility_label(format!("Sign in to {title}"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.sign_in(name.clone(), server.clone(), cx);
                }))
        });
        let trust = (project && !trusted).then(|| {
            let name = name.clone();
            Button::new(id("trust"))
                .small()
                .outline()
                .label("Trust…")
                .accessibility_label(format!("Trust {title}"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.trusting = Some(name.clone());
                    cx.notify();
                }))
        });
        let distrust = (project && *trusted).then(|| {
            let name = name.clone();
            Button::new(id("distrust"))
                .small()
                .ghost()
                .text_color(cx.theme().muted_foreground)
                .label("Stop trusting")
                .accessibility_label(format!("Stop trusting {title}"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let Some(folder) = this.folder.clone() else {
                        return;
                    };
                    let result = this.service.trust_mcp_server(&folder, &name, None);
                    this.change(result, cx);
                }))
        });
        let toggle = (!project).then(|| {
            let name = name.clone();
            Switch::new(id("switch"))
                .small()
                .checked(!server.disabled)
                .accessibility_label(format!("Enable {title}"))
                .tooltip(match server.disabled {
                    true => "Turn on",
                    false => "Turn off",
                })
                .on_click(cx.listener(move |this, on: &bool, _, cx| {
                    let result = this.service.switch_mcp_server(&name, *on);
                    this.change(result, cx);
                }))
        });
        let menu = (!project).then(|| {
            let page = cx.weak_entity();
            let (name, server, signed_in) = (name.clone(), server.clone(), *signed_in);
            let (remove, ask, yes) = match connector {
                Some(_) => ("Disconnect…", "Disconnect", "Disconnect"),
                None => ("Remove…", "Remove", "Remove server"),
            };
            let ask = format!("{ask} {title}?");
            Button::new(id("more"))
                .small()
                .ghost()
                .icon(theme::icon(IconName::Ellipsis, cx))
                .accessibility_label(format!("More for {title}"))
                .tooltip("More")
                .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                    let (again, gone, more) = (page.clone(), page.clone(), page.clone());
                    let (name, server, ask) = (name.clone(), server.clone(), ask.clone());
                    let (removed, beside) = (name.clone(), name.clone());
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
                    .when_some(connector, |menu, connector| {
                        let another = PopupMenuItem::new("Connect another account…");
                        menu.item(another.on_click(move |_, window, cx| {
                            let beside = beside.clone();
                            more.update(cx, |this, cx| {
                                this.ask_account(connector, beside, window, cx)
                            })
                            .ok();
                        }))
                        .separator()
                    })
                    .item(
                        PopupMenuItem::new(remove)
                            .danger()
                            .on_click(move |_, window, cx| {
                                let (ask, removed) = (ask.clone(), removed.clone());
                                let work = move |this: &mut Self, cx: &mut Context<Self>| {
                                    let result = this.service.remove_mcp_server(&removed);
                                    this.change(result, cx);
                                };
                                let about = "The agent can’t use its tools any more.";
                                gone.update(cx, |this, cx| {
                                    this.ask(ask, about, yes, work, window, cx)
                                })
                                .ok();
                            }),
                    )
                })
        });
        let row = settings::row().child(tile).child(said).child(
            settings::buttons()
                .gap(px(8.))
                .children(finishing)
                .children(sign_in)
                .children(trust)
                .children(distrust)
                .children(toggle)
                .children(menu),
        );
        let press = Button::new(id("row"))
            .accessibility_label(format!("Details of {title}"))
            .aria_expanded(open)
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.open.remove(&at) {
                    this.open.insert(at.clone());
                }
                cx.notify();
            }));
        let another = self.render_account(name, cx).filter(|_| !project);
        let below = match another {
            _ if self.trusting.as_ref() == Some(name) && project => {
                Some(self.render_trust(name, server, cx))
            }
            Some(another) => Some(another),
            None => open.then(|| self.details(entry, status.as_ref(), cloud, cx)),
        };
        v_flex()
            .child(settings::opens(row, press))
            // Under the words of the row.
            .children(below.map(|below| {
                div()
                    .pl(px(14.) + LOGO + px(10.))
                    .pr(px(14.))
                    .pt(px(2.))
                    .pb(px(14.))
                    .child(below)
            }))
    }

    /// What a server is and has, which its row opens.
    fn details(
        &self,
        entry: &McpServer,
        status: Option<&Status>,
        cloud: Option<InCloud>,
        cx: &Context<Self>,
    ) -> Div {
        let theme = cx.theme();
        let McpServer { name, server, .. } = entry;
        let id = |what: &str| SharedString::from(format!("{what}-{}-{name}", entry.project as u8));
        let fact = |name: &'static str, value: Div| {
            h_flex()
                .items_start()
                .gap(px(12.))
                .child(
                    theme::note(cx)
                        .flex_none()
                        .w(px(60.))
                        .line_height(px(18.))
                        .child(name),
                )
                .child(value.flex_1().min_w_0())
        };
        let what = match server.command {
            Some(_) => "Command",
            None => "Address",
        };
        let line = theme::mono(cx).child(theme::unbroken(&server.describe()));
        let cloud = cloud.map(|cloud| {
            let button = match cloud {
                InCloud::SignIn => {
                    let (name, server) = (name.clone(), server.clone());
                    Some(
                        Button::new(id("cloud-in"))
                            .label("Sign in for the cloud")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.sign_in_for_cloud(name.clone(), server.clone(), cx);
                            })),
                    )
                }
                InCloud::SignedIn => self.addresses.get(name).cloned().map(|url| {
                    Button::new(id("cloud-out"))
                        .label("Sign out of the cloud")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.sign_out_of_cloud(url.clone(), cx)
                        }))
                }),
                _ => None,
            };
            let said = div()
                .text_size(theme::SMALL)
                .line_height(px(18.))
                .child(cloud.about());
            let button = button.map(|button| h_flex().child(button.small().outline()));
            fact("Cloud", v_flex().gap(px(8.)).child(said).children(button))
        });
        let more = match status {
            Some(Status::Ready(tools)) if !tools.is_empty() => {
                let tools = tools.iter().map(|(tool, about)| {
                    v_flex().child(theme::mono(cx).child(tool.clone())).child(
                        theme::note(cx)
                            .line_height(px(17.))
                            .line_clamp(2)
                            .text_ellipsis()
                            .child(about.clone()),
                    )
                });
                let list = v_flex()
                    .id(id("tools"))
                    .w_full()
                    .max_h(px(320.))
                    .overflow_y_scroll()
                    .p(px(10.))
                    .gap(px(10.))
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme::well(cx))
                    .children(tools);
                Some(fact("Tools", div().child(list)))
            }
            Some(Status::Failed(why)) => {
                let (_, file) = failure(name, why);
                let text = match self.logs.get(name) {
                    Some(log) => theme::block(id("log"), log.clone(), px(220.), cx),
                    None => theme::note(cx)
                        .line_height(px(18.))
                        .child("It wrote nothing before it stopped."),
                };
                let show = file.map(|file| {
                    let show = Button::new(id("show-log"))
                        .small()
                        .outline()
                        .label("Show in Finder")
                        .on_click(move |_, _, cx| cx.reveal_path(&file));
                    h_flex().child(show)
                });
                Some(fact("Log", v_flex().gap(px(8.)).child(text).children(show)))
            }
            _ => None,
        };
        v_flex()
            .gap(px(8.))
            .child(fact(what, line))
            .children(cloud)
            .children(more)
    }

    /// What the user has to know before a project's server may start.
    fn render_trust(&self, name: &str, server: &Server, cx: &Context<Self>) -> Div {
        let what = match server.command {
            Some(_) => {
                "This runs the command below whenever a run in this folder starts. It runs outside \
                 the gratefulagents sandbox, with your permissions, so it can do anything you can. \
                 Trust it only if you trust this project."
            }
            None => {
                "Runs in this folder will connect to the address below and send it what the agent \
                 asks. Trust it only if you trust this project."
            }
        };
        let (trusted, as_it_is) = (name.to_owned(), server.clone());
        let yes = Button::new("trust-yes")
            .small()
            .primary()
            .label("Trust and start it")
            .on_click(cx.listener(move |this, _, _, cx| {
                let Some(folder) = this.folder.clone() else {
                    return;
                };
                let service = &this.service;
                let result = service.trust_mcp_server(&folder, &trusted, Some(&as_it_is));
                this.change(result, cx);
            }));
        let no = Button::new("trust-no")
            .small()
            .ghost()
            .label("Cancel")
            .on_click(cx.listener(|this, _, _, cx| {
                this.trusting = None;
                cx.notify();
            }));
        v_flex()
            .gap(px(10.))
            .child(div().text_sm().line_height(px(20.)).child(what))
            .child(theme::block(
                "trust-config",
                server.settings().into(),
                px(440.),
                cx,
            ))
            .child(h_flex().gap(px(8.)).child(yes).child(no))
    }

    /// The form for a server that is in no directory.
    fn render_form(&self, cx: &Context<Self>) -> Stateful<Div> {
        let field = |name: &'static str, input: &Entity<InputState>| {
            settings::field(name).child(Input::new(input).aria_label(name))
        };
        let about = format!(
            "A command runs outside the gratefulagents sandbox, with your permissions, whenever a \
             run starts. If it needs a key, ask the agent to set it up instead: you type the key \
             into a hidden field. Or edit {}, where a value can name a variable as ${{NAME}}.",
            short(&self.service.mcp_file())
        );
        let add = Button::new("add")
            .small()
            .primary()
            .label("Add server")
            .on_click(cx.listener(|this, _, window, cx| this.add(window, cx)));
        let cancel = Button::new("add-no")
            .small()
            .ghost()
            .label("Cancel")
            .on_click(cx.listener(|this, _, window, cx| this.close_form(window, cx)));
        settings::section("Add an MCP server", "", None, cx)
            .child(
                h_flex()
                    .flex_wrap()
                    .items_end()
                    .gap(px(12.))
                    .child(div().w(px(180.)).child(field("Name", &self.name)))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(240.))
                            .child(field("Command or address", &self.target)),
                    ),
            )
            .child(
                theme::note(cx)
                    .max_w(px(600.))
                    .line_height(px(17.))
                    .child(about),
            )
            .child(h_flex().gap(px(8.)).child(add).child(cancel))
            .id("add-form")
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    this.close_form(window, cx);
                }
            }))
    }

    /// The commands that run outside the sandbox without asking.
    fn render_rules(&self, cx: &Context<Self>) -> Option<Div> {
        let folder = self.folder.clone().filter(|_| !self.rules.is_empty())?;
        let about = format!(
            "They run outside the sandbox without asking, in runs in {}.",
            short(&folder)
        );
        let rows = self.rules.iter().enumerate().map(|(at, rule)| {
            let (folder, gone) = (folder.clone(), rule.clone());
            let remove = Button::new(("remove-rule", at))
                .small()
                .ghost()
                .icon(theme::icon(IconName::Close, cx))
                .accessibility_label(format!("Remove {}", rule.shown()))
                .tooltip("Ask about it again")
                .on_click(cx.listener(move |this, _, _, cx| {
                    let result = this.service.remove_rule(&folder, &gone);
                    this.change(result, cx);
                }));
            exact(rule.shown(), cx)
                .when(rule.free, |row| row.child(state("No sandbox at all", cx)))
                .child(remove)
        });
        let parts = settings::section("Commands always allowed", about, None, cx);
        Some(parts.child(settings::rows(rows, cx)))
    }

    /// The names of the keys the user typed in.
    fn render_values(&self, cx: &Context<Self>) -> Option<Div> {
        if self.values.is_empty() {
            return None;
        }
        let rows = self.values.iter().map(|name| {
            let forget = name.clone();
            let button = Button::new(SharedString::from(format!("forget-{name}")))
                .small()
                .ghost()
                .text_color(cx.theme().muted_foreground)
                .label("Forget")
                .accessibility_label(format!("Forget {name}"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let result = this.service.save_values(&[(forget.clone(), None)]);
                    this.change(result, cx);
                }));
            exact(format!("${{{}}}", visible(name)), cx).child(button)
        });
        let parts = settings::section(
            "Keys you typed in",
            "Kept for you alone, apart from the settings. Your servers use them as ${NAME}; the \
             agent never sees them.",
            None,
            cx,
        );
        Some(parts.child(settings::rows(rows, cx)))
    }

    fn show(&mut self, next: Shown, window: &mut Window, cx: &mut Context<Self>) {
        if (next == Shown::Skills) != (self.shown == Shown::Skills) {
            // Don't send an existing local plugin query to an external service.
            self.search.update(cx, |field, cx| {
                field.set_value("", window, cx);
                let hint = match next {
                    Shown::Skills => "Search skills.sh or paste a skill link",
                    _ => "Search",
                };
                field.set_placeholder(hint, window, cx);
            });
            self.adding = false;
        }
        self.shown = next;
        self.scroll.set_offset(Point::default());
        self.search_skills(cx);
    }

    fn toolbar(&self, cx: &Context<Self>) -> Div {
        let at = Shown::EACH.iter().position(|(one, _)| *one == self.shown);
        let tabs = TabBar::new("shown")
            .segmented()
            .selected_index(at.unwrap_or_default())
            .children(Shown::EACH.map(|(_, label)| Tab::new().label(label)))
            .on_click(cx.listener(|this, at: &usize, window, cx| {
                this.show(Shown::EACH[*at].0, window, cx)
            }));
        let search = Input::new(&self.search)
            .prefix(theme::icon(IconName::Search, cx).small())
            .aria_label("Search plugins")
            .cleanable(true);
        h_flex()
            .flex_wrap()
            .gap(px(12.))
            .child(div().flex_1().min_w(px(180.)).child(search))
            .child(tabs)
    }

    fn overview(&self, cx: &Context<Self>) -> Div {
        let search = self.search.read(cx).value().trim().to_lowercase();
        let found = |texts: &[&str]| {
            let mut texts = texts.iter().map(|text| text.to_lowercase());
            search.is_empty() || texts.any(|text| text.contains(&search))
        };
        let (connectors, skills) = (self.shown != Shown::Skills, self.shown != Shown::Connectors);
        let (mut servers, mut own, mut project) = (Vec::new(), Vec::new(), Vec::new());
        for entry in self.servers.iter().filter(|_| connectors) {
            let known = connectors::of(&entry.server).filter(|_| !entry.project);
            let (title, about) = known.map_or(("", ""), |one| (one.title, one.about));
            if found(&[&entry.name, title, about, &entry.server.describe()]) {
                let rows = match entry.project {
                    true => &mut project,
                    false => &mut servers,
                };
                rows.push(self.render_server(entry, cx));
            }
        }
        for (all, theirs) in [(&self.skills, false), (&self.project_skills, true)] {
            for entry in all.iter().filter(|_| skills) {
                let repo = entry.source.as_ref().map_or("", |source| source.repo());
                if found(&[&entry.skill.name, &entry.skill.description, repo]) {
                    let rows = match theirs {
                        true => &mut project,
                        false => &mut own,
                    };
                    rows.push(self.render_skill(entry, theirs, cx));
                }
            }
        }
        let directory: Vec<_> = connectors::ALL
            .iter()
            .filter(|one| {
                let have = |entry: &McpServer| !entry.project && one.is(&entry.server);
                connectors
                    && !self.servers.iter().any(have)
                    && found(&[one.title, one.by, one.about])
            })
            .map(|one| self.render_connector(one, cx))
            .collect();

        let online = self.shown == Shown::Skills;
        let none = servers.is_empty()
            && own.is_empty()
            && project.is_empty()
            && directory.is_empty()
            && !online;
        let nothing = none.then(|| {
            let query = self.search.read(cx).value();
            settings::section(
                format!("Nothing matches “{}”", query.trim()),
                "Any other MCP server can be added with Add server.",
                None,
                cx,
            )
        });
        // What is not there is only said where nothing was looked for.
        let part = |name: &'static str, rows: Vec<Div>, empty: &'static str| {
            let part = settings::section(name, "", None, cx);
            match (rows.is_empty(), search.is_empty()) {
                (true, true) => Some(part.child(theme::note(cx).child(empty))),
                (true, false) => None,
                (false, _) => Some(part.child(settings::rows(rows, cx))),
            }
        };
        let servers = connectors.then(|| {
            let empty = "None yet. Connect a service below, or ask the agent to.";
            part("Your connectors", servers, empty)
        });
        let own = skills.then(|| {
            let empty = match online {
                true => "None yet. Choose one below, or ask the agent to make one.",
                false => "None yet. Find one under Skills, or ask the agent to make one.",
            };
            part("Your skills", own, empty)
        });
        let project = (!project.is_empty()).then(|| {
            let folder = match online {
                true => &self.skill_folder,
                false => &self.folder,
            };
            let folder = folder.as_deref().map(short).unwrap_or_default();
            let about = format!("Used only for runs in {folder}.");
            settings::section("In this project", about, None, cx).child(settings::rows(project, cx))
        });
        let directory = (!directory.is_empty()).then(|| {
            settings::section(
                "Connect a service",
                "Sign in on its own page. There is no key to copy.",
                None,
                cx,
            )
            .child(settings::rows(directory, cx))
        });
        let quiet = search.is_empty();
        v_flex()
            .gap(px(32.))
            .children(nothing)
            .children(servers.flatten())
            .children(own.flatten())
            .children(project)
            .when(online, |parts| parts.child(self.render_discover(cx)))
            .children(directory)
            .when(quiet && self.shown == Shown::All, |parts| {
                parts.children(self.render_rules(cx))
            })
            .when(quiet && connectors, |parts| {
                parts.children(self.render_values(cx))
            })
    }
}

impl Render for PluginsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = div().size_full().track_focus(&self.focus);
        if let Some(review) = self.render_review(cx) {
            return page.child(review);
        }
        let (about, action) = match self.shown {
            Shown::Skills => (
                "Skills give the agent instructions for specific tasks. It uses them when they \
                 match, or you can type $ in chat to choose one.",
                Button::new("skill-link")
                    .outline()
                    .label("Add from a link…")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.search.update(cx, |field, cx| field.focus(window, cx));
                        this.open_link(cx);
                    })),
            ),
            _ => (
                match self.in_cloud {
                    Some(_) => {
                        "What the agent can use besides its own tools, in every run on this Mac \
                         and in the cloud. The reviewer checks each call it makes."
                    }
                    None => {
                        "What the agent can use besides its own tools, in every run on this Mac. \
                         The reviewer checks each call it makes."
                    }
                },
                Button::new("add-server")
                    .primary()
                    .icon(IconName::Plus)
                    .label("Add server")
                    .disabled(self.adding)
                    .on_click(cx.listener(|this, _, window, cx| this.open_form(window, cx))),
            ),
        };
        let error = self.error.clone().map(|error| {
            let close = cx.listener(|this, _, _, cx| {
                this.error = None;
                cx.notify();
            });
            theme::problem("plugins-error", error, close, cx)
        });
        let top = v_flex()
            .gap(px(12.))
            .child(self.toolbar(cx))
            .children(error);
        let parts = settings::pane("Plugins", about, Some(action.small()), cx)
            .child(top)
            .children(self.adding.then(|| self.render_form(cx)))
            .child(self.overview(cx));
        page.child(settings::scroll("plugins", &self.scroll, parts))
    }
}

/// What a row says: its name, with what there is to say of that `beside` it,
/// and under it how it is or what it does.
fn words(
    name: impl Into<SharedString>,
    beside: impl IntoIterator<Item = AnyElement>,
    about: impl IntoElement,
    cx: &App,
) -> Div {
    let name = div()
        .min_w_0()
        .truncate()
        .text_sm()
        .line_height(px(20.))
        .font_medium()
        .child(name.into());
    v_flex()
        .flex_1()
        .min_w_0()
        .gap(px(2.))
        .child(h_flex().gap(px(6.)).child(name).children(beside))
        .child(theme::note(cx).line_height(px(17.)).child(about))
}

/// Whose it is, beside its name.
fn beside(text: String, cx: &App) -> Div {
    theme::note(cx).min_w_0().truncate().child(text)
}

/// How it is, in a word beside its name.
fn state(word: &'static str, cx: &App) -> AnyElement {
    theme::chip(word, cx.theme().muted_foreground, cx).into_any_element()
}

/// What is not done yet.
fn waits(text: &'static str) -> Div {
    h_flex()
        .gap(px(6.))
        .child(Spinner::new().xsmall())
        .child(text)
}

/// A row with a command or a name to be read letter by letter.
fn exact(text: String, cx: &App) -> Div {
    let text = theme::mono(cx)
        .flex_1()
        .min_w_0()
        .child(theme::unbroken(&text));
    settings::row().pr(px(6.)).py(px(7.)).child(text)
}

/// Why the server `name` does not work, as a sentence, and where its log is,
/// which the runner says in the same breath.
fn failure(name: &str, why: &str) -> (String, Option<PathBuf>) {
    let why = runner_core::words::quoted(why);
    let end = format!("mcp-{name}.log");
    let (said, rest) = why.split_once("; see ").unwrap_or((&why, ""));
    let (log, cause) = match rest.split_once(&*end) {
        Some((folder, cause)) => (Some(format!("{folder}{end}").into()), cause),
        None => (None, rest),
    };
    let mut said = format!("{said}{cause}");
    if let Some(first) = said.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    if !said.ends_with('.') {
        said.push('.');
    }
    (said, log)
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
        .border_1()
        .border_color(cx.theme().border)
        .bg(white())
        .child(
            svg()
                .path(format!("connectors/{}.svg", connector.name))
                .size(px(16.))
                .text_color(rgb(color)),
        )
        .into_any_element()
}

fn icon_tile(icon: impl Into<Icon>, cx: &App) -> AnyElement {
    theme::tile(cx)
        .child(theme::icon(icon, cx).small())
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
    use std::path::Path;

    use super::{connectors, failure, logo};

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

    #[test]
    fn a_failure_is_told_without_the_path_of_its_log() {
        let log = "/home/me/logs/mcp-db.log";
        let told = |why: &str| failure("db", &why.replace("LOG", log));
        let (said, file) = told("its command was not found; see LOG");
        assert_eq!(said, "Its command was not found.");
        assert_eq!(file.as_deref(), Some(Path::new(log)));
        let (said, file) = told("it did not start; see LOG: the connection was closed");
        assert_eq!(said, "It did not start: the connection was closed.");
        assert_eq!(file.as_deref(), Some(Path::new(log)));
        assert_eq!(told("it stopped"), ("It stopped.".into(), None));
    }
}
