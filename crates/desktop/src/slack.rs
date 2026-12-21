//! This Mac and the cloud each have their own Slack connection. Only the
//! selected one has a form, and it never follows a change of destination.

mod choices;
mod editor;

use std::time::Duration;

use api::slack::{Check, Probe, Status, Update};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Selectable as _, Sizable as _, StyledExt as _,
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use service::Service;

use crate::cloud::{Cloud, Reach, State};
use crate::github::Repos;
use crate::runs::Place;
use crate::{settings, theme};
use editor::Editor;

pub(crate) struct OpenCloud;

const SEPARATE_APPS: &str =
    "Don’t use the same Slack app on this Mac and in Cloud. Messages can go to either.";

enum Target {
    Mac(Service),
    Cloud(api::Client),
}

impl Target {
    async fn status(&self) -> api::Result<Status> {
        match self {
            Self::Mac(service) => service.slack().await,
            Self::Cloud(client) => client.slack().await,
        }
    }
}

#[derive(Default)]
struct Snapshot {
    status: Option<Status>,
    reading: bool,
    error: Option<SharedString>,
}

fn first_place(mac: Option<&Status>, cloud: Option<&Status>) -> Place {
    if mac.is_none_or(|s| s.config.is_none()) && cloud.is_some_and(|s| s.config.is_some()) {
        Place::Cloud
    } else {
        Place::Here
    }
}

// Check the other destination with a read only, never with the form's
// credentials. Keep its last known app ID if it has gone offline.
struct Other {
    target: Option<Target>,
    known: String,
}

impl Other {
    async fn app_id(self) -> String {
        if let Some(target) = self.target
            && let Ok(Ok(status)) =
                tokio::time::timeout(Duration::from_secs(4), target.status()).await
        {
            return configured_app(&status).to_owned();
        }
        self.known
    }
}

fn configured_app(status: &Status) -> &str {
    if status.config.is_some() {
        &status.app_id
    } else {
        ""
    }
}

fn separate(other: &str, app_id: &str, token: &str) -> api::Result<()> {
    // Some app tokens include the app ID. When possible, stop before even
    // opening a test socket. The ID Slack returns is the definitive check.
    if !other.is_empty() && (other == app_id || token.split('-').any(|part| part == other)) {
        return Err(api::Error::new(
            api::Code::BadRequest,
            "This Slack app is already set up on the other destination. Disconnect it there first or use a different app.",
        ));
    }
    Ok(())
}

enum Reply {
    Tested(Check),
    Changed(Status),
}

pub(crate) struct Integrations {
    service: Service,
    state: State,
    repos: Entity<Repos>,
    mac: Snapshot,
    cloud: Snapshot,
    selected: Option<Place>,
    editor: Option<Editor>,
    scroll: ScrollHandle,
    busy: bool,
    confirming: bool,
    note: Option<SharedString>,
    problem: Option<SharedString>,
    generation: u64,
    _watching: Task<()>,
}

impl EventEmitter<OpenCloud> for Integrations {}

impl Integrations {
    pub(crate) fn new(
        service: Service,
        cloud: Cloud,
        repos: Entity<Repos>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut states = cloud.state();
        let state = states.borrow().clone();
        let watching = cx.spawn_in(window, async move |this, cx| {
            loop {
                let state = states.borrow_and_update().clone();
                let updated = this.update_in(cx, |this, window, cx| {
                    let switched = this.state.server != state.server;
                    let back = this.state.reach != Reach::Answering;
                    if switched {
                        this.generation += 1;
                        this.cloud = Snapshot::default();
                        if this.selected == Some(Place::Cloud) {
                            this.busy = false;
                            this.reset();
                        }
                    }
                    this.state = state;
                    if this.selected.is_none() {
                        if this.mac.status.is_none() && this.mac.error.is_none() {
                            this.read(Place::Here, window, cx);
                        }
                        this.read(Place::Cloud, window, cx);
                        this.choose_first();
                    } else if !this.busy && this.editor.is_none() && !this.confirming {
                        let reconnect = this.place() == Place::Cloud && (switched || back);
                        if reconnect || (this.problem.is_none() && this.current().error.is_none()) {
                            this.load(window, cx);
                        }
                    }
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
                // With no server there are no cloud ticks to follow the socket.
                tokio::select! {
                    changed = states.changed() => if changed.is_err() { break; },
                    () = cx.background_executor().timer(Duration::from_secs(5)) => {}
                }
            }
        });
        Self {
            service,
            state,
            repos,
            mac: Snapshot::default(),
            cloud: Snapshot::default(),
            selected: None,
            editor: None,
            scroll: ScrollHandle::new(),
            busy: false,
            confirming: false,
            problem: None,
            note: None,
            generation: 0,
            _watching: watching,
        }
    }

    fn choose_first(&mut self) {
        if self.selected.is_some() || self.mac.reading {
            return;
        }
        let waiting = self.cloud.reading
            || (self.state.server.is_some() && self.state.reach == Reach::Checking);
        if !waiting || self.mac.status.as_ref().is_some_and(|s| s.config.is_some()) {
            self.selected = Some(first_place(
                self.mac.status.as_ref(),
                self.cloud.status.as_ref(),
            ));
        }
    }

    fn place(&self) -> Place {
        self.selected.unwrap_or(Place::Here)
    }

    fn current(&self) -> &Snapshot {
        match self.place() {
            Place::Here => &self.mac,
            Place::Cloud => &self.cloud,
        }
    }

    fn snapshot(&mut self, place: Place) -> &mut Snapshot {
        match place {
            Place::Here => &mut self.mac,
            Place::Cloud => &mut self.cloud,
        }
    }

    fn target(&self, place: Place) -> Option<Target> {
        match place {
            Place::Here => Some(Target::Mac(self.service.clone())),
            Place::Cloud if self.state.server.is_some() && self.state.reach == Reach::Answering => {
                self.state.client().map(Target::Cloud)
            }
            Place::Cloud => None,
        }
    }

    fn other(&self) -> Other {
        let (place, snapshot) = match self.place() {
            Place::Here => (Place::Cloud, &self.cloud),
            Place::Cloud => (Place::Here, &self.mac),
        };
        Other {
            target: self.target(place),
            known: snapshot
                .status
                .as_ref()
                .map_or("", configured_app)
                .to_owned(),
        }
    }

    fn available(&self) -> bool {
        self.target(self.place()).is_some()
    }

    fn reset(&mut self) {
        self.scroll.set_offset(Point::default());
        self.editor = None;
        self.confirming = false;
        self.problem = None;
        self.note = None;
    }

    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.busy && self.editor.is_none() && !self.confirming {
            self.problem = None;
            self.read(self.place(), window, cx);
        }
    }

    fn read(&mut self, place: Place, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.target(place) else {
            return;
        };
        let snapshot = self.snapshot(place);
        if snapshot.reading {
            return;
        }
        snapshot.reading = true;
        snapshot.error = None;
        let generation = self.generation;
        let work = tokio::spawn(async move { target.status().await });
        cx.spawn_in(window, async move |this, cx| {
            let result = work.await.unwrap_or_else(|_| Err(failed()));
            this.update(cx, |this, cx| {
                if place == Place::Cloud && generation != this.generation {
                    return;
                }
                let snapshot = this.snapshot(place);
                snapshot.reading = false;
                match result {
                    Ok(status) => {
                        let changed = snapshot
                            .status
                            .as_ref()
                            .is_some_and(|s| s.version != status.version);
                        snapshot.status = Some(status);
                        if changed && this.place() == place {
                            this.note = None;
                        }
                    }
                    Err(error) => snapshot.error = Some(problem(place, error, false)),
                }
                this.choose_first();
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn work<F, Fut>(&mut self, window: &mut Window, cx: &mut Context<Self>, start: F)
    where
        F: FnOnce(Target) -> Fut,
        Fut: Future<Output = api::Result<Reply>> + Send + 'static,
    {
        if self.busy || self.current().reading {
            return;
        }
        let place = self.place();
        if self
            .editor
            .as_ref()
            .is_some_and(|editor| editor.place != place)
        {
            return;
        }
        let Some(target) = self.target(place) else {
            return;
        };
        self.busy = true;
        self.problem = None;
        let generation = self.generation;
        let work = tokio::spawn(start(target));
        cx.spawn_in(window, async move |this, cx| {
            let result = work.await.unwrap_or_else(|_| Err(failed()));
            this.update_in(cx, |this, window, cx| {
                if this.place() != place || (place == Place::Cloud && this.generation != generation)
                {
                    return;
                }
                this.busy = false;
                match result {
                    Ok(Reply::Changed(status)) => {
                        this.reset();
                        if status.config.is_none() {
                            this.note =
                                Some("Disconnected. Your existing runs are unchanged.".into());
                        }
                        this.snapshot(place).status = Some(status);
                    }
                    Ok(Reply::Tested(check)) => {
                        let config = this
                            .current()
                            .status
                            .as_ref()
                            .and_then(|s| s.config.clone())
                            .unwrap_or_default();
                        if let Some(editor) = &mut this.editor {
                            let source = match place {
                                Place::Here => choices::Source::Folders(this.service.clone()),
                                Place::Cloud => choices::Source::GitHub(this.repos.clone()),
                            };
                            editor.verified(check, &config, source, window, cx);
                            this.scroll.set_offset(Point::default());
                        } else {
                            if let Some(status) = &mut this.snapshot(place).status {
                                status.owner_name.clone_from(&check.owner_name);
                                status.workspace.clone_from(&check.workspace);
                                status.app_id = check.app_id;
                                status.bot_id = check.bot_id;
                                status.channels = check.channels;
                            }
                            this.note = Some(
                                format!(
                                    "Verified {} in {}. The bot can reach your DMs.",
                                    check.owner_name, check.workspace
                                )
                                .into(),
                            );
                        }
                    }
                    Err(error) => {
                        this.note = None;
                        this.problem = Some(problem(place, error, this.editor.is_some()));
                        this.confirming = false;
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(status) = &self.current().status else {
            return;
        };
        let request = if let Some(editor) = &self.editor {
            editor.probe(status, cx)
        } else {
            let Some(config) = &status.config else { return };
            Probe {
                version: status.version,
                owner: config.owner.clone(),
                ..Probe::default()
            }
        };
        let app_id = configured_app(status).to_owned();
        let other = self.other();
        self.note = None;
        self.work(window, cx, move |target| async move {
            let used = other.app_id().await;
            separate(&used, &app_id, &request.tokens.app)?;
            let check = match target {
                Target::Mac(service) => service.check_slack(&request).await?,
                Target::Cloud(client) => client.check_slack(&request).await?,
            };
            separate(&used, &check.app_id, "")?;
            Ok(Reply::Tested(check))
        });
    }

    fn save(
        &mut self,
        update: Update,
        app_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let other = self.other();
        self.work(window, cx, move |target| async move {
            // The other installation may have changed since the test.
            separate(&other.app_id().await, &app_id, &update.tokens.app)?;
            match target {
                Target::Mac(service) => service.save_slack(&update).await,
                Target::Cloud(client) => client.save_slack(&update).await,
            }
            .map(Reply::Changed)
        });
    }

    fn edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || self.current().reading || !self.available() {
            return;
        }
        self.reset();
        if let Some(status) = &self.current().status
            && !status.managed
        {
            self.editor = Some(Editor::new(status, self, window, cx));
        }
        cx.notify();
    }

    fn destinations(&self, cx: &Context<Self>) -> Div {
        let button = |place, id: &'static str, label: &'static str, icon| {
            Button::new(id)
                .small()
                .ghost()
                .icon(icon)
                .label(label)
                .selected(self.selected == Some(place))
                .disabled(self.busy)
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.busy || this.selected == Some(place) {
                        return;
                    }
                    this.reset();
                    this.selected = Some(place);
                    this.load(window, cx);
                    cx.notify();
                }))
        };
        h_flex()
            .gap_1()
            .child(div().mr_2().text_sm().font_medium().child("Run on"))
            .child(button(
                Place::Here,
                "slack-mac",
                "This Mac",
                settings::here_icon(),
            ))
            .child(button(
                Place::Cloud,
                "slack-cloud",
                "Cloud",
                settings::cloud_icon(),
            ))
    }

    fn cloud_button(&self, cx: &Context<Self>) -> Button {
        Button::new("open-cloud")
            .small()
            .primary()
            .label("Open Cloud settings")
            .on_click(cx.listener(|_, _, _, cx| cx.emit(OpenCloud)))
    }

    fn summary(&self, cx: &Context<Self>) -> Div {
        let snapshot = self.current();
        let status = self.selected.and(snapshot.status.as_ref());
        let local = self.place() == Place::Here;
        let busy = self.busy || snapshot.reading || snapshot.error.is_some();
        let config = status.and_then(|s| s.config.as_ref());
        let managed = status.is_some_and(|s| s.managed);
        let (color, label) = if !self.available() {
            (cx.theme().muted_foreground, "Requires a cloud server")
        } else if snapshot.error.is_some() {
            (cx.theme().muted_foreground, "Status unavailable")
        } else if status.is_none() {
            (
                cx.theme().muted_foreground,
                if busy || self.selected.is_none() {
                    "Checking…"
                } else {
                    "Status unavailable"
                },
            )
        } else if config.is_none() {
            (cx.theme().muted_foreground, "Not connected")
        } else if status.is_some_and(|s| s.connected) {
            (cx.theme().success, "Connected")
        } else {
            (cx.theme().warning, "Waiting for Slack…")
        };
        let mut header = h_flex().gap_3().child(slack_mark(cx)).child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(2.))
                .child(div().text_size(px(15.)).font_semibold().child("Slack"))
                .child(
                    h_flex()
                        .gap(px(7.))
                        .child(theme::dot(color))
                        .child(theme::note(cx).child(label)),
                ),
        );
        if !self.available() {
            header = header.child(self.cloud_button(cx));
        } else if !managed && status.is_some() {
            header = header.child(
                Button::new("setup-slack")
                    .small()
                    .disabled(busy)
                    .when(config.is_none(), |b| b.primary())
                    .when(config.is_some(), |b| b.outline())
                    .label(if config.is_some() {
                        "Edit settings"
                    } else {
                        "Connect Slack"
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.edit(window, cx))),
            );
        }
        let mut body = v_flex().gap(px(16.)).child(header);
        if self.selected.is_none() {
            return body;
        }
        if local {
            body = body.child(theme::note(cx).line_height(px(18.)).child(
                "Only you can start runs. gratefulagents runs in the background while this Mac is awake. Slack tokens stay in Keychain. No server or public URL is needed.",
            ));
        }
        if !self.available() || config.is_none() {
            if local {
                return body;
            }
            let why = match (&self.state.server, &self.state.reach) {
                (None, _) => {
                    "Connect a gratefulagents server first. It keeps working when this Mac sleeps. Local runs stay on this Mac."
                }
                (_, Reach::Refused(_)) => {
                    "Your server refused this Mac. Check the installation token in Cloud."
                }
                (_, Reach::Away(_) | Reach::Checking) => {
                    "Waiting for the cloud server. Your settings are unchanged."
                }
                _ => {
                    "Start with your private DMs. You choose which repositories and channels the app can use."
                }
            };
            return body.child(theme::note(cx).line_height(px(18.)).child(why));
        }
        let (Some(status), Some(config)) = (status, config) else {
            return body;
        };
        let line = |title: &'static str, text: String| {
            h_flex()
                .items_start()
                .gap_2()
                .child(theme::note(cx).w(px(100.)).flex_none().child(title))
                .child(div().min_w_0().flex_1().text_size(px(13.)).child(text))
        };
        let owner = if status.owner_name.is_empty() || status.owner_name == config.owner {
            config.owner.clone()
        } else {
            format!("{} · {}", status.owner_name, config.owner)
        };
        let channels = if config.channels.is_empty() {
            "Private DMs only".to_owned()
        } else {
            format!(
                "{} · {}",
                channel_names(config, &status.channels),
                if config.direct {
                    "Direct replies"
                } else {
                    "Review drafts first"
                }
            )
        };
        body =
            body.child(div().h_px().bg(cx.theme().border))
                .child(
                    v_flex()
                        .gap_2()
                        .child(line(
                            "Workspace",
                            format!("{} · {}", status.workspace, config.team),
                        ))
                        .child(line("Owner", owner))
                        .child(line(
                            "Repositories",
                            config.repos.join(if local { "\n" } else { ", " }),
                        ))
                        .child(line("Channels", channels))
                        .when(!local && !config.commanders.is_empty(), |list| {
                            list.child(line("Can propose", config.commanders.join(", ")))
                        })
                        .child(line(
                            "Defaults",
                            format!("{} · {}", config.branch, config.model),
                        )),
                )
                .when(managed, |body| {
                    body.child(theme::note(cx).child(
                        "Managed by your server deployment. Change the configuration there.",
                    ))
                });
        if self.confirming && !managed {
            let version = status.version;
            return body.child(div().text_sm().child("Disconnect Slack and forget its tokens and pending requests? Existing runs will continue. This won’t uninstall the Slack app."))
                .child(h_flex().gap_2().child(Button::new("keep-slack").small().outline().label("Cancel").disabled(self.busy)
                    .on_click(cx.listener(|this, _, _, cx| { this.confirming = false; cx.notify(); })))
                    .child(Button::new("disconnect-slack").small().danger().label("Disconnect Slack").disabled(self.busy)
                        .on_click(cx.listener(move |this, _, window, cx| this.work(window, cx, move |target| async move {
                            match target {
                                Target::Mac(service) => service.delete_slack(version).await,
                                Target::Cloud(client) => client.delete_slack(version).await,
                            }.map(Reply::Changed)
                        })))));
        }
        let mut controls = h_flex().gap_2().flex_wrap().child(
            Button::new("test-slack")
                .small()
                .outline()
                .label("Test connection")
                .disabled(busy)
                .on_click(cx.listener(|this, _, window, cx| this.test(window, cx))),
        );
        if !status.app_id.is_empty() {
            let url = format!(
                "https://slack.com/app_redirect?app={}&team={}",
                status.app_id, config.team
            );
            controls = controls.child(
                Button::new("open-slack")
                    .small()
                    .outline()
                    .label("Open in Slack")
                    .on_click(move |_, _, cx| cx.open_url(&url)),
            );
        }
        body.child(controls.when(!managed, |row| {
            row.child(
                Button::new("ask-disconnect-slack")
                    .small()
                    .ghost()
                    .label("Disconnect…")
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.confirming = true;
                        this.note = None;
                        cx.notify();
                    })),
            )
        }))
    }
}

fn failed() -> api::Error {
    api::Error::new(api::Code::Internal, "Could not finish the Slack request.")
}

fn problem(place: Place, error: api::Error, editing: bool) -> SharedString {
    match error.code {
        api::Code::NotFound if place == Place::Cloud => {
            "Update your gratefulagents server to manage Slack in Settings.".into()
        }
        api::Code::Conflict if editing => {
            "Settings changed. Cancel this edit to reload them.".into()
        }
        api::Code::Conflict => "Settings changed. Refresh to see the latest version.".into(),
        api::Code::Unreachable if place == Place::Cloud => {
            "No reply from the server. Refresh to check what was saved before trying again.".into()
        }
        _ => error.message.into(),
    }
}

fn channel_names(config: &api::slack::Config, channels: &[api::slack::Channel]) -> String {
    config
        .channels
        .iter()
        .map(|id| {
            channels
                .iter()
                .find(|c| &c.id == id)
                .map(|c| format!("#{}", c.name))
                .unwrap_or_else(|| id.clone())
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn slack_mark(cx: &App) -> Div {
    let mark: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="black">
        <rect x="7" width="4.5" height="11.5" rx="2.25"/><path d="M4.5 11.5H2.25A2.25 2.25 0 1 1 4.5 9.25Z"/>
        <rect x="12.5" y="7" width="11.5" height="4.5" rx="2.25"/><path d="M12.5 4.5V2.25A2.25 2.25 0 1 1 14.75 4.5Z"/>
        <rect x="12.5" y="12.5" width="4.5" height="11.5" rx="2.25"/><path d="M19.5 12.5H21.75A2.25 2.25 0 1 1 19.5 14.75Z"/>
        <rect y="12.5" width="11.5" height="4.5" rx="2.25"/><path d="M11.5 19.5V21.75A2.25 2.25 0 1 1 9.25 19.5Z"/>
    </svg>"#;
    theme::tile(cx)
        .size(px(40.))
        .rounded(px(9.))
        .bg(cx.theme().background)
        .child(
            svg()
                .data(mark)
                .size(px(22.))
                .text_color(cx.theme().foreground),
        )
}

impl Render for Integrations {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(editor) = &self.editor {
            return editor.render(self, cx);
        }
        let refresh = self.available().then(|| {
            Button::new("refresh-slack")
                .small()
                .ghost()
                .icon(theme::icon(IconName::RefreshCw, cx))
                .label("Refresh")
                .disabled(
                    self.busy
                        || self.current().reading
                        || self.confirming
                        || self.selected.is_none(),
                )
                .on_click(cx.listener(|this, _, window, cx| this.load(window, cx)))
        });
        let card = v_flex()
            .w_full()
            .p(px(18.))
            .rounded(px(10.))
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().sidebar)
            .gap_3()
            .child(self.summary(cx))
            .children(
                self.problem
                    .as_ref()
                    .or(self.current().error.as_ref())
                    .cloned()
                    .map(|s| theme::note(cx).text_color(cx.theme().danger).child(s)),
            )
            .children(self.note.clone().map(|s| theme::note(cx).child(s)));
        let mut parts = settings::pane(
            "Integrations",
            "Start runs, review changes and answer approval requests from Slack.",
            refresh,
            cx,
        )
        .child(
            v_flex()
                .gap_3()
                .child(self.destinations(cx))
                .child(card)
                .child(theme::note(cx).line_height(px(18.)).child(SEPARATE_APPS)),
        );
        if self.current().status.as_ref().is_some_and(|s| s.connected) && self.available() {
            parts = parts.child(theme::note(cx).child(
                "Send !help in your DM with gratefulagents, or open its Home tab to see your runs.",
            ));
        }
        settings::scroll("integrations-scroll", &self.scroll, parts)
    }
}

#[cfg(test)]
mod tests {
    use api::slack::{Config, Status};

    use super::{Other, Place, configured_app, first_place, separate};

    #[test]
    fn prefer_cloud_only_if_it_has_the_only_saved_connection() {
        let empty = Status::default();
        let configured = Status {
            config: Some(Config::default()),
            managed: true,
            ..Status::default()
        };
        assert_eq!(first_place(Some(&empty), None), Place::Here);
        assert_eq!(first_place(Some(&empty), Some(&empty)), Place::Here);
        assert_eq!(first_place(Some(&empty), Some(&configured)), Place::Cloud);
        assert_eq!(
            first_place(Some(&configured), Some(&configured)),
            Place::Here
        );
    }

    #[tokio::test]
    async fn an_offline_connection_still_reserves_its_app_not_its_workspace() {
        let mut status = Status {
            app_id: "A123".into(),
            config: Some(Config::default()),
            ..Status::default()
        };
        let other = Other {
            target: None,
            known: configured_app(&status).to_owned(),
        };
        let used = other.app_id().await;
        assert!(separate(&used, "", "xapp-1-A123-fake").is_err());
        assert!(separate(&used, "A123", "").is_err());
        assert!(separate(&used, "A1234", "xapp-1-A1234-fake").is_ok());
        status.config = None;
        assert!(separate(configured_app(&status), "A123", "").is_ok());
    }
}
