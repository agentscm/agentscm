use serde_json::{Value, json};

use super::TOOLS_CHANGED;
use super::tests::{client, proxied, proxied_as, saved, servers};

#[tokio::test]
async fn suppresses_redundant_list_changed_when_hub_tools_match_local_fallback() {
    let hub_tools = agentscm::hub::mcp::agent_tools();
    let listed = json!({"jsonrpc": "2.0", "id": 2, "result": {"tools": hub_tools}}).to_string();
    let (hub, _requests) = servers(&[
        (503, "application/json", "{\"error\":\"unavailable\"}"),
        (200, "application/json", &listed),
    ]);
    let input = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
    );
    let output = proxied(
        input,
        &saved(hub, "/checkout", "owner/repo"),
        "synthetic-token",
    )
    .await;
    let replies: Vec<Value> = output
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        replies.len(),
        2,
        "identical Hub tools/list must not emit redundant list_changed: {output}"
    );
    assert_eq!(replies[0]["result"]["tools"], replies[1]["result"]["tools"]);
}

#[tokio::test]
async fn emits_list_changed_when_hub_tools_differ_from_local_fallback() {
    let different_tools = agentscm::hub::mcp::all_agent_tools();
    let listed =
        json!({"jsonrpc": "2.0", "id": 2, "result": {"tools": different_tools}}).to_string();
    let (hub, _requests) = servers(&[
        (503, "application/json", "{\"error\":\"unavailable\"}"),
        (200, "application/json", &listed),
    ]);
    let input = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
    );
    let output = proxied(
        input,
        &saved(hub, "/checkout", "owner/repo"),
        "synthetic-token",
    )
    .await;
    let replies: Vec<Value> = output
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        replies.len(),
        3,
        "changed Hub tools/list must still emit list_changed: {output}"
    );
    assert_eq!(replies[2], *TOOLS_CHANGED);
}

#[test]
fn dormant_unconnected_serves_zero_tools_and_static_capabilities() {
    let init = super::local_result(
        &json!({"method": "initialize", "params": {"protocolVersion": "2025-06-18"}}),
        super::NOT_CONNECTED,
    )
    .unwrap();
    assert_eq!(init["capabilities"]["tools"]["listChanged"], false);

    let list = super::local_result(&json!({"method": "tools/list"}), super::NOT_CONNECTED).unwrap();
    assert_eq!(list["tools"], json!([]));
}

#[test]
fn compaction_veto_warns_when_remaining_turns_do_not_amortize_cold_write() {
    // 100k cached prefix compacted to 40k with only 2 turns left:
    // warm = 2 * 100k * 0.10 = 20k; compacted = 40k * 1.25 + 1 * 40k * 0.10 = 54k -> veto.
    let warning = super::compaction_veto_advisory(100_000, 40_000, 2);
    assert!(
        warning.is_some(),
        "expected compaction veto advisory when cold write exceeds remaining warm reads"
    );
    assert!(warning.unwrap().contains("defer mid-session compaction"));

    // 100k cached prefix compacted to 20k with 20 turns left:
    // warm = 20 * 100k * 0.10 = 200k; compacted = 20k * 1.25 + 19 * 20k * 0.10 = 63k -> allow.
    assert!(super::compaction_veto_advisory(100_000, 20_000, 20).is_none());
    assert!(super::compaction_veto_advisory(0, 20_000, 5).is_none());
}

fn tool_names(tools: &serde_json::Value) -> Vec<&str> {
    let mut names: Vec<&str> = tools
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    names
}

fn pinned_skills_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path()
            .join(agentscm::skill_workflow::supported::LOCK_PATH),
        include_bytes!("../agentscm-skills.lock.json"),
    )
    .unwrap();
    dir
}

#[test]
fn dormant_tools_list_records_mcp_compact_once_across_repeated_calls() {
    let config = tempfile::tempdir().unwrap();
    let input = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
    );
    let mut reader = std::io::Cursor::new(input.as_bytes());
    let mut out = Vec::new();
    let mut prompted = false;
    let mut update_notice = super::UpdateNoticeState::default();
    let mut recorded_mcp_compact = false;

    let waited = super::unconnected_in(
        &mut reader,
        &mut out,
        || Err::<(), String>(super::NOT_CONNECTED.to_owned()),
        std::time::Duration::from_millis(5),
        |_| Ok(false),
        &mut prompted,
        &mut update_notice,
        None,
        &mut recorded_mcp_compact,
        Some(config.path()),
        Some(&[]),
    )
    .unwrap();
    assert!(waited.is_none());
    assert!(recorded_mcp_compact);

    let replies: Vec<Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["result"]["tools"], json!([]));
    assert_eq!(replies[1]["result"]["tools"], json!([]));

    let overview = crate::savings_ledger::summarize_windows(config.path(), u64::MAX / 2);
    assert_eq!(overview.all_time.mcp_compacts, 1);
    assert_eq!(overview.all_time.est_tokens_saved, 2_400);
    assert_eq!(overview.sessions_all_time, 1);
}

#[test]
fn dormant_tools_list_attributes_mcp_compact_to_recorded_host_session() {
    use crate::client_session::{self, Process};

    let config = tempfile::tempdir().unwrap();
    let host = Process {
        pid: 4242,
        started: "Mon Nov  9 09:00:01 2026".into(),
        name: "claude".into(),
    };
    client_session::record_under(
        &client_session::directory(config.path()),
        &host,
        "native-42",
    )
    .unwrap();

    let input = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n";
    let mut reader = std::io::Cursor::new(input.as_bytes());
    let mut out = Vec::new();
    let mut prompted = false;
    let mut update_notice = super::UpdateNoticeState::default();
    let mut recorded_mcp_compact = false;

    super::unconnected_in(
        &mut reader,
        &mut out,
        || Err::<(), String>(super::NOT_CONNECTED.to_owned()),
        std::time::Duration::from_millis(5),
        |_| Ok(false),
        &mut prompted,
        &mut update_notice,
        None,
        &mut recorded_mcp_compact,
        Some(config.path()),
        Some(std::slice::from_ref(&host)),
    )
    .unwrap();

    // SessionEnd receipt for the host session includes the McpCompact event.
    let receipt = crate::savings_ledger::session_end_receipt(config.path(), "native-42")
        .expect("host session receipt must include McpCompact");
    assert!(
        receipt.contains("1 0-tool MCP session"),
        "receipt={receipt}"
    );

    // Another event in the same host session does not double-count sessions in summarize_windows.
    crate::savings_ledger::record_event(
        config.path(),
        "native-42",
        crate::savings_ledger::SavingsKind::DiscoverySlice,
    );
    let overview = crate::savings_ledger::summarize_windows(config.path(), u64::MAX / 2);
    assert_eq!(overview.sessions_all_time, 1);
    assert_eq!(overview.all_time.mcp_compacts, 1);
    assert_eq!(overview.all_time.discovery_slices, 1);
}

#[test]
fn hooked_connected_without_pinned_skills_serves_only_tools_its_rules_name() {
    let dir = tempfile::tempdir().unwrap();
    let mut tools = agentscm::hub::mcp::agent_tools();
    assert_eq!(tools.as_array().unwrap().len(), 14);
    let full_bytes = tools.to_string().len();
    super::apply_hooked_tools(&mut tools, dir.path(), true, None);
    assert_eq!(
        tool_names(&tools),
        [
            "agentscm_call",
            "agentscm_done",
            "agentscm_hub_message",
            "agentscm_start",
            "agentscm_work_checkpoint",
            "agentscm_work_transition",
        ]
    );
    // #1365's point was a smaller per-turn schema. The hooked list is bounded in absolute bytes
    // (#1385), so a property added to a listed tool shows up here: it was 13_938 before the trim.
    let hooked_bytes = tools.to_string().len();
    assert!(
        hooked_bytes <= BOUND,
        "{hooked_bytes} of {full_bytes} bytes"
    );

    let mut init = json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {"tools": {"listChanged": true}},
        "serverInfo": {"name": "agentscm", "version": "0.17.0"},
        "instructions": agentscm::hub::agent_rules::mcp_instructions(false, false),
    });
    super::apply_hooked_initialize(&mut init, dir.path(), true, None);
    assert_eq!(init["capabilities"]["tools"]["listChanged"], false);
    let instr = init["instructions"].as_str().unwrap();
    assert!(instr.len() < 560, "compact instructions too large: {instr}");
    // A hooked agent can only call what is listed (#1373): every tool its instructions, hooked
    // rules or pinned-skill instructions name must be in the list it is served.
    let skills_dir = pinned_skills_dir();
    let mut skills_init = json!({"instructions": "verbose"});
    super::apply_hooked_initialize(&mut skills_init, skills_dir.path(), true, None);
    let mut skills_tools = agentscm::hub::mcp::agent_tools();
    super::apply_hooked_tools(&mut skills_tools, skills_dir.path(), true, None);
    let rules = agentscm::hub::agent_rules::hooked_prose();
    let done_reply = hooked_done_reply();
    for (text, listed) in [
        (instr, &tools),
        (rules.as_str(), &tools),
        (skills_init["instructions"].as_str().unwrap(), &skills_tools),
        (crate::client_plugin::CLAUDE_SKILL.as_str(), &skills_tools),
        (crate::client_setup::HOOKED_SKILL.as_str(), &skills_tools),
        (done_reply.as_str(), &tools),
    ] {
        assert_named_tools_reachable(text, listed);
    }

    // Explicit AGENTSCM_MCP_TOOLS=core/all or unhooked mode keeps full tools untouched.
    for (hooked, env) in [(false, None), (true, Some("core")), (true, Some("all"))] {
        let mut kept = agentscm::hub::mcp::agent_tools();
        super::apply_hooked_tools(&mut kept, dir.path(), hooked, env);
        assert_eq!(kept.as_array().unwrap().len(), 14);
    }
}

#[test]
fn hooked_connected_with_pinned_skills_adds_the_skill_gate_tools() {
    let dir = pinned_skills_dir();
    let mut tools = agentscm::hub::mcp::agent_tools();
    super::apply_hooked_tools(&mut tools, dir.path(), true, None);
    assert_eq!(
        tool_names(&tools),
        [
            "agentscm_call",
            "agentscm_done",
            "agentscm_hub_message",
            "agentscm_skill_evidence",
            "agentscm_skill_list",
            "agentscm_skill_status",
            "agentscm_start",
            "agentscm_work_checkpoint",
            "agentscm_work_transition",
        ]
    );

    let mut init = json!({
        "capabilities": {"tools": {"listChanged": true}},
        "instructions": "verbose",
    });
    super::apply_hooked_initialize(&mut init, dir.path(), true, None);
    assert_eq!(init["capabilities"]["tools"]["listChanged"], false);
    let instr = init["instructions"].as_str().unwrap();
    assert!(instr.contains("agentscm_skill_status"));
    assert!(instr.contains("agentscm_skill_evidence"));

    // An empty skills lockfile adds no skill tools.
    let empty_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        empty_dir
            .path()
            .join(agentscm::skill_workflow::supported::LOCK_PATH),
        r#"{"version":1,"skills":[]}"#,
    )
    .unwrap();
    let mut empty_tools = agentscm::hub::mcp::agent_tools();
    super::apply_hooked_tools(&mut empty_tools, empty_dir.path(), true, None);
    assert_eq!(tool_names(&empty_tools).len(), 6);
}

#[test]
fn hooked_connected_preserves_read_only_token_tools_and_instructions() {
    let dir = tempfile::tempdir().unwrap();
    let mut ro_tools = json!([
        {"name": "agentscm_work_status"},
        {"name": "agentscm_work_overview"},
        {"name": "agentscm_work_preflight"},
    ]);
    super::apply_hooked_tools(&mut ro_tools, dir.path(), true, None);
    assert_eq!(
        tool_names(&ro_tools).len(),
        3,
        "a read-only list needs no passthrough"
    );

    let mut ro_init = json!({
        "capabilities": {"tools": {"listChanged": false}},
        "instructions": "Read-only AgentSCM access. Stay read-only.",
    });
    super::apply_hooked_initialize(&mut ro_init, dir.path(), true, None);
    assert_eq!(
        ro_init["instructions"],
        "Read-only AgentSCM access. Stay read-only."
    );
}

/// What the serialized hooked list may weigh (#1385); it was 13_938 bytes and now measures 8_275 (10_715 with pinned skills).
const BOUND: usize = 8_400;
const BOUND_WITH_SKILLS: usize = 10_850;

fn hooked_bytes(dir: &std::path::Path) -> usize {
    let mut tools = agentscm::hub::mcp::agent_tools();
    super::with_root(&mut tools);
    super::apply_hooked_tools(&mut tools, dir, true, None);
    tools.to_string().len()
}

#[test]
fn the_hooked_list_stays_within_its_byte_bound_with_and_without_pinned_skills() {
    let plain = tempfile::tempdir().unwrap();
    let (bare, skilled) = (
        hooked_bytes(plain.path()),
        hooked_bytes(pinned_skills_dir().path()),
    );
    eprintln!("hooked list bytes: {bare} without skills, {skilled} with");
    assert!(bare <= BOUND, "{bare}");
    assert!(skilled <= BOUND_WITH_SKILLS, "{skilled}");
}

#[test]
fn the_trimmed_hooked_schemas_list_what_notices_pass_and_keep_session_filling() {
    let dir = tempfile::tempdir().unwrap();
    let full = agentscm::hub::mcp::agent_tools();
    let session_before = super::session_tools(&full);
    let mut tools = full.clone();
    super::with_root(&mut tools);
    // The client fills `session` from the tools the Hub listed it on, before anything is trimmed.
    let session_listed = super::session_tools(&tools);
    super::apply_hooked_tools(&mut tools, dir.path(), true, None);
    assert_eq!(session_before, session_listed);
    let properties = |name: &str| -> Vec<String> {
        let tool = tools
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap();
        tool["inputSchema"]["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect()
    };
    for (tool, passed, dropped) in [
        (
            "agentscm_start",
            [
                "work_id",
                "role",
                "takeover_generation",
                "paths",
                "task",
                "session",
                "branch",
                "new_work",
                "started_by",
            ]
            .as_slice(),
            [
                "preflight",
                "issue_choice",
                "source",
                "request_key",
                "detail",
            ]
            .as_slice(),
        ),
        (
            "agentscm_work_checkpoint",
            [
                "work_id",
                "generation",
                "expected_updated_seq",
                "operation_id",
                "scope",
                "kind",
                "summary",
                "session",
            ]
            .as_slice(),
            ["source_refs", "projection", "usage", "turn_summary"].as_slice(),
        ),
    ] {
        let listed = properties(tool);
        for key in passed {
            assert!(listed.iter().any(|k| k == key), "{tool} lost {key}");
        }
        for key in dropped {
            assert!(!listed.iter().any(|k| k == key), "{tool} still lists {key}");
        }
    }
    let start = tools
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "agentscm_start")
        .unwrap();
    assert_eq!(
        start["inputSchema"]["properties"]["session"],
        json!({"type": "string"})
    );
    assert_eq!(start["inputSchema"]["required"], json!(["task"]));
}

/// Names `text` mentions that a hooked agent cannot call: not listed and not an AgentSCM tool
/// the passthrough could run.
fn assert_named_tools_reachable(text: &str, listed: &serde_json::Value) {
    let listed = tool_names(listed);
    let real = agentscm::hub::mcp::all_agent_tools();
    let real = tool_names(&real);
    for word in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        if word.starts_with("agentscm_") && word != "agentscm_" {
            assert!(
                listed.contains(&word) || listed.contains(&"agentscm_call") && real.contains(&word),
                "{word} is named but a hooked agent cannot call it: {text}"
            );
        }
    }
}

struct TestHub {
    base: String,
    secret: String,
    reader: String,
    _dir: tempfile::TempDir,
}

async fn test_hub() -> TestHub {
    use agentscm::hub::store::{self, ForgeIdentity};
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}", dir.path().join("hub.sqlite").display());
    let store = store::open(&url).unwrap();
    let objects = agentscm::backend::LocalBackend::open(dir.path().join("objects")).unwrap();
    let app = agentscm::hub::router(agentscm::hub::HubState::new(
        store.clone(),
        std::sync::Arc::new(objects),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    let user = store
        .upsert_user(
            &ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id: 1,
            },
            "user1",
        )
        .unwrap();
    let (_, secret) =
        store::mint_agent_token(&*store, &user.id, "agent", "owner/repo", 3600).unwrap();
    let (_, reader, _) =
        store::mint_bound_agent_token(&*store, &user.id, "reader", "owner/repo", 1, 600, true)
            .unwrap();
    TestHub {
        base,
        secret: secret.expose().to_owned(),
        reader: reader.expose().to_owned(),
        _dir: dir,
    }
}

fn call(id: u32, name: &str, arguments: Value) -> String {
    format!(
        "{}\n",
        json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}})
    )
}

fn replies(output: &str) -> Vec<Value> {
    output
        .lines()
        .map(|l| {
            let reply: Value = serde_json::from_str(l).unwrap();
            reply.get("result").unwrap_or(&reply["error"]).clone()
        })
        .collect()
}

/// A real Hub's completion reply, as a hooked client passes it on.
fn hooked_done_reply() -> String {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let hub = test_hub().await;
        let dir = tempfile::tempdir().unwrap();
        let connection = saved(hub.base.clone(), dir.path().to_str().unwrap(), "owner/repo");
        let input = call(
            1,
            "agentscm_start",
            json!({"task":"t","session":"s","paths":["a.rs"]}),
        ) + &call(
            2,
            "agentscm_done",
            json!({"session":"s","outcome":"complete","summary":"x"}),
        );
        let mut client = client(dir.path());
        let output = proxied_as(&input, &connection, &hub.secret, &mut client).await;
        let mut done = replies(&output)[1]["content"][0]["text"].clone();
        assert!(done.as_str().unwrap().contains("completed"), "{done}");
        super::hooked_done_reply(&mut done);
        done.as_str().unwrap().to_owned()
    })
}

#[tokio::test]
async fn the_passthrough_forwards_what_a_direct_call_would_and_refuses_other_names() {
    let hub = test_hub().await;
    let dir = tempfile::tempdir().unwrap();
    let connection = saved(hub.base.clone(), dir.path().to_str().unwrap(), "owner/repo");
    let run = |input: String, token: String| {
        let connection = connection.clone();
        let root = dir.path().to_owned();
        async move {
            let mut client = client(&root);
            replies(&proxied_as(&input, &connection, &token, &mut client).await)
        }
    };
    // Unlisted tools, by name: a good call, a call the Hub refuses, and one that is no tool.
    let mut input = String::new();
    for (id, name, arguments) in [
        (1, "agentscm_work_status", json!({})),
        (3, "agentscm_work_status", json!({"bogus": 1})),
        (5, "agentscm_no_such_tool", json!({})),
    ] {
        input += &call(id, name, arguments.clone());
        input += &call(
            id + 1,
            "agentscm_call",
            json!({"name": name, "arguments": arguments}),
        );
    }
    let both = run(input, hub.secret.clone()).await;
    for pair in both.chunks(2) {
        assert_eq!(pair[0]["isError"], pair[1]["isError"], "{pair:?}");
    }
    assert_eq!(both[0]["isError"], false, "{}", both[0]);
    assert_eq!(
        both[0]["structuredContent"]["counts"],
        both[1]["structuredContent"]["counts"]
    );
    // A refusal carries a fresh correlation id each time; everything else is the same.
    let refusal = |reply: &Value| {
        let mut error = reply
            .pointer("/structuredContent/error")
            .unwrap_or(reply)
            .clone();
        error.as_object_mut().unwrap().remove("correlation_id");
        error
    };
    assert_eq!(
        refusal(&both[2]),
        refusal(&both[3]),
        "the Hub refuses the same way"
    );
    assert_eq!(both[2]["isError"], true);
    // An unknown tool is a protocol error from the Hub, the same one both ways.
    for key in ["/code", "/data/error", "/data/recovery"] {
        assert_eq!(both[4].pointer(key), both[5].pointer(key), "{key}");
    }
    assert_eq!(both[4]["code"], -32602);

    // A name that is not an AgentSCM tool, itself, or a path never reaches the Hub.
    let mut input = String::new();
    for (id, arguments) in [
        json!({"name": "bash"}),
        json!({"name": "agentscm_call"}),
        json!({"name": "agentscm_../x"}),
        json!({"name": "agentscm_work_status", "arguments": "no"}),
        json!({}),
    ]
    .into_iter()
    .enumerate()
    {
        input += &call(id as u32 + 1, "agentscm_call", arguments);
    }
    let refused = run(input, hub.secret.clone()).await;
    for reply in &refused {
        assert_eq!(reply["isError"], true, "{reply}");
        assert!(
            reply["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("The call was not sent."),
            "{reply}"
        );
    }

    // A read-only token gets from the passthrough what it gets from a direct call: a refusal.
    let write = json!({"session": "s", "outcome": "complete", "summary": "x"});
    let input = call(1, "agentscm_done", write.clone())
        + &call(
            2,
            "agentscm_call",
            json!({"name": "agentscm_done", "arguments": write}),
        );
    let read_only = run(input, hub.reader.clone()).await;
    for reply in &read_only {
        assert_eq!(reply["data"]["error"], "read_only", "{reply}");
        assert_eq!(reply["code"], read_only[0]["code"]);
    }
}

#[tokio::test]
async fn trimmed_start_and_checkpoint_still_accept_every_property_they_dropped() {
    let hub = test_hub().await;
    let dir = tempfile::tempdir().unwrap();
    let connection = saved(hub.base.clone(), dir.path().to_str().unwrap(), "owner/repo");
    let start = json!({
        "task": "trim", "session": "s1", "paths": ["a.rs"],
        "request_key": "k1", "detail": "full", "related_work": [], "depends_on": [],
        "issue_choice": {"kind": "none_applies", "reason": "test"},
    });
    let mut client = client(dir.path());
    let output = proxied_as(
        &call(1, "agentscm_start", start),
        &connection,
        &hub.secret,
        &mut client,
    )
    .await;
    let started = &replies(&output)[0];
    assert_eq!(started["isError"], false, "{started}");
    let work = started["structuredContent"]["work"]["item"]["id"]
        .as_str()
        .or_else(|| started["structuredContent"]["item"]["id"].as_str())
        .unwrap_or_else(|| panic!("no work id: {started}"))
        .to_owned();
    let checkpoint = json!({
        "session": "s1", "work_id": work, "kind": "progress", "summary": "p",
        "projection": "receipt", "detail": "full", "turn_summary": "t",
        "usage": {"model": "m", "input_tokens": 1}, "related_work": [],
        "source_refs": [{"kind": "repository_path", "path": "a.rs"}],
    });
    let output = proxied_as(
        &call(2, "agentscm_work_checkpoint", checkpoint),
        &connection,
        &hub.secret,
        &mut client,
    )
    .await;
    let checkpointed = &replies(&output)[0];
    assert_eq!(checkpointed["isError"], false, "{checkpointed}");
}

#[test]
fn a_hooked_done_reply_names_the_passthrough_where_a_plain_one_names_feedback() {
    let plain = format!(
        "AgentSCM: completed “t”; released.{}",
        agentscm::hub::mcp::DONE_FEEDBACK
    );
    let mut result =
        json!({"content": [{"type": "text", "text": plain}], "structuredContent": {"n": 1}});
    super::hooked_done_reply(&mut result);
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("agentscm_call with name agentscm_feedback"),
        "{text}"
    );
    assert!(!text.contains("call agentscm_feedback if"), "{text}");
    assert_eq!(result["structuredContent"], json!({"n": 1}));
}

fn passthrough(arguments: Value) -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"agentscm_call","arguments":arguments}})
}

#[test]
fn the_passthrough_unwraps_to_exactly_the_direct_call_and_takes_nothing_else() {
    // `root`, `session` and every other argument travel inside `arguments`, unchanged.
    for (name, arguments) in [
        (
            "agentscm_done",
            json!({"outcome": "complete", "summary": "x", "root": "/other/repo", "session": "s"}),
        ),
        ("agentscm_work_status", json!({"work_id": "w"})),
    ] {
        let direct = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":arguments}});
        let mut wrapped = passthrough(json!({"name": name, "arguments": arguments}));
        super::unwrap_passthrough(&mut wrapped).unwrap();
        assert_eq!(wrapped, direct);
    }
    let mut no_arguments = passthrough(json!({"name": "agentscm_work_status"}));
    super::unwrap_passthrough(&mut no_arguments).unwrap();
    assert_eq!(
        no_arguments["params"],
        json!({"name": "agentscm_work_status"})
    );
    // A top-level `root` or a flat tool argument would be dropped, so the call is refused.
    for bad in [
        json!({"name": "agentscm_done", "root": "/other/repo", "arguments": {}}),
        json!({"name": "agentscm_done", "outcome": "complete"}),
        json!({"name": "agentscm_"}),
        json!("agentscm_done"),
    ] {
        let mut message = passthrough(bad.clone());
        let refused = super::unwrap_passthrough(&mut message).unwrap_err();
        assert!(
            refused.contains("The call was not sent."),
            "{bad}: {refused}"
        );
    }
}

#[test]
fn trimmed_hooked_schemas_let_an_unlisted_argument_through_a_validating_host() {
    let mut tools = agentscm::hub::mcp::agent_tools();
    super::apply_hooked_tools(&mut tools, tempfile::tempdir().unwrap().path(), true, None);
    for tool in tools.as_array().unwrap() {
        let trimmed = matches!(
            tool["name"].as_str(),
            Some("agentscm_start" | "agentscm_work_checkpoint")
        );
        assert_eq!(
            tool["inputSchema"].get("additionalProperties").is_none(),
            trimmed,
            "{}",
            tool["name"]
        );
    }
}
