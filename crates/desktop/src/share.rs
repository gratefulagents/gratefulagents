//! One sign-in per provider for this Mac and the cloud. Once a server is set up it
//! keeps the sign-in, and runs here ask it for access tokens. A refresh token
//! is used once, so only one place may refresh: the sign-in made here is
//! handed to the server, and only its access token stays here.
//!
//! Handing over is safe at every step. The whole sign-in waits apart until
//! the server is known to have it, and nothing here refreshes it meanwhile,
//! so a lost reply or a crash only leaves something to find out later. A
//! server that surely did not take it gives it back. A server with another
//! account's sign-in is never replaced without the user saying so.

use api::{Client, Code, LoginStatus, PushLogin};
use runner_core::login::{Credential, Login};

/// Where the sign-in stands between this Mac and the server.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Sharing {
    /// The server keeps it, or there is none here to give it.
    #[default]
    Done,
    /// An older server does not know this provider, signed in here or not.
    Unsupported,
    /// Handed over, but whether the server has it is not known yet: why.
    /// Nothing here refreshes it until that is found out.
    Unsure(String),
    /// Still kept here alone, because the server would not take it: why.
    Kept(String),
    /// The server has another account's sign-in. Nothing changes until the
    /// user chooses.
    Other,
}

/// Bring the sign-in here and the server's together, given what the server
/// said it holds. With `mine`, the one here replaces another account's. An
/// error means nothing could be found out or done, so try again later.
pub async fn share(
    login: &Login,
    client: &Client,
    server: &LoginStatus,
    mine: bool,
) -> anyhow::Result<Sharing> {
    let whole = login.whole().await?;
    if whole.is_some() {
        // Made after the one being handed over, so it takes its place.
        login.take_back().await?;
    }
    if let Some(handing) = login.handing().await? {
        return match agree(login.provider(), client, server, &handing, mine).await? {
            Agree::Same => {
                login.handed().await?;
                Ok(Sharing::Done)
            }
            Agree::Other => Ok(Sharing::Other),
            Agree::Push => push(login, client, &handing).await,
        };
    }
    let Some(whole) = whole else {
        return Ok(Sharing::Done);
    };
    match agree(login.provider(), client, server, &whole, mine).await? {
        Agree::Other => Ok(Sharing::Other),
        Agree::Same => {
            // The server already has a working sign-in for this account.
            login.hand_over().await?;
            login.handed().await?;
            Ok(Sharing::Done)
        }
        Agree::Push => match login.hand_over().await? {
            Some(handing) => push(login, client, &handing).await,
            None => Ok(Sharing::Done),
        },
    }
}

enum Agree {
    /// The server has a working sign-in for this one's account.
    Same,
    /// It has another account's, and the user has not chosen.
    Other,
    /// It should have this one.
    Push,
}

async fn agree(
    provider: runner_core::Provider,
    client: &Client,
    server: &LoginStatus,
    ours: &Credential,
    mine: bool,
) -> anyhow::Result<Agree> {
    if !server.signed_in {
        return Ok(Agree::Push);
    }
    let same = server.account_id.is_some() && server.account_id == ours.account_id;
    if !same {
        return Ok(if mine { Agree::Push } else { Agree::Other });
    }
    match client.access_token(provider).await {
        Ok(_) => Ok(Agree::Same),
        // Its sign-in no longer works, so ours takes its place.
        Err(error) if error.code == Code::SignedOut => Ok(Agree::Push),
        Err(error) => Err(error.into()),
    }
}

/// Give the server the sign-in being handed over.
async fn push(login: &Login, client: &Client, handing: &Credential) -> anyhow::Result<Sharing> {
    let pushed = PushLogin {
        access_token: handing.access_token.clone(),
        refresh_token: handing.refresh_token.clone(),
        id_token: handing.id_token.clone(),
        expires_at: handing.expires_at,
        account_id: handing.account_id.clone(),
    };
    match client.push_login(login.provider(), &pushed).await {
        Ok(_) => {
            login.handed().await?;
            Ok(Sharing::Done)
        }
        // No complete answer, or a failure partway: it may have it.
        Err(error) if matches!(error.code, Code::Unreachable | Code::Internal) => {
            Ok(Sharing::Unsure(error.message))
        }
        Err(error) => {
            login.take_back().await?;
            Ok(Sharing::Kept(error.message))
        }
    }
}

#[cfg(test)]
mod tests {
    use runner_core::Provider::ChatGpt;
    use std::path::Path;
    use std::time::Duration;

    use api::testing::TestServer;
    use rig_core::http_client::DynHttpClient;
    use rig_core::test_utils::SequencedHttpClient;

    use super::*;
    use crate::testing::{FAR_OFF, TOKEN, sign_in};

    fn login(home: &Path) -> (Login, SequencedHttpClient) {
        let http = SequencedHttpClient::default();
        (
            Login::open(ChatGpt, home, DynHttpClient::new(http.clone())),
            http,
        )
    }

    fn other_account() -> PushLogin {
        PushLogin {
            access_token: "theirs".into(),
            refresh_token: "their-refresh".into(),
            id_token: None,
            expires_at: FAR_OFF,
            account_id: Some("acct_2".into()),
        }
    }

    async fn status(client: &Client) -> LoginStatus {
        client.login(ChatGpt).await.unwrap()
    }

    async fn run(login: &Login, client: &Client, mine: bool) -> Sharing {
        let server = status(client).await;
        share(login, client, &server, mine).await.unwrap()
    }

    async fn server_token(client: &Client) -> String {
        client.access_token(ChatGpt).await.unwrap().access_token
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_login_made_here_goes_to_the_server_and_stops_refreshing_here() {
        let home = tempfile::tempdir().unwrap();
        sign_in(home.path(), "refresh-1");
        let (login, http) = login(home.path());
        let server = TestServer::start().await;
        let client = server.client();

        assert_eq!(run(&login, &client, false).await, Sharing::Done);
        assert_eq!(status(&client).await.account_id.as_deref(), Some("acct_1"));
        assert_eq!(server_token(&client).await, TOKEN);
        assert!(login.whole().await.unwrap().is_none());
        assert!(login.handing().await.unwrap().is_none());
        let kept = std::fs::read_to_string(home.path().join("chatgpt.json")).unwrap();
        assert!(!kept.contains("refresh-1"), "{kept}");
        // Nothing more to do, and nothing was asked of ChatGPT.
        assert_eq!(run(&login, &client, false).await, Sharing::Done);
        assert!(http.requests().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_refused_leaves_the_login_here() {
        let home = tempfile::tempdir().unwrap();
        sign_in(home.path(), "refresh-1");
        let (login, _) = login(home.path());
        let server = TestServer::start().await;
        let server_now = status(&server.client()).await;

        // A token it does not take: it did nothing, so the sign-in is still
        // ours alone.
        let stranger = Client::new(server.url(), "not-the-token").unwrap();
        let shared = share(&login, &stranger, &server_now, false).await.unwrap();
        assert!(matches!(shared, Sharing::Kept(_)), "{shared:?}");
        assert_eq!(
            login.whole().await.unwrap().unwrap().refresh_token,
            "refresh-1"
        );
        assert!(login.handing().await.unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_proxys_word_that_the_server_is_away_does_not_count_as_a_refusal() {
        let home = tempfile::tempdir().unwrap();
        sign_in(home.path(), "refresh-1");
        let (login, http) = login(home.path());
        let server = TestServer::start().await;
        let client = server.client().with_patience(Duration::from_millis(300));
        let server_now = status(&client).await;

        server.faults().away(Duration::from_secs(60));
        let shared = share(&login, &client, &server_now, false).await.unwrap();
        assert!(matches!(shared, Sharing::Unsure(_)), "{shared:?}");
        assert!(login.whole().await.unwrap().is_none());
        assert!(login.handing().await.unwrap().is_some());

        server.faults().clear();
        assert_eq!(run(&login, &client, false).await, Sharing::Done);
        assert_eq!(server_token(&client).await, TOKEN);
        assert!(http.requests().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_whose_reply_was_lost_is_found_out_before_anything_refreshes() {
        let home = tempfile::tempdir().unwrap();
        sign_in(home.path(), "refresh-1");
        let (login, http) = login(home.path());
        let server = TestServer::start().await;
        let client = server.client().with_patience(Duration::from_millis(300));
        let server_now = status(&client).await;

        server.faults().lose_every_reply("/v1/login", 1);
        let shared = share(&login, &client, &server_now, false).await.unwrap();
        assert!(matches!(shared, Sharing::Unsure(_)), "{shared:?}");
        // Neither here nor in the main record: nothing here can refresh it.
        assert!(login.whole().await.unwrap().is_none());
        assert!(login.handing().await.unwrap().is_some());
        // Model calls here still work, on the access token alone.
        assert_eq!(login.access_token().await.unwrap().api_key.expose(), TOKEN);

        server.faults().clear();
        assert_eq!(run(&login, &client, false).await, Sharing::Done);
        assert!(login.handing().await.unwrap().is_none());
        assert_eq!(server_token(&client).await, TOKEN);
        assert!(http.requests().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_that_never_arrived_is_sent_again() {
        let home = tempfile::tempdir().unwrap();
        sign_in(home.path(), "refresh-1");
        let (login, _) = login(home.path());
        let server = TestServer::start().await;
        let client = server.client().with_patience(Duration::ZERO);
        let server_now = status(&client).await;

        // The app dies after handing over, before it heard anything.
        login.hand_over().await.unwrap().unwrap();
        drop(login);
        let (again, _) = self::login(home.path());
        assert!(!status(&client).await.signed_in);
        assert_eq!(
            share(&again, &client, &server_now, false).await.unwrap(),
            Sharing::Done
        );
        assert_eq!(server_token(&client).await, TOKEN);
        assert!(again.handing().await.unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_app_dying_after_the_push_loses_nothing() {
        let home = tempfile::tempdir().unwrap();
        sign_in(home.path(), "refresh-1");
        let (login, _) = login(home.path());
        let server = TestServer::start().await;
        let client = server.client();

        // Pushed, then gone before forgetting it here.
        let handing = login.hand_over().await.unwrap().unwrap();
        let pushed = PushLogin {
            access_token: handing.access_token,
            refresh_token: handing.refresh_token,
            id_token: None,
            expires_at: handing.expires_at,
            account_id: handing.account_id,
        };
        client.push_login(ChatGpt, &pushed).await.unwrap();
        drop(login);

        let (again, _) = self::login(home.path());
        assert_eq!(run(&again, &client, false).await, Sharing::Done);
        assert!(again.handing().await.unwrap().is_none());
        assert!(again.whole().await.unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn another_accounts_login_on_the_server_is_replaced_only_when_chosen() {
        let home = tempfile::tempdir().unwrap();
        sign_in(home.path(), "refresh-1");
        let (login, _) = login(home.path());
        let server = TestServer::start().await;
        let client = server.client();
        client.push_login(ChatGpt, &other_account()).await.unwrap();

        assert_eq!(run(&login, &client, false).await, Sharing::Other);
        assert_eq!(server_token(&client).await, "theirs");
        assert!(
            login.whole().await.unwrap().is_some(),
            "ours is still used here"
        );

        assert_eq!(run(&login, &client, true).await, Sharing::Done);
        assert_eq!(server_token(&client).await, TOKEN);
        assert!(login.whole().await.unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_same_accounts_working_login_on_the_server_is_kept() {
        let home = tempfile::tempdir().unwrap();
        sign_in(home.path(), "refresh-mine");
        let (login, _) = login(home.path());
        let server = TestServer::start().await;
        let client = server.client();
        let theirs = PushLogin {
            account_id: Some("acct_1".into()),
            ..other_account()
        };
        client.push_login(ChatGpt, &theirs).await.unwrap();

        assert_eq!(run(&login, &client, false).await, Sharing::Done);
        assert_eq!(server_token(&client).await, "theirs");
        assert!(login.whole().await.unwrap().is_none());

        // One that no longer works is replaced by ours.
        sign_in(home.path(), "refresh-mine");
        let expired = PushLogin {
            expires_at: 1,
            ..theirs
        };
        client.push_login(ChatGpt, &expired).await.unwrap();
        assert_eq!(run(&login, &client, false).await, Sharing::Done);
        assert_eq!(server_token(&client).await, TOKEN);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_server_that_lost_its_login_gets_the_next_one_made_here() {
        let home = tempfile::tempdir().unwrap();
        sign_in(home.path(), "refresh-1");
        let (login, _) = login(home.path());
        let server = TestServer::start().await;
        let client = server.client();
        assert_eq!(run(&login, &client, false).await, Sharing::Done);

        client.delete_login(ChatGpt).await.unwrap();
        // Nothing here to give it until the user signs in again.
        assert_eq!(run(&login, &client, false).await, Sharing::Done);
        assert!(!status(&client).await.signed_in);
        sign_in(home.path(), "refresh-2");
        assert_eq!(run(&login, &client, false).await, Sharing::Done);
        assert!(status(&client).await.signed_in);
        assert!(login.whole().await.unwrap().is_none());
    }
}
