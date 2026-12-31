//! Exercise the installed command's interface without signing in or starting a server.

use std::process::Command;

#[test]
fn prompt_inspection_is_offline_redacted_and_role_specific() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().canonicalize().unwrap();
    let home = root.join("private-home");
    let skill = root.join(".agents/skills/test");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join("AGENTS.md"), "private-standing").unwrap();
    std::fs::write(root.join("AGENTS.md"), "private-project").unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\ndescription: private-skill\n---\n",
    )
    .unwrap();
    std::fs::write(
        home.join("commands.json"),
        serde_json::json!({
            (root.display().to_string()): [{"words":["private-command"],"more":false,"free":false}]
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(home.join("settings.json"), r#"{"model":"gpt-test"}"#).unwrap();
    let inspect = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_runner"))
            .current_dir(&root)
            .env_clear()
            .env("GRATEFUL_HOME", &home)
            .args(["debug", "prompt"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(!text.contains("private-") && !text.contains(root.to_str().unwrap()));
        text
    };
    let summary = inspect(&[]);
    for section in [
        "Standing instructions",
        "Project instructions",
        "Skills",
        "Allowed commands",
        "Delegation tools",
        "Estimated input tokens",
    ] {
        assert!(summary.contains(section), "{summary}");
    }
    let parent: serde_json::Value = serde_json::from_str(&inspect(&["--json"])).unwrap();
    assert_eq!(parent["model"], "gpt-test");
    let body = &parent["request"];
    assert_eq!(body["context_management"][0]["type"], "compaction");
    assert!(
        body["instructions"]
            .as_str()
            .unwrap()
            .contains("You are gratefulagents")
    );
    assert_eq!(body["input"][0]["role"], "user");
    assert!(
        body["input"]
            .to_string()
            .contains("Project instructions redacted")
    );
    assert!(
        parent["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t == "subagent")
    );
    assert!(!body["tools"].to_string().contains("wait_for_subagents"));
    let child: serde_json::Value = serde_json::from_str(&inspect(&[
        "--json",
        "--model",
        "claude-sonnet-4-6",
        "--subagent",
    ]))
    .unwrap();
    let body = &child["request"];
    assert_eq!(child["provider"], "Claude Messages");
    assert_eq!(body["model"], "claude-sonnet-4-6");
    assert_eq!(body["stream"], true);
    assert!(body["system"].to_string().contains("You are a subagent"));
    assert!(
        body["messages"]
            .to_string()
            .contains("Standing instructions redacted")
    );
    let tools = &child["tools"];
    assert!(tools.as_array().unwrap().iter().any(|t| t == "read_file"));
    assert!(tools.as_array().unwrap().iter().any(|t| t == "web_search"));
    assert!(tools.as_array().unwrap().iter().any(|t| t == "web_open"));
    let shell = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "shell")
        .unwrap();
    let fields = &shell["input_schema"]["properties"];
    assert_eq!(fields["command"]["type"], "string");
    assert_eq!(fields["justification"]["type"], "string");
    assert_eq!(
        fields["sandbox_permissions"]["enum"],
        serde_json::json!(["use_default", "require_escalated", "no_sandbox"])
    );
    for name in ["change_setup", "subagent", "update_plan", "show_page"] {
        assert!(!tools.as_array().unwrap().iter().any(|t| t == name));
    }
    for (id, input) in [("gpt-5.3-codex", "input"), ("claude-test", "messages")] {
        let model = format!("copilot/{id}");
        let view: serde_json::Value =
            serde_json::from_str(&inspect(&["--json", "--model", &model])).unwrap();
        assert_eq!(view["model"], model);
        assert_eq!(view["request"]["model"], id);
        assert!(view["request"][input].is_array());
        let tools = view["tools"].as_array().unwrap();
        assert!(tools.iter().any(|name| name == "shell"));
        assert!(tools.iter().any(|name| name == "web_search"));
        assert!(tools.iter().any(|name| name == "web_open"));
        assert_eq!(
            view["request"]["context_management"].is_array(),
            input == "input"
        );
    }
    assert!(!home.join("grateful.db").exists());
    assert!(!home.join("lock").exists());
}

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
    for args in [
        vec!["login", "claude"],
        vec!["login", "claude", "--paste-code"],
    ] {
        assert!(run(&args, false).contains("terminal to paste the sign-in code from Claude"));
    }
    assert!(run(&["login", "claude", "--device-code"], false).contains("pasted sign-in code"));
}
