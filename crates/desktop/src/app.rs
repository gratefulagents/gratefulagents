//! The main window: runs on the left, the chosen one on the right.

use std::path::PathBuf;

use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::empty::{Empty, EmptyContent, EmptyDescription, EmptyHeader, EmptyTitle};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::sidebar::{
    Sidebar, SidebarCollapsible, SidebarFooter, SidebarGroup, SidebarHeader, SidebarMenu,
    SidebarMenuItem,
};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, TitleBar, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::chatgpt::{DEFAULT_MODEL, SignInMethod, SignInPrompt};
use runner_core::mode::Mode;
use service::{Run, Service, Status};

use crate::mcp::McpPage;
use crate::mode::{self, NextMode};
use crate::transcript::{Answered, Transcript};

pub struct App {
    service: Service,
    runs: Vec<Run>,
    /// The run being shown, or none while writing a new one.
    shown: Option<Entity<Transcript>>,
    /// The MCP settings, when they are shown instead.
    mcp: Option<Entity<McpPage>>,
    _answers: Option<Subscription>,
    /// The folder for the next new run.
    folder: Option<PathBuf>,
    /// The mode for the next new run: the one last chosen.
    mode: Mode,
    composer: Entity<TextareaState>,
    sign_in: SignIn,
    error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
    _runs: Task<()>,
}

enum SignIn {
    Out,
    /// Waiting for the user. Dropping the task gives up.
    Waiting {
        prompt: Option<SignInPrompt>,
        _task: Task<()>,
    },
    In,
}

impl App {
    pub fn new(service: Service, window: &mut Window, cx: &mut Context<Self>) -> Self {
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
                    InputEvent::Change => cx.notify(),
                    _ => {}
                },
            );
        composer.update(cx, |composer, cx| composer.focus(window, cx));
        mode::bind_keys(cx);

        let mut updates = service.watch_runs();
        let runs = cx.spawn(async move |this, cx| {
            while let Some(runs) = updates.recv().await {
                let shown = this.update(cx, |this, cx| {
                    if this.folder.is_none() {
                        this.folder = runs.first().map(|run| PathBuf::from(&run.workspace));
                    }
                    this.runs = runs;
                    cx.notify();
                });
                if shown.is_err() {
                    return;
                }
            }
        });
        let sign_in = if service.login().is_signed_in() {
            SignIn::In
        } else {
            SignIn::Out
        };
        Self {
            service,
            runs: Vec::new(),
            shown: None,
            mcp: None,
            _answers: None,
            folder: None,
            mode: Mode::default(),
            composer,
            sign_in,
            error: None,
            _subscriptions: vec![subscription],
            _runs: runs,
        }
    }

    fn shown_run(&self, cx: &gpui_kit::App) -> Option<&Run> {
        let id = &self.shown.as_ref()?.read(cx).run;
        self.runs.iter().find(|run| run.id == *id)
    }

    /// The shown run's mode, or the one a new run would get.
    fn shown_mode(&self, cx: &gpui_kit::App) -> Mode {
        self.shown_run(cx).map_or(self.mode, |run| run.mode)
    }

    fn next_mode(&mut self, cx: &mut Context<Self>) {
        let mode = self.shown_mode(cx).next();
        self.mode = mode;
        let shown = self.shown.as_ref().map(|shown| shown.read(cx).run.clone());
        if let Some(run) = shown.and_then(|id| self.runs.iter_mut().find(|run| run.id == id)) {
            // Shown at once; the list of runs catches up.
            run.mode = mode;
            let (service, id) = (self.service.clone(), run.id.clone());
            self.start(async move { service.set_mode(&id, mode).await }, cx);
        }
        cx.notify();
    }

    fn show(&mut self, run: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.mcp = None;
        self.shown = run.map(|run| cx.new(|cx| Transcript::new(&self.service, run, cx)));
        self._answers = self.shown.as_ref().map(|shown| {
            cx.subscribe(shown, |this, shown, event: &Answered, cx| {
                let service = this.service.clone();
                let run = shown.read(cx).run.clone();
                let Answered { call_id, answer } = event;
                let (call_id, answer) = (call_id.clone(), *answer);
                this.start(
                    async move { service.answer(&run, &call_id, answer).await },
                    cx,
                );
            })
        });
        self.error = None;
        let placeholder = if self.shown.is_some() {
            "Send a message"
        } else {
            "Describe a task"
        };
        self.composer.update(cx, |composer, cx| {
            composer.set_placeholder(placeholder, window, cx);
            composer.focus(window, cx);
        });
        cx.notify();
    }

    /// Do something in the background, and show it if it fails.
    fn start(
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
    fn done<T>(&mut self, result: anyhow::Result<T>, cx: &mut Context<Self>) -> Option<T> {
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
        if text.trim().is_empty() || !matches!(self.sign_in, SignIn::In) {
            return;
        }
        let service = self.service.clone();
        let work = match &self.shown {
            Some(shown) => {
                let run = shown.read(cx).run.clone();
                shown.update(cx, |shown, cx| shown.scroll_to_end(cx));
                let text = text.clone();
                tokio::spawn(async move {
                    service.send_message(&run, &text).await?;
                    anyhow::Ok(None)
                })
            }
            None => {
                let Some(folder) = self.folder.clone() else {
                    self.choose_folder(cx);
                    return;
                };
                let (text, mode) = (text.clone(), self.mode);
                tokio::spawn(async move {
                    let run = service.create_run(&folder, DEFAULT_MODEL, mode, &text);
                    Ok(Some(run.await?.id))
                })
            }
        };
        // Cleared now so typing can go on, and given back if sending fails.
        self.composer
            .update(cx, |composer, cx| composer.set_value("", window, cx));
        cx.spawn_in(window, async move |this, cx| {
            let sent = work.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                if sent.is_err() && this.composer.read(cx).value().is_empty() {
                    this.composer
                        .update(cx, |composer, cx| composer.set_value(text, window, cx));
                }
                if let Some(Some(run)) = this.done(sent, cx) {
                    this.show(Some(run), window, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn choose_folder(&mut self, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Work in This Folder".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(chosen) = chosen.await else { return };
            this.update(cx, |this, cx| {
                if let Some(Some(folder)) = this.done(chosen, cx) {
                    this.folder = folder.into_iter().next();
                }
            })
            .ok();
        })
        .detach();
    }

    fn start_sign_in(&mut self, method: SignInMethod, cx: &mut Context<Self>) {
        let login = self.service.login().clone();
        let (sender, mut prompts) = tokio::sync::mpsc::unbounded_channel();
        let work = tokio::spawn(async move {
            let shown = move |prompt| drop(sender.send(prompt));
            login.sign_in(method, shown).await
        });
        // Giving up must also stop the work and free the port it listens on.
        let stop = Abort(work.abort_handle());
        let task = cx.spawn(async move |this, cx| {
            let _stop = stop;
            while let Some(shown) = prompts.recv().await {
                this.update(cx, |this, cx| {
                    if let SignIn::Waiting { prompt, .. } = &mut this.sign_in {
                        *prompt = Some(shown);
                    }
                    cx.notify();
                })
                .ok();
            }
            let result = match work.await {
                Ok(result) => result.map_err(anyhow::Error::from),
                Err(error) => Err(error.into()),
            };
            this.update(cx, |this, cx| {
                let signed_in = this.done(result, cx).is_some();
                this.sign_in = if signed_in { SignIn::In } else { SignIn::Out };
            })
            .ok();
        });
        self.error = None;
        self.sign_in = SignIn::Waiting {
            prompt: None,
            _task: task,
        };
        cx.notify();
    }

    fn sign_out(&mut self, cx: &mut Context<Self>) {
        let login = self.service.login().clone();
        let work = tokio::spawn(async move { login.sign_out().await });
        cx.spawn(async move |this, cx| {
            let result = match work.await {
                Ok(result) => result.map_err(anyhow::Error::from),
                Err(error) => Err(error.into()),
            };
            this.update(cx, |this, cx| {
                if this.done(result, cx).is_some() {
                    this.sign_in = SignIn::Out;
                }
            })
            .ok();
        })
        .detach();
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let shown = self.shown.as_ref().map(|shown| shown.read(cx).run.clone());
        let items = self.runs.iter().map(|run| {
            let id = run.id.clone();
            let status = run.status;
            SidebarMenuItem::new(run.title.clone())
                .id(SharedString::from(run.id.clone()))
                .active(shown.as_ref() == Some(&run.id))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.show(Some(id.clone()), window, cx);
                }))
                .suffix(move |_, cx| match status {
                    Status::Running => Spinner::new().xsmall().into_any_element(),
                    Status::Asking => Icon::new(IconName::Bell)
                        .xsmall()
                        .text_color(cx.theme().warning)
                        .into_any_element(),
                    Status::Failed => Icon::new(IconName::CircleX)
                        .xsmall()
                        .text_color(cx.theme().danger)
                        .into_any_element(),
                    Status::Interrupted | Status::Limit => Icon::new(IconName::CircleAlert)
                        .xsmall()
                        .text_color(cx.theme().warning)
                        .into_any_element(),
                    Status::Done | Status::Stopped => div().into_any_element(),
                })
        });
        Sidebar::new("runs")
            .collapsible(SidebarCollapsible::None)
            .w(px(260.))
            .header(
                SidebarHeader::new().child(
                    Button::new("new-run")
                        .w_full()
                        .outline()
                        .icon(IconName::Plus)
                        .label("New run")
                        .on_click(cx.listener(|this, _, window, cx| this.show(None, window, cx))),
                ),
            )
            .child(SidebarGroup::new("Runs").child(SidebarMenu::new().children(items)))
            .footer(
                SidebarFooter::new().child(
                    v_flex()
                        .items_start()
                        .gap_1()
                        .child(
                            Button::new("mcp")
                                .ghost()
                                .small()
                                .icon(IconName::Network)
                                .label("MCP servers")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    let (service, folder) =
                                        (this.service.clone(), this.folder.clone());
                                    this.mcp = Some(
                                        cx.new(|cx| McpPage::new(service, folder, window, cx)),
                                    );
                                    cx.notify();
                                })),
                        )
                        .when(matches!(self.sign_in, SignIn::In), |this| {
                            this.child(
                                Button::new("sign-out")
                                    .ghost()
                                    .small()
                                    .label("Sign out of ChatGPT")
                                    .on_click(cx.listener(|this, _, _, cx| this.sign_out(cx))),
                            )
                        }),
                ),
            )
    }

    fn render_sign_in(&self, cx: &mut Context<Self>) -> AnyElement {
        let (title, description, actions) = match &self.sign_in {
            SignIn::Waiting { prompt, .. } => {
                let cancel = Button::new("cancel").label("Cancel").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.sign_in = SignIn::Out;
                        cx.notify();
                    },
                ));
                let actions = h_flex().gap_2().child(cancel);
                let open = |url: &str, label: &'static str| {
                    let url = url.to_owned();
                    Button::new("open-page")
                        .primary()
                        .label(label)
                        .on_click(move |_, _, cx| cx.open_url(&url))
                };
                match prompt {
                    Some(SignInPrompt::Page { url, opened }) => (
                        "Finish signing in".into(),
                        if *opened {
                            "Continue in your browser, then come back here.".into()
                        } else {
                            "Open the sign-in page to continue.".into()
                        },
                        actions.child(open(url, "Open the page")),
                    ),
                    Some(SignInPrompt::Code { url, code }) => (
                        SharedString::from(format!("Enter {code}")),
                        SharedString::from(format!("Type this code at {url}, on any device.")),
                        actions.child(open(url, "Open the page")),
                    ),
                    None => ("Signing in".into(), "Contacting ChatGPT…".into(), actions),
                }
            }
            SignIn::Out | SignIn::In => (
                "Sign in to start".into(),
                "Grateful uses your ChatGPT plan. The sign-in is kept on this computer.".into(),
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("use-code")
                            .label("Use a code")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.start_sign_in(SignInMethod::DeviceCode, cx);
                            })),
                    )
                    .child(
                        Button::new("sign-in")
                            .primary()
                            .label("Sign in with ChatGPT")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.start_sign_in(SignInMethod::Browser, cx);
                            })),
                    ),
            ),
        };
        Empty::new()
            .header(
                EmptyHeader::new()
                    .title(EmptyTitle::new().child(title))
                    .description(EmptyDescription::new().child(description)),
            )
            .content(EmptyContent::new().child(actions))
            .into_any_element()
    }

    fn render_composer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (doing, working) = match self.shown_run(cx) {
            Some(run) if run.status == Status::Running => ("Working…", Some(run.id.clone())),
            Some(run) if run.status == Status::Asking => {
                ("Waiting for your answer", Some(run.id.clone()))
            }
            _ => ("", None),
        };
        let empty = self.composer.read(cx).value().trim().is_empty();
        let folder = match &self.shown {
            Some(_) => None,
            None => Some(
                self.folder
                    .as_ref()
                    .map_or("Choose a folder".into(), |folder| {
                        SharedString::from(short(folder))
                    }),
            ),
        };
        let left = match folder {
            Some(folder) => Button::new("folder")
                .ghost()
                .small()
                .icon(IconName::Folder)
                .label(folder)
                .on_click(cx.listener(|this, _, _, cx| this.choose_folder(cx)))
                .into_any_element(),
            None => div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(doing)
                .into_any_element(),
        };
        let (name, icon, allows) = mode::shown(self.shown_mode(cx));
        let change_mode = Button::new("mode")
            .ghost()
            .small()
            .icon(icon)
            .label(name)
            .tooltip("Change mode (Shift+Tab)")
            .on_click(cx.listener(|this, _, _, cx| this.next_mode(cx)));
        v_flex()
            .w_full()
            .max_w(px(780.))
            .mx_auto()
            .px_6()
            .pt_2()
            .pb_4()
            .gap_2()
            .child(
                v_flex()
                    .w_full()
                    .gap_1()
                    .p_2()
                    .rounded(cx.theme().radius_lg)
                    .border_1()
                    .border_color(cx.theme().border)
                    .child(
                        div()
                            .key_context(mode::CONTEXT)
                            .on_action(cx.listener(|this, _: &NextMode, _, cx| this.next_mode(cx)))
                            .child(Textarea::new(&self.composer).appearance(false)),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .child(h_flex().gap_1().child(change_mode).child(left))
                            .child(
                                h_flex()
                                    .gap_2()
                                    .children(working.map(|run| {
                                        Button::new("stop").small().label("Stop").on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                let service = this.service.clone();
                                                let run = run.clone();
                                                this.start(
                                                    async move { service.cancel_run(&run).await },
                                                    cx,
                                                );
                                            }),
                                        )
                                    }))
                                    .child(
                                        Button::new("send")
                                            .primary()
                                            .small()
                                            .icon(IconName::ArrowUp)
                                            .tooltip("Send")
                                            .disabled(empty)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.send(window, cx);
                                            })),
                                    ),
                            ),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(allows),
            )
    }
}

impl Render for App {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title = match self.shown_run(cx) {
            _ if self.mcp.is_some() => h_flex().text_sm().child("MCP servers"),
            Some(run) => h_flex()
                .min_w_0()
                .gap_2()
                .text_sm()
                .child(div().truncate().child(run.title.clone()))
                .child(
                    div()
                        .flex_none()
                        .text_color(cx.theme().muted_foreground)
                        .child(short(&PathBuf::from(&run.workspace))),
                ),
            None => h_flex().text_sm().child("New run"),
        };
        let signed_in = matches!(self.sign_in, SignIn::In);
        let main = match (&self.mcp, &self.shown) {
            (Some(mcp), _) => mcp.clone().into_any_element(),
            (None, Some(shown)) => shown.clone().into_any_element(),
            (None, None) if signed_in => Empty::new()
                .header(
                    EmptyHeader::new()
                        .title(EmptyTitle::new().child("What should get done?"))
                        .description(
                            EmptyDescription::new().child("Choose a folder and describe the task."),
                        ),
                )
                .into_any_element(),
            (None, None) => self.render_sign_in(cx),
        };
        let composing = signed_in && self.mcp.is_none();
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(TitleBar::new().child(title))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .child(self.render_sidebar(cx))
                    .child(
                        v_flex()
                            .h_full()
                            .flex_1()
                            .min_w_0()
                            .child(v_flex().flex_1().min_h_0().justify_center().child(main))
                            .children(self.error.clone().map(|error| {
                                div().px_6().child(Alert::error("error", error).on_close(
                                    cx.listener(|this, _, _, cx| {
                                        this.error = None;
                                        cx.notify();
                                    }),
                                ))
                            }))
                            .when(composing, |this| this.child(self.render_composer(cx)))
                            .when(
                                !signed_in && self.shown.is_some() && self.mcp.is_none(),
                                |this| this.child(div().h(px(180.)).child(self.render_sign_in(cx))),
                            ),
                    ),
            )
    }
}

/// `path` with the home folder as `~`.
pub(crate) fn short(path: &std::path::Path) -> String {
    std::env::home_dir()
        .and_then(|home| Some(format!("~/{}", path.strip_prefix(home).ok()?.display())))
        .unwrap_or_else(|| path.display().to_string())
}

pub(crate) struct Abort(pub(crate) tokio::task::AbortHandle);

impl Drop for Abort {
    fn drop(&mut self) {
        self.0.abort();
    }
}
