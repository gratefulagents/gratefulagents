//! This Mac and the cloud each have their own Slack connection. Only the
//! selected one has a form, and it never follows a change of destination.

mod choices;
mod editor;
mod page;
mod personal;

use std::time::Duration;

use api::slack::{Check, Probe, Status, Update};
use gpui_kit::*;
use service::Service;

use crate::cloud::{Cloud, Reach, State};
use crate::github::Repos;
use crate::manage::Models;
use crate::runs::Place;
use editor::Editor;

pub(crate) struct OpenCloud;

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

    async fn check(self, other: Other, app_id: String, request: Probe) -> api::Result<Check> {
        let used = other.app_id().await;
        separate(&used, &app_id, &request.tokens.app)?;
        let check = match self {
            Self::Mac(service) => service.check_slack(&request).await?,
            Self::Cloud(client) => client.check_slack(&request).await?,
        };
        separate(&used, &check.app_id, "")?;
        Ok(check)
    }
}

#[derive(Default)]
struct Snapshot {
    status: Option<Status>,
    /// Dropped when something newer is known.
    reading: Option<Task<()>>,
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
    models: Entity<Models>,
    mac: Snapshot,
    cloud: Snapshot,
    selected: Option<Place>,
    editor: Option<Editor>,
    personal: Option<personal::Form>,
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
        models: Entity<Models>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&models, |_, _, cx| cx.notify()).detach();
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
            models,
            mac: Snapshot::default(),
            cloud: Snapshot::default(),
            selected: None,
            editor: None,
            personal: None,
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
        if self.selected.is_some() || self.mac.reading.is_some() {
            return;
        }
        let waiting = self.cloud.reading.is_some()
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
        self.personal = None;
        self.confirming = false;
        self.problem = None;
        self.note = None;
    }

    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.busy && self.editor.is_none() && self.personal.is_none() && !self.confirming {
            self.problem = None;
            self.read(Place::Here, window, cx);
            self.read(Place::Cloud, window, cx);
        }
    }

    fn read(&mut self, place: Place, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.target(place) else {
            return;
        };
        if self.snapshot(place).reading.is_some() {
            return;
        }
        let work = tokio::spawn(async move { target.status().await });
        let reading = cx.spawn_in(window, async move |this, cx| {
            let result = work.await.unwrap_or_else(|_| Err(failed()));
            this.update(cx, |this, cx| {
                let snapshot = this.snapshot(place);
                snapshot.reading = None;
                match result {
                    Ok(status) => {
                        let changed = snapshot
                            .status
                            .as_ref()
                            .is_some_and(|s| s.version != status.version);
                        snapshot.status = Some(status);
                        snapshot.error = None;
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
        });
        self.snapshot(place).reading = Some(reading);
        cx.notify();
    }

    fn work<F, Fut>(&mut self, window: &mut Window, cx: &mut Context<Self>, start: F)
    where
        F: FnOnce(Target) -> Fut,
        Fut: Future<Output = api::Result<Reply>> + Send + 'static,
    {
        if self.busy {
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
                        let new = this
                            .current()
                            .status
                            .as_ref()
                            .is_some_and(|s| s.config.is_none());
                        this.reset();
                        if status.config.is_none() {
                            this.note =
                                Some("Disconnected. Your existing runs are unchanged.".into());
                        } else if new {
                            this.note = Some(
                                "Slack is set up. Open it and send gratefulagents a message to start your first run.".into(),
                            );
                        }
                        *this.snapshot(place) = Snapshot {
                            status: Some(status),
                            ..Snapshot::default()
                        };
                    }
                    Ok(Reply::Tested(check)) => {
                        if let Some(editor) = &mut this.editor {
                            editor.checked(check, window, cx);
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
            target
                .check(other, app_id, request)
                .await
                .map(Reply::Tested)
        });
    }

    /// List channels and people for the open form, which stays usable.
    fn list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let place = self.place();
        let (Some(editor), Some(status), Some(target)) =
            (&self.editor, &self.current().status, self.target(place))
        else {
            return;
        };
        let request = editor.probe(status, cx);
        let app_id = configured_app(status).to_owned();
        let work = tokio::spawn(target.check(self.other(), app_id, request));
        // Closing the form drops this with it.
        let reading = cx.spawn_in(window, async move |this, cx| {
            let result = work.await.unwrap_or_else(|_| Err(failed()));
            this.update_in(cx, |this, window, cx| {
                let Some(editor) = &mut this.editor else {
                    return;
                };
                match result {
                    Ok(check) => editor.checked(check, window, cx),
                    Err(error) => editor.unlisted = Some(problem(place, error, true)),
                }
                editor.reading = None;
                cx.notify();
            })
            .ok();
        });
        if let Some(editor) = &mut self.editor {
            editor.unlisted = None;
            editor.reading = Some(reading);
        }
        cx.notify();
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
        if self.busy || !self.available() {
            return;
        }
        self.reset();
        let Some(status) = self.current().status.as_ref().filter(|s| !s.managed) else {
            return;
        };
        let saved = status.config.is_some();
        self.editor = Some(Editor::new(status, self, window, cx));
        self.models
            .update(cx, |models, cx| models.reload(false, cx));
        if saved {
            self.list(window, cx);
        }
        cx.notify();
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
