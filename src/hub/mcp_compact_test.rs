use serde_json::json;
use tempfile::TempDir;

use super::advice;
use super::compact::Detail;
use super::mcp::{
    CHECKPOINT_PROJECTION_HEADER, CheckpointProjection, NARRATIVE_GUIDANCE, WorkCheckpointArgs,
    checkpoint_projection_metrics, compact_checkpoint_text, negotiate_checkpoint_projection,
    project_checkpoint_structured, record_work_status_followup, resolve_checkpoint, try_args,
};
use super::store::{self, ForgeIdentity, Store, mint_agent_token, unix_now};
use super::work::{WorkStart, WorkState};

const REPO: &str = "acme/widgets";

fn test_store() -> (TempDir, std::sync::Arc<dyn Store>, String) {
    let dir = TempDir::new().unwrap();
    let url = format!("sqlite://{}", dir.path().join("hub.sqlite").display());
    let store = store::open(&url).unwrap();
    let owner = store
        .upsert_user(
            &ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id: 42,
            },
            "alice",
        )
        .unwrap();
    let (token_id, _secret) = mint_agent_token(&*store, &owner.id, "agent-1", REPO, 3600).unwrap();
    (dir, store, token_id)
}

fn work_start(request_key: &str, title: &str, session: &str, scope: &[&str]) -> WorkStart {
    serde_json::from_value(json!({
        "request_key": request_key,
        "title": title,
        "session": session,
        "role": "lead",
        "scope": scope
    }))
    .unwrap()
}

#[test]
fn one_step_checkpoint_resolves_defaults_and_preserves_explicit_fences() {
    let (_dir, store, token) = test_store();
    let now = unix_now();
    let started = store
        .work_start(
            &token,
            &work_start(
                "compact-cp-1",
                "Compact checkpoint test",
                "sess-1",
                &["src/lib.rs"],
            ),
            now,
        )
        .unwrap();
    let initial_seq = started.item.updated_seq;
    let work_id = started.item.id.clone();

    // 1-step checkpoint omitting work_id, operation_id, generation, and expected_updated_seq.
    let raw = json!({
        "session": "sess-1",
        "kind": "progress",
        "summary": "Implemented 1-step checkpoint defaults"
    });
    let args: WorkCheckpointArgs = try_args(Some(&raw)).unwrap();
    let (cp, detail) = resolve_checkpoint(&*store, &token, args, None, now).unwrap();
    assert_eq!(detail, Detail::Compact);
    assert_eq!(cp.work_id, work_id);
    assert!(
        cp.operation_id.starts_with("op_") && cp.operation_id.len() > 3,
        "unexpected operation_id: {}",
        cp.operation_id
    );
    assert_eq!(cp.generation, started.item.generation);
    assert_eq!(cp.expected_updated_seq, Some(initial_seq));

    let first = store
        .work_checkpoint_with_transport(&token, &cp, None, now)
        .unwrap();
    assert_eq!(first.item.id, work_id);
    assert!(first.item.updated_seq > initial_seq);
    assert!(!first.receipt.replayed);

    // Compact text is concise compared to full JSON serialization.
    let compact_text = compact_checkpoint_text(&first);
    let full_json = serde_json::to_string(&first).unwrap();
    assert!(compact_text.contains(&work_id), "{compact_text}");
    assert!(
        compact_text.len() * 3 < full_json.len(),
        "compact ({}) should be much smaller than full ({})",
        compact_text.len(),
        full_json.len()
    );

    // A second 1-step checkpoint auto-generates a distinct operation_id and uses updated_seq.
    let raw2 = json!({
        "session": "sess-1",
        "kind": "progress",
        "summary": "Second 1-step checkpoint"
    });
    let args2: WorkCheckpointArgs = try_args(Some(&raw2)).unwrap();
    let (cp2, _) = resolve_checkpoint(&*store, &token, args2, None, now).unwrap();
    assert_ne!(cp2.operation_id, cp.operation_id);
    assert_eq!(cp2.expected_updated_seq, Some(first.item.updated_seq));
    let second = store
        .work_checkpoint_with_transport(&token, &cp2, None, now)
        .unwrap();
    assert!(second.item.updated_seq > first.item.updated_seq);

    // Explicit wrong expected_updated_seq MUST still fail optimistic concurrency check.
    let stale_raw = json!({
        "work_id": work_id,
        "operation_id": "explicit-stale-op",
        "generation": started.item.generation,
        "expected_updated_seq": initial_seq,
        "session": "sess-1",
        "kind": "progress",
        "summary": "Should be rejected by stale fence"
    });
    let stale_args: WorkCheckpointArgs = try_args(Some(&stale_raw)).unwrap();
    let (stale_cp, _) = resolve_checkpoint(&*store, &token, stale_args, None, now).unwrap();
    assert_eq!(stale_cp.expected_updated_seq, Some(initial_seq));
    assert!(
        store
            .work_checkpoint_with_transport(&token, &stale_cp, None, now)
            .is_err(),
        "explicit stale expected_updated_seq must still fail"
    );

    // Explicit wrong generation MUST still fail.
    let bad_gen_raw = json!({
        "work_id": work_id,
        "operation_id": "explicit-bad-gen",
        "generation": 99,
        "expected_updated_seq": second.item.updated_seq,
        "session": "sess-1",
        "kind": "progress",
        "summary": "Should be rejected by generation fence"
    });
    let bad_gen_args: WorkCheckpointArgs = try_args(Some(&bad_gen_raw)).unwrap();
    let (bad_gen_cp, _) = resolve_checkpoint(&*store, &token, bad_gen_args, None, now).unwrap();
    assert!(
        store
            .work_checkpoint_with_transport(&token, &bad_gen_cp, None, now)
            .is_err(),
        "explicit wrong generation must still fail"
    );
}

#[test]
fn one_step_checkpoint_errors_clearly_when_no_active_work_exists() {
    let (_dir, store, token) = test_store();
    let now = unix_now();

    // No Work at all for session.
    let raw = json!({
        "session": "empty-sess",
        "kind": "progress",
        "summary": "No work started"
    });
    let args: WorkCheckpointArgs = try_args(Some(&raw)).unwrap();
    let err = resolve_checkpoint(&*store, &token, args, None, now)
        .unwrap_err()
        .to_string();
    assert!(err.contains("no active Work"), "{err}");

    // Start then pause Work: omitting work_id should mention the paused work id.
    let started = store
        .work_start(
            &token,
            &work_start(
                "paused-only",
                "Paused task",
                "pause-sess",
                &["src/paused.rs"],
            ),
            now,
        )
        .unwrap();
    let pause_raw = json!({
        "session": "pause-sess",
        "kind": "pause",
        "summary": "Pausing for review"
    });
    let pause_args: WorkCheckpointArgs = try_args(Some(&pause_raw)).unwrap();
    let (pause_cp, _) = resolve_checkpoint(&*store, &token, pause_args, None, now).unwrap();
    let paused = store
        .work_checkpoint_with_transport(&token, &pause_cp, None, now)
        .unwrap();
    assert_eq!(paused.item.state, WorkState::Paused);

    let after_raw = json!({
        "session": "pause-sess",
        "kind": "progress",
        "summary": "After pause without work_id"
    });
    let after_args: WorkCheckpointArgs = try_args(Some(&after_raw)).unwrap();
    let err = resolve_checkpoint(&*store, &token, after_args, None, now)
        .unwrap_err()
        .to_string();
    assert!(err.contains(&started.item.id), "{err}");
}

#[test]
fn status_pulls_filtered_only_lists_overlapping_prs_unless_full_or_no_paths() {
    let prs = vec![
        json!({"number": 101, "title": "Fix billing", "author": {"login": "alice"}, "their_paths": ["src/billing/tax.rs"]}),
        json!({"number": 102, "title": "Update README", "author": {"login": "bob"}, "their_paths": ["README.md"]}),
        json!({"number": 103, "title": "Tweak CI", "author": {"login": "carol"}, "their_paths": [".github/workflows/ci.yml"]}),
    ];
    let held = vec!["src/billing/**".to_owned()];

    // Compact with active paths: only overlapping PR #101 is listed, other 2 summarized.
    let compact = advice::pulls_filtered(&prs, &held, false);
    assert!(compact.contains("PR #101"), "{compact}");
    assert!(!compact.contains("PR #102"), "{compact}");
    assert!(!compact.contains("PR #103"), "{compact}");
    assert!(
        compact.contains("2 other open pull requests do not overlap your paths"),
        "{compact}"
    );
    assert!(compact.contains("detail: full"), "{compact}");

    // Compact when NO PRs overlap: 1-line count only.
    let unrelated = vec!["src/other.rs".to_owned()];
    let none_overlap = advice::pulls_filtered(&prs, &unrelated, false);
    assert!(!none_overlap.contains("PR #101"), "{none_overlap}");
    assert!(
        none_overlap.contains("3 other open pull requests do not overlap your paths"),
        "{none_overlap}"
    );

    // detail: full lists all PRs regardless of active paths.
    let full = advice::pulls_filtered(&prs, &held, true);
    assert!(full.contains("PR #101"), "{full}");
    assert!(full.contains("PR #102"), "{full}");
    assert!(full.contains("PR #103"), "{full}");

    // No active paths: lists all PRs even in compact mode.
    let no_paths = advice::pulls_filtered(&prs, &[], false);
    assert!(no_paths.contains("PR #101"), "{no_paths}");
    assert!(no_paths.contains("PR #102"), "{no_paths}");
    assert!(no_paths.contains("PR #103"), "{no_paths}");
}

#[test]
fn narrative_guidance_is_compact_and_preserves_required_phrases() {
    assert!(
        NARRATIVE_GUIDANCE.len() < 300,
        "NARRATIVE_GUIDANCE grew to {} chars",
        NARRATIVE_GUIDANCE.len()
    );
    for phrase in [
        "Produce or reuse the return-to-work briefing now",
        "agentscm_briefing_pending",
        "agentscm_briefing_prepare",
        "agentscm_briefing_submit",
    ] {
        assert!(
            NARRATIVE_GUIDANCE.contains(phrase),
            "missing required phrase: {phrase}"
        );
    }
}

#[test]
fn checkpoint_projection_negotiation_defaults_full_and_honors_header_and_arg() {
    let empty = axum::http::HeaderMap::new();
    assert_eq!(
        negotiate_checkpoint_projection(None, &empty),
        CheckpointProjection::Full
    );
    assert_eq!(
        negotiate_checkpoint_projection(Some(CheckpointProjection::Receipt), &empty),
        CheckpointProjection::Receipt
    );

    let mut receipt_headers = axum::http::HeaderMap::new();
    receipt_headers.insert(
        CHECKPOINT_PROJECTION_HEADER,
        axum::http::HeaderValue::from_static("receipt"),
    );
    assert_eq!(
        negotiate_checkpoint_projection(None, &receipt_headers),
        CheckpointProjection::Receipt
    );
    // Explicit argument overrides header.
    assert_eq!(
        negotiate_checkpoint_projection(Some(CheckpointProjection::Full), &receipt_headers),
        CheckpointProjection::Full
    );
}

#[test]
fn checkpoint_receipt_projection_trims_clean_work_escalates_on_notices_and_instruments_followups() {
    let (_dir, store, token) = test_store();
    let now = unix_now();
    let scope = [
        "src/a.rs", "src/b.rs", "src/c.rs", "src/d.rs", "src/e.rs", "src/f.rs",
    ];
    let started = store
        .work_start(
            &token,
            &work_start("proj-1", "Projection test work", "sess-proj", &scope),
            now,
        )
        .unwrap();

    let raw = json!({
        "session": "sess-proj",
        "kind": "progress",
        "summary": "Halfway done with projection",
        "next_action": "Finish unit tests",
        "projection": "receipt"
    });
    let args: WorkCheckpointArgs = try_args(Some(&raw)).unwrap();
    let (cp, detail) = resolve_checkpoint(&*store, &token, args, None, now).unwrap();
    let result = store.work_checkpoint(&token, &cp, now).unwrap();

    let before = checkpoint_projection_metrics();

    // Default (Full) returns the full WorkCheckpointResult contract.
    let (full_val, escalated, full_meta) = project_checkpoint_structured(
        &result,
        detail,
        CheckpointProjection::Full,
        true,
        "tok-proj-full",
        "sess-proj",
        now,
    )
    .unwrap();
    assert!(!escalated);
    assert!(full_meta.is_none());
    assert!(full_val.get("item").is_some());
    assert!(full_val.get("projection").is_none());

    // Receipt projection trims WorkItem while preserving fences, receipt, blocker, next_action, claim_status, overlaps.
    let (receipt_val, escalated, receipt_meta) = project_checkpoint_structured(
        &result,
        detail,
        CheckpointProjection::Receipt,
        true,
        "tok-proj-receipt",
        "sess-a",
        now,
    )
    .unwrap();
    assert!(!escalated);
    assert!(receipt_meta.is_some());
    assert_eq!(receipt_val["projection"], "receipt");
    assert_eq!(receipt_val["work_id"], started.item.id);
    assert_eq!(receipt_val["state"], "active");
    assert_eq!(receipt_val["generation"], result.item.generation);
    assert_eq!(receipt_val["updated_seq"], result.item.updated_seq);
    assert_eq!(receipt_val["next_action"], "Finish unit tests");
    assert_eq!(receipt_val["claim_status"], "active");
    assert_eq!(
        receipt_val["receipt"]["operation_id"],
        result.receipt.operation_id
    );
    assert!(receipt_val.get("overlaps").is_some());
    assert!(receipt_val.get("item").is_none());
    let full_bytes = serde_json::to_vec(&full_val).unwrap().len();
    let receipt_bytes = serde_json::to_vec(&receipt_val).unwrap().len();
    assert!(
        receipt_bytes < full_bytes,
        "expected receipt ({receipt_bytes}B) < full ({full_bytes}B)"
    );

    // Escalates to full on wanted finished paths, detail=Full, overlaps, blocker, finish, stale/unknown claim.
    let (wanted_val, wanted_escalated, _) = project_checkpoint_structured(
        &result,
        detail,
        CheckpointProjection::Receipt,
        false,
        "tok-proj-wanted",
        "sess-proj",
        now,
    )
    .unwrap();
    assert!(wanted_escalated);
    assert!(wanted_val.get("item").is_some());

    let (full_detail_val, full_detail_escalated, _) = project_checkpoint_structured(
        &result,
        Detail::Full,
        CheckpointProjection::Receipt,
        true,
        "tok-proj-detail",
        "sess-proj",
        now,
    )
    .unwrap();
    assert!(full_detail_escalated);
    assert!(full_detail_val.get("item").is_some());

    let mut overlapped = result.clone();
    overlapped.overlaps.push(super::work::WorkScopeOverlap {
        item: result.item.clone(),
        your_scope: vec!["src/a.rs".into()],
        their_scope: vec!["src/a.rs".into()],
        reasons: Vec::new(),
    });
    let (overlap_val, overlap_escalated, _) = project_checkpoint_structured(
        &overlapped,
        detail,
        CheckpointProjection::Receipt,
        true,
        "tok-proj-overlap",
        "sess-proj",
        now,
    )
    .unwrap();
    assert!(overlap_escalated);
    assert!(overlap_val.get("item").is_some());

    let blocked_raw = json!({
        "session": "sess-proj",
        "kind": "blocker",
        "summary": "Waiting on review",
        "projection": "receipt"
    });
    let blocked_args: WorkCheckpointArgs = try_args(Some(&blocked_raw)).unwrap();
    let (blocked_cp, blocked_detail) =
        resolve_checkpoint(&*store, &token, blocked_args, None, now + 1).unwrap();
    let blocked = store.work_checkpoint(&token, &blocked_cp, now + 1).unwrap();
    let (blocked_val, blocked_escalated, _) = project_checkpoint_structured(
        &blocked,
        blocked_detail,
        CheckpointProjection::Receipt,
        true,
        "tok-proj-blocked",
        "sess-proj",
        now + 1,
    )
    .unwrap();
    assert!(blocked_escalated);
    assert!(blocked_val.get("item").is_some());

    let finish_raw = json!({
        "session": "sess-proj",
        "kind": "finish",
        "summary": "Completed work",
        "projection": "receipt"
    });
    let finish_args: WorkCheckpointArgs = try_args(Some(&finish_raw)).unwrap();
    let (finish_cp, finish_detail) =
        resolve_checkpoint(&*store, &token, finish_args, None, now + 2).unwrap();
    let finished = store.work_checkpoint(&token, &finish_cp, now + 2).unwrap();
    let (finish_val, finish_escalated, _) = project_checkpoint_structured(
        &finished,
        finish_detail,
        CheckpointProjection::Receipt,
        true,
        "tok-proj-finish",
        "sess-proj",
        now + 2,
    )
    .unwrap();
    assert!(finish_escalated);
    assert!(finish_val.get("item").is_some());

    for claim in [
        super::work::ClaimStatus::Stale,
        super::work::ClaimStatus::Unknown,
    ] {
        let mut non_active = result.clone();
        non_active.item.claim_status = claim;
        let (val, escalated, _) = project_checkpoint_structured(
            &non_active,
            detail,
            CheckpointProjection::Receipt,
            true,
            "tok-proj-claim",
            "sess-proj",
            now,
        )
        .unwrap();
        assert!(escalated);
        assert!(val.get("item").is_some());
    }

    // Different session sharing the same token does NOT consume sess-a's follow-up slot.
    record_work_status_followup("tok-proj-receipt", "sess-b", now + 5);
    let mid = checkpoint_projection_metrics();
    assert_eq!(
        mid.followup_work_status_reads,
        before.followup_work_status_reads
    );

    // Matching session within 60s increments followup_work_status_reads once.
    record_work_status_followup("tok-proj-receipt", "sess-a", now + 10);
    record_work_status_followup("tok-proj-receipt", "sess-a", now + 20);

    let after = checkpoint_projection_metrics();
    assert!(after.receipt_requests >= before.receipt_requests + 8);
    assert!(after.receipt_served > before.receipt_served);
    assert!(after.receipt_escalated >= before.receipt_escalated + 7);
    assert!(after.receipt_bytes_total >= before.receipt_bytes_total + receipt_bytes as u64);
    assert!(after.full_bytes_total >= before.full_bytes_total + full_bytes as u64);
    assert!(after.followup_work_status_reads > before.followup_work_status_reads);
}

#[tokio::test]
async fn mcp_http_negotiates_receipt_projection_overrides_escalates_and_tracks_followup() {
    let dir = TempDir::new().unwrap();
    let url = format!("sqlite://{}", dir.path().join("hub.sqlite").display());
    let store = store::open(&url).unwrap();
    let owner = store
        .upsert_user(
            &ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id: 99,
            },
            "alice",
        )
        .unwrap();
    let (_token_id, secret) =
        mint_agent_token(&*store, &owner.id, "agent-mcp", REPO, 3600).unwrap();
    let state = super::HubState::new(
        store,
        std::sync::Arc::new(
            crate::backend::LocalBackend::open(dir.path().join("objects")).unwrap(),
        ),
    );
    let app = super::mcp::routes().with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base = format!("http://{addr}/mcp");
    let client = reqwest::Client::new();

    let call_mcp = |body: serde_json::Value, receipt_header: bool, session_hdr: Option<&str>| {
        let mut req = client
            .post(&base)
            .bearer_auth(secret.expose())
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .body(body.to_string());
        if receipt_header {
            req = req.header(CHECKPOINT_PROJECTION_HEADER, "receipt");
        }
        if let Some(s) = session_hdr {
            req = req.header(super::cooperation::SESSION_HEADER, s);
        }
        async move {
            let text = req
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .text()
                .await
                .unwrap();
            serde_json::from_str::<serde_json::Value>(&text).unwrap()
        }
    };

    // tools/list advertises projection on agentscm_work_checkpoint.
    let list = call_mcp(
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}),
        false,
        None,
    )
    .await;
    let cp_tool = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "agentscm_work_checkpoint")
        .unwrap();
    assert_eq!(
        cp_tool["inputSchema"]["properties"]["projection"]["enum"],
        json!(["full", "receipt"])
    );

    // Start Work.
    let started = call_mcp(
        json!({
            "jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"agentscm_start","arguments":{
                "session":"sess-http-1","task":"HTTP projection test","paths":["src/a.rs","src/b.rs"]
            }}
        }),
        false,
        None,
    )
    .await;
    assert_eq!(started["result"]["isError"], false);

    // Header-negotiated receipt projection trims structuredContent and emits _meta metrics.
    let receipt_reply = call_mcp(
        json!({
            "jsonrpc":"2.0","id":3,"method":"tools/call",
            "params":{"name":"agentscm_work_checkpoint","arguments":{
                "session":"sess-http-1","kind":"progress","summary":"Checkpoint 1"
            }}
        }),
        true,
        None,
    )
    .await;
    let sc = &receipt_reply["result"]["structuredContent"];
    assert_eq!(sc["projection"], "receipt");
    assert!(sc.get("item").is_none());
    assert!(sc["receipt"]["operation_id"].is_string());
    assert!(
        receipt_reply["result"]["_meta"]["agentscm"]["checkpoint_projection"]["receipt_bytes"]
            .as_u64()
            .unwrap()
            > 0
    );

    // Explicit projection: "full" overrides the receipt header.
    let full_reply = call_mcp(
        json!({
            "jsonrpc":"2.0","id":4,"method":"tools/call",
            "params":{"name":"agentscm_work_checkpoint","arguments":{
                "session":"sess-http-1","kind":"progress","summary":"Checkpoint 2","projection":"full"
            }}
        }),
        true,
        None,
    )
    .await;
    assert!(
        full_reply["result"]["structuredContent"]
            .get("item")
            .is_some()
    );

    // Follow-up agentscm_work_status with matching session increments followup_work_status_reads.
    let before_followups = checkpoint_projection_metrics().followup_work_status_reads;
    let status_reply = call_mcp(
        json!({
            "jsonrpc":"2.0","id":5,"method":"tools/call",
            "params":{"name":"agentscm_work_status","arguments":{}}
        }),
        false,
        None,
    )
    .await;
    assert_eq!(status_reply["result"]["isError"], false);
    assert!(checkpoint_projection_metrics().followup_work_status_reads > before_followups);

    // kind: "finish" escalates to full WorkCheckpointResult even with receipt header.
    let finish_reply = call_mcp(
        json!({
            "jsonrpc":"2.0","id":6,"method":"tools/call",
            "params":{"name":"agentscm_work_checkpoint","arguments":{
                "session":"sess-http-1","kind":"finish","summary":"Done"
            }}
        }),
        true,
        None,
    )
    .await;
    assert!(
        finish_reply["result"]["structuredContent"]
            .get("item")
            .is_some()
    );

    server.abort();
}
