//! Real commands held to the real limits.

use std::path::{Path, PathBuf};

use runner_core::event::{Call, ToolStatus};
use runner_core::sandbox::{ENFORCED, Sandbox};
use runner_core::tools::{Reach, Tools};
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
            sandbox,
            mcp: Default::default(),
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

    #[cfg(target_os = "macos")]
    async fn plan(&self, command: &str) -> (ToolStatus, String) {
        self.run("shell", json!({"command": command}), Reach::ReadOnly)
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
        "../home/chatgpt2.json".into(),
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
}

#[tokio::test]
async fn our_data_cannot_be_read_but_saved_output_can() {
    let fixture = Fixture::new();
    std::fs::write(fixture.path("home/outputs/a.log"), "log").unwrap();
    let read = |path: &str| json!({"path": fixture.path(path)});
    for reach in [Reach::Sandbox, Reach::ReadOnly] {
        let (status, output) = fixture
            .run("read_file", read("home/chatgpt.json"), reach)
            .await;
        assert_eq!(status, ToolStatus::Error);
        assert!(!output.contains("SECRET"), "{output}");
        let (status, _) = fixture
            .run("read_file", read("home/outputs/a.log"), reach)
            .await;
        assert_eq!(status, ToolStatus::Ok);
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn plan_mode_reads_and_changes_nothing() {
    let fixture = Fixture::new();
    std::fs::write(fixture.path("project/a.txt"), "a").unwrap();
    for command in [
        "cat a.txt ../other/theirs.txt && ls sub",
        "f=$(mktemp) && echo hi > $f && rm $f",
        // Shells keep these in a temporary file.
        "cat <<END\nhi\nEND",
    ] {
        let (status, output) = fixture.plan(command).await;
        assert_eq!(status, ToolStatus::Ok, "{command}: {output}");
    }
    for command in [
        "echo x > a.txt",
        "echo x >> a.txt",
        "rm a.txt",
        "mv a.txt b.txt",
        "touch sub/new.txt",
        "mkdir new",
        "python3 -c 'open(\"new.txt\", \"w\")'",
        "echo x > .git/hooks/pre-commit",
        "echo x > ../other/new.txt",
        "mv ../project ../moved",
        // Not even a server on this machine, which could be a database.
        "python3 -c 'import socket as s; a=s.create_server((\"127.0.0.1\",0)); s.create_connection(a.getsockname())'",
    ] {
        let (status, output) = fixture.plan(command).await;
        assert_eq!(status, ToolStatus::Error, "{command}: {output}");
    }
    let (status, output) = fixture
        .run("apply_patch", add(Path::new("new.txt")), Reach::ReadOnly)
        .await;
    assert_eq!(status, ToolStatus::Error);
    assert!(output.contains("plan mode"), "{output}");

    assert_eq!(
        std::fs::read_to_string(fixture.path("project/a.txt")).unwrap(),
        "a"
    );
    let mut left: Vec<_> = std::fs::read_dir(fixture.path("project"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(left, [".git", "a.txt", "sub"]);
    assert!(!fixture.path("other/new.txt").exists());
}

/// Commands may write to temporary folders, so a project in one must still
/// be held shut.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn plan_mode_holds_for_a_project_in_a_temporary_folder() {
    let fixture = Fixture::at(tempfile::tempdir().unwrap(), "project");
    let root = fixture.path("");
    let root = root.display().to_string();
    let root = root.trim_end_matches('/');
    let (status, output) = fixture.plan("echo x > ../other/new.txt").await;
    assert_eq!(
        status,
        ToolStatus::Ok,
        "the rest of the folder is open: {output}"
    );
    for command in [
        "echo x > a.txt".to_owned(),
        "rm -r sub".to_owned(),
        "mv ../project ../moved".to_owned(),
        format!("mv {root} {root}-moved"),
    ] {
        let (status, output) = fixture.plan(&command).await;
        assert_eq!(status, ToolStatus::Error, "{command}: {output}");
    }
    assert!(fixture.path("project/sub").is_dir());
    assert!(!fixture.path("project/a.txt").exists());
}
