//! This Mac and the cloud each have their own Slack connection. Only the
//! selected one has a form, and it never follows a change of destination.

mod choices;
mod editor;
mod page;
mod personal;
mod scope;

use std::time::Duration;

use api::slack::{Check, Connection, Move, Probe, Status, Update};
use gpui_kit::*;
use service::Service;

use crate::app::App as Main;
use crate::cloud::{Cloud, Reach, State};
use crate::github::Repos;
use crate::manage::Models;
use crate::runs::Place;
use editor::Editor;

pub(crate) struct OpenCloud;

/// What to show when Slack settings are opened from a project page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OpenSlack {
    /// Show the project's Slack (or its empty detail page if none is set up).
    Show(Place, String),
    /// Start connecting a new Slack app for the project right away.
    Connect(Place, String),
    /// Ask to move an existing connection to this project.
    Move {
        place: Place,
        from: Option<String>,
        to: String,
    },
}

enum At {
    Mac(Service),
    Cloud(api::Client),
}

/// The Slack of a project there, or that of all other runs.
struct Target {
    at: At,
    project: Option<String>,
}

impl Target {
    async fn status(&self) -> api::Result<Status> {
        let project = self.project.as_deref();
        match &self.at {
            At::Mac(service) => service.slack(project).await,
            At::Cloud(client) => client.slack(project).await,
        }
    }

    /// Every one that is set up there, if it can have more than one.
    async fn all(&self) -> api::Result<Option<Vec<Connection>>> {
        match &self.at {
            At::Mac(service) => service.slack_connections().await,
            At::Cloud(client) => match client.slack_connections().await {
                // An older server has one.
                Err(error) if error.code == api::Code::NotFound => Ok(None),
                all => all.map(Some),
            },
        }
    }

    async fn check(self, other: Other, app_id: String, request: Probe) -> api::Result<Check> {
        let used = other.apps().await;
        separate(&used, &app_id, &request.tokens.app)?;
        let project = self.project.as_deref();
        let check = match self.at {
            At::Mac(service) => service.check_slack(project, &request).await?,
            At::Cloud(client) => client.check_slack(project, &request).await?,
        };
        separate(&used, &check.app_id, "")?;
        Ok(check)
    }

    async fn save(self, update: &Update) -> api::Result<Status> {
        let project = self.project.as_deref();
        match self.at {
            At::Mac(service) => service.save_slack(project, update).await,
            At::Cloud(client) => client.save_slack(project, update).await,
        }
    }

    async fn disconnect(self, version: i64) -> api::Result<Status> {
        let project = self.project.as_deref();
        match self.at {
            At::Mac(service) => service.delete_slack(project, version).await,
            At::Cloud(client) => client.delete_slack(project, version).await,
        }
    }

    async fn use_for(self, to: Option<String>, version: i64) -> api::Result<Status> {
        let change = Move {
            version,
            from: self.project,
            to,
        };
        match self.at {
            At::Mac(service) => service.move_slack(&change).await,
            At::Cloud(client) => client.move_slack(&change).await,
        }
    }
}

#[derive(Default)]
struct Snapshot {
    /// The project whose own Slack this is, or none for all other runs.
    project: Option<String>,
    status: Option<Status>,
    /// Every one that is set up there, if it can have more than one.
    all: Option<Vec<Connection>>,
    /// Dropped when something newer is known.
    reading: Option<Task<()>>,
    error: Option<SharedString>,
}

impl Snapshot {
    /// The status of `project`, if known from the current read or the list.
    fn status_for(&self, project: &Option<String>) -> Option<&Status> {
        if self.project == *project
            && let Some(status) = &self.status
        {
            return Some(status);
        }
        self.all
            .as_ref()?
            .iter()
            .find(|one| one.project == *project)
            .map(|one| &one.status)
    }

    /// What is set up there, and the project that each is for.
    fn set_up(&self) -> Vec<(&Option<String>, &Status)> {
        match &self.all {
            Some(all) => all.iter().map(|one| (&one.project, &one.status)).collect(),
            None => {
                let status = self.status.iter().filter(|s| s.config.is_some());
                status.map(|status| (&self.project, status)).collect()
            }
        }
    }

    /// The apps used there, or only by all but what is shown.
    fn apps(&self, others: bool) -> Vec<String> {
        let mut all = self.set_up();
        all.retain(|(project, _)| !others || **project != self.project);
        all.into_iter().map(|(_, s)| s.app_id.clone()).collect()
    }

    /// Show what is now saved for `project`, in place of what it was before.
    fn saved(&mut self, project: Option<String>, status: Status) {
        if let Some(all) = &mut self.all {
            all.retain(|one| one.project != self.project && one.project != project);
            if status.config.is_some() {
                all.push(Connection {
                    project: project.clone(),
                    status: status.clone(),
                });
            }
        }
        self.project = project;
        self.status = Some(status);
        self.reading = None;
        self.error = None;
    }
}

/// Which screen of the Slack settings pane is on view.
#[derive(Clone, PartialEq, Eq)]
enum View {
    /// All connections at the selected destination, plus a way to add one.
    Overview,
    /// One connection: either `Some(id)` for a project or `None` for the general Slack.
    Detail(Option<String>),
}

fn first_place(mac: &Snapshot, cloud: &Snapshot) -> Place {
    if mac.set_up().is_empty() && !cloud.set_up().is_empty() {
        Place::Cloud
    } else {
        Place::Here
    }
}

// Check the other destination with a read only, never with the form's
// credentials. Keep its last known app IDs if it has gone offline.
struct Other {
    target: Option<Target>,
    known: Vec<String>,
    /// Those of the selected destination, for anything but what is shown.
    beside: Vec<String>,
}

impl Other {
    async fn apps(self) -> Vec<String> {
        let mut apps = self.beside;
        apps.extend(match self.target {
            Some(target) => {
                let read = tokio::time::timeout(Duration::from_secs(4), read(&target)).await;
                read.ok()
                    .and_then(Result::ok)
                    .map_or(self.known, |now| now.apps(false))
            }
            None => self.known,
        });
        apps
    }
}

async fn read(target: &Target) -> api::Result<Snapshot> {
    Ok(Snapshot {
        project: target.project.clone(),
        status: Some(target.status().await?),
        all: target.all().await?,
        ..Snapshot::default()
    })
}

fn separate(used: &[String], app_id: &str, token: &str) -> api::Result<()> {
    // Some app tokens include the app ID. When possible, stop before even
    // opening a test socket. The ID Slack returns is the definitive check.
    let taken = |other: &String| {
        !other.is_empty() && (other == app_id || token.split('-').any(|part| part == other))
    };
    if used.iter().any(taken) {
        return Err(api::Error::new(
            api::Code::BadRequest,
            "This Slack app is already set up for something else. Disconnect it there first or use a different app.",
        ));
    }
    Ok(())
}

enum Reply {
    Tested(Check),
    Changed(Status),
    Moved(Option<String>, Status),
}

/// What is to be confirmed.
#[derive(Clone, PartialEq, Eq)]
enum Asking {
    Disconnect,
    /// Use it for this project, or for all other runs.
    Move(Option<String>),
}

pub(crate) struct Integrations {
    main: WeakEntity<Main>,
    service: Service,
    state: State,
    repos: Entity<Repos>,
    models: Entity<Models>,
    mac: Snapshot,
    cloud: Snapshot,
    selected: Option<Place>,
    view: View,
    editor: Option<Editor>,
    personal: Option<personal::Form>,
    /// Open the setup wizard once the selected target's status finishes loading.
    pending_connect: Option<(Place, Option<String>)>,
    /// Open a move confirmation once the source connection finishes loading.
    pending_move: Option<(Place, Option<String>, Option<String>)>,
    /// Remember whether the user opened the setup wizard from Overview or Detail.
    return_view: Option<View>,
    scroll: ScrollHandle,
    busy: bool,
    confirming: Option<Asking>,
    note: Option<SharedString>,
    problem: Option<SharedString>,
    generation: u64,
    _watching: Task<()>,
}

impl EventEmitter<OpenCloud> for Integrations {}

impl Integrations {
    pub(crate) fn new(
        main: WeakEntity<Main>,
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
                            this.view = View::Overview;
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
                    } else if !this.busy && this.editor.is_none() && this.confirming.is_none() {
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
            main,
            service,
            state,
            repos,
            models,
            mac: Snapshot::default(),
            cloud: Snapshot::default(),
            selected: None,
            view: View::Overview,
            editor: None,
            personal: None,
            pending_connect: None,
            pending_move: None,
            return_view: None,
            scroll: ScrollHandle::new(),
            busy: false,
            confirming: None,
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
        if !waiting || !self.mac.set_up().is_empty() {
            let place = first_place(&self.mac, &self.cloud);
            self.selected = Some(place);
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
        let (at, snapshot) = match place {
            Place::Here => (At::Mac(self.service.clone()), &self.mac),
            Place::Cloud if self.state.server.is_some() && self.state.reach == Reach::Answering => {
                (At::Cloud(self.state.client()?), &self.cloud)
            }
            Place::Cloud => return None,
        };
        Some(Target {
            at,
            project: snapshot.project.clone(),
        })
    }

    fn other(&self) -> Other {
        let (place, snapshot) = match self.place() {
            Place::Here => (Place::Cloud, &self.cloud),
            Place::Cloud => (Place::Here, &self.mac),
        };
        Other {
            target: self.target(place),
            known: snapshot.apps(false),
            beside: self.current().apps(true),
        }
    }

    fn available(&self) -> bool {
        self.target(self.place()).is_some()
    }

    fn reset(&mut self) {
        self.scroll.set_offset(Point::default());
        self.editor = None;
        self.personal = None;
        self.pending_connect = None;
        self.pending_move = None;
        self.return_view = None;
        self.confirming = None;
        self.problem = None;
        self.note = None;
    }

    /// Return from the editor/personal form to where the user came from.
    fn close_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let back = self.return_view.take();
        self.busy = false;
        self.reset();
        if let Some(back) = back {
            self.view = back;
            if let View::Detail(project) = &self.view {
                self.snapshot(self.place()).project = project.clone();
            }
        }
        self.load(window, cx);
        cx.notify();
    }

    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let idle = !self.busy && self.confirming.is_none();
        if idle && self.editor.is_none() && self.personal.is_none() {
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
        let work = tokio::spawn(async move { read(&target).await });
        let reading = cx.spawn_in(window, async move |this, cx| {
            let result = work.await.unwrap_or_else(|_| Err(failed()));
            this.update_in(cx, |this, window, cx| {
                let snapshot = this.snapshot(place);
                snapshot.reading = None;
                match result {
                    Ok(now) => {
                        let version = |s: &Snapshot| s.status.as_ref().map(|s| s.version);
                        let changed =
                            snapshot.status.is_some() && version(snapshot) != version(&now);
                        *snapshot = now;
                        if changed && this.place() == place {
                            this.note = None;
                        }
                    }
                    // The project is gone, and its Slack was before it.
                    Err(error)
                        if snapshot.project.is_some()
                            && matches!(
                                error.code,
                                api::Code::NotFound | api::Code::BadRequest
                            ) =>
                    {
                        *snapshot = Snapshot::default();
                        if this.place() == place && matches!(this.view, View::Detail(Some(_))) {
                            this.view = View::Overview;
                        }
                    }
                    Err(error) => snapshot.error = Some(problem(place, error, false)),
                }
                this.choose_first();
                this.finish_pending(place, window, cx);
                cx.notify();
            })
            .ok();
        });
        self.snapshot(place).reading = Some(reading);
        cx.notify();
    }

    /// Carry out a connect or move that was asked for before status arrived.
    fn finish_pending(&mut self, place: Place, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected != Some(place)
            || self.busy
            || self.editor.is_some()
            || self.personal.is_some()
        {
            return;
        }
        if let Some((wanted, project)) = self.pending_connect.clone()
            && wanted == place
            && self.current().project == project
            && let Some(status) = self.current().status.as_ref()
        {
            let open = status.config.is_none() && !status.managed;
            self.pending_connect = None;
            if open {
                let back = self.return_view.clone().unwrap_or(View::Overview);
                self.open_editor(back, window, cx);
            }
        }
        if let Some((wanted, from, to)) = self.pending_move.clone()
            && wanted == place
            && self.current().project == from
            && let Some(status) = self.current().status.as_ref()
        {
            let movable = status.config.is_some() && !status.managed;
            self.pending_move = None;
            if movable {
                self.view = View::Detail(from);
                self.confirming = Some(Asking::Move(to));
            }
        }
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
                    Ok(Reply::Moved(to, status)) => {
                        this.reset();
                        this.view = View::Detail(to.clone());
                        this.snapshot(place).saved(to, status);
                        let name = this.project(cx).map(|project| project.title());
                        this.note = Some(match name {
                            Some(name) => format!("Now connected to “{name}”.").into(),
                            None => "Now used as the default Slack for all other runs.".into(),
                        });
                        this.notify_project_page(cx);
                    }
                    Ok(Reply::Changed(status)) => {
                        let new = this
                            .current()
                            .status
                            .as_ref()
                            .is_some_and(|s| s.config.is_none());
                        this.reset();
                        if status.config.is_none() {
                            this.view = View::Overview;
                            this.note =
                                Some("Disconnected. Your existing runs are unchanged.".into());
                        } else if let Some(config) = status.config.as_ref().filter(|_| new) {
                            this.view = View::Detail(this.current().project.clone());
                            let what = match config.conversation {
                                true => "talk to the project conversation",
                                false => "start your first run",
                            };
                            this.note = Some(
                                format!("Slack is connected. Open it and message gratefulagents to {what}.").into(),
                            );
                        }
                        let snapshot = this.snapshot(place);
                        snapshot.saved(snapshot.project.clone(), status);
                        this.notify_project_page(cx);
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
                        this.confirming = None;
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
        let app_id = status.app_id.clone();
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
        let app_id = status.app_id.clone();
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
            separate(&other.apps().await, &app_id, &update.tokens.app)?;
            target.save(&update).await.map(Reply::Changed)
        });
    }

    fn edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let back = self.view.clone();
        self.open_editor(back, window, cx);
    }

    fn open_editor(&mut self, return_view: View, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || !self.available() {
            return;
        }
        self.reset();
        self.return_view = Some(return_view);
        let Some(status) = self.current().status.as_ref().filter(|s| !s.managed) else {
            self.return_view = None;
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

    /// Refresh the open project page right away when Slack connections change in Settings.
    fn notify_project_page(&self, cx: &mut Context<Self>) {
        let Some(main) = self.main.upgrade() else {
            return;
        };
        let Some(home) = main.read(cx).settings_home() else {
            return;
        };
        let page = main
            .read(cx)
            .page
            .as_ref()
            .and_then(|(_, view)| view.clone().downcast::<crate::projects::Page>().ok());
        let Some(page) = page else {
            return;
        };
        home.update(cx, |_, window, cx| {
            page.update(cx, |page, cx| page.read_slack(window, cx));
        })
        .ok();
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
    use api::slack::{Config, Connection, Status};
    use api::testing::TestServer;

    use super::{At, Other, Place, Snapshot, Target, first_place, separate};

    fn configured(app: &str) -> Status {
        Status {
            app_id: app.into(),
            config: Some(Config::default()),
            ..Status::default()
        }
    }

    #[test]
    fn prefer_cloud_only_if_it_has_the_only_saved_connection() {
        let known = |status| Snapshot {
            status: Some(status),
            ..Snapshot::default()
        };
        let unread = Snapshot::default();
        let empty = known(Status::default());
        let general = known(configured("A1"));
        let of_a_project = Snapshot {
            all: Some(vec![Connection {
                project: Some("p".into()),
                status: configured("A2"),
            }]),
            ..known(Status::default())
        };
        assert_eq!(first_place(&empty, &unread), Place::Here);
        assert_eq!(first_place(&empty, &empty), Place::Here);
        for set_up in [&general, &of_a_project] {
            assert_eq!(first_place(&empty, set_up), Place::Cloud);
            assert_eq!(first_place(set_up, &general), Place::Here);
        }
    }

    #[test]
    fn what_is_saved_takes_the_place_of_what_was_shown() {
        let mut shown = Snapshot {
            all: Some(vec![Connection {
                project: None,
                status: configured("A1"),
            }]),
            status: Some(configured("A1")),
            ..Snapshot::default()
        };
        shown.saved(Some("p".into()), configured("A1"));
        assert_eq!(shown.project.as_deref(), Some("p"));
        let all = shown.set_up();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].0.as_deref(), Some("p"));
        assert!(shown.apps(true).is_empty());
        shown.saved(Some("p".into()), Status::default());
        assert!(shown.set_up().is_empty());
    }

    #[tokio::test]
    async fn an_offline_connection_still_reserves_its_app_not_its_workspace() {
        let connection = |project: Option<&str>, app| Connection {
            project: project.map(Into::into),
            status: configured(app),
        };
        let here = Snapshot {
            project: Some("p".into()),
            all: Some(vec![
                connection(None, "A456"),
                connection(Some("p"), "A789"),
            ]),
            ..Snapshot::default()
        };
        let other = Other {
            target: None,
            known: vec!["A123".into()],
            beside: here.apps(true),
        };
        let used = other.apps().await;
        assert!(separate(&used, "", "xapp-1-A123-fake").is_err());
        assert!(separate(&used, "A123", "").is_err());
        assert!(separate(&used, "A456", "").is_err());
        assert!(separate(&used, "A1234", "xapp-1-A1234-fake").is_ok());
        // Its own app is not taken.
        assert!(separate(&used, "A789", "xapp-1-A789-fake").is_ok());
        let gone = Snapshot {
            status: Some(Status {
                config: None,
                ..configured("A123")
            }),
            ..Snapshot::default()
        };
        assert!(separate(&gone.apps(false), "A123", "").is_ok());
    }

    #[tokio::test]
    async fn a_list_that_did_not_arrive_does_not_free_the_apps_known_before() {
        let server = TestServer::start().await;
        let other = || Other {
            target: Some(Target {
                at: At::Cloud(server.client()),
                project: None,
            }),
            known: vec!["A123".into()],
            beside: Vec::new(),
        };
        server.faults().lose_next_reply("/slack/connections");
        assert_eq!(other().apps().await, ["A123"]);
        assert!(other().apps().await.is_empty());
    }
}
