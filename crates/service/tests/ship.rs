//! Committing a run's work and pushing it, with real Git repositories and a
//! bare one for the remote.
#![cfg(target_os = "macos")]

mod script;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use rig_core::http_client::DynHttpClient;
use rig_core::test_utils::MockHttpResponse;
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

fn git(folder: &Path, args: &str) -> String {
    let output = Command::new("git")
        .args(args.split_whitespace())
        .current_dir(folder)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    let said = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
    assert!(output.status.success(), "git {args}: {said}");
    said.trim_end().to_owned()
}

fn write(path: impl AsRef<Path>, text: &str) {
    std::fs::create_dir_all(path.as_ref().parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

struct Fixture {
    _root: TempDir,
    web: PathBuf,
    /// The remote it is a clone of.
    bare: PathBuf,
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
        let top = root.path().canonicalize().unwrap();
        let (web, bare) = (top.join("web"), top.join("web.git"));
        write(web.join("README.md"), "one\n");
        write(web.join("notes.txt"), "notes\n");
        git(&top, "init -q --bare -b main web.git");
        git(&web, "init -q -b main");
        git(&web, "config user.name Someone");
        git(&web, "config user.email someone@example.com");
        git(&web, "add -A");
        git(&web, "commit -qm one");
        git(&web, &format!("remote add origin {}", bare.display()));
        git(&web, "push -q -u origin main");
        git(&web, "switch -q -c feature");
        git(&web, "push -q -u origin feature");
        Self {
            _root: root,
            web,
            bare,
            service,
        }
    }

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
}

#[tokio::test]
async fn the_runs_work_is_committed_as_the_user_and_pushed_and_theirs_is_left() {
    let work = "echo more >> notes.txt && echo new > added.txt && echo two >> README.md";
    let fixture = Fixture::new([shell(work), says("Done.")]).await;
    let web = &fixture.web;
    // The user's own, from before the run, in a file the run changes too.
    write(web.join("README.md"), "one, mine\n");
    // Hooks do not run.
    write(web.join(".git/hooks/pre-commit"), "#!/bin/sh\ntouch ran\n");
    std::fs::set_permissions(
        web.join(".git/hooks/pre-commit"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let run = fixture.service.create_run(web, "gpt-test", "Write notes");
    let run = run.await.unwrap();
    fixture.over(&run).await;
    // And once it was done, in a file the run did not change.
    write(web.join("mine.txt"), "mine\n");

    let shipping = fixture.service.shipping(&run.id).await.unwrap();
    assert_eq!(shipping.branch.as_deref(), Some("feature"));
    assert_eq!(
        shipping.author.as_deref(),
        Some("Someone <someone@example.com>")
    );
    assert_eq!(shipping.changed, ["README.md", "added.txt", "notes.txt"]);
    assert_eq!(shipping.left, ["README.md"]);
    let remote = shipping.remote.clone().unwrap();
    assert_eq!((&*remote.name, &*remote.branch), ("origin", "feature"));
    assert_eq!(remote.urls, [fixture.bare.display().to_string()]);
    assert!(remote.follows && !shipping.signs);
    assert_eq!(shipping.ahead, Some(0));

    // Only what was shown is committed.
    let shown = ["added.txt".to_owned(), "notes.txt".to_owned()];
    let stale = fixture.service.commit(&run.id, "Notes", None, &shown[..1]);
    assert!(
        stale
            .await
            .unwrap_err()
            .to_string()
            .contains("changed since")
    );
    let message = "Write notes\n\nMore of them.";
    let commit = fixture.service.commit(&run.id, message, None, &shown);
    let commit = commit.await.unwrap();
    assert_eq!(git(web, "rev-parse HEAD"), commit);
    assert_eq!(
        git(web, "log -1 --format=%an|%s|%b"),
        "Someone|Write notes|More of them."
    );
    assert_eq!(
        git(web, "show --name-only --format= HEAD"),
        "added.txt\nnotes.txt"
    );
    // The user's change is theirs to commit, and nothing else is staged.
    assert_eq!(git(web, "status --short"), " M README.md\n?? mine.txt");
    assert!(!web.join("ran").exists());

    let shipping = fixture.service.shipping(&run.id).await.unwrap();
    assert_eq!(shipping.changed, ["README.md"]);
    assert_eq!(shipping.ahead, Some(1));
    let pushed = fixture.service.push(&run.id, &shipping).await.unwrap();
    assert_eq!((&*pushed.name, &*pushed.branch), ("origin", "feature"));
    assert_eq!(git(&fixture.bare, "rev-parse feature"), commit);
    let shipping = fixture.service.shipping(&run.id).await.unwrap();
    assert_eq!(shipping.ahead, Some(0));
    let again = fixture.service.commit(&run.id, "More", None, &[]);
    let again = again.await.unwrap_err();
    assert!(again.to_string().contains("Nothing"), "{again}");
}

#[tokio::test]
async fn a_copys_work_goes_on_a_branch_of_its_own_and_is_pushed() {
    let fixture = Fixture::new([shell("echo two >> notes.txt"), says("Done.")]).await;
    let web = &fixture.web;
    let run =
        fixture
            .service
            .create_run_in_copy(web, &Start::Folder, "gpt-test", "Write notes", |_| {});
    let run = run.await.unwrap();
    fixture.over(&run).await;
    let shipping = fixture.service.shipping(&run.id).await.unwrap();
    assert_eq!(shipping.branch, None);
    assert_eq!(shipping.changed, ["notes.txt"]);

    let shown = ["notes.txt".to_owned()];
    let commit = fixture
        .service
        .commit(&run.id, "Two notes", Some("notes"), &shown);
    let commit = commit.await.unwrap();
    assert_eq!(git(web, "log -1 --format=%s notes"), "Two notes");
    assert_eq!(git(web, "rev-parse notes"), commit);
    // The user's folder is as it was.
    assert_eq!(git(web, "status --short"), "");
    let shipping = fixture.service.shipping(&run.id).await.unwrap();
    assert_eq!(shipping.branch.as_deref(), Some("notes"));
    assert_eq!(shipping.ahead, None, "never pushed");
    fixture.service.push(&run.id, &shipping).await.unwrap();
    assert_eq!(git(&fixture.bare, "rev-parse notes"), commit);
}

/// A run in the folder with one change made and committed, and what it is
/// shown as then.
async fn committed(fixture: &Fixture) -> (Run, service::Shipping) {
    let run = fixture
        .service
        .create_run(&fixture.web, "gpt-test", "Notes");
    let run = run.await.unwrap();
    fixture.over(&run).await;
    let shown = fixture.service.shipping(&run.id).await.unwrap();
    let files = shown.changed.clone();
    let commit = fixture.service.commit(&run.id, "Notes", None, &files);
    commit.await.unwrap();
    let shipping = fixture.service.shipping(&run.id).await.unwrap();
    (run, shipping)
}

#[tokio::test]
async fn a_branch_that_follows_another_is_pushed_to_its_own_name() {
    let fixture = Fixture::new([shell("echo two >> notes.txt"), says("Done.")]).await;
    let web = &fixture.web;
    // It follows main there, as one made from it does.
    git(web, "switch -q -c topic origin/main");
    assert_eq!(git(web, "config branch.topic.merge"), "refs/heads/main");
    let (run, shipping) = committed(&fixture).await;
    let remote = shipping.remote.clone().unwrap();
    assert_eq!(remote.branch, "topic");
    assert_eq!(shipping.ahead, None, "topic is not there yet");
    let main = git(&fixture.bare, "rev-parse main");
    fixture.service.push(&run.id, &shipping).await.unwrap();
    assert_eq!(
        git(&fixture.bare, "rev-parse topic"),
        git(web, "rev-parse HEAD")
    );
    assert_eq!(git(&fixture.bare, "rev-parse main"), main);
}

#[tokio::test]
async fn a_push_goes_where_the_push_address_and_remote_say() {
    let fixture = Fixture::new([shell("echo two >> notes.txt"), says("Done.")]).await;
    let (web, top) = (&fixture.web, fixture.bare.parent().unwrap());
    git(top, "init -q --bare -b main pushed.git");
    let pushed = top.join("pushed.git");
    git(
        web,
        &format!("config remote.origin.pushurl {}", pushed.display()),
    );
    let (run, shipping) = committed(&fixture).await;
    let remote = shipping.remote.clone().unwrap();
    assert_eq!(remote.urls, [pushed.display().to_string()]);
    fixture.service.push(&run.id, &shipping).await.unwrap();
    assert_eq!(
        git(&pushed, "rev-parse feature"),
        git(web, "rev-parse HEAD")
    );
    assert_ne!(
        git(&fixture.bare, "rev-parse feature"),
        git(web, "rev-parse HEAD")
    );

    // To a fork of its own, from which no pull request is offered.
    git(top, "init -q --bare -b main fork.git");
    git(
        web,
        &format!("remote add fork {}", top.join("fork.git").display()),
    );
    git(web, "config remote.pushDefault fork");
    // Commits the user has Git sign, which a commit from here is not.
    git(web, "config commit.gpgsign true");
    let shipping = fixture.service.shipping(&run.id).await.unwrap();
    let remote = shipping.remote.unwrap();
    assert_eq!((&*remote.name, remote.follows), ("fork", false));
    assert!(shipping.signs);
}

#[tokio::test]
async fn what_is_pushed_is_what_was_shown_and_never_large_files_left_behind() {
    let fixture = Fixture::new([shell("echo two >> notes.txt"), says("Done.")]).await;
    let web = &fixture.web;
    let (run, shipping) = committed(&fixture).await;
    // The user commits more before they click.
    write(web.join("later.txt"), "later\n");
    git(web, "add later.txt");
    git(web, "commit -qm later");
    let refused = fixture.service.push(&run.id, &shipping).await.unwrap_err();
    assert!(
        refused.to_string().contains("changed since you looked"),
        "{refused}"
    );
    assert_ne!(
        git(&fixture.bare, "rev-parse feature"),
        git(web, "rev-parse HEAD")
    );

    // Files Git LFS keeps are only pointers here.
    write(
        web.join(".gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    );
    let pointer = "version https://git-lfs.github.com/spec/v1\n\
                   oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\n\
                   size 12345\n";
    write(web.join("big.bin"), pointer);
    git(web, "add .gitattributes big.bin");
    git(web, "commit -qm big");
    let shipping = fixture.service.shipping(&run.id).await.unwrap();
    let refused = fixture.service.push(&run.id, &shipping).await.unwrap_err();
    assert!(refused.to_string().contains("Git LFS"), "{refused}");
    assert_ne!(
        git(&fixture.bare, "rev-parse feature"),
        git(web, "rev-parse HEAD")
    );
}
