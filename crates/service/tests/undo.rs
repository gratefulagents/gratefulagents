//! Undoing a run's last turns, files and conversation, with real Git
//! repositories, and never what the user did meanwhile.
#![cfg(target_os = "macos")]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use rig_core::http_client::DynHttpClient;
use rig_core::test_utils::{MockHttpResponse, SequencedHttpClient};
use runner_core::event::Event;
use serde_json::{Value, json};
use service::{Run, Service, Start, Status, Update};
use tempfile::TempDir;

/// An unsigned token for `acct_1` that expires in 2100.
const TOKEN: &str = "e30.eyJleHAiOjQxMDI0NDQ4MDAsImh0dHBzOi8vYXBpLm9wZW5haS5jb20vYXV0aCI6eyJjaGF0Z3B0X2FjY291bnRfaWQiOiJhY2N0XzEifX0.sig";

fn reply(item: Value) -> MockHttpResponse {
    let events = [
        json!({"type": "response.output_item.added", "output_index": 0, "item": item}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        json!({"type": "response.completed", "response": {
            "id": "resp_1", "object": "response", "created_at": 0, "status": "completed",
            "model": "gpt-test", "output": [item],
            "usage": {"input_tokens": 3, "output_tokens": 1, "total_tokens": 4},
        }}),
    ];
    let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    MockHttpResponse::success_typed(body, "text/event-stream")
}

fn says(text: &str) -> MockHttpResponse {
    reply(
        json!({"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
               "content": [{"type": "output_text", "text": text, "annotations": []}]}),
    )
}

fn shell(command: &str) -> MockHttpResponse {
    let arguments = json!({"command": command, "yield_time_ms": 10_000}).to_string();
    reply(
        json!({"type": "function_call", "id": "fc_c", "call_id": "c", "name": "shell",
               "arguments": arguments, "status": "completed"}),
    )
}

fn git(folder: &Path, args: &str) -> String {
    let output = Command::new("git")
        .args(args.split_whitespace())
        .current_dir(folder)
        .env("GIT_AUTHOR_NAME", "Someone")
        .env("GIT_AUTHOR_EMAIL", "someone@example.com")
        .env("GIT_COMMITTER_NAME", "Someone")
        .env("GIT_COMMITTER_EMAIL", "someone@example.com")
        .output()
        .unwrap();
    let said = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
    assert!(output.status.success(), "git {args}: {said}");
    said
}

fn write(path: impl AsRef<Path>, text: &str) {
    std::fs::create_dir_all(path.as_ref().parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).unwrap()
}

struct Fixture {
    _root: TempDir,
    web: PathBuf,
    service: Service,
    http: SequencedHttpClient,
}

impl Fixture {
    async fn new(replies: impl IntoIterator<Item = MockHttpResponse>) -> Self {
        let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let home = root.path().join("home");
        let record = json!({"access_token": TOKEN, "refresh_token": "r", "id_token": null,
                            "expires_at": 4102444800_i64, "account_id": "acct_1"});
        write(home.join("chatgpt.json"), &record.to_string());
        let more = std::iter::repeat_with(|| says("Done.")).take(20);
        let http = SequencedHttpClient::new(replies.into_iter().chain(more));
        let service = Service::open(&home, DynHttpClient::new(http.clone()));
        let web = root.path().canonicalize().unwrap().join("web");
        write(web.join("README.md"), "one\n");
        write(web.join("api/main.rs"), "fn main() {}\n");
        write(web.join("notes.txt"), "notes\n");
        write(web.join(".gitignore"), "target/\n");
        git(&web, "init -q -b main");
        git(&web, "add -A");
        git(&web, "commit -qm one");
        Self {
            service: service.await.unwrap(),
            _root: root,
            web,
            http,
        }
    }

    /// `run` once its agent is done and gone.
    async fn over(&self, run: &Run) {
        let mut runs = self.service.watch_runs();
        let wait = async {
            loop {
                let runs = runs.recv().await.unwrap();
                let now = runs.into_iter().find(|now| now.id == run.id).unwrap();
                if now.status != Status::Running {
                    return;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(20), wait)
            .await
            .unwrap();
        for _ in 0..500 {
            if !self.service.at_work(&run.id).await.unwrap() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the agent is still at work");
    }

    async fn say(&self, run: &Run, text: &str) {
        self.service.send_message(&run.id, text).await.unwrap();
        self.over(run).await;
    }

    /// What the model was sent the last time it was asked.
    fn last_sent(&self) -> String {
        let requests = self.http.requests();
        let body = &requests.last().unwrap().body;
        let body: Value = serde_json::from_slice(body).unwrap();
        body["input"].to_string()
    }
}

/// All `run` has saved.
async fn events(service: &Service, run: &Run) -> Vec<Event> {
    let mut updates = service.watch_run(&run.id, 0);
    let mut events = Vec::new();
    let wait = Duration::from_millis(300);
    while let Ok(Some(update)) = tokio::time::timeout(wait, updates.recv()).await {
        if let Update::Saved { event, .. } = update {
            events.push(event);
        }
    }
    events
}

#[tokio::test]
async fn the_last_turn_goes_back_files_and_all_and_comes_again_until_more_is_said() {
    let fixture = Fixture::new([
        shell("echo one >> notes.txt"),
        says("Added one."),
        shell("echo two >> notes.txt && echo new > added.txt && echo agent >> api/main.rs"),
        says("Added two."),
    ])
    .await;
    let web = &fixture.web;
    let run = fixture.service.create_run(web, "gpt-test", "Add one");
    let run = run.await.unwrap();
    fixture.over(&run).await;
    // The user's own, between the turns and after the last.
    write(web.join("README.md"), "one, mine\n");
    fixture.say(&run, "Add two").await;
    write(web.join("api/main.rs"), "fn main() { mine() }\n");
    let index = git(web, "ls-files --stage");

    let undoing = fixture.service.undoing(&run.id).await.unwrap();
    assert_eq!(undoing.message.text, "Add two");
    assert_eq!(undoing.files, ["added.txt", "notes.txt"]);
    assert_eq!(undoing.kept, ["api/main.rs"]);
    assert!(undoing.commands && undoing.files_kept);
    assert_eq!(undoing.commits, 0);

    let message = fixture.service.undo(&run.id, undoing.from).await.unwrap();
    assert_eq!(message.text, "Add two");
    assert_eq!(read(web.join("notes.txt")), "notes\none\n");
    assert!(!web.join("added.txt").exists());
    // Both changed it, so it stays as the user has it.
    assert_eq!(read(web.join("api/main.rs")), "fn main() { mine() }\n");
    assert_eq!(read(web.join("README.md")), "one, mine\n");
    assert_eq!(git(web, "ls-files --stage"), index);
    let events = events(&fixture.service, &run).await;
    assert!(
        matches!(events.last(), Some(Event::Undone { .. })),
        "{events:?}"
    );

    // It comes back until something new is said.
    fixture.service.redo(&run.id).await.unwrap();
    assert_eq!(read(web.join("notes.txt")), "notes\none\ntwo\n");
    assert_eq!(read(web.join("added.txt")), "new\n");
    let again = fixture.service.undoing(&run.id).await.unwrap();
    fixture.service.undo(&run.id, again.from).await.unwrap();
    assert!(!web.join("added.txt").exists());

    fixture.say(&run, "Add three instead").await;
    let sent = fixture.last_sent();
    assert!(
        sent.contains("Add one") && sent.contains("Add three instead"),
        "{sent}"
    );
    assert!(
        !sent.contains("Add two") && !sent.contains("Added two"),
        "{sent}"
    );
    let redone = fixture.service.redo(&run.id).await.unwrap_err();
    assert!(redone.to_string().contains("Nothing to redo"), "{redone}");
}

#[tokio::test]
async fn several_turns_go_back_at_once() {
    let fixture = Fixture::new([
        shell("echo one >> notes.txt"),
        says("Added one."),
        shell("echo two >> notes.txt && echo new > added.txt"),
        says("Added two."),
    ])
    .await;
    let web = &fixture.web;
    let run = fixture.service.create_run(web, "gpt-test", "Add one");
    let run = run.await.unwrap();
    fixture.over(&run).await;
    fixture.say(&run, "Add two").await;

    let message = fixture.service.undo(&run.id, 1).await.unwrap();
    assert_eq!(message.text, "Add one");
    assert_eq!(read(web.join("notes.txt")), "notes\n");
    assert!(!web.join("added.txt").exists());
    assert_eq!(git(web, "status --short"), "");
    // Nothing is left to undo.
    let nothing = fixture.service.undoing(&run.id).await.unwrap_err();
    assert!(nothing.to_string().contains("Nothing to undo"), "{nothing}");
}

#[tokio::test]
async fn nothing_is_undone_while_the_agent_is_at_work() {
    let fixture = Fixture::new([shell("echo one >> notes.txt && sleep 4"), says("Done.")]).await;
    let web = &fixture.web;
    let run = fixture.service.create_run(web, "gpt-test", "Add one");
    let run = run.await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let refused = fixture.service.undo(&run.id, 1).await.unwrap_err();
    assert!(refused.to_string().contains("still at work"), "{refused}");
    fixture.over(&run).await;
    assert_eq!(read(web.join("notes.txt")), "notes\none\n");
}

#[tokio::test]
async fn a_turn_in_a_copy_goes_back_there_alone() {
    let fixture = Fixture::new([shell("echo two >> README.md"), says("Done.")]).await;
    let web = &fixture.web;
    let run =
        fixture
            .service
            .create_run_in_copy(web, &Start::Folder, "gpt-test", "Change it", |_| {});
    let run = run.await.unwrap();
    fixture.over(&run).await;
    let copy = PathBuf::from(&run.workspace);
    assert_eq!(read(copy.join("README.md")), "one\ntwo\n");
    fixture.service.undo(&run.id, 1).await.unwrap();
    assert_eq!(read(copy.join("README.md")), "one\n");
    assert_eq!(read(web.join("README.md")), "one\n");
}

#[tokio::test]
async fn in_a_folder_git_does_not_keep_only_the_conversation_goes_back() {
    let fixture = Fixture::new([shell("echo two >> plain.txt"), says("Done.")]).await;
    let plain = tempfile::tempdir().unwrap();
    write(plain.path().join("plain.txt"), "one\n");
    let run = fixture
        .service
        .create_run(plain.path(), "gpt-test", "Change it");
    let run = run.await.unwrap();
    fixture.over(&run).await;
    let undoing = fixture.service.undoing(&run.id).await.unwrap();
    assert!(!undoing.files_kept && undoing.files.is_empty());
    fixture.service.undo(&run.id, undoing.from).await.unwrap();
    assert_eq!(read(plain.path().join("plain.txt")), "one\ntwo\n");
}

#[tokio::test]
async fn what_another_run_changed_in_the_folder_at_the_same_time_stays() {
    let fixture = Fixture::new([
        shell("echo a >> notes.txt && echo a > mine.txt && sleep 3"),
        shell("echo b >> notes.txt"),
        says("B is done."),
        says("A is done."),
    ])
    .await;
    let web = &fixture.web;
    let first = fixture.service.create_run(web, "gpt-test", "Run A");
    let first = first.await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let second = fixture.service.create_run(web, "gpt-test", "Run B");
    let second = second.await.unwrap();
    fixture.over(&second).await;
    fixture.over(&first).await;

    let undoing = fixture.service.undoing(&first.id).await.unwrap();
    assert_eq!(undoing.files, ["mine.txt"]);
    assert_eq!(undoing.kept, ["notes.txt"]);
    let changes = fixture.service.changes(&first.id).await.unwrap();
    let notes = changes.files.iter().find(|file| file.path == "notes.txt");
    assert!(notes.unwrap().others, "{changes:?}");
    fixture.service.undo(&first.id, undoing.from).await.unwrap();
    assert!(!web.join("mine.txt").exists());
    assert_eq!(read(web.join("notes.txt")), "notes\na\nb\n");
}

#[tokio::test]
async fn nothing_is_undone_or_taken_back_while_another_run_works_in_the_folder() {
    let fixture = Fixture::new([
        shell("echo a >> notes.txt"),
        says("A is done."),
        shell("sleep 3"),
        says("B is done."),
    ])
    .await;
    let web = &fixture.web;
    let first = fixture.service.create_run(web, "gpt-test", "Run A");
    let first = first.await.unwrap();
    fixture.over(&first).await;
    let seen = fixture.service.changes(&first.id).await.unwrap().files;
    let second = fixture.service.create_run(web, "gpt-test", "Run B");
    let second = second.await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;

    let refused = fixture.service.undo(&first.id, 1).await.unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("Another run, “Run B”, is at work in this folder"),
        "{refused}"
    );
    let refused = fixture.service.take_back(&first.id, &seen[0], None).await;
    assert!(refused.unwrap_err().to_string().contains("Run B"));
    assert_eq!(read(web.join("notes.txt")), "notes\na\n");
    fixture.over(&second).await;
    fixture.service.undo(&first.id, 1).await.unwrap();
    assert_eq!(read(web.join("notes.txt")), "notes\n");
}
