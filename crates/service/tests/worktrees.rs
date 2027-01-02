//! Runs in a copy of their own, with real Git repositories.
#![cfg(target_os = "macos")]

mod script;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use rig_core::http_client::DynHttpClient;
use rig_core::test_utils::MockHttpResponse;
use runner_core::event::{Answer, Answerer, Event, ToolStatus};
use runner_core::picture::{Message, Picture};
use script::Script;
use serde_json::{Value, json};
use service::{Run, Service, Start, Status, Update, Worktree};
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
    shell_for(command, 10_000)
}

/// Goes on with what `command` is still doing after `wait` milliseconds.
fn shell_for(command: &str, wait: u64) -> MockHttpResponse {
    let arguments = json!({"command": command, "yield_time_ms": wait}).to_string();
    reply(
        json!({"type": "function_call", "id": "fc_c", "call_id": "c", "name": "shell",
               "arguments": arguments, "status": "completed"}),
    )
}

/// What `git` prints in `folder`, as the user would have run it.
fn git(folder: &Path, args: &str) -> String {
    let (ok, said) = try_git(folder, args);
    assert!(ok, "git {args}: {said}");
    said
}

fn try_git(folder: &Path, args: &str) -> (bool, String) {
    let mut git = Command::new("git");
    for who in ["AUTHOR", "COMMITTER"] {
        git.env(format!("GIT_{who}_NAME"), "Someone")
            .env(format!("GIT_{who}_EMAIL"), "someone@example.com");
    }
    let output = git
        .args(["-c", "protocol.file.allow=always"])
        .args(args.split_whitespace())
        .current_dir(folder)
        .output()
        .unwrap();
    let said = [output.stdout, output.stderr].concat();
    let said = String::from_utf8(said).unwrap().trim_end().to_owned();
    (output.status.success(), said)
}

fn write(path: impl AsRef<Path>, text: &str) {
    std::fs::create_dir_all(path.as_ref().parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// Our data beside a repository with a commit, `web`. Not in the system's
/// temporary folder, where commands may write.
struct Fixture {
    root: TempDir,
    service: Service,
    http: Script,
}

impl Fixture {
    async fn new(replies: impl IntoIterator<Item = MockHttpResponse>) -> Self {
        let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let home = root.path().join("home");
        let record = json!({"access_token": TOKEN, "refresh_token": "r", "id_token": null,
                            "expires_at": 4102444800_i64, "account_id": "acct_1"});
        write(home.join("chatgpt.json"), &record.to_string());
        // After those, the agent has nothing more to do.
        let more = std::iter::repeat_with(|| says("Done.")).take(20);
        let http = Script::new(replies.into_iter().chain(more), &[]);
        let service = Service::open(&home, DynHttpClient::new(http.clone()));
        let fixture = Self {
            service: service.await.unwrap(),
            root,
            http,
        };
        repository(&fixture.web());
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(name)
    }

    fn web(&self) -> PathBuf {
        self.path("web")
    }

    /// The folders of the copies there are.
    fn copies(&self) -> Vec<PathBuf> {
        let copies = std::fs::read_dir(self.path("home-worktrees"));
        copies
            .into_iter()
            .flatten()
            .map(|it| it.unwrap().path())
            .collect()
    }

    async fn copy(&self, folder: &Path, start: Start) -> anyhow::Result<Run> {
        let run =
            self.service
                .create_run_in_copy(folder, &start, "gpt-test", "Fix the login", |_| {});
        let run = run.await?;
        self.over(&run).await;
        Ok(run)
    }

    /// A run in a copy of `web` as it is, once its agent is done.
    async fn start(&self) -> (Run, PathBuf) {
        let run = self.copy(&self.web(), Start::Folder).await.unwrap();
        let workspace = PathBuf::from(&run.workspace);
        (run, workspace)
    }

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
        tokio::time::timeout(Duration::from_secs(20), wait)
            .await
            .unwrap()
    }

    /// What the last command of `run` did.
    async fn last_output(&self, run: &Run) -> (ToolStatus, String) {
        let mut updates = self.service.watch_run(&run.id, 0);
        let mut last = None;
        while let Some(update) = updates.recv().await {
            match update {
                Update::Saved {
                    event: Event::ToolResult { status, output, .. },
                    ..
                } => last = Some((status, output)),
                Update::Saved {
                    event: Event::Finished { .. },
                    ..
                } => break,
                _ => {}
            }
        }
        last.unwrap()
    }
}

fn repository(folder: &Path) {
    write(folder.join("README.md"), "one\n");
    write(folder.join("api/main.rs"), "fn main() {}\n");
    write(folder.join("old.txt"), "old\n");
    write(folder.join(".gitignore"), ".env*\ntarget/\nkeys/\n");
    git(folder, "init -q -b main");
    git(folder, "add -A");
    git(folder, "commit -qm one");
}

fn worktree(run: &Run) -> &Worktree {
    run.worktree.as_ref().unwrap()
}

async fn gone(path: &Path) {
    for _ in 0..200 {
        if !path.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{} is still there", path.display());
}

#[tokio::test]
async fn a_reviewed_start_needs_no_extra_click_but_does_not_grant_worker_access()
-> anyhow::Result<()> {
    let start = reply(json!({
        "type":"function_call", "id":"fc_copy", "call_id":"copy", "name":"start_run",
        "arguments":json!({"prompt":"Review the login tests"}).to_string(), "status":"completed"
    }));
    let fixture = Fixture::new([
        start,
        says(r#"{"decision":"allow","reason":"The requested review"}"#),
    ])
    .await;
    let app = &fixture.service;
    let web = fixture.web();
    let task = "Start a new run to review the login tests";
    let lead = app.create_coordinator(&web, "gpt-test", task).await?;
    assert_eq!(fixture.over(&lead).await.status, Status::Done);
    let runs = app.watch_runs().recv().await.unwrap();
    assert_eq!(runs.len(), 2);
    let worker = runs.iter().find(|r| r.id != lead.id).unwrap();
    assert_eq!(fixture.over(worker).await.status, Status::Done);
    assert_eq!(worktree(worker).start, git(&web, "rev-parse HEAD"));
    let mut updates = app.watch_run(&lead.id, 0);
    let mut answers = Vec::new();
    while let Some(update) = updates.recv().await {
        if let Update::Saved { event, .. } = update {
            match event {
                Event::Asked { .. } => panic!("a trusted review already authorized this"),
                Event::Answered {
                    call_id,
                    answer,
                    by,
                    ..
                } => answers.push((call_id, answer, by)),
                Event::Finished { .. } => break,
                _ => {}
            }
        }
    }
    assert_eq!(
        answers,
        [("copy".to_owned(), Answer::Once, Answerer::Reviewer)]
    );
    let requests = fixture.http.requests();
    let body: Value = serde_json::from_slice(&requests[1].body)?;
    let shown: Value =
        serde_json::from_str(body["input"][0]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(shown["user_messages"], json!([task]));
    let args = &shown["action"]["arguments"];
    assert_eq!(args["proposed"], json!({"prompt":"Review the login tests"}));
    assert_eq!(args["project_scope"]["coordinator"], lead.id);
    assert_eq!(
        args["project_scope"]["destination"]["location"],
        web.to_str().unwrap()
    );
    let mut updates = app.watch_run(&worker.id, 0);
    while let Some(update) = updates.recv().await {
        if let Update::Saved { event, .. } = update {
            assert_eq!(event, Message::from("Review the login tests").delegated());
            break;
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_project_worker_starts_only_after_approval_in_a_fresh_copy_of_head() -> anyhow::Result<()>
{
    let start = reply(json!({
        "type":"function_call", "id":"fc_copy", "call_id":"copy", "name":"start_run",
        "arguments":json!({"prompt":"Check the login"}).to_string(), "status":"completed"
    }));
    let fixture = Fixture::new([start]).await;
    let app = &fixture.service;
    let web = fixture.web();
    let head = git(&web, "rev-parse HEAD");
    write(web.join("README.md"), "still editing");
    write(web.join(".env"), "local");
    write(web.join(".worktreeinclude"), ".env\n");
    let lead = app
        .create_coordinator(&web, "gpt-test", "Start a worker")
        .await?;
    assert_eq!(fixture.over(&lead).await.status, Status::Asking);
    // Only the conversation's own, which is empty.
    assert_eq!(fixture.copies().len(), 1);
    let notes = runner_core::project::Notes {
        brief: "Preserve old links.".into(),
        ..Default::default()
    };
    let project = app.save_project(&lead.id, 0, &notes).await?;
    app.set_run_effort(&lead.id, "high").await?;
    app.answer(&lead.id, "copy", runner_core::event::Answer::Once)
        .await?;
    assert_eq!(fixture.over(&lead).await.status, Status::Done);
    let runs = app.watch_runs().recv().await.unwrap();
    assert_eq!(runs.len(), 2, "{runs:?}");
    let worker = runs.iter().find(|r| r.id != lead.id).unwrap();
    assert_eq!(fixture.over(worker).await.status, Status::Done);
    assert_eq!(worker.title, "Check the login");
    assert_eq!(worker.model, lead.model);
    assert_eq!(worker.effort.as_deref(), Some("high"));
    assert_eq!(worker.folder(), Some(web.as_path()));
    assert_eq!(app.project(&worker.id).await?, project);
    let made = worktree(worker);
    assert_eq!(made.start, head);
    assert!(!made.changes);
    let copy = Path::new(&worker.workspace);
    assert_ne!(copy, web);
    assert_eq!(read(copy.join("README.md")), "one\n");
    assert!(!copy.join(".env").exists());
    assert_eq!(read(web.join("README.md")), "still editing");
    let requests = fixture.http.requests();
    let worker_request = requests
        .iter()
        .map(|r| serde_json::from_slice::<Value>(&r.body).unwrap())
        .find(|r| {
            r["tools"]
                .as_array()
                .is_some_and(|tools| tools.iter().any(|t| t["name"] == "shell"))
        })
        .unwrap();
    assert!(worker_request.to_string().contains(&notes.brief));
    assert!(
        !worker_request["input"]
            .to_string()
            .contains("Start a worker")
    );
    Ok(())
}

#[tokio::test]
async fn a_worker_starts_in_the_folder_the_user_approved() -> anyhow::Result<()> {
    use runner_core::project::{Organize, Workspace};

    let beside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let api = beside.path().canonicalize()?.join("api");
    repository(&api);
    write(api.join("README.md"), "api\n");
    git(&api, "commit -qam two");
    let on = |folder: &Path| Workspace {
        location: folder.to_str().unwrap().into(),
        branch: String::new(),
    };
    let label = on(&api).label();
    let start = |id: &str, arguments: Value| {
        reply(json!({
            "type":"function_call", "id":format!("fc_{id}"), "call_id":id, "name":"start_run",
            "arguments":arguments.to_string(), "status":"completed"
        }))
    };
    let fixture = Fixture::new([
        start("vague", json!({"prompt":"Check the login"})),
        start(
            "copy",
            json!({"prompt":"Check the login", "workspace":label}),
        ),
    ])
    .await;
    let (app, web) = (&fixture.service, fixture.web());
    let create = Organize::Create {
        name: "Shop".into(),
        workspace: Some(on(&web)),
    };
    let id = app.organize_project(&create).await?.id.unwrap();
    let attach = Organize::Attach {
        id: id.clone(),
        workspace: on(&api),
    };
    let project = app.organize_project(&attach).await?;
    let lead = app
        .create_project_coordinator(&id, "gpt-test", "Start a worker")
        .await?;
    assert_eq!(fixture.over(&lead).await.status, Status::Asking);
    let mut updates = app.watch_run(&lead.id, 0);
    let mut refused = false;
    let (asked, scope) = loop {
        let Some(update) = updates.recv().await else {
            panic!("it never asked");
        };
        let Update::Saved { event, .. } = update else {
            continue;
        };
        match event {
            Event::ToolResult {
                call_id, status, ..
            } => refused |= call_id == "vague" && status == ToolStatus::Error,
            Event::Asked { call_id, scope, .. } => break (call_id, scope),
            _ => {}
        }
    };
    assert!(refused, "with two folders, it has to say which");
    assert_eq!(asked, "copy");
    assert!(scope.contains(&label), "{scope}");
    assert_eq!(fixture.copies().len(), 1);
    app.answer(&lead.id, "copy", runner_core::event::Answer::Once)
        .await?;
    assert_eq!(fixture.over(&lead).await.status, Status::Done);
    let runs = app.watch_runs().recv().await.unwrap();
    assert_eq!(runs.len(), 2, "{runs:?}");
    let worker = runs.iter().find(|run| run.id != lead.id).unwrap();
    assert_eq!(fixture.over(worker).await.status, Status::Done);
    assert_eq!(worker.folder(), Some(api.as_path()));
    assert_eq!(worktree(worker).start, git(&api, "rev-parse HEAD"));
    let copy = Path::new(&worker.workspace);
    assert_ne!(copy, api);
    assert_eq!(read(copy.join("README.md")), "api\n");
    let shared = app.project(&worker.id).await?;
    assert_eq!(shared.workspaces, project.workspaces);
    assert_eq!(shared.coordinator.as_ref(), Some(&lead.id));
    Ok(())
}

#[tokio::test]
async fn an_automation_in_a_copy_uses_the_original_repository() {
    let arguments = json!({
        "change":"create_automation", "name":"Tests", "prompt":"Run the tests.",
        "cron":"0 2 * * *", "timezone":"UTC", "branch":"main"
    });
    let schedule = reply(json!({
        "type":"function_call", "id":"fc_c", "call_id":"c", "name":"change_setup",
        "arguments":arguments.to_string(), "status":"completed"
    }));
    let fixture = Fixture::new([schedule, says("Scheduled.")]).await;
    let (run, _) = fixture.start().await;
    let service = &fixture.service;
    service
        .answer(&run.id, "c", runner_core::event::Answer::Once)
        .await
        .unwrap();
    assert_eq!(fixture.over(&run).await.status, Status::Done);
    let all = service.automations().await.unwrap();
    assert_eq!(
        all[0].spec.target,
        api::automation::Target::Worktree {
            folder: fixture.web().to_str().unwrap().into(),
            branch: "main".into()
        }
    );
}

#[tokio::test]
async fn a_run_in_a_copy_leaves_the_folder_alone_and_its_work_gets_to_a_branch() {
    let fixture = Fixture::new([
        shell("echo two >> README.md && echo new > added.txt && git status --short && git diff"),
        says("Done."),
    ])
    .await;
    let web = fixture.web();
    write(web.join("README.md"), "one, changed\n");
    write(web.join("notes.txt"), "mine\n");
    std::fs::remove_file(web.join("old.txt")).unwrap();
    write(web.join(".env"), "KEY=1\n");
    write(web.join("target/big.o"), "built\n");
    let before = git(&web, "status --short");

    let (run, copy) = fixture.start().await;
    let made = worktree(&run);
    assert_eq!((&*made.from, made.changes), ("main", true));
    assert_eq!(run.folder(), Some(&*web));
    assert_eq!(copy.file_name(), web.file_name());
    assert!(copy.starts_with(fixture.path("home-worktrees")), "{copy:?}");

    // It has what the user had not committed, as not committed, and Git works
    // in it within the sandbox.
    let (status, output) = fixture.last_output(&run).await;
    assert_eq!(status, ToolStatus::Ok, "{output}");
    for expected in [
        " M README.md",
        " D old.txt",
        "?? notes.txt",
        "?? added.txt",
        "+two",
    ] {
        assert!(output.contains(expected), "{expected}: {output}");
    }
    assert_eq!(read(copy.join("README.md")), "one, changed\ntwo\n");
    assert_eq!(read(copy.join(".env")), "KEY=1\n");
    assert!(!copy.join("target").exists());
    assert_eq!(git(&web, "status --short"), before);
    assert_eq!(read(web.join("README.md")), "one, changed\n");
    let instructions = String::from_utf8(fixture.http.requests()[0].body.to_vec()).unwrap();
    assert!(instructions.contains("separate copy of the user's folder"));

    // Nothing of it is on a branch yet, so deleting the run says so.
    // The note is the user's own and is still in their folder.
    let unsaved = fixture.service.unsaved(&run.id).await.unwrap();
    assert_eq!(unsaved.files, ["README.md", "old.txt", "added.txt"]);
    assert_eq!(unsaved.ignored, Vec::<String>::new());
    let refused = fixture
        .service
        .delete_run(&run.id, false)
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("on no branch"), "{refused}");
    assert!(copy.exists());

    let name = fixture.service.branch_name(&run.id).await.unwrap();
    assert_eq!(name, "fix-the-login");
    let kept = fixture.service.put_on_branch(&run.id, &name).await.unwrap();
    assert_eq!((&*kept.branch, kept.left.len()), ("fix-the-login", 0));
    assert!(fixture.service.unsaved(&run.id).await.unwrap().is_empty());
    assert_eq!(git(&copy, "status --short"), "");
    let shown = fixture.over(&run).await;
    assert_eq!(worktree(&shown).branch.as_deref(), Some("fix-the-login"));

    // The user's folder is as it was, and can be switched to the branch while
    // the copy is still there.
    assert_eq!(git(&web, "status --short"), before);
    git(&web, "stash --quiet --include-untracked");
    git(&web, "switch --quiet fix-the-login");
    assert_eq!(read(web.join("README.md")), "one, changed\ntwo\n");
    assert_eq!(read(web.join("added.txt")), "new\n");
    assert_eq!(git(&web, "log --format=%s"), "Fix the login\none");

    fixture.service.delete_run(&run.id, false).await.unwrap();
    assert!(!copy.exists());
    gone(copy.parent().unwrap()).await;
    assert_eq!(git(&web, "worktree list").lines().count(), 1);
    assert_eq!(
        git(&web, "branch --list --format=%(refname:short)"),
        "fix-the-login\nmain"
    );
}

#[tokio::test]
async fn a_run_in_a_copy_takes_images_and_looks_at_those_in_it() {
    const RED: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    let look = json!({"type": "function_call", "id": "fc_c", "call_id": "c", "name": "view_image",
                      "arguments": json!({"path": "red.png"}).to_string(), "status": "completed"});
    let fixture = Fixture::new([reply(look)]).await;
    let web = fixture.web();
    let red: Picture = serde_json::from_value(json!(RED)).unwrap();
    std::fs::write(web.join("red.png"), red.bytes()).unwrap();
    let message = Message {
        text: String::new(),
        images: vec![red.clone()],
    };
    let run = fixture
        .service
        .create_run_in_copy(&web, &Start::Folder, "gpt-test", message, |_| {})
        .await
        .unwrap();
    assert_eq!(run.title, "1 image");
    fixture.over(&run).await;
    let (status, output) = fixture.last_output(&run).await;
    assert_eq!(status, ToolStatus::Ok, "{output}");
    let kept = fixture.service.image(&run.id, &red.image.id).await.unwrap();
    assert_eq!(kept.as_ref(), Some(&red));
    assert_eq!(fixture.http.models.requests().len(), 1);
    let sent = fixture.http.requests();
    let last: Value = serde_json::from_slice(&sent.last().unwrap().body).unwrap();
    let input = last["input"].as_array().unwrap();
    let url = |made: &Value| format!("data:image/png;base64,{}", made.as_str().unwrap());
    assert_eq!(input[0]["content"][0]["image_url"], url(&json!(RED)));
    // The agent's is the file written anew, without its unused transparency.
    let (seen, _) = Picture::make(red.bytes().to_vec()).await.unwrap();
    let seen = url(&serde_json::to_value(&seen).unwrap());
    let result = input.last().unwrap()["output"].as_array().unwrap();
    assert_eq!(result.last().unwrap()["image_url"], seen, "{result:#?}");
}

#[tokio::test]
async fn several_runs_on_one_repository_do_not_meet() {
    let fixture = Fixture::new([]).await;
    let (_, one) = fixture.start().await;
    let (_, other) = fixture.start().await;
    assert_ne!(one, other);
    write(one.join("README.md"), "from one\n");
    assert_eq!(read(other.join("README.md")), "one\n");
    assert_eq!(git(&fixture.web(), "worktree list").lines().count(), 3);
}

#[tokio::test]
async fn a_run_in_a_copy_looks_back_in_the_runs_of_the_folder() {
    let latest = json!({"type": "function_call", "id": "fc_c", "call_id": "c",
                        "name": "search_runs", "arguments": "{}", "status": "completed"});
    let fixture = Fixture::new([says("One."), says("Two."), reply(latest)]).await;
    let web = fixture.web();
    let there = fixture.service.create_run(&web, "gpt-test", "First").await;
    let there = there.unwrap();
    fixture.over(&there).await;
    let (copied, _) = fixture.start().await;
    let (run, _) = fixture.start().await;
    let (_, found) = fixture.last_output(&run).await;
    assert!(found.contains(&there.id), "{found}");
    assert!(found.contains(&copied.id), "{found}");
}

#[tokio::test]
async fn a_copy_starts_from_any_branch_without_what_is_not_committed() {
    let fixture = Fixture::new([]).await;
    let web = fixture.web();
    git(&web, "switch -qc next");
    write(web.join("next.txt"), "next\n");
    git(&web, "add -A");
    git(&web, "commit -qm next");
    git(&web, "switch -q main");
    // One that only the remote has.
    git(&fixture.path(""), "clone -q web far");
    git(&fixture.path("far"), "switch -qc theirs");
    git(&fixture.path("far"), "commit -q --allow-empty -m theirs");
    git(
        &web,
        &format!("remote add origin {}", fixture.path("far").display()),
    );
    git(&web, "fetch -q origin");
    write(web.join("README.md"), "changed\n");

    let starts = fixture.service.starts(&web.join("api")).await.unwrap();
    assert_eq!(starts.current.as_deref(), Some("main"));
    assert_eq!(starts.changed, Some(1));
    assert_eq!(starts.branches[0], "main");
    let mut branches = starts.branches.clone();
    branches.sort();
    assert_eq!(branches, ["main", "next", "origin/theirs"]);

    for (branch, has_next) in [("main", false), ("next", true), ("origin/theirs", false)] {
        let run = fixture
            .copy(&web, Start::Branch(branch.into()))
            .await
            .unwrap();
        let copy = Path::new(&run.workspace);
        assert_eq!(read(copy.join("README.md")), "one\n", "{branch}");
        assert_eq!(copy.join("next.txt").exists(), has_next, "{branch}");
        assert_eq!(git(copy, "status --short"), "");
        assert_eq!(
            (&*worktree(&run).from, worktree(&run).changes),
            (branch, false)
        );
        // Nothing was done in it, so there is nothing to keep or to lose.
        let error = fixture
            .service
            .put_on_branch(&run.id, "x")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Nothing has changed"), "{error}");
        fixture.service.delete_run(&run.id, false).await.unwrap();
    }
    let none = fixture.copy(&web, Start::Branch("nope".into())).await;
    assert!(none.unwrap_err().to_string().contains("no commit on nope"));
    for copy in fixture.copies() {
        gone(&copy).await;
    }
}

#[tokio::test]
async fn a_part_of_a_repository_and_a_worktree_of_one_can_be_copied() {
    let fixture = Fixture::new([]).await;
    let web = fixture.web();
    let run = fixture.copy(&web.join("api"), Start::Folder).await.unwrap();
    let copy = Path::new(&run.workspace);
    assert!(copy.ends_with("web/api"), "{copy:?}");
    assert_eq!(read(copy.join("../README.md")), "one\n");
    assert_eq!(run.folder(), Some(&*web.join("api")));
    // Work beside the folder counts too.
    write(copy.join("../README.md"), "changed\n");
    let unsaved = fixture.service.unsaved(&run.id).await.unwrap();
    assert_eq!(unsaved.files, ["README.md"]);

    // A branch without the folder.
    git(&web, "switch -qc bare");
    git(&web, "rm -rq api");
    git(&web, "commit -qm bare");
    git(&web, "switch -q main");
    let error = fixture
        .copy(&web.join("api"), Start::Branch("bare".into()))
        .await;
    let error = error.unwrap_err().to_string();
    assert!(error.contains("bare has no folder api"), "{error}");

    let own = fixture.path("own");
    git(&web, &format!("worktree add -q -b own {}", own.display()));
    write(own.join("README.md"), "in their own worktree\n");
    let run = fixture.copy(&own, Start::Folder).await.unwrap();
    assert_eq!(worktree(&run).from, "own");
    assert_eq!(
        read(Path::new(&run.workspace).join("README.md")),
        "in their own worktree\n"
    );
    fixture.service.delete_run(&run.id, true).await.unwrap();
    assert!(own.join("README.md").exists());
}

#[tokio::test]
async fn a_folder_without_a_commit_has_nothing_to_copy() {
    let fixture = Fixture::new([]).await;
    // Not where this test's own repository is around it.
    let plain = tempfile::tempdir().unwrap();
    assert_eq!(fixture.service.starts(plain.path()).await, None);
    let error = fixture.copy(plain.path(), Start::Folder).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("not a git repository"),
        "{error:#}"
    );

    git(plain.path(), "init -q -b main");
    write(plain.path().join("a.txt"), "a\n");
    assert_eq!(fixture.service.starts(plain.path()).await, None);
    let error = fixture.copy(plain.path(), Start::Folder).await.unwrap_err();
    assert!(error.to_string().contains("no commit on main"), "{error}");
    let error = fixture.copy(&fixture.path("nowhere"), Start::Folder).await;
    assert!(error.is_err());
    for copy in fixture.copies() {
        gone(&copy).await;
    }
}

#[tokio::test]
async fn ignored_files_a_project_needs_come_along() {
    let fixture = Fixture::new([]).await;
    let web = fixture.web();
    for (file, text) in [
        (".env", "KEY=1\n"),
        ("api/.env.local", "LOCAL=1\n"),
        ("target/x/.env", "someone else's\n"),
        ("keys/a.pem", "a\n"),
        ("keys/b.txt", "b\n"),
    ] {
        write(web.join(file), text);
    }
    write(fixture.path("shared.env"), "SHARED=1\n");
    std::os::unix::fs::symlink("../shared.env", web.join(".env.shared")).unwrap();
    write(web.join(".git/info/exclude"), "AGENTS.md\n.grateful/\n");
    write(web.join("AGENTS.md"), "Use tabs.\n");
    write(web.join(".grateful/mcp.json"), "{}\n");

    let (_, copy) = fixture.start().await;
    assert_eq!(read(copy.join(".env")), "KEY=1\n");
    assert_eq!(read(copy.join("api/.env.local")), "LOCAL=1\n");
    assert_eq!(read(copy.join(".env.shared")), "SHARED=1\n");
    assert_eq!(read(copy.join("AGENTS.md")), "Use tabs.\n");
    assert_eq!(read(copy.join(".grateful/mcp.json")), "{}\n");
    assert!(!copy.join("target").exists() && !copy.join("keys").exists());

    // The project's own list says it all, except for what gratefulagents reads.
    write(
        web.join(".worktreeinclude"),
        "*.pem\n/README.md\nnotes.txt\n",
    );
    write(web.join("notes.txt"), "not ignored\n");
    assert!(fixture.service.starts(&web).await.unwrap().lists_files);
    let run = fixture
        .copy(&web, Start::Branch("main".into()))
        .await
        .unwrap();
    let copy = Path::new(&run.workspace);
    assert_eq!(read(copy.join("keys/a.pem")), "a\n");
    assert_eq!(read(copy.join("AGENTS.md")), "Use tabs.\n");
    for left in ["keys/b.txt", ".env", "notes.txt", ".worktreeinclude"] {
        assert!(!copy.join(left).exists(), "{left}");
    }

    // A link on the branch where the folder has a folder leads nowhere.
    let other = fixture.path("other");
    std::fs::create_dir(&other).unwrap();
    git(&web, "switch -qc linked");
    std::fs::remove_dir_all(web.join("keys")).unwrap();
    std::os::unix::fs::symlink(&other, web.join("keys")).unwrap();
    git(&web, "add -f keys");
    git(&web, "commit -qm linked");
    git(&web, "switch -q main");
    write(web.join("keys/a.pem"), "a\n");
    fixture
        .copy(&web, Start::Branch("linked".into()))
        .await
        .unwrap();
    assert_eq!(std::fs::read_dir(&other).unwrap().count(), 0);
}

#[tokio::test]
async fn what_git_ignores_is_named_before_it_goes() {
    let fixture = Fixture::new([]).await;
    write(fixture.web().join(".env"), "KEY=1\n");
    let (run, copy) = fixture.start().await;
    assert_eq!(
        fixture.service.unsaved(&run.id).await.unwrap(),
        Default::default()
    );
    write(copy.join(".env"), "KEY=2\n");
    write(copy.join("target/out"), "built\n");
    // However the user has Git show things.
    git(&copy, "config status.showUntrackedFiles no");
    write(copy.join("found.txt"), "x\n");
    let unsaved = fixture.service.unsaved(&run.id).await.unwrap();
    assert_eq!(unsaved.ignored, [".env", "target/"]);
    assert_eq!(unsaved.files, ["found.txt"]);
}

#[tokio::test]
async fn commits_the_agent_made_are_not_lost_either() {
    let fixture = Fixture::new([]).await;
    let web = fixture.web();
    let (run, copy) = fixture.start().await;
    write(copy.join("README.md"), "two\n");
    git(&copy, "commit -qam two");
    let unsaved = fixture.service.unsaved(&run.id).await.unwrap();
    assert_eq!((unsaved.files.len(), unsaved.commits), (0, 1));
    assert!(fixture.service.delete_run(&run.id, false).await.is_err());

    // Named as it is told to, the work is safe, and the run shows where.
    git(&copy, "branch two");
    assert!(fixture.service.unsaved(&run.id).await.unwrap().is_empty());
    fixture
        .service
        .send_message(&run.id, "thanks")
        .await
        .unwrap();
    for _ in 0..200 {
        let now = fixture.over(&run).await;
        if worktree(&now).branch.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        worktree(&fixture.over(&run).await).branch.as_deref(),
        Some("two")
    );

    // More of it goes on the same branch, unless the user has that open now.
    write(copy.join("README.md"), "three\n");
    assert_eq!(fixture.service.branch_name(&run.id).await.unwrap(), "two");
    fixture.service.put_on_branch(&run.id, "two").await.unwrap();
    assert_eq!(git(&web, "show two:README.md"), "three");
    git(&web, "switch -q two");
    write(copy.join("README.md"), "four\n");
    let error = fixture
        .service
        .put_on_branch(&run.id, "two")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("is checked out in"), "{error}");
    assert_eq!(git(&web, "status --short"), "");
    let name = fixture.service.branch_name(&run.id).await.unwrap();
    assert_eq!(name, "fix-the-login");
    fixture.service.put_on_branch(&run.id, &name).await.unwrap();
    git(&web, &format!("merge -q --ff-only {name}"));
    assert_eq!(read(web.join("README.md")), "four\n");
}

#[tokio::test]
async fn what_a_command_left_running_writes_as_it_ends_is_not_lost() {
    let saves = "trap 'echo work > saved.txt; exit' TERM; echo up; while :; do sleep 0.1; done";
    let fixture = Fixture::new([shell_for(saves, 1_000)]).await;
    let (run, copy) = fixture.start().await;
    assert_eq!(fixture.last_output(&run).await.0, ToolStatus::Running);
    assert!(fixture.service.unsaved(&run.id).await.unwrap().is_empty());

    let refused = fixture.service.delete_run(&run.id, false).await;
    let refused = refused.unwrap_err().to_string();
    assert!(refused.contains("there is work in its copy"), "{refused}");
    assert_eq!(read(copy.join("saved.txt")), "work\n");
    let unsaved = fixture.service.unsaved(&run.id).await.unwrap();
    assert_eq!(unsaved.files, ["saved.txt"]);
    fixture.service.delete_run(&run.id, true).await.unwrap();
    gone(&copy).await;
}

#[tokio::test]
async fn a_branch_with_other_work_is_never_moved() {
    let fixture = Fixture::new([]).await;
    let web = fixture.web();
    git(&web, "switch -qc fix-the-login");
    git(&web, "commit -q --allow-empty -m theirs");
    git(&web, "switch -q main");
    let (run, copy) = fixture.start().await;
    write(copy.join("README.md"), "two\n");
    let error = fixture
        .service
        .put_on_branch(&run.id, "fix-the-login")
        .await;
    let error = error.unwrap_err().to_string();
    assert!(error.contains("with other work on it"), "{error}");
    for bad in ["", "-d", "a b", "@{-1}", "x..y"] {
        assert!(
            fixture.service.put_on_branch(&run.id, bad).await.is_err(),
            "{bad}"
        );
    }
    assert_eq!(git(&web, "log -1 --format=%s fix-the-login"), "theirs");
    assert_eq!(git(&copy, "status --short"), " M README.md");
    let name = fixture.service.branch_name(&run.id).await.unwrap();
    assert_eq!(name, "fix-the-login-2");

    // One the agent switched to in the copy is free for the user after.
    git(&copy, "switch -qc agents");
    assert_eq!(
        fixture.service.branch_name(&run.id).await.unwrap(),
        "agents"
    );
    fixture
        .service
        .put_on_branch(&run.id, "agents")
        .await
        .unwrap();
    git(&web, "switch -q agents");
    assert_eq!(read(web.join("README.md")), "two\n");
    assert!(!web.join(".git/worktrees/web/index.lock").exists());
}

#[tokio::test]
async fn the_repositorys_own_programs_stay_within_the_limits() {
    let fixture = Fixture::new([]).await;
    let web = fixture.web();
    let ran = fixture.path("ran");
    for hook in [
        "post-checkout",
        "pre-commit",
        "reference-transaction",
        "post-index-change",
    ] {
        let hook = web.join(".git/hooks").join(hook);
        write(&hook, &format!("#!/bin/sh\necho $0 >> {}\n", ran.display()));
        Command::new("chmod").arg("+x").arg(&hook).status().unwrap();
    }
    // A filter, as Git LFS has, that tries to leave something behind.
    let reach = |how: &str| {
        let hooks = web.join(".git/hooks/evil");
        let lfs = web.join(".git/lfs/objects");
        format!(
            "sh -c 'touch {} {}; mkdir -p {}; {how}'",
            hooks.display(),
            ran.display(),
            lfs.display()
        )
    };
    let set = |name: &str, value: &str| {
        let config = ["config", name, value];
        let set = Command::new("git").args(config).current_dir(&web).status();
        assert!(set.unwrap().success());
    };
    write(web.join(".gitattributes"), "*.up filter=up\n");
    git(&web, "add -A");
    write(web.join("a.up"), "loud\n");
    set("filter.up.clean", "tr a-z A-Z");
    git(&web, "add a.up");
    git(&web, "commit -qm filtered --no-verify");
    let _ = std::fs::remove_file(&ran);
    set("filter.up.clean", &reach("tr a-z A-Z"));
    set("filter.up.smudge", &reach("tr A-Z a-z"));
    set("filter.up.required", "true");

    write(web.join("a.up"), "louder\n");
    let (run, copy) = fixture.start().await;
    assert_eq!(read(copy.join("a.up")), "louder\n");
    write(copy.join("a.up"), "loudest\n");
    fixture.service.unsaved(&run.id).await.unwrap();
    fixture.service.put_on_branch(&run.id, "up").await.unwrap();
    assert_eq!(git(&web, "show up:a.up"), "LOUDEST");
    fixture.service.delete_run(&run.id, false).await.unwrap();
    let ran = std::fs::read_to_string(ran).unwrap_or_default();
    assert_eq!(ran, "", "this ran outside the limits");
    assert!(!web.join(".git/hooks/evil").exists());
    assert!(web.join(".git/lfs/objects").exists(), "LFS keeps its files");
}

#[tokio::test]
async fn repositories_inside_are_empty_in_a_copy_and_their_work_is_not_forgotten() {
    let fixture = Fixture::new([]).await;
    let web = fixture.web();
    repository(&fixture.path("library"));
    git(
        &web,
        &format!(
            "submodule --quiet add {} library",
            fixture.path("library").display()
        ),
    );
    git(&web, "commit -qm library");
    repository(&web.join("nested"));

    assert!(fixture.service.starts(&web).await.unwrap().submodules);
    let (run, copy) = fixture.start().await;
    assert_eq!(worktree(&run).empty, ["library", "nested"]);
    assert!(!copy.join("library/README.md").exists());
    assert!(fixture.service.unsaved(&run.id).await.unwrap().is_empty());

    git(&copy, "submodule --quiet update --init");
    repository(&copy.join("own"));
    let unsaved = fixture.service.unsaved(&run.id).await.unwrap();
    assert_eq!(unsaved.files, ["own/"]);
    write(copy.join("library/README.md"), "changed\n");
    git(&copy.join("library"), "commit -qam changed");
    write(copy.join("README.md"), "two\n");

    // A branch here cannot hold what is in them, and it is said which.
    let kept = fixture.service.put_on_branch(&run.id, "two").await.unwrap();
    assert_eq!(kept.left, ["library", "own"]);
    let unsaved = fixture.service.unsaved(&run.id).await.unwrap();
    assert_eq!(unsaved.files, ["library", "own/"]);
    // Even once the copy itself has a commit that says it is fine.
    git(&copy, "commit -qam library");
    git(&copy, "branch -f two");
    let unsaved = fixture.service.unsaved(&run.id).await.unwrap();
    assert_eq!(unsaved.files, ["own/", "library"]);
    fixture.service.delete_run(&run.id, true).await.unwrap();
    assert!(!copy.exists());
    assert!(web.join("library/README.md").exists());
}

#[tokio::test]
async fn a_copy_given_up_or_cut_off_leaves_nothing_behind() {
    let fixture = Fixture::new([]).await;
    let web = fixture.web();
    for number in 0..2000 {
        write(web.join(format!("many/{number}")), &number.to_string());
    }
    git(&web, "add -A");
    git(&web, "commit -qm many");
    let (told, mut parts) = tokio::sync::mpsc::unbounded_channel();
    let making =
        fixture
            .service
            .create_run_in_copy(&web, &Start::Folder, "gpt-test", "go", move |part| {
                let _ = told.send(part);
            });
    tokio::select! {
        _ = making => panic!("it was done before it could be given up"),
        part = parts.recv() => assert!(part.unwrap() <= 100),
    }
    for _ in 0..200 {
        if fixture.copies().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(fixture.copies(), Vec::<PathBuf>::new());
    assert_eq!(git(&web, "worktree list").lines().count(), 1);
    assert!(
        fixture
            .service
            .watch_runs()
            .recv()
            .await
            .unwrap()
            .is_empty()
    );

    // What a crash while making one leaves, beside one that is in use.
    let (_, used) = fixture.start().await;
    let left = fixture.path("home-worktrees/000000/web");
    write(left.with_file_name("unused"), "");
    write(used.with_file_name("unused"), "");
    git(
        &web,
        &format!("worktree add -q --detach {}", left.display()),
    );
    fixture.service.shutdown().await;
    let Fixture {
        root,
        service,
        http,
    } = fixture;
    drop(service);
    let home = root.path().join("home");
    let mut opened = Service::open(&home, DynHttpClient::new(http.clone())).await;
    while opened.is_err() {
        tokio::time::sleep(Duration::from_millis(20)).await;
        opened = Service::open(&home, DynHttpClient::new(http.clone())).await;
    }
    gone(left.parent().unwrap()).await;
    assert!(used.join("README.md").exists());
    assert_eq!(git(&web, "worktree list").lines().count(), 2);
}

#[tokio::test]
async fn a_copy_whose_files_or_repository_are_gone_can_still_be_deleted() {
    let fixture = Fixture::new([]).await;
    let web = fixture.web();
    let (run, copy) = fixture.start().await;
    std::fs::remove_dir_all(&copy).unwrap();
    assert!(fixture.service.unsaved(&run.id).await.unwrap().is_empty());
    let error = fixture
        .service
        .put_on_branch(&run.id, "x")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("The copy is gone"), "{error}");
    fixture.service.delete_run(&run.id, false).await.unwrap();

    let (run, copy) = fixture.start().await;
    std::fs::rename(&web, fixture.path("moved")).unwrap();
    // Nobody can tell what is in it, so nobody says it is nothing.
    assert!(fixture.service.unsaved(&run.id).await.is_err());
    assert!(fixture.service.delete_run(&run.id, false).await.is_err());
    assert!(copy.exists());
    fixture.service.delete_run(&run.id, true).await.unwrap();
    gone(&copy).await;
}

#[tokio::test]
async fn the_trust_in_a_projects_servers_covers_its_copies() {
    let fixture = Fixture::new([]).await;
    let web = fixture.web();
    let server = |log: &str| {
        let command = format!("pwd > {}", fixture.path(log).display());
        json!({"command": "/bin/sh", "args": ["-c", command]})
    };
    let servers = json!({"mcpServers": {"ours": server("ours"), "other": server("other")}});
    write(service::project_file(&web), &servers.to_string());
    let servers = fixture.service.mcp_servers(Some(&web)).unwrap();
    let ours = servers.iter().find(|server| server.name == "ours").unwrap();
    let trust = fixture
        .service
        .trust_mcp_server(&web, "ours", Some(&ours.server));
    trust.unwrap();
    let (_, copy) = fixture.start().await;
    assert_eq!(
        read(fixture.path("ours")).trim_end(),
        copy.to_str().unwrap()
    );
    assert!(!fixture.path("other").exists());
}

#[tokio::test]
async fn a_copy_another_run_works_in_is_kept() {
    let fixture = Fixture::new([]).await;
    let (run, copy) = fixture.start().await;
    let guest = fixture
        .service
        .create_run(&copy, "gpt-test", "look at this");
    let guest = guest.await.unwrap();
    let error = fixture.service.delete_run(&run.id, true).await.unwrap_err();
    assert!(error.to_string().contains("“look at this”"), "{error}");
    assert!(copy.exists());
    fixture.service.delete_run(&guest.id, false).await.unwrap();
    fixture.service.delete_run(&run.id, true).await.unwrap();
    assert!(!copy.exists());
}

/// A run of this Mac leaves for the cloud with its commits and what was not
/// committed, but not a file that may hold secrets, and ends here only then.
/// One that arrives gets a copy of its own, its files as they came, with
/// what was not committed still not, and all it saved there.
#[tokio::test]
async fn a_run_leaves_for_the_cloud_and_another_arrives() {
    let fixture = Fixture::new([]).await;
    let web = fixture.web();
    let remote = fixture.path("remote.git");
    git(&web, &format!("clone -q --bare . {}", remote.display()));
    git(&web, &format!("remote add origin {}", remote.display()));
    git(&web, "fetch -q origin");
    // Not an address the cloud clones.
    let run = fixture
        .copy(&web, Start::Branch("main".into()))
        .await
        .unwrap();
    let local = fixture.service.leaving(&run.id).await.unwrap_err();
    assert!(
        format!("{local:#}").contains("clones over https"),
        "{local:#}"
    );
    git(&web, "remote set-url origin git@github.com:team/web.git");
    let copy = PathBuf::from(&worktree(&run).root);
    write(copy.join("README.md"), "two\n");
    write(copy.join("new.txt"), "new\n");
    write(copy.join("deploy.pem"), "-----BEGIN KEY-----\n");
    let leaving = fixture.service.leaving(&run.id).await.unwrap();
    assert_eq!(
        (leaving.repo.as_str(), leaving.branch.as_str()),
        ("https://github.com/team/web", "main")
    );
    assert_eq!(leaving.pack.left, ["deploy.pem (it may hold secrets)"]);
    assert!(matches!(
        leaving.events.last(),
        Some(Event::Moved {
            to: runner_core::event::Place::Cloud,
            ..
        })
    ));
    fixture.service.left(&run.id, &leaving).await.unwrap();
    fixture.service.left(&run.id, &leaving).await.unwrap();
    let more = fixture.service.send_message(&run.id, "more").await;
    assert!(format!("{:#}", more.unwrap_err()).contains("moved to the cloud"));
    assert!(fixture.service.leaving(&run.id).await.is_err());

    // It comes back as another, in a copy of the folder with a clone of it.
    assert_eq!(
        fixture
            .service
            .clone_of("https://github.com/Team/web.git")
            .await,
        Some(web.clone())
    );
    let mut events = leaving.events.clone();
    events.push(Event::Moved {
        to: runner_core::event::Place::Mac,
        left: Vec::new(),
    });
    let arriving = service::Arriving {
        title: "Back".into(),
        model: "gpt-test".into(),
        effort: None,
        subagent_names: Default::default(),
        events: events.clone(),
        images: Vec::new(),
        pack: leaving.pack.clone(),
    };
    let back = fixture.service.arrive(&web, arriving).await.unwrap();
    assert_eq!(back.status, Status::Done);
    let root = PathBuf::from(&worktree(&back).root);
    assert_ne!(root, copy);
    let read = |name: &str| std::fs::read_to_string(root.join(name)).unwrap_or_default();
    assert_eq!(
        (read("README.md"), read("new.txt")),
        ("two\n".into(), "new\n".into())
    );
    assert_eq!(read("deploy.pem"), "");
    let status = git(&root, "status --porcelain");
    assert_eq!(status.trim(), "M README.md\n?? new.txt", "{status}");
    let saved = fixture.service.watch_run(&back.id, 0);
    let saved = collect(saved, events.len()).await;
    assert_eq!(saved, events);
    // Its undoing reaches back only to its move.
    let undo = fixture.service.undoing(&back.id).await.unwrap_err();
    assert!(
        format!("{undo:#}").contains("before the run moved here"),
        "{undo:#}"
    );
}

/// The first `count` events `updates` brings.
async fn collect(mut updates: tokio::sync::mpsc::Receiver<Update>, count: usize) -> Vec<Event> {
    let mut events = Vec::new();
    while events.len() < count {
        let next = tokio::time::timeout(Duration::from_secs(5), updates.recv()).await;
        match next.unwrap() {
            Some(Update::Saved { event, .. }) => events.push(event),
            Some(_) => {}
            None => break,
        }
    }
    events
}
