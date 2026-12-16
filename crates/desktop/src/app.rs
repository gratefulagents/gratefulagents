//! The main window: runs on the left, the chosen one on the right.

use std::path::PathBuf;
use std::time::Duration;

use api::NewRun;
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
use runner_core::chatgpt::{SignInMethod, SignInPrompt};
use runner_core::sandbox;
use service::Status;

use crate::cloud::{self, Reach};
use crate::plugins::PluginsPage;
use crate::repository::Repository;
use crate::runs::{self, Listed, Place, RunId, Runs};
use crate::settings::{self, CloudSettings};
use crate::transcript::{Answered, Transcript};

/// What the agent may do, shown under the message box.
const ALLOWS: &str = if sandbox::ENFORCED {
    "Grateful can read your files and change the ones in this folder. A reviewer model decides when it wants to go further."
} else {
    "Grateful can read your files and change the ones in this folder. A reviewer model decides before it runs any command."
};

/// What the agent does in the cloud, shown under the message box.
const IN_CLOUD: &str = "Grateful works by itself in its own copy of the repository in the cloud. It cannot touch this Mac.";

pub struct App {
    runs: Runs,
    list: Vec<Listed>,
    /// The run being shown, or none while writing a new one.
    shown: Option<Entity<Transcript>>,
    /// Settings, with their title, when they are shown instead.
    page: Option<(SharedString, AnyView)>,
    _answers: Option<Subscription>,
    /// The folder for the next new run here.
    folder: Option<PathBuf>,
    /// Where the next new run works, while a server is set up.
    place: Place,
    repository: Entity<Repository>,
    /// The cloud run last asked for, asked for as itself again if its
    /// reply was lost.
    new_in_cloud: Option<NewRun>,
    /// The server, as last seen.
    cloud: cloud::State,
    /// What became of a message whose reply was lost.
    note: Option<SharedString>,
    /// Finding out whether it arrived, so it is not sent again meanwhile.
    looking: bool,
    composer: Entity<TextareaState>,
    sign_in: SignIn,
    error: Option<SharedString>,
    /// A message the user was told looks like it holds a secret.
    warned: Option<String>,
    _subscriptions: Vec<Subscription>,
    _runs: Task<()>,
    _cloud: Task<()>,
    _note: Task<()>,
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
                    InputEvent::Change => cx.notify(),
                    _ => {}
                },
            );
        composer.update(cx, |composer, cx| composer.focus(window, cx));

        let mut updates = runs.watch();
        let listing = cx.spawn(async move |this, cx| {
            while let Some(list) = updates.recv().await {
                let shown = this.update(cx, |this, cx| {
                    if this.folder.is_none() {
                        this.folder = list.iter().find_map(|run| run.folder.clone());
                    }
                    this.list = list;
                    cx.notify();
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
        let signed_in = match cloud.server {
            Some(_) => cloud.signed_in,
            None => runs.service().login().is_signed_in(),
        };
        let sign_in = if signed_in { SignIn::In } else { SignIn::Out };
        let home = service::default_home().unwrap_or_default();
        let repository = cx.new(|cx| Repository::new(home, window, cx));
        Self {
            runs,
            list: Vec::new(),
            shown: None,
            page: None,
            _answers: None,
            folder: None,
            place: Place::Here,
            repository,
            new_in_cloud: None,
            cloud,
            note: None,
            looking: false,
            composer,
            sign_in,
            error: None,
            warned: None,
            _subscriptions: vec![subscription],
            _runs: listing,
            _cloud: watching,
            _note: Task::ready(()),
        }
    }

    fn cloud_changed(&mut self, state: cloud::State, cx: &mut Context<Self>) {
        if !matches!(self.sign_in, SignIn::Waiting { .. }) {
            let signed_in = match state.server {
                Some(_) => state.signed_in,
                None => self.runs.service().login().is_signed_in(),
            };
            self.sign_in = if signed_in { SignIn::In } else { SignIn::Out };
        }
        if state.server.is_none() {
            self.place = Place::Here;
            let shown = self.shown.as_ref().map(|shown| shown.read(cx).run.place);
            if shown == Some(Place::Cloud) {
                self.shown = None;
            }
        }
        self.cloud = state;
        cx.notify();
    }

    fn shown_run(&self, cx: &gpui_kit::App) -> Option<&Listed> {
        let id = &self.shown.as_ref()?.read(cx).run;
        self.list.iter().find(|run| run.id == *id)
    }

    fn show(&mut self, run: Option<RunId>, window: &mut Window, cx: &mut Context<Self>) {
        self.page = None;
        self.shown = run.map(|run| cx.new(|cx| Transcript::new(&self.runs, run, cx)));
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
        self.error = None;
        self.note = None;
        self.looking = false;
        self._note = Task::ready(());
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
        if text.trim().is_empty() || !matches!(self.sign_in, SignIn::In) || self.looking {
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
        // A message to look for if its reply is lost: the run, what it had
        // saved, and how many of the same were waiting.
        let mut lookout = None;
        let work = match &self.shown {
            Some(shown) => {
                let run = shown.read(cx).run.clone();
                let (after, already) = shown.read(cx).seen(&text);
                lookout = Some((run.clone(), after, already));
                shown.update(cx, |shown, cx| shown.scroll_to_end(cx));
                let text = text.clone();
                tokio::spawn(async move {
                    runs.send_message(&run, &text).await?;
                    anyhow::Ok(None)
                })
            }
            None if self.place == Place::Cloud => {
                let (repo, branch) = self.repository.read(cx).value(cx);
                let prompt = text.trim();
                let new = match self.new_in_cloud.take() {
                    Some(new)
                        if (&*new.repo, &*new.branch, &*new.prompt) == (&repo, &branch, prompt) =>
                    {
                        new
                    }
                    _ => Runs::new_in_cloud(&repo, &branch, prompt),
                };
                if let Err(error) = new.clone().checked() {
                    self.error = Some(error.message.into());
                    cx.notify();
                    return;
                }
                self.new_in_cloud = Some(new.clone());
                tokio::spawn(async move { Ok(Some(runs.create_in_cloud(&new).await?)) })
            }
            None => {
                let Some(folder) = self.folder.clone() else {
                    self.choose_folder(window, cx);
                    return;
                };
                let text = text.clone();
                tokio::spawn(async move { Ok(Some(runs.create_here(&folder, &text).await?)) })
            }
        };
        // Cleared now so typing can go on, and given back if sending fails.
        self.composer
            .update(cx, |composer, cx| composer.set_value("", window, cx));
        cx.spawn_in(window, async move |this, cx| {
            let sent = work.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                if sent.is_err() && this.composer.read(cx).value().is_empty() {
                    let text = text.clone();
                    this.composer
                        .update(cx, |composer, cx| composer.set_value(text, window, cx));
                }
                match (sent, lookout) {
                    (Err(error), Some(lookout)) if runs::lost(&error) => {
                        this.look_for(lookout, text, window, cx);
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
        (run, after, already): (RunId, i64, usize),
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.note = Some(
            "No answer came from the server. Finding out whether your message arrived…".into(),
        );
        self.looking = true;
        let runs = self.runs.clone();
        let wanted = text.clone();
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
                } else if this.composer.read(cx).value().trim() == text.trim() {
                    this.composer
                        .update(cx, |composer, cx| composer.set_value("", window, cx));
                }
                cx.notify();
            })
            .ok();
        });
        cx.notify();
    }

    fn switch_place(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.place = match self.place {
            Place::Here => Place::Cloud,
            Place::Cloud => Place::Here,
        };
        if self.place == Place::Cloud {
            let folder = self.folder.clone();
            self.repository.update(cx, |repository, cx| {
                repository.offer_from(folder, window, cx)
            });
        }
        self.error = None;
        cx.notify();
    }

    fn show_page(&mut self, title: &'static str, page: AnyView, cx: &mut Context<Self>) {
        self.page = Some((title.into(), page));
        cx.notify();
    }

    fn choose_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
                    this.folder = folder.into_iter().next();
                }
            })
            .ok();
        })
        .detach();
    }

    fn start_sign_in(&mut self, method: SignInMethod, cx: &mut Context<Self>) {
        let login = self.runs.service().login().clone();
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
                // A server set up keeps the sign-in from now on.
                this.runs.cloud().check_now();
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
        let (login, cloud) = (
            self.runs.service().login().clone(),
            self.runs.cloud().clone(),
        );
        let connected = self.cloud.server.is_some();
        let work = tokio::spawn(async move {
            match connected {
                true => cloud.sign_out().await,
                false => login.sign_out().await.map(drop).map_err(Into::into),
            }
        });
        cx.spawn(async move |this, cx| {
            let result = work.await.map_err(anyhow::Error::from).flatten();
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
        let items = self.list.iter().map(|run| {
            let id = run.id.clone();
            let status = run.status;
            let in_cloud = run.id.place == Place::Cloud;
            SidebarMenuItem::new(run.title.clone())
                .id(SharedString::from(run.id.id.clone()))
                .active(shown.as_ref() == Some(&run.id))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.show(Some(id.clone()), window, cx);
                }))
                .suffix(move |_, cx| {
                    h_flex()
                        .gap_1p5()
                        .when(in_cloud, |this| this.child(settings::cloud_mark(cx)))
                        .child(status_mark(status, cx))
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
                        .children(settings::reach_line(&self.cloud, cx))
                        .child(
                            Button::new("plugins")
                                .ghost()
                                .small()
                                .icon(gpui_kit::assets::IconName::Plug)
                                .label("Plugins")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    let service = this.runs.service().clone();
                                    let folder = this.folder.clone();
                                    let page =
                                        cx.new(|cx| PluginsPage::new(service, folder, window, cx));
                                    this.show_page("Plugins", page.into(), cx);
                                })),
                        )
                        .child(
                            Button::new("cloud")
                                .ghost()
                                .small()
                                .icon(settings::cloud_icon())
                                .label("Cloud")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    let cloud = this.runs.cloud().clone();
                                    let page = cx.new(|cx| CloudSettings::new(cloud, window, cx));
                                    this.show_page("Cloud", page.into(), cx);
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
                match self.cloud.server {
                    Some(_) => "Grateful uses your ChatGPT plan. The sign-in is kept on your server, for runs here and in the cloud.",
                    None => "Grateful uses your ChatGPT plan. The sign-in is kept on this computer.",
                }
                .into(),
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
        let new_in_cloud = self.shown.is_none() && self.place == Place::Cloud;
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
            _ if new_in_cloud => div().into_any_element(),
            Some(folder) => Button::new("folder")
                .ghost()
                .small()
                .icon(IconName::Folder)
                .label(folder)
                .on_click(cx.listener(|this, _, window, cx| this.choose_folder(window, cx)))
                .into_any_element(),
            None => div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(doing)
                .into_any_element(),
        };
        // Where a new run works, while there is a choice.
        let place = (self.shown.is_none() && self.cloud.server.is_some()).then(|| {
            let (icon, label) = match self.place {
                Place::Here => (settings::here_icon(), "This Mac"),
                Place::Cloud => (settings::cloud_icon(), "Cloud"),
            };
            Button::new("place")
                .ghost()
                .small()
                .icon(icon)
                .label(label)
                .tooltip("Run on this Mac or in the cloud")
                .on_click(cx.listener(|this, _, window, cx| this.switch_place(window, cx)))
        });
        let in_cloud = new_in_cloud
            || self
                .shown_run(cx)
                .is_some_and(|run| run.id.place == Place::Cloud);
        v_flex()
            .w_full()
            .max_w(px(780.))
            .mx_auto()
            .px_6()
            .pt_2()
            .pb_4()
            .gap_2()
            .children(self.render_notes(cx))
            .when(new_in_cloud, |this| this.child(self.repository.clone()))
            .child(
                v_flex()
                    .w_full()
                    .gap_1()
                    .p_2()
                    .rounded(cx.theme().radius_lg)
                    .border_1()
                    .border_color(cx.theme().border)
                    .child(Textarea::new(&self.composer).appearance(false))
                    .child(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .gap_1()
                                    .children(place)
                                    .child(left),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .children(working.map(|run| {
                                        Button::new("stop").small().label("Stop").on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                let runs = this.runs.clone();
                                                let run = run.clone();
                                                this.start(
                                                    async move { runs.cancel(&run).await },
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
                                            .disabled(empty || self.looking)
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
                    .child(if in_cloud { IN_CLOUD } else { ALLOWS }),
            )
    }

    /// Quiet lines above the message box: a server that does not answer, a
    /// message whose reply was lost, and why a run stopped unexpectedly.
    fn render_notes(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme();
        let line = |icon: Icon, color: Hsla, text: SharedString| {
            h_flex()
                .w_full()
                .gap_2()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(icon.xsmall().text_color(color))
                .child(div().flex_1().min_w_0().child(text))
                .into_any_element()
        };
        let run = self.shown_run(cx);
        let in_cloud = run.is_some_and(|run| run.id.place == Place::Cloud);
        let mut notes = Vec::new();
        if in_cloud && matches!(self.cloud.reach, Reach::Away(_)) {
            notes.push(line(
                Icon::new(settings::cloud_off_icon()),
                theme.muted_foreground,
                "The server is not answering. What is shown may be behind; it catches up by itself."
                    .into(),
            ));
        }
        if let Some(note) = &self.note {
            notes.push(line(
                Icon::new(IconName::Info),
                theme.muted_foreground,
                note.clone(),
            ));
        }
        if let Some(run) = run.filter(|run| run.status == Status::Interrupted) {
            let why = match &run.problem {
                Some(problem) => {
                    format!("This run stopped unexpectedly. {problem} Send a message to carry on.")
                }
                None => "This run stopped unexpectedly. Send a message to carry on.".into(),
            };
            notes.push(line(
                Icon::new(IconName::CircleAlert),
                theme.warning,
                why.into(),
            ));
        }
        notes
    }
}

impl Render for App {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title = match self.shown_run(cx) {
            _ if let Some((title, _)) = &self.page => h_flex().text_sm().child(title.clone()),
            Some(run) => h_flex()
                .min_w_0()
                .gap_2()
                .text_sm()
                .child(div().truncate().child(run.title.clone()))
                .child(
                    div()
                        .flex_none()
                        .text_color(cx.theme().muted_foreground)
                        .child(run.source.clone()),
                ),
            None => h_flex().text_sm().child("New run"),
        };
        let signed_in = matches!(self.sign_in, SignIn::In);
        let main = match (&self.page, &self.shown) {
            (Some((_, page)), _) => page.clone().into_any_element(),
            (None, Some(shown)) => shown.clone().into_any_element(),
            (None, None) if signed_in => Empty::new()
                .header(
                    EmptyHeader::new()
                        .title(EmptyTitle::new().child("What should get done?"))
                        .description(EmptyDescription::new().child(match self.place {
                            Place::Here => "Choose a folder and describe the task.",
                            Place::Cloud => {
                                "Give a public repository and branch, and describe the task."
                            }
                        })),
                )
                .into_any_element(),
            (None, None) => self.render_sign_in(cx),
        };
        let composing = signed_in && self.page.is_none();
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
                                !signed_in && self.shown.is_some() && self.page.is_none(),
                                |this| this.child(div().h(px(180.)).child(self.render_sign_in(cx))),
                            ),
                    ),
            )
    }
}

/// How a run in the list says how it is.
fn status_mark(status: Status, cx: &gpui_kit::App) -> AnyElement {
    match status {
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
