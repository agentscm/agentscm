use serde_json::json;

use super::{is_silent_clean_observation, silent_hook_mode_with_env};
use crate::client_mcp::mcp_hooks_enabled_with_env;

#[test]
fn silent_clean_observation_accepts_complete_changed_sets_within_limit() {
    assert!(is_silent_clean_observation(&json!({
        "outcome": "changed",
        "paths": ["src/shell.rs"],
        "truncated": false
    })));
    assert!(!is_silent_clean_observation(&json!({
        "outcome": "changed",
        "paths": ["src/shell.rs"],
        "truncated": true
    })));
    assert!(!is_silent_clean_observation(&json!({
        "outcome": "unknown",
        "reason": "background"
    })));
    assert!(!is_silent_clean_observation(&json!({
        "outcome": "changed",
        "paths": [],
        "truncated": false
    })));
    let too_many: Vec<String> = (0..=agentscm::hub::session::MAX_SESSION_PATHS)
        .map(|i| format!("src/f{i}.rs"))
        .collect();
    assert!(!is_silent_clean_observation(&json!({
        "outcome": "changed",
        "paths": too_many,
        "truncated": false
    })));
}

#[test]
fn silent_hook_mode_defaults_on_for_all_unix_harnesses_and_respects_opt_out() {
    for agent in [
        "claude",
        "CLAUDE",
        "codex",
        "copilot",
        "droid",
        "antigravity",
        "gemini",
        "cursor",
        "qwen",
        "junie",
        "crush",
        "grok",
    ] {
        assert_eq!(
            silent_hook_mode_with_env(agent, None),
            cfg!(unix),
            "expected {agent} to default to cfg!(unix) silent mode when AGENTSCM_HOOK_MODE is unset"
        );
        assert_eq!(silent_hook_mode_with_env(agent, Some("")), cfg!(unix));
        assert_eq!(silent_hook_mode_with_env(agent, Some("   ")), cfg!(unix));

        for opt_out in [
            "verbose", "VERBOSE", "full", "legacy", "0", "false", "FALSE", "off", " off ",
        ] {
            assert!(
                !silent_hook_mode_with_env(agent, Some(opt_out)),
                "expected AGENTSCM_HOOK_MODE={opt_out:?} to disable silent mode for {agent}"
            );
        }

        for opt_in in ["silent", "SILENT", "1", "true", "TRUE", "on", " on "] {
            assert!(
                silent_hook_mode_with_env(agent, Some(opt_in)),
                "expected AGENTSCM_HOOK_MODE={opt_in:?} to enable silent mode for {agent}"
            );
        }
    }
}

#[test]
fn antigravity_unreadable_payload_emits_allow_decision() {
    let reply = super::unreadable_payload_output("antigravity");
    assert_eq!(reply["decision"], "allow");
    let claude = super::unreadable_payload_output("claude");
    assert!(claude.get("decision").is_none());
}

#[test]
fn mcp_hooks_env_defaults_off_and_respects_explicit_opt_in_and_opt_out() {
    assert!(!mcp_hooks_enabled_with_env(None));
    assert!(!mcp_hooks_enabled_with_env(Some("")));
    assert!(!mcp_hooks_enabled_with_env(Some("0")));
    assert!(!mcp_hooks_enabled_with_env(Some("false")));
    assert!(!mcp_hooks_enabled_with_env(Some("FALSE")));
    assert!(!mcp_hooks_enabled_with_env(Some("off")));
    assert!(mcp_hooks_enabled_with_env(Some("1")));
    assert!(mcp_hooks_enabled_with_env(Some("true")));
    assert!(mcp_hooks_enabled_with_env(Some("TRUE")));
    assert!(mcp_hooks_enabled_with_env(Some("on")));
}

#[cfg(unix)]
#[test]
fn session_start_attention_note_surfaces_manual_attention_for_all_agents() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path();
    let state_path = crate::client_update::state_path(config);
    std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
    let state = crate::client_update::State {
        manual_attention: vec![
            crate::client_update::ManualAttention {
                agent: "codex".into(),
                kind: "codex_hooks_changed".into(),
                summary: "Codex plugin hooks changed during automatic refresh.".into(),
                action: "In Codex, run `/hooks` once to review and trust the updated AgentSCM hooks, then restart Codex sessions.".into(),
                recorded_at: Some(100),
            },
            crate::client_update::ManualAttention {
                agent: "cursor".into(),
                kind: "refresh_failed".into(),
                summary: "permission denied".into(),
                action: "Run `agentscm client setup --agent cursor` in a terminal, then restart Cursor.".into(),
                recorded_at: Some(101),
            },
        ],
        ..Default::default()
    };
    crate::hub_cli::write_private(&state_path, &serde_json::to_string(&state).unwrap()).unwrap();

    let codex_note = super::session_start_attention_note("codex", config, Some(config))
        .expect("codex_hooks_changed must surface at SessionStart for codex");
    assert!(codex_note.contains("/hooks"), "{codex_note}");
    assert!(
        codex_note.contains("Codex plugin hooks changed"),
        "{codex_note}"
    );

    let cursor_note = super::session_start_attention_note("cursor", config, Some(config))
        .expect("refresh_failed must surface at SessionStart for non-claude agents");
    assert!(cursor_note.contains("permission denied"), "{cursor_note}");
    assert!(
        cursor_note.contains("agentscm client setup --agent cursor"),
        "{cursor_note}"
    );

    assert!(
        super::session_start_attention_note("gemini", config, Some(config)).is_none(),
        "unrelated agents must not receive another agent's manual_attention"
    );
}

#[test]
fn failure_mute_window_is_short_and_expires_after_ttl() {
    use std::time::Duration;

    assert!(
        super::FAILURE_MUTE_WINDOW <= Duration::from_secs(10 * 60),
        "failure mute window must not stay muted for 48h"
    );
    let dir = tempfile::tempdir().unwrap();
    assert!(super::first_note_within(
        dir.path(),
        "claude",
        "sess-1",
        Duration::from_secs(60)
    ));
    assert!(!super::first_note_within(
        dir.path(),
        "claude",
        "sess-1",
        Duration::from_secs(60)
    ));
    // Once the TTL elapses (Duration::ZERO), the note re-emits instead of staying muted forever.
    assert!(super::first_note_within(
        dir.path(),
        "claude",
        "sess-1",
        Duration::ZERO
    ));
}

#[test]
fn fail_open_emits_human_visible_system_message_for_supported_harnesses() {
    for agent in ["claude", "codex", "copilot", "gemini"] {
        let start = json!({"hook_event_name": "SessionStart", "session_id": "s1"});
        let reply = super::fail_open(agent, &start, Some("hub unreachable"));
        assert!(
            reply["systemMessage"]
                .as_str()
                .is_some_and(|msg| msg.contains("hub unreachable")),
            "{agent} must emit human-visible systemMessage on fail-open: {reply}"
        );
    }
}

#[test]
fn not_connected_cache_is_short_and_invalidates_immediately() {
    use std::time::Duration;

    assert!(
        crate::client_cli::computer::NOT_CONNECTED_FOR <= Duration::from_secs(5 * 60),
        "NOT_CONNECTED_FOR must be <= 5 minutes"
    );
    let dir = tempfile::tempdir().unwrap();
    let key = crate::client_cli::computer::not_connected_key(
        "https://hub.example",
        "dev-1",
        "github.com",
        "acme/widgets",
    );
    super::mark(dir.path(), &key);
    assert!(super::marked_within(
        dir.path(),
        &key,
        crate::client_cli::computer::NOT_CONNECTED_FOR
    ));
    crate::client_cli::computer::clear_not_connected_marker_in(
        dir.path(),
        "https://hub.example",
        "dev-1",
        "github.com",
        "acme/widgets",
    );
    assert!(!super::marked_within(
        dir.path(),
        &key,
        crate::client_cli::computer::NOT_CONNECTED_FOR
    ));
}

#[cfg(unix)]
#[test]
fn hosted_context_cache_e2e_cursor_and_claude_preserve_capture_only_and_sanitized_fields() {
    crate::client_config::in_isolated_config_home(|home| {
        use axum::{Router, extract::State, http::StatusCode, routing::post};
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::PermissionsExt;
        use std::sync::{Arc, Mutex};
        use std::time::Instant;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for args in [
            vec!["init", "-q"],
            vec![
                "remote",
                "add",
                "origin",
                "https://github.com/acme/widgets.git",
            ],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(&root)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let write = |rel: &str, content: &[u8]| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, content).unwrap();
        };
        write("apps/alpha/mod.rs", b"pub fn alpha() {}\n");
        write("apps/beta/mod.rs", b"pub fn beta() {}\n");
        write("apps/gamma/mod.rs", b"pub fn gamma() {}\n");
        write("apps/delta/mod.rs", b"pub fn delta() {}\n");
        write(
            "apps/model-caller/server.py",
            b"def serve_model(): return 1\n",
        );
        write("apps/model-caller/huge.py", &vec![b'x'; 260 * 1024]);
        write(".git/ignored_cache", b"ignored");
        write("node_modules/pkg/index.js", b"ignored");
        write("target/debug/app", b"ignored");
        write(".agentscm/cache.json", b"ignored");
        std::os::unix::fs::symlink(
            root.join("apps/alpha/mod.rs"),
            root.join("apps/model-caller/link.py"),
        )
        .unwrap();

        let outside_dir = dir.path().join("outside_dir");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("escaped.py"), b"TOP_SECRET = 1\n").unwrap();
        std::os::unix::fs::symlink(&outside_dir, root.join("apps/ext_link")).unwrap();

        let outside = dir.path().join("outside.jsonl");
        std::fs::write(&outside, br#"{"role":"user","content":"secret"}"#).unwrap();
        let bad_transcript = root.join("symlink_transcript.jsonl");
        std::os::unix::fs::symlink(&outside, &bad_transcript).unwrap();
        let transcript = root.join("transcript.jsonl");
        std::fs::write(
            &transcript,
            concat!(
                "{\"role\":\"assistant\",\"content\":\"ok\"}\n",
                "{\"role\":\"user\",\"content\":\"inspect server.py in model-caller\"}\n",
            ),
        )
        .unwrap();

        let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_srv = Arc::clone(&seen);

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            let app = Router::new()
                .route(
                    "/v1/hub/hook/{agent}",
                    post(|| async { (StatusCode::OK, axum::Json(json!({}))) }),
                )
                .route(
                    "/v1/hub/context-cache",
                    post(
                        |State(log): State<Arc<Mutex<Vec<serde_json::Value>>>>,
                         axum::Json(v): axum::Json<serde_json::Value>| async move {
                            let ev = v["event"].as_str().unwrap_or("").to_owned();
                            log.lock().unwrap().push(v);
                            let ctx = format!("Hosted context note for {ev}");
                            (StatusCode::OK, axum::Json(json!({"context": ctx})))
                        },
                    ),
                )
                .with_state(seen_srv);

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

            let cfg_dir = home.join("agentscm");
            std::fs::create_dir_all(&cfg_dir).unwrap();
            std::fs::set_permissions(&cfg_dir, PermissionsExt::from_mode(0o700)).unwrap();
            let tok_path = cfg_dir.join("tok");
            std::fs::write(&tok_path, "test-token\n").unwrap();
            std::fs::set_permissions(&tok_path, PermissionsExt::from_mode(0o600)).unwrap();
            let conns_path = cfg_dir.join("connections.json");
            std::fs::write(
                &conns_path,
                json!({
                    "version": 1,
                    "connections": [{
                        "root": root,
                        "origin_host": "github.com",
                        "hub": base,
                        "repo": "acme/widgets",
                        "token_file": tok_path,
                    }]
                })
                .to_string(),
            )
            .unwrap();
            std::fs::set_permissions(&conns_path, PermissionsExt::from_mode(0o600)).unwrap();

            let flags = super::RouteFlags {
                client_connection: true,
                destination_args: false,
                no_auto_claim: false,
            };
            let call = |agent: &'static str, payload: serde_json::Value| {
                let raw = payload.to_string().into_bytes();
                let cap = std::sync::Arc::new(payload.clone());
                super::answer(
                    agent,
                    (None, None),
                    flags,
                    None,
                    Ok(None),
                    Instant::now(),
                    (raw, payload),
                    cap,
                )
            };

            // 1. Cursor postToolUse (capture_only event, transcript_path query, no prompt field).
            let cur1 = call(
                "cursor",
                json!({
                    "hook_event_name": "postToolUse",
                    "conversation_id": "cur-sess-1",
                    "cwd": root,
                    "tool_name": "Read",
                    "transcript_path": transcript,
                }),
            )
            .await;
            assert_eq!(
                cur1["additional_context"],
                json!("Hosted context note for postToolUse")
            );

            // Second postToolUse in same turn hits 1-shot marker and skips HTTP.
            let cur2 = call(
                "cursor",
                json!({
                    "hook_event_name": "postToolUse",
                    "conversation_id": "cur-sess-1",
                    "cwd": root,
                    "tool_name": "Grep",
                    "transcript_path": transcript,
                }),
            )
            .await;
            assert_eq!(cur2, json!({}));

            // 2. Cursor postToolUseFailure preserves error_message and emits additional_context.
            let cur_fail = call(
                "cursor",
                json!({
                    "hook_event_name": "postToolUseFailure",
                    "conversation_id": "cur-sess-1",
                    "cwd": root,
                    "tool_name": "Read",
                    "error_message": "boom Bearer ghp_secret12345678901234567890",
                }),
            )
            .await;
            assert_eq!(
                cur_fail["additional_context"],
                json!("Hosted context note for postToolUseFailure")
            );

            // 3. Claude UserPromptSubmit and non-shell PostToolUseFailure.
            let cl_prompt = call(
                "claude",
                json!({
                    "hook_event_name": "UserPromptSubmit",
                    "session_id": "cl-sess-1",
                    "cwd": root,
                    "prompt": "check server.py in model-caller",
                }),
            )
            .await;
            let cl_ctx = cl_prompt["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .expect("expected Claude UserPromptSubmit additionalContext");
            assert!(
                cl_ctx.contains("Live worktree discovery slice")
                    && cl_ctx.ends_with("Hosted context note for UserPromptSubmit"),
                "unexpected Claude additionalContext: {cl_ctx}"
            );

            let cl_fail = call(
                "claude",
                json!({
                    "hook_event_name": "PostToolUseFailure",
                    "session_id": "cl-sess-1",
                    "cwd": root,
                    "tool_name": "Read",
                    "tool_input": {"file_path": "apps/ext_link/escaped.py"},
                    "tool_response": {"stderr": "ENOENT at src/missing.rs", "exit_code": 1},
                }),
            )
            .await;
            assert_eq!(
                cl_fail["hookSpecificOutput"]["hookEventName"],
                json!("PostToolUseFailure")
            );
            assert_eq!(
                cl_fail["hookSpecificOutput"]["additionalContext"],
                json!("Hosted context note for PostToolUseFailure")
            );

            // 4. Symlink transcript_path is rejected by O_NOFOLLOW and falls through to None / tool_input.
            assert_eq!(
                super::cache_input(false, &json!({"transcript_path": bad_transcript})),
                None
            );
            let big_contents = "x".repeat(5_000);
            assert_eq!(
                super::cache_input(
                    false,
                    &json!({
                        "transcript_path": bad_transcript,
                        "tool_input": {
                            "contents": big_contents,
                            "file_path": "apps/model-caller/server.py"
                        }
                    })
                )
                .as_deref(),
                Some("apps/model-caller/server.py")
            );

            let recorded = seen.lock().unwrap().clone();
            assert_eq!(recorded.len(), 4, "expected 4 cache requests: {recorded:?}");
            let expected_py =
                agentscm::store::hex_encode(&Sha256::digest(b"def serve_model(): return 1\n"));
            let cur_digests = recorded[0]["digests"].as_object().unwrap();
            assert_eq!(
                cur_digests
                    .get("apps/model-caller/server.py")
                    .and_then(|v| v.as_str()),
                Some(expected_py.as_str())
            );
            assert!(!cur_digests.contains_key("apps/model-caller/huge.py"));
            assert!(!cur_digests.contains_key("apps/model-caller/link.py"));
            assert!(!cur_digests.contains_key(".git/ignored_cache"));
            assert!(!cur_digests.contains_key("node_modules/pkg/index.js"));
            assert!(!cur_digests.contains_key("target/debug/app"));
            assert!(!cur_digests.contains_key(".agentscm/cache.json"));

            let err_sent = recorded[1]["error"].as_str().unwrap();
            assert!(err_sent.contains("boom") && !err_sent.contains("ghp_secret"));
            // Failure events now include file digests so file-witnessed FailureLedger entries match.
            assert!(
                !recorded[1]["digests"].as_object().unwrap().is_empty(),
                "expected postToolUseFailure to include file digests: {:?}",
                recorded[1]
            );
            assert!(
                !recorded[3]["digests"].as_object().unwrap().is_empty(),
                "expected PostToolUseFailure to include file digests: {:?}",
                recorded[3]
            );
            assert!(
                !recorded[3]["digests"]
                    .as_object()
                    .unwrap()
                    .contains_key("apps/ext_link/escaped.py"),
                "intermediate symlinked directory must not escape root: {:?}",
                recorded[3]["digests"]
            );
            assert_eq!(
                recorded[3]["error"].as_str(),
                Some("ENOENT at src/missing.rs")
            );

            // 5. Account change fencing (.reconnect) suppresses /v1/hub/context-cache requests.
            let dummy = crate::client_config::Connection {
                root: root.clone(),
                origin_host: "github.com".into(),
                hub: base.clone(),
                repo: "acme/widgets".into(),
                token_file: tok_path.clone(),
                report_completion: false,
                owned_token_id: Some("tok_managed_1".into()),
                owned_token_expires_at: None,
                agents: Vec::new(),
            };
            let managed_tok =
                crate::client_config::owned_token_path(&dummy, "tok_managed_1").unwrap();
            std::fs::create_dir_all(managed_tok.parent().unwrap()).unwrap();
            std::fs::set_permissions(
                managed_tok.parent().unwrap(),
                PermissionsExt::from_mode(0o700),
            )
            .unwrap();
            std::fs::write(&managed_tok, "test-token\n").unwrap();
            std::fs::set_permissions(&managed_tok, PermissionsExt::from_mode(0o600)).unwrap();
            std::fs::write(
                &conns_path,
                json!({
                    "version": 1,
                    "connections": [{
                        "root": root,
                        "origin_host": "github.com",
                        "hub": base,
                        "repo": "acme/widgets",
                        "token_file": managed_tok,
                        "owned_token_id": "tok_managed_1",
                        "owned_token_expires_at": 4_102_444_800_i64,
                    }]
                })
                .to_string(),
            )
            .unwrap();
            assert!(crate::client_cli::reconnect_after_account_change(&base, "gen-new").unwrap());
            let fenced_reply = call(
                "claude",
                json!({
                    "hook_event_name": "UserPromptSubmit",
                    "session_id": "cl-sess-fenced",
                    "cwd": root,
                    "prompt": "check alpha mod after account switch",
                }),
            )
            .await;
            assert!(
                !fenced_reply["hookSpecificOutput"]["additionalContext"]
                    .as_str()
                    .unwrap_or("")
                    .contains("Hosted context note"),
                "fenced token must not call context-cache: {fenced_reply}"
            );
            assert_eq!(seen.lock().unwrap().len(), 4);

            server.abort();
            let _ = server.await;
        });
    });
}

#[cfg(unix)]
#[test]
fn hosted_context_cache_hashes_matched_slice_files_past_64_and_retries_after_500() {
    crate::client_config::in_isolated_config_home(|home| {
        use axum::{Router, extract::State, http::StatusCode, routing::post};
        use std::os::unix::fs::PermissionsExt;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };
        use std::time::Instant;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for args in [
            vec!["init", "-q"],
            vec![
                "remote",
                "add",
                "origin",
                "https://github.com/acme/widgets.git",
            ],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(&root)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let big_dir = root.join("src");
        std::fs::create_dir_all(&big_dir).unwrap();
        for idx in 0..75 {
            std::fs::write(
                big_dir.join(format!("a_filler_{idx:03}.rs")),
                format!("pub fn filler_{idx}() -> usize {{ {idx} }}\n"),
            )
            .unwrap();
        }
        std::fs::write(
            big_dir.join("z_unique_needle.rs"),
            "pub fn z_unique_quasar_needle() -> &'static str { \"ok\" }\n",
        )
        .unwrap();

        type RetryState = (Arc<AtomicUsize>, Arc<Mutex<Vec<serde_json::Value>>>);
        let calls = Arc::new(AtomicUsize::new(0));
        let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let state_srv: RetryState = (Arc::clone(&calls), Arc::clone(&seen));
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            let app = Router::new()
                .route(
                    "/v1/hub/hook/{agent}",
                    post(|| async { (StatusCode::OK, axum::Json(json!({}))) }),
                )
                .route(
                    "/v1/hub/context-cache",
                    post(
                        |State((n, log)): State<RetryState>,
                         axum::Json(v): axum::Json<serde_json::Value>| async move {
                            log.lock().unwrap().push(v);
                            if n.fetch_add(1, Ordering::SeqCst) == 0 {
                                (
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    axum::Json(json!({"error": "transient"})),
                                )
                            } else {
                                (
                                    StatusCode::OK,
                                    axum::Json(json!({"context": "CAS-MEM recovered after 500"})),
                                )
                            }
                        },
                    ),
                )
                .with_state(state_srv);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

            let cfg_dir = home.join("agentscm");
            std::fs::create_dir_all(&cfg_dir).unwrap();
            std::fs::set_permissions(&cfg_dir, PermissionsExt::from_mode(0o700)).unwrap();
            let tok_path = cfg_dir.join("tok");
            std::fs::write(&tok_path, "test-token\n").unwrap();
            std::fs::set_permissions(&tok_path, PermissionsExt::from_mode(0o600)).unwrap();
            let conns_path = cfg_dir.join("connections.json");
            std::fs::write(
                &conns_path,
                json!({
                    "version": 1,
                    "connections": [{
                        "root": root,
                        "origin_host": "github.com",
                        "hub": base,
                        "repo": "acme/widgets",
                        "token_file": tok_path,
                    }]
                })
                .to_string(),
            )
            .unwrap();
            std::fs::set_permissions(&conns_path, PermissionsExt::from_mode(0o600)).unwrap();

            let flags = super::RouteFlags {
                client_connection: true,
                destination_args: false,
                no_auto_claim: false,
            };
            let payload = json!({
                "hook_event_name": "postToolUse",
                "conversation_id": "cur-big-dir",
                "cwd": root,
                "tool_name": "Grep",
                "transcript_path": root.join("missing-transcript.jsonl"),
                "tool_input": {
                    "contents": "y".repeat(5_000),
                    "query": "z_unique_quasar_needle"
                }
            });
            // First postToolUse hits HTTP 500 -> must NOT burn ctx-turn marker!
            let r1 = super::answer(
                "cursor",
                (None, None),
                flags,
                None,
                Ok(None),
                Instant::now(),
                (payload.to_string().into_bytes(), payload.clone()),
                std::sync::Arc::new(payload.clone()),
            )
            .await;
            assert_eq!(r1, json!({}));

            // Retry in same turn succeeds with 200 and includes src/z_unique_needle.rs past #64!
            let r2 = super::answer(
                "cursor",
                (None, None),
                flags,
                None,
                Ok(None),
                Instant::now(),
                (payload.to_string().into_bytes(), payload.clone()),
                std::sync::Arc::new(payload),
            )
            .await;
            assert_eq!(
                r2["additional_context"],
                json!("CAS-MEM recovered after 500")
            );
            let logs = seen.lock().unwrap().clone();
            assert_eq!(logs.len(), 2);
            assert!(
                logs[1]["digests"]
                    .as_object()
                    .unwrap()
                    .contains_key("src/z_unique_needle.rs"),
                "expected z_unique_needle.rs in digests despite >64 sibling files: {:?}",
                logs[1]["digests"]
            );

            server.abort();
            let _ = server.await;
        });
    });
}

#[cfg(unix)]
#[test]
fn hosted_context_cache_404_marks_oss_ce_hub_for_cooldown() {
    crate::client_config::in_isolated_config_home(|home| {
        use axum::{Router, extract::State, http::StatusCode, routing::post};
        use std::os::unix::fs::PermissionsExt;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use std::time::Instant;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for args in [
            vec!["init", "-q"],
            vec![
                "remote",
                "add",
                "origin",
                "https://github.com/acme/widgets.git",
            ],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(&root)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        std::fs::write(root.join("lib.rs"), b"pub fn x() {}\n").unwrap();

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            let app = Router::new()
                .route(
                    "/v1/hub/hook/{agent}",
                    post(|| async { (StatusCode::OK, axum::Json(json!({}))) }),
                )
                .route(
                    "/v1/hub/context-cache",
                    post(|State(n): State<Arc<AtomicUsize>>| async move {
                        n.fetch_add(1, Ordering::SeqCst);
                        StatusCode::NOT_FOUND
                    }),
                )
                .with_state(hits_srv);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

            let cfg_dir = home.join("agentscm");
            std::fs::create_dir_all(&cfg_dir).unwrap();
            std::fs::set_permissions(&cfg_dir, PermissionsExt::from_mode(0o700)).unwrap();
            let tok_path = cfg_dir.join("tok");
            std::fs::write(&tok_path, "test-token\n").unwrap();
            std::fs::set_permissions(&tok_path, PermissionsExt::from_mode(0o600)).unwrap();
            let conns_path = cfg_dir.join("connections.json");
            std::fs::write(
                &conns_path,
                json!({
                    "version": 1,
                    "connections": [{
                        "root": root,
                        "origin_host": "github.com",
                        "hub": base,
                        "repo": "acme/widgets",
                        "token_file": tok_path,
                    }]
                })
                .to_string(),
            )
            .unwrap();
            std::fs::set_permissions(&conns_path, PermissionsExt::from_mode(0o600)).unwrap();

            let flags = super::RouteFlags {
                client_connection: true,
                destination_args: false,
                no_auto_claim: false,
            };
            for prompt in ["first prompt", "second prompt"] {
                let payload = json!({
                    "hook_event_name": "UserPromptSubmit",
                    "session_id": "ce-1",
                    "cwd": root,
                    "prompt": prompt,
                });
                let reply = super::answer(
                    "claude",
                    (None, None),
                    flags,
                    None,
                    Ok(None),
                    Instant::now(),
                    (payload.to_string().into_bytes(), payload.clone()),
                    std::sync::Arc::new(payload),
                )
                .await;
                assert_eq!(reply, json!({}));
            }
            assert_eq!(hits.load(Ordering::SeqCst), 1);

            server.abort();
            let _ = server.await;
        });
    });
}

#[test]
fn cursor_and_copilot_read_only_tool_events_use_activity_throttle() {
    for tool in ["Read", "Grep", "Glob", "Shell"] {
        assert_eq!(
            super::activity_key(
                "cursor",
                &json!({"hook_event_name": "preToolUse", "conversation_id": "c1", "tool_name": tool})
            )
            .as_deref(),
            Some("activity\0cursor\0c1"),
            "Cursor read-only preToolUse({tool}) must be throttled"
        );
        assert_eq!(
            super::activity_key(
                "cursor",
                &json!({"hook_event_name": "postToolUse", "conversation_id": "c1", "tool_name": tool})
            )
            .as_deref(),
            Some("activity\0cursor\0c1"),
            "Cursor read-only postToolUse({tool}) must be throttled"
        );
    }
    // Cursor edits still hit the Hub on both preToolUse (check/refuse) and postToolUse (notes).
    for event in ["preToolUse", "postToolUse"] {
        assert_eq!(
            super::activity_key(
                "cursor",
                &json!({
                    "hook_event_name": event,
                    "conversation_id": "c1",
                    "tool_name": "Edit",
                    "tool_input": {"file_path": "/r/a.rs"}
                })
            ),
            None,
            "Cursor edit {event} must never be throttled"
        );
    }
    // Copilot lowercase hook_event_name events match the same read-only vs edit boundary.
    assert_eq!(
        super::activity_key(
            "copilot",
            &json!({"hook_event_name": "preToolUse", "session_id": "p1", "tool_name": "Read"})
        )
        .as_deref(),
        Some("activity\0copilot\0p1")
    );
    assert_eq!(
        super::activity_key(
            "copilot",
            &json!({
                "hook_event_name": "preToolUse",
                "session_id": "p1",
                "tool_name": "Edit",
                "tool_input": {"file_path": "/r/a.rs"}
            })
        ),
        None
    );
    assert_eq!(
        super::activity_key(
            "copilot",
            &json!({
                "hook_event_name": "postToolUse",
                "session_id": "p1",
                "tool_name": "Edit",
                "tool_input": {"file_path": "/r/a.rs"}
            })
        )
        .as_deref(),
        Some("activity\0copilot\0p1")
    );
    // Hybrid Copilot payload (hook_event_name + camelCase toolName/toolArgs) must still detect edits.
    assert_eq!(
        super::activity_key(
            "copilot",
            &json!({
                "hook_event_name": "preToolUse",
                "sessionId": "p1",
                "toolName": "edit",
                "toolArgs": {"path": "/r/a.rs"}
            })
        ),
        None
    );
}
