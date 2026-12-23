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
use runner_core::Provider::ChatGpt;
use runner_core::Tokens;
use runner_core::chatgpt::{self, DEFAULT_MODEL, SignInMethod, SignInPrompt};
use runner_core::event::{self, Event, Live};
use runner_core::login::Login;
use runner_core::model::{Heard, Reply, RunModel};
use runner_core::model::{Level, ModelChoice, effort_for};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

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
    let login = Login::open(ChatGpt, dir.path(), http.clone());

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
    let login = Login::open(ChatGpt, dir.path(), DynHttpClient::new(mock.clone()));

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
    let login = Login::open(ChatGpt, dir.path(), DynHttpClient::new(mock));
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
    let login = Login::open(ChatGpt, dir.path(), DynHttpClient::new(mock.clone()));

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
        ChatGpt,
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
    let login = Login::open(ChatGpt, dir.path(), http);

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
        // Shaped as in Codex's own test of the list, codex-rs/codex-api/src/endpoint/models.rs.
        {"slug": "first", "display_name": "FIRST", "description": "For work.",
         "visibility": "list", "priority": 1, "context_window": 500_000,
         "default_reasoning_level": "medium",
         "supported_reasoning_levels": [
             {"effort": "low", "description": "Fast"},
             {"effort": 3},
             {"effort": "medium", "description": "Balanced"},
             {"effort": "ultra", "description": "A level not known here"},
         ]},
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
    let levels: Vec<(&str, &str)> = models[0]
        .levels
        .iter()
        .map(|level| (&*level.effort, &*level.about))
        .collect();
    assert_eq!(
        levels,
        [
            ("low", "Fast"),
            ("medium", "Balanced"),
            ("ultra", "A level not known here")
        ]
    );
    assert_eq!(models[0].default_level.as_deref(), Some("medium"));
    assert_eq!(models[1].default_level, None);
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

#[test]
fn a_level_carries_over_to_a_model_that_has_it() {
    let level = |effort: &str| Level {
        effort: effort.into(),
        about: String::new(),
    };
    let models = [
        ModelChoice {
            id: "deep".into(),
            levels: vec![level("low"), level("medium"), level("xhigh")],
            default_level: Some("medium".into()),
            ..ModelChoice::default()
        },
        ModelChoice {
            id: "plain".into(),
            levels: vec![level("low"), level("high")],
            ..ModelChoice::default()
        },
    ];
    let effort = |model: &str, wanted: Option<&str>| effort_for(&models, model, wanted);
    assert_eq!(effort("deep", Some("xhigh")).as_deref(), Some("xhigh"));
    // Not there: the model's own, which is sent as nothing if not known.
    assert_eq!(effort("deep", Some("high")).as_deref(), Some("medium"));
    assert_eq!(effort("plain", Some("xhigh")), None);
    // None chosen yet, as for a run from before there were levels.
    assert_eq!(effort("deep", None), None);
    // A model not listed, or no list at all, keeps what was chosen.
    assert_eq!(effort("other", Some("xhigh")).as_deref(), Some("xhigh"));
    let none = effort_for(&[], "deep", Some("high"));
    assert_eq!(none.as_deref(), Some("high"));
}

struct Fixed;

impl Tokens for Fixed {
    async fn access_token(
        &self,
        _: runner_core::Provider,
        _: Option<runner_core::RejectedToken>,
    ) -> anyhow::Result<AuthContext> {
        Ok(access())
    }
}

/// A reply that thinks first, as the Responses API streams it, with the
/// thinking kept sealed for the next request.
fn thoughtful(summary: [&str; 2], text: &str) -> Vec<Value> {
    let reasoning = json!({
        "type": "reasoning", "id": "rs_1", "encrypted_content": "sealed-thinking",
        "summary": [{"type": "summary_text", "text": summary[0]},
                    {"type": "summary_text", "text": summary[1]}],
    });
    let mut events = vec![
        json!({"type": "response.output_item.added", "output_index": 0,
               "item": {"type": "reasoning", "id": "rs_1", "summary": []}}),
    ];
    for (at, part) in summary.iter().enumerate() {
        events.push(
            json!({"type": "response.reasoning_summary_text.delta", "output_index": 0,
                           "item_id": "rs_1", "summary_index": at, "delta": part}),
        );
    }
    events.push(json!({"type": "response.output_item.done", "output_index": 0, "item": reasoning}));
    let mut rest = reply(text);
    for event in &mut rest {
        if event.get("output_index").is_some() {
            event["output_index"] = json!(1);
        }
    }
    let done = rest.last_mut().unwrap();
    done["response"]["output"] = json!([reasoning, message(text)]);
    done["response"]["usage"] = json!({
        "input_tokens": 51234, "input_tokens_details": {"cached_tokens": 40960},
        "output_tokens": 812, "output_tokens_details": {"reasoning_tokens": 512},
        "total_tokens": 52046,
    });
    events.extend(rest);
    events
}

#[tokio::test]
async fn the_agent_asks_for_its_level_and_sees_the_model_think() {
    let mock = SequencedHttpClient::new([
        sse(&thoughtful(
            ["**Reading the code**", "It starts in main."],
            "Done.",
        )),
        sse(&reply("Again.")),
    ]);
    let model = RunModel {
        tokens: Fixed,
        run_id: "test".into(),
        http: DynHttpClient::new(mock.clone()),
        model: "gpt-test".into(),
        effort: Some("xhigh".into()),
        log: None,
    };
    let heard = std::sync::Mutex::new(Vec::new());
    let cancel = CancellationToken::new();
    let ask = |request: CompletionRequest| {
        let request = model.configure(request, &[]);
        model.ask(request, &cancel, |heard_now| {
            if let Heard::Live(live) = heard_now {
                heard.lock().unwrap().push(live);
            }
        })
    };
    let Reply::Whole { turn, .. } = ask(CompletionRequest::new("hi")).await.unwrap() else {
        panic!("a whole reply");
    };
    let heard = heard.lock().unwrap().clone();
    let thought: String = heard
        .iter()
        .filter_map(|live| match live {
            Live::Thinking(more) => Some(more.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(thought, "**Reading the code**\n\nIt starts in main.");
    let first_text = heard.iter().position(|live| matches!(live, Live::Text(_)));
    assert_eq!(first_text, Some(heard.len() - 1), "{heard:?}");
    let Event::Assistant {
        text,
        native,
        usage,
        ..
    } = &turn
    else {
        panic!("{turn:?}");
    };
    assert_eq!(text, "Done.");
    let counted = (
        usage.input_tokens,
        usage.cached_input_tokens,
        usage.output_tokens,
        usage.reasoning_tokens,
    );
    assert_eq!(counted, (51234, 40960, 812, 512));
    assert_eq!(
        event::thinking(native),
        "**Reading the code**\n\nIt starts in main."
    );

    let sent = |at: usize| -> Value { serde_json::from_slice(&mock.requests()[at].body).unwrap() };
    assert_eq!(
        sent(0)["reasoning"],
        json!({"effort": "xhigh", "summary": "auto"})
    );
    let include = sent(0)["include"].to_string();
    assert!(include.contains("reasoning.encrypted_content"), "{include}");

    // The sealed thinking goes back with the next request.
    let events = [Event::user("hi"), turn, Event::user("and?")];
    let mut history = event::messages(&events, &Default::default());
    let last = history.pop().unwrap();
    ask(CompletionRequest::new(last).messages(history))
        .await
        .unwrap();
    let input = sent(1)["input"].to_string();
    assert!(input.contains("sealed-thinking"), "{input}");

    // A model left to think as it does by default is sent no level.
    let plain = RunModel {
        effort: None,
        ..model
    };
    let request = plain.configure(CompletionRequest::new("hi"), &[]);
    assert_eq!(
        request.additional_params.unwrap()["reasoning"],
        json!({"summary": "auto"})
    );
}

#[tokio::test]
async fn a_reached_limit_is_not_asked_again() {
    // As Codex's own test has ChatGPT say it (codex-rs/core/tests/suite/client.rs).
    let body = json!({"error": {"type": "usage_limit_reached", "message": "limit reached",
                                "resets_at": 1704067242, "plan_type": "pro"}});
    let mock = SequencedHttpClient::new([MockHttpResponse::error(
        http_client::StatusCode::TOO_MANY_REQUESTS,
        body.to_string(),
    )]);
    let model = RunModel {
        tokens: Fixed,
        run_id: "test".into(),
        http: DynHttpClient::new(mock.clone()),
        model: "gpt-test".into(),
        effort: None,
        log: None,
    };
    let cancel = CancellationToken::new();
    let asked = model.ask(CompletionRequest::new("hi"), &cancel, |_| {});
    let error = tokio::time::timeout(Duration::from_millis(500), asked)
        .await
        .expect("no waiting to ask again")
        .err()
        .expect("an error");
    let said = format!("{error:#}");
    assert!(
        said.starts_with("The usage limit of your ChatGPT plan is reached"),
        "{said}"
    );
    assert!(said.contains("It resets at"), "{said}");
    assert!(!said.contains("usage_limit_reached"), "{said}");
    assert_eq!(mock.requests().len(), 1);
}

#[tokio::test]
async fn what_is_left_of_the_plan_is_asked_where_codex_asks() {
    let said = json!({"plan_type": "plus", "rate_limit": {"allowed": true, "limit_reached": false,
        "primary_window": {"used_percent": 23, "limit_window_seconds": 18000,
                           "reset_after_seconds": 600, "reset_at": 1798700600}}});
    let mock = SequencedHttpClient::new([
        MockHttpResponse::success(said.to_string()),
        MockHttpResponse::error(http_client::StatusCode::UNAUTHORIZED, "<html>no</html>"),
    ]);
    let http = DynHttpClient::new(mock.clone());
    let limits = chatgpt::limits("access", Some("acct_1"), &http)
        .await
        .unwrap();
    assert_eq!(limits.windows.len(), 1);
    assert_eq!(limits.windows[0].used_percent, 23.0);
    let asked = &mock.requests()[0];
    assert_eq!(asked.uri, "https://chatgpt.com/backend-api/wham/usage");
    assert_eq!(asked.headers["authorization"], "Bearer access");
    assert_eq!(asked.headers["chatgpt-account-id"], "acct_1");
    let error = chatgpt::limits("access", Some("acct_1"), &http).await;
    let error = format!("{:#}", error.unwrap_err());
    assert!(error.ends_with("it answered 401 Unauthorized"), "{error}");
}
