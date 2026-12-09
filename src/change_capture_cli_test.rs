use super::drain_delivery;
use crate::change_capture_client::CaptureBinding;
use crate::client_config;
use agentscm::change_capture::claude_code::{
    self, ActionRuleV1, CaptureRequest, NativeResultSourceV1,
};
use agentscm::change_capture::{LocalSpool, SpoolLimits};
use agentscm::change_record::{ActionKindV1, AgentHarnessV1, CaptureModeV1, CoverageV1};
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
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
