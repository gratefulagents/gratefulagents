//! Listing the models must not take a reply meant for a turn.

use rig_core::http_client::{
    Bytes, HttpClientExt, LazyBody, Method, MultipartForm, Request, Response, Result as Sent,
    StreamingResponse,
};
use rig_core::test_utils::{
    CapturedHttpRequest, MockHttpResponse, RecordingHttpClient, SequencedHttpClient,
};
use serde_json::{Value, json};

#[derive(Clone)]
pub struct Script {
    pub models: RecordingHttpClient,
    turns: SequencedHttpClient,
}

impl Script {
    pub fn new(replies: impl IntoIterator<Item = MockHttpResponse>, models: &[Value]) -> Self {
        Self {
            models: RecordingHttpClient::new(json!({"models": models}).to_string()),
            turns: SequencedHttpClient::new(replies),
        }
    }

    /// What the agent and reviewer asked, apart from the list.
    #[allow(dead_code)]
    pub fn requests(&self) -> Vec<CapturedHttpRequest> {
        self.turns.requests()
    }
}

impl HttpClientExt for Script {
    fn send(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = Sent<Response<LazyBody>>> + Send + 'static {
        assert_eq!(request.method(), Method::GET);
        assert!(request.uri().path().ends_with("/models"));
        self.models.send(request)
    }

    fn send_multipart(
        &self,
        request: Request<MultipartForm>,
    ) -> impl Future<Output = Sent<Response<LazyBody>>> + Send + 'static {
        self.turns.send_multipart(request)
    }

    fn send_streaming(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = Sent<StreamingResponse>> + Send {
        self.turns.send_streaming(request)
    }
}
