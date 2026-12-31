//! What tests of whole runs share: a pretend model that replies by what it is
//! asked, and a service that asks it.

#![allow(dead_code)]

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use rig_core::http_client::{
    Bytes, DynHttpClient, HttpClientExt, LazyBody, MultipartForm, Request, Response,
    Result as Sent, StreamingResponse,
};
use rig_core::test_utils::{MockHttpResponse, SequencedHttpClient};
use runner_core::event::{Event, ToolStatus};
use serde_json::{Value, json};
use service::{Run, Service, Status, Update};
use tempfile::TempDir;
use tokio::sync::Notify;

/// An unsigned token for `acct_1` that expires in 2100.
pub const TOKEN: &str = "e30.eyJleHAiOjQxMDI0NDQ4MDAsImh0dHBzOi8vYXBpLm9wZW5haS5jb20vYXV0aCI6eyJjaGF0Z3B0X2FjY291bnRfaWQiOiJhY2N0XzEifX0.sig";

pub fn sign_in(home: &Path) {
    let record = json!({"access_token": TOKEN, "refresh_token": "r", "id_token": null,
                        "expires_at": 4102444800_i64, "account_id": "acct_1"});
    std::fs::write(home.join("chatgpt.json"), record.to_string()).unwrap();
}

pub fn reply(output: &[Value]) -> MockHttpResponse {
    let mut events = Vec::new();
    for (index, item) in output.iter().enumerate() {
        events.push(
            json!({"type": "response.output_item.added", "output_index": index, "item": item}),
        );
        events.push(
            json!({"type": "response.output_item.done", "output_index": index, "item": item}),
        );
    }
    events.push(json!({"type": "response.completed", "response": {
        "id": "resp_1", "object": "response", "created_at": 0, "status": "completed",
        "model": "gpt-test", "output": output,
        "usage": {"input_tokens": 3, "output_tokens": 1, "total_tokens": 4},
    }}));
    let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    MockHttpResponse::success_typed(body, "text/event-stream")
}

pub fn says(text: &str) -> MockHttpResponse {
    reply(&[
        json!({"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
               "content": [{"type": "output_text", "text": text, "annotations": []}]}),
    ])
}

pub fn call(id: &str, name: &str, arguments: Value) -> Value {
    json!({"type": "function_call", "id": format!("fc_{id}"), "call_id": id, "name": name,
           "arguments": arguments.to_string(), "status": "completed"})
}

pub fn hands(id: &str, task: &str) -> Value {
    call(
        id,
        "subagent",
        json!({"description": "look into it", "task": task}),
    )
}

pub fn waits(id: &str, arguments: Value) -> MockHttpResponse {
    reply(&[call(id, "wait_for_subagents", arguments)])
}

/// A command that ends once `file` is there, or fails.
pub fn waits_for(file: &str) -> String {
    format!(
        "i=0; while [ ! -f {file} ] && [ $i -lt 400 ]; do sleep 0.05; i=$((i+1)); done; ls {file}"
    )
}

pub fn runs(id: &str, command: &str) -> MockHttpResponse {
    reply(&[call(id, "shell", json!({"command": command}))])
}

/// Every update until the run's turn ends.
pub async fn finished(service: &Service, run: &Run) -> Vec<Update> {
    let mut updates = service.watch_run(&run.id, 0);
    let mut seen = Vec::new();
    let wait = async {
        while let Some(update) = updates.recv().await {
            let last = matches!(
                &update,
                Update::Saved {
                    event: Event::Finished { .. },
                    ..
                }
            );
            seen.push(update);
            if last {
                return;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .expect("timed out");
    seen
}

pub fn saved(updates: &[Update]) -> Vec<&Event> {
    let saved = updates.iter().filter_map(|update| match update {
        Update::Saved { event, .. } => Some(event),
        _ => None,
    });
    saved.collect()
}

pub fn result<'a>(events: &[&'a Event], id: &str) -> (ToolStatus, &'a str) {
    let result = events.iter().find_map(|event| match event {
        Event::ToolResult {
            call_id,
            status,
            output,
            ..
        } if call_id == id => Some((*status, output.as_str())),
        _ => None,
    });
    result.unwrap_or_else(|| panic!("no result for {id}: {events:#?}"))
}

/// Who asks the model for a reply.
#[derive(Clone, Debug, PartialEq)]
pub enum Who {
    Agent,
    /// By its first task, after any standing and project context.
    Subagent(String),
    Reviewer,
}

/// A request to the model.
#[derive(Clone)]
pub struct Ask {
    pub who: Who,
    /// How many results of calls it holds.
    pub results: usize,
    pub body: Value,
    /// What ChatGPT finds the conversation it kept by.
    pub session: String,
}

impl Ask {
    pub fn new(body: Value) -> Self {
        let told = body["instructions"].as_str().unwrap_or_default();
        let input = body["input"].as_array().cloned().unwrap_or_default();
        let first = input
            .iter()
            .filter_map(|item| item["content"][0]["text"].as_str())
            .find(|text| !text.starts_with("[From gratefulagents: standing and project context,"));
        let who = if told.contains("You are a subagent") {
            Who::Subagent(first.unwrap_or_default().to_owned())
        } else if told.contains("You review one action") {
            Who::Reviewer
        } else {
            Who::Agent
        };
        let result = |item: &&Value| item["type"] == "function_call_output";
        Self {
            who,
            results: input.iter().filter(result).count(),
            body,
            session: String::new(),
        }
    }

    /// What came of the call `id`, as the model is told it.
    pub fn output(&self, id: &str) -> String {
        let input = self.body["input"].as_array().unwrap();
        let output = input
            .iter()
            .find(|item| item["type"] == "function_call_output" && item["call_id"] == id);
        output.unwrap_or_else(|| panic!("no {id} in {input:#?}"))["output"].to_string()
    }

    pub fn input(&self) -> String {
        self.body["input"].to_string()
    }

    pub fn knows(&self, text: &str) -> bool {
        self.input().contains(text)
    }

    pub fn tools(&self) -> Vec<&str> {
        let tools = self.body["tools"].as_array().into_iter().flatten();
        tools.filter_map(|tool| tool["name"].as_str()).collect()
    }
}

pub type Answers = dyn Fn(&Ask) -> (Duration, MockHttpResponse) + Send + Sync;

/// A model that replies by who asks, as several ask at once.
#[derive(Clone)]
pub struct Brain {
    pub asked: Arc<Mutex<Vec<Ask>>>,
    pub answers: Arc<Answers>,
    pub models: Arc<Mutex<SequencedHttpClient>>,
    /// Lets one reply go on from its [`PAUSE`].
    pub goes_on: Arc<Notify>,
}

/// Where a reply stops until it may go on.
pub const PAUSE: &str = ": pause\n\n";

/// A reply that says `begin`, and the rest after a [`PAUSE`].
pub fn types(begin: &str, rest: &str) -> MockHttpResponse {
    let item = |text: &str| {
        json!({"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
               "content": [{"type": "output_text", "text": text, "annotations": []}]})
    };
    let delta = |text: &str| {
        json!({"type": "response.output_text.delta", "output_index": 0, "content_index": 0,
               "item_id": "msg_1", "delta": text})
    };
    let all = format!("{begin}{rest}");
    let line = |event: Value| format!("data: {event}\n\n");
    let body = [
        line(json!({"type": "response.output_item.added", "output_index": 0, "item": item("")})),
        line(delta(begin)),
        PAUSE.into(),
        line(delta(rest)),
        line(json!({"type": "response.output_item.done", "output_index": 0, "item": item(&all)})),
        line(json!({"type": "response.completed", "response": {
            "id": "resp_1", "object": "response", "created_at": 0, "status": "completed",
            "model": "gpt-test", "output": [item(&all)],
            "usage": {"input_tokens": 3, "output_tokens": 1, "total_tokens": 4},
        }})),
    ];
    MockHttpResponse::success_typed(body.concat(), "text/event-stream")
}

impl Brain {
    pub fn new(
        answers: impl Fn(&Ask) -> (Duration, MockHttpResponse) + Send + Sync + 'static,
    ) -> Self {
        Self {
            asked: Arc::default(),
            answers: Arc::new(answers),
            models: Arc::new(Mutex::new(SequencedHttpClient::new([
                MockHttpResponse::success(r#"{"models":[]}"#),
            ]))),
            goes_on: Arc::default(),
        }
    }

    pub fn asked(&self, by: &Who) -> Vec<Ask> {
        let asked = self.asked.lock().unwrap();
        asked.iter().filter(|ask| ask.who == *by).cloned().collect()
    }
}

impl HttpClientExt for Brain {
    fn send(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = Sent<Response<LazyBody>>> + Send + 'static {
        let path = request.uri().path();
        assert!(path.ends_with("/models") || path == "/copilot_internal/user");
        let models = self.models.lock().unwrap().clone();
        async move { models.send(request).await }
    }

    fn send_multipart(
        &self,
        request: Request<MultipartForm>,
    ) -> impl Future<Output = Sent<Response<LazyBody>>> + Send + 'static {
        let none = SequencedHttpClient::new([]);
        async move { none.send_multipart(request).await }
    }

    fn send_streaming(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = Sent<StreamingResponse>> + Send {
        let mut ask = Ask::new(serde_json::from_slice(request.body()).unwrap_or_default());
        let session = request.headers().get("session-id");
        ask.session = session.unwrap().to_str().unwrap().to_owned();
        let (wait, answer) = (self.answers)(&ask);
        self.asked.lock().unwrap().push(ask);
        let goes_on = self.goes_on.clone();
        async move {
            tokio::time::sleep(wait).await;
            let one = SequencedHttpClient::new([answer]);
            let (head, body) = one.send_streaming(request).await?.into_parts();
            let body: Vec<Bytes> = body.try_collect().await?;
            let body = String::from_utf8(body.concat()).unwrap();
            let (begin, rest) = match body.split_once(PAUSE) {
                Some((begin, rest)) => (begin.to_owned(), Some(rest.to_owned())),
                None => (body, None),
            };
            let rest = stream::iter(rest).then(move |rest| {
                let goes_on = goes_on.clone();
                async move {
                    goes_on.notified().await;
                    Ok(rest.into())
                }
            });
            let body = stream::iter([Ok(begin.into())]).chain(rest);
            Ok(Response::from_parts(head, Box::pin(body) as _))
        }
    }
}

pub struct Thinking {
    pub home: TempDir,
    pub workspace: TempDir,
    pub brain: Brain,
    pub service: Service,
}

impl Thinking {
    pub async fn new(answers: impl Fn(&Ask) -> MockHttpResponse + Send + Sync + 'static) -> Self {
        Self::slowly(move |ask| (Duration::ZERO, answers(ask))).await
    }

    pub async fn slowly(
        answers: impl Fn(&Ask) -> (Duration, MockHttpResponse) + Send + Sync + 'static,
    ) -> Self {
        let home = tempfile::tempdir().unwrap();
        sign_in(home.path());
        let brain = Brain::new(answers);
        let service = Service::open(home.path(), DynHttpClient::new(brain.clone()));
        Self {
            service: service.await.unwrap(),
            home,
            workspace: tempfile::tempdir().unwrap(),
            brain,
        }
    }

    pub async fn start(&self, prompt: &str) -> Run {
        let workspace = self.workspace.path();
        let run = self.service.create_run(workspace, "gpt-test", prompt);
        run.await.unwrap()
    }

    pub fn file(&self, name: &str) -> String {
        std::fs::read_to_string(self.workspace.path().join(name)).unwrap_or_default()
    }

    /// Wait until `ready` holds.
    pub async fn until(&self, ready: impl Fn(&Self) -> bool) {
        let wait = async {
            while !ready(self) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(30), wait)
            .await
            .expect("timed out");
    }
}

/// Every event of the run once nothing works on it.
pub async fn settled(fixture: &Thinking, run: &Run) -> Vec<Event> {
    let mut runs = fixture.service.watch_runs();
    let idle = async { while runs.recv().await.unwrap()[0].status == Status::Running {} };
    tokio::time::timeout(Duration::from_secs(30), idle)
        .await
        .expect("timed out");
    let mut updates = fixture.service.watch_run(&run.id, 0);
    let mut events = Vec::new();
    let quiet = Duration::from_millis(300);
    while let Ok(Some(update)) = tokio::time::timeout(quiet, updates.recv()).await {
        if let Update::Saved { event, .. } = update {
            events.push(event);
        }
    }
    events
}
