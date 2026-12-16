//! Sign-in and one model call against a scripted HTTP client; no network.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rig_core::completion::CompletionRequest;
use rig_core::error::ProviderError;
use rig_core::http_client::{self, Bytes, DynHttpClient, Exchange, HeaderMap, HttpMiddleware};
use rig_core::providers::auth::AuthContext;
use rig_core::test_utils::{MockHttpResponse, SequencedHttpClient};
use rig_core::wasm_compat::WasmBoxedFuture;
use runner_core::chatgpt::{self, DEFAULT_MODEL, Login, SignInMethod, SignInPrompt};
use serde_json::{Value, json};
use tokio::sync::Notify;

/// An unsigned token for `acct_1` that expires in 2100. rig reads the expiry
/// and the account from the token itself.
const FRESH: &str = "e30.eyJleHAiOjQxMDI0NDQ4MDAsImh0dHBzOi8vYXBpLm9wZW5haS5jb20vYXV0aCI6eyJjaGF0Z3B0X2FjY291bnRfaWQiOiJhY2N0XzEifX0.sig";

fn sse(events: &[Value]) -> MockHttpResponse {
    let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    MockHttpResponse::success_typed(body, "text/event-stream")
}

fn message(text: &str) -> Value {
    json!({
        "type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": text, "annotations": []}],
    })
}

fn reply(text: &str) -> Vec<Value> {
    vec![
        json!({"type": "response.output_item.added", "output_index": 0,
               "item": {"type": "message", "id": "msg_1", "role": "assistant", "content": []}}),
        json!({"type": "response.output_text.delta", "output_index": 0, "content_index": 0,
               "item_id": "msg_1", "delta": text}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": message(text)}),
        json!({"type": "response.completed", "response": {
            "id": "resp_1", "object": "response", "created_at": 0, "status": "completed",
            "model": DEFAULT_MODEL, "output": [message(text)],
            "usage": {"input_tokens": 3, "output_tokens": 1, "total_tokens": 4},
        }}),
    ]
}

fn access() -> AuthContext {
    AuthContext {
        api_key: "access".to_owned().into(),
        account_id: Some("acct_1".into()),
        api_base: None,
    }
}

#[tokio::test]
async fn an_expired_login_refreshes_once_and_the_model_sees_only_the_access_token() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("chatgpt.json"),
        json!({"access_token": "stale", "refresh_token": "refresh-1", "id_token": null,
               "expires_at": 1, "account_id": "acct_1"})
        .to_string(),
    )
    .unwrap();
    let mock = SequencedHttpClient::new([
        MockHttpResponse::success(
            json!({"access_token": FRESH, "refresh_token": "refresh-2"}).to_string(),
        ),
        sse(&reply("pong")),
    ]);
    let http = DynHttpClient::new(mock.clone());
    let login = Login::open(dir.path(), http.clone());

    let (first, second) = tokio::join!(login.access_token(), login.access_token());
    let access = first.unwrap();
    assert_eq!(access, second.unwrap());
    assert_eq!(access.api_key.expose(), FRESH);

    let response = chatgpt::model(&access, DEFAULT_MODEL, http)
        .stream(CompletionRequest::new("ping"))
        .unwrap()
        .finish()
        .await
        .unwrap();
    assert_eq!(response.text(), "pong");

    let requests = mock.requests();
    assert_eq!(requests.len(), 2, "one refresh, one model call");
    assert!(String::from_utf8_lossy(&requests[0].body).contains("refresh-1"));
    let call = &requests[1];
    assert_eq!(call.headers["authorization"], format!("Bearer {FRESH}"));
    assert_eq!(call.headers["chatgpt-account-id"], "acct_1");
    assert!(!format!("{call:?}").contains("refresh-"));

    // The old refresh token is spent, so losing the new one would sign us out.
    let stored = std::fs::read_to_string(dir.path().join("chatgpt.json")).unwrap();
    assert!(
        stored.contains("refresh-2"),
        "the new refresh token is kept"
    );
}

#[tokio::test]
async fn without_a_login_nothing_is_sent() {
    let dir = tempfile::tempdir().unwrap();
    let mock = SequencedHttpClient::default();
    let login = Login::open(dir.path(), DynHttpClient::new(mock.clone()));

    assert!(login.access_token().await.is_err());
    assert!(mock.requests().is_empty());
}

#[tokio::test]
async fn a_reply_that_stops_early_is_an_error() {
    let mut events = reply("half an ans");
    events.pop();
    let http = DynHttpClient::new(SequencedHttpClient::new([sse(&events)]));

    let result = chatgpt::model(&access(), DEFAULT_MODEL, http)
        .stream(CompletionRequest::new("ping"))
        .unwrap()
        .finish()
        .await;
    assert!(
        matches!(result, Err(ProviderError::Truncated)),
        "{result:?}"
    );
}

#[tokio::test]
async fn signing_in_with_a_code_shows_the_code_and_keeps_the_login() {
    let dir = tempfile::tempdir().unwrap();
    let mock = SequencedHttpClient::new([
        MockHttpResponse::success(
            r#"{"device_auth_id":"d1","user_code":"ABCD-1234","interval":1}"#,
        ),
        MockHttpResponse::success(r#"{"authorization_code":"code","code_verifier":"verifier"}"#),
        MockHttpResponse::success(
            json!({"access_token": FRESH, "refresh_token": "refresh-1", "id_token": FRESH})
                .to_string(),
        ),
    ]);
    let login = Login::open(dir.path(), DynHttpClient::new(mock));
    assert!(!login.is_signed_in());

    let (sender, prompts) = std::sync::mpsc::channel();
    login
        .sign_in(SignInMethod::DeviceCode, move |prompt| {
            sender.send(prompt).unwrap();
        })
        .await
        .unwrap();

    let prompts: Vec<_> = prompts.try_iter().collect();
    assert!(
        matches!(&prompts[..], [SignInPrompt::Code { url, code }]
            if code == "ABCD-1234" && url.starts_with("https://")),
        "{prompts:?}"
    );
    assert!(login.is_signed_in());
    assert_eq!(login.access_token().await.unwrap().api_key.expose(), FRESH);
}

fn keep(dir: &Path, access: &str, refresh: &str, expires_at: i64) {
    let record = json!({"access_token": access, "refresh_token": refresh, "id_token": null,
                        "expires_at": expires_at, "account_id": "acct_1"});
    std::fs::write(dir.join("chatgpt.json"), record.to_string()).unwrap();
}

#[tokio::test]
async fn a_login_handed_over_keeps_only_its_access_token_until_taken_back() {
    let dir = tempfile::tempdir().unwrap();
    keep(dir.path(), FRESH, "refresh-1", 4_102_444_800);
    let mock = SequencedHttpClient::default();
    let login = Login::open(dir.path(), DynHttpClient::new(mock.clone()));

    let handed = login.hand_over().await.unwrap().unwrap();
    assert_eq!(handed.refresh_token, "refresh-1");
    assert!(!format!("{handed:?}").contains("refresh-1"));
    assert!(login.whole().await.unwrap().is_none());
    assert_eq!(login.handing().await.unwrap(), Some(handed.clone()));
    let kept = std::fs::read_to_string(dir.path().join("chatgpt.json")).unwrap();
    assert!(!kept.contains("refresh-1"), "{kept}");
    // Still good for model calls until the access token expires.
    assert_eq!(login.access_token().await.unwrap().api_key.expose(), FRESH);
    assert!(login.hand_over().await.unwrap().is_none());

    login.take_back().await.unwrap();
    assert_eq!(login.whole().await.unwrap(), Some(handed));
    assert!(login.handing().await.unwrap().is_none());

    login.hand_over().await.unwrap().unwrap();
    login.handed().await.unwrap();
    assert!(login.handing().await.unwrap().is_none());
    // Nothing left that could refresh, so nothing here does.
    login.take_back().await.unwrap();
    assert!(login.whole().await.unwrap().is_none());
    assert!(mock.requests().is_empty());
}

#[tokio::test]
async fn a_newer_login_is_not_replaced_by_one_taken_back() {
    let dir = tempfile::tempdir().unwrap();
    keep(dir.path(), FRESH, "refresh-old", 4_102_444_800);
    let login = Login::open(
        dir.path(),
        DynHttpClient::new(SequencedHttpClient::default()),
    );
    login.hand_over().await.unwrap().unwrap();
    keep(dir.path(), FRESH, "refresh-new", 4_102_444_800);
    login.take_back().await.unwrap();
    assert_eq!(
        login.whole().await.unwrap().unwrap().refresh_token,
        "refresh-new"
    );
    assert!(login.handing().await.unwrap().is_none());

    // An access token from the server never replaces it either.
    let access = AuthContext {
        api_key: "from-server".to_owned().into(),
        ..access()
    };
    login.keep_access(&access, 4_102_444_800).await.unwrap();
    assert_eq!(
        login.whole().await.unwrap().unwrap().refresh_token,
        "refresh-new"
    );
    login.forget().await.unwrap();
    assert!(!login.is_signed_in());
    login.keep_access(&access, 4_102_444_800).await.unwrap();
    let kept = login.access_token().await.unwrap();
    assert_eq!(kept.api_key.expose(), "from-server");
    assert!(login.whole().await.unwrap().is_none());
}

/// Holds a refresh back until told to go on.
#[derive(Clone, Default)]
struct SlowRefresh {
    started: Arc<AtomicBool>,
    go_on: Arc<Notify>,
}

impl HttpMiddleware for SlowRefresh {
    fn before_request_body<'a>(
        &'a self,
        _: Exchange<'a>,
        _: &'a HeaderMap,
        body: Bytes,
    ) -> WasmBoxedFuture<'a, http_client::Result<Bytes>> {
        Box::pin(async move {
            if String::from_utf8_lossy(&body).contains("refresh_token") {
                self.started.store(true, Ordering::SeqCst);
                self.go_on.notified().await;
            }
            Ok(body)
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refresh_under_way_finishes_before_the_login_is_handed_over() {
    let dir = tempfile::tempdir().unwrap();
    keep(dir.path(), "stale", "refresh-1", 1);
    let mock = SequencedHttpClient::new([MockHttpResponse::success(
        json!({"access_token": FRESH, "refresh_token": "refresh-2"}).to_string(),
    )]);
    let slow = SlowRefresh::default();
    let http = DynHttpClient::new(mock).with_middleware(slow.clone());
    let login = Login::open(dir.path(), http);

    let refreshing = tokio::spawn({
        let login = login.clone();
        async move { login.access_token().await }
    });
    while !slow.started.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let handing = tokio::spawn({
        let login = login.clone();
        async move { login.hand_over().await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!handing.is_finished(), "it waits for the refresh");
    slow.go_on.notify_one();
    assert_eq!(refreshing.await.unwrap().unwrap().api_key.expose(), FRESH);
    let handed = handing.await.unwrap().unwrap().unwrap();
    assert_eq!(handed.refresh_token, "refresh-2");
    assert_eq!(handed.access_token, FRESH);
}

#[tokio::test]
async fn the_models_to_choose_from_are_those_the_plan_lists() {
    let model = |id: &str, visibility: &str, priority: i64, window: i64| {
        json!({"slug": id, "display_name": id.to_uppercase(), "description": "For work.",
               "visibility": visibility, "priority": priority, "context_window": window,
               "supported_reasoning_levels": [{"effort": "low", "description": ""}]})
    };
    let mut blind = model("blind", "list", 4, 272_000);
    blind["input_modalities"] = json!(["text"]);
    let list = json!({"models": [
        model("second", "list", 2, 272_000),
        model("hidden", "hide", 1, 272_000),
        model("small", "list", 3, 128_000),
        {"slug": "of another form"},
        model("first", "list", 1, 500_000),
        blind,
    ]});
    let mock = SequencedHttpClient::new([
        MockHttpResponse::success(list.to_string()),
        MockHttpResponse::success("<html>"),
        MockHttpResponse::error(
            http_client::StatusCode::SERVICE_UNAVAILABLE,
            "<html>a whole page</html>",
        ),
    ]);
    let http = DynHttpClient::new(mock.clone());
    let models = chatgpt::models(&access(), &http).await.unwrap();
    let ids: Vec<&str> = models.iter().map(|model| &*model.id).collect();
    assert_eq!(ids, ["first", "second", "blind"]);
    let see: Vec<bool> = models.iter().map(|model| model.images).collect();
    assert_eq!(see, [true, true, false]);
    assert_eq!(
        (&*models[0].name, &*models[0].about),
        ("FIRST", "For work.")
    );
    let asked = &mock.requests()[0];
    assert!(
        asked
            .uri
            .starts_with("https://chatgpt.com/backend-api/codex/models?client_version=")
    );
    assert_eq!(asked.headers["authorization"], "Bearer access");
    assert_eq!(asked.headers["chatgpt-account-id"], "acct_1");

    // Not what came instead, which can be a whole web page.
    for why in ["", "it answered 503 Service Unavailable"] {
        let error = chatgpt::models(&access(), &http).await.unwrap_err();
        let error = format!("{error:#}");
        let start = "could not ask ChatGPT which models there are: ";
        assert!(error.starts_with(start), "{error}");
        assert!(error.ends_with(why) && !error.contains("<html>"), "{error}");
    }
}
