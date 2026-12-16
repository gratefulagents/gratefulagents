//! Real commands held to the real limits.

use std::path::{Path, PathBuf};

use runner_core::event::{Call, ToolStatus};
use runner_core::sandbox::{ENFORCED, Sandbox};
use runner_core::tools::{Reach, Tools};
#[cfg(target_os = "macos")]
use runner_core::{commands::session_of, tools::Decider};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

/// A project, our own data and someone else's folder, side by side. Not in the
/// system's temporary folder, where commands may write.
struct Fixture {
    root: TempDir,
    tools: Tools,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        Self::at(root, "project")
    }

    fn at(root: TempDir, workspace: &str) -> Self {
        let path = |name: &str| root.path().canonicalize().unwrap().join(name);
        for dir in ["project/.git/hooks", "project/sub", "home/outputs", "other"] {
            std::fs::create_dir_all(path(dir)).unwrap();
        }
        std::fs::write(path("home/chatgpt.json"), "SECRET").unwrap();
        std::fs::write(path("other/theirs.txt"), "theirs").unwrap();
        let (workspace, home) = (path(workspace), path("home"));
        let outputs = home.join("outputs");
        let sandbox = Some(Sandbox::new(&workspace, &home, &outputs).unwrap());
        let tools = Tools {
            workspace,
            outputs,
            commands: Default::default(),
            sandbox,
            mcp: Default::default(),
            setup: None,
            github: None,
        };
        Self { root, tools }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(name)
    }

    async fn run(&self, name: &str, arguments: Value, reach: Reach) -> (ToolStatus, String) {
        let call = call(name, arguments);
        self.tools
            .run(&call, reach, &CancellationToken::new())
            .await
    }

    #[cfg(target_os = "macos")]
    async fn shell(&self, command: &str) -> (ToolStatus, String) {
        self.run("shell", json!({"command": command}), Reach::Sandbox)
            .await
    }
}

fn call(name: &str, arguments: Value) -> Call {
    Call {
        id: "c1".into(),
        name: name.into(),
        arguments,
    }
}

fn add(path: &Path) -> Value {
    let path = path.display();
    json!({"patch": format!("*** Begin Patch\n*** Add File: {path}\n+x\n*** End Patch")})
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_command_works_freely_in_the_project() {
    let fixture = Fixture::new();
    for command in [
        "echo hi > a.txt && mv a.txt sub/b.txt && grep -q hi sub/b.txt && rm sub/b.txt",
        "f=$(mktemp) && echo hi > $f && rm $f",
        "cat ../other/theirs.txt",
        "echo hi > ../home/cache/x",
        // Servers on this machine.
        "python3 -c 'import socket as s; a=s.create_server((\"127.0.0.1\",0)); s.create_connection(a.getsockname())'",
    ] {
        let (status, output) = fixture.shell(command).await;
        assert_eq!(status, ToolStatus::Ok, "{command}: {output}");
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_command_cannot_go_further() {
    let fixture = Fixture::new();
    for command in [
        "echo x > ../other/new.txt",
        "echo x >> ../other/theirs.txt",
        "rm ../other/theirs.txt",
        "ln -s ../other link && echo x > link/new.txt",
        // Nor can something it starts.
        "python3 -c 'open(\"../other/new.txt\", \"w\")'",
        "echo x > .git/hooks/pre-commit",
        "echo x > .GIT/hooks/pre-commit",
        "mv .git moved",
        "mkdir -p sub/.git",
        "cat ../home/chatgpt.json",
        "ln ../home/chatgpt.json linked",
        "mv ../home ../moved",
        // A real address, by number so that a failed lookup is not the reason.
        "python3 -c 'import socket; socket.create_connection((\"1.1.1.1\", 443), 5)'",
        "kill -0 $PPID",
    ] {
        let (status, output) = fixture.shell(command).await;
        assert_eq!(status, ToolStatus::Error, "{command}: {output}");
        assert!(!output.contains("SECRET"), "{command}: {output}");
    }
    let theirs = std::fs::read_to_string(fixture.path("other/theirs.txt")).unwrap();
    assert_eq!(theirs, "theirs");
    assert!(!fixture.path("other/new.txt").exists());
    assert!(!fixture.path("project/.git/hooks/pre-commit").exists());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn our_data_stays_shut_in_a_project_that_contains_it() {
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let deep = Fixture::at(root, ".");
    for command in [
        "cat home/chatgpt.json",
        "mv home moved && cat moved/chatgpt.json",
        "rm home/chatgpt.json",
    ] {
        let (status, output) = deep.shell(command).await;
        assert_eq!(status, ToolStatus::Error, "{command}: {output}");
        assert!(!output.contains("SECRET"), "{command}: {output}");
    }
    let secret = deep.path("home/chatgpt.json");
    assert_eq!(std::fs::read_to_string(secret).unwrap(), "SECRET");
}

#[tokio::test]
async fn an_allowed_command_runs_with_the_users_permissions() {
    let fixture = Fixture::new();
    let arguments = json!({
        "command": "echo x > ../other/new.txt",
        "sandbox_permissions": "require_escalated",
        "justification": "May I?",
    });
    let question = fixture.tools.question(&call("shell", arguments.clone()));
    let question = question.expect("it asks first");
    assert_eq!(question.scope, "echo x > ../other/new.txt");
    assert_eq!(question.reason, "May I?");

    // Asking is not being allowed.
    let (status, _) = fixture
        .run("shell", arguments.clone(), Reach::Sandbox)
        .await;
    assert_eq!(status, ToolStatus::Error);
    assert!(!fixture.path("other/new.txt").exists());

    let (status, output) = fixture.run("shell", arguments, Reach::Full).await;
    assert_eq!(status, ToolStatus::Ok, "{output}");
    assert!(fixture.path("other/new.txt").exists());
}

/// Only the user can let anything change Grateful's setup, so a command the
/// reviewer allowed goes beyond the sandbox, but not into our data.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_command_the_reviewer_allowed_still_cannot_reach_our_data() {
    let fixture = Fixture::new();
    let escalated =
        |command: &str| json!({"command": command, "sandbox_permissions": "require_escalated"});
    let allowed = escalated("echo x > ../other/new.txt");
    let (status, output) = fixture.run("shell", allowed, Reach::Reviewed).await;
    assert_eq!(status, ToolStatus::Ok, "{output}");
    for command in [
        "cat ../home/chatgpt.json",
        "echo x > ../home/mcp.json",
        "mv ../home ../moved",
    ] {
        let (status, output) = fixture
            .run("shell", escalated(command), Reach::Reviewed)
            .await;
        assert_eq!(status, ToolStatus::Error, "{command}: {output}");
        assert!(!output.contains("SECRET"), "{command}: {output}");
    }
    assert!(!fixture.path("home/mcp.json").exists());
    let (status, output) = fixture
        .run("shell", escalated("cat ../home/chatgpt.json"), Reach::Full)
        .await;
    assert_eq!(status, ToolStatus::Ok, "the user's own yes: {output}");
}

/// What is typed into a command reaches as far as the command, so it asks as
/// the command did, every time.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn typing_into_a_command_outside_the_sandbox_asks_again() {
    let fixture = Fixture::new();
    for (reach, decider) in [
        (Reach::Sandbox, None),
        (Reach::Reviewed, Some(Decider::Reviewer)),
        (Reach::Full, Some(Decider::User)),
    ] {
        let arguments = json!({
            "command": "exec /bin/sh",
            "tty": true,
            "yield_time_ms": 1500,
            "sandbox_permissions": "require_escalated",
        });
        let (status, output) = fixture.run("shell", arguments, reach).await;
        assert_eq!(status, ToolStatus::Running, "{output}");
        let id = session_of(&output).unwrap();
        let typed = |chars: &str| json!({"session_id": id, "chars": chars, "yield_time_ms": 1500});
        let question = |arguments| fixture.tools.question(&call("write_stdin", arguments));

        let write = typed("echo x > ../other/new.txt && echo done\n");
        let asked = question(write.clone());
        assert_eq!(asked.as_ref().map(|question| question.decider), decider);
        let file = fixture.path("other/new.txt");
        let (status, output) = fixture
            .run("write_stdin", write.clone(), Reach::Sandbox)
            .await;
        assert!(!file.exists(), "{reach:?}: {output}");
        if let Some(asked) = asked {
            assert_eq!(status, ToolStatus::Error, "{output}");
            let scope = "exec /bin/sh\n\nType into it:\necho x > ../other/new.txt";
            assert!(asked.scope.starts_with(scope), "{}", asked.scope);
            let (_, output) = fixture.run("write_stdin", write, reach).await;
            assert!(file.exists(), "{reach:?}: {output}");
            std::fs::remove_file(file).unwrap();
        }
        // Looking at it, Ctrl-C and stopping it reach no further.
        assert!(question(typed("")).is_none() && question(typed("\u{3}")).is_none());
        let stop = json!({"session_id": id, "stop": true});
        assert!(question(stop.clone()).is_none());
        let (_, output) = fixture.run("write_stdin", stop, Reach::Sandbox).await;
        assert!(output.contains("is over"), "{output}");
    }
}

#[test]
fn a_plain_command_asks_only_where_it_cannot_be_held_to_the_limits() {
    let fixture = Fixture::new();
    let question = fixture
        .tools
        .question(&call("shell", json!({"command": "ls"})));
    assert_eq!(question.is_none(), ENFORCED);
}

#[test]
fn a_question_shows_characters_that_would_hide_something() {
    let fixture = Fixture::new();
    let command = "echo ok\u{1b}[2K\u{202e}\nrm -rf x";
    let arguments = json!({"command": command, "sandbox_permissions": "require_escalated"});
    let question = fixture.tools.question(&call("shell", arguments)).unwrap();
    assert_eq!(question.scope, "echo ok\\u{1b}[2K\\u{202e}\nrm -rf x");
}

#[cfg(unix)]
#[tokio::test]
async fn edits_outside_the_project_ask_first() {
    let fixture = Fixture::new();
    let link = fixture.path("project/link");
    std::os::unix::fs::symlink(fixture.path("other"), &link).unwrap();
    std::os::unix::fs::symlink("nowhere", fixture.path("project/dangling")).unwrap();

    let inside = [Path::new("sub/new/a.txt"), Path::new("sub/../a.txt")];
    for path in inside {
        let patch = add(path);
        let question = fixture.tools.question(&call("apply_patch", patch.clone()));
        assert!(question.is_none(), "{path:?}");
        let (status, output) = fixture.run("apply_patch", patch, Reach::Sandbox).await;
        assert_eq!(status, ToolStatus::Ok, "{path:?}: {output}");
    }

    for path in [
        fixture.path("other/new.txt"),
        "../other/new.txt".into(),
        "link/new.txt".into(),
        "dangling".into(),
        ".git/hooks/pre-commit".into(),
        "sub/.Git/config".into(),
    ] {
        let patch = add(&path);
        let question = fixture.tools.question(&call("apply_patch", patch.clone()));
        let scope = question.unwrap_or_else(|| panic!("{path:?}")).scope;
        if path.ends_with("new.txt") {
            let real = fixture.path("other/new.txt");
            assert_eq!(scope, real.display().to_string(), "{path:?}");
        }
        let (status, _) = fixture.run("apply_patch", patch, Reach::Sandbox).await;
        assert_eq!(status, ToolStatus::Error, "{path:?}");
    }
    assert!(!fixture.path("other/new.txt").exists());

    let (status, output) = fixture
        .run(
            "apply_patch",
            add(&fixture.path("other/new.txt")),
            Reach::Full,
        )
        .await;
    assert_eq!(status, ToolStatus::Ok, "{output}");

    // Grateful's own data changes only through change_setup, which shows the
    // user what it saves, so a patch to it is not even asked about.
    let ours = add(Path::new("../home/mcp.json"));
    let question = fixture.tools.question(&call("apply_patch", ours.clone()));
    assert!(question.is_none());
    for reach in [Reach::Sandbox, Reach::Reviewed, Reach::Full] {
        let (status, output) = fixture.run("apply_patch", ours.clone(), reach).await;
        assert_eq!(status, ToolStatus::Error, "{reach:?}");
        assert!(output.contains("change_setup"), "{output}");
    }
    assert!(!fixture.path("home/mcp.json").exists());
}

#[tokio::test]
async fn our_data_cannot_be_read_but_saved_output_can() {
    let fixture = Fixture::new();
    std::fs::write(fixture.path("home/outputs/a.log"), "log").unwrap();
    let read = |path: &str| json!({"path": fixture.path(path)});
    let (status, output) = fixture
        .run("read_file", read("home/chatgpt.json"), Reach::Sandbox)
        .await;
    assert_eq!(status, ToolStatus::Error);
    assert!(!output.contains("SECRET"), "{output}");
    let (status, _) = fixture
        .run("read_file", read("home/outputs/a.log"), Reach::Sandbox)
        .await;
    assert_eq!(status, ToolStatus::Ok);
}
