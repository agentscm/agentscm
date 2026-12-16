use super::{
    CaptureBinding, binding_for_payload, capture_status, deliver_pending, followed_binding,
    record_worker_delivery_error, save,
};
use crate::client_config;
use agentscm::change_capture::claude_code::{
    self, ActionRuleV1, CaptureRequest, NativeResultSourceV1,
};
use agentscm::change_capture::{LocalSpool, SpoolLimits, inspect_spool};
use agentscm::change_record::{
    ActionKindV1, AgentHarnessV1, ArtifactMediaV1, CaptureBatchV1, CaptureEnvelopeV1,
    CaptureModeV1, CapturedEventKindV1, CapturedEventV1, CoverageV1, RetentionClassV1,
    SCHEMA_VERSION_V1, SessionIdentityV1,
};
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .status()
        .unwrap();
    assert!(status.success(), "git {:?} failed", args);
}

fn init_git_repo(dir: &Path) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    git(
        dir,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/widgets.git",
        ],
    );
    fs::write(dir.join("README.md"), "hello\n").unwrap();
    git(dir, &["add", "README.md"]);
    git(dir, &["commit", "-q", "-m", "initial"]);
    dir.canonicalize().unwrap()
}

fn write_connection(config: &Path, root: &Path, hub: &str) -> client_config::Connection {
    let agentscm = config.join("agentscm");
    fs::create_dir_all(&agentscm).unwrap();
    let token = agentscm.join("token");
    fs::write(&token, "agentscm_test_token\n").unwrap();
    fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(
        agentscm.join("connections.json"),
        json!({
            "version": 1,
            "connections": [{
                "root": root,
                "origin_host": "github.com",
                "hub": hub,
                "repo": "acme/widgets",
                "token_file": token,
            }]
        })
        .to_string(),
    )
    .unwrap();
    client_config::load()
        .unwrap()
        .into_iter()
        .find(|connection| connection.root == root)
        .unwrap()
}

fn sample_event_envelope(
    op_id: &str,
    event_id: &str,
    artifact: Option<agentscm::change_record::ArtifactRefV1>,
) -> CaptureEnvelopeV1 {
    CaptureEnvelopeV1::EventBatch(CaptureBatchV1 {
        schema_version: SCHEMA_VERSION_V1,
        operation_id: op_id.into(),
        work_id: "wrk_fixture".into(),
        generation: 1,
        session: SessionIdentityV1 {
            harness: AgentHarnessV1::ClaudeCode,
            adapter_version: "1.0.0".into(),
            session_id: "session_fixture".into(),
            parent_session_id: None,
            capture_mode: CaptureModeV1::SharedConversation,
        },
        events: vec![CapturedEventV1 {
            event_id: event_id.into(),
            sequence: 1,
            observed_at: 1_800_000_000,
            kind: CapturedEventKindV1::UserPrompt,
            tool: None,
            artifact,
            setup: None,
            gap: None,
            boundary: None,
            subagent: None,
        }],
    })
}

#[derive(Clone)]
struct MockReply {
    status: u16,
    body: String,
}

async fn spawn_mock_hub(
    handler: impl Fn(&str, &str) -> MockReply + Send + Sync + 'static,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let Ok(n) = socket.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let head = String::from_utf8_lossy(&buf[..n]);
                let first_line = head.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let path = parts.next().unwrap_or("/");
                let reply = handler(method, path);
                let reason = match reply.status {
                    200 => "OK",
                    204 => "No Content",
                    403 => "Forbidden",
                    409 => "Conflict",
                    500 => "Internal Server Error",
                    _ => "Error",
                };
                let response = format!(
                    "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    reply.status,
                    reason,
                    reply.body.len(),
                    reply.body
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), task)
}

fn make_binding(
    root: &Path,
    spool: &LocalSpool,
    hub: &str,
    mode: CaptureModeV1,
    limits: SpoolLimits,
) -> CaptureBinding {
    CaptureBinding {
        enabled: true,
        root: root.to_path_buf(),
        spool: spool.root().to_path_buf(),
        spool_identity: Some(spool.identity()),
        repository: "acme/widgets".into(),
        hub: hub.into(),
        worktree_id: "checkout_test".into(),
        base_ref: "main".into(),
        setup_digest: "a".repeat(64),
        capture_mode: mode,
        claude_history_root: None,
        claude_settings: None,
        action_rules: vec![ActionRuleV1 {
            native_tool: "Bash".into(),
            kind: ActionKindV1::Execution,
            coverage: CoverageV1::Partial,
            result_source: NativeResultSourceV1::Unverified,
            recipe_digest: None,
        }],
        configured_recipes: vec![],
        spool_limits: limits,
        follows_hub: false,
    }
}

/// Makes every record backing off due again, as if its backoff had elapsed.
fn clear_backoff(spool: &LocalSpool) {
    let path = spool.root().join("delivery-refusals-v1.json");
    let Ok(bytes) = fs::read(&path) else { return };
    let mut refusals: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    for record in refusals.as_object_mut().unwrap().values_mut() {
        record["next_attempt_at"] = 0.into();
    }
    fs::write(&path, serde_json::to_vec(&refusals).unwrap()).unwrap();
}

fn capture_requests(requests: &Mutex<usize>) -> usize {
    *requests.lock().unwrap()
}

#[test]
fn delivery_failures_and_blocked_envelopes_record_reasons_for_inspect_and_status() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    client_config::in_isolated_config_home(|config| {
        let mode = Arc::new(Mutex::new("409".to_owned()));
        let mode_for_hub = Arc::clone(&mode);
        let (hub_url, server) = rt.block_on(spawn_mock_hub(move |method, path| {
            if path.contains("/sharing") {
                return MockReply {
                    status: 200,
                    body: r#"{"enabled":true,"opted_out":false,"notified":true,"sharing":true}"#
                        .into(),
                };
            }
            if path.contains("/missing") {
                return MockReply {
                    status: 404,
                    body: "{}".into(),
                };
            }
            let current = mode_for_hub.lock().unwrap().clone();
            if method == "PUT" && path.contains("/conversation/") {
                return match current.as_str() {
                    "body_403" => MockReply {
                        status: 403,
                        body: r#"{"error":{"code":"sharing_disabled","message":"repo sharing off"}}"#
                            .into(),
                    },
                    _ => MockReply {
                        status: 204,
                        body: String::new(),
                    },
                };
            }
            match current.as_str() {
                "409" => MockReply {
                    status: 409,
                    body: r#"{"error":{"code":"stale_generation","message":"work generation closed"}}"#
                        .into(),
                },
                "500" => MockReply {
                    status: 500,
                    body: r#"{"error":{"code":"internal","message":"database busy"}}"#.into(),
                },
                _ => MockReply {
                    status: 200,
                    body: r#"{"ok":true}"#.into(),
                },
            }
        }));

        let root = init_git_repo(&config.join("repo"));
        write_connection(config, &root, &hub_url);
        let limits = SpoolLimits::default();
        let spool = LocalSpool::open_with_limits(config.join("spool"), limits).unwrap();
        let binding = make_binding(
            &root,
            &spool,
            &hub_url,
            CaptureModeV1::SharedConversation,
            limits,
        );
        save(&[binding]).unwrap();

        let body_ref = spool
            .retain_artifact(
                br#"{"text":"hello"}"#,
                ArtifactMediaV1::Json,
                RetentionClassV1::SharedApproved,
            )
            .unwrap();
        let env = sample_event_envelope("op:diag:1", "evt:diag:1", Some(body_ref));
        spool.append(&env).unwrap();

        // 1. Before any delivery attempt: must NOT report healthy.
        let before = rt.block_on(capture_status(&root)).unwrap();
        assert_eq!(before["state"], "active");
        assert_eq!(before["healthy"], false, "{before}");
        assert_eq!(before["delivery"]["status"], "never_attempted", "{before}");
        assert_eq!(before["delivery"]["pending"], 1);
        let inspected = inspect_spool(spool.root()).unwrap();
        assert!(
            inspected
                .issues
                .iter()
                .any(|i| i.contains("no recorded delivery attempt")),
            "{:?}",
            inspected.issues
        );

        // 2. HTTP 409 rejection records sanitized reason and reports blocked.
        let report = rt.block_on(deliver_pending(&root, &spool)).unwrap();
        assert_eq!(report.delivered, 0);
        assert_eq!(report.blocked, 1);
        let st_409 = rt.block_on(capture_status(&root)).unwrap();
        assert_eq!(st_409["healthy"], false, "{st_409}");
        assert_eq!(st_409["delivery"]["status"], "blocked", "{st_409}");
        let failed = st_409["delivery"]["failed_records"].as_array().unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0]["status"], 409);
        assert!(
            failed[0]["reason"]
                .as_str()
                .unwrap()
                .contains("stale_generation"),
            "{}",
            failed[0]["reason"]
        );

        // 3. HTTP 500 records pass-level last_error and reports failing.
        clear_backoff(&spool);
        *mode.lock().unwrap() = "500".into();
        assert!(rt.block_on(deliver_pending(&root, &spool)).is_err());
        let st_500 = rt.block_on(capture_status(&root)).unwrap();
        assert_eq!(st_500["healthy"], false, "{st_500}");
        assert_eq!(st_500["delivery"]["status"], "failing", "{st_500}");
        assert!(
            st_500["delivery"]["last_error"]
                .as_str()
                .unwrap()
                .contains("HTTP 500"),
            "{st_500}"
        );

        // 4. Shared body upload 403 records body_upload_blocked reason.
        clear_backoff(&spool);
        *mode.lock().unwrap() = "body_403".into();
        let report = rt.block_on(deliver_pending(&root, &spool)).unwrap();
        assert_eq!(report.blocked, 1);
        let inspected = inspect_spool(spool.root()).unwrap();
        let delivery = inspected.delivery.as_ref().unwrap();
        assert_eq!(delivery.failed_records[0].status, Some(403));
        assert!(
            delivery.failed_records[0]
                .reason
                .contains("body upload blocked"),
            "{:?}",
            delivery.failed_records[0]
        );

        // 5. Success clears failures and transitions status back to healthy.
        clear_backoff(&spool);
        *mode.lock().unwrap() = "200".into();
        let report = rt.block_on(deliver_pending(&root, &spool)).unwrap();
        assert_eq!(report.delivered, 1);
        assert_eq!(report.blocked, 0);
        spool.compact_acknowledged(10).unwrap();
        let st_ok = rt.block_on(capture_status(&root)).unwrap();
        assert_eq!(st_ok["healthy"], true, "{st_ok}");
        assert_eq!(st_ok["delivery"]["status"], "healthy", "{st_ok}");
        assert_eq!(st_ok["delivery"]["pending"], 0);
        assert!(st_ok["delivery"]["last_error"].is_null());
        assert_eq!(
            st_ok["delivery"]["failed_records"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        let inspected = inspect_spool(spool.root()).unwrap();
        assert!(inspected.issues.is_empty(), "{:?}", inspected.issues);

        // 6. Fresh pending record after a healthy prior delivery reports "pending" and stays healthy.
        let fresh = sample_event_envelope("op:diag:2", "evt:diag:2", None);
        spool.append(&fresh).unwrap();
        let st_pending = rt.block_on(capture_status(&root)).unwrap();
        assert_eq!(st_pending["healthy"], true, "{st_pending}");
        assert_eq!(st_pending["delivery"]["status"], "pending", "{st_pending}");
        let inspected_pending = inspect_spool(spool.root()).unwrap();
        assert!(
            inspected_pending.issues.is_empty(),
            "{:?}",
            inspected_pending.issues
        );

        server.abort();
    });
}

#[test]
fn unreachable_hub_and_worker_error_record_reasons_for_inspect_and_status() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    client_config::in_isolated_config_home(|config| {
        let root = init_git_repo(&config.join("repo"));
        write_connection(config, &root, "http://127.0.0.1:9");
        let limits = SpoolLimits::default();
        let spool = LocalSpool::open_with_limits(config.join("spool"), limits).unwrap();
        let binding = make_binding(
            &root,
            &spool,
            "http://127.0.0.1:9",
            CaptureModeV1::MetadataOnly,
            limits,
        );
        save(&[binding]).unwrap();

        let env = sample_event_envelope("op:unreachable:1", "evt:unreachable:1", None);
        spool.append(&env).unwrap();

        assert!(rt.block_on(deliver_pending(&root, &spool)).is_err());
        let st = rt.block_on(capture_status(&root)).unwrap();
        assert_eq!(st["healthy"], false, "{st}");
        assert_eq!(st["delivery"]["status"], "failing", "{st}");
        assert!(
            st["delivery"]["last_error"]
                .as_str()
                .unwrap()
                .contains("unavailable"),
            "{st}"
        );

        // Worker-level pre-delivery error helper also persists cleanly.
        record_worker_delivery_error(&root, "missing auth token\nwith control chars");
        let inspected = inspect_spool(spool.root()).unwrap();
        assert_eq!(
            inspected
                .delivery
                .as_ref()
                .and_then(|d| d.last_error.as_deref()),
            Some("missing auth token with control chars")
        );
    });
}

#[test]
fn linked_worktree_followed_binding_resolves_connection_and_delivers() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    client_config::in_isolated_config_home(|config| {
        let (hub_url, server) = rt.block_on(spawn_mock_hub(|_method, path| {
            if path.contains("/sharing") {
                MockReply {
                    status: 200,
                    body: r#"{"enabled":true,"opted_out":false,"notified":true,"sharing":true}"#
                        .into(),
                }
            } else {
                MockReply {
                    status: 200,
                    body: r#"{"ok":true}"#.into(),
                }
            }
        }));

        let main_root = init_git_repo(&config.join("main-repo"));
        let wt_path = config.join("linked-wt");
        git(
            &main_root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt-branch",
                wt_path.to_str().unwrap(),
            ],
        );
        let wt_root = wt_path.canonicalize().unwrap();
        let conn = write_connection(config, &main_root, &hub_url);

        let (_binding, spool) = followed_binding(&wt_root, &conn, true)
            .unwrap()
            .expect("followed binding for linked worktree");
        let env = sample_event_envelope("op:wt:1", "evt:wt:1", None);
        spool.append(&env).unwrap();

        // Both binding_for_payload (used by delivery_worker) and capture_status must resolve the
        // main checkout's connection for the linked worktree.
        let bound = binding_for_payload(&json!({"cwd": wt_root}))
            .unwrap()
            .expect("linked worktree binding_for_payload");
        assert_eq!(bound.0.root, wt_root);

        let before = rt.block_on(capture_status(&wt_root)).unwrap();
        assert_eq!(before["current_connection"], true, "{before}");
        assert_eq!(before["state"], "active", "{before}");
        assert_eq!(before["healthy"], false, "{before}");
        assert_eq!(before["delivery"]["status"], "never_attempted", "{before}");

        let report = rt.block_on(deliver_pending(&wt_root, &spool)).unwrap();
        assert_eq!(report.delivered, 1);
        assert_eq!(report.blocked, 0);
        spool.compact_acknowledged(10).unwrap();

        let after = rt.block_on(capture_status(&wt_root)).unwrap();
        assert_eq!(after["healthy"], true, "{after}");
        assert_eq!(after["delivery"]["status"], "healthy", "{after}");

        server.abort();
    });
}

#[test]
fn end_to_end_multi_session_capture_and_delivery_stays_under_max_records() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    client_config::in_isolated_config_home(|config| {
        let delivered_requests = Arc::new(Mutex::new(0usize));
        let counter = Arc::clone(&delivered_requests);
        let (hub_url, server) = rt.block_on(spawn_mock_hub(move |_method, path| {
            if path.contains("/sharing") {
                MockReply {
                    status: 200,
                    body: r#"{"enabled":false,"opted_out":false,"notified":true,"sharing":false}"#
                        .into(),
                }
            } else {
                *counter.lock().unwrap() += 1;
                MockReply {
                    status: 200,
                    body: r#"{"ok":true}"#.into(),
                }
            }
        }));

        let root = init_git_repo(&config.join("repo"));
        write_connection(config, &root, &hub_url);
        let limits = SpoolLimits {
            max_records: 200,
            max_total_bytes: 16 * 1024 * 1024,
            max_artifact_bytes: 1024 * 1024,
        };
        let spool = LocalSpool::open_with_limits(config.join("spool"), limits).unwrap();
        let binding = make_binding(&root, &spool, &hub_url, CaptureModeV1::MetadataOnly, limits);
        save(&[binding]).unwrap();

        let now = 1_800_000_000_i64;
        for session_idx in 0..20 {
            let session_id = format!("sess_e2e_{session_idx}");
            let transcript = config.join(format!("{session_id}.jsonl"));
            let mut content = format!(
                "{{\"type\":\"queue-operation\",\"operation\":\"enqueue\",\"timestamp\":\"2026-10-24T01:00:00Z\",\"sessionId\":\"{session_id}\"}}\n"
            );
            for turn in 0..3 {
                content.push_str(&format!(
                    "{{\"type\":\"user\",\"uuid\":\"u-{session_idx}-{turn}\",\"timestamp\":\"2026-10-24T01:00:0{turn}Z\",\"sessionId\":\"{session_id}\",\"message\":{{\"role\":\"user\",\"content\":\"prompt {session_idx}:{turn}\"}}}}\n"
                ));
                content.push_str(&format!(
                    "{{\"type\":\"assistant\",\"uuid\":\"a-{session_idx}-{turn}\",\"timestamp\":\"2026-10-24T01:00:0{turn}Z\",\"sessionId\":\"{session_id}\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"reply {session_idx}:{turn}\"}},{{\"type\":\"tool_use\",\"id\":\"toolu_{session_idx}_{turn}\",\"name\":\"Read\",\"input\":{{\"file_path\":\"README.md\"}}}}]}}}}\n"
                ));
                content.push_str(&format!(
                    "{{\"type\":\"user\",\"uuid\":\"r-{session_idx}-{turn}\",\"timestamp\":\"2026-10-24T01:00:0{turn}Z\",\"sessionId\":\"{session_id}\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"toolu_{session_idx}_{turn}\",\"content\":\"ok\"}}]}}}}\n"
                ));
            }
            fs::write(&transcript, content).unwrap();
            let request = CaptureRequest {
                operation_prefix: format!("capture:e2e:{session_idx}"),
                work_id: format!("wrk_e2e_{session_idx}"),
                generation: 1,
                observed_session_id: session_id.clone(),
                canonical_session_id: session_id.clone(),
                parent_session_id: None,
                capture_mode: CaptureModeV1::MetadataOnly,
                live_capture_mode: CaptureModeV1::MetadataOnly,
                harness: AgentHarnessV1::ClaudeCode,
            };
            let captured = claude_code::capture_transcript(&transcript, &request, &spool).unwrap();
            assert!(captured.complete);
            assert_eq!(captured.report.gaps, 0);

            loop {
                let report = rt.block_on(deliver_pending(&root, &spool)).unwrap();
                if report.delivered == 0 {
                    break;
                }
            }
            // Rely strictly on production upkeep(now) — no manual compact_acknowledged().
            assert!(
                !spool.upkeep(now).unwrap(),
                "spool became full at session {session_idx}"
            );
            assert!(spool.usage().unwrap().records < limits.max_records);
        }

        assert!(*delivered_requests.lock().unwrap() > limits.max_records);
        let obs_count = fs::read_dir(spool.root().join("observations"))
            .unwrap()
            .count();
        assert!(
            obs_count < limits.max_records / 2,
            "observations should stay bounded via upkeep (found {obs_count})"
        );
        let status = rt.block_on(capture_status(&root)).unwrap();
        assert_eq!(status["healthy"], true, "{status}");
        assert_eq!(status["delivery"]["status"], "healthy", "{status}");

        server.abort();
    });
}

/// Runs `passes` delivery passes against a mock Hub answering every capture POST with
/// `status`/`body`; returns each pass's capture request count and the final spool. With
/// `waited`, every backoff has expired before each pass.
fn capture_passes(
    config: &Path,
    records: usize,
    status: u16,
    body: &'static str,
    passes: usize,
    waited: bool,
    check: impl FnOnce(&tokio::runtime::Runtime, &Path, &LocalSpool, &[usize]),
) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    {
        let requests = Arc::new(Mutex::new(0));
        let counted = Arc::clone(&requests);
        let (hub_url, server) = rt.block_on(spawn_mock_hub(move |method, path| {
            if path.contains("/sharing") {
                return MockReply {
                    status: 200,
                    body: r#"{"enabled":true,"opted_out":false,"notified":true,"sharing":true}"#
                        .into(),
                };
            }
            if method == "POST" && path.contains("/change-records/") {
                *counted.lock().unwrap() += 1;
            }
            MockReply {
                status,
                body: body.into(),
            }
        }));
        let root = init_git_repo(&config.join("repo"));
        write_connection(config, &root, &hub_url);
        let limits = SpoolLimits::default();
        let spool = LocalSpool::open_with_limits(config.join("spool"), limits).unwrap();
        save(&[make_binding(
            &root,
            &spool,
            &hub_url,
            CaptureModeV1::MetadataOnly,
            limits,
        )])
        .unwrap();
        for index in 0..records {
            let env = sample_event_envelope(
                &format!("op:cap:{index}"),
                &format!("evt:cap:{index}"),
                None,
            );
            spool.append(&env).unwrap();
        }
        let mut counts = Vec::new();
        for _ in 0..passes {
            if waited && spool.root().join("delivery-status-v1.json").exists() {
                clear_backoff(&spool);
            }
            let before = capture_requests(&requests);
            let _ = rt.block_on(deliver_pending(&root, &spool));
            counts.push(capture_requests(&requests) - before);
        }
        check(&rt, &root, &spool, &counts);
        server.abort();
    }
}

#[test]
fn refused_record_is_tombstoned_on_its_third_refusal_and_never_resent() {
    client_config::in_isolated_config_home(|config| {
        capture_passes(
            config,
            1,
            400,
            r#"{"error":"invalid_request","message":"bad event","retryable":false}"#,
            4,
            true,
            |rt, root, spool, counts| {
                // Dropped on the third refusal, then never sent again.
                assert_eq!(counts, [1, 1, 1, 0]);
                assert_eq!(spool.delivery_page(10, i64::MAX).unwrap().len(), 0);
                let status = rt.block_on(capture_status(root)).unwrap();
                assert_eq!(status["delivery"]["pending"], 0, "{status}");
                let rejected = status["delivery"]["rejected_records"].as_array().unwrap();
                assert_eq!(rejected.len(), 1, "{status}");
                assert_eq!(rejected[0]["status"], 400);
                assert!(
                    rejected[0]["reason"]
                        .as_str()
                        .unwrap()
                        .contains("invalid_request")
                );
            },
        );
    });
}

#[test]
fn retryable_refusals_are_never_dropped() {
    client_config::in_isolated_config_home(|config| {
        capture_passes(
            config,
            1,
            409,
            r#"{"error":"conflict","message":"busy","retryable":true}"#,
            4,
            true,
            |rt, root, _, counts| {
                assert_eq!(counts, [1, 1, 1, 1]);
                let status = rt.block_on(capture_status(root)).unwrap();
                assert_eq!(status["delivery"]["pending"], 1, "{status}");
                assert!(
                    status["delivery"]["rejected_records"]
                        .as_array()
                        .unwrap()
                        .is_empty()
                );
            },
        );
    });
}

#[test]
fn shape_refusals_naming_fields_are_never_dropped() {
    client_config::in_isolated_config_home(|config| {
        capture_passes(
            config,
            1,
            400,
            r#"{"error":"invalid_request","message":"unknown field","retryable":false,"fields":[{"field":"gap","message":"unknown"}]}"#,
            4,
            true,
            |rt, root, _, counts| {
                assert_eq!(counts, [1, 1, 1, 1]);
                let status = rt.block_on(capture_status(root)).unwrap();
                assert_eq!(status["delivery"]["pending"], 1, "{status}");
                assert!(
                    status["delivery"]["rejected_records"]
                        .as_array()
                        .unwrap()
                        .is_empty()
                );
            },
        );
    });
}

#[test]
fn refused_record_backs_off_instead_of_resending() {
    client_config::in_isolated_config_home(|config| {
        capture_passes(
            config,
            1,
            409,
            r#"{"error":"conflict","message":"busy"}"#,
            3,
            false,
            |rt, root, _, counts| {
                // One free retry on the next pass, then it waits out its backoff.
                assert_eq!(counts, [1, 1, 0]);
                let status = rt.block_on(capture_status(root)).unwrap();
                assert_eq!(status["delivery"]["pending"], 1, "{status}");
                assert_eq!(status["delivery"]["failed_records"][0]["status"], 409);
            },
        );
    });
}

#[test]
fn forbidden_stops_the_pass_and_keeps_records_pending() {
    client_config::in_isolated_config_home(|config| {
        capture_passes(
            config,
            3,
            403,
            r#"{"error":"forbidden","message":"revoked","retryable":false}"#,
            1,
            false,
            |rt, root, _, counts| {
                assert_eq!(counts, [1]);
                let status = rt.block_on(capture_status(root)).unwrap();
                assert_eq!(status["delivery"]["pending"], 3, "{status}");
                assert_eq!(
                    status["delivery"]["rejected_records"]
                        .as_array()
                        .unwrap()
                        .len(),
                    0
                );
            },
        );
    });
}

#[test]
fn status_keeps_sharing_and_stays_healthy_after_spool_eviction() {
    client_config::in_isolated_config_home(|config| {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (hub_url, server) = rt.block_on(spawn_mock_hub(|_, _| MockReply {
            status: 200,
            body: r#"{"enabled":true,"opted_out":false,"notified":true,"sharing":true}"#.into(),
        }));
        let root = init_git_repo(&config.join("repo"));
        write_connection(config, &root, &hub_url);
        let limits = SpoolLimits {
            max_records: 48,
            ..SpoolLimits::default()
        };
        let spool = LocalSpool::open_with_limits(config.join("spool"), limits).unwrap();
        save(&[make_binding(
            &root,
            &spool,
            &hub_url,
            CaptureModeV1::SharedConversation,
            limits,
        )])
        .unwrap();
        let delivered = sample_event_envelope("status:delivered", "status:delivered", None);
        spool.append(&delivered).unwrap();
        assert_eq!(
            rt.block_on(deliver_pending(&root, &spool))
                .unwrap()
                .delivered,
            1
        );
        let before = rt.block_on(capture_status(&root)).unwrap();
        assert_eq!(before["delivery"]["evicted"], 0, "{before}");
        assert!(
            !before["session_start"]
                .as_str()
                .unwrap()
                .contains("dropped locally"),
            "{before}"
        );
        for index in 0..80 {
            let id = format!("status:{index}");
            spool
                .append(&sample_event_envelope(&id, &id, None))
                .unwrap();
        }
        let status = rt.block_on(capture_status(&root)).unwrap();
        assert_eq!(status["healthy"], true, "{status}");
        assert_eq!(status["delivery"]["status"], "pending", "{status}");
        assert!(
            !status["delivery"]["rejected_records"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        let evicted = status["delivery"]["evicted"].as_u64().unwrap();
        assert!(evicted > 0, "{status}");
        let session_start = status["session_start"].as_str().unwrap();
        assert!(session_start.contains("sharing is on"), "{status}");
        assert!(
            session_start.contains(&format!(
                "{evicted} capture records were dropped locally at the spool limit"
            )),
            "{status}"
        );
        assert!(status.get("store_full").is_none() && status.get("store_full_fix").is_none());
        server.abort();
    });
}

fn age_spool(path: &Path, modified: std::time::SystemTime) {
    for entry in fs::read_dir(path).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            age_spool(&entry.path(), modified);
        } else {
            fs::File::open(entry.path())
                .unwrap()
                .set_modified(modified)
                .unwrap();
        }
    }
    fs::File::open(path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
}

fn managed_spools(config: &Path) -> PathBuf {
    let directory = config.join("agentscm/capture-spools");
    fs::create_dir_all(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    directory
}

#[test]
fn sweep_removes_only_idle_and_positively_identified_unbound_spools() {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    let temp = tempfile::tempdir().unwrap();
    let directory = managed_spools(temp.path());
    let now: SystemTime = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let boundary = now - super::IDLE_SPOOL_AGE;
    let old = boundary - Duration::from_secs(1);
    let expired = LocalSpool::open(directory.join("expired")).unwrap();
    let exact = LocalSpool::open(directory.join("exact")).unwrap();
    let recent = LocalSpool::open(directory.join("recent")).unwrap();
    let busy = LocalSpool::open(directory.join("busy")).unwrap();
    let interrupted_cleanup = LocalSpool::open(directory.join("interrupted-cleanup")).unwrap();
    fs::remove_file(interrupted_cleanup.root().join("managed-capture.lock")).unwrap();
    age_spool(interrupted_cleanup.root(), old);
    let symlink_inside = LocalSpool::open(directory.join("symlink-inside")).unwrap();
    let wrong_identity = LocalSpool::open(directory.join("wrong-identity")).unwrap();
    fs::copy(
        expired.root().join("capture-spool-v4.json"),
        wrong_identity.root().join("capture-spool-v4.json"),
    )
    .unwrap();
    let non_spool = directory.join("non-spool");
    fs::create_dir(&non_spool).unwrap();
    fs::set_permissions(&non_spool, fs::Permissions::from_mode(0o700)).unwrap();
    for path in [
        expired.root(),
        recent.root(),
        busy.root(),
        wrong_identity.root(),
        &non_spool,
    ] {
        age_spool(path, old);
    }
    age_spool(exact.root(), boundary);
    let recent_file = recent.root().join("outbox/recent");
    fs::write(&recent_file, "recent").unwrap();
    fs::File::open(recent.root().join("outbox"))
        .unwrap()
        .set_modified(old)
        .unwrap();
    fs::File::open(recent_file)
        .unwrap()
        .set_modified(now)
        .unwrap();
    let outside = LocalSpool::open(temp.path().join("outside")).unwrap();
    age_spool(outside.root(), old);
    let link = directory.join("symlink");
    std::os::unix::fs::symlink(outside.root(), &link).unwrap();
    std::os::unix::fs::symlink(outside.root(), symlink_inside.root().join("external")).unwrap();
    fs::File::open(symlink_inside.root())
        .unwrap()
        .set_modified(old)
        .unwrap();
    let lock = fs::File::open(busy.root().join("spool.lock")).unwrap();
    lock.try_lock().unwrap();

    super::sweep_idle_spools(temp.path(), now);

    assert!(!expired.root().exists());
    assert!(!interrupted_cleanup.root().exists());
    for path in [
        exact.root(),
        recent.root(),
        busy.root(),
        wrong_identity.root(),
        symlink_inside.root(),
        &non_spool,
        &link,
        outside.root(),
    ] {
        assert!(path.exists(), "sweep removed {}", path.display());
    }
}

#[test]
fn sweep_expires_dead_followed_bindings_and_resolves_spool_aliases() {
    use std::time::{Duration, SystemTime};

    client_config::in_isolated_config_home(|config| {
        let directory = managed_spools(config);
        let alias = config.join("alias");
        std::os::unix::fs::symlink(&directory, &alias).unwrap();
        let now = SystemTime::now();
        let mut bindings = Vec::new();
        for (name, follows_hub, checkout_exists) in [
            ("dead-followed", true, false),
            ("live-followed", true, true),
            ("dead-manual", false, false),
        ] {
            let root = config.join(name);
            fs::create_dir(&root).unwrap();
            if !checkout_exists {
                fs::remove_dir(&root).unwrap();
            }
            let spool = LocalSpool::open(directory.join(name)).unwrap();
            let mut binding = make_binding(
                &root,
                &spool,
                "http://127.0.0.1:9",
                CaptureModeV1::MetadataOnly,
                SpoolLimits::default(),
            );
            binding.follows_hub = follows_hub;
            binding.spool = alias.join(name);
            bindings.push(binding);
            age_spool(spool.root(), now - Duration::from_secs(31 * 86_400));
        }
        save(&bindings).unwrap();

        super::sweep_idle_spools(config, now);

        let retained = super::load().unwrap();
        assert_eq!(
            retained
                .iter()
                .map(|binding| &binding.root)
                .collect::<Vec<_>>(),
            vec![&bindings[1].root, &bindings[2].root]
        );
        assert!(!bindings[0].spool.exists());
        assert!(bindings[1].spool.exists());
        assert!(bindings[2].spool.exists());
    });
}

#[test]
fn sweep_leaves_spools_intact_when_binding_config_is_corrupt() {
    use std::time::{Duration, SystemTime};

    let temp = tempfile::tempdir().unwrap();
    let spool = LocalSpool::open(managed_spools(temp.path()).join("unclassified")).unwrap();
    let now = SystemTime::now();
    age_spool(spool.root(), now - Duration::from_secs(31 * 86_400));
    fs::write(temp.path().join("agentscm/change-capture.json"), b"{").unwrap();

    super::sweep_idle_spools(temp.path(), now);

    assert!(spool.root().exists());
}

#[test]
fn forget_gives_an_old_spool_a_fresh_idle_grace_period() {
    use std::time::{Duration, SystemTime};

    client_config::in_isolated_config_home(|config| {
        let root = config.canonicalize().unwrap().join("removed-checkout");
        let spool = LocalSpool::open(managed_spools(config).join("retained")).unwrap();
        let mut binding = make_binding(
            &root,
            &spool,
            "http://127.0.0.1:9",
            CaptureModeV1::MetadataOnly,
            SpoolLimits::default(),
        );
        binding.enabled = false;
        save(&[binding]).unwrap();
        age_spool(
            spool.root(),
            SystemTime::now() - Duration::from_secs(30 * 86_400),
        );

        let result = super::forget(super::ForgetArgs { root }).unwrap();

        assert_eq!(result["spool_retained"], true);
        assert!(super::load().unwrap().is_empty());
        super::sweep_idle_spools(config, SystemTime::now());
        assert!(spool.root().exists());
        let refreshed = fs::metadata(spool.root()).unwrap().modified().unwrap();
        super::sweep_idle_spools(
            config,
            refreshed + super::IDLE_SPOOL_AGE + Duration::from_secs(1),
        );
        assert!(!spool.root().exists());
    });
}
