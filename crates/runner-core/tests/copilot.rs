//! The GitHub device code, OAuth grant and Copilot session have different audiences.

use rig_core::completion::CompletionRequest;
use rig_core::http_client::DynHttpClient;
use rig_core::providers::auth::AuthContext;
use rig_core::test_utils::{MockHttpResponse, SequencedHttpClient};
use runner_core::chatgpt::{SignInMethod, SignInPrompt};
use runner_core::login::Login;
use runner_core::{ByProvider, Provider, RejectedToken, copilot, model};
use serde_json::{Value, json};

const DEVICE: &str = r#"{"device_code":"private-device","user_code":"1234-5678","verification_uri":"https://github.com/login/device","interval":1}"#;
const GRANT: &str = r#"{"access_token":"private-grant"}"#;
const SESSION: &str = "tid=session;proxy-ep=proxy.individual.githubcopilot.com";

fn session(token: &str) -> MockHttpResponse {
    MockHttpResponse::success(json!({"token":token,"expires_at":4102444800_i64}).to_string())
}

#[tokio::test]
async fn device_sign_in_lends_only_the_session_and_renews_once_on_rejection() {
    let dir = tempfile::tempdir().unwrap();
    let mock = SequencedHttpClient::new([
        MockHttpResponse::success(DEVICE),
        MockHttpResponse::success(r#"{"error":"authorization_pending"}"#),
        MockHttpResponse::success(GRANT),
        session(SESSION),
        session("renewed"),
    ]);
    let http = DynHttpClient::new(mock.clone());
    let login = Login::open(Provider::Copilot, dir.path(), http.clone());
    let (send, receive) = std::sync::mpsc::channel();
    login
        .sign_in(SignInMethod::DeviceCode, move |prompt| {
            send.send(prompt).unwrap()
        })
        .await
        .unwrap();
    assert_eq!(
        receive.try_recv().unwrap(),
        SignInPrompt::Code {
            url: "https://github.com/login/device".into(),
            code: "1234-5678".into(),
        }
    );
    assert!(login.is_signed_in());
    let again = Login::open(Provider::Copilot, dir.path(), http);
    let whole = again.hand_over().await.unwrap().unwrap();
    assert_eq!(whole.access_token, SESSION);
    assert_eq!(whole.refresh_token, "private-grant");
    let saved = std::fs::read_to_string(dir.path().join("copilot.json")).unwrap();
    assert!(!saved.contains("private-"));
    assert_eq!(
        login.access_token().await.unwrap().api_key.expose(),
        SESSION
    );
    again.take_back().await.unwrap();
    let rejected = Some(RejectedToken::of(SESSION));
    let (a, b) = tokio::join!(login.access_after(rejected), again.access_after(rejected));
    for result in [a, b] {
        assert_eq!(result.unwrap().api_key.expose(), "renewed");
    }
    assert_eq!(
        login.whole().await.unwrap().unwrap().refresh_token,
        "private-grant"
    );
    login.sign_out().await.unwrap();
    assert!(!login.is_signed_in());
    let requests = mock.requests();
    assert_eq!(requests.len(), 5);
    assert_eq!(requests[0].uri, "https://github.com/login/device/code");
    for request in &requests[1..3] {
        assert_eq!(request.uri, "https://github.com/login/oauth/access_token");
        assert!(String::from_utf8_lossy(&request.body).contains("device_code=private-device"));
    }
    for request in &requests[3..] {
        assert_eq!(
            request.uri,
            "https://api.github.com/copilot_internal/v2/token"
        );
        assert_eq!(request.headers["authorization"], "token private-grant");
    }
}

#[tokio::test]
async fn a_cached_rejected_session_is_not_reused_or_mistaken_for_a_revoked_grant() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("copilot.json"),
        json!({
            "access_token":SESSION, "refresh_token":"private-grant", "expires_at":4102444800_i64,
        })
        .to_string(),
    )
    .unwrap();
    let mock = SequencedHttpClient::new([session(SESSION), session(SESSION), session("renewed")]);
    let login = Login::open(Provider::Copilot, dir.path(), DynHttpClient::new(mock));
    let rejected = Some(RejectedToken::of(SESSION));
    assert!(login.access_after(rejected).await.is_err());
    assert_eq!(login.whole().await.unwrap().unwrap().expires_at, 0);
    assert!(login.access_token().await.is_err());
    assert_eq!(
        login.access_token().await.unwrap().api_key.expose(),
        "renewed"
    );
    login.hand_over().await.unwrap().unwrap();
    assert!(
        login
            .access_after(Some(RejectedToken::of("renewed")))
            .await
            .is_err()
    );
    assert!(!login.is_signed_in());
    assert!(login.access_token().await.is_err());
}

#[tokio::test]
async fn failed_sign_in_never_keeps_a_partial_grant_or_echoes_a_provider_body() {
    let dir = tempfile::tempdir().unwrap();
    let mock = SequencedHttpClient::new([
        MockHttpResponse::success(DEVICE),
        MockHttpResponse::success(r#"{"error":"unknown","error_description":"private-device"}"#),
        MockHttpResponse::success(DEVICE),
        MockHttpResponse::success(GRANT),
        MockHttpResponse::error(http::StatusCode::FORBIDDEN, "private-grant"),
        MockHttpResponse::success(DEVICE),
        MockHttpResponse::success(GRANT),
        session("private-grant"),
    ]);
    let login = Login::open(Provider::Copilot, dir.path(), DynHttpClient::new(mock));
    for _ in 0..3 {
        let error = login
            .sign_in(SignInMethod::DeviceCode, |_| {})
            .await
            .unwrap_err();
        assert!(!format!("{error:#}").contains("private-"));
        assert!(!login.is_kept());
    }
}

#[tokio::test]
async fn catalog_keeps_the_subscription_in_every_model_id() {
    let mock = SequencedHttpClient::new([MockHttpResponse::success(json!({"data":[
        {"id":"claude-test", "name":"Claude", "capabilities":{"type":"chat","supports":{"tool_calls":true,"vision":false}}},
        {"id":"gpt-5.3-codex", "capabilities":{"type":"chat"}, "supported_endpoints":["/responses"],
         "model_picker_enabled":false, "model_picker_category":"powerful", "policy":{"state":"enabled"}},
        {"id":"blocked", "policy":{"state":"disabled"}, "capabilities":{"type":"chat"}},
        {"id":"needs-consent", "policy":{"state":"unconfigured"}, "capabilities":{"type":"chat"}},
        {"id":"not-streaming", "capabilities":{"type":"chat","supports":{"streaming":false}}},
        {"id":"internal", "model_picker_enabled":false, "capabilities":{"type":"chat"}},
        {"id":"unsupported", "capabilities":{"type":"chat"}, "supported_endpoints":["/v1/messages"]},
        {"id":"embedding", "capabilities":{"type":"embeddings"}},
        {"id":"no-tools", "capabilities":{"type":"chat","supports":{"tool_calls":false}}},
        {"id":"claude-test", "capabilities":{"type":"chat"}},
        {"id":"bad/id", "capabilities":{"type":"chat"}}
    ]}).to_string())]);
    let catalog = model::Catalog::new(DynHttpClient::new(mock.clone()));
    let available = ByProvider::new(|p| p == Provider::Copilot);
    let choices = catalog
        .list(&available, false, |p, _| async move {
            assert_eq!(p, Provider::Copilot);
            Ok(AuthContext {
                api_key: SESSION.into(),
                account_id: None,
                api_base: None,
            })
        })
        .await
        .unwrap();
    assert_eq!(choices.len(), 2);
    assert_eq!(choices[0].id, "copilot/claude-test");
    assert!(!choices[0].images);
    assert_eq!(choices[1].id, copilot::DEFAULT_MODEL);
    assert!(choices[1].images && choices[1].has_effort("high"));
    for model in choices {
        assert_eq!(Provider::for_model(&model.id), Provider::Copilot);
        assert_eq!(model.compact_at, Some(copilot::compact_at(&model.id)));
    }
    let requests = mock.requests();
    assert_eq!(
        requests[0].uri,
        "https://api.individual.githubcopilot.com/models"
    );
    assert_eq!(
        requests[0].headers["authorization"],
        format!("Bearer {SESSION}")
    );
}

async fn discovered(data: Value) -> Vec<model::ModelChoice> {
    let mock =
        SequencedHttpClient::new([MockHttpResponse::success(json!({"data":data}).to_string())]);
    let http = DynHttpClient::new(mock);
    let access = AuthContext {
        api_key: SESSION.into(),
        account_id: None,
        api_base: None,
    };
    model::models(Provider::Copilot, &access, &http)
        .await
        .unwrap()
}

#[tokio::test]
async fn copilot_effort_follows_the_account_even_for_models_newer_than_rig() {
    let models = discovered(json!([
        {"id":"claude-opus-5.6","capabilities":{"type":"chat","supports":{"reasoning_effort":["xhigh","medium"]}}},
        {"id":"claude-new","capabilities":{"type":"chat","supports":{"reasoning_effort":["high",null,"high",""]}}},
        {"id":"claude-fable-5.2","capabilities":{"type":"chat","supports":{"reasoning_effort":["low"]}}},
        {"id":"gpt-5.3-codex","capabilities":{"type":"chat","supports":{"reasoning_effort":["low","high"]}}}
    ])).await;
    let opus = &models[0];
    assert_eq!(opus.id, "copilot/claude-opus-5.6");
    assert_eq!(opus.levels.len(), 2);
    assert_eq!(opus.levels[0].effort, "medium");
    assert!(opus.has_effort("xhigh"));
    assert_eq!(models[1].levels.len(), 1);

    let params = |id: &str, effort: Option<&str>, listed: &[model::ModelChoice]| {
        let run = model::RunModel {
            tokens: (),
            run_id: "test".into(),
            http: DynHttpClient::new(SequencedHttpClient::new([])),
            model: id.into(),
            effort: effort.map(str::to_owned),
            log: None,
        };
        let request = run.configure(CompletionRequest::new("Hi"), listed);
        request.additional_params.unwrap_or_default()
    };
    let sent = |i: usize, effort| params(&models[i].id, effort, &models);
    assert_eq!(sent(0, Some("xhigh"))["reasoning_effort"], "xhigh");
    assert!(sent(0, None).get("reasoning_effort").is_none());
    assert!(sent(0, Some("max")).get("reasoning_effort").is_none());
    assert_eq!(sent(1, Some("high"))["reasoning_effort"], "high");
    assert!(sent(2, Some("xhigh")).get("reasoning_effort").is_none());
    let codex = sent(3, Some("high"));
    assert_eq!(codex["reasoning"]["effort"], "high");
    assert!(codex["context_management"].is_array());
    assert!(sent(3, Some("xhigh")).get("reasoning").is_none());
    let offline = params(&opus.id, Some("xhigh"), &[]);
    assert_eq!(offline["reasoning_effort"], "xhigh");
}

#[tokio::test]
async fn copilot_uses_fallbacks_only_for_missing_effort_lists() {
    let models = discovered(json!([
        {"id":"claude-opus-5.6","capabilities":{"type":"chat"}},
        {"id":"claude-sonnet-5.6","capabilities":{"type":"chat","supports":{"reasoning_effort":[]}}},
        {"id":"claude-fable-5.2","capabilities":{"type":"chat","supports":{"reasoning_effort":false}}},
        {"id":"claude-plain","capabilities":{"type":"chat","supports":{"thinking":true}}}
    ])).await;
    let levels: Vec<_> = models[0].levels.iter().map(|l| l.effort.as_str()).collect();
    assert_eq!(levels, ["low", "medium", "high", "xhigh", "max"]);
    assert!(models[1..].iter().all(|m| m.levels.is_empty()));
}

#[tokio::test]
async fn a_rejected_session_refreshes_the_catalogue_once_without_caching_a_fallback() {
    let refused = || MockHttpResponse::error(http::StatusCode::UNAUTHORIZED, "private reply");
    let mock = SequencedHttpClient::new([
        refused(),
        MockHttpResponse::success(r#"{"data":[{"id":"listed","capabilities":{"type":"chat"}}]}"#),
        refused(),
        refused(),
    ]);
    let catalog = model::Catalog::new(DynHttpClient::new(mock.clone()));
    let tokens = |rejected: Option<RejectedToken>| async move {
        let token = if let Some(key) = rejected {
            assert!(key.matches("old"));
            "new"
        } else {
            "old"
        };
        Ok(AuthContext {
            api_key: token.into(),
            account_id: None,
            api_base: None,
        })
    };
    let choices = catalog
        .provider(Provider::Copilot, false, tokens)
        .await
        .unwrap();
    assert_eq!(choices[0].id, "copilot/listed");
    let error = catalog
        .provider(Provider::Copilot, true, tokens)
        .await
        .unwrap_err();
    assert!(!format!("{error:#}").contains("private"));
    let requests = mock.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[1].headers["authorization"], "Bearer new");
}
