//! The user's web servers in the cloud. A pod reaches each through the
//! gratefulagents server, which adds the headers and the sign-in the user gave, so
//! no command in the pod can read them. Commands on the Mac stay there.
//!
//! The cloud keeps a sign-in of its own, made in the app, apart from the
//! Mac's: a refresh token is used once, so each place refreshes only its own.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use futures_util::stream::BoxStream;
use http::{HeaderName, HeaderValue};
use rmcp::model::ClientJsonRpcMessage;
use rmcp::transport::auth::{
    AuthError, AuthorizationManager, CredentialStore, InMemoryCredentialStore, OAuthHttpClient,
    OAuthHttpClientError, OAuthHttpClientFuture, OAuthHttpRequest,
};
use rmcp::transport::streamable_http_client::{
    SseError, StreamableHttpClient, StreamableHttpError, StreamableHttpPostResponse,
};
use serde_json::Value;
use sse_stream::Sse;

use super::{Server, SignInNeeded, expand_from};

/// What signs each request to the server that passes a pod's calls on,
/// asked anew every time: the pod's own token, which Kubernetes replaces.
pub type Bearer = Arc<dyn Fn() -> std::io::Result<String> + Send + Sync>;

/// How long before it runs out a sign-in is refreshed.
const EARLY: u64 = 60;

/// A web client that signs every request with what its [`Bearer`] gives.
#[derive(Clone)]
pub(super) struct Signed {
    pub(super) http: reqwest::Client,
    pub(super) bearer: Bearer,
}

impl Signed {
    fn token(&self) -> Option<String> {
        (self.bearer)().ok()
    }
}

type Failed = StreamableHttpError<reqwest::Error>;

impl StreamableHttpClient for Signed {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        _: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, Failed> {
        let token = self.token();
        self.http
            .post_message(uri, message, session_id, token, headers)
            .await
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        _: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), Failed> {
        let token = self.token();
        self.http
            .delete_session(uri, session_id, token, headers)
            .await
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        _: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, Failed> {
        let token = self.token();
        self.http
            .get_stream(uri, session_id, last_event_id, token, headers)
            .await
    }
}

/// The address and headers of the web server `server`, with each `${NAME}`
/// in them replaced by its value in `values` alone: a server's own
/// environment is no one's to give. Errors name a value, never show one.
pub fn address(
    server: &Server,
    values: &BTreeMap<String, String>,
) -> Result<(String, Vec<(String, String)>)> {
    let url = server
        .url
        .as_deref()
        .context("it is a command, not a web server")?;
    let fill = |text: &str| expand_from(text, |name| values.get(name).cloned());
    let headers = server
        .headers
        .iter()
        .map(|(name, value)| Ok((name.clone(), fill(value)?)))
        .collect::<Result<_>>()?;
    Ok((fill(url)?, headers))
}

/// An access token for the web server at `url` from the sign-in `kept`, as
/// rmcp saves one, and the sign-in to keep instead if it had to be refreshed
/// first. Only one refresh of a sign-in may happen at a time. A refresh goes
/// only to the public internet unless `private` allows more: where it goes is
/// what the server's own metadata says, and it carries the refresh token.
pub async fn refreshed(url: &str, kept: &str, private: bool) -> Result<(String, Option<String>)> {
    let read: Value = serde_json::from_str(kept).context("the sign-in is damaged")?;
    let response = &read["token_response"];
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| now.as_secs());
    let lasts = match (
        response["expires_in"].as_u64(),
        read["token_received_at"].as_u64(),
    ) {
        (Some(expires_in), Some(received)) => received + expires_in > now + EARLY,
        // As rmcp has it: with no time known, it is used as it is.
        _ => true,
    };
    if let Some(token) = response["access_token"].as_str().filter(|_| lasts) {
        return Ok((token.to_owned(), None));
    }
    let store = InMemoryCredentialStore::new();
    let credentials = serde_json::from_value(read).context("the sign-in is damaged")?;
    store.save(credentials).await?;
    let guarded = Arc::new(Guarded { private });
    let mut manager = AuthorizationManager::new_with_oauth_http_client(url, guarded).await?;
    manager.set_credential_store(store.clone());
    manager.initialize_from_store().await?;
    let token = match manager.get_access_token().await {
        Err(AuthError::AuthorizationRequired) => return Err(SignInNeeded.into()),
        token => token?,
    };
    let now = store.load().await?.context("the sign-in is gone")?;
    Ok((token, Some(serde_json::to_string(&now)?)))
}

/// The most of an answer read while refreshing.
const MAX_ANSWER: usize = 1 << 20;

/// What refreshes a sign-in on the server: it follows no redirect, and
/// reaches each host only at the addresses it has when asked, all on the
/// public internet unless `private` allows more, as tests' are.
struct Guarded {
    private: bool,
}

impl OAuthHttpClient for Guarded {
    fn execute(&self, request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
        let timeout = request.timeout.unwrap_or(Duration::from_secs(30));
        Box::pin(guarded(request.request, timeout, self.private))
    }
}

/// Send `request` as [`Guarded`] does, and read its whole answer.
async fn guarded(
    request: http::Request<Vec<u8>>,
    timeout: Duration,
    private: bool,
) -> Result<http::Response<Vec<u8>>, OAuthHttpClientError> {
    let boxed =
        |error: &dyn std::fmt::Display| -> OAuthHttpClientError { error.to_string().into() };
    let request = reqwest::Request::try_from(request).map_err(|e| boxed(&e))?;
    let url = request.url().clone();
    let pinned = crate::public::addresses(&url, private)
        .await
        .map_err(|e| boxed(&e))?;
    let host = url.host_str().unwrap_or_default();
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .resolve_to_addrs(host, &pinned)
        .build()
        .map_err(|e| boxed(&e))?;
    let response = client.execute(request).await.map_err(|e| boxed(&e))?;
    let mut answer = http::Response::builder().status(response.status());
    for (name, value) in response.headers() {
        answer = answer.header(name, value);
    }
    let body = response.bytes().await.map_err(|e| boxed(&e))?;
    if body.len() > MAX_ANSWER {
        return Err(boxed(&"the answer is too long"));
    }
    answer.body(body.to_vec()).map_err(|e| boxed(&e))
}

/// Sign in to the web server `server` for the cloud, as [`super::sign_in`]
/// does for this Mac, and return the sign-in to hand to the server. Nothing
/// of it is kept here.
pub async fn sign_in_for_cloud(
    server: &Server,
    values: &super::Values,
    open: impl FnOnce(String),
) -> Result<String> {
    let store = InMemoryCredentialStore::new();
    super::sign_in_to(server, values, store.clone(), open).await?;
    let made = store
        .load()
        .await?
        .context("the sign-in did not go through")?;
    Ok(serde_json::to_string(&made)?)
}

/// Whether `error` says the user has to sign in again.
pub fn needs_sign_in(error: &anyhow::Error) -> bool {
    error.is::<SignInNeeded>()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// A server on this machine that answers each request with a redirect to
    /// `to`, and counts them.
    async fn redirecting(to: &str) -> (String, Arc<AtomicUsize>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let heard = Arc::new(AtomicUsize::new(0));
        let (count, to) = (heard.clone(), to.to_owned());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::Relaxed);
                let _ = stream.read(&mut [0; 4096]).await;
                let reply = format!(
                    "HTTP/1.1 302 Found\r\nlocation: {to}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        });
        (url, heard)
    }

    #[tokio::test]
    async fn a_refresh_reaches_only_the_public_internet() {
        let (url, heard) = redirecting("http://example.com/").await;
        let expired = serde_json::json!({"client_id": "c", "token_received_at": 1,
            "token_response": {"access_token": "old", "token_type": "bearer",
                               "expires_in": 60, "refresh_token": "once"}});
        let refused = refreshed(&format!("{url}/mcp"), &expired.to_string(), false).await;
        let refused = format!("{:#}", refused.unwrap_err());
        assert!(refused.contains("not on the public internet"), "{refused}");
        assert_eq!(heard.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn a_refresh_follows_no_redirect() {
        let (elsewhere, sent_on) = redirecting("http://example.com/").await;
        let (url, heard) = redirecting(&format!("{elsewhere}/token")).await;
        let request = http::Request::builder()
            .method("POST")
            .uri(format!("{url}/token"))
            .body(b"refresh_token=once".to_vec())
            .unwrap();
        let answer = guarded(request, Duration::from_secs(5), true)
            .await
            .unwrap();
        assert_eq!(answer.status(), 302);
        assert_eq!(heard.load(Ordering::Relaxed), 1);
        assert_eq!(sent_on.load(Ordering::Relaxed), 0);
    }
}
