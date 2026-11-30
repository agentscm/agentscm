//! The retired `agentscm intent` command (#353): as an installed hook it exits 0 and never blocks
//! an edit, and run by hand it says what replaced it.
use std::io::Write;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};
use tempfile::TempDir;

fn intent(args: &[&str], stdin: &Value) -> Output {
    let home = TempDir::new().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentscm"))
        .args(["--no-telemetry", "intent"])
        .args(args)
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env_remove("AGENTSCM_HUB_URL")
        .env_remove("AGENTSCM_HUB_TOKEN_FILE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.to_string().as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn an_installed_intent_hook_exits_zero_and_says_so_once() {
    let input = json!({"session_id": "s", "cwd": "/", "tool_input": {"file_path": "/a.rs"}});
    let start = intent(&["start", "--hook", "claude"], &input);
    assert!(start.status.success(), "{start:?}");
    let reply: Value = serde_json::from_slice(&start.stdout).unwrap();
    assert_eq!(reply["hookSpecificOutput"]["hookEventName"], "SessionStart");
    let text = reply["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(text.contains("agentscm client setup"), "{text}");
    // Before an edit and at the end it stays silent, so an edit is never blocked or cluttered,
    // whatever an old hook line passes after the subcommand.
    let lines: [&[&str]; 4] = [
        &["check", "--hook", "claude"],
        &["check", "--hook=claude", "--session", "s", "src/a.rs"],
        &["done", "--hook", "claude"],
        &["watch", "--hook", "claude", "--unknown-flag"],
    ];
    for args in lines {
        let output = intent(args, &input);
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
    }
}

#[test]
fn the_intent_command_by_hand_names_what_replaced_it() {
    let output = intent(&["start", "--task", "t", "--path", "a.rs"], &Value::Null);
    assert!(!output.status.success());
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(text.contains("agentscm work start"), "{text}");
}
