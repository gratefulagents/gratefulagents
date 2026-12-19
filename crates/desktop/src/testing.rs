//! What the tests share.

use std::path::Path;

use serde_json::json;

/// An unsigned token for `acct_1` that expires in 2100.
pub const TOKEN: &str = "e30.eyJleHAiOjQxMDI0NDQ4MDAsImh0dHBzOi8vYXBpLm9wZW5haS5jb20vYXV0aCI6eyJjaGF0Z3B0X2FjY291bnRfaWQiOiJhY2N0XzEifX0.sig";
/// 2100, in seconds since 1970.
pub const FAR_OFF: i64 = 4_102_444_800;

/// A whole ChatGPT sign-in for `acct_1` in `home`, as signing in leaves it.
pub fn sign_in(home: &Path, refresh: &str) {
    let record = json!({"access_token": TOKEN, "refresh_token": refresh, "id_token": null,
                        "expires_at": FAR_OFF, "account_id": "acct_1"});
    std::fs::write(home.join("chatgpt.json"), record.to_string()).unwrap();
}

/// The list ChatGPT sends before the first turn.
pub fn models() -> rig_core::test_utils::MockHttpResponse {
    rig_core::test_utils::MockHttpResponse::success(
        r#"{"models":[{"slug":"gpt-test","display_name":"Test","visibility":"list"}]}"#,
    )
}

/// A model's whole reply saying `text`, as ChatGPT streams it.
pub fn says(text: &str) -> rig_core::test_utils::MockHttpResponse {
    let item = json!({"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
                      "content": [{"type": "output_text", "text": text, "annotations": []}]});
    reply(item)
}

pub fn reply(item: serde_json::Value) -> rig_core::test_utils::MockHttpResponse {
    let mut events =
        vec![json!({"type": "response.output_item.added", "output_index": 0, "item": item})];
    if let Some(text) = item["content"][0]["text"].as_str() {
        events.push(
            json!({"type": "response.output_text.delta", "output_index": 0,
                           "content_index": 0, "item_id": item["id"], "delta": text}),
        );
    }
    events.push(json!({"type": "response.output_item.done", "output_index": 0, "item": item}));
    events.push(json!({"type": "response.completed", "response": {
        "id": "resp_1", "object": "response", "created_at": 0, "status": "completed",
        "model": "gpt-test", "output": [item],
        "usage": {"input_tokens": 3, "output_tokens": 1, "total_tokens": 4},
    }}));
    let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    rig_core::test_utils::MockHttpResponse::success_typed(body, "text/event-stream")
}

/// Wait until `watched` holds a value `done` accepts.
pub async fn until<T: Clone>(
    watched: &mut tokio::sync::watch::Receiver<T>,
    done: impl Fn(&T) -> bool,
) -> T {
    let wait = watched.wait_for(|value| done(value));
    let found = tokio::time::timeout(std::time::Duration::from_secs(10), wait).await;
    found.expect("in time").expect("still watched").clone()
}
