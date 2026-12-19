//! Exercise the installed command's interface without signing in or starting a server.

use std::process::Command;

#[test]
fn the_cli_keeps_tools_in_its_own_home_and_asks_for_a_sign_in() {
    let folder = tempfile::tempdir().unwrap();
    let run = |args: &[&str], success| {
        let output = Command::new(env!("CARGO_BIN_EXE_runner"))
            .current_dir(folder.path())
            .env_clear()
            .env("HOME", folder.path())
            .env("GRATEFUL_HOME", folder.path().join("data"))
            .args(args)
            .output()
            .unwrap();
        let out = String::from_utf8(output.stdout).unwrap();
        let err = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.success(), success, "{args:?}: {out}{err}");
        if success { out } else { err }
    };

    let empty = run(&["mcp", "list"], true);
    assert!(empty.contains("No MCP servers"));
    run(&["mcp", "add", "fixture", "--", "example-server"], true);
    let listed = run(&["mcp", "list"], true);
    assert!(
        listed.contains("fixture") && listed.contains("example-server"),
        "{listed}"
    );
    run(&["mcp", "remove", "fixture"], true);
    assert_eq!(run(&["mcp", "list"], true), empty);
    assert!(run(&["run", "Hello"], false).contains("runner login"));
}
