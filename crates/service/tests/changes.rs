//! What runs change, seen and taken back, with real Git repositories.
#![cfg(target_os = "macos")]

mod script;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use rig_core::http_client::DynHttpClient;
use rig_core::test_utils::MockHttpResponse;
use runner_core::changes::Changed;
use script::Script;
use serde_json::{Value, json};
use service::{Run, Service, Start, Status};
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

/// What `git` prints in `folder`, as the user would have run it.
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

/// Twenty numbered lines.
fn numbered() -> String {
    (1..=20).map(|n| format!("line {n}\n")).collect()
}

/// Our data beside a repository with a commit, `web`, outside the system's
/// temporary folder, where commands may write.
struct Fixture {
    root: TempDir,
    service: Service,
}

impl Fixture {
    async fn new(replies: impl IntoIterator<Item = MockHttpResponse>) -> Self {
        let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let home = root.path().join("home");
        let record = json!({"access_token": TOKEN, "refresh_token": "r", "id_token": null,
                            "expires_at": 4102444800_i64, "account_id": "acct_1"});
        write(home.join("chatgpt.json"), &record.to_string());
        let more = std::iter::repeat_with(|| says("Done.")).take(20);
        let http = Script::new(replies.into_iter().chain(more), &[]);
        let service = Service::open(&home, DynHttpClient::new(http))
            .await
            .unwrap();
        let fixture = Self { root, service };
        let web = fixture.web();
        write(web.join("README.md"), "one\n");
        write(web.join("api/main.rs"), "fn main() {}\n");
        write(web.join("old.txt"), "old\n");
        write(web.join("notes.txt"), &numbered());
        write(web.join(".gitignore"), "target/\n");
        git(&web, "init -q -b main");
        git(&web, "add -A");
        git(&web, "commit -qm one");
        fixture
    }

    fn web(&self) -> PathBuf {
        self.root.path().canonicalize().unwrap().join("web")
    }

    /// `run` once its agent is done.
    async fn over(&self, run: &Run) -> Run {
        let mut runs = self.service.watch_runs();
        let wait = async {
            loop {
                let runs = runs.recv().await.unwrap();
                let now = runs.into_iter().find(|now| now.id == run.id).unwrap();
                if now.status != Status::Running {
                    return now;
                }
            }
        };
        let run = tokio::time::timeout(Duration::from_secs(20), wait).await;
        let run = run.unwrap();
        // Its last moment is kept as its agent ends.
        for _ in 0..500 {
            if !self.service.at_work(&run.id).await.unwrap() {
                return run;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the agent is still at work");
    }

    async fn files(&self, run: &Run) -> Vec<Changed> {
        self.service.changes(&run.id).await.unwrap().files
    }
}

/// A file no run changed.
fn nothing() -> Changed {
    Changed {
        path: "none".into(),
        lines: None,
        was: true,
        is: true,
        now: String::new(),
        others: false,
        patch: None,
    }
}

fn file<'a>(files: &'a [Changed], path: &str) -> &'a Changed {
    let found = files.iter().find(|file| file.path == path);
    found.unwrap_or_else(|| panic!("{path} is not in {files:?}"))
}

const WORK: &str = "sed -i '' -e 's/^line 2$/LINE 2/' -e 's/^line 18$/LINE 18/' notes.txt && \
                    echo two >> README.md && echo new > added.txt && rm old.txt && \
                    mkdir -p target && echo built > target/app";

#[tokio::test]
async fn what_a_run_changed_is_all_shown_and_none_of_what_was_there_before() {
    let fixture = Fixture::new([shell(WORK), says("Done.")]).await;
    let web = fixture.web();
    // The user's own, from before the run, staged and not.
    write(web.join("README.md"), "one, mine\n");
    git(&web, "add README.md");
    write(web.join("api/main.rs"), "fn main() { mine() }\n");
    let index = git(&web, "ls-files --stage");

    let run = fixture
        .service
        .create_run(&web, "gpt-test", "Change things");
    let run = fixture.over(&run.await.unwrap()).await;
    let files = fixture.files(&run).await;
    let paths: Vec<&str> = files.iter().map(|file| &*file.path).collect();
    assert_eq!(paths, ["README.md", "added.txt", "notes.txt", "old.txt"]);
    let readme = file(&files, "README.md");
    assert_eq!(readme.lines, Some((1, 0)));
    assert!(
        readme
            .patch
            .as_ref()
            .unwrap()
            .contains(" one, mine\n+two\n")
    );
    let added = file(&files, "added.txt");
    assert_eq!((added.was, added.is), (false, true));
    let old = file(&files, "old.txt");
    assert_eq!((old.was, old.is, old.lines), (true, false, Some((0, 1))));
    let notes = file(&files, "notes.txt");
    assert_eq!(notes.lines, Some((2, 2)));
    assert!(files.iter().all(|file| !file.others));
    // Keeping them touched neither the user's index nor any branch.
    assert_eq!(git(&web, "ls-files --stage"), index);
    assert_eq!(git(&web, "for-each-ref").lines().count(), 1);

    // What the user does once the run is idle is theirs.
    write(web.join("api/main.rs"), "fn main() { mine(); again() }\n");
    write(web.join("added.txt"), "new, and mine\n");
    let files = fixture.files(&run).await;
    assert!(file(&files, "api/main.rs").others);
    assert!(file(&files, "added.txt").others);
    assert!(!file(&files, "notes.txt").others);
}

#[tokio::test]
async fn a_file_or_a_part_of_one_goes_back_to_how_it_was_when_the_run_started() {
    let fixture = Fixture::new([shell(WORK), says("Done.")]).await;
    let web = fixture.web();
    write(web.join("README.md"), "one, mine\n");
    git(&web, "add README.md");
    let index = git(&web, "ls-files --stage");
    let run = fixture
        .service
        .create_run(&web, "gpt-test", "Change things");
    let run = fixture.over(&run.await.unwrap()).await;
    let files = fixture.files(&run).await;
    let take_back = async |path: &str, part| {
        let files = fixture.files(&run).await;
        let seen = file(&files, path).clone();
        fixture.service.take_back(&run.id, &seen, part).await
    };

    // The second part of notes.txt, and the first stays.
    take_back("notes.txt", Some(1)).await.unwrap();
    let notes = read(web.join("notes.txt"));
    assert!(
        notes.contains("LINE 2\n") && notes.contains("\nline 18\n"),
        "{notes}"
    );
    // What was seen before that is not so any more.
    let stale = file(&files, "notes.txt").clone();
    let refused = fixture.service.take_back(&run.id, &stale, Some(0)).await;
    assert!(refused.unwrap_err().to_string().contains("changed since"));
    assert_eq!(read(web.join("notes.txt")), notes);

    take_back("old.txt", None).await.unwrap();
    assert_eq!(read(web.join("old.txt")), "old\n");
    take_back("added.txt", None).await.unwrap();
    assert!(!web.join("added.txt").exists());
    // As it was when the run started: with the user's change from before.
    take_back("README.md", None).await.unwrap();
    assert_eq!(read(web.join("README.md")), "one, mine\n");
    take_back("notes.txt", Some(0)).await.unwrap();
    assert_eq!(read(web.join("notes.txt")), numbered());

    assert!(fixture.files(&run).await.is_empty());
    assert_eq!(git(&web, "ls-files --stage"), index);
    // What Git ignores is not the run's to take back, and stays.
    assert_eq!(read(web.join("target/app")), "built\n");
    // Nothing outside the folder is a file of the run's.
    let mut outside = nothing();
    outside.path = "../web/README.md".into();
    assert!(
        fixture
            .service
            .take_back(&run.id, &outside, None)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_run_that_only_just_started_has_changed_nothing_yet() {
    let work = shell("sleep 1 && echo two >> README.md");
    let fixture = Fixture::new([work, says("Done.")]).await;
    let web = fixture.web();
    let run = fixture.service.create_run(&web, "gpt-test", "Change it");
    let run = run.await.unwrap();
    // Its agent did not set to work yet, which is when its files are kept.
    assert!(fixture.files(&run).await.is_empty());
    let run = fixture.over(&run).await;
    assert_eq!(fixture.files(&run).await.len(), 1);
}

#[tokio::test]
async fn a_run_in_a_copy_shows_and_takes_back_its_own_work_there() {
    let fixture = Fixture::new([shell("echo two >> README.md"), says("Done.")]).await;
    let web = fixture.web();
    let run =
        fixture
            .service
            .create_run_in_copy(&web, &Start::Folder, "gpt-test", "Change it", |_| {});
    let run = fixture.over(&run.await.unwrap()).await;
    let files = fixture.files(&run).await;
    let [readme] = &files[..] else {
        panic!("{files:?}");
    };
    assert_eq!((&*readme.path, readme.lines), ("README.md", Some((1, 0))));
    let copy = PathBuf::from(&run.workspace);
    fixture
        .service
        .take_back(&run.id, readme, None)
        .await
        .unwrap();
    assert_eq!(read(copy.join("README.md")), "one\n");
    assert_eq!(read(web.join("README.md")), "one\n");
}

#[tokio::test]
async fn a_folder_git_does_not_keep_says_why_nothing_can_be_shown() {
    let fixture = Fixture::new([]).await;
    let web = fixture.web();
    let plain = tempfile::tempdir().unwrap();
    let ignored = web.join("target/site");
    std::fs::create_dir_all(&ignored).unwrap();
    for folder in [plain.path(), &ignored] {
        let run = fixture.service.create_run(folder, "gpt-test", "Look");
        let run = fixture.over(&run.await.unwrap()).await;
        let why = fixture.service.changes(&run.id).await.unwrap_err();
        assert!(
            why.to_string().contains("Git does not keep the files"),
            "{why}"
        );
    }
    // Nothing of what it ignores went into the repository's history.
    assert!(
        !web.join(".git/objects/pack")
            .read_dir()
            .unwrap()
            .any(|_| true)
    );
}
