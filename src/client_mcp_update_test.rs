use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::tests::{proxied, saved, servers};
use super::{UpdateNoticeState, append_update_restart_notice_with};
use crate::client_update::installed_newer_version_in;
use crate::quickstart::binary;

fn installed_name(version: &str) -> String {
    format!("agentscm-{version}{}", std::env::consts::EXE_SUFFIX)
}

fn sample_tool_reply(id: i64, raw_text: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "isError": false,
            "content": [{"type": "text", "text": raw_text}],
            "structuredContent": {"ok": true, "work_id": "wrk_123"}
        }
    })
}

fn setup_managed_pair(root: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let home = root.join("home");
    let bin_dir = binary::bin_dir(&home);
    std::fs::create_dir_all(&bin_dir).unwrap();
    let v13 = bin_dir.join(installed_name("0.13.0"));
    let v14 = bin_dir.join(installed_name("0.14.0"));
    std::fs::write(&v13, b"binary-0.13.0").unwrap();
    std::fs::write(&v14, b"binary-0.14.0-updated").unwrap();
    (home, bin_dir, v13, v14)
}

#[cfg(unix)]
#[test]
fn unix_symlink_update_appends_restart_notice_once_preserving_payload() {
    let temp = tempfile::tempdir().unwrap();
    let (home, bin_dir, running_exe, _) = setup_managed_pair(temp.path());
    std::os::unix::fs::symlink(installed_name("0.14.0"), bin_dir.join(binary::LINK)).unwrap();

    let raw_json = "{\"status\":\"active\",\"work_id\":\"wrk_123\"}";
    let mut first = sample_tool_reply(1, raw_json);
    let expected_structured = first["result"]["structuredContent"].clone();
    let mut state = UpdateNoticeState::default();

    append_update_restart_notice_with(&mut first, &mut state, &home, &running_exe, "0.13.0");
    assert!(state.notified);
    assert_eq!(
        first["result"]["content"][0]["text"].as_str(),
        Some(raw_json)
    );
    assert_eq!(first["result"]["structuredContent"], expected_structured);
    assert_eq!(
        first["result"]["content"][1]["text"].as_str(),
        Some("AgentSCM updated to v0.14.0; restart this session to load it.")
    );

    // A second tools/call in the same MCP session does not repeat the notice.
    let second_original = sample_tool_reply(2, raw_json);
    let mut second = second_original.clone();
    append_update_restart_notice_with(&mut second, &mut state, &home, &running_exe, "0.13.0");
    assert_eq!(second, second_original);
}

#[test]
fn windows_copy_appends_restart_notice_only_after_link_swaps_and_caches_unchanged_link() {
    let temp = tempfile::tempdir().unwrap();
    let (home, bin_dir, running_exe, v14) = setup_managed_pair(temp.path());
    let link = bin_dir.join(binary::LINK);
    let raw_json = "{\"ok\":true,\"items\":[]}";

    // 1. Staged 0.14.0 exists, but agentscm(.exe) still holds 0.13.0 (updated_locked):
    // must NOT emit a false restart notice before the link copy actually swaps.
    std::fs::copy(&running_exe, &link).unwrap();
    assert_eq!(
        installed_newer_version_in(&home, &running_exe, "0.13.0"),
        None
    );
    let mut state = UpdateNoticeState::default();
    let unswapped_original = sample_tool_reply(1, raw_json);
    let mut unswapped = unswapped_original.clone();
    append_update_restart_notice_with(&mut unswapped, &mut state, &home, &running_exe, "0.13.0");
    assert!(!state.notified);
    assert_eq!(unswapped, unswapped_original);

    // Repeating with unchanged link reuses cached stamp without false positives.
    let cached_state = state.clone();
    let mut unswapped_second = unswapped_original.clone();
    append_update_restart_notice_with(
        &mut unswapped_second,
        &mut state,
        &home,
        &running_exe,
        "0.13.0",
    );
    assert_eq!(state, cached_state);
    assert_eq!(unswapped_second, unswapped_original);

    // 2. Once agentscm(.exe) atomically swaps to v14 bytes, the next call invalidates the cached
    // link stamp and appends the restart notice exactly once.
    std::fs::copy(&v14, &link).unwrap();
    assert_eq!(
        installed_newer_version_in(&home, &running_exe, "0.13.0").as_deref(),
        Some("0.14.0")
    );
    let mut swapped_first = sample_tool_reply(2, raw_json);
    append_update_restart_notice_with(
        &mut swapped_first,
        &mut state,
        &home,
        &running_exe,
        "0.13.0",
    );
    assert!(state.notified);
    assert_eq!(
        swapped_first["result"]["content"][0]["text"].as_str(),
        Some(raw_json)
    );
    assert_eq!(
        swapped_first["result"]["content"][1]["text"].as_str(),
        Some("AgentSCM updated to v0.14.0; restart this session to load it.")
    );
    let swapped_second_original = sample_tool_reply(3, raw_json);
    let mut swapped_second = swapped_second_original.clone();
    append_update_restart_notice_with(
        &mut swapped_second,
        &mut state,
        &home,
        &running_exe,
        "0.13.0",
    );
    assert_eq!(swapped_second, swapped_second_original);
}

#[test]
fn emits_nothing_for_equal_older_unmanaged_or_dev_versions() {
    let temp = tempfile::tempdir().unwrap();
    let (home, bin_dir, running_exe, v14) = setup_managed_pair(temp.path());
    let link = bin_dir.join(binary::LINK);
    let raw_json = "{\"ok\":true}";
    let original = sample_tool_reply(1, raw_json);

    // Equal version (0.13.0 installed, 0.13.0 running).
    std::fs::copy(&running_exe, &link).unwrap();
    let mut reply = original.clone();
    let mut state = UpdateNoticeState::default();
    append_update_restart_notice_with(&mut reply, &mut state, &home, &running_exe, "0.13.0");
    assert!(!state.notified);
    assert_eq!(reply, original);

    // Older version (0.12.9 installed, 0.13.0 running).
    let v12 = bin_dir.join(installed_name("0.12.9"));
    std::fs::write(&v12, b"binary-0.12.9").unwrap();
    std::fs::copy(&v12, &link).unwrap();
    append_update_restart_notice_with(&mut reply, &mut state, &home, &running_exe, "0.13.0");
    assert!(!state.notified);
    assert_eq!(reply, original);

    // Newer version installed (0.14.0), but running executable is outside ~/.agentscm/bin.
    std::fs::copy(&v14, &link).unwrap();
    let outside_exe = temp.path().join("cargo-target-agentscm");
    std::fs::write(&outside_exe, b"outside").unwrap();
    append_update_restart_notice_with(&mut reply, &mut state, &home, &outside_exe, "0.13.0");
    assert!(!state.notified);
    assert_eq!(reply, original);

    // Newer version installed (0.14.0) and managed exe, but running version is +dev.
    append_update_restart_notice_with(&mut reply, &mut state, &home, &running_exe, "0.13.0+dev");
    assert!(!state.notified);
    assert_eq!(reply, original);

    // Installed version at ~/.agentscm/bin/agentscm is +dev -> emits nothing.
    let v_dev = bin_dir.join(installed_name("0.15.0+dev"));
    std::fs::write(&v_dev, b"binary-0.15.0-dev").unwrap();
    std::fs::copy(&v_dev, &link).unwrap();
    append_update_restart_notice_with(&mut reply, &mut state, &home, &running_exe, "0.13.0");
    assert!(!state.notified);
    assert_eq!(reply, original);
}

#[tokio::test]
async fn initialize_and_tools_list_remain_byte_identical_with_update_on_disk() {
    let temp = tempfile::tempdir().unwrap();
    let (home, bin_dir, running_exe, v14) = setup_managed_pair(temp.path());
    #[cfg(unix)]
    std::os::unix::fs::symlink(installed_name("0.14.0"), bin_dir.join(binary::LINK)).unwrap();
    #[cfg(not(unix))]
    std::fs::copy(&v14, bin_dir.join(binary::LINK)).unwrap();
    let _ = &v14;
    assert_eq!(
        installed_newer_version_in(&home, &running_exe, "0.13.0").as_deref(),
        Some("0.14.0")
    );

    let init_reply = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": {
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {"listChanged": false}},
            "serverInfo": {"name": "agentscm", "version": "0.13.0"},
            "instructions": "Coordinate shared edits."
        }
    })
    .to_string();
    let hub_tools = agentscm::hub::mcp::agent_tools();
    let list_reply = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "result": {"tools": hub_tools}
    })
    .to_string();

    let (hub, _requests) = servers(&[
        (200, "application/json", &init_reply),
        (200, "application/json", &list_reply),
        (200, "application/json", &init_reply),
        (200, "application/json", &list_reply),
    ]);
    let input = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
    );
    let output = proxied(
        input,
        &saved(hub, "/checkout", "owner/repo"),
        "synthetic-token",
    )
    .await;
    let raw_lines: Vec<&str> = output.lines().collect();
    assert_eq!(
        raw_lines.len(),
        4,
        "no list_changed or extra frames may be emitted: {output}"
    );
    assert_eq!(
        raw_lines[0], raw_lines[2],
        "initialize must stay byte-identical"
    );
    assert_eq!(
        raw_lines[1], raw_lines[3],
        "tools/list must stay byte-identical"
    );

    let parsed_init: Value = serde_json::from_str(raw_lines[0]).unwrap();
    assert_eq!(
        parsed_init["result"]["capabilities"]["tools"]["listChanged"],
        Value::Bool(false)
    );
    assert!(
        !output.contains("restart this session"),
        "initialize and tools/list must never carry update notices"
    );
}
