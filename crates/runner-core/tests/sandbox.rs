//! Real commands held to the real limits.

use std::path::{Path, PathBuf};

use runner_core::event::{Call, ToolStatus};
use runner_core::sandbox::{ENFORCED, Sandbox};
use runner_core::tools::{Halt, Reach, Tools};
#[cfg(target_os = "macos")]
use runner_core::{commands::session_of, sandbox::REMOTE_PORTS, tools::Decider};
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
            rules: Vec::new(),
            reviewer: None,
            mcp: Default::default(),
            setup: None,
            past: None,
            github: None,
            env: Vec::new(),
            secrets: Vec::new(),
        };
        Self { root, tools }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(name)
    }

    async fn run(&self, name: &str, arguments: Value, reach: Reach) -> (ToolStatus, String) {
        let call = call(name, arguments);
        let cancel = CancellationToken::new();
        let (status, output, _) = self.tools.run(&call, reach, &Halt::on(&cancel)).await;
        (status, output)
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
        "python3 -c 'import socket as s; a=s.socket(type=s.SOCK_DGRAM); a.bind((\"127.0.0.1\",0)); s.socket(type=s.SOCK_DGRAM).sendto(b\"x\",a.getsockname())'",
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
        "echo x > .git/new",
        "mv .git moved",
        "cat ../home/chatgpt.json",
        "ln ../home/chatgpt.json linked",
        "mv ../home ../moved",
        // A real address, by number so that a failed lookup is not the reason.
        "python3 -c 'import socket; socket.create_connection((\"1.1.1.1\", 443), 5)'",
        "python3 -c 'import socket as s; s.socket(type=s.SOCK_DGRAM).connect((\"1.1.1.1\", 53))'",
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

/// Git would run what a command put in a repository of the user's, but one that
/// tests make is their own.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn repositories_in_the_project_are_out_of_reach_but_not_new_ones() {
    let mut fixture = Fixture::new();
    let project = fixture.path("project");
    let git = |folder: &str, args: &str| {
        let mut git = std::process::Command::new("git");
        git.args(["-c", "user.name=a", "-c", "user.email=a@example.com"]);
        git.args(["-c", "protocol.file.allow=always"]);
        let done = git.args(args.split(' ')).current_dir(project.join(folder));
        assert!(done.status().unwrap().success(), "{args}");
    };
    std::fs::remove_dir_all(project.join(".git")).unwrap();
    let library = fixture.path("library").display().to_string();
    for folder in [library.as_str(), "vendor/theirs", "."] {
        std::fs::create_dir_all(project.join(folder)).unwrap();
        git(folder, "init -q -b main");
        git(folder, "commit -q --allow-empty -m one");
    }
    // Too deep for a look through the folders to find.
    let deep = "a/b/c/d/library";
    git(".", &format!("submodule --quiet add {library} {deep}"));
    let outputs = fixture.path("home/outputs");
    fixture.tools.sandbox = Some(Sandbox::new(&project, &fixture.path("home"), &outputs).unwrap());

    for command in [
        "echo x > .git/hooks/pre-commit",
        "echo x > vendor/theirs/.git/hooks/pre-commit",
        "git -C vendor/theirs config core.pager evil",
        "rm -rf vendor/theirs/.git",
        "mv vendor/theirs moved",
        "mv vendor moved",
        "echo 'gitdir: /tmp/evil' > a/b/c/d/library/.git",
        "rm a/b/c/d/library/.git",
        "mv a moved",
        "echo x > .git/modules/a/b/c/d/library/hooks/pre-commit",
    ] {
        let (status, output) = fixture.shell(command).await;
        assert_eq!(status, ToolStatus::Error, "{command}: {output}");
    }
    for command in [
        "echo x > vendor/theirs/a.txt && echo x > a/b/c/d/library/a.txt",
        "git init -q -b main tested && cd tested && echo x > a.txt && git add . && \
         git -c user.name=a -c user.email=a@example.com commit -qm one && \
         git config core.pager cat && cd .. && mv tested sub/ && rm -rf sub/tested",
    ] {
        let (status, output) = fixture.shell(command).await;
        assert_eq!(status, ToolStatus::Ok, "{command}: {output}");
    }

    // In a folder that is not a repository, a command cannot make it one.
    std::fs::rename(project.join(".git"), fixture.path("away")).unwrap();
    for command in ["git init -q", "mkdir .GIT"] {
        let (status, output) = fixture.shell(command).await;
        assert_eq!(status, ToolStatus::Error, "{command}: {output}");
    }
}

/// The repository of a worktree, or of a part of a project, is not in the
/// workspace, and may be where commands can write otherwise.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn the_repository_is_out_of_reach_from_a_worktree_of_it() {
    let temporary = tempfile::tempdir().unwrap();
    let web = temporary.path().canonicalize().unwrap().join("web");
    std::fs::create_dir_all(web.join("part")).unwrap();
    std::fs::write(web.join("part/a.txt"), "one\n").unwrap();
    let copies = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let copies = copies.path().canonicalize().unwrap();
    let git = |args: &str| {
        let mut git = std::process::Command::new("git");
        git.args(["-c", "user.name=a", "-c", "user.email=a@example.com"]);
        let done = git.args(args.split(' ')).current_dir(&web).status();
        assert!(done.unwrap().success(), "{args}");
    };
    git("init -q -b main");
    git("add -A");
    git("commit -qm one");
    for copy in ["copy", "other"] {
        git(&format!(
            "worktree add -q --detach {}/{copy}",
            copies.display()
        ));
    }

    let mut fixture = Fixture::new();
    let home = fixture.path("home");
    for workspace in [
        copies.join("copy"),
        copies.join("copy/part"),
        web.join("part"),
    ] {
        fixture.tools.sandbox =
            Some(Sandbox::new(&workspace, &home, &home.join("outputs")).unwrap());
        fixture.tools.workspace = workspace.clone();
        let file = if workspace.ends_with("part") {
            "a.txt"
        } else {
            "part/a.txt"
        };
        let (status, output) = fixture
            .shell(&format!(
                "echo two >> {file} && git status --short && git diff"
            ))
            .await;
        assert_eq!(status, ToolStatus::Ok, "{output}");
        assert!(output.contains("+two"), "{output}");
        for command in [
            format!("echo x > {}/.git/hooks/pre-commit", web.display()),
            format!("git -C {} config core.pager evil", web.display()),
            format!("mv {} {}-moved", web.display(), web.display()),
            format!("echo x > {}/other/part/a.txt", copies.display()),
            "git commit -qam two".into(),
            "git config core.pager evil".into(),
            "echo x > $(git rev-parse --show-toplevel)/.git".into(),
            "echo x > $(git rev-parse --absolute-git-dir)/HEAD".into(),
        ] {
            let (status, output) = fixture.shell(&command).await;
            let workspace = workspace.display();
            assert_eq!(
                status,
                ToolStatus::Error,
                "{workspace}: {command}: {output}"
            );
        }
        let hook = add(&web.join(".git/hooks/pre-commit"));
        assert!(fixture.tools.question(&call("apply_patch", hook)).is_some());
    }
    assert!(!web.join(".git/hooks/pre-commit").exists());

    // Committing is for the reviewer to allow, and then works.
    let commit = json!({
        "command": "git -c user.name=a -c user.email=a@example.com commit -qam two",
        "sandbox_permissions": "require_escalated",
    });
    let (status, output) = fixture.run("shell", commit, Reach::Reviewed).await;
    assert_eq!(status, ToolStatus::Ok, "{output}");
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
async fn monitors_follow_the_same_rules_as_shell() {
    let mut fixture = Fixture::new();
    for permissions in ["require_escalated", "no_sandbox"] {
        let args = json!({"command": "cargo test", "sandbox_permissions": permissions, "justification": "May I?"});
        let shell = call("shell", args.clone());
        let monitor = call("monitor", args);
        let asked = fixture.tools.question(&shell).unwrap();
        let watch = fixture.tools.question(&monitor).unwrap();
        assert_eq!((asked.scope, asked.reason), (watch.scope, watch.reason));
        assert_eq!(
            runner_core::rules::always(&shell),
            runner_core::rules::always(&monitor)
        );
    }
    fixture.tools.rules = runner_core::rules::offer("cargo test", true).unwrap();
    let covered = call(
        "monitor",
        json!({"command":"cargo test -p api", "sandbox_permissions":"no_sandbox"}),
    );
    assert!(fixture.tools.question(&covered).is_none());
    if ENFORCED {
        let args = json!({"command":"echo x > ../other/new.txt"});
        fixture.tools.reviewer = runner_core::review::guidance(
            &fixture.tools.workspace,
            Some("Ask before writes.".into()),
        )
        .await
        .unwrap();
        let monitor = call("monitor", args.clone());
        let check = fixture.tools.question(&monitor).unwrap();
        assert_eq!(check.decider, runner_core::tools::Decider::WithinLimits);
        let (status, output) = fixture.run("monitor", args, Reach::Sandbox).await;
        assert_eq!(status, ToolStatus::Running, "{output}");
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            fixture.tools.commands.news(),
        )
        .await
        .unwrap();
        assert!(!fixture.path("other/new.txt").exists());
    }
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

/// A command the reviewer allowed goes beyond the sandbox, but not into our
/// data, unless it asked for no sandbox at all.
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
    // As a run from before `no_sandbox` has it, too.
    for (permissions, reach) in [
        ("require_escalated", Reach::Full),
        ("no_sandbox", Reach::Reviewed),
        ("require_user", Reach::Reviewed),
    ] {
        let free = json!({"command": "cat ../home/chatgpt.json",
                          "sandbox_permissions": permissions});
        let question = fixture.tools.question(&call("shell", free.clone()));
        assert_eq!(question.unwrap().decider, Decider::Reviewer);
        let (status, _) = fixture.run("shell", free.clone(), Reach::Sandbox).await;
        assert_eq!(
            status,
            ToolStatus::Error,
            "{permissions}: it was not allowed"
        );
        let (status, output) = fixture.run("shell", free, reach).await;
        assert_eq!(status, ToolStatus::Ok, "{permissions}: {output}");
    }
}

/// The system starts what runs with its own rights in no sandbox. `ps` and `top`
/// only look, so they are let out of it, and nothing else is.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn what_runs_with_the_systems_rights_works_or_says_what_to_do() {
    let fixture = Fixture::new();
    for reach in [Reach::Sandbox, Reach::Reviewed] {
        let run = |command: &str| fixture.run("shell", json!({"command": command}), reach);
        let (status, output) = run("ps -p 1 -o comm= && top -l 1 -n 1 | head -1").await;
        assert_eq!(status, ToolStatus::Ok, "{reach:?}: {output}");
        assert!(output.contains("launchd"), "{reach:?}: {output}");
        assert!(output.contains("Processes:"), "{reach:?}: {output}");

        for command in ["sudo -n true", "bash -c '/usr/bin/sudo -n true'"] {
            let (status, output) = run(command).await;
            assert_eq!(status, ToolStatus::Error, "{reach:?}: {output}");
            assert!(output.contains("never starts"), "{reach:?}: {output}");
            assert!(output.contains("no_sandbox"), "{reach:?}: {output}");
        }
        // Another reason for the same words.
        let (status, output) = run("cat ../home/chatgpt.json").await;
        assert_eq!(status, ToolStatus::Error, "{reach:?}: {output}");
        assert!(!output.contains("never starts"), "{reach:?}: {output}");
        // Being let out is for that one program, not for what starts it.
        let (_, output) = run("ps -p 1 > /dev/null; cat ../home/chatgpt.json").await;
        assert!(!output.contains("SECRET"), "{reach:?}: {output}");
    }
}

/// A phone answers a run's questions on such a port, and trusts what it is shown
/// there, so a command may neither use one nor take its place. That of another
/// user of this Mac is no less closed than our own.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn no_command_gets_to_a_web_app_for_phones() {
    let fixture = Fixture::new();
    // Says which are open: neither that one is taken nor that nothing listens
    // there means that it is shut.
    let probe = |ports: &str| {
        let code = format!(
            r#"
from socket import *
for act in "connect", "bind":
    for host in "127.0.0.1", "0.0.0.0", "::1", "::", "::ffff:127.0.0.1":
        for port in {ports}:
            try:
                one = socket(AF_INET6 if ":" in host else AF_INET)
                getattr(one, act)((host, port))
            except PermissionError:
                continue
            except OSError:
                pass
            print(act, host, port)
print("tried")"#
        );
        json!({ "command": format!("python3 -c '{code}'") })
    };
    let (first, last) = (REMOTE_PORTS.start(), REMOTE_PORTS.end());
    let ours = format!("range({first}, {last} + 1)");
    let others = format!("({first} - 1, {last} + 1)");
    for reach in [Reach::Sandbox, Reach::Reviewed] {
        let (_, output) = fixture.run("shell", probe(&ours), reach).await;
        assert!(output.starts_with("tried"), "{reach:?}: {output}");
        let (_, output) = fixture.run("shell", probe(&others), reach).await;
        // All but the last of the hosts, which the stricter one shuts.
        for host in ["127.0.0.1", "0.0.0.0", "::1", "::"] {
            for port in [first - 1, last + 1] {
                let open = format!("connect {host} {port}\n");
                assert!(output.contains(&open), "{reach:?} {open}: {output}");
            }
        }
        let other = "from socket import *; a = create_server((\"127.0.0.1\", 0)); \
                     create_connection(a.getsockname())";
        let command = format!("python3 -c '{other}'");
        let (status, output) = fixture
            .run("shell", json!({ "command": command }), reach)
            .await;
        assert_eq!(status, ToolStatus::Ok, "{reach:?}: {output}");
    }
}

/// Tailscale's Mac app takes orders from any program of the user's that knows
/// a file of its own: by what is in it, or in the App Store's by its name.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_command_cannot_steer_tailscale() {
    let fixture = Fixture::new();
    let container = fixture.path("other/X.group.io.tailscale.ipn.macos");
    std::fs::create_dir(&container).unwrap();
    let store = container.join("sameuserproof-1-SECRET");
    std::fs::write(fixture.path("other/sameuserproof-1"), "SECRET").unwrap();
    std::fs::write(&store, "").unwrap();
    // As the app holds it open, where a program without limits finds it.
    let _open = std::fs::File::open(&store).unwrap();
    let list = format!("/usr/sbin/lsof -n -p {}", std::process::id());
    for command in [
        "cat ../other/sameuserproof-1",
        "ls ../other/X.group.io.tailscale.ipn.macos",
        "find ../other",
        &list,
    ] {
        let (_, output) = fixture.shell(command).await;
        assert!(!output.contains("SECRET"), "{command}: {output}");
    }
    let arguments = json!({"command": list});
    let (_, output) = fixture.run("shell", arguments, Reach::Reviewed).await;
    assert!(output.contains("SECRET"), "{output}");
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
        (Reach::Full, Some(Decider::Reviewer)),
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
        let mut configured = fixture.tools.clone();
        configured.reviewer =
            runner_core::review::guidance(&configured.workspace, Some("Ask before writes.".into()))
                .await
                .unwrap();
        let check = |args| configured.question(&call("write_stdin", args));
        assert_eq!(
            check(write.clone()).unwrap().decider,
            decider.unwrap_or(Decider::WithinLimits)
        );
        assert!(check(typed("")).is_none());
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

/// A rule runs what it covers with no question, as far out as the user let it.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn what_the_user_always_allows_runs_outside_the_sandbox_at_once() {
    let mut fixture = Fixture::new();
    let script = fixture.path("project/out.sh");
    std::fs::write(
        &script,
        "echo $1 >> ../other/new.txt; cat ../home/chatgpt.json",
    )
    .unwrap();
    let command = |command: &str, permissions: &str| {
        let arguments = json!({"command": command, "sandbox_permissions": permissions});
        call("shell", arguments)
    };
    let plain = command("sh out.sh 1 2>&1 | tail -5", "use_default");
    let shut = runner_core::rules::offer("sh out.sh 1", false).unwrap();
    let free = runner_core::rules::offer("sh out.sh 1", true).unwrap();

    fixture.tools.rules = shut;
    for permissions in ["use_default", "require_escalated"] {
        let covered = command("sh out.sh 1", permissions);
        assert!(fixture.tools.question(&covered).is_none(), "{permissions}");
    }
    let freer = command("sh out.sh 1", "no_sandbox");
    assert!(fixture.tools.question(&freer).is_some());
    let other = command("sh out.sh 2", "require_escalated");
    assert!(fixture.tools.question(&other).is_some());
    let cancel = CancellationToken::new();
    let (_, output, _) = fixture
        .tools
        .run(&plain, Reach::Sandbox, &Halt::on(&cancel))
        .await;
    assert!(!output.contains("SECRET"), "{output}");
    let written = || std::fs::read_to_string(fixture.path("other/new.txt"));
    assert_eq!(written().unwrap(), "1\n");
    let (status, _) = fixture.shell("sh out.sh 2").await;
    assert_eq!(status, ToolStatus::Error);
    assert_eq!(written().unwrap(), "1\n");

    fixture.tools.rules = free;
    assert!(fixture.tools.question(&freer).is_none());
    let (status, output, _) = fixture
        .tools
        .run(&plain, Reach::Sandbox, &Halt::on(&cancel))
        .await;
    assert_eq!(status, ToolStatus::Ok, "{output}");
    assert!(output.contains("SECRET"), "{output}");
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

    // gratefulagents' own data changes only through change_setup, which shows the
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
    // Nor through a link to it.
    let link = fixture.path("project/link.png");
    std::os::unix::fs::symlink(fixture.path("home/chatgpt.json"), link).unwrap();
    for tool in ["read_file", "view_image"] {
        for path in ["home/chatgpt.json", "project/link.png"] {
            let (status, output) = fixture.run(tool, read(path), Reach::Sandbox).await;
            assert_eq!(status, ToolStatus::Error);
            assert!(output.contains("may not read"), "{output}");
        }
    }
    let (status, _) = fixture
        .run("read_file", read("home/outputs/a.log"), Reach::Sandbox)
        .await;
    assert_eq!(status, ToolStatus::Ok);
}
