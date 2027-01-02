//! A server that keeps everything in memory, by the same rules as the
//! desktop's database: one change at a time per run, events only added, and
//! `finish` and `wait` ending nothing if the user wrote in the meantime.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use runner_core::commands::{stopped_by_user, stopped_one};
use runner_core::event::{
    Answerer, Event, Live, Outcome, Place, asks, goes_on, image_ids, is_report, last_own, said,
    to_subagent, unread,
};
use runner_core::github::{self, GitHub};
use runner_core::mcp::Allowed;
use runner_core::model::ModelChoice;
use runner_core::picture::{Picture, Pictures};
use runner_core::project::{
    Action as ProjectAction, Listing, Organize, Project, Workspace, changes,
};
use runner_core::{ByProvider, Provider, RejectedToken};
use runner_core::{setup, subagents};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::automation::{self, Action, Automation, Occurrence, Target};
use crate::work::{Asked, Did, Relay as Desks, Work, Worked};
use crate::{
    ANSWER_FIRST, AccessToken, Allowance, AnswerTo, Caller, Change, ChangeRun, Code, Ended,
    Environment, EnvironmentStatus, Error, GitHubAccount, GitHubStatus, Launcher, LeftRunning,
    LiveItem, LiveText, Loaded, LoginStatus, Message, MessageSubagent, MoveIn, MovedOut, NewRun,
    Pack, PushEnvironment, PushLogin, PushSetup, PushSignIn, Relay, Result, Run, Runner,
    RunnerSetup, Save, Saved, Server, Setup, SetupChange, SetupStatus, Status, Stop, SubagentName,
    Unsend, Update, approved, catch_up, gone_from, message_to, moved_away, no_server, project,
    reachable, repository, slack, title,
};

pub(crate) struct Memory {
    shared: Arc<Shared>,
    launches: mpsc::UnboundedSender<Launch>,
    install_token: String,
    /// How long a runner waits for what the user does next.
    idle: Duration,
    work: Desks,
}

struct Shared {
    state: Mutex<State>,
    /// Told of every change, live text included.
    changes: watch::Sender<()>,
    /// Held while a sign-in to a server is refreshed: its refresh token is
    /// used once.
    refreshing: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct State {
    login: ByProvider<Option<PushLogin>>,
    github: Option<GitHub>,
    /// By project, with that of all other runs as none.
    slack: BTreeMap<Option<String>, slack::Status>,
    limits: ByProvider<Option<Allowance>>,
    models: ByProvider<Vec<ModelChoice>>,
    runs: HashMap<String, Entry>,
    /// A deleted run's token must never name another run.
    retired: HashSet<String>,
    /// By id, so the oldest first.
    projects: BTreeMap<String, Project>,
    automations: BTreeMap<String, Automation>,
    /// The id each automation was last run with by the user.
    asked: HashMap<String, String>,
    /// Each runner's token.
    tokens: HashMap<String, Runner>,
    kept: Kept,
    environments: BTreeMap<String, Environment>,
    /// The run each move from the Mac made, by the move.
    moved: HashMap<String, String>,
    /// The files each run that moved here came with.
    packs: HashMap<String, Pack>,
}

/// The user's setup, once the app gave one.
#[derive(Default)]
struct Kept {
    setup: Option<Setup>,
    values: BTreeMap<String, String>,
    /// Sign-ins by address.
    sign_ins: BTreeMap<String, String>,
    /// What runs changed that the app has not made yet.
    changes: Vec<SetupChange>,
    /// The run and call of each change made, so none is made twice.
    made: HashSet<(String, String)>,
    last: i64,
}

impl Kept {
    /// What a runner gets of it.
    fn runner(&self) -> RunnerSetup {
        let setup = self.setup.clone().unwrap_or_default();
        let signed_in: Vec<String> = self.sign_ins.keys().cloned().collect();
        RunnerSetup::of(&setup, &self.values, &signed_in)
    }

    fn status(&self) -> SetupStatus {
        SetupStatus {
            setup: self.setup.clone().unwrap_or_default(),
            values: self.values.keys().cloned().collect(),
            signed_in: self.sign_ins.keys().cloned().collect(),
        }
    }
}

struct Entry {
    run: Run,
    worker: bool,
    project_calls: HashMap<String, String>,
    turn_model: Option<(String, Option<String>)>,
    events: Vec<Event>,
    /// When each was saved, as far as a watch has seen them.
    times: Vec<Option<i64>>,
    inputs: Vec<Event>,
    images: Pictures,
    /// The latest runner's.
    attempt: i64,
    /// Whether the user asked the latest runner to stop.
    stop: bool,
    /// The subagents the user stopped alone, and how often those changed or
    /// the user wrote.
    stopped: Vec<String>,
    changes: i64,
    /// What that was when they last wanted it read now.
    read_now: i64,
    waits: Waits,
    /// Whether the latest runner was waiting and has work it has not taken up.
    called: bool,
    reply: Reply,
    /// Whether the latest runner was started with no turn, to do the user's
    /// work on the files.
    woken: bool,
}

/// Whether the latest runner waits for what the user does next.
#[derive(Clone, Copy, PartialEq)]
enum Waits {
    /// It has not said so.
    Unsaid,
    Until(Instant),
    /// It may not any more.
    Over,
}

/// The reply being written, which follows the event numbered `after`.
#[derive(Default)]
struct Reply {
    after: i64,
    /// How many times it started again.
    restarts: i64,
    thinking: String,
    text: String,
}

/// What the launcher is to do.
enum Launch {
    /// Start a runner, once the one before it is stopped.
    Start {
        before: Option<Runner>,
        runner: Runner,
        run: Box<Run>,
    },
    /// Stop the last runner of a deleted run, and delete its disk.
    Delete(Runner),
}

impl Memory {
    pub(crate) fn new(launcher: impl Launcher, idle: Duration) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            changes: watch::Sender::new(()),
            refreshing: tokio::sync::Mutex::new(()),
        });
        let (launches, queue) = mpsc::unbounded_channel();
        tokio::spawn(launch(shared.clone(), launcher, queue));
        Self {
            shared,
            launches,
            install_token: format!("install-{}", uuid::Uuid::now_v7().simple()),
            idle,
            work: Desks::default(),
        }
    }

    pub(crate) fn install_token(&self) -> &str {
        &self.install_token
    }

    pub(crate) fn runner_token(&self, runner: &Runner) -> String {
        let mut state = self.shared.lock();
        let found = state.tokens.iter().find(|(_, of)| *of == runner);
        if let Some((token, _)) = found {
            return token.clone();
        }
        let token = format!("runner-{}", uuid::Uuid::now_v7().simple());
        state.tokens.insert(token.clone(), runner.clone());
        token
    }

    pub(crate) fn lend_github(&self, github: GitHub) {
        self.shared.lock().github = Some(github);
    }

    pub(crate) fn set_limits(&self, provider: Provider, limits: Allowance) {
        self.shared.lock().limits[provider] = Some(limits);
    }

    pub(crate) fn set_models(&self, provider: Provider, models: Vec<ModelChoice>) {
        self.shared.lock().models[provider] = models;
    }

    /// Whether the runner of `run` waits for what the user does next.
    pub(crate) fn waits(&self, run: &str) -> bool {
        let mut state = self.shared.lock();
        let entry = state.entry(run).expect("a run the server knows");
        entry.run.status != Status::Running && matches!(entry.waits, Waits::Until(_))
    }

    /// Apply `change` to `run`, then tell watchers and start what it needs.
    fn change<T>(
        &self,
        run: &str,
        change: impl FnOnce(&mut Entry) -> Result<(T, Option<Launch>)>,
    ) -> Result<T> {
        let (value, launch) = change(self.shared.lock().entry(run)?)?;
        self.changed(launch);
        Ok(value)
    }

    fn changed(&self, launch: Option<Launch>) {
        self.shared.changes.send_replace(());
        if let Some(launch) = launch {
            // Fails only once the server is going away.
            let _ = self.launches.send(launch);
        }
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    fn create(&mut self, new: NewRun, name: Option<String>) -> Result<&mut Entry> {
        if self.runs.contains_key(&new.id) || self.retired.contains(&new.id) {
            return Err(project::id_taken());
        }
        let prompt = new.message();
        let run = Run {
            id: new.id.clone(),
            title: name.unwrap_or_else(|| title(&prompt.title())),
            coordinator: false,
            project: new.project,
            delegated: false,
            repo: new.repo,
            branch: new.branch,
            model: new.model,
            effort: new.effort,
            status: Status::Running,
            asks: None,
            problem: None,
            commands: Vec::new(),
            subagent_names: BTreeMap::new(),
            updated_at: now(),
        };
        let mut entry = Entry {
            run,
            worker: false,
            project_calls: HashMap::new(),
            turn_model: None,
            events: Vec::new(),
            times: Vec::new(),
            inputs: vec![prompt.event()],
            images: Pictures::new(),
            attempt: 0,
            stop: false,
            stopped: Vec::new(),
            changes: 0,
            read_now: 0,
            waits: Waits::Unsaid,
            called: false,
            reply: Reply::default(),
            woken: false,
        };
        entry.keep(new.images);
        Ok(self.runs.entry(new.id).or_insert(entry))
    }

    fn entry(&mut self, run: &str) -> Result<&mut Entry> {
        self.runs.get_mut(run).ok_or_else(|| Error::not_found(run))
    }

    /// The project `run` is in. That of a repository is empty until it is
    /// saved.
    fn project(&self, run: &Run) -> Result<Project> {
        if run.project.is_none() {
            project::key(&run.repo)?;
        }
        Ok(self.of(run).cloned().unwrap_or_default())
    }

    /// The saved project `run` is in.
    fn of(&self, run: &Run) -> Option<&Project> {
        match &run.project {
            Some(id) => self.projects.get(id),
            None => self.owner(&run.repo),
        }
    }

    /// Which of the user's servers `run` may use: those that its project does.
    fn allowed(&self, run: &Run) -> Allowed {
        let project = self.of(run);
        project.map(|one| one.servers.clone()).unwrap_or_default()
    }

    /// The project that the repository is in.
    fn owner(&self, repo: &str) -> Option<&Project> {
        let key = repository(repo);
        self.projects.values().find(|project| {
            let mut members = project.workspaces.iter();
            members.any(|w| repository(&w.location) == key)
        })
    }

    fn owns(&self, project: &str, repo: &str) -> bool {
        let owner = self.owner(repo);
        owner.is_some_and(|p| p.id.as_deref() == Some(project))
    }

    fn by_id(&mut self, id: &str) -> Result<&mut Project> {
        self.projects.get_mut(id).ok_or_else(project::gone)
    }

    /// Change the project of `run`, made for it if there is none yet.
    fn edit_project(
        &mut self,
        run: &Run,
        change: impl FnOnce(&mut Project) -> Result<()>,
    ) -> Result<Project> {
        let mut project = self.project(run)?;
        if project.id.is_none() {
            project.workspaces.push(Workspace {
                location: run.repo.clone(),
                branch: run.branch.clone(),
            });
        }
        change(&mut project)?;
        Ok(self.keep_project(project))
    }

    fn keep_project(&mut self, mut project: Project) -> Project {
        let new = || uuid::Uuid::now_v7().to_string();
        let id = project.id.get_or_insert_with(new).clone();
        self.projects.insert(id, project.clone());
        project
    }

    fn organize(&mut self, change: Organize) -> Result<(Project, Option<Launch>)> {
        let change = project::organized(change)?;
        let before = match &change {
            Organize::Create { .. } => None,
            Organize::Delete { id } => return self.delete_project(&id.clone()),
            Organize::Rename { id, .. }
            | Organize::Attach { id, .. }
            | Organize::Detach { id, .. }
            | Organize::Archive { id, .. }
            | Organize::Servers { id, .. } => Some(project::conversation(self.by_id(id)?)),
        };
        let project = self.change_project(change)?;
        // The conversation goes by the project's name, unless the user gave it
        // one of its own.
        if let Some(entry) = project
            .coordinator
            .as_ref()
            .and_then(|id| self.runs.get_mut(id))
            && before.as_ref() == Some(&entry.run.title)
        {
            entry.run.title = project::conversation(&project);
        }
        Ok((project, None))
    }

    fn delete_project(&mut self, id: &str) -> Result<(Project, Option<Launch>)> {
        let project = self.by_id(id)?.clone();
        let mut runs = self.runs.values().map(|entry| &entry.run);
        if runs.any(|run| !run.coordinator && project::belongs(&project, run)) {
            return Err(project::has_runs());
        }
        if self.slack_status(Some(id))?.config.is_some() {
            return Err(project::has_slack());
        }
        let conversation = project.coordinator.as_ref();
        let launch = conversation.and_then(|run| self.forget(run));
        self.automations
            .retain(|_, saved| saved.spec.target.project() != Some(id));
        self.slack.remove(&Some(id.to_owned()));
        self.projects.remove(id);
        Ok((project, launch))
    }

    /// Delete the run and all it saved.
    fn forget(&mut self, run: &str) -> Option<Launch> {
        let entry = self.runs.remove(run)?;
        self.retired.insert(run.to_owned());
        for project in self.projects.values_mut() {
            project.coordinator.take_if(|id| id == run);
        }
        for saved in self.automations.values_mut() {
            saved.recent.retain(|item| item.run != run);
        }
        Some(Launch::Delete(Runner {
            run: run.into(),
            attempt: entry.attempt,
        }))
    }

    fn change_project(&mut self, change: Organize) -> Result<Project> {
        match change {
            Organize::Create { name, workspace } => {
                if workspace
                    .as_ref()
                    .is_some_and(|w| self.owner(&w.location).is_some())
                {
                    return Err(project::taken());
                }
                Ok(self.keep_project(Project {
                    name,
                    workspaces: workspace.into_iter().collect(),
                    ..Project::default()
                }))
            }
            Organize::Rename { id, name } => {
                let project = self.by_id(&id)?;
                project.name = name;
                Ok(project.clone())
            }
            Organize::Attach { id, workspace } => {
                project::extends(self.by_id(&id)?)?;
                if self.owner(&workspace.location).is_some() {
                    return Err(project::taken());
                }
                let project = self.by_id(&id)?;
                project.workspaces.push(workspace);
                Ok(project.clone())
            }
            Organize::Detach { id, workspace } => {
                self.by_id(&id)?;
                if !self.owns(&id, &workspace.location) {
                    return Err(project::not_member());
                }
                let key = repository(&workspace.location);
                // The conversation is the project's, wherever it began.
                let mut runs = self.runs.values().filter(|entry| !entry.run.coordinator);
                if runs.any(|entry| repository(&entry.run.repo) == key) {
                    return Err(project::in_use());
                }
                let project = self.by_id(&id)?;
                project
                    .workspaces
                    .retain(|w| repository(&w.location) != key);
                Ok(project.clone())
            }
            Organize::Archive { id, archived } => {
                let project = self.by_id(&id)?;
                project.archived = archived;
                Ok(project.clone())
            }
            Organize::Servers { id, servers, was } => {
                let project = self.by_id(&id)?;
                if project.servers != was {
                    return Err(project::other_servers());
                }
                project.servers = servers;
                Ok(project.clone())
            }
            Organize::Delete { .. } => unreachable!("done by itself"),
        }
    }

    /// Start the conversation of the project `expected` or, without one, that
    /// of the repository's.
    fn coordinate(&mut self, new: NewRun, expected: Option<&str>) -> Result<(Run, Option<Launch>)> {
        let mut project = match expected {
            Some(id) => {
                let project = self.by_id(id)?.clone();
                if !new.repo.is_empty() && !self.owns(id, &new.repo) {
                    return Err(project::not_member());
                }
                project
            }
            None => {
                project::key(&new.repo)?;
                let unsaved = || Project {
                    id: Some(uuid::Uuid::now_v7().to_string()),
                    workspaces: vec![Workspace {
                        location: new.repo.clone(),
                        branch: new.branch.clone(),
                    }],
                    ..Project::default()
                };
                self.owner(&new.repo).cloned().unwrap_or_else(unsaved)
            }
        };
        if let Some(id) = &project.coordinator {
            if id != &new.id {
                return Err(project::exists());
            }
            return Ok((self.runs[id].run(), None));
        }
        let entry = self.create(new, Some(project::conversation(&project)))?;
        entry.run.coordinator = true;
        entry.run.project = project.id.clone();
        let launch = entry.relaunch(false);
        let run = entry.run();
        project.coordinator = Some(run.id.clone());
        self.keep_project(project);
        Ok((run, launch))
    }

    /// Say what `new` is to start with in the conversation of `project`, which
    /// is that run if it has none yet.
    fn say(&mut self, project: &str, new: NewRun) -> Result<(String, Option<Launch>)> {
        let Some(lead) = self.by_id(project)?.coordinator.clone() else {
            let (run, launch) = self.coordinate(new, Some(project))?;
            return Ok((run.id, launch));
        };
        let entry = self.entry(&lead)?;
        if matches!(entry.run.status, Status::Running | Status::Asking) {
            return Err(automation::busy());
        }
        let launch = entry.send(new.message())?;
        Ok((lead, launch))
    }

    /// The user had the automation start `run`, or write to it. Of those that
    /// write, only the last time is kept.
    fn occurred(&mut self, automation: &str, run: &str) {
        let Some(saved) = self.automations.get_mut(automation) else {
            return;
        };
        saved.recent.retain(|item| item.run != run);
        let occurred = Occurrence {
            run: run.into(),
            at: now(),
            manual: true,
        };
        saved.recent.insert(0, occurred);
    }

    fn room(&self, project: &Project) -> Result<()> {
        let active = self.runs.values().filter(|entry| {
            entry.worker && entry.active() && project::belongs(project, &entry.run)
        });
        project::room(active.count())
    }

    /// Tell the conversation that gave `run` work how that ended, if it did
    /// since it was `before`.
    fn report(&mut self, run: &str, before: Status) -> Option<Launch> {
        let entry = self.runs.get(run)?;
        // It can have ended before it read what it was asked.
        let events = [&entry.events[..], &entry.inputs].concat();
        if entry.run.status == before || !project::told(&entry.run, &events) {
            return None;
        }
        let lead = self.of(&entry.run)?.coordinator.clone()?;
        let heard = &self.runs.get(&lead)?.events;
        let (report, wakes) = project::report(&entry.run, &events, heard);
        let lead = self.runs.get_mut(&lead)?;
        lead.inputs.retain(|input| !project::reports_on(input, run));
        lead.inputs.push(report);
        match wakes && lead.run.status == Status::Done {
            true => lead.resume(false),
            false => None,
        }
    }

    fn act(&mut self, runner: &Runner, call: project::Call) -> Result<(String, Option<Launch>)> {
        let entry = self
            .runs
            .get(&runner.run)
            .ok_or_else(|| Error::not_found(&runner.run))?;
        entry.leads(runner)?;
        if entry.stop {
            return Err(Error::replaced());
        }
        let mut own = entry.run.clone();
        if let Some((model, effort)) = &entry.turn_model {
            own.model = model.clone();
            own.effort = effort.clone();
        }
        let project = self.project(&own).map_err(|_| project::unavailable())?;
        let done = entry.project_calls.get(&call.call_id);
        if done.is_none() || !changes(&entry.events, &call.call_id, &call.action) {
            call.check(&entry.events, own.coordinator, &project)?;
        }
        if let Some(reply) = done {
            return Ok((reply.clone(), None));
        }
        let images = project::passed_on(&call.action, &entry.events).into_iter();
        let images = images.map(|image| entry.images.get(&image.id).cloned());
        let images = project::pictures(images.collect())?;
        let (reply, launch) = match &call.action {
            ProjectAction::Remember { .. }
            | ProjectAction::Forget { .. }
            | ProjectAction::Brief { .. } => {
                self.edit_project(&own, |project| {
                    project::change(project, &call.action, &own.id, now())
                })?;
                (call.action.reply("", ""), None)
            }
            ProjectAction::Start(start) => {
                self.room(&project)?;
                let mut new = project::worker(&own, &project, start)?;
                new.images = images;
                let task = new.message().delegated();
                let name = start.title.as_deref().map(title);
                let worker = self.create(new, name)?;
                worker.inputs = vec![task];
                worker.worker = true;
                worker.run.delegated = true;
                let reply = call.action.reply(&worker.run.id, &worker.run.title);
                (reply, worker.relaunch(false))
            }
            ProjectAction::Message { run, .. } | ProjectAction::Stop { run } => {
                let target = self.runs.get(run).ok_or_else(project::unavailable)?;
                let member = project::belongs(&project, &target.run);
                project::target(&own, &target.run(), member)?;
                let reply = call.action.reply(run, &target.run.title);
                let resume = target.run.status != Status::Running;
                let launch = match &call.action {
                    ProjectAction::Message { prompt, .. } => {
                        if resume && !(target.worker && target.active()) {
                            self.room(&project)?;
                        }
                        let text = prompt.clone();
                        let message = crate::checked(Message { text, images })?;
                        let target = self.entry(run)?;
                        let launch = target.leave(message.delegated())?;
                        target.keep(message.images);
                        target.worker |= resume;
                        launch
                    }
                    _ => self.entry(run)?.cancel(),
                };
                (reply, launch)
            }
        };
        self.entry(&own.id)?
            .project_calls
            .insert(call.call_id, reply.clone());
        Ok((reply, launch))
    }

    /// The Slack of `project`, in which its repositories are those of it now.
    fn slack_status(&self, project: Option<&str>) -> Result<slack::Status> {
        let repos = match project {
            Some(id) => {
                let project = self.projects.get(id).ok_or_else(project::gone)?;
                Some(slack::repositories(&project.workspaces))
            }
            None => None,
        };
        let status = self.slack.get(&project.map(str::to_owned)).cloned();
        let mut status = status.unwrap_or_default();
        if let (Some(config), Some(repos)) = (&mut status.config, repos) {
            config.confine(repos.into_iter().map(|(repo, _)| repo).collect());
        }
        status.lists_people = true;
        Ok(status)
    }

    /// As [`State::slack_status`], if it is still that `version`.
    fn slack_of(&self, project: Option<&str>, version: i64) -> Result<slack::Status> {
        let status = self.slack_status(project)?;
        if status.version != version {
            return Err(Error::new(
                Code::Conflict,
                "The Slack settings have changed.",
            ));
        }
        Ok(status)
    }

    fn keep_slack(&mut self, project: Option<&str>, mut status: slack::Status) -> slack::Status {
        // No two sign-ins go by the same version.
        let last = self.slack.values().map(|status| status.version).max();
        status.version = last.unwrap_or(0) + 1;
        status.lists_people = true;
        self.slack
            .insert(project.map(str::to_owned), status.clone());
        status
    }

    /// The stand-in knows just one workspace, and one app for each project in
    /// it. The status alone tells us which tokens can be left blank; we never
    /// keep the tokens themselves.
    fn check_slack(
        &self,
        project: Option<&str>,
        version: i64,
        owner: &str,
        tokens: &slack::Tokens,
    ) -> Result<slack::Check> {
        let saved = self.slack_of(project, version)?.connected;
        let app = tokens.app == "xapp-fake" || (saved && tokens.app.is_empty());
        let bot = tokens.bot == "xoxb-fake" || (saved && tokens.bot.is_empty());
        let user = tokens.user.is_empty() || (!tokens.remove_user && tokens.user == "xoxp-fake");
        let personal = matches!(tokens.personal.as_deref(), None | Some("" | "xoxp-fake"));
        if !app || !bot || !user || !personal || !matches!(owner, "" | "U1") {
            return Err(Error::new(
                Code::BadRequest,
                "Check the test Slack tokens and owner.",
            ));
        }
        let name = if owner.is_empty() { "" } else { "Alex" };
        Ok(slack::Check {
            team: "T1".into(),
            workspace: "Example".into(),
            owner: owner.into(),
            owner_name: name.into(),
            app_id: "A1".into(),
            bot_id: "UB".into(),
            channels: vec![
                slack::Channel {
                    id: "C1".into(),
                    name: "general".into(),
                    private: false,
                },
                slack::Channel {
                    id: "C2".into(),
                    name: "releases".into(),
                    private: true,
                },
            ],
            more: false,
            people: vec![
                slack::Person {
                    id: "U1".into(),
                    name: "Alex Kim".into(),
                    handle: "alex".into(),
                },
                slack::Person {
                    id: "U2".into(),
                    name: "Sam Ortiz".into(),
                    handle: String::new(),
                },
            ],
        })
    }

    fn access_token(
        &self,
        provider: Provider,
        rejected: Option<RejectedToken>,
    ) -> Result<AccessToken> {
        let signed_out = format!(
            "Sign in to {} again. The server has no working sign-in.",
            provider.name()
        );
        let login = self.login[provider]
            .as_ref()
            // This server cannot refresh, so an expiring token is the end.
            .filter(|login| {
                login.expires_at > now() / 1000 + 60
                    && !rejected.is_some_and(|bad| bad.matches(&login.access_token))
            })
            .ok_or_else(|| Error::new(Code::SignedOut, signed_out))?;
        Ok(AccessToken {
            access_token: login.access_token.clone(),
            account_id: login.account_id.clone(),
            expires_at: login.expires_at,
        })
    }

    fn runs(&self) -> Vec<Run> {
        let mut runs: Vec<Run> = self.runs.values().map(Entry::run).collect();
        runs.sort_by(|a, b| (b.updated_at, &b.id).cmp(&(a.updated_at, &a.id)));
        runs
    }
}

impl Entry {
    fn last(&self) -> i64 {
        self.events.len() as i64
    }

    fn touch(&mut self) {
        self.run.updated_at = now();
    }

    /// The call the run asks the user about, if they neither answered nor
    /// wrote to the agent yet.
    fn asks(&self) -> Option<&str> {
        let said = |input| to_subagent(input).is_none() && !is_report(input);
        asks(&self.events).filter(|_| !self.inputs.iter().any(said))
    }

    /// The run as the app sees it. Its commands are gone with its runner.
    fn run(&self) -> Run {
        let mut run = self.run.clone();
        run.asks = self.asks().map(Into::into);
        if self.waits == Waits::Over {
            run.commands.clear();
        }
        run
    }

    /// Whether `runner` may act for this run.
    fn leads(&self, runner: &Runner) -> Result<()> {
        if runner.attempt != self.attempt || self.run.status != Status::Running {
            return Err(Error::replaced());
        }
        Ok(())
    }

    fn active(&self) -> bool {
        matches!(self.run.status, Status::Running | Status::Asking)
            || (self.waits != Waits::Over && !self.run.commands.is_empty())
    }

    fn send(&mut self, message: Message) -> Result<Option<Launch>> {
        let launch = self.leave(message.event())?;
        self.keep(message.images);
        Ok(launch)
    }

    fn leave(&mut self, event: Event) -> Result<Option<Launch>> {
        if moved_away(&self.events, Place::Cloud) {
            return Err(gone_from(Place::Cloud));
        }
        if let Event::User { delegated, .. } = &event {
            self.run.delegated = *delegated;
        }
        self.inputs.push(event);
        self.changes += 1;
        self.touch();
        Ok(if self.run.status != Status::Running {
            self.resume(false)
        } else {
            None
        })
    }

    fn cancel(&mut self) -> Option<Launch> {
        match self.run.status {
            Status::Running => self.stop = true,
            Status::Asking => return self.resume(true),
            _ if !self.run.commands.is_empty() && self.waits != Waits::Over => {
                let stopped = stopped_by_user(&self.events, &self.run.commands);
                self.events.extend(stopped);
                self.waits = Waits::Over;
                self.touch();
            }
            _ => {}
        }
        None
    }

    /// Mark the run running, with the runner that waits for it or else a
    /// new one.
    fn resume(&mut self, stop: bool) -> Option<Launch> {
        if !matches!(self.waits, Waits::Until(until) if until > Instant::now()) {
            return self.relaunch(stop);
        }
        self.called = true;
        self.stop = stop;
        self.turn_model = None;
        self.run.status = Status::Running;
        self.touch();
        None
    }

    /// Mark the run running with a new runner, to be started.
    fn relaunch(&mut self, stop: bool) -> Option<Launch> {
        let id = self.run.id.clone();
        let runner = |attempt| Runner {
            run: id.clone(),
            attempt,
        };
        let before = (self.attempt > 0).then(|| runner(self.attempt));
        self.attempt += 1;
        self.waits = Waits::Unsaid;
        self.called = false;
        self.woken = false;
        self.stop = stop;
        self.turn_model = None;
        self.run.status = Status::Running;
        self.run.problem = None;
        self.run.commands.clear();
        self.touch();
        Some(Launch::Start {
            before,
            runner: runner(self.attempt),
            run: Box::new(self.run.clone()),
        })
    }

    /// A new runner that waits for what the user does next, with the run
    /// as it is: none if one is there.
    fn wake(&mut self) -> Option<Launch> {
        if self.run.status == Status::Running
            || matches!(self.waits, Waits::Until(until) if until > Instant::now())
        {
            return None;
        }
        let id = self.run.id.clone();
        let runner = |attempt| Runner {
            run: id.clone(),
            attempt,
        };
        let before = (self.attempt > 0).then(|| runner(self.attempt));
        self.attempt += 1;
        self.waits = Waits::Unsaid;
        self.called = false;
        self.woken = true;
        self.stop = false;
        Some(Launch::Start {
            before,
            runner: runner(self.attempt),
            run: Box::new(self.run.clone()),
        })
    }

    /// `runner` is gone. If it was at work, the run is interrupted, so the
    /// user's next message starts it again.
    fn ended(&mut self, runner: &Runner, why: &str) -> Option<Launch> {
        if runner.attempt != self.attempt {
            return None;
        }
        if self.called {
            return self.relaunch(self.stop);
        }
        self.waits = Waits::Over;
        if self.run.status == Status::Running {
            self.run.status = Status::Interrupted;
            self.run.problem = Some(why.into());
            self.touch();
        }
        None
    }

    /// Whether the run has work for `runner`, which waits until the time
    /// given if not.
    fn next(&mut self, runner: &Runner, idle: Duration) -> Result<Option<Instant>> {
        if runner.attempt != self.attempt {
            return Err(Error::replaced());
        }
        if self.run.status == Status::Running {
            self.waits = Waits::Unsaid;
            self.called = false;
            return Ok(None);
        }
        let until = match self.waits {
            Waits::Unsaid => Instant::now() + idle,
            Waits::Until(until) => until,
            Waits::Over => return Err(Error::replaced()),
        };
        if until <= Instant::now() {
            self.waits = Waits::Over;
            return Err(Error::replaced());
        }
        self.waits = Waits::Until(until);
        Ok(Some(until))
    }

    fn keep(&mut self, images: Vec<Picture>) {
        let by_id = |picture: Picture| (picture.image.id.clone(), picture);
        self.images.extend(images.into_iter().map(by_id));
    }

    fn take_inputs(&mut self, wanted: impl Fn(&Event) -> bool) -> Vec<Event> {
        let all = std::mem::take(&mut self.inputs).into_iter();
        let (taken, rest): (Vec<Event>, Vec<Event>) = all.partition(wanted);
        self.inputs = rest;
        self.events.extend(taken.iter().cloned());
        taken
    }

    /// A new reply begins, after the last event that is not a subagent's.
    fn new_reply(&mut self) {
        self.reply = Reply {
            after: last_own(&self.events, self.last()).unwrap_or(0),
            ..Reply::default()
        };
    }

    /// What goes on waiting for the agent after `change`, if that asks.
    fn waiting(&self, change: &Change) -> Vec<Event> {
        match change {
            Change::TakeInputs {
                only_for_subagents: true,
            } => self.inputs.clone(),
            _ => Vec::new(),
        }
    }

    /// Somebody wrote to the subagent `id`, so it is no longer stopped.
    fn woken(&mut self, id: &str) {
        self.stopped.retain(|stopped| stopped != id);
    }

    fn apply(&mut self, change: Change) -> Vec<Event> {
        match change {
            Change::TakeInputs { only_for_subagents } => {
                self.take_inputs(|input| !only_for_subagents || to_subagent(input).is_some())
            }
            Change::Append { events, images } => {
                self.keep(images);
                for id in events.iter().filter_map(to_subagent) {
                    self.woken(id);
                    self.changes += 1;
                }
                self.events.extend(events);
                Vec::new()
            }
            Change::Wait { question } => {
                self.events.extend(question);
                // How another run ended is no answer, and waits for that.
                let more = self.take_inputs(|input| !is_report(input));
                if more.is_empty() {
                    self.run.status = Status::Asking;
                }
                more
            }
            Change::Finish { outcome } => {
                let more = self.take_inputs(|_| true);
                if outcome == Outcome::Done && !more.is_empty() {
                    return more;
                }
                self.run.status = Status::from(&outcome);
                self.events.push(Event::Finished { outcome });
                Vec::new()
            }
        }
    }

    fn save(&mut self, runner: &Runner, Save { after, change }: Save) -> Result<Saved> {
        if runner.attempt != self.attempt {
            return Err(Error::replaced());
        }
        if self.run.coordinator {
            change.check_coordinator()?;
        }
        let last = self.last();
        let conflict = || {
            let message = "The save does not follow what the run has saved.";
            Error::new(Code::Conflict, message)
        };
        if !(0..=last).contains(&after) {
            return Err(conflict());
        }
        if after < last {
            let inputs = change
                .repeated(&self.events[after as usize..])
                .ok_or_else(conflict)?;
            return Ok(Saved {
                last,
                inputs,
                waiting: self.waiting(&change),
            });
        }
        if change.made_already(self.run.status) {
            return Ok(Saved {
                last,
                inputs: Vec::new(),
                waiting: Vec::new(),
            });
        }
        self.leads(runner)?;
        let inputs = self.apply(change.clone());
        if self.last() > last || self.run.status != Status::Running {
            self.touch();
            let new = &self.events[last as usize..];
            if last_own(new, self.last()).is_some() || self.run.status != Status::Running {
                self.new_reply();
            }
        }
        Ok(Saved {
            last: self.last(),
            inputs,
            waiting: self.waiting(&change),
        })
    }
}

impl Ended for Memory {
    async fn ended(&self, runner: &Runner, why: &str) -> Result<()> {
        let mut state = self.shared.lock();
        // Its run may be deleted.
        if let Ok(entry) = state.entry(&runner.run) {
            let before = entry.run.status;
            let launch = entry.ended(runner, why);
            self.changed(launch.or_else(|| state.report(&runner.run, before)));
        }
        Ok(())
    }

    /// Nothing here runs out of room.
    async fn crowded(&self, _: &Runner) -> Result<()> {
        Ok(())
    }
}

impl Server for Memory {
    async fn caller(&self, token: &str) -> Result<Caller> {
        if token == self.install_token {
            return Ok(Caller::User);
        }
        let state = self.shared.lock();
        let runner = state.tokens.get(token).cloned();
        let unknown = || Error::new(Code::Unauthorized, "The server does not know this token.");
        runner.map(Caller::Runner).ok_or_else(unknown)
    }

    async fn login(&self, provider: Provider) -> Result<LoginStatus> {
        let state = self.shared.lock();
        Ok(LoginStatus {
            signed_in: state.login[provider].is_some(),
            account_id: state.login[provider]
                .as_ref()
                .and_then(|login| login.account_id.clone()),
        })
    }

    async fn push_login(&self, provider: Provider, login: PushLogin) -> Result<LoginStatus> {
        login.check(provider)?;
        self.shared.lock().login[provider] = Some(login);
        self.login(provider).await
    }

    async fn delete_login(&self, provider: Provider) -> Result<()> {
        self.shared.lock().login[provider] = None;
        Ok(())
    }

    async fn access_after(
        &self,
        provider: Provider,
        rejected: Option<RejectedToken>,
    ) -> Result<AccessToken> {
        self.shared.lock().access_token(provider, rejected)
    }

    /// As it was given, for no provider is asked here.
    async fn limits(&self, provider: Provider) -> Result<Allowance> {
        let state = self.shared.lock();
        if provider == Provider::Copilot {
            if state.login[provider].is_none() {
                return Err(Error::new(Code::SignedOut, "No GitHub Copilot sign-in."));
            }
        } else {
            state.access_token(provider, None)?;
        }
        let limits = state.limits[provider].clone();
        limits.ok_or_else(|| Error::new(Code::Unavailable, "The provider did not say."))
    }

    async fn github(&self) -> Result<GitHubStatus> {
        let state = self.shared.lock();
        let github = state.github.as_ref();
        let account = github.map(|github| GitHubAccount::of(github, None));
        Ok(GitHubStatus { account })
    }

    async fn github_token(&self) -> Result<Option<GitHub>> {
        Ok(self.shared.lock().github.clone())
    }

    /// Any token is `octocat`'s, except one that ends in `refused`.
    async fn push_github(&self, token: &str) -> Result<GitHubStatus> {
        if token.ends_with("refused") {
            let message = "GitHub does not accept this token.";
            return Err(Error::new(Code::BadRequest, message));
        }
        self.lend_github(GitHub {
            token: token.into(),
            login: "octocat".into(),
            id: 583231,
            site: github::SITE.into(),
        });
        self.github().await
    }

    async fn delete_github(&self) -> Result<()> {
        self.shared.lock().github = None;
        Ok(())
    }

    async fn slack(&self, project: Option<&str>) -> Result<slack::Status> {
        self.shared.lock().slack_status(project)
    }

    async fn check_slack(
        &self,
        project: Option<&str>,
        probe: slack::Probe,
    ) -> Result<slack::Check> {
        self.shared
            .lock()
            .check_slack(project, probe.version, &probe.owner, &probe.tokens)
    }

    async fn save_slack(
        &self,
        project: Option<&str>,
        update: slack::Update,
    ) -> Result<slack::Status> {
        let slack::Update {
            version,
            mut config,
            tokens,
        } = update;
        let mut state = self.shared.lock();
        let check = state.check_slack(project, version, &config.owner, &tokens)?;
        let before = state.slack_status(project)?;
        if check.owner.is_empty() {
            return Err(Error::new(
                Code::BadRequest,
                "Choose the owner of the test Slack workspace.",
            ));
        }
        if !config.team.is_empty() && config.team != check.team {
            return Err(Error::new(
                Code::BadRequest,
                "Choose the test Slack workspace.",
            ));
        }
        if config
            .channels
            .iter()
            .any(|id| !check.channels.iter().any(|channel| &channel.id == id))
        {
            return Err(Error::new(
                Code::BadRequest,
                "Choose channels in the test Slack workspace.",
            ));
        }
        config.team = check.team;
        if config.model.is_empty() {
            config.model = runner_core::chatgpt::DEFAULT_MODEL.into();
        }
        let personal = tokens
            .personal
            .as_ref()
            .map_or(before.personal == Some(true), |token| !token.is_empty());
        if personal || tokens.personal.is_some() {
            config.commanders.clear();
        }
        let status = slack::Status {
            managed: false,
            connected: true,
            needs_tokens: false,
            owner_name: check.owner_name,
            channels: check
                .channels
                .into_iter()
                .filter(|c| config.channels.contains(&c.id))
                .collect(),
            config: Some(config),
            has_user_token: !tokens.remove_user
                && (before.has_user_token || !tokens.user.is_empty()),
            personal: Some(personal),
            workspace: check.workspace,
            app_id: check.app_id,
            bot_id: check.bot_id,
            ..slack::Status::default()
        };
        state.keep_slack(project, status);
        state.slack_status(project)
    }

    async fn delete_slack(&self, project: Option<&str>, version: i64) -> Result<slack::Status> {
        let mut state = self.shared.lock();
        state.slack_of(project, version)?;
        Ok(state.keep_slack(project, slack::Status::default()))
    }

    async fn slack_connections(&self) -> Result<Vec<slack::Connection>> {
        let state = self.shared.lock();
        let set_up = state.slack.iter().filter(|(_, s)| s.config.is_some());
        set_up
            .map(|(project, _)| {
                Ok(slack::Connection {
                    project: project.clone(),
                    status: state.slack_status(project.as_deref())?,
                })
            })
            .collect()
    }

    async fn move_slack(&self, change: slack::Move) -> Result<slack::Status> {
        let slack::Move { version, from, to } = change;
        let (from, to) = (from.as_deref(), to.as_deref());
        let mut state = self.shared.lock();
        let mut status = state.slack_of(from, version)?;
        let Some(config) = status.config.as_mut().filter(|_| from != to) else {
            return Err(Error::new(Code::BadRequest, slack::NOT_MOVED));
        };
        config.conversation = false;
        if state.slack_status(to)?.config.is_some() {
            return Err(Error::new(Code::Conflict, slack::TAKEN));
        }
        state.keep_slack(from, slack::Status::default());
        state.keep_slack(to, status);
        state.slack_status(to)
    }

    async fn automations(&self) -> Result<Vec<Automation>> {
        let mut all: Vec<_> = self.shared.lock().automations.values().cloned().collect();
        for automation in &mut all {
            automation.recent.truncate(5);
        }
        Ok(all)
    }

    async fn change_automation(&self, change: automation::Change) -> Result<()> {
        let mut state = self.shared.lock();
        let current = state.automations.get(&change.id);
        if let Action::Run { run } = &change.action {
            let saved = change.current(current)?.clone();
            if state.asked.get(&saved.id) == Some(run)
                || saved
                    .recent
                    .iter()
                    .any(|item| item.run == *run && item.manual)
            {
                return Ok(());
            }
            if state.runs.contains_key(run)
                || saved.recent.iter().any(|item| {
                    let run = &state.runs[&item.run].run;
                    matches!(run.status, Status::Running | Status::Asking)
                        || !run.commands.is_empty()
                })
            {
                return Err(automation::busy());
            }
            let mut new = saved.spec.cloud_run()?;
            new.id = run.clone();
            let (at, launch) = match &saved.spec.target {
                Target::Project { project } => state.say(project, new)?,
                _ => {
                    let entry = state.create(new, Some(saved.spec.name))?;
                    (run.clone(), entry.relaunch(false))
                }
            };
            state.occurred(&saved.id, &at);
            state.asked.insert(saved.id, run.clone());
            self.changed(launch);
            return Ok(());
        }
        let saved = change.apply(current, now())?;
        if let Action::Save { spec } = &change.action
            && let Some(project) = spec.target.project()
        {
            state.by_id(project)?;
        }
        match saved {
            Some(saved) => {
                state.automations.insert(change.id, saved);
            }
            None => {
                state.automations.remove(&change.id);
            }
        }
        Ok(())
    }

    async fn project(&self, run: &str) -> Result<Project> {
        let mut state = self.shared.lock();
        let run = state.entry(run)?.run.clone();
        state.project(&run)
    }

    async fn save_project(&self, run: &str, update: project::Update) -> Result<Project> {
        let mut state = self.shared.lock();
        let run = state.entry(run)?.run.clone();
        state.edit_project(&run, |project| update.apply(project))
    }

    async fn projects(&self) -> Result<Vec<Listing>> {
        let state = self.shared.lock();
        Ok(state
            .projects
            .values()
            .filter_map(|p| p.listing())
            .collect())
    }

    async fn project_by_id(&self, id: &str) -> Result<Project> {
        self.shared.lock().by_id(id).cloned()
    }

    async fn save_project_by_id(&self, id: &str, update: project::Update) -> Result<Project> {
        let mut state = self.shared.lock();
        let project = state.by_id(id)?;
        update.apply(project)?;
        Ok(project.clone())
    }

    async fn organize_project(&self, change: Organize) -> Result<Project> {
        let (project, launch) = self.shared.lock().organize(change)?;
        self.changed(launch);
        Ok(project)
    }

    async fn create_coordinator(&self, new: NewRun) -> Result<Run> {
        let mut state = self.shared.lock();
        let (run, launch) = state.coordinate(new, None)?;
        self.changed(launch);
        Ok(run)
    }

    async fn create_project_coordinator(&self, project: &str, new: NewRun) -> Result<Run> {
        let mut state = self.shared.lock();
        let (run, launch) = state.coordinate(new, Some(project))?;
        self.changed(launch);
        Ok(run)
    }

    async fn project_action(&self, runner: &Runner, call: project::Call) -> Result<String> {
        let mut state = self.shared.lock();
        let (reply, launch) = state.act(runner, call)?;
        self.changed(launch);
        Ok(reply)
    }

    async fn create_run(&self, new: NewRun) -> Result<Run> {
        let mut state = self.shared.lock();
        if let Some(entry) = state.runs.get(&new.id) {
            if repository(&entry.run.repo) != repository(&new.repo)
                || entry.run.project != new.project
            {
                return Err(project::id_taken());
            }
            return Ok(entry.run.clone());
        }
        if let Some(project) = &new.project {
            state.by_id(project)?;
        }
        let entry = state.create(new, None)?;
        self.changed(entry.relaunch(false));
        Ok(entry.run.clone())
    }

    async fn runs(&self) -> Result<Vec<Run>> {
        Ok(self.shared.lock().runs())
    }

    async fn move_in(&self, moved: MoveIn) -> Result<Run> {
        let mut state = self.shared.lock();
        if let Some(id) = state.moved.get(&moved.from).cloned() {
            let entry = state.entry(&id)?;
            // Asked again before it started, it starts with the files as now.
            if entry.attempt == 0 {
                if let (Some(last), Some(now)) = (entry.events.last_mut(), moved.events.last()) {
                    *last = now.clone();
                }
                let run = entry.run();
                state.packs.insert(id, moved.pack);
                return Ok(run);
            }
            return Ok(entry.run());
        }
        let id = uuid::Uuid::now_v7().to_string();
        let run = Run {
            id: id.clone(),
            title: title(&moved.title),
            coordinator: false,
            project: None,
            delegated: false,
            repo: moved.repo,
            branch: moved.branch,
            model: moved.model,
            effort: moved.effort,
            status: Status::Done,
            asks: None,
            problem: None,
            commands: Vec::new(),
            subagent_names: moved.subagent_names,
            updated_at: now(),
        };
        let mut entry = Entry {
            run: run.clone(),
            worker: false,
            project_calls: HashMap::new(),
            turn_model: None,
            times: vec![None; moved.events.len()],
            events: moved.events,
            inputs: Vec::new(),
            images: Pictures::new(),
            attempt: 0,
            stop: false,
            stopped: Vec::new(),
            changes: 0,
            read_now: 0,
            waits: Waits::Unsaid,
            called: false,
            reply: Reply::default(),
            woken: false,
        };
        entry.keep(moved.images);
        state.runs.insert(id.clone(), entry);
        state.moved.insert(moved.from, id.clone());
        state.packs.insert(id.clone(), moved.pack);
        drop(state);
        self.change(&id, |entry| Ok((entry.run(), None)))
    }

    async fn events(&self, run: &str) -> Result<Vec<Event>> {
        Ok(self.shared.lock().entry(run)?.events.clone())
    }

    async fn wake(&self, run: &str) -> Result<()> {
        self.change(run, |entry| Ok(((), entry.wake())))
    }

    async fn moved_out(&self, run: &str, moved: MovedOut) -> Result<()> {
        let mut state = self.shared.lock();
        let entry = state.entry(run)?;
        entry.run.check_move_out()?;
        let ended = Event::Moved {
            to: Place::Mac,
            left: moved.left,
        };
        if entry.events.len() == moved.seq + 1 && entry.events.last() == Some(&ended) {
            return Ok(());
        }
        if entry.run.status == Status::Asking {
            return Err(Error::new(Code::Conflict, ANSWER_FIRST));
        }
        if entry.events.len() != moved.seq
            || entry.run.status == Status::Running
            || !entry.inputs.is_empty()
        {
            return Err(Error::new(
                Code::Conflict,
                "The run went on in the cloud while it moved. Move it again once it is done.",
            ));
        }
        entry.events.push(ended);
        entry.waits = Waits::Over;
        entry.run.status = Status::Moved;
        entry.touch();
        self.changed(None);
        Ok(())
    }

    async fn unmove(&self, run: &str) -> Result<()> {
        let mut state = self.shared.lock();
        let moved_in = state.moved.values().any(|id| id == run);
        let never = state.entry(run)?.attempt == 0;
        if !moved_in || !never {
            return Err(Error::new(
                Code::Conflict,
                "The run went on in the cloud already, so it stays there.",
            ));
        }
        state.runs.remove(run);
        state.retired.insert(run.to_owned());
        state.packs.remove(run);
        state.moved.retain(|_, id| id != run);
        drop(state);
        self.shared.changes.send_replace(());
        Ok(())
    }

    async fn pack(&self, runner: &Runner) -> Result<Option<Pack>> {
        let state = self.shared.lock();
        Ok(state.packs.get(&runner.run).cloned())
    }

    async fn run(&self, run: &str) -> Result<Run> {
        Ok(self.shared.lock().entry(run)?.run())
    }

    async fn change_run(&self, run: &str, change: ChangeRun) -> Result<Run> {
        self.change(run, |entry| {
            let run = &mut entry.run;
            if let Some(title) = change.title {
                run.title = title;
            }
            if let Some(model) = change.model {
                run.model = model;
            }
            if let Some(effort) = change.effort {
                run.effort = Some(effort);
            }
            if let Some(SubagentName { call_id, name }) = change.subagent {
                subagents::name(&mut run.subagent_names, &call_id, &name);
            }
            Ok((run.clone(), None))
        })
    }

    async fn delete_run(&self, run: &str) -> Result<()> {
        let Some(deleted) = self.shared.lock().forget(run) else {
            return Ok(());
        };
        self.work.forget(run);
        self.changed(Some(deleted));
        Ok(())
    }

    async fn watch_runs(&self) -> Result<mpsc::Receiver<Vec<Run>>> {
        let (sender, receiver) = mpsc::channel(8);
        let shared = self.shared.clone();
        let mut changes = shared.changes.subscribe();
        tokio::spawn(async move {
            let mut sent = None;
            loop {
                let runs = shared.lock().runs();
                if sent.as_ref() != Some(&runs) {
                    if sender.send(runs.clone()).await.is_err() {
                        return;
                    }
                    sent = Some(runs);
                }
                tokio::select! {
                    () = sender.closed() => return,
                    _ = changes.changed() => {}
                }
            }
        });
        Ok(receiver)
    }

    async fn send_message(&self, run: &str, message: Message) -> Result<()> {
        self.change(run, |entry| Ok(((), entry.send(message)?)))
    }

    async fn unsend(&self, run: &str, Unsend { at, text }: Unsend) -> Result<Option<Message>> {
        self.change(run, |entry| {
            let alone = entry.run.status == Status::Running && entry.inputs.len() == 1;
            let more = entry.events.iter().rev().find_map(goes_on);
            let found = unread(&entry.inputs, at, &text);
            let Some(found) = found.filter(|_| !alone || more == Some(true)) else {
                return Ok((None, None));
            };
            let Event::User { text, images, .. } = entry.inputs.remove(found) else {
                return Ok((None, None));
            };
            // Who wrote last now is whom it works for.
            let written = entry.events.iter().chain(&entry.inputs).rev();
            let mut written = written.filter_map(|event| match event {
                Event::User { delegated, .. } => Some(*delegated),
                _ => None,
            });
            entry.run.delegated = written.next().unwrap_or_default();
            let its = images
                .iter()
                .filter_map(|image| entry.images.get(&image.id));
            let images = its.cloned().collect();
            let mut named = image_ids(&entry.events);
            named.extend(image_ids(&entry.inputs));
            entry.images.retain(|id, _| named.contains(id));
            entry.changes += 1;
            entry.touch();
            Ok((Some(Message { text, images }), None))
        })
    }

    async fn image(&self, run: &str, id: &str) -> Result<Option<Picture>> {
        let state = self.shared.lock();
        let found = state.runs.get(run).and_then(|entry| entry.images.get(id));
        Ok(found.cloned())
    }

    async fn answer(&self, run: &str, AnswerTo { call_id, answer }: AnswerTo) -> Result<()> {
        self.change(run, |entry| {
            if entry.asks() != Some(&call_id) {
                return Ok(((), None));
            }
            let idle = entry.run.status != Status::Running;
            entry.inputs.push(Event::Answered {
                call_id,
                answer,
                by: Answerer::User,
                reason: None,
            });
            entry.changes += 1;
            entry.touch();
            Ok(((), if idle { entry.resume(false) } else { None }))
        })
    }

    async fn cancel_run(&self, run: &str) -> Result<()> {
        self.change(run, |entry| Ok(((), entry.cancel())))
    }

    async fn read_now(&self, run: &str) -> Result<()> {
        self.change(run, |entry| {
            let unread = entry
                .inputs
                .iter()
                .any(|input| to_subagent(input).is_none());
            if entry.run.status == Status::Running && unread {
                entry.changes += 1;
                entry.read_now = entry.changes;
            }
            Ok(((), None))
        })
    }

    async fn message_subagent(&self, run: &str, message: MessageSubagent) -> Result<()> {
        self.change(run, |entry| {
            if moved_away(&entry.events, Place::Cloud) {
                return Err(gone_from(Place::Cloud));
            }
            let left = message_to(&entry.events, &message)?;
            entry.woken(&message.call_id);
            entry.inputs.push(left);
            entry.changes += 1;
            entry.touch();
            let idle = entry.run.status != Status::Running;
            Ok(((), if idle { entry.resume(false) } else { None }))
        })
    }

    async fn stop_subagent(&self, run: &str, call_id: &str) -> Result<()> {
        self.change(run, |entry| {
            let known = entry.stopped.iter().any(|id| id == call_id);
            if entry.run.status == Status::Running && !known {
                entry.stopped.push(call_id.to_owned());
                entry.changes += 1;
            }
            Ok(((), None))
        })
    }

    async fn watch_run(&self, run: &str, after: i64) -> Result<mpsc::Receiver<Update>> {
        self.shared.lock().entry(run)?;
        let (sender, receiver) = mpsc::channel(256);
        tokio::spawn(follow(self.shared.clone(), run.to_owned(), after, sender));
        Ok(receiver)
    }

    async fn load(&self, runner: &Runner) -> Result<Loaded> {
        let mut state = self.shared.lock();
        let setup = state.kept.setup.is_some().then(|| state.kept.runner());
        let run = state.entry(&runner.run)?.run.clone();
        let setup = setup.map(|setup| setup.for_run(&run, &state.allowed(&run)));
        let repo = repository(&run.repo);
        let (github, environment) = match run.coordinator {
            true => (None, None),
            false => (state.github.clone(), state.environments.get(&repo).cloned()),
        };
        let project = state.project(&run).ok();
        let choices = project.as_ref().map(|p| project::choices(p, &run));
        let moved = state.packs.contains_key(&runner.run);
        let entry = state.entry(&runner.run)?;
        entry.leads(runner)?;
        let mut run = entry.run.clone();
        if let Some((model, effort)) = &entry.turn_model
            && model != &run.model
        {
            run.model = model.clone();
            run.effort = effort.clone();
        } else {
            entry.turn_model = Some((run.model.clone(), run.effort.clone()));
        }
        Ok(Loaded {
            run,
            events: entry.events.clone(),
            github,
            setup,
            environment,
            project: project.as_ref().and_then(|p| p.id.clone()),
            project_notes: project.map(|p| p.notes),
            project_workspaces: choices.unwrap_or_default(),
            moved,
        })
    }

    async fn for_look_back(&self, run: &str) -> Result<(Project, Vec<Run>)> {
        let mut state = self.shared.lock();
        let own = state.entry(run)?.run.clone();
        let project = state.of(&own).cloned().unwrap_or_default();
        Ok((project, state.runs()))
    }

    async fn leads(&self, runner: &Runner) -> Result<Run> {
        let mut state = self.shared.lock();
        let entry = state.entry(&runner.run)?;
        entry.leads(runner)?;
        Ok(entry.run())
    }

    async fn save(&self, runner: &Runner, save: Save) -> Result<Saved> {
        let mut state = self.shared.lock();
        let entry = state.entry(&runner.run)?;
        let before = entry.run.status;
        let saved = entry.save(runner, save)?;
        self.changed(state.report(&runner.run, before));
        Ok(saved)
    }

    async fn live(&self, runner: &Runner, LiveText { after, live }: LiveText) -> Result<()> {
        self.change(&runner.run, |entry| {
            entry.leads(runner)?;
            if after != entry.reply.after {
                return Ok(((), None));
            }
            for LiveItem(live) in live {
                match live {
                    Live::Text(text) => entry.reply.text.push_str(&text),
                    Live::Thinking(text) => entry.reply.thinking.push_str(&text),
                    Live::Restart => {
                        entry.reply.text.clear();
                        entry.reply.thinking.clear();
                        entry.reply.restarts += 1;
                    }
                }
            }
            Ok(((), None))
        })
    }

    async fn left_running(&self, runner: &Runner, left: LeftRunning) -> Result<()> {
        self.change(&runner.run, |entry| {
            if runner.attempt != entry.attempt {
                return Err(Error::replaced());
            }
            entry.run.commands = left.commands;
            if left.ended && entry.run.status == Status::Done && entry.waits != Waits::Over {
                entry.called = true;
                entry.stop = false;
                entry.turn_model = None;
                entry.run.status = Status::Running;
                entry.touch();
            }
            Ok(((), None))
        })
    }

    async fn stopped(&self, runner: &Runner, known: i64) -> Result<Stop> {
        let mut changes = self.shared.changes.subscribe();
        loop {
            {
                let mut state = self.shared.lock();
                let entry = state.entry(&runner.run)?;
                entry.leads(runner)?;
                if entry.stop || entry.changes > known {
                    return Ok(Stop {
                        stop: entry.stop,
                        subagents: entry.stopped.clone(),
                        changes: entry.changes,
                        read_now: entry.read_now,
                    });
                }
            }
            if changes.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }

    async fn next(&self, runner: &Runner) -> Result<()> {
        let mut changes = self.shared.changes.subscribe();
        loop {
            let until = {
                let mut state = self.shared.lock();
                state.entry(&runner.run)?.next(runner, self.idle)?
            };
            let Some(until) = until else {
                return Ok(());
            };
            tokio::select! {
                changed = changes.changed() => if changed.is_err() {
                    return std::future::pending().await;
                },
                () = tokio::time::sleep_until(until) => {}
            }
        }
    }

    async fn runner_models(&self, provider: Provider, runner: &Runner) -> Result<Vec<ModelChoice>> {
        let mut state = self.shared.lock();
        state.entry(&runner.run)?.leads(runner)?;
        if state.access_token(provider, None).is_err() {
            return Ok(Vec::new());
        }
        Ok(state.models[provider].clone())
    }

    async fn runner_token(
        &self,
        provider: Provider,
        runner: &Runner,
        rejected: Option<RejectedToken>,
    ) -> Result<AccessToken> {
        let mut state = self.shared.lock();
        let entry = state.entry(&runner.run)?;
        entry.leads(runner)?;
        if Provider::for_model(
            entry
                .turn_model
                .as_ref()
                .map_or(&entry.run.model, |(model, _)| model),
        ) != provider
            && !subagents::uses(&entry.events, provider)
        {
            return Err(Error::new(
                Code::Forbidden,
                "This run uses a different provider.",
            ));
        }
        // A runner may ask for a token before its first load.
        if entry.turn_model.is_none() {
            entry.turn_model = Some((entry.run.model.clone(), entry.run.effort.clone()));
        }
        state.access_token(provider, rejected)
    }

    async fn setup(&self) -> Result<SetupStatus> {
        Ok(self.shared.lock().kept.status())
    }

    async fn push_setup(&self, PushSetup { mut setup, values }: PushSetup) -> Result<SetupStatus> {
        let mut state = self.shared.lock();
        let kept = &mut state.kept;
        // The app may not have made them yet.
        for made in &kept.changes {
            let _ = setup.apply(&made.change);
        }
        kept.setup = Some(setup);
        kept.values = values;
        Ok(kept.status())
    }

    async fn setup_changes(&self) -> Result<Vec<SetupChange>> {
        Ok(self.shared.lock().kept.changes.clone())
    }

    async fn forget_setup_changes(&self, through: i64) -> Result<()> {
        let mut state = self.shared.lock();
        state.kept.changes.retain(|made| made.id > through);
        Ok(())
    }

    async fn push_sign_in(&self, PushSignIn { url, sign_in }: PushSignIn) -> Result<SetupStatus> {
        let mut state = self.shared.lock();
        state.kept.sign_ins.insert(url, sign_in);
        Ok(state.kept.status())
    }

    async fn forget_sign_in(&self, url: &str) -> Result<SetupStatus> {
        let mut state = self.shared.lock();
        state.kept.sign_ins.remove(url);
        Ok(state.kept.status())
    }

    async fn environments(&self) -> Result<Vec<EnvironmentStatus>> {
        let state = self.shared.lock();
        Ok(state.environments.values().map(Into::into).collect())
    }

    async fn push_environment(&self, push: PushEnvironment) -> Result<EnvironmentStatus> {
        let mut state = self.shared.lock();
        let old = state.environments.remove(&push.repo).unwrap_or_default();
        let secrets = push.secrets.into_iter().filter_map(|(name, value)| {
            let value = value.or_else(|| old.secrets.get(&name).cloned())?;
            Some((name, value))
        });
        let environment = Environment {
            repo: push.repo.clone(),
            script: push.script,
            variables: push.variables,
            secrets: secrets.collect(),
        };
        let status = (&environment).into();
        state.environments.insert(push.repo, environment);
        Ok(status)
    }

    async fn forget_environment(&self, repo: &str) -> Result<()> {
        self.shared.lock().environments.remove(repo);
        Ok(())
    }

    async fn change_setup(&self, runner: &Runner, change: setup::Change) -> Result<RunnerSetup> {
        let mut state = self.shared.lock();
        let entry = state.entry(&runner.run)?;
        entry.leads(runner)?;
        let (run, events) = (entry.run.clone(), entry.events.clone());
        let project = state.of(&run).and_then(|project| project.id.clone());
        let (calls, automation) = approved(&run, project.as_deref(), &events, &change)?;
        let allowed = state.allowed(&run);
        let kept = &mut state.kept;
        let unmade = calls
            .into_iter()
            .map(|call| (runner.run.clone(), call))
            .find(|call| !kept.made.contains(call));
        // Made already, for each call that asked for it.
        let Some(call) = unmade else {
            return Ok(kept.runner().for_run(&run, &allowed));
        };
        if let Some(automation) = automation {
            let saved = automation.apply(None, now())?.expect("a creation");
            kept.made.insert(call);
            state.automations.insert(saved.id.clone(), saved);
            return Ok(state.kept.runner().for_run(&run, &allowed));
        }
        let mut setup = kept.setup.clone().unwrap_or_default();
        setup
            .apply(&change)
            .map_err(|error| Error::new(Code::BadRequest, format!("{error:#}")))?;
        kept.setup = Some(setup);
        kept.last += 1;
        kept.made.insert(call);
        if let (Some(id), Some(name)) = (&project, change.wants()) {
            state.by_id(id)?.servers.add(name);
        }
        let allowed = state.allowed(&run);
        let kept = &mut state.kept;
        kept.changes.push(SetupChange {
            id: kept.last,
            change,
        });
        Ok(kept.runner().for_run(&run, &allowed))
    }

    async fn relay(&self, runner: &Runner, name: &str) -> Result<Relay> {
        let (url, mut headers) = {
            let mut state = self.shared.lock();
            let entry = state.entry(&runner.run)?;
            entry.leads(runner)?;
            let run = entry.run.clone();
            let allowed = state.allowed(&run);
            let kept = &state.kept;
            let used = !run.coordinator && allowed.has(name);
            let setup = kept.setup.as_ref().filter(|_| used);
            let server = setup.and_then(|setup| setup.servers.get(name));
            let server = server
                .filter(|server| !server.disabled && server.url.is_some())
                .ok_or_else(|| Error::new(Code::BadRequest, no_server(name)))?;
            runner_core::mcp::address(server, &kept.values)
                .map_err(|error| Error::new(Code::BadRequest, format!("{error:#}")))?
        };
        let signs = |(name, _): &(String, String)| name.eq_ignore_ascii_case("authorization");
        // Servers on this machine are what tests stand up.
        let pinned = reachable(name, &url, true).await?;
        if headers.iter().any(signs) {
            return Ok(Relay {
                url,
                headers,
                pinned,
            });
        }
        let _one = self.shared.refreshing.lock().await;
        let kept = self.shared.lock().kept.sign_ins.get(&url).cloned();
        if let Some(kept) = kept {
            match runner_core::mcp::refreshed(&url, &kept, true).await {
                Ok((token, again)) => {
                    if let Some(again) = again {
                        self.shared.lock().kept.sign_ins.insert(url.clone(), again);
                    }
                    headers.push(("authorization".into(), format!("Bearer {token}")));
                }
                // The server then asks for one, which the user sees.
                Err(error) if runner_core::mcp::needs_sign_in(&error) => {}
                Err(error) => {
                    let message = format!("Could not refresh the sign-in to {name}: {error:#}");
                    return Err(Error::new(Code::Unavailable, message));
                }
            }
        }
        Ok(Relay {
            url,
            headers,
            pinned,
        })
    }

    async fn ask_work(&self, run: &str, work: Work) -> Result<Worked> {
        if self.shared.lock().entry(run)?.run.coordinator {
            return Err(project::unavailable());
        }
        let session = work.stops();
        let worked = self.work.ask(run, work).await?;
        if let (Some(session), Worked::Done) = (session, &worked) {
            // While it works or asks, its agent says so as it goes on.
            self.change(run, |entry| {
                if !matches!(entry.run.status, Status::Running | Status::Asking) {
                    let stopped = stopped_one(&entry.events, session);
                    entry.events.extend(stopped);
                    entry.touch();
                }
                Ok(((), None))
            })?;
        }
        Ok(worked)
    }

    async fn next_work(&self, runner: &Runner, wait: Duration) -> Result<Option<Asked>> {
        self.shared.lock().entry(&runner.run).map(drop)?;
        Ok(self.work.next(&runner.run, wait).await)
    }

    async fn did_work(&self, runner: &Runner, did: Did) -> Result<()> {
        self.shared.lock().entry(&runner.run).map(drop)?;
        self.work.answer(&runner.run, did);
        Ok(())
    }
}

/// Do each launch in turn.
async fn launch(
    shared: Arc<Shared>,
    launcher: impl Launcher,
    mut queue: mpsc::UnboundedReceiver<Launch>,
) {
    while let Some(launch) = queue.recv().await {
        let (before, runner, run) = match launch {
            Launch::Start {
                before,
                runner,
                run,
            } => (before, runner, run),
            Launch::Delete(runner) => {
                let _ = launcher.stop(&runner).await;
                let _ = launcher.forget(&runner.run).await;
                continue;
            }
        };
        if let Some(before) = before {
            let _ = launcher.stop(&before).await;
        }
        let leads = |shared: &Shared| {
            let mut state = shared.lock();
            state.entry(&runner.run).is_ok_and(|entry| {
                entry.leads(&runner).is_ok() || (entry.woken && entry.attempt == runner.attempt)
            })
        };
        if !leads(&shared) {
            continue;
        }
        if let Err(error) = launcher.start(&runner, &run).await {
            if let Ok(entry) = shared.lock().entry(&runner.run) {
                entry.ended(&runner, &format!("{error:#}"));
            }
            shared.changes.send_replace(());
        }
    }
}

/// Send `run`'s updates after the event numbered `after`, as
/// `service::Service::watch_run` does, until the receiver is dropped.
async fn follow(shared: Arc<Shared>, run: String, mut after: i64, sender: mpsc::Sender<Update>) {
    let mut changes = shared.changes.subscribe();
    let mut waiting = None;
    let mut shown = None;
    loop {
        let mut updates = Vec::new();
        {
            let mut state = shared.lock();
            let Ok(entry) = state.entry(&run) else {
                return;
            };
            entry.times.resize(entry.events.len(), Some(now()));
            let events = entry.events.iter().zip(&entry.times);
            for (seq, (event, at)) in (1..).zip(events).skip(after.max(0) as usize) {
                updates.push(Update::Saved {
                    seq,
                    event: event.clone(),
                    at: *at,
                });
                after = seq;
            }
            let now: Vec<String> = entry
                .inputs
                .iter()
                .filter_map(|input| match input {
                    Event::User { text, images, .. } => Some(said(text, images.len())),
                    _ => None,
                })
                .collect();
            if waiting.as_ref() != Some(&now) {
                updates.push(Update::Waiting(now.clone()));
                waiting = Some(now);
            }
            let reply = &entry.reply;
            if reply.after <= after {
                let (more, now) = catch_up(
                    shown,
                    reply.after,
                    reply.restarts,
                    &reply.thinking,
                    &reply.text,
                );
                updates.extend(more);
                shown = Some(now);
            }
        }
        for update in updates {
            if sender.send(update).await.is_err() {
                return;
            }
        }
        tokio::select! {
            () = sender.closed() => return,
            changed = changes.changed() => if changed.is_err() {
                return;
            },
        }
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}
