use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use axum::body::Bytes;
use reqwest::{Method, StatusCode, Url, header};
use rig_core::http_client::DynHttpClient;
use rig_core::providers::auth::AuthContext;
use runner_core::changes::{Changed, Changes};
use runner_core::event::{Answer, Event, Image, Live, Outcome, last_own, to_subagent};
use runner_core::github::GitHub;
use runner_core::model::ModelChoice;
use runner_core::past::Look;
use runner_core::picture::Picture;
use runner_core::project::{Action, Listing, Notes, Organize, Project, Reviewed};
use runner_core::subagents::Stops;
use runner_core::{Provider, RejectedToken, Store, Tokens};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;

use crate::{
    AccessToken, Allowance, AnswerTo, Change, ChangeRun, Code, Empty, EnvironmentStatus, Error,
    ForgetEnvironment, ForgetSignIn, GitHubStatus, HEARTBEAT, LeftRunning, LentGitHub, LiveItem,
    LiveText, Loaded, LoginStatus, LookedBack, MakeChange, Message, MessageSubagent, MoveIn,
    MoveOut, MovedOut, NewRun, NextWork, PushEnvironment, PushGitHub, PushLogin, PushSetup,
    PushSignIn, Result, Run, RunnerSetup, STOP_POLL, Save, Saved, SetupChange, SetupStatus, Stop,
    StopSubagent, SubagentName, Unsend, Update, routes, slack,
};

use crate::project;
use crate::server::{NO_FORM, NO_METHOD, NO_ROUTE};
use crate::work::{Asked, Did, NextAsked, WORK_TIME, Work, Worked};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Silence after which a stream counts as lost: three heartbeats missed.
const SILENCE: Duration = HEARTBEAT.saturating_mul(3);
/// Waits between tries; the last repeats.
const BACKOFF: [Duration; 5] = [
    Duration::from_millis(100),
    Duration::from_millis(300),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
];
/// How long live text gathers before it is sent on.
const LIVE_BATCH: Duration = Duration::from_millis(50);

/// The app's client, with the install token. It tries again for up to 15
/// seconds where the rules allow it.
#[derive(Clone)]
pub struct Client {
    http: Http,
}

impl Client {
    /// `server` has to be `https`, unless it is on this machine: the install
    /// token and the sign-ins are sent to it.
    pub fn new(server: &str, install_token: &str) -> Result<Self> {
        let token = Token::Fixed(install_token.into());
        let http = Http::new(server, token, Duration::from_secs(15))?;
        if http.base.scheme() != "https" && !is_local(&http.base) {
            let message = "The server's address has to start with https://.";
            return Err(Error::new(Code::BadRequest, message));
        }
        Ok(Self { http })
    }

    /// How long to keep trying a request that may pass if tried again.
    pub fn with_patience(mut self, patience: Duration) -> Self {
        self.http.patience = patience;
        self
    }

    pub async fn login(&self, provider: Provider) -> Result<LoginStatus> {
        self.http.get(routes::sign_in(provider).login, None).await
    }

    /// Give the server the user's sign-in. If no answer comes it may
    /// have it, and is not sent it again: by then it may have refreshed it,
    /// and the one here would put a used-up token back. Ask
    /// [`Client::login`] first.
    pub async fn push_login(&self, provider: Provider, login: &PushLogin) -> Result<LoginStatus> {
        let url = self.http.url(routes::sign_in(provider).login, None);
        self.http
            .send(Method::PUT, url, Some(login), Repeat::IfUnsent)
            .await
    }

    pub async fn delete_login(&self, provider: Provider) -> Result<()> {
        let url = self.http.url(routes::sign_in(provider).login, None);
        let deleted = self
            .http
            .send(Method::DELETE, url, None::<&Empty>, Repeat::Safe);
        deleted.await.map(|Empty {}| ())
    }

    pub async fn access_token(&self, provider: Provider) -> Result<AccessToken> {
        self.access_after(provider, None).await
    }

    pub async fn access_after(
        &self,
        provider: Provider,
        rejected: Option<RejectedToken>,
    ) -> Result<AccessToken> {
        self.http
            .token(routes::sign_in(provider).token, None, rejected)
            .await
    }

    pub async fn github(&self) -> Result<GitHubStatus> {
        self.http.get(routes::GITHUB, None).await
    }

    /// What is left of the selected subscription on the server.
    pub async fn limits(&self, provider: Provider) -> Result<Allowance> {
        self.http.get(routes::sign_in(provider).limits, None).await
    }

    /// The access to GitHub the server holds, if any, for one use.
    pub async fn github_token(&self) -> Result<Option<GitHub>> {
        let lent: LentGitHub = self.http.get(routes::GITHUB_TOKEN, None).await?;
        Ok(lent.github)
    }

    /// Give the server a GitHub token for the user's runs.
    pub async fn push_github(&self, github: &PushGitHub) -> Result<GitHubStatus> {
        let url = self.http.url(routes::GITHUB, None);
        self.http
            .send(Method::PUT, url, Some(github), Repeat::Safe)
            .await
    }

    pub async fn delete_github(&self) -> Result<()> {
        let url = self.http.url(routes::GITHUB, None);
        let deleted = self
            .http
            .send(Method::DELETE, url, None::<&Empty>, Repeat::Safe);
        deleted.await.map(|Empty {}| ())
    }

    /// The Slack settings and the version to use for a check or change: those
    /// of the project's own Slack or, without one, of that for all other runs.
    pub async fn slack(&self, project: Option<&str>) -> Result<slack::Status> {
        self.http
            .send(
                Method::GET,
                self.slack_url(project),
                None::<&Empty>,
                Repeat::Never,
            )
            .await
    }

    fn slack_url(&self, project: Option<&str>) -> Url {
        match project {
            Some(_) => self.http.url(routes::PROJECT_SLACK, project),
            None => self.http.url(routes::SLACK, None),
        }
    }

    /// Check the tokens and owner without saving anything.
    pub async fn check_slack(
        &self,
        project: Option<&str>,
        probe: &slack::Probe,
    ) -> Result<slack::Check> {
        let route = match project {
            Some(_) => routes::PROJECT_SLACK_CHECK,
            None => routes::SLACK_CHECK,
        };
        let url = self.http.url(route, project);
        self.http
            .send(Method::POST, url, Some(probe), Repeat::Never)
            .await
    }

    /// If the reply is lost, ask [`Self::slack`] what was saved before trying again.
    pub async fn save_slack(
        &self,
        project: Option<&str>,
        update: &slack::Update,
    ) -> Result<slack::Status> {
        self.check_model(&update.config.model).await?;
        let url = self.slack_url(project);
        self.http
            .send(Method::PUT, url, Some(update), Repeat::Never)
            .await
    }

    /// Forget only the version of the settings the user saw.
    pub async fn delete_slack(&self, project: Option<&str>, version: i64) -> Result<slack::Status> {
        let mut url = self.slack_url(project);
        url.query_pairs_mut()
            .append_pair("version", &version.to_string());
        self.http
            .send(Method::DELETE, url, None::<&Empty>, Repeat::Never)
            .await
    }

    /// Every Slack that is set up, the one for all other runs first.
    pub async fn slack_connections(&self) -> Result<Vec<slack::Connection>> {
        let url = self.http.url(routes::SLACK_CONNECTIONS, None);
        self.http
            .send(Method::GET, url, None::<&Empty>, Repeat::Never)
            .await
    }

    /// Use a Slack for something else. Returns its settings there.
    pub async fn move_slack(&self, change: &slack::Move) -> Result<slack::Status> {
        let url = self.http.url(routes::SLACK_CONNECTIONS, None);
        self.http
            .send(Method::POST, url, Some(change), Repeat::Never)
            .await
    }

    /// The user's setup as the server holds it.
    pub async fn setup(&self) -> Result<SetupStatus> {
        self.http.get(routes::SETUP, None).await
    }

    /// Give the server the user's setup, and the values its `${NAME}`s stand
    /// for, in place of what it holds.
    pub async fn push_setup(&self, push: &PushSetup) -> Result<SetupStatus> {
        let url = self.http.url(routes::SETUP, None);
        self.http
            .send(Method::PUT, url, Some(push), Repeat::Safe)
            .await
    }

    /// The changes runs in the cloud made that the app has not made yet.
    pub async fn setup_changes(&self) -> Result<Vec<SetupChange>> {
        self.http.get(routes::SETUP_CHANGES, None).await
    }

    /// Have the server forget the changes up to `through`, made here too.
    pub async fn forget_setup_changes(&self, through: i64) -> Result<()> {
        let mut url = self.http.url(routes::SETUP_CHANGES, None);
        url.query_pairs_mut()
            .append_pair("through", &through.to_string());
        let sent = self
            .http
            .send(Method::DELETE, url, None::<&Empty>, Repeat::Safe);
        sent.await.map(|Empty {}| ())
    }

    /// Give the server a sign-in of its own to one of the user's servers.
    pub async fn push_sign_in(&self, sign_in: &PushSignIn) -> Result<SetupStatus> {
        let url = self.http.url(routes::SIGN_INS, None);
        self.http
            .send(Method::PUT, url, Some(sign_in), Repeat::Safe)
            .await
    }

    pub async fn forget_sign_in(&self, url: &str) -> Result<SetupStatus> {
        let forget = ForgetSignIn { url: url.into() };
        let route = self.http.url(routes::SIGN_INS, None);
        self.http
            .send(Method::DELETE, route, Some(&forget), Repeat::Safe)
            .await
    }

    /// Have a run of the Mac go on here. Asked again, the same move finds
    /// the run it made.
    pub async fn move_in(&self, moved: &MoveIn) -> Result<Run> {
        self.check_model(&moved.model).await?;
        let url = self.http.url(routes::MOVED_IN, None);
        let wait = Duration::from_secs(300);
        self.http
            .call(Method::POST, url, Some(moved), Repeat::Safe, wait)
            .await
    }

    /// The run with its files, to move to the Mac. Its runner packs them,
    /// started for that if it was gone, which may take minutes.
    pub async fn move_out(&self, run: &str) -> Result<MoveOut> {
        let url = self.http.url(routes::MOVE_OUT, Some(run));
        let wait = crate::WAKE_TIME + crate::work::WORK_TIME + Duration::from_secs(60);
        self.http
            .call(Method::POST, url, Some(&Empty {}), Repeat::Safe, wait)
            .await
    }

    /// Forget the run, which moved here from the Mac, if it never started.
    pub async fn unmove(&self, run: &str) -> Result<()> {
        let url = self.http.url(routes::UNMOVE, Some(run));
        let _: Empty = self
            .http
            .send(Method::POST, url, Some(&Empty {}), Repeat::Safe)
            .await?;
        Ok(())
    }

    /// End the run, which the Mac has now, as it was with `moved.seq` events.
    pub async fn moved_out(&self, run: &str, moved: &MovedOut) -> Result<()> {
        let url = self.http.url(routes::MOVED_OUT, Some(run));
        let _: Empty = self
            .http
            .send(Method::POST, url, Some(moved), Repeat::Safe)
            .await?;
        Ok(())
    }

    /// The environment of each repository that has one.
    pub async fn environments(&self) -> Result<Vec<EnvironmentStatus>> {
        self.http.get(routes::ENVIRONMENTS, None).await
    }

    /// Give the server a repository's environment, in place of the one it has.
    pub async fn push_environment(&self, push: &PushEnvironment) -> Result<EnvironmentStatus> {
        let url = self.http.url(routes::ENVIRONMENTS, None);
        self.http
            .send(Method::PUT, url, Some(push), Repeat::Safe)
            .await
    }

    pub async fn forget_environment(&self, repo: &str) -> Result<()> {
        let url = self.http.url(routes::ENVIRONMENTS, None);
        let forget = ForgetEnvironment { repo: repo.into() };
        let sent = self
            .http
            .send(Method::DELETE, url, Some(&forget), Repeat::Safe);
        sent.await.map(|Empty {}| ())
    }

    /// Older servers send unknown models to ChatGPT. Check for the provider's
    /// own route before sending a prompt, files or a change.
    async fn check_model(&self, model: &str) -> Result<()> {
        let provider = Provider::for_model(model);
        if provider != Provider::ChatGpt {
            self.login(provider).await?;
        }
        Ok(())
    }

    pub async fn automations(&self) -> Result<Vec<crate::automation::Automation>> {
        let url = self.http.url(routes::AUTOMATIONS, None);
        self.http
            .send(Method::GET, url, None::<&Empty>, Repeat::Never)
            .await
    }

    pub async fn change_automation(&self, change: &crate::automation::Change) -> Result<()> {
        if let crate::automation::Action::Save { spec } = &change.action {
            self.check_model(&spec.model).await?;
        }
        let url = self.http.url(routes::AUTOMATIONS, None);
        self.http
            .send(Method::POST, url, Some(change), Repeat::Never)
            .await
            .map(|Empty {}| ())
    }

    pub async fn project(&self, run: &str) -> Result<Project> {
        self.http.get(routes::PROJECT, Some(run)).await
    }

    pub async fn save_project(&self, run: &str, version: i64, notes: &Notes) -> Result<Project> {
        let url = self.http.url(routes::PROJECT, Some(run));
        let update = project::Update {
            version,
            notes: notes.clone(),
        };
        self.http
            .send(Method::PUT, url, Some(&update), Repeat::Never)
            .await
    }

    /// Every project on the server, the oldest first.
    pub async fn projects(&self) -> Result<Vec<Listing>> {
        self.http.get(routes::PROJECTS, None).await
    }

    pub async fn project_by_id(&self, id: &str) -> Result<Project> {
        self.http.get(routes::PROJECT_BY_ID, Some(id)).await
    }

    pub async fn save_project_by_id(
        &self,
        id: &str,
        version: i64,
        notes: &Notes,
    ) -> Result<Project> {
        let url = self.http.url(routes::PROJECT_BY_ID, Some(id));
        let update = project::Update {
            version,
            notes: notes.clone(),
        };
        self.http
            .send(Method::PUT, url, Some(&update), Repeat::Never)
            .await
    }

    /// Make a project, or change its name or repositories, never its notes.
    pub async fn organize_project(&self, change: &Organize) -> Result<Project> {
        let url = self.http.url(routes::PROJECTS, None);
        self.http
            .send(Method::POST, url, Some(change), Repeat::Never)
            .await
    }

    pub async fn create_coordinator(&self, new: &NewRun) -> Result<Run> {
        self.create(routes::COORDINATORS, None, new).await
    }

    /// The same, but only if the repository is still in `project`.
    pub async fn create_project_coordinator(&self, project: &str, new: &NewRun) -> Result<Run> {
        self.create(routes::PROJECT_COORDINATORS, Some(project), new)
            .await
    }

    pub async fn create_run(&self, new: &NewRun) -> Result<Run> {
        match &new.project {
            Some(project) => self.create(routes::PROJECT_RUNS, Some(project), new).await,
            None => self.create(routes::RUNS, None, new).await,
        }
    }

    async fn create(&self, route: &str, project: Option<&str>, new: &NewRun) -> Result<Run> {
        self.check_model(&new.model).await?;
        self.takes(&new.id, &new.images).await?;
        let url = self.http.url(route, project);
        self.http
            .send(Method::POST, url, Some(new), Repeat::Safe)
            .await
    }

    pub async fn runs(&self) -> Result<Vec<Run>> {
        self.http.get(routes::RUNS, None).await
    }

    pub async fn run(&self, run: &str) -> Result<Run> {
        self.http.get(routes::RUN, Some(run)).await
    }

    pub async fn change_run(&self, run: &str, change: &ChangeRun) -> Result<Run> {
        if let Some(model) = &change.model {
            self.check_model(model).await?;
        }
        let url = self.http.url(routes::RUN, Some(run));
        self.http
            .send(Method::PATCH, url, Some(change), Repeat::Safe)
            .await
    }

    /// Delete the run with all it saved, whatever it is doing.
    pub async fn delete_run(&self, run: &str) -> Result<()> {
        let url = self.http.url(routes::RUN, Some(run));
        let deleted = self
            .http
            .send(Method::DELETE, url, None::<&Empty>, Repeat::Safe);
        deleted.await.map(|Empty {}| ())
    }

    /// The runs now, and again whenever one changes. Reconnects by itself
    /// for as long as the receiver is kept.
    pub async fn watch_runs(&self) -> Result<mpsc::Receiver<Vec<Run>>> {
        let url = self.http.url(routes::WATCH_RUNS, None);
        let lines = self.http.open(url.clone()).await?;
        Ok(watch(self.http.clone(), lines, AllRuns(url)))
    }

    /// Sent again only when it surely did not arrive, so a lost reply is an
    /// error even if the message got through.
    pub async fn send_message(&self, run: &str, message: impl Into<Message>) -> Result<()> {
        let message = message.into();
        self.takes(run, &message.images).await?;
        let url = self.http.url(routes::MESSAGES, Some(run));
        let sent = self
            .http
            .send(Method::POST, url, Some(&message), Repeat::IfUnsent);
        sent.await.map(|Empty {}| ())
    }

    /// Take back a message the agent has not read, as
    /// `service::Service::unsend` does. If the reply is lost, the message may
    /// be gone with it.
    pub async fn unsend(&self, run: &str, at: usize, text: &str) -> Result<Option<Message>> {
        let url = self.http.url(routes::UNSEND, Some(run));
        let body = Unsend {
            at,
            text: text.to_owned(),
        };
        // Its images come with it, which take a while on a slow line.
        let wait = Duration::from_secs(120);
        self.http
            .call(Method::POST, url, Some(body), Repeat::IfUnsent, wait)
            .await
    }

    /// The image `id` of the run's, if the server has it.
    pub async fn image(&self, run: &str, id: &str) -> Result<Option<Picture>> {
        self.http.image(routes::IMAGE, run, id).await
    }

    /// Whether the server knows what to do with `images`, if there are any:
    /// an error if it is from before there were images, before it has heard
    /// of what they are sent with.
    async fn takes(&self, run: &str, images: &[Picture]) -> Result<()> {
        if let Some(picture) = images.first() {
            self.image(run, &picture.image.id).await?;
        }
        Ok(())
    }

    pub async fn answer(&self, run: &str, call_id: &str, answer: Answer) -> Result<()> {
        let url = self.http.url(routes::ANSWER, Some(run));
        let call_id = call_id.into();
        let body = AnswerTo { call_id, answer };
        let sent = self.http.send(Method::POST, url, Some(&body), Repeat::Safe);
        sent.await.map(|Empty {}| ())
    }

    /// Have the run's runner do `work` on its files. It is sent once, as the
    /// work may not be safe to repeat.
    pub async fn work(&self, run: &str, work: &Work) -> Result<Worked> {
        let url = self.http.url(routes::WORK, Some(run));
        let wait = WORK_TIME + Duration::from_secs(10);
        let worked: Worked = self
            .http
            .call(Method::POST, url, Some(work), Repeat::Never, wait)
            .await?;
        worked.into_result()
    }

    /// All the run changed in its files, from where it started to now.
    pub async fn changes(&self, run: &str) -> Result<Changes> {
        match self.work(run, &Work::Changes).await? {
            Worked::Changes { changes } => Ok(changes),
            _ => Err(Error::internal("the runner answered something else")),
        }
    }

    /// Take `file`, as the user saw it, back to how it was when the run
    /// started, or with `part` only that part of it.
    pub async fn take_back(&self, run: &str, file: &Changed, part: Option<usize>) -> Result<()> {
        let work = Work::TakeBack {
            file: file.clone(),
            part,
        };
        self.work(run, &work).await.map(drop)
    }

    /// Stop the command that goes on as `session` alone, and let the rest go
    /// on.
    pub async fn stop_command(&self, run: &str, session: u32) -> Result<()> {
        self.work(run, &Work::StopCommand { session })
            .await
            .map(drop)
    }

    /// The end of what the command of the call `call_id` of the run printed
    /// so far. None if that is not kept.
    pub async fn printed(&self, run: &str, call_id: &str) -> Result<Option<String>> {
        let call_id = call_id.to_owned();
        match self.work(run, &Work::Printed { call_id }).await? {
            Worked::Printed { text } => Ok(text),
            _ => Err(Error::internal("the runner answered something else")),
        }
    }

    /// Say something to the subagent that the call `call_id` of the run
    /// started, which wakes it if it ended.
    pub async fn message_subagent(&self, run: &str, call_id: &str, text: &str) -> Result<()> {
        let url = self.http.url(routes::MESSAGE_SUBAGENT, Some(run));
        let body = MessageSubagent {
            call_id: call_id.to_owned(),
            text: text.to_owned(),
        };
        let sent = self
            .http
            .send(Method::POST, url, Some(&body), Repeat::Never);
        sent.await.map(|Empty {}| ())
    }

    /// Give a subagent of the run another name. An empty one brings back what
    /// its agent called it.
    pub async fn rename_subagent(&self, run: &str, call_id: &str, name: &str) -> Result<Run> {
        let change = ChangeRun {
            subagent: Some(SubagentName {
                call_id: call_id.to_owned(),
                name: name.to_owned(),
            }),
            ..ChangeRun::default()
        };
        self.change_run(run, &change).await
    }

    /// Stop the subagent that the call `call_id` of the run started, and let
    /// the rest go on.
    pub async fn stop_subagent(&self, run: &str, call_id: &str) -> Result<()> {
        let url = self.http.url(routes::STOP_SUBAGENT, Some(run));
        let call_id = call_id.to_owned();
        let body = StopSubagent { call_id };
        let sent = self.http.send(Method::POST, url, Some(&body), Repeat::Safe);
        sent.await.map(|Empty {}| ())
    }

    /// Have the run's agent read what the user wrote now, as
    /// `service::Service::read_now` does.
    pub async fn read_now(&self, run: &str) -> Result<()> {
        let url = self.http.url(routes::READ_NOW, Some(run));
        let sent = self
            .http
            .send(Method::POST, url, None::<&Empty>, Repeat::Safe);
        sent.await.map(|Empty {}| ())
    }

    pub async fn cancel_run(&self, run: &str) -> Result<()> {
        let url = self.http.url(routes::CANCEL, Some(run));
        let sent = self
            .http
            .send(Method::POST, url, None::<&Empty>, Repeat::Safe);
        sent.await.map(|Empty {}| ())
    }

    /// Follow a run from just after the event numbered `after`, as
    /// `service::Service::watch_run` does. A lost connection is picked up
    /// again from the last event received, losing and repeating nothing
    /// saved, for as long as the receiver is kept.
    pub async fn watch_run(&self, run: &str, after: i64) -> Result<mpsc::Receiver<Update>> {
        let follow = Follow {
            url: self.http.url(routes::WATCH_RUN, Some(run)),
            after,
            waiting: None,
            text: String::new(),
            thinking: String::new(),
            catching_up: false,
            caught: None,
        };
        let lines = self.http.open(follow.at()).await?;
        Ok(watch(self.http.clone(), lines, follow))
    }

    /// One look at a run: the events it saved after the one numbered
    /// `after`, and the messages waiting for its agent now. Tells whether a
    /// message whose reply was lost arrived.
    pub async fn look(&self, run: &str, after: i64) -> Result<(Vec<Event>, Vec<String>)> {
        let mut url = self.http.url(routes::WATCH_RUN, Some(run));
        url.query_pairs_mut()
            .append_pair("after", &after.to_string());
        let mut lines = self.http.open(url).await?;
        let mut events = Vec::new();
        loop {
            match lines.next().await {
                Some(Update::Saved { seq, event, .. })
                    if seq == after + events.len() as i64 + 1 =>
                {
                    events.push(event);
                }
                Some(Update::Waiting(waiting)) => return Ok((events, waiting)),
                Some(_) => {
                    let message = "The server sent the run's events out of order.";
                    return Err(Error::new(Code::Internal, message));
                }
                None => {
                    let message = "The server stopped answering partway.";
                    return Err(Error::new(Code::Unreachable, message));
                }
            }
        }
    }
}

/// Runs on the desktop get their tokens from the server too.
impl Tokens for Client {
    async fn access_token(
        &self,
        provider: Provider,
        rejected: Option<RejectedToken>,
    ) -> anyhow::Result<AuthContext> {
        Ok(self.access_after(provider, rejected).await?.into())
    }
}

/// Why a runner should stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Told {
    /// The user pressed Stop.
    Stop,
    /// Another runner is in charge of the run now.
    Replaced,
}

/// A runner's client, for its own run, with its pod's token. It is the
/// runner's [`Store`] and [`Tokens`], and tries again for up to five minutes
/// where the rules allow it.
#[derive(Clone)]
pub struct RunnerClient {
    http: Http,
    run: String,
    /// The number of the run's last event, and of the last that is not a
    /// subagent's, when this runner knows them.
    last: Arc<Mutex<Option<(i64, i64)>>>,
    live: Arc<OnceLock<mpsc::Sender<(i64, Live)>>>,
    /// The subagents the user stopped alone, as far as [`Self::stopped`] heard.
    stops: Arc<Stops>,
    /// The user wrote to the run or to one of its subagents.
    wrote: Arc<Notify>,
    /// They want it read now.
    hurried: Arc<Notify>,
}

impl RunnerClient {
    pub fn new(server: &str, run: &str, token: &str) -> Result<Self> {
        Self::with(server, run, Token::Fixed(token.into()))
    }

    /// With the token in the file at `path`, read again for each request
    /// because Kubernetes replaces it from time to time.
    pub fn with_token_file(server: &str, run: &str, path: impl Into<PathBuf>) -> Result<Self> {
        Self::with(server, run, Token::File(path.into()))
    }

    /// With the token `source` gives, asked again for each request: in a pod,
    /// from a process the agent's commands cannot reach.
    pub fn with_token_source(
        server: &str,
        run: &str,
        source: impl Fn() -> std::io::Result<String> + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::with(server, run, Token::Source(Arc::new(source)))
    }

    fn with(server: &str, run: &str, token: Token) -> Result<Self> {
        Ok(Self {
            http: Http::new(server, token, Duration::from_secs(300))?,
            run: run.into(),
            last: Arc::default(),
            live: Arc::default(),
            stops: Arc::default(),
            wrote: Arc::default(),
            hurried: Arc::default(),
        })
    }

    /// How long to keep trying a request that may pass if tried again.
    pub fn with_patience(mut self, patience: Duration) -> Self {
        self.http.patience = patience;
        self
    }

    fn project_aware(&self, route: &str) -> Url {
        let mut url = self.http.url(route, Some(&self.run));
        url.set_query(Some(routes::PROJECT_SUPPORT));
        url
    }

    /// The run, and everything saved so far.
    pub async fn load(&self) -> Result<Loaded> {
        let url = self.project_aware(routes::RUNNER);
        let loaded: Loaded = self
            .http
            .send(Method::GET, url, None::<&Empty>, Repeat::Safe)
            .await?;
        let last = loaded.events.len() as i64;
        *lock(&self.last) = Some((last, last_own(&loaded.events, last).unwrap_or(0)));
        Ok(loaded)
    }

    /// Make one change, sending it again until it is answered.
    pub async fn save(&self, save: &Save) -> Result<Saved> {
        let url = self.project_aware(routes::SAVE);
        self.http
            .send(Method::POST, url, Some(save), Repeat::Safe)
            .await
    }

    /// Show live text to watchers. Never sent again: it may be lost.
    pub async fn post_live(&self, live: &LiveText) -> Result<()> {
        let url = self.http.url(routes::LIVE, Some(&self.run));
        let sent = self.http.send(Method::POST, url, Some(live), Repeat::Never);
        sent.await.map(|Empty {}| ())
    }

    /// Tell the user which commands are running beside this runner.
    pub async fn left_running(&self, left: &LeftRunning) -> Result<()> {
        let url = self.http.url(routes::COMMANDS, Some(&self.run));
        let sent = self.http.send(Method::POST, url, Some(left), Repeat::Safe);
        sent.await.map(|Empty {}| ())
    }

    /// Return once this runner should stop, and why. Keeps asking through any
    /// outage, and hears meanwhile which subagents the user stops alone, and
    /// when they write.
    pub async fn stopped(&self) -> Result<Told> {
        let mut url = self.http.url(routes::STOP, Some(&self.run));
        let mut known = 0;
        loop {
            url.set_query(Some(&format!("changes={known}")));
            let wait = STOP_POLL + Duration::from_secs(10);
            let asked = self
                .http
                .call(Method::GET, url.clone(), None::<Empty>, Repeat::Safe, wait);
            match asked.await {
                Ok(Stop { stop: true, .. }) => return Ok(Told::Stop),
                Ok(Stop {
                    subagents,
                    changes,
                    read_now,
                    ..
                }) if changes > known => {
                    self.stops.set(subagents);
                    self.wrote.notify_one();
                    if read_now > known {
                        self.hurried.notify_one();
                    }
                    known = changes;
                }
                Ok(_) => {}
                Err(error) if error.code == Code::Replaced => return Ok(Told::Replaced),
                Err(error) if error.code.is_transient() => {}
                Err(error) => return Err(error),
            }
        }
    }

    /// Wait until the run has work for this runner: true. At once if the run
    /// is running, or else when the user writes, answers or presses Stop.
    /// False once the server tells this runner to go.
    pub async fn next(&self) -> Result<bool> {
        let url = self.http.url(routes::NEXT, Some(&self.run));
        let wait = STOP_POLL + Duration::from_secs(10);
        loop {
            let asked =
                self.http
                    .call(Method::POST, url.clone(), None::<Empty>, Repeat::Safe, wait);
            match asked.await {
                Ok(NextWork { work: true }) => return Ok(true),
                Ok(NextWork { work: false }) => {}
                Err(error) if error.code == Code::Replaced => return Ok(false),
                Err(error) => return Err(error),
            }
        }
    }

    /// The files the run moved here with, if it did.
    pub async fn pack(&self) -> Result<Option<crate::Pack>> {
        let url = self.http.url(routes::RUNNER_PACK, Some(&self.run));
        let wait = Duration::from_secs(300);
        let packed: crate::Packed = self
            .http
            .call(Method::GET, url, None::<Empty>, Repeat::Safe, wait)
            .await?;
        Ok(packed.pack)
    }

    /// The next work the user asks of the run's files, if any comes within
    /// [`STOP_POLL`].
    pub async fn next_work(&self) -> Result<Option<Asked>> {
        let url = self.http.url(routes::RUNNER_WORK, Some(&self.run));
        let wait = STOP_POLL + Duration::from_secs(10);
        let asked: NextAsked = self
            .http
            .call(Method::GET, url, None::<Empty>, Repeat::Safe, wait)
            .await?;
        Ok(asked.asked)
    }

    /// Pass what came of work on to the user.
    pub async fn did(&self, did: &Did) -> Result<()> {
        let url = self.http.url(routes::RUNNER_DID, Some(&self.run));
        let sent = self.http.send(Method::POST, url, Some(did), Repeat::Safe);
        sent.await.map(|Empty {}| ())
    }

    /// What `look` finds in the other runs on the run's repository, as the
    /// model reads it.
    pub async fn look_back(&self, look: &Look) -> Result<String> {
        let url = self.http.url(routes::LOOK_BACK, Some(&self.run));
        let found: LookedBack = self
            .http
            .send(Method::POST, url, Some(look), Repeat::Safe)
            .await?;
        Ok(found.text)
    }

    /// A lost reply can be fetched again by the same call.
    pub async fn project_action(&self, call_id: &str, action: &Action) -> Result<String> {
        let url = self.http.url(routes::PROJECT_ACTION, Some(&self.run));
        let call = project::Call {
            call_id: call_id.into(),
            action: action.clone(),
        };
        self.http
            .send(Method::POST, url, Some(&call), Repeat::Safe)
            .await
    }

    /// A completed review is already in the run's history on the server.
    /// Keep the old cursor on an uncertain reply: never save a second action.
    pub async fn review_project(&self, call_id: &str, action: &Action) -> Result<Reviewed> {
        let Some((after, _)) = *lock(&self.last) else {
            return Ok(Reviewed::unavailable());
        };
        let mut url = self.http.url(routes::PROJECT_REVIEW, Some(&self.run));
        url.set_query(Some(routes::REVIEW_REASON));
        let call = project::Call {
            call_id: call_id.into(),
            action: action.clone(),
        };
        let review = project::Review { after, call };
        let result: Result<Reviewed> = self
            .http
            .call(
                Method::POST,
                url,
                Some(&review),
                Repeat::Safe,
                Duration::from_secs(105),
            )
            .await;
        let reviewed = match result {
            // A server from before trusted reviews still checks human approvals.
            Err(error) if error.code == Code::NotFound => return Ok(Reviewed::unavailable()),
            Ok(Reviewed::Saved(events)) if events.is_empty() => return Ok(Reviewed::unavailable()),
            other => other?,
        };
        if let Reviewed::Saved(saved) = &reviewed {
            let last = after + saved.len() as i64;
            *lock(&self.last) = Some((last, last));
        }
        Ok(reviewed)
    }

    /// A ChatGPT access token, while this runner is in charge of its run.
    pub async fn token(&self) -> Result<AccessToken> {
        self.token_for(Provider::ChatGpt).await
    }

    pub async fn token_for(&self, provider: Provider) -> Result<AccessToken> {
        self.http
            .get(routes::sign_in(provider).runner_token, Some(&self.run))
            .await
    }

    /// Make `change` to the user's setup, which the user allowed a call of
    /// this run to make.
    pub async fn change_setup(&self, change: &runner_core::setup::Change) -> Result<RunnerSetup> {
        let url = self.http.url(routes::RUNNER_SETUP, Some(&self.run));
        let change = MakeChange {
            change: change.clone(),
        };
        self.http
            .send(Method::POST, url, Some(&change), Repeat::Safe)
            .await
    }

    /// Where this runner reaches the user's web server `name`, through the
    /// server, signed in with its own token.
    pub fn mcp_url(&self, name: &str) -> String {
        let mut url = self.http.url(routes::RUNNER_MCP, Some(&self.run));
        if let Ok(mut segments) = url.path_segments_mut() {
            segments.pop().push(name);
        }
        url.to_string()
    }

    /// Make `change` after the last event this runner knows of. If it is not
    /// sure what that is, because a save failed, it finds out first.
    async fn change(&self, change: Change) -> Result<Saved> {
        let known = *lock(&self.last);
        let (after, own) = match known {
            Some(known) => known,
            None => {
                self.load().await?;
                lock(&self.last).unwrap_or_default()
            }
        };
        let save = Save { after, change };
        let saved = self.save(&save).await;
        *lock(&self.last) = saved.as_ref().ok().map(|saved| {
            let new = save.change.saves(&saved.inputs);
            (saved.last, last_own(&new, saved.last).unwrap_or(own))
        });
        saved
    }
}

impl Store for RunnerClient {
    fn id(&self) -> String {
        self.run.clone()
    }

    /// As [`Self::stopped`] hears, while that is asked.
    async fn subagent_stopped(&self, call_id: &str) {
        self.stops.wait(call_id).await;
    }

    async fn load(&self) -> anyhow::Result<Vec<Event>> {
        Ok(RunnerClient::load(self).await?.events)
    }

    async fn take_inputs(&self) -> anyhow::Result<Vec<Event>> {
        Ok(self.change(Change::TAKE_INPUTS).await?.inputs)
    }

    async fn take_for_subagents(&self) -> anyhow::Result<(Vec<Event>, Vec<Event>)> {
        let take = Change::TakeInputs {
            only_for_subagents: true,
        };
        let saved = self.change(take).await?;
        Ok((saved.inputs, saved.waiting))
    }

    /// As [`Self::stopped`] hears, while that is asked.
    async fn wrote(&self) {
        self.wrote.notified().await;
    }

    /// As [`Self::stopped`] hears, while that is asked.
    async fn hurried(&self) {
        self.hurried.notified().await;
    }

    async fn append(&self, events: &[Event], pictures: &[Picture]) -> anyhow::Result<()> {
        // One that its agent writes to is no longer stopped, here and there.
        for woken in events.iter().filter_map(to_subagent) {
            self.stops.change(woken, false);
        }
        let (events, images) = (events.to_vec(), pictures.to_vec());
        self.change(Change::Append { events, images }).await?;
        Ok(())
    }

    async fn picture(&self, image: &Image) -> anyhow::Result<Option<Picture>> {
        match self
            .http
            .image(routes::RUNNER_IMAGE, &self.run, &image.id)
            .await
        {
            // The server is from before there were images, so it has none.
            Err(error) if error.code == Code::NotFound => Ok(None),
            picture => Ok(picture?),
        }
    }

    async fn finish(&self, outcome: Outcome) -> anyhow::Result<Vec<Event>> {
        Ok(self.change(Change::Finish { outcome }).await?.inputs)
    }

    async fn wait(&self, question: Option<Event>) -> anyhow::Result<Vec<Event>> {
        Ok(self.change(Change::Wait { question }).await?.inputs)
    }

    fn live(&self, live: Live) {
        let Some((_, after)) = *lock(&self.last) else {
            return;
        };
        let sender = self.live.get_or_init(|| {
            let (sender, receiver) = mpsc::channel(1024);
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let url = self.http.url(routes::LIVE, Some(&self.run));
                runtime.spawn(send_live(self.http.clone(), url, receiver));
            }
            sender
        });
        let _ = sender.try_send((after, live));
    }
}

impl Tokens for RunnerClient {
    async fn other_models(
        &self,
        provider: Provider,
        _http: &DynHttpClient,
    ) -> anyhow::Result<Vec<ModelChoice>> {
        // An optional list must not hold up the turn through five minutes of retries.
        let path = routes::sign_in(provider).runner_models;
        let list = self.http.get(path, Some(&self.run));
        Ok(tokio::time::timeout(REQUEST_TIMEOUT, list).await??)
    }

    async fn access_token(
        &self,
        provider: Provider,
        rejected: Option<RejectedToken>,
    ) -> anyhow::Result<AuthContext> {
        Ok(self
            .http
            .token(
                routes::sign_in(provider).runner_token,
                Some(&self.run),
                rejected,
            )
            .await?
            .into())
    }
}

impl From<AccessToken> for AuthContext {
    fn from(token: AccessToken) -> Self {
        Self {
            api_key: token.access_token.into(),
            account_id: token.account_id,
            api_base: None,
        }
    }
}

/// Send live text on in batches, the latest reply's only, until the client
/// is dropped.
async fn send_live(http: Http, url: Url, mut receiver: mpsc::Receiver<(i64, Live)>) {
    while let Some(first) = receiver.recv().await {
        tokio::time::sleep(LIVE_BATCH).await;
        let mut batch = vec![first];
        while let Ok(more) = receiver.try_recv() {
            batch.push(more);
        }
        let after = batch.last().map_or(0, |(after, _)| *after);
        let mut live: Vec<LiveItem> = Vec::new();
        for (_, item) in batch.into_iter().filter(|(of, _)| *of == after) {
            match (live.last_mut(), item) {
                (Some(LiveItem(Live::Text(text))), Live::Text(more)) => text.push_str(&more),
                (Some(LiveItem(Live::Thinking(text))), Live::Thinking(more)) => {
                    text.push_str(&more)
                }
                (_, Live::Restart) => live = vec![LiveItem(Live::Restart)],
                (_, item) => live.push(LiveItem(item)),
            }
        }
        let body = LiveText { after, live };
        let sent = http.call::<Empty>(
            Method::POST,
            url.clone(),
            Some(body),
            Repeat::Never,
            REQUEST_TIMEOUT,
        );
        let _ = sent.await;
    }
}

fn is_local(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    let ip = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>();
    host == "localhost" || ip.is_ok_and(|ip| ip.is_loopback())
}

/// When a request may be sent again.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Repeat {
    /// Whenever no answer came.
    Safe,
    /// Only when it surely was not done.
    IfUnsent,
    Never,
}

#[derive(Clone)]
enum Token {
    Fixed(String),
    File(PathBuf),
    Source(Arc<dyn Fn() -> std::io::Result<String> + Send + Sync>),
}

#[derive(Clone)]
struct Http {
    client: reqwest::Client,
    base: Url,
    token: Token,
    patience: Duration,
}

/// How a try failed.
enum Failure {
    /// The server answered, so trying again answers the same unless the code
    /// is `unavailable`.
    Answered(Error),
    /// It never reached the server.
    Unsent(Error),
    /// No complete answer came; it may have been done.
    Lost(Error),
}

impl Http {
    fn new(server: &str, token: Token, patience: Duration) -> Result<Self> {
        let base = Url::parse(server)
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
            .ok_or_else(|| {
                Error::new(Code::BadRequest, format!("{server} is not a server's URL."))
            })?;
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            // What we send holds tokens, so it goes nowhere else.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(Error::internal)?;
        Ok(Self {
            client,
            base,
            token,
            patience,
        })
    }

    /// The URL of `route`, for `run` if it names one.
    /// `id` is the run's or the project's, whichever `route` is about.
    fn url(&self, route: &str, id: Option<&str>) -> Url {
        let mut url = self.base.clone();
        url.set_query(None);
        if let Ok(mut segments) = url.path_segments_mut() {
            segments.pop_if_empty();
            for part in route.trim_start_matches('/').split('/') {
                segments.push(if ["{run}", "{project}"].contains(&part) {
                    id.unwrap_or_default()
                } else {
                    part
                });
            }
        }
        url
    }

    async fn token(
        &self,
        route: &str,
        run: Option<&str>,
        rejected: Option<RejectedToken>,
    ) -> Result<AccessToken> {
        match rejected {
            None => self.get(route, run).await,
            Some(bad) => {
                self.send(Method::POST, self.url(route, run), Some(&bad), Repeat::Safe)
                    .await
            }
        }
    }

    async fn get<T: DeserializeOwned>(&self, route: &str, run: Option<&str>) -> Result<T> {
        let url = self.url(route, run);
        self.send(Method::GET, url, None::<&Empty>, Repeat::Safe)
            .await
    }

    async fn image(&self, route: &str, run: &str, id: &str) -> Result<Option<Picture>> {
        let mut url = self.url(route, Some(run));
        if let Ok(mut segments) = url.path_segments_mut() {
            segments.pop().push(id);
        }
        let image: Option<Picture> = self
            .send(Method::GET, url, None::<&Empty>, Repeat::Safe)
            .await?;
        Ok(image.filter(|picture| picture.image.id == id))
    }

    async fn send<T: DeserializeOwned>(
        &self,
        method: Method,
        url: Url,
        body: Option<&impl Serialize>,
        repeat: Repeat,
    ) -> Result<T> {
        self.call(method, url, body, repeat, REQUEST_TIMEOUT).await
    }

    /// Send a request, and again as `repeat` and the error codes allow, until
    /// the client's patience runs out.
    async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        url: Url,
        body: Option<impl Serialize>,
        repeat: Repeat,
        timeout: Duration,
    ) -> Result<T> {
        let body = body.map(|body| serde_json::to_vec(&body).expect("requests are plain data"));
        // Images take a while on a slow line: this allows for 1 Mbit/s.
        let size = body.as_ref().map_or(0, Vec::len) as u64;
        let timeout = timeout + Duration::from_secs(size >> 17);
        let give_up = Instant::now() + self.patience;
        let mut waits = BACKOFF.iter().chain(std::iter::repeat(&BACKOFF[4]));
        // A try that may have been done. A later one that surely was not
        // does not change that.
        let mut unsure = None;
        loop {
            let reply = self.once(&method, &url, body.as_deref(), timeout).await;
            let (error, again) = match reply {
                Ok(reply) => return read(&reply),
                Err(Failure::Answered(error)) if error.code != Code::Unavailable => {
                    return Err(error);
                }
                Err(Failure::Answered(error) | Failure::Unsent(error)) => {
                    (unsure.clone().unwrap_or(error), true)
                }
                Err(Failure::Lost(error)) => {
                    unsure = Some(error.clone());
                    (error, repeat == Repeat::Safe)
                }
            };
            let wait = *waits.next().expect("it repeats");
            if !again || repeat == Repeat::Never || Instant::now() + wait > give_up {
                return Err(error);
            }
            tokio::time::sleep(wait).await;
        }
    }

    async fn once(
        &self,
        method: &Method,
        url: &Url,
        body: Option<&[u8]>,
        timeout: Duration,
    ) -> std::result::Result<Bytes, Failure> {
        let mut request = self
            .request(method.clone(), url.clone())
            .map_err(Failure::Answered)?
            .timeout(timeout);
        if let Some(body) = body {
            request = request
                .header(header::CONTENT_TYPE, "application/json")
                .body(body.to_vec());
        }
        let response = request.send().await.map_err(failed)?;
        let status = response.status();
        let body = response
            .bytes()
            .await
            .map_err(|error| Failure::Lost(Error::new(Code::Unreachable, lost(&error))))?;
        if status.is_success() {
            return Ok(body);
        }
        Err(refused(status, &body))
    }

    fn request(&self, method: Method, url: Url) -> Result<reqwest::RequestBuilder> {
        let token = match &self.token {
            Token::Fixed(token) => token.clone(),
            Token::File(path) => std::fs::read_to_string(path)
                .map_err(|error| {
                    let message =
                        format!("Could not read the token in {}: {error}", path.display());
                    Error::new(Code::Unauthorized, message)
                })?
                .trim()
                .to_owned(),
            Token::Source(source) => source()
                .map_err(|error| {
                    let message = format!("Could not get the pod's token: {error}");
                    Error::new(Code::Unauthorized, message)
                })?
                .trim()
                .to_owned(),
        };
        Ok(self.client.request(method, url).bearer_auth(token))
    }

    /// Start a stream of lines, trying again as a GET may.
    async fn open(&self, url: Url) -> Result<Lines> {
        let give_up = Instant::now() + self.patience;
        let mut waits = BACKOFF.iter().chain(std::iter::repeat(&BACKOFF[4]));
        loop {
            let error = match self.start(&url).await {
                Ok(lines) => return Ok(lines),
                Err(Failure::Answered(error)) if error.code != Code::Unavailable => {
                    return Err(error);
                }
                Err(Failure::Answered(error) | Failure::Unsent(error) | Failure::Lost(error)) => {
                    error
                }
            };
            let wait = *waits.next().expect("it repeats");
            if Instant::now() + wait > give_up {
                return Err(error);
            }
            tokio::time::sleep(wait).await;
        }
    }

    async fn start(&self, url: &Url) -> std::result::Result<Lines, Failure> {
        let request = self
            .request(Method::GET, url.clone())
            .map_err(Failure::Answered)?;
        let response = request.send().await.map_err(failed)?;
        let status = response.status();
        if !status.is_success() {
            let body = response.bytes().await.unwrap_or_default();
            return Err(refused(status, &body));
        }
        Ok(Lines {
            response,
            buffer: Vec::new(),
        })
    }
}

fn read<T: DeserializeOwned>(reply: &[u8]) -> Result<T> {
    // A deserialization error can quote a credential from a malformed reply.
    serde_json::from_slice(reply).map_err(|error| {
        let message = format!(
            "The server's reply was not understood, at line {} column {}.",
            error.line(),
            error.column()
        );
        Error::new(Code::Internal, message)
    })
}

fn failed(error: reqwest::Error) -> Failure {
    if error.is_connect() {
        let message = format!("Could not reach the server: {}", cause(&error));
        return Failure::Unsent(Error::new(Code::Unreachable, message));
    }
    Failure::Lost(Error::new(Code::Unreachable, lost(&error)))
}

fn lost(error: &reqwest::Error) -> String {
    let cause = if error.is_timeout() {
        "it took too long".into()
    } else {
        cause(error)
    };
    format!("The server did not answer, so it may or may not have done this: {cause}")
}

/// The innermost reason for `error`, which says the most.
fn cause(error: &(dyn std::error::Error + 'static)) -> String {
    let mut inner = error;
    while let Some(source) = inner.source() {
        inner = source;
    }
    inner.to_string()
}

/// What an answer other than success means. A proxy's answer with no error
/// of ours in it says only that the server was out of reach, not whether the
/// request got there first.
fn refused(status: StatusCode, body: &[u8]) -> Failure {
    if let Ok(mut error) = serde_json::from_slice::<Error>(body) {
        // What this app sends is in the form that a server of its age expects.
        if [NO_ROUTE, NO_METHOD].contains(&&*error.message) || error.message.starts_with(NO_FORM) {
            error.message = "The server is older than this app and cannot do this yet.".into();
        }
        return Failure::Answered(error);
    }
    let message = format!("The server is out of reach ({status}).");
    match status {
        StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE | StatusCode::GATEWAY_TIMEOUT => {
            Failure::Lost(Error::new(Code::Unreachable, message))
        }
        _ => Failure::Answered(Error::new(
            Code::Internal,
            format!("The server failed ({status})."),
        )),
    }
}

/// A stream of JSON lines.
struct Lines {
    response: reqwest::Response,
    buffer: Vec<u8>,
}

impl Lines {
    /// The next value, or None once the stream ends, breaks, goes quiet for
    /// too long, or sends something that is not one.
    async fn next<T: DeserializeOwned>(&mut self) -> Option<T> {
        loop {
            if let Some(end) = self.buffer.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=end).collect();
                if line.trim_ascii().is_empty() {
                    continue;
                }
                return serde_json::from_slice(&line).ok();
            }
            let chunk = tokio::time::timeout(SILENCE, self.response.chunk()).await;
            self.buffer.extend_from_slice(&chunk.ok()?.ok()??);
        }
    }
}

/// How a watch carries on after a lost connection.
trait Resume: Send + 'static {
    type Item: DeserializeOwned + Send;

    /// Where to carry on from.
    fn at(&self) -> Url;

    /// What to pass on of `item`. None if the stream went wrong, and has to
    /// be started again.
    fn pass(&mut self, item: Self::Item) -> Option<Vec<Self::Item>>;

    /// The connection was lost.
    fn lost(&mut self) {}
}

/// Pass on what `lines` brings, starting it again whenever it is lost, until
/// the receiver is dropped or the server refuses for good.
fn watch<R: Resume>(http: Http, lines: Lines, mut resume: R) -> mpsc::Receiver<R::Item> {
    let (sender, receiver) = mpsc::channel(256);
    tokio::spawn(async move {
        let mut lines = lines;
        loop {
            while let Some(item) = lines.next().await {
                let Some(items) = resume.pass(item) else {
                    break;
                };
                for item in items {
                    if sender.send(item).await.is_err() {
                        return;
                    }
                }
            }
            resume.lost();
            lines = loop {
                let opened = tokio::select! {
                    () = sender.closed() => return,
                    opened = http.open(resume.at()) => opened,
                };
                match opened {
                    Ok(lines) => break lines,
                    Err(error) if error.code.is_transient() => {}
                    Err(_) => return,
                }
            };
        }
    });
    receiver
}

struct AllRuns(Url);

impl Resume for AllRuns {
    type Item = Vec<Run>;

    fn at(&self) -> Url {
        self.0.clone()
    }

    fn pass(&mut self, runs: Vec<Run>) -> Option<Vec<Vec<Run>>> {
        Some(vec![runs])
    }
}

/// What a run's watch has passed on, to carry on from without losing or
/// repeating anything.
struct Follow {
    url: Url,
    after: i64,
    /// None until the server first says. That is passed on even if there are
    /// none, as it comes once all that was saved before has.
    waiting: Option<Vec<String>>,
    /// The live text passed on since the last saved event.
    text: String,
    /// And the thinking before it.
    thinking: String,
    /// The connection was started again, and has not yet sent the reply so
    /// far, which is its first live text, after its thinking if there is any.
    catching_up: bool,
    /// The thinking so far, while catching up.
    caught: Option<String>,
}

impl Resume for Follow {
    type Item = Update;

    fn at(&self) -> Url {
        let mut url = self.url.clone();
        url.query_pairs_mut()
            .append_pair("after", &self.after.to_string());
        url
    }

    fn pass(&mut self, update: Update) -> Option<Vec<Update>> {
        let pass = match update {
            Update::Saved { seq, .. } if seq <= self.after => vec![],
            Update::Saved { seq, .. } if seq != self.after + 1 => return None,
            Update::Saved { seq, event, at } => {
                self.after = seq;
                // One of a subagent's says nothing of the reply being written.
                if last_own(std::slice::from_ref(&event), seq).is_some() {
                    self.text.clear();
                    self.thinking.clear();
                    self.catching_up = false;
                    self.caught = None;
                }
                vec![Update::Saved { seq, event, at }]
            }
            Update::Waiting(texts) if self.waiting.as_ref() == Some(&texts) => vec![],
            Update::Waiting(texts) => {
                self.waiting = Some(texts.clone());
                vec![Update::Waiting(texts)]
            }
            Update::Live(Live::Restart) => {
                self.text.clear();
                self.thinking.clear();
                self.catching_up = false;
                self.caught = None;
                vec![Update::Live(Live::Restart)]
            }
            Update::Live(Live::Thinking(thinking)) if self.catching_up => {
                self.caught = Some(thinking);
                vec![]
            }
            Update::Live(Live::Text(text)) if std::mem::take(&mut self.catching_up) => {
                let thinking = self.caught.take().unwrap_or_default();
                let rests = thinking
                    .strip_prefix(self.thinking.as_str())
                    .zip(text.strip_prefix(self.text.as_str()));
                let mut pass = Vec::new();
                let (more, rest) = match rests {
                    Some((more, rest)) => (more.to_owned(), rest.to_owned()),
                    None => {
                        // The reply started again while the connection was lost.
                        if !self.text.is_empty() || !self.thinking.is_empty() {
                            pass.push(Update::Live(Live::Restart));
                        }
                        (thinking.clone(), text.clone())
                    }
                };
                (self.thinking, self.text) = (thinking, text);
                if !more.is_empty() {
                    pass.push(Update::Live(Live::Thinking(more)));
                }
                if !rest.is_empty() {
                    pass.push(Update::Live(Live::Text(rest)));
                }
                pass
            }
            Update::Live(Live::Thinking(thinking)) if thinking.is_empty() => vec![],
            Update::Live(Live::Thinking(thinking)) => {
                self.thinking.push_str(&thinking);
                vec![Update::Live(Live::Thinking(thinking))]
            }
            Update::Live(Live::Text(text)) if text.is_empty() => vec![],
            Update::Live(Live::Text(text)) => {
                self.text.push_str(&text);
                vec![Update::Live(Live::Text(text))]
            }
        };
        Some(pass)
    }

    fn lost(&mut self) {
        self.catching_up = true;
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn follow() -> Follow {
        Follow {
            url: Url::parse("http://127.0.0.1/v1/runs/r/watch").unwrap(),
            after: 0,
            waiting: None,
            text: String::new(),
            thinking: String::new(),
            catching_up: false,
            caught: None,
        }
    }

    fn text(text: &str) -> Update {
        Update::Live(Live::Text(text.into()))
    }

    #[test]
    fn a_malformed_reply_never_quotes_a_token() {
        let reply = br#"{"version":"made-up-slack-secret"}"#;
        let error = read::<slack::Status>(reply).unwrap_err();
        assert_eq!(error.code, Code::Internal);
        assert!(!error.message.contains("made-up-slack-secret"));
    }

    #[test]
    fn the_app_sends_its_tokens_in_the_clear_only_to_this_machine() {
        for good in [
            "https://gratefulagents.example",
            "http://localhost:8080",
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
        ] {
            assert!(Client::new(good, "t").is_ok(), "{good}");
        }
        for bad in [
            "http://gratefulagents.example",
            "http://localhost.example",
            "http://127.0.0.1.example",
            "http://10.0.0.1",
        ] {
            assert!(Client::new(bad, "t").is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn a_redirect_takes_nothing_elsewhere() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let here = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let elsewhere = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", here.local_addr().unwrap());
        let to = elsewhere.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = here.accept().await {
                let _ = stream.read(&mut [0; 4096]).await;
                let reply = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nlocation: http://{to}/\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        });
        let client = Client::new(&url, "t").unwrap();
        let client = client.with_patience(Duration::from_millis(300));
        let login = PushLogin {
            access_token: "a".into(),
            refresh_token: "r".into(),
            id_token: None,
            expires_at: 0,
            account_id: None,
        };
        assert!(client.push_login(Provider::ChatGpt, &login).await.is_err());
        let followed = tokio::time::timeout(Duration::from_millis(200), elsewhere.accept());
        assert!(followed.await.is_err(), "the sign-in went elsewhere");
    }

    #[test]
    fn a_reconnected_watch_repeats_no_text() {
        let mut follow = follow();
        let none = Update::Waiting(vec![]);
        assert_eq!(follow.pass(none.clone()), Some(vec![none.clone()]));
        assert_eq!(follow.pass(text("Hel")), Some(vec![text("Hel")]));
        follow.lost();
        assert_eq!(follow.pass(none), Some(vec![]));
        assert_eq!(follow.pass(text("Hello")), Some(vec![text("lo")]));
        assert_eq!(follow.pass(text(" you")), Some(vec![text(" you")]));

        // The reply started again while the connection was lost.
        follow.lost();
        let restart = Update::Live(Live::Restart);
        assert_eq!(
            follow.pass(text("Hi")),
            Some(vec![restart.clone(), text("Hi")])
        );

        // The thinking before it, likewise.
        let thinking = |text: &str| Update::Live(Live::Thinking(text.into()));
        assert_eq!(follow.pass(restart.clone()), Some(vec![restart.clone()]));
        assert_eq!(follow.pass(thinking("Pl")), Some(vec![thinking("Pl")]));
        follow.lost();
        assert_eq!(follow.pass(thinking("Plan")), Some(vec![]));
        assert_eq!(follow.pass(text("")), Some(vec![thinking("an")]));
        assert_eq!(follow.pass(text("So")), Some(vec![text("So")]));
        follow.lost();
        assert_eq!(follow.pass(thinking("Look")), Some(vec![]));
        assert_eq!(follow.pass(text("")), Some(vec![restart, thinking("Look")]));
    }

    #[test]
    fn a_watch_neither_skips_nor_repeats_an_event() {
        let mut follow = follow();
        let saved = |seq| Update::Saved {
            seq,
            event: Event::user("hi"),
            at: None,
        };
        assert_eq!(follow.pass(saved(1)), Some(vec![saved(1)]));
        assert_eq!(follow.pass(saved(1)), Some(vec![]));
        assert_eq!(follow.pass(saved(3)), None);
        assert_eq!(follow.at().query(), Some("after=1"));
    }

    #[test]
    fn routes_are_put_under_the_server_url() {
        let http = Http::new(
            "http://127.0.0.1:9/base/",
            Token::Fixed("t".into()),
            Duration::ZERO,
        )
        .unwrap();
        let url = http.url(routes::MESSAGES, Some("a/b"));
        assert_eq!(url.path(), "/base/v1/runs/a%2Fb/messages");
        assert!(Http::new("file:///x", Token::Fixed("t".into()), Duration::ZERO).is_err());
    }
}
