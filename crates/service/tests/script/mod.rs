//! Listing the models must not take a reply meant for a turn.

use rig_core::http_client::{
    Bytes, HttpClientExt, LazyBody, Method, MultipartForm, Request, Response, Result as Sent,
    StreamingResponse,
};
use rig_core::test_utils::{
    CapturedHttpRequest, MockHttpResponse, RecordingHttpClient, SequencedHttpClient,
};
use serde_json::{Value, json};

/// What only the instructions of a project's conversation say.
const LEAD: &[u8] = b"the user's project coordinator in gratefulagents";

#[derive(Clone)]
pub struct Script {
    pub models: RecordingHttpClient,
    pub claude: SequencedHttpClient,
    pub copilot: RecordingHttpClient,
    turns: SequencedHttpClient,
    lead: Option<SequencedHttpClient>,
}

impl Script {
    pub fn new(replies: impl IntoIterator<Item = MockHttpResponse>, models: &[Value]) -> Self {
        Self {
            models: RecordingHttpClient::new(json!({"models": models}).to_string()),
            copilot: RecordingHttpClient::new(json!({"data": []}).to_string()),
            claude: SequencedHttpClient::new([MockHttpResponse::success(
                json!({"data":[{"id":runner_core::claude::DEFAULT_MODEL}]}).to_string(),
            )]),
            turns: SequencedHttpClient::new(replies),
            lead: None,
        }
    }

    /// What a project's conversation says. It goes on beside the runs it gives
    /// work, so nobody knows which of them asks first.
    #[allow(dead_code)]
    pub fn leading(mut self, replies: impl IntoIterator<Item = MockHttpResponse>) -> Self {
        self.lead = Some(SequencedHttpClient::new(replies));
        self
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
        let script = self.clone();
        async move {
            if request.method() != Method::GET || !request.uri().path().ends_with("/models") {
                return script.turns.send(request).await;
            }
            match request.uri().host() {
                Some("api.anthropic.com") => script.claude.send(request).await,
                Some("api.githubcopilot.com") => script.copilot.send(request).await,
                _ => script.models.send(request).await,
            }
        }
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
        let leads = request.body().windows(LEAD.len()).any(|part| part == LEAD);
        let lead = self.lead.as_ref().filter(|_| leads);
        lead.unwrap_or(&self.turns).send_streaming(request)
    }
}
