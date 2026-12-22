//! OAuth against scripted replies. No browser, provider calls or user data.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rig_core::http_client::DynHttpClient;
use rig_core::test_utils::{MockHttpResponse, SequencedHttpClient};
use runner_core::Provider;
use runner_core::claude::{self, SignIn};
use runner_core::login::Login;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

fn start() -> (SignIn, HashMap<String, String>) {
    let pending = SignIn::start().unwrap();
    let url = Url::parse(pending.url()).unwrap();
    assert_eq!(url.host_str(), Some("claude.ai"));
    assert_eq!(url.path(), "/oauth/authorize");
    (pending, url.query_pairs().into_owned().collect())
}

#[tokio::test]
async fn sign_in_checks_pkce_and_keeps_the_two_accounts_separate() {
    let home = tempfile::tempdir().unwrap();
    // A previous version's profile must not claim or block the OAuth login.
    let old = home.path().join("claude-code");
    std::fs::create_dir(&old).unwrap();
    std::fs::write(old.join("signed-in"), "old").unwrap();
    let chatgpt = home.path().join("chatgpt.json");
    std::fs::write(&chatgpt, "original").unwrap();
    let mock = SequencedHttpClient::new([MockHttpResponse::success(
        json!({
            "access_token": "access", "refresh_token": "refresh", "expires_in": 3600,
            "account": {"uuid":"uuid-1", "email_address":"user@example.com"}
        })
        .to_string(),
    )]);
    let http = DynHttpClient::new(mock.clone());
    let login = Login::open(Provider::Claude, home.path(), http.clone());
    assert!(!login.is_signed_in());
    let (pending, query) = start();
    assert_eq!(query["code"], "true");
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(query["response_type"], "code");
    assert_eq!(query["client_id"], "9d1c250a-e61b-44d9-88ed-5944d1962f5e");
    assert_eq!(
        query["redirect_uri"],
        "https://platform.claude.com/oauth/code/callback"
    );
    assert_eq!(
        query["scope"],
        "user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload"
    );
    assert_eq!(claude::refresh_body("fake")["scope"], query["scope"]);
    let pasted = format!("  \"code#{}\"  ", query["state"]);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    login.complete_claude(pending, &pasted).await.unwrap();
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].uri, claude::TOKEN_URL);
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body["grant_type"], "authorization_code");
    assert_eq!(body["code"], "code");
    for field in ["client_id", "redirect_uri", "state"] {
        assert_eq!(body[field], query[field]);
    }
    let verifier = body["code_verifier"].as_str().unwrap();
    assert_eq!(
        URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),
        query["code_challenge"]
    );
    let again = Login::open(Provider::Claude, home.path(), http);
    assert!(again.is_signed_in());
    assert_eq!(
        again.account_label().await.unwrap().as_deref(),
        Some("Account uuid-1")
    );
    let whole = again.whole().await.unwrap().unwrap();
    assert_eq!(whole.account_id.as_deref(), Some("uuid-1"));
    assert!((now + 3600..now + 3610).contains(&whole.expires_at));
    assert_eq!(whole.refresh_token, "refresh");
    assert!(
        !std::fs::read_to_string(home.path().join("claude.json"))
            .unwrap()
            .contains(verifier)
    );
    assert_eq!(again.hand_over().await.unwrap(), Some(whole.clone()));
    assert_eq!(again.handing().await.unwrap(), Some(whole));
    assert!(login.whole().await.unwrap().is_none());
    assert_eq!(
        login.access_token().await.unwrap().api_key.expose(),
        "access"
    );
    again.take_back().await.unwrap();
    login.sign_out().await.unwrap();
    assert!(!login.is_signed_in());
    assert_eq!(std::fs::read_to_string(chatgpt).unwrap(), "original");
    assert_eq!(
        std::fs::read_to_string(old.join("signed-in")).unwrap(),
        "old"
    );
    assert_eq!(mock.requests().len(), 1);
}

#[tokio::test]
async fn a_pasted_callback_must_match_the_sign_in_and_is_never_opened() {
    let home = tempfile::tempdir().unwrap();
    let mock = SequencedHttpClient::new([MockHttpResponse::success(
        r#"{"access_token":"access","refresh_token":"refresh"}"#,
    )]);
    let login = Login::open(
        Provider::Claude,
        home.path(),
        DynHttpClient::new(mock.clone()),
    );
    for input in [
        "https://example.com/?code=secret&state=STATE",
        "CALLBACK/other?code=secret&state=STATE",
        "CALLBACK?code=secret",
        "CALLBACK?code=secret&state=wrong",
        "CALLBACK?code=secret&state=STATE&state=wrong",
        "CALLBACK?code=secret&code=other&state=STATE",
        "CALLBACK?code=secret&state=STATE&error=denied",
        "CALLBACK?code=secret&state=STATE#fragment",
    ] {
        let (pending, query) = start();
        let pasted = input
            .replace("CALLBACK", &query["redirect_uri"])
            .replace("STATE", &query["state"]);
        let error = login.complete_claude(pending, &pasted).await.unwrap_err();
        assert!(!format!("{error:#}").contains("secret"));
    }
    assert!(!login.is_signed_in());
    assert!(mock.requests().is_empty());

    let (pending, query) = start();
    let pasted = format!(
        "{}?state={}&code=secret%2Bcode&extra=ignored",
        query["redirect_uri"], query["state"]
    );
    login.complete_claude(pending, &pasted).await.unwrap();
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].uri, claude::TOKEN_URL);
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body["code"], "secret+code");
    assert_eq!(body["state"], query["state"]);
    assert_eq!(body["redirect_uri"], query["redirect_uri"]);
    assert!(body.get("extra").is_none());
}

#[tokio::test]
async fn invalid_or_failed_exchanges_never_store_or_display_credentials() {
    let home = tempfile::tempdir().unwrap();
    let mock = SequencedHttpClient::new([
        MockHttpResponse::error(http::StatusCode::BAD_REQUEST, "secret"),
        MockHttpResponse::success(r#"{"access_token":"secret"}"#),
        MockHttpResponse::success(r#"{"refresh_token":"secret","access_token":" "}"#),
    ]);
    let login = Login::open(
        Provider::Claude,
        home.path(),
        DynHttpClient::new(mock.clone()),
    );
    for input in ["", "bare", "secret#wrong", "#state", "a#b#c"] {
        let (pending, _) = start();
        let error = login.complete_claude(pending, input).await.unwrap_err();
        assert!(!format!("{error:#}").contains("secret"));
    }
    assert!(mock.requests().is_empty());
    for _ in 0..3 {
        let (pending, query) = start();
        let input = format!("secret#{}", query["state"]);
        let error = login.complete_claude(pending, &input).await.unwrap_err();
        assert!(!format!("{error:#}").contains("secret"));
    }
    assert_eq!(mock.requests().len(), 3);
    assert!(!login.is_signed_in());
}

#[tokio::test]
async fn refresh_rotates_once_and_preserves_fields_omitted_later() {
    let home = tempfile::tempdir().unwrap();
    let mock = SequencedHttpClient::new([
        MockHttpResponse::success(
            r#"{"access_token":"new","refresh_token":"rotated","expires_in":3600}"#,
        ),
        MockHttpResponse::success(r#"{"access_token":"last"}"#),
    ]);
    let login = Login::open(
        Provider::Claude,
        home.path(),
        DynHttpClient::new(mock.clone()),
    );
    for (refresh, expected) in [("old", "new"), ("rotated", "last")] {
        std::fs::write(
            home.path().join("claude.json"),
            json!({
                "access_token":"stale", "refresh_token":refresh, "expires_at":1, "account_id":"uuid"
            })
            .to_string(),
        )
        .unwrap();
        let (a, b) = tokio::join!(login.access_token(), login.access_token());
        let a = a.unwrap();
        assert_eq!(a, b.unwrap());
        assert_eq!(a.api_key.expose(), expected);
        assert_eq!(a.account_id.as_deref(), Some("uuid"));
        assert_eq!(
            login.whole().await.unwrap().unwrap().refresh_token,
            "rotated"
        );
    }
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    for (request, refresh) in requests.iter().zip(["old", "rotated"]) {
        assert_eq!(request.uri, claude::TOKEN_URL);
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body, claude::refresh_body(refresh));
    }
}

fn stored(home: &std::path::Path, lifetime: i64) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    std::fs::write(
        home.join("claude.json"),
        json!({
            "access_token":"current","refresh_token":"refresh","expires_at":now+lifetime,
            "account_id":"uuid"
        })
        .to_string(),
    )
    .unwrap();
}

#[tokio::test]
async fn a_temporary_refresh_failure_only_reuses_a_still_valid_unrejected_token() {
    for (left, rejected, usable) in [(95, false, true), (-2, false, false), (3600, true, false)] {
        let home = tempfile::tempdir().unwrap();
        stored(home.path(), left);
        let mock = SequencedHttpClient::new([
            MockHttpResponse::error(http::StatusCode::SERVICE_UNAVAILABLE, "private-error"),
            MockHttpResponse::success(r#"{"access_token":"rotated","expires_in":3600}"#),
        ]);
        let login = Login::open(
            Provider::Claude,
            home.path(),
            DynHttpClient::new(mock.clone()),
        );
        let bad = rejected.then(|| runner_core::RejectedToken::of("current"));
        let result = login.access_after(bad).await;
        assert_eq!(result.is_ok(), usable);
        assert_eq!(mock.requests().len(), 1);
        assert!(login.is_signed_in());
        assert_eq!(
            login.access_token().await.unwrap().api_key.expose(),
            "rotated"
        );
    }
}

#[tokio::test]
async fn a_refused_refresh_is_never_spent_twice_or_handed_to_a_server() {
    for (status, body) in [
        (http::StatusCode::UNAUTHORIZED, "do not repeat"),
        (
            http::StatusCode::BAD_REQUEST,
            r#"{"error":"invalid_grant"}"#,
        ),
        (
            http::StatusCode::BAD_REQUEST,
            r#"{"error":{"type":"refresh_token_reused"}}"#,
        ),
    ] {
        let home = tempfile::tempdir().unwrap();
        stored(home.path(), -1);
        let mock = SequencedHttpClient::new([MockHttpResponse::error(status, body)]);
        let login = Login::open(
            Provider::Claude,
            home.path(),
            DynHttpClient::new(mock.clone()),
        );
        let error = login.access_token().await.unwrap_err();
        assert!(!format!("{error:#}").contains(body));
        assert!(!login.is_signed_in());
        assert!(login.hand_over().await.unwrap().is_none());
        assert!(login.access_token().await.is_err());
        assert_eq!(mock.requests().len(), 1);
    }
}

#[tokio::test]
async fn a_redirect_cannot_replay_the_token_exchange_body() {
    use rig_core::http_client::HttpClientExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let issuer = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/token", issuer.local_addr().unwrap());
    let location = format!("http://{}/other", other.local_addr().unwrap());
    let respond = tokio::spawn(async move {
        let (mut socket, _) = issuer.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"fake-code") {
            assert!(socket.read_buf(&mut request).await.unwrap() > 0);
        }
        let redirect = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        socket.write_all(redirect.as_bytes()).await.unwrap();
    });
    let client = runner_core::model::http().unwrap();
    let req = http::Request::post(url).body("fake-code".into()).unwrap();
    tokio::select! {
        _ = other.accept() => panic!("sent a second request to the redirect target"),
        _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => panic!("no response"),
        reply = client.send(req) => {
            let status = match reply {
                Ok(reply) => reply.status(),
                Err(error) => error.non_success_status().unwrap(),
            };
            assert_eq!(status, http::StatusCode::TEMPORARY_REDIRECT);
        }
    }
    respond.await.unwrap();
}
