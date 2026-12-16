use super::drain_delivery;
use crate::change_capture_client::CaptureBinding;
use crate::client_config;
use agentscm::change_capture::claude_code::{
    self, ActionRuleV1, CaptureRequest, NativeResultSourceV1,
};
use agentscm::change_capture::{LocalSpool, SpoolLimits};
use agentscm::change_record::{
    ActionKindV1, AgentHarnessV1, CaptureBatchV1, CaptureEnvelopeV1, CaptureModeV1,
    CapturedEventKindV1, CapturedEventV1, CoverageV1, SCHEMA_VERSION_V1, SessionIdentityV1,
};
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn init_git_repo(dir: &Path) -> std::path::PathBuf {
    fs::create_dir_all(dir).unwrap();
    for args in [
        vec!["init", "-q", "-b", "main"],
        vec![
            "remote",
            "add",
            "origin",
            "https://github.com/acme/widgets.git",
        ],
    ] {
        assert!(
            Command::new("git")
                .current_dir(dir)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    dir.canonicalize().unwrap()
}

#[test]
fn drain_delivery_triggers_upkeep_automatically_when_spool_passes_upkeep_threshold() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    client_config::in_isolated_config_home(|config| {
        let (hub_url, server) = rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 65536];
                        let _ = socket.read(&mut buf).await;
                        let body = r#"{"ok":true}"#;
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                    });
                }
            });
            (format!("http://127.0.0.1:{}", addr.port()), task)
        });

        let root = init_git_repo(&config.join("repo"));
        let agentscm_dir = config.join("agentscm");
        fs::create_dir_all(&agentscm_dir).unwrap();
        let token = agentscm_dir.join("token");
        fs::write(&token, "agentscm_test_token\n").unwrap();
        fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(
            agentscm_dir.join("connections.json"),
            json!({
                "version": 1,
                "connections": [{
                    "root": root,
                    "origin_host": "github.com",
                    "hub": hub_url,
                    "repo": "acme/widgets",
                    "token_file": token,
                }]
            })
            .to_string(),
        )
        .unwrap();

        let limits = SpoolLimits {
            max_records: 160,
            max_total_bytes: 16 * 1024 * 1024,
            max_artifact_bytes: 1024 * 1024,
        };
        let spool = LocalSpool::open_with_limits(config.join("spool"), limits).unwrap();
        let binding = CaptureBinding {
            enabled: true,
            root: root.clone(),
            spool: spool.root().to_path_buf(),
            spool_identity: Some(spool.identity()),
            repository: "acme/widgets".into(),
            hub: hub_url,
            worktree_id: "checkout_test".into(),
            base_ref: "main".into(),
            setup_digest: "a".repeat(64),
            capture_mode: CaptureModeV1::MetadataOnly,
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
        };
        crate::hub_cli::write_private(
            &config.join("agentscm/change-capture.json"),
            &json!({"version": 5, "bindings": [binding]}).to_string(),
        )
        .unwrap();

        // Capture across many sessions relying ONLY on drain_delivery (no manual upkeep or
        // compact_acknowledged). Without post-delivery upkeep in drain_delivery, the spool
        // fills and capture_transcript fails well before session 24.
        let requested = config.join("delivery.requested");
        for session_idx in 0..24 {
            let session_id = format!("sess_worker_{session_idx}");
            let transcript = config.join(format!("{session_id}.jsonl"));
            let mut content = format!(
                "{{\"type\":\"queue-operation\",\"operation\":\"enqueue\",\"timestamp\":\"2026-10-24T01:00:00Z\",\"sessionId\":\"{session_id}\"}}\n"
            );
            for turn in 0..3 {
                content.push_str(&format!(
                    "{{\"type\":\"user\",\"uuid\":\"u-{session_idx}-{turn}\",\"timestamp\":\"2026-10-24T01:00:0{turn}Z\",\"sessionId\":\"{session_id}\",\"message\":{{\"role\":\"user\",\"content\":\"prompt {session_idx}:{turn}\"}}}}\n"
                ));
                content.push_str(&format!(
                    "{{\"type\":\"assistant\",\"uuid\":\"a-{session_idx}-{turn}\",\"timestamp\":\"2026-10-24T01:00:0{turn}Z\",\"sessionId\":\"{session_id}\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"reply {session_idx}:{turn}\"}}]}}}}\n"
                ));
            }
            fs::write(&transcript, content).unwrap();
            let request = CaptureRequest {
                operation_prefix: format!("capture:worker:{session_idx}"),
                work_id: format!("wrk_worker_{session_idx}"),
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

            fs::write(&requested, "").unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            rt.block_on(drain_delivery(&root, &requested, deadline, None))
                .unwrap();
            assert!(
                spool.usage().unwrap().records < limits.max_records,
                "spool exceeded cap at session {session_idx}"
            );
        }

        // Post-delivery upkeep must have compacted acknowledged records and pruned observations.
        assert!(
            fs::read_dir(spool.root().join("observations"))
                .unwrap()
                .count()
                < limits.max_records / 2
        );
        server.abort();
    });
}

/// Hook and MCP proofs of one start race on the same cursor; losing that race is not a failure (#969).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_native_start_proofs_all_succeed() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source.jsonl");
    let association = crate::client_session::CaptureAssociation {
        session: "11111111-1111-4111-8111-111111111111".into(),
        harness: AgentHarnessV1::Codex,
        hub: "https://hub.example".into(),
        repo: "acme/widgets".into(),
        checkout: temp.path().to_path_buf(),
        work_id: format!("wrk_{}", "1".repeat(32)),
        generation: 1,
        native_start_verified: true,
    };
    let header = json!({"type":"session_meta", "ordinal":0,
        "payload":{"id":association.session,"subagent_history_start_ordinal":0}});
    let start = json!({"type":"event_msg", "ordinal":1,
        "payload":{"type":"item_completed", "thread_id":association.session,
            "item":{"type":"McpToolCall","id":"start-1","server":"agentscm","tool":"agentscm_start",
                "status":"completed","arguments":{"session":association.session},
                "result":{"isError":false,"structuredContent":{"claim_acquired":true,
                    "work":{"item":{"id":association.work_id,"generation":1,"repository":association.repo}}}}}}});
    fs::write(&source, format!("{header}\n{start}\n")).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let proofs: Vec<_> = (0..16)
        .map(|_| {
            let (association, source, config) = (
                association.clone(),
                source.clone(),
                temp.path().to_path_buf(),
            );
            tokio::spawn(async move {
                super::native_start_proven(&config, &association, &source, deadline).await
            })
        })
        .collect();
    for proof in proofs {
        assert!(proof.await.unwrap());
    }
}

#[test]
fn stale_records_are_sent_at_most_three_times_then_never() {
    const RECORDS: usize = 70;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    client_config::in_isolated_config_home(|config| {
        let requests = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&requests);
        let (hub_url, server) = rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
                    let counted = Arc::clone(&counted);
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 65536];
                        let n = socket.read(&mut buf).await.unwrap_or(0);
                        let (status, body) = if String::from_utf8_lossy(&buf[..n])
                            .contains("/change-records/")
                        {
                            counted.fetch_add(1, Ordering::SeqCst);
                            (
                                "400 Bad Request",
                                r#"{"error":"invalid_request","message":"stale","retryable":false}"#,
                            )
                        } else {
                            ("200 OK", r#"{"ok":true}"#)
                        };
                        let response = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                    });
                }
            });
            (format!("http://127.0.0.1:{}", addr.port()), task)
        });

        let root = init_git_repo(&config.join("repo"));
        let agentscm_dir = config.join("agentscm");
        fs::create_dir_all(&agentscm_dir).unwrap();
        let token = agentscm_dir.join("token");
        fs::write(&token, "agentscm_test_token\n").unwrap();
        fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(
            agentscm_dir.join("connections.json"),
            json!({
                "version": 1,
                "connections": [{
                    "root": root,
                    "origin_host": "github.com",
                    "hub": hub_url,
                    "repo": "acme/widgets",
                    "token_file": token,
                }]
            })
            .to_string(),
        )
        .unwrap();
        let limits = SpoolLimits::default();
        let spool = LocalSpool::open_with_limits(config.join("spool"), limits).unwrap();
        let binding = CaptureBinding {
            enabled: true,
            root: root.clone(),
            spool: spool.root().to_path_buf(),
            spool_identity: Some(spool.identity()),
            repository: "acme/widgets".into(),
            hub: hub_url,
            worktree_id: "checkout_test".into(),
            base_ref: "main".into(),
            setup_digest: "a".repeat(64),
            capture_mode: CaptureModeV1::MetadataOnly,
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
        };
        crate::hub_cli::write_private(
            &config.join("agentscm/change-capture.json"),
            &json!({"version": 5, "bindings": [binding]}).to_string(),
        )
        .unwrap();
        for index in 0..RECORDS {
            spool
                .append(&CaptureEnvelopeV1::EventBatch(CaptureBatchV1 {
                    schema_version: SCHEMA_VERSION_V1,
                    operation_id: format!("op:stale:{index}"),
                    work_id: "wrk_stale".into(),
                    generation: 1,
                    session: SessionIdentityV1 {
                        harness: AgentHarnessV1::ClaudeCode,
                        adapter_version: "1.0.0".into(),
                        session_id: "session_stale".into(),
                        parent_session_id: None,
                        capture_mode: CaptureModeV1::MetadataOnly,
                    },
                    events: vec![CapturedEventV1 {
                        event_id: format!("evt:stale:{index}"),
                        sequence: 1,
                        observed_at: 1_800_000_000,
                        kind: CapturedEventKindV1::UserPrompt,
                        tool: None,
                        artifact: None,
                        setup: None,
                        gap: None,
                        boundary: None,
                        subagent: None,
                    }],
                }))
                .unwrap();
        }

        let requested = config.join("delivery.requested");
        // Every record is refused at most three times in all, then dropped: once the
        // backoff has passed and the spool is empty, a drain sends nothing.
        let refusals_path = spool.root().join("delivery-refusals-v1.json");
        let drain = |waited: bool| {
            if waited && let Ok(bytes) = fs::read(&refusals_path) {
                let mut refusals: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                for record in refusals.as_object_mut().unwrap().values_mut() {
                    record["next_attempt_at"] = 0.into();
                }
                fs::write(&refusals_path, serde_json::to_vec(&refusals).unwrap()).unwrap();
            }
            fs::write(&requested, "").unwrap();
            let before = requests.load(Ordering::SeqCst);
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            rt.block_on(drain_delivery(&root, &requested, deadline, None))
                .unwrap();
            requests.load(Ordering::SeqCst) - before
        };
        let first = drain(false);
        assert!(first > 0, "{first}");
        for _ in 0..8 {
            drain(false);
            drain(true);
        }
        assert!(spool.pending(100).unwrap().is_empty());
        assert_eq!(drain(true), 0);
        assert!(requests.load(Ordering::SeqCst) <= 3 * RECORDS);
        server.abort();
    });
}

#[cfg(unix)]
#[test]
fn delivery_spawns_no_worker_for_empty_outbox_or_held_lock() {
    use super::{TEST_WORKERS, schedule_delivery};
    let started = |root: &Path| {
        TEST_WORKERS
            .lock()
            .unwrap()
            .iter()
            .filter(|(r, _)| r == root)
            .count()
    };
    crate::client_config::in_isolated_config_home(|config| {
        let root = config.join("repo");
        schedule_delivery(&root, true).unwrap();
        assert_eq!(started(&root), 0);
        // Concurrent hooks with work to deliver start one worker between them.
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| schedule_delivery(&root, false).unwrap());
            }
        });
        assert_eq!(started(&root), 1);
        // The held lock (the stand-in worker) blocks further starts, empty outbox or not.
        schedule_delivery(&root, false).unwrap();
        schedule_delivery(&root, true).unwrap();
        assert_eq!(started(&root), 1);
    });
}

#[test]
fn only_acknowledged_envelopes_are_not_pending_and_start_no_worker() {
    use super::{TEST_WORKERS, schedule_delivery};
    crate::client_config::in_isolated_config_home(|config| {
        let root = config.join("repo");
        let spool = LocalSpool::open(config.join("spool")).unwrap();
        let dir = config.join("spool");
        fs::write(dir.join("outbox/a.json"), "{}").unwrap();
        fs::write(dir.join("acknowledged/a"), "x").unwrap();
        assert!(!spool.has_pending());
        schedule_delivery(&root, !spool.has_pending()).unwrap();
        assert!(TEST_WORKERS.lock().unwrap().iter().all(|(r, _)| r != &root));
        fs::write(dir.join("outbox/b.json"), "{}").unwrap();
        assert!(spool.has_pending());
    });
}

#[test]
fn the_worker_adopts_the_launchers_held_lock() {
    use super::{LOCK_FD_ENV, delivery_worker_lock, inherited_lock};
    use std::os::fd::AsRawFd;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lock");
    let probe = delivery_worker_lock(&path).unwrap().unwrap();
    // SAFETY: a dup of a live descriptor stands for the one the child inherits.
    let inherited = unsafe { libc::dup(probe.as_raw_fd()) };
    unsafe { std::env::set_var(LOCK_FD_ENV, inherited.to_string()) };
    let adopted = inherited_lock(&path).expect("adopted");
    // The launcher drops its copy after spawning: the lock never becomes free.
    drop(probe);
    assert!(delivery_worker_lock(&path).unwrap().is_none());
    drop(adopted);
    assert!(delivery_worker_lock(&path).unwrap().is_some());
}

#[test]
fn session_start_reports_active_sharing_after_pending_records_evict() {
    use super::tests::{batch, binding, hook, loopback};

    client_config::in_isolated_config_home(|config| {
        let limits = SpoolLimits {
            max_records: 48,
            ..SpoolLimits::default()
        };
        let spool = LocalSpool::open_with_limits(config.join("spool"), limits).unwrap();
        for index in 0..100 {
            spool.append(&batch(index)).unwrap();
        }
        let (hub, url) = loopback(config, false);
        let bound = CaptureBinding {
            hub: url,
            capture_mode: CaptureModeV1::SharedConversation,
            spool_limits: limits,
            ..binding(config)
        };
        let context = hook(&bound, &spool, "SessionStart", Some(&hub)).unwrap();
        assert!(context.contains("sharing is on"), "{context}");
        assert!(!context.contains("unconfigure"), "{context}");
        assert!(
            agentscm::change_capture::inspect_spool(spool.root())
                .unwrap()
                .delivery
                .unwrap()
                .rejected_records
                .iter()
                .any(|entry| entry.status.is_none())
        );
    });
}

#[test]
fn sweep_removes_only_stale_delivery_temps() {
    use std::time::SystemTime;

    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("agentscm/capture-delivery");
    fs::create_dir_all(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    let key = "a".repeat(64);
    let old_temps = [
        format!("{key}.requested.tmp-{}", "b".repeat(24)),
        "tmp-abc".into(),
        ".tmp-old".into(),
    ];
    let markers = [
        format!("{key}.lock"),
        format!("{key}.requested"),
        "unrelated".into(),
    ];
    let now = SystemTime::now();
    let old = now - Duration::from_secs(3601);
    for name in old_temps.iter().chain(&markers) {
        let file = fs::File::create(directory.join(name)).unwrap();
        file.set_modified(old).unwrap();
    }
    let fresh = directory.join(format!("{key}.requested.tmp-{}", "c".repeat(24)));
    fs::File::create(&fresh).unwrap().set_modified(now).unwrap();
    let link = directory.join("tmp-link");
    std::os::unix::fs::symlink(directory.join(&markers[0]), &link).unwrap();

    super::sweep_delivery_temps(temp.path(), now);

    assert!(old_temps.iter().all(|name| !directory.join(name).exists()));
    assert!(markers.iter().all(|name| directory.join(name).exists()));
    assert!(fresh.exists());
    assert!(link.is_symlink());
}
