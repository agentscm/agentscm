use super::*;
use serde_json::json;
use std::fs;
use std::path::Path;

fn write_constraints(root: &Path, content: &[u8]) {
    let dir = root.join(".agentscm");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("constraints.txt"), content).unwrap();
}

#[test]
fn valid_multiline_comments_and_control_chars_collapse_to_single_line() {
    let dir = tempfile::tempdir().unwrap();
    write_constraints(
        dir.path(),
        b"# Repo invariants\n\n  Hub caps: 284/92/244\x00;  \r\n# another comment\n\tput new tests\x1b in *_test.rs  \n",
    );
    let digest = read_digest(dir.path()).expect("digest should be read");
    assert_eq!(digest, "Hub caps: 284/92/244; put new tests in *_test.rs");
    assert!(!digest.contains('\n'));
    assert!(!digest.contains('\r'));
    assert!(!digest.chars().any(char::is_control));
}

#[test]
fn digest_is_bounded_to_max_chars() {
    let long = "a".repeat(MAX_DIGEST_CHARS + 50);
    let digest = sanitize_digest(&long).expect("non-empty digest");
    assert_eq!(digest.chars().count(), MAX_DIGEST_CHARS);
    assert!(digest.ends_with("..."));

    let exact = "b".repeat(MAX_DIGEST_CHARS);
    assert_eq!(sanitize_digest(&exact).as_deref(), Some(exact.as_str()));
}

#[test]
fn missing_or_empty_or_comments_only_returns_none() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(read_digest(dir.path()), None);

    write_constraints(dir.path(), b"# only a comment\n   \n\t\n");
    assert_eq!(read_digest(dir.path()), None);
}

#[test]
fn oversized_non_file_and_invalid_utf8_return_none() {
    let oversized_dir = tempfile::tempdir().unwrap();
    write_constraints(
        oversized_dir.path(),
        &vec![b'x'; (MAX_FILE_BYTES + 1) as usize],
    );
    assert_eq!(read_digest(oversized_dir.path()), None);

    let non_file_dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(
        non_file_dir
            .path()
            .join(".agentscm")
            .join("constraints.txt"),
    )
    .unwrap();
    assert_eq!(read_digest(non_file_dir.path()), None);

    let invalid_utf8_dir = tempfile::tempdir().unwrap();
    write_constraints(invalid_utf8_dir.path(), &[0xff, 0xfe, 0x00, b'a']);
    assert_eq!(read_digest(invalid_utf8_dir.path()), None);
}

#[cfg(unix)]
#[test]
fn symlinked_file_or_dir_is_rejected() {
    use std::os::unix::fs::symlink;

    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("secret.txt");
    fs::write(&secret, "do not read me").unwrap();

    // Symlinked constraints.txt file
    let repo_file_link = tempfile::tempdir().unwrap();
    let dot_dir = repo_file_link.path().join(".agentscm");
    fs::create_dir_all(&dot_dir).unwrap();
    symlink(&secret, dot_dir.join("constraints.txt")).unwrap();
    assert_eq!(read_digest(repo_file_link.path()), None);

    // Symlinked .agentscm directory
    let outside_dir = tempfile::tempdir().unwrap();
    fs::write(outside_dir.path().join("constraints.txt"), "also rejected").unwrap();
    let repo_dir_link = tempfile::tempdir().unwrap();
    symlink(outside_dir.path(), repo_dir_link.path().join(".agentscm")).unwrap();
    assert_eq!(read_digest(repo_dir_link.path()), None);
}

#[test]
fn reads_from_nested_subdirectory_of_git_repo() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join(".git")).unwrap();
    write_constraints(dir.path(), b"Always run hub_surface.py.");
    let nested = dir.path().join("engine").join("src");
    fs::create_dir_all(&nested).unwrap();

    assert_eq!(
        read_digest_from_dir(&nested).as_deref(),
        Some("Always run hub_surface.py.")
    );
}

#[test]
fn dev_repo_constraints_file_is_valid_and_crisp() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    // The public export of engine/ has the test but not this development-repository root file.
    let root =
        crate::intent_cli::repo_root(manifest_dir).unwrap_or_else(|| manifest_dir.to_path_buf());
    if !root.join(".agentscm").join("constraints.txt").exists() {
        return;
    }
    let digest = read_digest_from_dir(manifest_dir)
        .expect("development repository .agentscm/constraints.txt should parse");
    assert!(
        digest.chars().count() <= 240,
        "development repository digest should be <= 240 chars, got {}",
        digest.chars().count()
    );
    assert!(digest.contains("hub_surface.py"));
    assert!(digest.contains("*_test.rs"));
}

#[test]
fn injects_into_session_start_context_and_preserves_existing_context() {
    let dir = tempfile::tempdir().unwrap();
    write_constraints(dir.path(), b"Keep hub surface at 284/92/244.");

    let payload = json!({"hook_event_name": "SessionStart", "session_id": "s1"});
    let existing = json!({
        "hookSpecificOutput": {
            "hookEventName": "SessionStart",
            "additionalContext": "Existing Hub context"
        }
    });
    let updated =
        crate::hook_cli::append_repo_constraints(existing, "claude", &payload, dir.path());
    let ctx = updated["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(ctx.starts_with("Existing Hub context\n\n"));
    assert!(ctx.ends_with("Repository constraints: Keep hub surface at 284/92/244."));

    // Empty reply still receives the digest
    let from_empty =
        crate::hook_cli::append_repo_constraints(json!({}), "claude", &payload, dir.path());
    assert_eq!(
        from_empty["hookSpecificOutput"]["additionalContext"].as_str(),
        Some("Repository constraints: Keep hub surface at 284/92/244.")
    );

    // Missing constraints file leaves reply untouched
    let empty_dir = tempfile::tempdir().unwrap();
    let untouched =
        crate::hook_cli::append_repo_constraints(json!({}), "claude", &payload, empty_dir.path());
    assert_eq!(untouched, json!({}));
}

#[test]
fn injects_into_mcp_initialize_within_host_budgets_and_agentscm_start() {
    use agentscm::hub::agent_rules;

    let dir = tempfile::tempdir().unwrap();
    let max_digest = "c".repeat(MAX_DIGEST_CHARS);
    write_constraints(dir.path(), max_digest.as_bytes());

    let mut init_result = json!({
        "protocolVersion": "2025-06-18",
        "instructions": agent_rules::mcp_instructions(false, false),
    });
    crate::client_mcp::append_constraints_to_initialize(&mut init_result, dir.path());
    // Idempotent on second call
    crate::client_mcp::append_constraints_to_initialize(&mut init_result, dir.path());

    let instructions = init_result["instructions"].as_str().unwrap();
    let expected_note = format_note(&max_digest);
    assert_eq!(instructions.matches(&expected_note).count(), 1);
    assert!(instructions.ends_with(&expected_note));
    for (host, budget) in agent_rules::MCP_INSTRUCTION_BUDGETS {
        let units = instructions.encode_utf16().count();
        assert!(units <= budget, "{host}: {units}/{budget} UTF-16 units");
    }

    // Successful agentscm_start reply gets the note appended once
    let mut start_reply = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": {
            "content": [{"type": "text", "text": "Work started."}]
        }
    });
    crate::client_mcp::append_constraints_to_start_reply(&mut start_reply, dir.path());
    crate::client_mcp::append_constraints_to_start_reply(&mut start_reply, dir.path());
    let content = start_reply["result"]["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert_eq!(content[1]["text"].as_str(), Some(expected_note.as_str()));

    // Error agentscm_start reply is not modified
    let mut err_reply = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "result": {
            "isError": true,
            "content": [{"type": "text", "text": "Refused."}]
        }
    });
    crate::client_mcp::append_constraints_to_start_reply(&mut err_reply, dir.path());
    assert_eq!(err_reply["result"]["content"].as_array().unwrap().len(), 1);
}
