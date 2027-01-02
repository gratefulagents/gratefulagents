//! A server to run tasks on as well as this Mac. The app keeps its address
//! separate from its private install token file. While one is set
//! up it keeps the sign-ins ([`crate::share`]), and runs here ask it
//! for access tokens. Nothing here waits for it: a server that is away, slow
//! or wrong only shows as such.
//!
//! It keeps the user's GitHub token too, and lends it to this app to list and
//! clone repositories with. Without a server this Mac keeps it, until one
//! is set up that has none.

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, ensure};
use api::{
    Client, Code, GitHubAccount, GitHubStatus, LoginStatus, PushGitHub, PushSignIn, SetupStatus,
};
use rig_core::providers::auth::AuthContext;
use runner_core::github::{self, GitHub};
use runner_core::login::Login;
use runner_core::mcp::{self, Server};
use runner_core::{ByProvider, Provider, RejectedToken};
use serde::{Deserialize, Serialize};
use service::{Credentials, Service, TokenSource};
use tokio::sync::{Notify, watch};
use tokio::time::Instant;

use crate::share::{self, Sharing};

/// How often the server is asked how it is while it answers.
const CHECK: Duration = Duration::from_secs(5);
/// And while it does not.
const RECHECK: Duration = Duration::from_secs(2);
/// How long a run here waits for an access token from the server.
const ASK: Duration = Duration::from_secs(5);
/// How long runs here use the token kept here instead, once the server failed
/// to give one.
const AWAY: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct Cloud(Arc<Inner>);

struct Inner {
    home: PathBuf,
    service: Service,
    credentials: Credentials,
    state: watch::Sender<State>,
    runs: watch::Sender<Vec<api::Run>>,
    /// Checking on the server and following its runs.
    work: Mutex<Vec<tokio::task::AbortHandle>>,
    /// Wakes the check to go again now.
    poke: Arc<Notify>,
    /// One change to the sign-in at a time.
    sharing: tokio::sync::Mutex<()>,
    /// The setup the server was last given, one sync at a time.
    given: tokio::sync::Mutex<Option<Vec<u8>>>,
    /// GitHub's API.
    github: String,
}

/// What the app shows of the server.
#[derive(Clone, Default)]
pub struct State {
    /// Its address, while one is set up.
    pub server: Option<String>,
    client: Option<Client>,
    pub reach: Reach,
    pub accounts: ByProvider<Account>,
    /// The GitHub access it last said it holds, or while none is set up, the
    /// one kept here.
    pub github: Option<GitHubStatus>,
    pub setup: Option<SetupStatus>,
}

impl State {
    /// Use the client from the same snapshot as the address shown to the user.
    pub(crate) fn client(&self) -> Option<Client> {
        self.client.clone()
    }

    /// Normally runs here and in the cloud use the same sign-in. While two
    /// different accounts are kept, their model lists need not agree.
    pub(crate) fn separate_models(&self) -> bool {
        Provider::ALL.into_iter().any(|p| {
            let account = &self.accounts[p];
            account.on_server() && account.kept_here()
        })
    }

    /// Only for new runs. Keep a custom default if the server has its plan.
    pub fn model_for_cloud<'a>(&self, preferred: &'a str) -> Option<&'a str> {
        if self.accounts[Provider::for_model(preferred)].on_server() {
            return Some(preferred);
        }
        Provider::ALL
            .into_iter()
            .find(|&provider| self.accounts[provider].on_server())
            .map(Provider::default_model)
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Account {
    pub login: Option<LoginStatus>,
    pub sharing: Sharing,
    pub signed_in: bool,
}

impl Account {
    /// A sign-in kept only on this Mac cannot start a run on the server.
    pub fn on_server(&self) -> bool {
        self.login.as_ref().is_some_and(|login| login.signed_in)
    }

    pub(crate) fn kept_here(&self) -> bool {
        matches!(self.sharing, Sharing::Other | Sharing::Kept(_))
    }

    fn local(service: &Service, signed_in: fn(&Login) -> bool) -> ByProvider<Self> {
        ByProvider::new(|provider| Self {
            signed_in: signed_in(service.login(provider)),
            ..Self::default()
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Reach {
    #[default]
    Checking,
    Answering,
    /// It does not answer now, and is asked again: why.
    Away(String),
    /// It answers, but refuses us: why.
    Refused(String),
}

/// What is kept in cloud.json. Never the token.
#[derive(Serialize, Deserialize)]
struct Settings {
    server: String,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Cloud {
    /// The server set up in `home`, if any, checked from now on.
    pub async fn open(home: &Path, service: Service) -> Self {
        Self::open_with(home, service, github::API).await
    }

    /// As [`Cloud::open`], with GitHub's API at `github`.
    async fn open_with(home: &Path, service: Service, github: &str) -> Self {
        let credentials = Credentials::new(home);
        let cloud = Self(Arc::new(Inner {
            home: home.to_owned(),
            service,
            state: watch::Sender::new(alone(home, &credentials).await),
            credentials,
            runs: watch::Sender::new(Vec::new()),
            work: Mutex::default(),
            poke: Arc::default(),
            sharing: tokio::sync::Mutex::new(()),
            given: tokio::sync::Mutex::default(),
            github: github.into(),
        }));
        let Some(Settings { server }) = std::fs::read(settings(home))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        else {
            return cloud;
        };
        let why = match cloud.0.credentials.install_token(&server).await {
            Ok(Some(token)) => match Client::new(&server, &token) {
                Ok(client) => {
                    cloud.start(server, token, client);
                    return cloud;
                }
                Err(error) => error.message,
            },
            Ok(None) => "Enter the install token again to reconnect this Mac to the server.".into(),
            Err(error) => format!("{error:#}"),
        };
        cloud.0.state.send_replace(State {
            server: Some(server),
            reach: Reach::Refused(why),
            accounts: Account::local(&cloud.0.service, Login::is_signed_in),
            ..State::default()
        });
        cloud
    }

    pub fn state(&self) -> watch::Receiver<State> {
        self.0.state.subscribe()
    }

    /// The server's runs, as it last listed them.
    pub fn runs(&self) -> watch::Receiver<Vec<api::Run>> {
        self.0.runs.subscribe()
    }

    pub fn client(&self) -> Option<Client> {
        self.0.state.borrow().client.clone()
    }

    /// Check on the server now: after signing in here, or to try handing
    /// the sign-in over again.
    pub fn check_now(&self) {
        self.0.poke.notify_one();
    }

    /// Set up `server`, if it answers to `token`, or say what is wrong.
    pub async fn connect(&self, server: &str, token: &str) -> std::result::Result<(), String> {
        let server = server.trim().trim_end_matches('/').to_owned();
        let token = token.trim().to_owned();
        if server.is_empty() {
            return Err("Give the server’s address.".into());
        }
        if token.is_empty() {
            return Err("Give the server’s install token.".into());
        }
        let client = Client::new(&server, &token).map_err(|error| error.message)?;
        let probe = client.clone().with_patience(Duration::from_secs(3));
        if let Err(error) = probe.login(Provider::ChatGpt).await {
            return Err(explain(&server, &error));
        }
        // Don't leave a usable token behind if the settings can't be saved.
        let saved = serde_json::to_vec(&Settings {
            server: server.clone(),
        })
        .map_err(anyhow::Error::from)
        .and_then(|bytes| Ok(std::fs::write(settings(&self.0.home), bytes)?));
        saved.map_err(|error| format!("Could not keep the server’s address: {error:#}"))?;
        self.0
            .credentials
            .save_server(Some(&service::Server {
                address: server.clone(),
                install_token: token.clone(),
            }))
            .await
            .map_err(|error| format!("{error:#}"))?;
        self.hand_github_over(&client).await;
        self.start(server, token, client);
        Ok(())
    }

    /// Forget the server. Its runs go on there, out of sight. A sign-in it
    /// keeps stays there, so this Mac has to sign in again; one never handed
    /// to it stays here.
    pub async fn disconnect(&self) -> Result<()> {
        let _one = self.0.sharing.lock().await;
        self.stop();
        for provider in Provider::ALL {
            let login = self.0.service.login(provider);
            if login.whole().await?.is_some() {
                login.take_back().await?;
            } else {
                login.forget().await?;
            }
            self.0.service.set_tokens(provider, None);
        }
        self.0.service.share_server(None);
        self.0.credentials.save_server(None).await?;
        match std::fs::remove_file(settings(&self.0.home)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error)?,
            _ => {}
        }
        self.0
            .state
            .send_replace(alone(&self.0.home, &self.0.credentials).await);
        self.0.runs.send_replace(Vec::new());
        Ok(())
    }

    /// Check the store as well as the last poll: a handover can outlive the app.
    async fn settled_login(&self, provider: Provider) -> Result<&Login> {
        let login = self.0.service.login(provider);
        ensure!(
            login.handing().await?.is_none()
                && !matches!(
                    self.0.state.borrow().accounts[provider].sharing,
                    Sharing::Unsure(_)
                ),
            "This sign-in is still being handed to the server. Check Cloud settings before signing out."
        );
        Ok(login)
    }

    /// Sign out only on this Mac, never of a copy kept for offline use.
    pub async fn sign_out_local(&self, provider: Provider) -> Result<()> {
        let one = self.0.sharing.lock().await;
        let login = self.settled_login(provider).await?;
        {
            let whole = login.whole().await?.is_some();
            let state = self.0.state.borrow();
            let account = &state.accounts[provider];
            // With no server to ask, a copy it left is all there is to sign out of.
            let left = state.client.is_none();
            ensure!(
                left || (whole && (!account.on_server() || account.kept_here())),
                "Your server keeps this sign-in, so this Mac cannot sign out alone. Check the \
                 server under Cloud, or disconnect it there."
            );
        }
        if self.0.state.borrow().server.is_none() {
            login.sign_out().await?;
        } else {
            // Never revoke a token the server might also be using.
            login.forget().await?;
        }
        self.0.state.send_modify(|state| {
            let account = &mut state.accounts[provider];
            account.signed_in = account.on_server();
            if account.sharing != Sharing::Unsupported {
                account.sharing = Sharing::Done;
            }
        });
        drop(one);
        self.check_now();
        Ok(())
    }

    /// Sign out on the server and forget its access-only copy.
    pub async fn sign_out(&self, provider: Provider) -> Result<()> {
        let one = self.0.sharing.lock().await;
        let client = self.client().context("No server is set up.")?;
        let login = self.settled_login(provider).await?;
        ensure!(
            login.whole().await?.is_none() && !self.0.state.borrow().accounts[provider].kept_here(),
            "Sign out on this Mac first or choose the server’s sign-in in Cloud settings."
        );
        client.delete_login(provider).await?;
        // A new local sign-in may have arrived while the server answered.
        if login.whole().await?.is_none() && login.handing().await?.is_none() {
            login.forget().await?;
        }
        self.0.state.send_modify(|state| {
            let account = &mut state.accounts[provider];
            account.signed_in = login.is_signed_in();
            account.login = None;
        });
        drop(one);
        self.check_now();
        Ok(())
    }

    /// Settle a server that has another account's sign-in: replace it with
    /// the one here, or give up the one here and use the server's.
    pub async fn choose(&self, provider: Provider, mine: bool) -> Result<()> {
        let one = self.0.sharing.lock().await;
        let client = self.client().context("No server is set up.")?;
        let login = self.0.service.login(provider);
        let sharing = if mine {
            let server = client.login(provider).await?;
            share::share(login, &client, &server, true).await?
        } else {
            login.forget().await?;
            Sharing::Done
        };
        self.0
            .state
            .send_modify(|state| state.accounts[provider].sharing = sharing);
        drop(one);
        self.check_now();
        Ok(())
    }

    /// Take a GitHub token in place of any other. The server keeps it, and
    /// this Mac only while there is none.
    pub async fn give_github(&self, token: String) -> Result<()> {
        let push = PushGitHub { token };
        let github = match self.client() {
            Some(client) => client.push_github(&push).await?,
            None => {
                let api = github::Api::new(&self.0.github)?;
                let (github, expires_at) = api.whose(push.checked()?).await?;
                let account = GitHubAccount::of(&github, expires_at);
                std::fs::write(github_file(&self.0.home), serde_json::to_vec(&account)?)?;
                self.0.credentials.save_github(Some(&github)).await?;
                GitHubStatus {
                    account: Some(account),
                }
            }
        };
        self.0
            .state
            .send_modify(|state| state.github = Some(github));
        Ok(())
    }

    /// Forget the GitHub token, on the server and here.
    pub async fn forget_github(&self) -> Result<()> {
        if let Some(client) = self.client() {
            client.delete_github().await?;
        }
        self.drop_github().await?;
        self.0
            .state
            .send_modify(|state| state.github = Some(GitHubStatus::default()));
        Ok(())
    }

    /// The user's access to GitHub, for one use here, if they gave any: the
    /// server's, or the one kept here.
    pub async fn borrow_github(&self) -> Result<Option<GitHub>> {
        let lent = match self.client() {
            Some(client) => client.with_patience(ASK).github_token().await,
            None => Ok(None),
        };
        match lent {
            Ok(Some(github)) => Ok(Some(github)),
            Ok(None) => self.0.credentials.github().await,
            Err(error) => match self.0.credentials.github().await {
                Ok(Some(github)) => Ok(Some(github)),
                _ => Err(error.into()),
            },
        }
    }

    async fn drop_github(&self) -> Result<()> {
        self.0.credentials.save_github(None).await?;
        match std::fs::remove_file(github_file(&self.0.home)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    /// Give the server the setup here now, as before a run there goes on
    /// with values the user just typed in.
    pub async fn sync_setup(&self) -> Result<()> {
        let client = self.client().context("No server is set up.")?;
        let mut given = self.0.given.lock().await;
        let status = crate::sync::sync(&self.0.service, &client, &mut given).await?;
        self.0.state.send_modify(|state| state.setup = Some(status));
        Ok(())
    }

    /// Sign in to the user's web server `server` for runs in the cloud. The
    /// sign-in goes to the server, and nothing of it stays here: each place
    /// refreshes its own, as a refresh token is used once.
    pub async fn sign_in_for_cloud(
        &self,
        server: &Server,
        open: impl FnOnce(String),
    ) -> Result<()> {
        let client = self.client().context("No server is set up.")?;
        let values = self.0.service.values()?;
        let (url, _) = mcp::address(server, &values)?;
        let sign_in = mcp::sign_in_for_cloud(server, &values, open).await?;
        let status = client.push_sign_in(&PushSignIn { url, sign_in }).await?;
        self.0.state.send_modify(|state| state.setup = Some(status));
        Ok(())
    }

    /// Have the server forget its sign-in to the server at `url`.
    pub async fn forget_cloud_sign_in(&self, url: &str) -> Result<()> {
        let client = self.client().context("No server is set up.")?;
        let status = client.forget_sign_in(url).await?;
        self.0.state.send_modify(|state| state.setup = Some(status));
        Ok(())
    }

    /// Have a server just set up keep the token kept here, if it has none.
    /// If that fails it stays here, and works here.
    async fn hand_github_over(&self, client: &Client) {
        let Ok(Some(GitHub { token, .. })) = self.0.credentials.github().await else {
            return;
        };
        let has_none = client.github().await.is_ok_and(|it| it.account.is_none());
        if has_none && client.push_github(&PushGitHub { token }).await.is_ok() {
            let _ = self.drop_github().await;
        }
    }

    fn start(&self, server: String, install_token: String, client: Client) {
        self.stop();
        // Runs in the background, which outlast this app, ask it too.
        self.0.service.share_server(Some(service::Server {
            address: server.clone(),
            install_token,
        }));
        self.0.state.send_replace(State {
            server: Some(server),
            client: Some(client.clone()),
            // Its sign-in may well work, even if the copy here has run out.
            accounts: Account::local(&self.0.service, Login::is_kept),
            ..State::default()
        });
        // Runs here ask the server for tokens from now on.
        for provider in Provider::ALL {
            let tokens = ServerTokens {
                state: Some(self.state()),
                client: client.clone().with_patience(Duration::from_secs(1)),
                login: self.0.service.login(provider).clone(),
                away: Mutex::default(),
                kept: Mutex::default(),
            };
            self.0.service.set_tokens(provider, Some(Arc::new(tokens)));
        }
        let inner = Arc::downgrade(&self.0);
        let checking = tokio::spawn(check(inner.clone(), self.0.poke.clone(), client.clone()));
        let following = tokio::spawn(follow_runs(inner, client));
        *lock(&self.0.work) = vec![checking.abort_handle(), following.abort_handle()];
    }

    fn stop(&self) {
        for work in lock(&self.0.work).drain(..) {
            work.abort();
        }
    }
}

fn settings(home: &Path) -> PathBuf {
    home.join("cloud.json")
}

/// Whose GitHub token this Mac holds. Never the token.
fn github_file(home: &Path) -> PathBuf {
    home.join("github.json")
}

/// What there is without a server.
async fn alone(home: &Path, credentials: &Credentials) -> State {
    // An older installation can have account details but no token file.
    let account = credentials.github().await.ok().flatten().map(|github| {
        let expires_at = std::fs::read(github_file(home))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<GitHubAccount>(&bytes).ok())
            .filter(|account| account.login == github.login)
            .and_then(|account| account.expires_at);
        GitHubAccount::of(&github, expires_at)
    });
    State {
        github: Some(GitHubStatus { account }),
        ..State::default()
    }
}

/// Why the server would not take us on, for the user.
fn explain(server: &str, error: &api::Error) -> String {
    match error.code {
        Code::Unauthorized => "The server does not accept this install token.".into(),
        Code::Forbidden => "That token is not the server’s install token.".into(),
        Code::Unreachable => {
            let why = error.message.strip_prefix("Could not reach the server: ");
            format!(
                "Could not reach {server}: {}",
                why.unwrap_or(&error.message)
            )
        }
        Code::Unavailable => format!("{server} is not ready. {}", error.message),
        _ => format!(
            "{server} does not answer as a gratefulagents server. {}",
            error.message
        ),
    }
}

/// Ask the server how it is, again and again, and bring the sign-in here and
/// its own together whenever it answers.
async fn check(inner: Weak<Inner>, poke: Arc<Notify>, client: Client) {
    let quick = client.clone().with_patience(Duration::ZERO);
    // A failure to hand the sign-in over is not tried again until asked.
    let mut stuck = ByProvider::default();
    loop {
        let Some(this) = inner.upgrade() else { return };
        let one = this.sharing.lock().await;
        let mut accounts = this.state.borrow().accounts.clone();
        let (github, probe, _, _) = tokio::join!(
            quick.github(),
            check_account(
                this.service.login(Provider::ChatGpt),
                &client,
                &quick,
                &mut accounts.chatgpt,
                &mut stuck.chatgpt
            ),
            check_account(
                this.service.login(Provider::Claude),
                &client,
                &quick,
                &mut accounts.claude,
                &mut stuck.claude
            ),
            check_account(
                this.service.login(Provider::Copilot),
                &client,
                &quick,
                &mut accounts.copilot,
                &mut stuck.copilot
            ),
        );
        // The original login path works on older servers too.
        let answering = probe.is_ok();
        // One that does not keep a setup yet is simply left out.
        let setup = match answering {
            true => {
                let mut given = this.given.lock().await;
                crate::sync::sync(&this.service, &quick, &mut given)
                    .await
                    .ok()
            }
            false => None,
        };
        this.state.send_modify(|state| {
            state.reach = match &probe {
                Ok(_) => Reach::Answering,
                Err(error) if error.code.is_transient() => Reach::Away(error.message.clone()),
                Err(error) => {
                    Reach::Refused(explain(state.server.as_deref().unwrap_or_default(), error))
                }
            };
            state.accounts = accounts;
            if answering {
                state.github = github.ok();
            }
            if setup.is_some() {
                state.setup = setup;
            }
        });
        drop(one);
        drop(this);
        let wait = if answering { CHECK } else { RECHECK };
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = poke.notified() => stuck = ByProvider::default(),
        }
    }
}

async fn check_account(
    login: &Login,
    client: &Client,
    quick: &Client,
    account: &mut Account,
    stuck: &mut bool,
) -> api::Result<()> {
    let provider = login.provider();
    let mut probed = quick.login(provider).await;
    if let Ok(server) = &probed
        && !*stuck
    {
        let had = has_login(login).await;
        if let Ok(now) = share::share(login, client, server, false).await {
            *stuck = matches!(now, Sharing::Kept(_));
            if had && now == Sharing::Done {
                probed = quick.login(provider).await;
            }
            account.sharing = now;
        }
    }
    match probed {
        Ok(server) => {
            account.signed_in = server.signed_in || has_login(login).await;
            account.login = Some(server);
            Ok(())
        }
        Err(error) => {
            if error.code == Code::NotFound {
                account.login = None;
                account.sharing = Sharing::Unsupported;
            }
            // An access-only copy does not undo a sign-out the server told us about.
            account.signed_in = if account.login.as_ref().is_some_and(|it| !it.signed_in)
                || account.sharing == Sharing::Unsupported
            {
                has_login(login).await
            } else if error.code.is_transient() {
                // The server has it still, even if the copy here has run out.
                login.is_kept()
            } else {
                login.is_signed_in()
            };
            Err(error)
        }
    }
}

/// Whether there is a sign-in here that can refresh itself, or one being
/// handed over.
async fn has_login(login: &Login) -> bool {
    let whole = login.whole().await.ok().flatten();
    let handing = login.handing().await.ok().flatten();
    whole.is_some() || handing.is_some()
}

/// Follow the server's list of runs for as long as it is set up.
async fn follow_runs(inner: Weak<Inner>, client: Client) {
    loop {
        if let Ok(mut runs) = client.watch_runs().await {
            while let Some(runs) = runs.recv().await {
                let Some(inner) = inner.upgrade() else { return };
                inner.runs.send_replace(runs);
            }
        }
        tokio::time::sleep(RECHECK).await;
    }
}

/// Access tokens for runs here, from the server that keeps the sign-in,
/// unless one of their own is kept here. While the server cannot be reached,
/// the last one it gave works until it expires.
/// Where runs in the background get their access tokens while `server` is
/// set up, as the app's own do.
pub fn tokens_from(server: &service::Server, login: &Login) -> Option<Arc<dyn TokenSource>> {
    let client = Client::new(&server.address, &server.install_token).ok()?;
    Some(Arc::new(ServerTokens {
        state: None,
        client: client.with_patience(Duration::from_secs(1)),
        login: login.clone(),
        away: Mutex::default(),
        kept: Mutex::default(),
    }))
}

struct ServerTokens {
    state: Option<watch::Receiver<State>>,
    client: Client,
    login: Login,
    /// When the server last failed to give one.
    away: Mutex<Option<Instant>>,
    /// The access token last kept here.
    kept: Mutex<Option<String>>,
}

impl ServerTokens {
    async fn ask(&self, rejected: Option<RejectedToken>) -> Result<AuthContext> {
        let away = *lock(&self.away);
        if away.is_some_and(|since| since.elapsed() < AWAY) {
            return Err(anyhow!("The server did not give an access token just now."));
        }
        let token = match tokio::time::timeout(
            ASK,
            self.client.access_after(self.login.provider(), rejected),
        )
        .await
        {
            Ok(Ok(token)) => token,
            Ok(Err(error)) if error.code == Code::SignedOut => return Err(error.into()),
            Ok(Err(error)) => {
                *lock(&self.away) = Some(Instant::now());
                return Err(error.into());
            }
            Err(_) => {
                *lock(&self.away) = Some(Instant::now());
                return Err(anyhow!("The server took too long to give an access token."));
            }
        };
        *lock(&self.away) = None;
        let context = AuthContext {
            api_key: token.access_token.clone().into(),
            account_id: token.account_id.clone(),
            api_base: None,
        };
        let new = lock(&self.kept).as_ref() != Some(&token.access_token);
        if new
            && self
                .login
                .keep_access(&context, token.expires_at)
                .await
                .is_ok()
        {
            *lock(&self.kept) = Some(token.access_token);
        }
        Ok(context)
    }
}

impl TokenSource for ServerTokens {
    fn signed_in(&self) -> bool {
        self.state.as_ref().map_or_else(
            || self.login.is_kept(),
            |state| state.borrow().accounts[self.login.provider()].signed_in,
        )
    }

    fn check_signed_in(&self) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(async {
            if self.state.is_some() {
                return self.signed_in();
            }
            if has_login(&self.login).await {
                return true;
            }
            // In the background an access-only copy can outlive a sign-out,
            // or not exist yet. Ask for status, not an access token.
            let check = self.client.login(self.login.provider());
            match tokio::time::timeout(Duration::from_secs(2), check).await {
                Ok(Ok(status)) => status.signed_in,
                Ok(Err(error)) if error.code == Code::NotFound => false,
                Ok(Err(error)) if !error.code.is_transient() => self.login.is_signed_in(),
                _ => self.login.is_kept(),
            }
        })
    }

    fn copilot_limits(&self) -> Pin<Box<dyn Future<Output = Result<api::Allowance>> + Send + '_>> {
        Box::pin(async { Ok(self.client.limits(Provider::Copilot).await?) })
    }

    fn access_token(
        &self,
        rejected: Option<RejectedToken>,
    ) -> Pin<Box<dyn Future<Output = Result<AuthContext>> + Send + '_>> {
        Box::pin(async move {
            if self.login.whole().await.ok().flatten().is_some() {
                return self.login.access_after(rejected).await;
            }
            match self.ask(rejected).await {
                Ok(context) => Ok(context),
                Err(error) if signed_out(&error) => Err(error),
                // The token kept here, while it lasts.
                Err(error) => self.login.access_after(rejected).await.map_err(|_| error),
            }
        })
    }
}

fn signed_out(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<api::Error>()
        .is_some_and(|error| error.code == Code::SignedOut)
}

#[cfg(test)]
mod tests {
    use rig_core::http_client::DynHttpClient;
    use rig_core::test_utils::SequencedHttpClient;
    use tempfile::TempDir;

    use api::PushLogin;
    use api::testing::TestServer;

    use super::*;
    use crate::testing::{FAR_OFF, TOKEN, models, says, sign_in, until};

    #[test]
    fn cloud_defaults_follow_only_the_sign_ins_on_the_server() {
        use Provider::{ChatGpt, Claude, Copilot};

        for signed_in in [
            &[][..],
            &[ChatGpt],
            &[Claude],
            &[Copilot],
            &[ChatGpt, Claude],
            &[ChatGpt, Copilot],
            &[Claude, Copilot],
            &[ChatGpt, Claude, Copilot],
        ] {
            let mut state = State::default();
            for provider in Provider::ALL {
                // All work here, even if one could not be handed over.
                state.accounts[provider].signed_in = true;
                state.accounts[provider].login = Some(LoginStatus {
                    signed_in: signed_in.contains(&provider),
                    account_id: None,
                });
            }
            for (provider, preferred) in [
                (ChatGpt, "custom"),
                (Claude, "claude-custom"),
                (Copilot, "copilot/custom"),
            ] {
                let expected = if signed_in.contains(&provider) {
                    Some(preferred)
                } else {
                    signed_in.first().map(|p| p.default_model())
                };
                assert_eq!(state.model_for_cloud(preferred), expected);
            }
        }
    }

    struct Fixture {
        home: TempDir,
        workspace: TempDir,
        model: SequencedHttpClient,
        service: Service,
        cloud: Cloud,
        server: TestServer,
    }

    impl Fixture {
        async fn new(
            replies: impl IntoIterator<Item = rig_core::test_utils::MockHttpResponse>,
        ) -> Self {
            let home = tempfile::tempdir().unwrap();
            sign_in(home.path(), "refresh-here");
            let model = SequencedHttpClient::new(replies);
            let http = DynHttpClient::new(model.clone());
            let service = Service::open(home.path(), http).await.unwrap();
            let cloud = Cloud::open(home.path(), service.clone()).await;
            Self {
                home,
                workspace: tempfile::tempdir().unwrap(),
                model,
                service,
                cloud,
                server: TestServer::start().await,
            }
        }

        async fn connect(&self) {
            let (url, token) = (self.server.url(), self.server.install_token());
            self.cloud.connect(url, token).await.unwrap();
            self.settled().await;
        }

        /// The state once the server has answered and the sign-in is settled.
        async fn settled(&self) -> State {
            until(&mut self.cloud.state(), |state| {
                state.reach == Reach::Answering && state.accounts.chatgpt.sharing == Sharing::Done
            })
            .await
        }

        /// The access token a run here sends to the model.
        async fn run_here(&self, prompt: &str) -> Option<String> {
            let run = self
                .service
                .create_run(self.workspace.path(), "gpt-test", prompt);
            let run = run.await.unwrap();
            let mut updates = self.service.watch_run(&run.id, 0);
            let finished = async {
                while let Some(update) = updates.recv().await {
                    if let service::Update::Saved {
                        event: runner_core::event::Event::Finished { outcome },
                        ..
                    } = update
                    {
                        return outcome;
                    }
                }
                panic!("the run's updates ended");
            };
            let outcome = tokio::time::timeout(Duration::from_secs(20), finished)
                .await
                .unwrap();
            match outcome {
                runner_core::event::Outcome::Done => {
                    let requests = self.model.requests();
                    let sent = &requests.last().unwrap().headers["authorization"];
                    Some(
                        sent.to_str()
                            .unwrap()
                            .trim_start_matches("Bearer ")
                            .to_owned(),
                    )
                }
                _ => None,
            }
        }
    }

    #[tokio::test]
    async fn a_phone_checks_the_copilot_sign_in_not_the_last_session_on_disk() {
        let fixture = Fixture::new([]).await;
        let server = service::Server {
            address: fixture.server.url().into(),
            install_token: fixture.server.install_token().into(),
        };
        let provider = Provider::Copilot;
        let login = fixture.service.login(provider);
        let tokens = tokens_from(&server, login).unwrap();
        let client = fixture.server.client();
        let grant = PushLogin {
            access_token: "copilot-session".into(),
            refresh_token: "github-grant".into(),
            id_token: None,
            expires_at: FAR_OFF,
            account_id: None,
        };
        client.push_login(provider, &grant).await.unwrap();
        assert!(tokens.check_signed_in().await);
        assert!(!login.is_kept(), "checking must not fetch a session");

        tokens.access_token(None).await.unwrap();
        assert!(login.is_kept());
        client.delete_login(provider).await.unwrap();
        assert!(!tokens.check_signed_in().await);

        // An independent sign-in here still works without one on the server.
        let path = fixture.home.path().join("copilot.json");
        std::fs::write(path, serde_json::to_vec(&grant).unwrap()).unwrap();
        assert!(tokens.check_signed_in().await);
    }

    #[tokio::test]
    async fn copilot_usage_follows_the_grant_without_renewing_the_session() {
        use Provider::Copilot;
        use rig_core::test_utils::MockHttpResponse;

        let fixture = Fixture::new([MockHttpResponse::success(
            r#"{"quota_snapshots":{"chat":{"percent_remaining":80}}}"#,
        )])
        .await;
        let path = fixture.home.path().join("copilot.json");
        let local = serde_json::json!({
            "access_token": "expired", "refresh_token": "local-grant", "expires_at": 1
        });
        std::fs::write(&path, local.to_string()).unwrap();
        let mut plan = fixture.service.limits(Copilot).await.unwrap();
        assert_eq!(plan.named[0].1.used_percent, 20.0);
        let sent = fixture.model.requests();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].headers["authorization"], "token local-grant");

        // Once the server holds the grant, even runs here ask it for usage.
        fixture.connect().await;
        assert!(
            fixture
                .service
                .login(Copilot)
                .whole()
                .await
                .unwrap()
                .is_none()
        );
        plan.named[0].1.used_percent = 36.0;
        fixture.server.set_limits(Copilot, plan.clone());
        assert_eq!(fixture.service.limits(Copilot).await.unwrap(), plan);
        assert_eq!(fixture.model.requests().len(), 1);
    }

    #[tokio::test]
    async fn handing_over_and_signing_out_are_independent_for_each_plan() {
        let fixture = Fixture::new([]).await;
        for (key, account) in [("claude", Some("claude-uuid")), ("copilot", None)] {
            let record = serde_json::json!({
                "access_token": format!("{key}-access"), "refresh_token": format!("{key}-refresh"),
                "expires_at": FAR_OFF, "account_id": account
            });
            let path = fixture.home.path().join(format!("{key}.json"));
            std::fs::write(path, record.to_string()).unwrap();
        }
        fixture.connect().await;
        let state = fixture.settled().await;
        let client = fixture.server.client();
        for provider in Provider::ALL {
            assert!(state.accounts[provider].signed_in);
            assert!(state.accounts[provider].on_server());
            let login = fixture.service.login(provider);
            assert!(login.whole().await.unwrap().is_none());
            assert!(login.handing().await.unwrap().is_none());
        }
        for provider in [Provider::Copilot, Provider::Claude] {
            let token = client.access_token(provider).await.unwrap();
            assert_eq!(token.access_token, format!("{}-access", provider.key()));
            fixture.cloud.sign_out(provider).await.unwrap();
            assert!(!fixture.service.login(provider).is_signed_in());
            assert!(!client.login(provider).await.unwrap().signed_in);
        }
        assert_eq!(
            client
                .access_token(Provider::ChatGpt)
                .await
                .unwrap()
                .access_token,
            TOKEN
        );
        assert!(fixture.model.requests().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_wrong_address_or_token_is_said_and_nothing_is_kept() {
        let fixture = Fixture::new([]).await;
        let cloud = &fixture.cloud;
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let nowhere = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let token = fixture.server.install_token();
        let why = cloud.connect(&nowhere, token).await.unwrap_err();
        assert!(why.starts_with("Could not reach"), "{why}");
        let why = cloud
            .connect(fixture.server.url(), "wrong")
            .await
            .unwrap_err();
        assert_eq!(why, "The server does not accept this install token.");
        let why = cloud
            .connect("http://gratefulagents.example", token)
            .await
            .unwrap_err();
        assert!(why.contains("https://"), "{why}");
        assert!(cloud.connect(fixture.server.url(), " ").await.is_err());

        assert!(!fixture.home.path().join("cloud-token.json").exists());
        assert!(!fixture.home.path().join("cloud.json").exists());
        assert!(cloud.state().borrow().server.is_none());
        assert!(
            fixture
                .service
                .login(Provider::ChatGpt)
                .whole()
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_settings_write_does_not_leave_a_usable_token() {
        let fixture = Fixture::new([]).await;
        let home = fixture.home.path();
        std::fs::create_dir(settings(home)).unwrap();
        let url = fixture.server.url();
        let token = fixture.server.install_token();
        assert!(fixture.cloud.connect(url, token).await.is_err());
        assert!(
            Credentials::new(home)
                .install_token(url)
                .await
                .unwrap()
                .is_none()
        );
        assert!(fixture.cloud.client().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn once_connected_runs_here_use_the_servers_sign_in_even_while_it_is_away() {
        let fixture = Fixture::new([models(), says("One."), says("Two."), says("Three.")]).await;
        fixture.connect().await;
        let (url, token) = (fixture.server.url(), fixture.server.install_token());
        let files = Credentials::new(fixture.home.path());
        assert_eq!(
            files.install_token(url).await.unwrap().as_deref(),
            Some(token)
        );
        let kept = std::fs::read_to_string(fixture.home.path().join("cloud.json")).unwrap();
        assert!(kept.contains(url) && !kept.contains(token), "{kept}");
        let state = fixture.settled().await;
        assert!(state.accounts.chatgpt.signed_in);
        assert_eq!(
            state.accounts.chatgpt.login.unwrap().account_id.as_deref(),
            Some("acct_1")
        );
        assert!(
            fixture
                .service
                .login(Provider::ChatGpt)
                .whole()
                .await
                .unwrap()
                .is_none()
        );

        // The server's token reaches the model, and is kept here for later.
        let fresh = PushLogin {
            access_token: "fresh-from-the-server".into(),
            refresh_token: "r".into(),
            id_token: None,
            expires_at: FAR_OFF,
            account_id: Some("acct_1".into()),
        };
        fixture
            .server
            .client()
            .push_login(Provider::ChatGpt, &fresh)
            .await
            .unwrap();
        assert_eq!(
            fixture.run_here("one").await.as_deref(),
            Some("fresh-from-the-server")
        );

        // Away: the token kept here still works.
        fixture.server.faults().away(Duration::from_secs(60));
        let mut state = fixture.cloud.state();
        until(&mut state, |state| matches!(state.reach, Reach::Away(_))).await;
        assert_eq!(
            fixture.run_here("two").await.as_deref(),
            Some("fresh-from-the-server")
        );

        // Until it expires.
        fixture
            .service
            .login(Provider::ChatGpt)
            .forget()
            .await
            .unwrap();
        let old = rig_core::providers::auth::AuthContext {
            api_key: "old".to_owned().into(),
            account_id: None,
            api_base: None,
        };
        fixture
            .service
            .login(Provider::ChatGpt)
            .keep_access(&old, 1)
            .await
            .unwrap();
        assert_eq!(fixture.run_here("three").await, None);
        assert_eq!(fixture.model.requests().len(), 3, "the list and two turns");
    }

    /// The access token of a server, kept here until `expires_at`.
    async fn keep(login: &Login, expires_at: i64) {
        let access = AuthContext {
            api_key: "from-the-server".to_owned().into(),
            account_id: Some("acct_1".into()),
            api_base: None,
        };
        login.keep_access(&access, expires_at).await.unwrap();
    }

    /// As when an update lost the install token: nothing here can renew what
    /// the server left, and it must not pass for a sign-in for good.
    #[tokio::test(flavor = "multi_thread")]
    async fn what_a_lost_server_left_is_signed_out_of_or_replaced() {
        let fixture = Fixture::new([models(), says("Back.")]).await;
        fixture.connect().await;
        std::fs::remove_file(fixture.home.path().join("cloud-token.json")).unwrap();
        let provider = Provider::ChatGpt;
        let service = &fixture.service;
        let login = service.login(provider);
        service.set_tokens(provider, None);
        let open = || Cloud::open(fixture.home.path(), service.clone());

        // While it works it can be used, and signed out of here alone.
        keep(login, FAR_OFF).await;
        let lost = open().await;
        assert!(lost.client().is_none() && service.signed_in(provider));
        lost.sign_out_local(provider).await.unwrap();
        assert!(!service.signed_in(provider) && !login.is_kept());
        let client = fixture.server.client();
        assert!(client.login(provider).await.unwrap().signed_in);

        // Once it has run out, the app asks to sign in again.
        keep(login, 1).await;
        let lost = open().await;
        assert!(!lost.state().borrow().accounts.chatgpt.signed_in);
        assert!(!service.signed_in(provider));
        sign_in(fixture.home.path(), "refresh-again");
        assert!(service.signed_in(provider));
        lost.sign_out_local(provider).await.unwrap();
        assert!(!login.is_kept());
        // Nothing was revoked: the server's runs may use it.
        assert!(fixture.model.requests().is_empty());

        // Or the server is set up again, and gives this Mac one that works.
        keep(login, 1).await;
        let (url, token) = (fixture.server.url(), fixture.server.install_token());
        lost.connect(url, token).await.unwrap();
        assert_eq!(fixture.run_here("go on").await.as_deref(), Some(TOKEN));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_copy_that_ran_out_counts_only_while_the_server_may_come_back() {
        let fixture = Fixture::new([]).await;
        let login = fixture.service.login(Provider::ChatGpt);
        login.forget().await.unwrap();
        keep(login, 1).await;
        let away =
            "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
        let refused = "HTTP/1.1 401 Unauthorized\r\ncontent-length: 38\r\nconnection: close\r\n\r\n\
                       {\"code\":\"unauthorized\",\"message\":\"No\"}";
        for (reply, signed_in) in [(away, true), (refused, false)] {
            let client = Client::new(&odd_server(Some(reply)).await, "t").unwrap();
            let client = client.with_patience(Duration::ZERO);
            let mut account = Account::default();
            let asked = check_account(login, &client, &client, &mut account, &mut false).await;
            assert_eq!(asked.unwrap_err().code.is_transient(), signed_in);
            assert_eq!(account.signed_in, signed_in);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn disconnecting_forgets_the_server_and_the_sign_in_it_keeps() {
        let fixture = Fixture::new([]).await;
        fixture.connect().await;
        fixture.cloud.disconnect().await.unwrap();
        assert!(!fixture.home.path().join("cloud-token.json").exists());
        assert!(!fixture.home.path().join("cloud.json").exists());
        assert!(!fixture.service.login(Provider::ChatGpt).is_signed_in());
        assert!(fixture.cloud.client().is_none());
        // The server still has it, for the runs there.
        assert!(
            fixture
                .server
                .client()
                .login(Provider::ChatGpt)
                .await
                .unwrap()
                .signed_in
        );

        // One never handed over stays.
        sign_in(fixture.home.path(), "refresh-two");
        let theirs = PushLogin {
            access_token: "theirs".into(),
            refresh_token: "r".into(),
            id_token: None,
            expires_at: FAR_OFF,
            account_id: Some("acct_2".into()),
        };
        fixture
            .server
            .client()
            .push_login(Provider::ChatGpt, &theirs)
            .await
            .unwrap();
        let (url, token) = (fixture.server.url(), fixture.server.install_token());
        fixture.cloud.connect(url, token).await.unwrap();
        until(&mut fixture.cloud.state(), |state| {
            state.accounts.chatgpt.sharing == Sharing::Other
        })
        .await;
        fixture.cloud.disconnect().await.unwrap();
        assert!(
            fixture
                .service
                .login(Provider::ChatGpt)
                .whole()
                .await
                .unwrap()
                .is_some()
        );
    }

    async fn connect_another_account(fixture: &Fixture) {
        let theirs = PushLogin {
            access_token: "theirs".into(),
            refresh_token: "r".into(),
            id_token: None,
            expires_at: FAR_OFF,
            account_id: Some("acct_2".into()),
        };
        fixture
            .server
            .client()
            .push_login(Provider::ChatGpt, &theirs)
            .await
            .unwrap();
        let (url, token) = (fixture.server.url(), fixture.server.install_token());
        fixture.cloud.connect(url, token).await.unwrap();
        let mut state = fixture.cloud.state();
        until(&mut state, |state| {
            state.accounts.chatgpt.sharing == Sharing::Other
        })
        .await;
    }

    #[tokio::test]
    async fn each_picker_lists_its_own_account_and_can_refresh_before_the_cache_expires() {
        use crate::runs::{Place, Runs};
        use rig_core::test_utils::MockHttpResponse;

        let offer = |id: &str| {
            MockHttpResponse::success(
                serde_json::json!({"models":[{
                    "slug":id, "display_name":id, "visibility":"list",
                    "supported_reasoning_levels":[{"effort":"ultra"}]
                }]})
                .to_string(),
            )
        };
        let fixture = Fixture::new([models(), offer("gpt-cloud"), offer("gpt-new")]).await;
        connect_another_account(&fixture).await;
        assert!(fixture.cloud.state().borrow().separate_models());
        let runs = Runs::new(fixture.service.clone(), fixture.cloud.clone());
        let available = ByProvider::new(|p| p == Provider::ChatGpt);
        let list = |place, refresh| runs.models(place, &available, refresh);
        assert_eq!(list(Place::Here, false).await.unwrap()[0].id, "gpt-test");
        let cloud = list(Place::Cloud, false).await.unwrap();
        assert_eq!(cloud[0].id, "gpt-cloud");
        assert!(cloud[0].has_effort("ultra"));
        assert_eq!(list(Place::Cloud, false).await.unwrap(), cloud);
        assert_eq!(list(Place::Cloud, true).await.unwrap()[0].id, "gpt-new");
        assert_eq!(list(Place::Here, false).await.unwrap()[0].id, "gpt-test");
        let requests = fixture.model.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].headers["chatgpt-account-id"], "acct_1");
        assert_eq!(requests[1].headers["chatgpt-account-id"], "acct_2");
        assert_eq!(requests[2].headers["chatgpt-account-id"], "acct_2");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_user_settles_a_server_with_another_accounts_sign_in() {
        let fixture = Fixture::new([models(), says("Mine.")]).await;
        connect_another_account(&fixture).await;
        let mut state = fixture.cloud.state();
        assert!(
            fixture
                .service
                .login(Provider::ChatGpt)
                .whole()
                .await
                .unwrap()
                .is_some()
        );
        // Until the user chooses, runs here use the sign-in kept here.
        assert_eq!(fixture.run_here("mine").await.as_deref(), Some(TOKEN));

        fixture
            .cloud
            .choose(Provider::ChatGpt, false)
            .await
            .unwrap();
        until(&mut state, |state| {
            state.accounts.chatgpt.sharing == Sharing::Done && state.accounts.chatgpt.signed_in
        })
        .await;
        assert!(!fixture.service.login(Provider::ChatGpt).is_signed_in());
        let token = fixture
            .server
            .client()
            .access_token(Provider::ChatGpt)
            .await
            .unwrap();
        assert_eq!(token.access_token, "theirs");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_the_local_account_can_be_signed_out_before_choosing() {
        let fixture = Fixture::new([]).await;
        connect_another_account(&fixture).await;
        let provider = Provider::ChatGpt;
        let login = fixture.service.login(provider);
        assert!(fixture.cloud.sign_out(provider).await.is_err());
        assert!(login.whole().await.unwrap().is_some());
        fixture.cloud.sign_out_local(provider).await.unwrap();
        assert!(login.whole().await.unwrap().is_none());
        assert!(fixture.service.signed_in(provider));
        let account = fixture.cloud.state().borrow().accounts.chatgpt.clone();
        assert!(account.on_server() && account.signed_in);
        assert_eq!(account.sharing, Sharing::Done);
        let client = fixture.server.client();
        let token = client.access_token(provider).await.unwrap();
        assert_eq!(token.access_token, "theirs");
        assert!(fixture.model.requests().is_empty());
    }

    #[tokio::test]
    async fn local_sign_out_leaves_an_unsettled_handover_alone() {
        let fixture = Fixture::new([]).await;
        let provider = Provider::ChatGpt;
        let login = fixture.service.login(provider);
        login.hand_over().await.unwrap().unwrap();
        // Even a new whole login must not hide the pending one.
        sign_in(fixture.home.path(), "new");
        assert!(fixture.cloud.sign_out_local(provider).await.is_err());
        assert!(login.handing().await.unwrap().is_some());
        assert!(login.whole().await.unwrap().is_some());
        login.handed().await.unwrap();
        fixture.cloud.0.state.send_modify(|state| {
            state.accounts.chatgpt.sharing = Sharing::Unsure("Lost reply".into());
        });
        assert!(fixture.cloud.sign_out_local(provider).await.is_err());
        assert!(login.whole().await.unwrap().is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_old_profile_marker_is_not_a_sign_in() {
        let fixture = Fixture::new([]).await;
        let provider = Provider::Claude;
        let record = serde_json::json!({
            "access_token":"access", "refresh_token":"refresh", "expires_at":FAR_OFF
        });
        std::fs::write(fixture.home.path().join("claude.json"), record.to_string()).unwrap();
        fixture.connect().await;
        assert!(fixture.cloud.state().borrow().accounts.claude.on_server());
        let profile = fixture.home.path().join("claude-code");
        std::fs::create_dir(&profile).unwrap();
        std::fs::write(profile.join("signed-in"), "fake").unwrap();
        fixture.cloud.sign_out(provider).await.unwrap();
        assert!(!fixture.service.signed_in(provider));
        let account = fixture.cloud.state().borrow().accounts.claude.clone();
        assert!(!account.signed_in && !account.on_server());
        let client = fixture.server.client();
        assert!(!client.login(provider).await.unwrap().signed_in);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn signing_out_while_connected_signs_out_everywhere() {
        let fixture = Fixture::new([]).await;
        fixture.connect().await;
        let provider = Provider::ChatGpt;
        let client = fixture.server.client();
        assert!(fixture.cloud.sign_out_local(provider).await.is_err());
        assert!(fixture.service.login(provider).is_signed_in());
        assert!(client.login(provider).await.unwrap().signed_in);
        fixture.cloud.sign_out(provider).await.unwrap();
        assert!(!fixture.service.signed_in(provider));
        assert!(!client.login(provider).await.unwrap().signed_in);
        assert!(!fixture.service.login(provider).is_signed_in());
        until(&mut fixture.cloud.state(), |state| {
            !state.accounts.chatgpt.signed_in
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_github_token_goes_to_the_server_and_is_not_kept_here() {
        let fixture = Fixture::new([]).await;
        fixture.connect().await;
        let cloud = &fixture.cloud;
        let account = || {
            let state = cloud.state().borrow().clone();
            state.github.and_then(|github| github.account)
        };

        let refused = cloud.give_github("github_pat_refused".into()).await;
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains("does not accept"), "{refused}");
        assert_eq!(account(), None);

        let token = "github_pat_0123456789";
        cloud.give_github(token.into()).await.unwrap();
        assert_eq!(account().unwrap().login, "octocat");
        for file in std::fs::read_dir(fixture.home.path()).unwrap() {
            let path = file.unwrap().path();
            let kept = std::fs::read(&path).unwrap_or_default();
            let holds = kept
                .windows(token.len())
                .any(|part| part == token.as_bytes());
            assert!(!holds, "{} holds the token", path.display());
        }

        cloud.forget_github().await.unwrap();
        assert_eq!(account(), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn old_github_account_details_alone_do_not_mean_this_mac_has_access() {
        let fixture = Fixture::new([]).await;
        let home = fixture.home.path();
        std::fs::write(github_file(home), r#"{"login":"octocat","limited":true}"#).unwrap();
        let cloud = Cloud::open(home, fixture.service.clone()).await;
        assert_eq!(cloud.state().borrow().github, Some(GitHubStatus::default()));
        assert!(cloud.borrow_github().await.unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn without_a_server_this_mac_keeps_the_github_token_until_there_is_one() {
        let fixture = Fixture::new([]).await;
        let github = "HTTP/1.1 200 OK\r\ncontent-length: 31\r\nconnection: close\r\n\r\n\
                      {\"login\": \"octocat\", \"id\": 583}";
        let cloud = Cloud::open_with(
            fixture.home.path(),
            fixture.service.clone(),
            &odd_server(Some(github)).await,
        )
        .await;
        assert_eq!(cloud.borrow_github().await.unwrap(), None);
        assert!(cloud.give_github("not a token".into()).await.is_err());
        let token = "github_pat_0123456789";
        cloud.give_github(token.into()).await.unwrap();
        let kept = std::fs::read_to_string(fixture.home.path().join("github.json")).unwrap();
        assert!(kept.contains("octocat") && !kept.contains(token), "{kept}");

        // It is there again after a restart.
        let cloud = &Cloud::open(fixture.home.path(), fixture.service.clone()).await;
        let account = |cloud: &Cloud| cloud.state().borrow().github.clone().unwrap().account;
        assert_eq!(account(cloud).unwrap().login, "octocat");
        assert_eq!(cloud.borrow_github().await.unwrap().unwrap().token, token);

        // A server takes it over, and lends it.
        let (url, install) = (fixture.server.url(), fixture.server.install_token());
        cloud.connect(url, install).await.unwrap();
        assert!(!fixture.home.path().join("github-token.json").exists());
        assert_eq!(cloud.borrow_github().await.unwrap().unwrap().token, token);
        until(&mut cloud.state(), |state| {
            state.github.as_ref().is_some_and(|it| it.account.is_some())
        })
        .await;
        cloud.forget_github().await.unwrap();
        assert_eq!(cloud.borrow_github().await.unwrap(), None);
        cloud.disconnect().await.unwrap();
        assert_eq!(account(cloud), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_server_that_lost_its_sign_in_asks_for_a_new_one_and_gets_it() {
        let fixture = Fixture::new([]).await;
        fixture.connect().await;
        fixture
            .server
            .client()
            .delete_login(Provider::ChatGpt)
            .await
            .unwrap();
        fixture.cloud.check_now();
        let mut state = fixture.cloud.state();
        until(&mut state, |state| !state.accounts.chatgpt.signed_in).await;

        sign_in(fixture.home.path(), "refresh-again");
        fixture.cloud.check_now();
        until(&mut state, |state| {
            state.accounts.chatgpt.signed_in && state.accounts.chatgpt.sharing == Sharing::Done
        })
        .await;
        assert!(
            fixture
                .server
                .client()
                .login(Provider::ChatGpt)
                .await
                .unwrap()
                .signed_in
        );
        assert!(
            fixture
                .service
                .login(Provider::ChatGpt)
                .whole()
                .await
                .unwrap()
                .is_none()
        );
    }

    /// A server on a local port that takes requests and answers them with
    /// `reply`, or never.
    async fn odd_server(reply: Option<&'static str>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                let _ = stream.read(&mut [0; 4096]).await;
                match reply {
                    Some(reply) => drop(stream.write_all(reply.as_bytes()).await),
                    None => open.push(stream),
                }
            }
        });
        url
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_older_server_does_not_take_or_claim_an_unsupported_login() {
        let fixture = Fixture::new([]).await;
        let reply = "HTTP/1.1 404 Not Found\r\nconnection: close\r\n\r\n\
                     {\"code\":\"not_found\",\"message\":\"There is no such route.\"}";
        let client = Client::new(&odd_server(Some(reply)).await, "t").unwrap();
        for provider in [Provider::Claude, Provider::Copilot] {
            let login = fixture.service.login(provider);
            let mut account = Account::default();
            for signed_in in [false, true] {
                if signed_in {
                    let record = serde_json::json!({
                        "access_token":"access", "refresh_token":"refresh", "expires_at":FAR_OFF
                    });
                    let file = fixture.home.path().join(format!("{}.json", provider.key()));
                    std::fs::write(file, record.to_string()).unwrap();
                }
                let mut stuck = false;
                let result = check_account(login, &client, &client, &mut account, &mut stuck).await;
                assert_eq!(result.unwrap_err().code, Code::NotFound);
                assert_eq!(account.sharing, Sharing::Unsupported);
                assert!(!account.on_server());
                assert_eq!(account.signed_in, signed_in);
                assert_eq!(login.whole().await.unwrap().is_some(), signed_in);
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn runs_here_do_not_wait_on_a_slow_or_wrong_server() {
        let home = tempfile::tempdir().unwrap();
        let login = Login::open(
            Provider::ChatGpt,
            home.path(),
            DynHttpClient::new(SequencedHttpClient::default()),
        );
        let kept = rig_core::providers::auth::AuthContext {
            api_key: "kept-here".to_owned().into(),
            account_id: Some("acct_1".into()),
            api_base: None,
        };
        login.keep_access(&kept, FAR_OFF).await.unwrap();
        let wrong = "HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\nhello";
        for reply in [None, Some(wrong)] {
            let url = odd_server(reply).await;
            let tokens = ServerTokens {
                state: None,
                client: Client::new(&url, "t")
                    .unwrap()
                    .with_patience(Duration::from_secs(1)),
                login: login.clone(),
                away: Mutex::default(),
                kept: Mutex::default(),
            };
            let started = Instant::now();
            let token = tokens.access_token(None).await.unwrap();
            assert_eq!(token.api_key.expose(), "kept-here");
            assert!(
                started.elapsed() < ASK + Duration::from_secs(1),
                "{reply:?}"
            );
            // And it is not asked again for a while.
            let started = Instant::now();
            tokens.access_token(None).await.unwrap();
            assert!(started.elapsed() < Duration::from_millis(500));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_server_is_found_again_after_a_restart() {
        let fixture = Fixture::new([]).await;
        fixture.connect().await;
        let again = Cloud::open(fixture.home.path(), fixture.service.clone()).await;
        let mut state = again.state();
        let state = until(&mut state, |state| state.reach == Reach::Answering).await;
        assert_eq!(state.server.as_deref(), Some(fixture.server.url()));

        // A server address saved by an older app has no token file.
        std::fs::remove_file(fixture.home.path().join("cloud-token.json")).unwrap();
        let lost = Cloud::open(fixture.home.path(), fixture.service.clone()).await;
        assert!(matches!(lost.state().borrow().reach, Reach::Refused(_)));
        assert!(lost.client().is_none());
        lost.connect(fixture.server.url(), fixture.server.install_token())
            .await
            .unwrap();
        assert!(lost.client().is_some());
    }

    /// The setup here goes to the server, its values where only the server
    /// sees them, and a change a run in the cloud made there, once the user
    /// allowed it, is made here too.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_setup_here_and_the_servers_are_kept_in_step() {
        use api::{Change, Save};
        use runner_core::event::{Answer, Call, Event};
        let fixture = Fixture::new([]).await;
        let service = &fixture.service;
        let mut notes = Server::url("https://notes.example.com/mcp");
        notes
            .headers
            .insert("x-api-key".into(), "${NOTES_KEY}".into());
        service.add_mcp_server("notes", notes.clone()).unwrap();
        // A command, with keys written into it: it stays here.
        let args = vec!["--key".into(), "arg-6c1d0e83".into(), "${FILES_KEY}".into()];
        let mut files = Server::command("/opt/bin/files-mcp", args);
        files.env.insert("TOKEN".into(), "env-6c1d0e83".into());
        service.add_mcp_server("files", files).unwrap();
        let key = ("NOTES_KEY".to_owned(), Some("key-6c1d0e83".to_owned()));
        let only_here = ("FILES_KEY".to_owned(), Some("files-6c1d0e83".to_owned()));
        service.save_values(&[key, only_here]).unwrap();
        std::fs::write(service.instructions_file(), "Use tabs.\n").unwrap();
        let skill = service.skills_dir().join("tidy");
        std::fs::create_dir_all(skill.join("more")).unwrap();
        let skill_md = "---\nname: tidy\ndescription: Tidy up.\n---\n\nTidy.\n";
        std::fs::write(skill.join("SKILL.md"), skill_md).unwrap();
        std::fs::write(skill.join("more/notes.md"), "Sorted.").unwrap();
        fixture.connect().await;
        let mut state = fixture.cloud.state();
        let held = until(&mut state, |state| state.setup.is_some())
            .await
            .setup
            .unwrap();
        assert_eq!(held.setup.servers["notes"], notes);
        let program = Server::command("files-mcp", Vec::new());
        assert_eq!(held.setup.servers["files"], program);
        assert_eq!(held.values, ["NOTES_KEY"]);
        let given = format!("{held:?}");
        for kept in ["arg-6c1d0e83", "env-6c1d0e83", "files-6c1d0e83"] {
            assert!(!given.contains(kept), "{kept} left this Mac: {given}");
        }
        assert_eq!(held.setup.instructions.as_deref(), Some("Use tabs.\n"));
        let files: Vec<&String> = held.setup.skills[0].files.keys().collect();
        assert_eq!(files, ["SKILL.md", "more/notes.md"]);

        // A run in the cloud asks to remember something, and the user allows it.
        let app = fixture.server.client();
        let new = api::NewRun::new("https://example.com/r", "main", "go", "gpt-test");
        let run = app.create_run(&new).await.unwrap();
        let (first, _) = fixture.server.launches().next().await;
        let pod = fixture.server.runner_client(&first);
        let call = Call {
            id: "c1".into(),
            name: runner_core::setup::CHANGE.into(),
            arguments: serde_json::json!({"change": "remember", "text": "Keep it short."}),
        };
        let made = Event::Assistant {
            text: String::new(),
            calls: vec![call],
            usage: Default::default(),
            compacted: false,
            paused: false,
            native: Default::default(),
        };
        let asked = Event::Asked {
            call_id: "c1".into(),
            tool: runner_core::setup::CHANGE.into(),
            scope: "Keep it short.".into(),
            reason: "Add this?".into(),
            reviewer: None,
            secrets: Vec::new(),
        };
        let save = |after, change| Save { after, change };
        pod.save(&save(0, Change::TAKE_INPUTS)).await.unwrap();
        let append = Change::Append {
            events: vec![made],
            images: Vec::new(),
        };
        pod.save(&save(1, append)).await.unwrap();
        pod.save(&save(
            2,
            Change::Wait {
                question: Some(asked),
            },
        ))
        .await
        .unwrap();
        app.answer(&run.id, "c1", Answer::Once).await.unwrap();
        let (second, _) = fixture.server.launches().next().await;
        let pod = fixture.server.runner_client(&second);
        pod.save(&save(3, Change::TAKE_INPUTS)).await.unwrap();
        let change = runner_core::setup::Change::Remember {
            text: "Keep it short.".into(),
        };
        pod.change_setup(&change).await.unwrap();

        // It cannot be written here now: it stays with the server, and the
        // setup here is not given over it.
        let file = service.instructions_file();
        let aside = file.with_extension("aside");
        std::fs::rename(&file, &aside).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert!(fixture.cloud.sync_setup().await.is_err());
        assert_eq!(app.setup_changes().await.unwrap().len(), 1);
        let held = app.setup().await.unwrap().setup.instructions.unwrap();
        assert_eq!(held, "Use tabs.\n\nKeep it short.\n");
        std::fs::remove_dir(&file).unwrap();
        std::fs::rename(&aside, &file).unwrap();

        fixture.cloud.check_now();
        let both = "Use tabs.\n\nKeep it short.\n";
        let here = async {
            while service.instructions().unwrap().as_deref() != Some(both) {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), here)
            .await
            .unwrap();
        assert!(app.setup_changes().await.unwrap().is_empty());

        // And what changes here goes there.
        service.remove_mcp_server("notes").unwrap();
        fixture.cloud.check_now();
        until(&mut state, |state| {
            state
                .setup
                .as_ref()
                .is_some_and(|held| !held.setup.servers.contains_key("notes"))
        })
        .await;
        let held = app.setup().await.unwrap();
        assert_eq!(held.setup.instructions.as_deref(), Some(both));
    }
}
