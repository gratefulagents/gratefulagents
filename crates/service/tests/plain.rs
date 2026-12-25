//! Runs for which the user chose no folder.
#![cfg(target_os = "macos")]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use common::{Ask, Brain, Who, call, finished, reply, result, runs, saved, says, sign_in};
use rig_core::http_client::DynHttpClient;
use rig_core::test_utils::MockHttpResponse;
use runner_core::event::{Answer, Event, ToolStatus};
use serde_json::json;
use service::{Run, Service, Status, Update};
use tempfile::TempDir;

/// Our data in a repository, as all of a user's home can be in one with their
/// settings. Not in the system's temporary folder, where commands may write.
struct Fixture {
    root: TempDir,
    brain: Brain,
    service: Service,
}

impl Fixture {
    async fn new(answers: impl Fn(&Ask) -> MockHttpResponse + Send + Sync + 'static) -> Self {
        let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        git(root.path(), &["init", "-q"]);
        let home = root.path().join("home");
        std::fs::create_dir(&home).unwrap();
        sign_in(&home);
        let brain = Brain::new(move |ask| (Duration::ZERO, answers(ask)));
        let service = Service::open(&home, DynHttpClient::new(brain.clone()));
        Self {
            service: service.await.unwrap(),
            root,
            brain,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(name)
    }

    /// A run without a folder, and the one it works in.
    async fn start(&self, prompt: &str) -> (Run, PathBuf) {
        let run = self.service.create_plain_run("gpt-test", prompt);
        let run = run.await.unwrap();
        let folder = run.workspace.clone().into();
        (run, folder)
    }

    /// Wait until `run` is not at work, and say how it is then.
    async fn over(&self, run: &Run) -> Status {
        let mut runs = self.service.watch_runs();
        let wait = async {
            loop {
                let runs = runs.recv().await.unwrap();
                let now = runs.iter().find(|now| now.id == run.id).unwrap();
                if now.status != Status::Running {
                    return now.status;
                }
            }
        };
        let limit = Duration::from_secs(20);
        tokio::time::timeout(limit, wait).await.unwrap()
    }
}

fn git(folder: &Path, args: &[&str]) -> String {
    let output = Command::new("git").args(args).current_dir(folder).output();
    let output = output.unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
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
async fn a_run_without_a_folder_has_an_empty_one_that_goes_with_it() {
    let fixture = Fixture::new(|ask| match ask.results {
        0 => runs("c1", "ls -A; mkdir out; echo hi > note.txt; ls"),
        _ => says("Done."),
    })
    .await;
    let service = &fixture.service;
    let (run, folder) = fixture.start("Write a note").await;
    assert_eq!((run.folder(), &run.worktree), (None, &None));
    let made = fixture.path("home-worktrees");
    assert!(folder.starts_with(made), "{folder:?}");
    let updates = finished(service, &run).await;
    let (status, output) = result(&saved(&updates), "c1");
    let listed = "note.txt\nout\n[exit status: 0]";
    assert_eq!((status, output), (ToolStatus::Ok, listed));
    let asked = fixture.brain.asked(&Who::Agent);
    let told = asked[0].body["instructions"].as_str().unwrap();
    assert!(told.contains("The user chose no folder for this run"));
    let runs = service.watch_runs().recv().await.unwrap();
    assert_eq!((runs[0].folder(), &runs[0].id), (None, &run.id));

    // It is in a repository, which is not its own: nothing goes there.
    let changes = service.changes(&run.id).await.unwrap_err().to_string();
    assert!(changes.contains("has no folder of yours"), "{changes}");
    let undoing = service.undoing(&run.id).await.unwrap();
    assert!(!undoing.files_kept, "{undoing:?}");
    let kept = git(fixture.root.path(), &["count-objects"]);
    assert!(kept.starts_with("0 objects"), "{kept}");
    let leaving = service.leaving(&run.id).await.unwrap_err().to_string();
    assert!(leaving.contains("It stays on this Mac"), "{leaving}");

    // Another is not in its way, unless it was started in there.
    let (_, other) = fixture.start("Write another").await;
    assert_ne!(folder, other);
    let inside = service.create_run(&folder, "gpt-test", "Look at it");
    let inside = inside.await.unwrap();
    let refused = service.delete_run(&run.id, true).await.unwrap_err();
    let refused = refused.to_string();
    assert!(
        refused.contains("“Look at it”, works in this one’s folder"),
        "{refused}"
    );
    service.delete_run(&inside.id, false).await.unwrap();

    // Where the Finder was is nothing to lose.
    std::fs::write(folder.join(".DS_Store"), "").unwrap();
    let unsaved = service.unsaved(&run.id).await.unwrap();
    assert_eq!(unsaved.files, ["note.txt", "out/"]);
    let refused = service.delete_run(&run.id, false).await.unwrap_err();
    let refused = refused.to_string();
    assert!(
        refused.contains("there are files in its folder"),
        "{refused}"
    );
    assert!(folder.join("note.txt").exists());
    service.delete_run(&run.id, true).await.unwrap();
    assert!(!folder.exists());
    gone(folder.parent().unwrap()).await;
    assert!(other.exists());
}

#[tokio::test]
async fn a_run_without_a_folder_is_in_no_project() {
    let checks = |id: &str| {
        let check = json!({"command": "make check", "sandbox_permissions": "require_escalated"});
        call(id, "shell", check)
    };
    let fixture = Fixture::new(move |ask| match (&ask.who, ask.results) {
        // Then the user decides.
        (Who::Reviewer, _) => says("I cannot tell."),
        (_, 0) => {
            let allow = json!({"change": "allow_command", "command": "make check"});
            reply(&[
                call("c1", "setup", json!({})),
                call("c2", "change_setup", allow),
                checks("c3"),
            ])
        }
        (_, 3) => reply(&[checks("c4")]),
        _ => says("Done."),
    })
    .await;
    let service = &fixture.service;
    let (run, folder) = fixture.start("Check it").await;
    assert_eq!(fixture.over(&run).await, Status::Asking);
    service.answer(&run.id, "c3", Answer::Always).await.unwrap();
    let updates = finished(service, &run).await;
    let events = saved(&updates);
    let (_, setup) = result(&events, "c1");
    assert!(!setup.contains("this project's in"), "{setup}");
    let (status, refused) = result(&events, "c2");
    assert_eq!(status, ToolStatus::Error);
    assert!(refused.contains("there is no project"), "{refused}");

    // “Always” was for this run, which was not asked again.
    let asked = |event: &&&Event| matches!(event, Event::Asked { .. });
    assert_eq!(events.iter().filter(asked).count(), 1);
    assert_eq!(service.rules(&folder).unwrap(), []);
    let (other, _) = fixture.start("Check it").await;
    assert_eq!(fixture.over(&other).await, Status::Asking);
}

#[tokio::test]
async fn a_run_without_a_folder_goes_on_after_a_clean_up() {
    let fixture = Fixture::new(|ask| match ask.knows("Again") && ask.results == 0 {
        true => runs("c1", "ls -A && echo hi > note.txt"),
        false => says("Done."),
    })
    .await;
    let (run, used) = fixture.start("Hello").await;
    fixture.over(&run).await;

    // What a crash leaves as one starts or is deleted, beside one in use.
    let left = fixture.path("home-worktrees/000000/files");
    std::fs::create_dir_all(&left).unwrap();
    for folder in [&left, &used] {
        std::fs::write(folder.with_file_name("unused"), "").unwrap();
    }
    fixture.service.shutdown().await;
    let Fixture {
        root,
        brain,
        service,
    } = fixture;
    drop(service);
    let home = root.path().join("home");
    let open = || Service::open(&home, DynHttpClient::new(brain.clone()));
    let mut opened = open().await;
    while opened.is_err() {
        tokio::time::sleep(Duration::from_millis(20)).await;
        opened = open().await;
    }
    gone(left.parent().unwrap()).await;
    assert!(used.exists());

    // The user does not know the folder, and may think it is nobody's.
    let service = opened.unwrap();
    std::fs::remove_dir_all(used.parent().unwrap()).unwrap();
    assert!(service.unsaved(&run.id).await.unwrap().is_empty());
    let mut updates = service.watch_run(&run.id, 0);
    service.send_message(&run.id, "Again").await.unwrap();
    let ended = async {
        while let Some(update) = updates.recv().await {
            if let Update::Saved { event, .. } = update
                && let Event::ToolResult { status, output, .. } = event
            {
                return (status, output);
            }
        }
        panic!("it did nothing");
    };
    let limit = Duration::from_secs(20);
    let (status, output) = tokio::time::timeout(limit, ended).await.unwrap();
    assert_eq!(status, ToolStatus::Ok, "{output}");
    assert!(used.join("note.txt").exists());
}
