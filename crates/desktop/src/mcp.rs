//! The MCP settings: the user's servers and the project's, how each is, and
//! what tools it offers.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::mcp::{Server, Servers, Status};
use runner_core::tools::visible;
use service::{McpServer, Service, project_file};

use crate::app::{Abort, short};

pub struct McpPage {
    service: Service,
    /// The project whose servers are shown with the user's own.
    folder: Option<PathBuf>,
    servers: Vec<McpServer>,
    /// The names of the values the user typed in for `${NAME}`s.
    values: Vec<String>,
    /// The servers, started to see how they are.
    checked: Arc<Servers>,
    /// Servers whose tools are shown.
    open: HashSet<String>,
    /// The project server the user is about to trust.
    trusting: Option<String>,
    /// The server being signed in to, and the page to do it on.
    signing_in: Option<(String, Option<String>, Task<()>)>,
    name: Entity<InputState>,
    target: Entity<InputState>,
    error: Option<SharedString>,
    _checking: Task<()>,
}

impl McpPage {
    pub fn new(
        service: Service,
        folder: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Name"));
        let target = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Command to run, or https:// address")
        });
        let mut page = Self {
            service,
            folder,
            servers: Vec::new(),
            values: Vec::new(),
            checked: Arc::default(),
            open: HashSet::new(),
            trusting: None,
            signing_in: None,
            name,
            target,
            error: None,
            _checking: Task::ready(()),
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
        self.reload(cx);
    }

    fn add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.name.read(cx).value().trim().to_owned();
        let target = self.target.read(cx).value().trim().to_owned();
        let server = if target.starts_with("https://") || target.starts_with("http://") {
            Some(Server::url(target))
        } else {
            words(&target)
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
            for input in [&self.name, &self.target] {
                input.update(cx, |input, cx| input.set_value("", window, cx));
            }
        }
        self.change(added, cx);
    }

    fn sign_in(&mut self, name: String, server: Server, cx: &mut Context<Self>) {
        let service = self.service.clone();
        let (sender, mut pages) = tokio::sync::mpsc::unbounded_channel();
        let work = tokio::spawn(async move {
            let open = move |page| drop(sender.send(page));
            service.sign_in_mcp_server(&server, open).await
        });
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

    fn render_server(&self, entry: &McpServer, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let McpServer {
            name,
            server,
            project,
            trusted,
            shadowed,
            ..
        } = entry;
        let status = self
            .checked
            .status()
            .into_iter()
            .find(|(started, _)| started == name)
            .map(|(_, status)| status)
            .filter(|_| *trusted && !*shadowed && !server.disabled);
        let (icon, state): (AnyElement, SharedString) = match &status {
            _ if *shadowed => (
                dot(theme.muted_foreground),
                "Not used: yours of the same name starts instead".into(),
            ),
            _ if server.disabled => (dot(theme.muted_foreground), "Off".into()),
            _ if !trusted => (
                dot(theme.warning),
                "Not trusted, so it does not start".into(),
            ),
            None | Some(Status::Starting) => (
                Spinner::new().xsmall().into_any_element(),
                "Starting…".into(),
            ),
            Some(Status::Ready(tools)) => (
                dot(theme.success),
                match tools.len() {
                    1 => "Ready · 1 tool".into(),
                    count => format!("Ready · {count} tools").into(),
                },
            ),
            Some(Status::SignIn) => (dot(theme.warning), "Needs you to sign in".into()),
            Some(Status::Failed(why)) => (dot(theme.danger), format!("Failed: {why}").into()),
        };
        let id = |what: &str| SharedString::from(format!("{what}-{}-{name}", *project as u8));
        let open = self.open.contains(name);
        let tools = match &status {
            Some(Status::Ready(tools)) if !tools.is_empty() => Some(tools.clone()),
            _ => None,
        };
        let actions =
            h_flex()
                .flex_none()
                .gap_2()
                .when(matches!(status, Some(Status::SignIn)), |this| {
                    let (name, server) = (name.clone(), server.clone());
                    this.child(
                        Button::new(id("sign-in"))
                            .small()
                            .primary()
                            .label("Sign in")
                            .disabled(self.signing_in.is_some())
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
                    let (switched, removed) = (name.clone(), name.clone());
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
                    .child(
                        Button::new(id("remove"))
                            .small()
                            .ghost()
                            .label("Remove")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let result = this.service.remove_mcp_server(&removed);
                                this.change(result, cx);
                            })),
                    )
                });
        let toggle = name.clone();
        let header = h_flex()
            .id(id("row"))
            .w_full()
            .gap_3()
            .px_3()
            .py_2()
            .when(tools.is_some(), |this| {
                this.role(Role::Button)
                    .aria_label(format!("Tools of {name}"))
                    .aria_expanded(open)
                    .tab_index(0)
                    .hover(|row| row.bg(cx.theme().list_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.open.remove(&toggle) {
                            this.open.insert(toggle.clone());
                        }
                        cx.notify();
                    }))
            })
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().font_medium().text_sm().child(visible(name)))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(server.describe()),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(icon)
                            .child(div().min_w_0().truncate().child(state))
                            .when(tools.is_some(), |this| {
                                this.child(
                                    Icon::new(if open {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    })
                                    .xsmall(),
                                )
                            }),
                    ),
            )
            .child(actions);

        let trusting = (self.trusting.as_ref() == Some(name)).then(|| {
            let (name, server) = (name.clone(), server.clone());
            let config = server.settings();
            let what = match server.command {
                Some(_) => {
                    "This runs the command below whenever a run in this folder starts. \
                            It runs outside Grateful's sandbox, with your permissions, so it can \
                            do anything you can. Trust it only if you trust this project."
                }
                None => {
                    "Runs in this folder will connect to the address below and send it \
                         what the agent asks. Trust it only if you trust this project."
                }
            };
            v_flex()
                .gap_2()
                .px_3()
                .py_3()
                .border_t_1()
                .border_color(theme.border)
                .child(div().text_sm().child(what))
                .child(
                    div()
                        .p_2()
                        .rounded(theme.radius)
                        .bg(theme.muted)
                        .font_family(theme.mono_font_family.clone())
                        .text_xs()
                        .child(config),
                )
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

        v_flex()
            .w_full()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .child(header)
            .children(trusting)
            .when(open, |this| {
                this.children(tools.map(|tools| {
                    v_flex()
                        .id(id("tools"))
                        .max_h(px(320.))
                        .overflow_y_scroll()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .border_t_1()
                        .border_color(theme.border)
                        .children(tools.into_iter().map(|(tool, description)| {
                            v_flex()
                                .child(
                                    div()
                                        .font_family(theme.mono_font_family.clone())
                                        .text_xs()
                                        .child(tool),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .text_ellipsis()
                                        .line_clamp(2)
                                        .child(description),
                                )
                        }))
                }))
            })
            .into_any_element()
    }
}

impl Render for McpPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (own, project): (Vec<_>, Vec<_>) = self.servers.iter().partition(|s| !s.project);
        let own: Vec<AnyElement> = own.iter().map(|s| self.render_server(s, cx)).collect();
        let project: Vec<AnyElement> = project.iter().map(|s| self.render_server(s, cx)).collect();
        let theme = cx.theme();
        let heading = |text: SharedString, file: String| {
            v_flex()
                .gap_1()
                .child(div().text_sm().font_medium().child(text))
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(file),
                )
        };
        let signing_in = self.signing_in.as_ref().map(|(name, page, _)| {
            let page = page.clone();
            h_flex()
                .gap_2()
                .text_sm()
                .child(Spinner::new().xsmall())
                .child(format!("Signing in to {name}. Finish in your browser."))
                .children(page.map(|page| {
                    Button::new("open-sign-in")
                        .small()
                        .label("Open the page again")
                        .on_click(move |_, _, cx| cx.open_url(&page))
                }))
                .child(
                    Button::new("cancel-sign-in")
                        .small()
                        .ghost()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.signing_in = None;
                            cx.notify();
                        })),
                )
        });
        let empty = |text: &'static str| {
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(text)
        };
        div().id("mcp").size_full().overflow_y_scroll().child(
            v_flex()
                .w_full()
                .max_w(px(780.))
                .mx_auto()
                .px_6()
                .py_6()
                .gap_6()
                .child(
                    v_flex()
                        .gap_2()
                        .child(div().text_lg().font_semibold().child("MCP servers"))
                        .child(div().text_sm().text_color(theme.muted_foreground).child(
                            "A server gives the agent more tools. A server that is a \
                                     command runs outside Grateful's sandbox, with your \
                                     permissions. The agent asks you before each call, unless you \
                                     allow that tool for the rest of a run.",
                        )),
                )
                .children(self.error.clone().map(|error| {
                    Alert::error("mcp-error", error).on_close(cx.listener(|this, _, _, cx| {
                        this.error = None;
                        cx.notify();
                    }))
                }))
                .children(signing_in)
                .child(
                    v_flex()
                        .gap_3()
                        .child(heading("Yours".into(), short(&self.service.mcp_file())))
                        .when(own.is_empty(), |this| this.child(empty("None yet.")))
                        .children(own),
                )
                .when(!self.values.is_empty(), |this| {
                    this.child(
                        v_flex()
                            .gap_3()
                            .child(heading(
                                "Values you typed in".into(),
                                "Kept for you alone, apart from the settings. Your servers use \
                                 them as ${NAME}; the agent never sees them."
                                    .into(),
                            ))
                            .children(self.values.iter().map(|name| {
                                let forget = name.clone();
                                h_flex()
                                    .w_full()
                                    .gap_3()
                                    .px_3()
                                    .py_2()
                                    .rounded(theme.radius)
                                    .border_1()
                                    .border_color(theme.border)
                                    .child(
                                        div()
                                            .flex_1()
                                            .font_family(theme.mono_font_family.clone())
                                            .text_xs()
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
                            })),
                    )
                })
                .children(self.folder.as_ref().map(|folder| {
                    v_flex()
                        .gap_3()
                        .child(heading(
                            format!("This project’s, in {}", short(folder)).into(),
                            short(&project_file(folder)),
                        ))
                        .when(project.is_empty(), |this| this.child(empty("None.")))
                        .children(project)
                }))
                .child(
                    v_flex()
                        .gap_3()
                        .child(div().text_sm().font_medium().child("Add a server"))
                        .child(
                            h_flex()
                                .gap_2()
                                .child(div().w(px(160.)).child(Input::new(&self.name)))
                                .child(div().flex_1().child(Input::new(&self.target)))
                                .child(Button::new("add").primary().label("Add").on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.add(window, cx);
                                    }),
                                )),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(format!(
                                    "A command runs outside Grateful's sandbox, with your \
                                     permissions, whenever a run starts. To give it environment \
                                     variables or headers, edit {}. Values can name a variable \
                                     as ${{NAME}} instead of holding a secret.",
                                    short(&self.service.mcp_file())
                                )),
                        ),
                ),
        )
    }
}

fn dot(color: Hsla) -> AnyElement {
    div()
        .flex_none()
        .size(px(8.))
        .rounded_full()
        .bg(color)
        .into_any_element()
}

/// A command line split into words, with quotes keeping spaces in one.
fn words(line: &str) -> Vec<String> {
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
