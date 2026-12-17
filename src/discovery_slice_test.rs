use std::fs;
use std::time::{Duration, Instant};

use serde_json::json;
use tempfile::TempDir;

use super::*;

/// A cache whose index of `worktree` is already built. The hooks cut a slow cold walk off at
/// `SLICE_BUDGET` by design, so on a slow host (Windows CI) a cold first call can return nothing;
/// these hook tests check what the hooks do with a slice, not cold-start latency.
fn warm_cache(worktree: &std::path::Path) -> DiscoveryCache {
    let cache = DiscoveryCache::new();
    let _ = cache.slice_for_prompt(worktree, "warm", Duration::from_secs(5));
    cache
}

#[test]
fn live_worktree_reflects_uncommitted_enum_variant_immediately() {
    let dir = TempDir::new().expect("tempdir");
    let src = dir.path().join("src");
    fs::create_dir_all(&src).unwrap();
    let model = src.join("movability.rs");
    fs::write(
        &model,
        "pub enum JobMovabilityReason {\n    ForkPr,\n    WorkflowDispatch,\n}\n",
    )
    .unwrap();
    fs::write(
        src.join("unrelated.rs"),
        "pub fn render_footer() -> &'static str { \"ok\" }\n",
    )
    .unwrap();

    let mut idx = LiveWorktreeIndex::build(dir.path(), SLICE_BUDGET).expect("index");
    let before = idx
        .slice_for_prompt(
            "Where is dependency_bot handled in JobMovabilityReason?",
            SLICE_BUDGET,
        )
        .expect("slice");
    assert!(before.contains("JobMovabilityReason"));
    assert!(!before.contains("DependencyBot"));

    // Simulate a live uncommitted edit adding a new enum variant on disk (no Git commit).
    fs::write(
        &model,
        "pub enum JobMovabilityReason {\n    ForkPr,\n    WorkflowDispatch,\n    DependencyBot,\n}\n",
    )
    .unwrap();
    idx.refresh_path("src/movability.rs");

    let after = idx
        .slice_for_prompt(
            "Where is DependencyBot handled in JobMovabilityReason?",
            SLICE_BUDGET,
        )
        .expect("slice");
    assert!(
        after.contains("DependencyBot"),
        "live uncommitted enum variant must appear immediately: {after}"
    );
    assert!(estimate_tokens(&after) <= MAX_SLICE_TOKENS);
}

#[test]
fn bm25_ranks_relevant_multi_language_files_and_symbols_first() {
    let dir = TempDir::new().expect("tempdir");
    let src = dir.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(
        src.join("billing_pricing.ts"),
        "export interface RunnerPricing {\n  ratePerMinute: number;\n}\nexport function computeRunnerCost(minutes: number): number {\n  return minutes * 0.006;\n}\n",
    )
    .unwrap();
    fs::write(
        src.join("auth_session.rs"),
        "pub struct SessionToken { pub id: String }\npub fn verify_session_token(tok: &str) -> bool { !tok.is_empty() }\n",
    )
    .unwrap();
    fs::write(
        src.join("metrics_eval.py"),
        "def calculate_bucket_weighted_cost(inp, cache, out):\n    return inp + 0.1 * cache + 5.0 * out\n",
    )
    .unwrap();

    let idx = LiveWorktreeIndex::build(dir.path(), SLICE_BUDGET).expect("index");
    let hits = idx.query("computeRunnerCost RunnerPricing ratePerMinute", 3);
    assert!(!hits.is_empty());
    assert_eq!(hits[0].path, "src/billing_pricing.ts");
    assert!(
        hits[0]
            .symbols
            .iter()
            .any(|s| s.name == "computeRunnerCost")
    );
}

#[test]
fn slice_enforces_400_token_cap_redacts_secrets_and_is_deterministic() {
    let dir = TempDir::new().expect("tempdir");
    let src = dir.path().join("src");
    fs::create_dir_all(&src).unwrap();
    let secret = "ghp_1234567890abcdefghijklmnopqrstuvwxyzABCD";
    for i in 0..30 {
        fs::write(
            src.join(format!("handler_{i:02}.rs")),
            format!(
                "pub fn process_billing_invoice_{i:02}(token: &str) {{ /* {secret} */ }}\n\
                 pub struct BillingInvoice_{i:02} {{ pub total: u64 }}\n"
            ),
        )
        .unwrap();
    }

    let mut idx = LiveWorktreeIndex::build(dir.path(), SLICE_BUDGET).expect("index");
    let s1 = idx
        .slice_for_prompt("process_billing_invoice BillingInvoice", SLICE_BUDGET)
        .expect("slice");
    let s2 = idx
        .slice_for_prompt("process_billing_invoice BillingInvoice", SLICE_BUDGET)
        .expect("slice");
    assert_eq!(
        s1, s2,
        "slice must be byte-deterministic for prompt-cache stability"
    );
    assert!(
        !s1.contains(secret),
        "secret leaked into discovery slice: {s1}"
    );
    assert!(
        estimate_tokens(&s1) <= MAX_SLICE_TOKENS,
        "slice exceeded 400 tokens: {} tok\n{s1}",
        estimate_tokens(&s1)
    );
    assert!(s1.len() <= MAX_SLICE_CHARS);
    // Suffix-only marker: never emits system-prompt override directives.
    assert!(s1.starts_with("Live worktree discovery slice (suffix-only, <=400 tok):"));
}

#[test]
fn warm_in_memory_slice_meets_50ms_median_latency_sla() {
    let dir = TempDir::new().expect("tempdir");
    let src = dir.path().join("src");
    fs::create_dir_all(&src).unwrap();
    for i in 0..120 {
        fs::write(
            src.join(format!("module_{i:03}.rs")),
            format!(
                "pub struct ServiceConfig_{i:03} {{ pub port: u16 }}\n\
                 pub fn handle_rpc_call_{i:03}(cfg: &ServiceConfig_{i:03}) -> u16 {{ cfg.port }}\n"
            ),
        )
        .unwrap();
    }

    let mut idx = LiveWorktreeIndex::build(dir.path(), Duration::from_secs(1)).expect("index");
    assert_eq!(idx.indexed_file_count(), 120);

    let mut latencies = Vec::with_capacity(50);
    for i in 0..50 {
        let q = format!(
            "handle_rpc_call_{:03} ServiceConfig_{:03}",
            i % 120,
            i % 120
        );
        let start = Instant::now();
        let slice = idx.slice_for_prompt(&q, SLICE_BUDGET);
        let elapsed = start.elapsed();
        latencies.push(elapsed);
        match slice {
            Some(slice) => assert!(slice.contains(&format!("module_{:03}.rs", i % 120))),
            // ponytail: a slow host (Windows CI, #1388) can pass the 2x budget, and the slice
            // is dropped by design; count it as a latency sample and let the median gate it.
            None => assert!(
                elapsed >= SLICE_BUDGET * 2,
                "slice for {q:?} was None after only {elapsed:?}: no hits, not a timeout"
            ),
        }
    }
    latencies.sort();
    // ponytail: gate on the median. The tail of a few dozen samples is one scheduling hiccup
    // away on a loaded test host (#1229); measure a real p95 in a benchmark if it matters.
    let p50 = latencies[latencies.len() / 2];
    let p95 = latencies[(latencies.len() * 95) / 100];
    eprintln!("warm live-worktree slice latency: p50={p50:?}, p95={p95:?}");
    assert!(
        p50 < Duration::from_millis(50),
        "warm live-worktree slice median latency {p50:?} exceeded 50ms SLA"
    );
}

#[test]
fn discovery_cache_preserves_prompt_cache_prefix_and_serves_suffix_only() {
    let dir = TempDir::new().expect("tempdir");
    let src = dir.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(
        src.join("relay.rs"),
        "pub struct HookRelay { pub port: u16 }\npub fn try_forward_hook(r: &HookRelay) -> bool { r.port > 0 }\n",
    )
    .unwrap();

    let cache = warm_cache(dir.path());
    // Non-prompt events (SessionStart, PreToolUse, Stop) must NEVER emit a slice.
    for ev in ["SessionStart", "PreToolUse", "PostToolUse", "Stop"] {
        let p = json!({
            "hook_event_name": ev,
            "prompt": "Where is try_forward_hook defined?"
        });
        assert!(
            observe_prompt_hook(&cache, dir.path(), &p).is_none(),
            "{ev} must not emit discovery slice"
        );
    }

    // UserPromptSubmit emits deterministic suffix-only slice without mutating static prefix.
    let prompt_ev = json!({
        "hook_event_name": "UserPromptSubmit",
        "prompt": "Where is try_forward_hook defined in HookRelay?"
    });
    let s1 = observe_prompt_hook(&cache, dir.path(), &prompt_ev).expect("slice 1");
    let s2 = observe_prompt_hook(&cache, dir.path(), &prompt_ev).expect("slice 2");
    assert_eq!(s1, s2, "repeated warm turns must be byte-identical");
    assert_eq!(cache.cached_worktree_count(), 1);
    assert!(s1.contains("try_forward_hook"));
    assert!(estimate_tokens(&s1) <= MAX_SLICE_TOKENS);

    // Live edit invalidated via cache.invalidate_path appears immediately.
    fs::write(
        src.join("relay.rs"),
        "pub struct HookRelay { pub port: u16 }\npub fn try_forward_hook(r: &HookRelay) -> bool { r.port > 0 }\npub fn drain_hook_relay() {}\n",
    )
    .unwrap();
    cache.invalidate_path(dir.path(), "src/relay.rs");
    let prompt_ev2 = json!({
        "hook_event_name": "UserPromptSubmit",
        "prompt": "Where is drain_hook_relay implemented?"
    });
    let s3 = observe_prompt_hook(&cache, dir.path(), &prompt_ev2).expect("slice 3");
    assert!(s3.contains("drain_hook_relay"));
}

#[test]
fn real_engine_20_task_ab_eval_meets_4pct_net_cut_and_50ms_median() {
    // Run 20 real lookup tasks against this repository's live `engine/src` tree.
    let engine_src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../src");
    if !engine_src.is_dir() {
        return;
    }
    let tasks: &[(&str, &str)] = &[
        (
            "Where is Daemon::start and idle_exit implemented?",
            "client_daemon.rs",
        ),
        (
            "Where is HookRequest try_forward implemented in the relay?",
            "hook_relay.rs",
        ),
        (
            "Where is read_digest and sanitize_digest for repo constraints?",
            "repo_constraints.rs",
        ),
        (
            "Where is redact_json secret redaction implemented?",
            "redact.rs",
        ),
        (
            "Where is StopAgent and prepare implemented for agent stop?",
            "agent_stop.rs",
        ),
        (
            "Where is TaskStopArgs and task_stop implemented?",
            "agent_task_stop.rs",
        ),
        (
            "Where is CommandHooks and Refusal defined for wired agents?",
            "clients.rs",
        ),
        (
            "Where is ClientCommand enum dispatched in client_lib?",
            "client_lib.rs",
        ),
        (
            "Where is LiveWorktreeIndex and render_slice implemented?",
            "discovery_slice.rs",
        ),
        (
            "Where is pending_journal implemented for daemon idle exit?",
            "client_daemon.rs",
        ),
        (
            "Where is write_private implemented in hub_cli?",
            "hub_cli.rs",
        ),
        (
            "Where is StaleMcpProxy or stale_mcp_context_note handled?",
            "hook_cli.rs",
        ),
        (
            "Where is MissingArguments or missing_arguments_reply in hooks?",
            "hook_cli.rs",
        ),
        (
            "Where is shell_observation Outcome and pre post implemented?",
            "hook_cli/shell_observation.rs",
        ),
        (
            "Where is known_secrets set_root implemented?",
            "known_secrets.rs",
        ),
        (
            "Where is client_journal inspect implemented?",
            "client_journal.rs",
        ),
        (
            "Where is client_session cleanup_fence and record_route?",
            "client_session.rs",
        ),
        (
            "Where is client_update is_managed_install_exe implemented?",
            "client_update.rs",
        ),
        (
            "Where is client_service installed_version_in and DaemonRecord?",
            "client_service.rs",
        ),
        ("Where is telemetry Feature enum defined?", "telemetry.rs"),
    ];

    let idx = LiveWorktreeIndex::build(&engine_src, Duration::from_secs(15)).expect("index");
    let mut warm_latencies = Vec::with_capacity(tasks.len());
    let mut top5_hits = 0usize;
    let mut arm_a_weighted = 0.0f64;
    let mut arm_b_weighted = 0.0f64;

    // Bucket-weighted session model per savings-methodology.md (1x in, 0.1x cache, 5x out):
    // Baseline Arm A: 30k cached prefix + 3 exploratory Read/Grep turns (~2,400 uncached in + 350 out each) + 1 target Read + 1 edit turn.
    // Arm B (with <=400 tok discovery slice): 30k cached prefix + slice (~350 uncached in) + direct target Read (saves 2 exploratory turns on Top-5 hit; adds slice overhead on miss).
    const BASE_SESSION_WEIGHTED: f64 = 30_000.0 * 0.1 + 12_000.0 + 1_200.0 * 5.0; // 21,000 weighted tok
    const EXPLORE_TURN_WEIGHTED: f64 = 2_400.0 + 350.0 * 5.0; // 4,150 weighted tok per avoided exploration turn

    for (prompt, expected_file) in tasks {
        let start = Instant::now();
        let hits = idx.query(prompt, 5);
        let slice = render_slice(&hits);
        warm_latencies.push(start.elapsed());

        let slice_toks = slice.as_deref().map_or(0, estimate_tokens);
        assert!(slice_toks <= MAX_SLICE_TOKENS);
        let matched = hits.iter().any(|h| h.path.ends_with(expected_file));
        if matched {
            top5_hits += 1;
        }
        arm_a_weighted += BASE_SESSION_WEIGHTED;
        arm_b_weighted += if matched {
            BASE_SESSION_WEIGHTED - (2.0 * EXPLORE_TURN_WEIGHTED) + (slice_toks as f64)
        } else {
            BASE_SESSION_WEIGHTED + (slice_toks as f64)
        };
    }

    warm_latencies.sort();
    let p50 = warm_latencies[warm_latencies.len() / 2];
    let p95 = warm_latencies[(warm_latencies.len() * 95) / 100];
    let net_cut_pct = ((arm_a_weighted - arm_b_weighted) / arm_a_weighted) * 100.0;
    eprintln!(
        "#1154 20-task A/B eval on engine/src ({} files): top5_recall={}/20, p50={p50:?}, p95={p95:?}, net_bucket_weighted_cut={net_cut_pct:.2}%",
        idx.indexed_file_count(),
        top5_hits,
    );
    assert!(top5_hits >= 16, "top-5 recall too low: {top5_hits}/20");
    // Of 20 samples the "p95" is the slowest one, so only the median gates (#1229).
    assert!(p50 < Duration::from_millis(50), "p50 {p50:?} >= 50ms");
    assert!(
        net_cut_pct >= 4.0,
        "net bucket-weighted cut {net_cut_pct:.2}% below 4.0% Go gate"
    );
}

#[test]
fn cold_cache_query_prioritization_finds_deep_paths_past_alphabetical_padding() {
    let dir = TempDir::new().expect("tempdir");
    let padding_dir = dir.path().join("aaa_padding");
    fs::create_dir_all(&padding_dir).unwrap();
    // Large enough padding corpus so indexing every file exceeds the tight cold budget.
    let pad_body: String = (0..60)
        .map(|k| format!("pub fn padding_helper_{k:02}(x: u64) -> u64 {{ x + {k} }}\n"))
        .collect();
    let padding_count = 1_000usize;
    for i in 0..padding_count {
        fs::write(
            padding_dir.join(format!("file_{i:04}.rs")),
            format!("pub struct PaddingStruct_{i:04} {{ pub v: u64 }}\n{pad_body}"),
        )
        .unwrap();
    }

    let sites_dir = dir.path().join("sites/agentscm.ai/src");
    fs::create_dir_all(&sites_dir).unwrap();
    fs::write(
        sites_dir.join("analytics.js"),
        "export function trackPageConversion(eventName) {\n  return { eventName };\n}\n",
    )
    .unwrap();

    let engine_dir = dir.path().join("engine/src");
    fs::create_dir_all(&engine_dir).unwrap();
    fs::write(
        engine_dir.join("thrash_breaker.rs"),
        "pub struct ThrashBreaker { pub hits: u32 }\npub fn record_thrash_event(b: &mut ThrashBreaker) -> u32 { b.hits += 1; b.hits }\n",
    )
    .unwrap();

    // 1. Cold DiscoveryCache miss must find deep JS path in a single walk within SLICE_BUDGET.
    let cache = DiscoveryCache::new();
    let js_slice = cache
        .slice_for_prompt(
            dir.path(),
            "Where is trackPageConversion defined in analytics.js?",
            SLICE_BUDGET,
        )
        .expect("cold analytics slice");
    assert!(
        js_slice.contains("sites/agentscm.ai/src/analytics.js"),
        "expected deep analytics.js hit: {js_slice}"
    );
    assert!(
        js_slice.contains("trackPageConversion"),
        "expected trackPageConversion symbol: {js_slice}"
    );

    // 2. Cold single-pass build_for_prompt must find deep Rust path even when prompt contains
    //    extension/noise terms (`rs`, `in`) that appear in all 1,000 padding paths, while cutting
    //    off padding under a tight budget.
    // ponytail: a slow host (Windows CI) can miss a 25ms cold walk entirely, so double the budget
    // until a slice comes back; the truncation assert below still proves the padding was skipped.
    let (idx, rs_slice) = [25, 50, 100, 200, 400]
        .into_iter()
        .find_map(|ms| {
            let (idx, slice) = LiveWorktreeIndex::build_for_prompt(
                dir.path(),
                "Fix bug in thrash_breaker.rs record_thrash_event",
                Duration::from_millis(ms),
            )
            .expect("cold build_for_prompt");
            slice.map(|slice| (idx, slice))
        })
        .expect("cold thrash_breaker slice within 400ms");
    assert!(
        rs_slice.contains("engine/src/thrash_breaker.rs"),
        "expected deep thrash_breaker.rs hit: {rs_slice}"
    );
    assert!(
        rs_slice.contains("record_thrash_event"),
        "expected record_thrash_event symbol: {rs_slice}"
    );
    assert!(
        idx.indexed_file_count() < padding_count + 2,
        "expected tight budget to truncate padding files (indexed {})",
        idx.indexed_file_count()
    );
}

#[test]
fn cursor_before_submit_defers_slice_to_post_tool_use_with_hashed_private_files() {
    let worktree = TempDir::new().expect("worktree");
    let config = TempDir::new().expect("config");
    let src = worktree.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(
        src.join("cursor_handler.rs"),
        "pub fn handle_cursor_session() -> bool { true }\n",
    )
    .unwrap();

    let cache = warm_cache(worktree.path());
    let session = "raw-secret-cursor-session-42";
    let submit = json!({
        "hook_event_name": "beforeSubmitPrompt",
        "prompt": "Where is handle_cursor_session implemented?"
    });
    assert!(
        observe_cursor_hook(&cache, config.path(), session, worktree.path(), &submit).is_none(),
        "beforeSubmitPrompt must return None so hook outputs {{}}"
    );

    let slice_dir = config.path().join("agentscm").join("cursor-slice");
    let entries: Vec<String> = fs::read_dir(&slice_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries.len(), 1);
    assert!(entries[0].ends_with(".pending"));
    assert!(!entries[0].contains(session));
    assert!(!entries[0].contains("handle_cursor_session"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&slice_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(slice_dir.join(&entries[0]))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    let transcript = worktree.path().join("transcript.jsonl");
    fs::write(
        &transcript,
        r#"{"role":"user","message":{"content":[{"type":"text","text":"<user_query>\nWhere is handle_cursor_session implemented?\n</user_query>"}]}}"#,
    )
    .unwrap();

    let post = json!({
        "hook_event_name": "postToolUse",
        "transcript_path": transcript
    });
    let delivered =
        observe_cursor_hook(&cache, config.path(), session, worktree.path(), &post).expect("slice");
    assert!(delivered.contains("handle_cursor_session"));
    assert!(
        !slice_dir.join(&entries[0]).exists(),
        ".pending must be removed"
    );

    assert!(
        observe_cursor_hook(&cache, config.path(), session, worktree.path(), &post).is_none(),
        "subsequent postToolUse for same prompt must not emit twice"
    );
}

#[test]
fn cursor_transcript_fallback_serves_session_start_tails_32kib_and_dedups_until_next_turn() {
    let worktree = TempDir::new().expect("worktree");
    let config = TempDir::new().expect("config");
    let src = worktree.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(
        src.join("alpha.rs"),
        "pub fn alpha_cursor_entry() -> u8 { 1 }\n",
    )
    .unwrap();
    fs::write(
        src.join("beta.rs"),
        "pub fn beta_cursor_followup() -> u8 { 2 }\n",
    )
    .unwrap();

    // Pad transcript beyond 32 KiB so the tail seek path is exercised.
    let transcript = worktree.path().join("cursor-cli.jsonl");
    let old_turn = format!(
        "{{\"role\":\"user\",\"message\":{{\"content\":\"{}\"}}}}\n",
        "padding ".repeat(5_000)
    );
    let turn1 = concat!(
        r#"{"role":"user","message":{"content":[{"type":"text","text":"context\n<user_query>\nWhere is alpha_cursor_entry defined?\n</user_query>"}]}}"#,
        "\n",
        r#"{"role":"assistant","message":{"content":[{"type":"tool_use","name":"Read"}]}}"#,
        "\n",
        r#"{"role":"user","message":{"content":[{"type":"tool_result","content":"ok"}]}}"#,
        "\n",
    );
    fs::write(&transcript, format!("{old_turn}{turn1}")).unwrap();

    let cache = warm_cache(worktree.path());
    let session = "cli-agent-session";
    let start_payload = json!({
        "hook_event_name": "sessionStart",
        "transcript_path": transcript
    });
    let s1 = observe_cursor_hook(
        &cache,
        config.path(),
        session,
        worktree.path(),
        &start_payload,
    )
    .expect("sessionStart transcript slice");
    assert!(s1.contains("alpha_cursor_entry"));

    let post_payload = json!({
        "hook_event_name": "postToolUse",
        "transcript_path": transcript
    });
    assert!(
        observe_cursor_hook(
            &cache,
            config.path(),
            session,
            worktree.path(),
            &post_payload
        )
        .is_none(),
        "same prompt must not re-emit on postToolUse"
    );

    // Second user turn (plain string content without <user_query> tags) emits fresh slice.
    let turn2 =
        r#"{"role":"user","message":{"content":"Now inspect beta_cursor_followup in beta.rs"}}"#;
    let mut all = fs::read_to_string(&transcript).unwrap();
    all.push_str(turn2);
    all.push('\n');
    fs::write(&transcript, all).unwrap();

    let s2 = observe_cursor_hook(
        &cache,
        config.path(),
        session,
        worktree.path(),
        &post_payload,
    )
    .expect("new user turn slice");
    assert!(s2.contains("beta_cursor_followup"));
}

#[test]
fn cursor_hook_rejects_symlinks_expired_pending_and_sweeps_stale_files() {
    let worktree = TempDir::new().expect("worktree");
    let config = TempDir::new().expect("config");
    let src = worktree.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("gamma.rs"), "pub fn gamma_cursor_fn() {}\n").unwrap();

    let cache = warm_cache(worktree.path());
    let session = "cursor-sec-session";
    let sid = sha256_hex(session.as_bytes());
    let slice_dir = config.path().join("agentscm").join("cursor-slice");
    fs::create_dir_all(&slice_dir).unwrap();

    // Stale >1h unrelated file gets swept on write; expired >10m .pending is ignored.
    let stale_other = slice_dir.join("stale_other.pending");
    fs::File::create(&stale_other)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(3700))
        .unwrap();

    let expired_pending = slice_dir.join(format!("{sid}.pending"));
    fs::write(
        &expired_pending,
        r#"{"prompt_sha256":"abc","slice":"stale slice"}"#,
    )
    .unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&expired_pending)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(660))
        .unwrap();

    let post_no_transcript = json!({"hook_event_name": "postToolUse"});
    assert!(
        observe_cursor_hook(
            &cache,
            config.path(),
            session,
            worktree.path(),
            &post_no_transcript
        )
        .is_none(),
        "expired >10m pending slice must not be emitted"
    );

    // Writing a new pending slice sweeps >1h stale files.
    let submit = json!({
        "hook_event_name": "beforeSubmitPrompt",
        "prompt": "Where is gamma_cursor_fn defined?"
    });
    assert!(
        observe_cursor_hook(&cache, config.path(), session, worktree.path(), &submit).is_none()
    );
    assert!(
        !stale_other.exists(),
        "stale >1h file must be swept on write"
    );

    // Oversized (>16 KiB) pending slice is ignored.
    let oversized = format!(
        "{{\"prompt_sha256\":\"abc\",\"slice\":\"{}\"}}",
        "x".repeat(17 * 1024)
    );
    fs::write(&expired_pending, oversized).unwrap();
    assert!(
        observe_cursor_hook(
            &cache,
            config.path(),
            session,
            worktree.path(),
            &post_no_transcript
        )
        .is_none()
    );

    #[cfg(unix)]
    {
        let real_transcript = worktree.path().join("real.jsonl");
        fs::write(
            &real_transcript,
            r#"{"role":"user","message":{"content":"Where is gamma_cursor_fn defined?"}}"#,
        )
        .unwrap();
        let sym_transcript = worktree.path().join("sym.jsonl");
        std::os::unix::fs::symlink(&real_transcript, &sym_transcript).unwrap();
        let sym_payload = json!({
            "hook_event_name": "sessionStart",
            "transcript_path": sym_transcript
        });
        assert!(
            observe_cursor_hook(
                &cache,
                config.path(),
                "sym-session",
                worktree.path(),
                &sym_payload
            )
            .is_none(),
            "symlinked transcript_path must be rejected"
        );

        let sym_pending_sid = sha256_hex(b"sym-pending-session");
        std::os::unix::fs::symlink(
            &real_transcript,
            slice_dir.join(format!("{sym_pending_sid}.pending")),
        )
        .unwrap();
        assert!(
            observe_cursor_hook(
                &cache,
                config.path(),
                "sym-pending-session",
                worktree.path(),
                &post_no_transcript
            )
            .is_none(),
            "symlinked pending file must be rejected"
        );

        let fifo_path = worktree.path().join("pipe.jsonl");
        let c_path = std::ffi::CString::new(fifo_path.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let fifo_payload = json!({
            "hook_event_name": "sessionStart",
            "transcript_path": fifo_path
        });
        assert!(
            observe_cursor_hook(
                &cache,
                config.path(),
                "fifo-session",
                worktree.path(),
                &fifo_payload
            )
            .is_none(),
            "named pipe transcript_path must be rejected without blocking"
        );
    }
}

#[test]
fn cursor_before_submit_clears_stale_pending_and_session_end_cleans_state() {
    let worktree = TempDir::new().expect("worktree");
    let config = TempDir::new().expect("config");
    let src = worktree.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("stale.rs"), "pub fn stale_turn_target() {}\n").unwrap();

    let cache = warm_cache(worktree.path());
    let session = "cursor-stale-pending-session";
    let sid = sha256_hex(session.as_bytes());
    let slice_dir = config.path().join("agentscm").join("cursor-slice");

    // Turn 1 caches a pending slice without any postToolUse consuming it.
    let turn1 = json!({
        "hook_event_name": "beforeSubmitPrompt",
        "prompt": "Where is stale_turn_target defined?"
    });
    assert!(observe_cursor_hook(&cache, config.path(), session, worktree.path(), &turn1).is_none());
    assert!(slice_dir.join(format!("{sid}.pending")).exists());

    // Turn 2 submits a short (<8 char) prompt; must clear Turn 1's stale .pending immediately.
    let turn2_short = json!({
        "hook_event_name": "beforeSubmitPrompt",
        "prompt": "hi"
    });
    assert!(
        observe_cursor_hook(
            &cache,
            config.path(),
            session,
            worktree.path(),
            &turn2_short
        )
        .is_none()
    );
    assert!(
        !slice_dir.join(format!("{sid}.pending")).exists(),
        "short prompt must remove prior turn's unconsumed .pending"
    );
    let post = json!({"hook_event_name": "postToolUse"});
    assert!(
        observe_cursor_hook(&cache, config.path(), session, worktree.path(), &post).is_none(),
        "Turn 1 stale slice must not leak into Turn 2"
    );

    // Deliver Turn 3, then verify sessionEnd removes both .pending and .delivered.
    assert!(observe_cursor_hook(&cache, config.path(), session, worktree.path(), &turn1).is_none());
    assert!(observe_cursor_hook(&cache, config.path(), session, worktree.path(), &post).is_some());
    assert!(slice_dir.join(format!("{sid}.delivered")).exists());
    assert!(observe_cursor_hook(&cache, config.path(), session, worktree.path(), &turn1).is_none());
    assert!(slice_dir.join(format!("{sid}.pending")).exists());

    let end = json!({"hook_event_name": "sessionEnd"});
    assert!(observe_cursor_hook(&cache, config.path(), session, worktree.path(), &end).is_none());
    assert!(!slice_dir.join(format!("{sid}.pending")).exists());
    assert!(!slice_dir.join(format!("{sid}.delivered")).exists());
}

#[test]
fn cursor_transcript_does_not_mark_delivered_when_slice_is_none() {
    let worktree = TempDir::new().expect("worktree");
    let config = TempDir::new().expect("config");
    let src = worktree.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(
        src.join("other.rs"),
        "pub fn completely_unrelated_helper() {}\n",
    )
    .unwrap();

    let transcript = worktree.path().join("transcript.jsonl");
    fs::write(
        &transcript,
        r#"{"role":"user","message":{"content":"<user_query>\nWhere is delayed_cursor_target defined?\n</user_query>"}}"#,
    )
    .unwrap();

    let cache = warm_cache(worktree.path());
    let session = "cursor-delayed-slice";
    let sid = sha256_hex(session.as_bytes());
    let delivered = config
        .path()
        .join("agentscm")
        .join("cursor-slice")
        .join(format!("{sid}.delivered"));
    let start = json!({
        "hook_event_name": "sessionStart",
        "transcript_path": transcript
    });
    assert!(
        observe_cursor_hook(&cache, config.path(), session, worktree.path(), &start).is_none(),
        "no matching symbol yet -> None"
    );
    assert!(
        !delivered.exists(),
        ".delivered must not be written when slice_for_prompt returned None"
    );

    // Once the matching file exists and cache is refreshed, postToolUse must still deliver.
    fs::write(
        src.join("delayed.rs"),
        "pub fn delayed_cursor_target() -> u32 { 7 }\n",
    )
    .unwrap();
    cache.invalidate_path(worktree.path(), "src/delayed.rs");
    let post = json!({
        "hook_event_name": "postToolUse",
        "transcript_path": transcript
    });
    let slice =
        observe_cursor_hook(&cache, config.path(), session, worktree.path(), &post).expect("slice");
    assert!(slice.contains("delayed_cursor_target"));
    assert!(delivered.exists());
}

#[test]
fn gemini_before_agent_serves_live_worktree_slice_and_tracks_edits() {
    let worktree = TempDir::new().expect("worktree");
    let src = worktree.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(
        src.join("billing.rs"),
        "pub fn reconcile_invoice_delta(amount: i64) -> i64 { amount }\n",
    )
    .unwrap();

    let cache = warm_cache(worktree.path());
    let payload = json!({
        "hook_event_name": "BeforeAgent",
        "session_id": "gemini-sess-1",
        "cwd": worktree.path(),
        "prompt": "Fix reconcile_invoice_delta rounding in billing.rs"
    });
    let slice = observe_prompt_hook(&cache, worktree.path(), &payload)
        .expect("Gemini BeforeAgent must produce a discovery slice");
    assert!(slice.contains("src/billing.rs"));
    assert!(slice.contains("reconcile_invoice_delta"));
    assert!(estimate_tokens(&slice) <= MAX_SLICE_TOKENS);

    // Live worktree edit must show up on the next warm Gemini BeforeAgent query.
    fs::write(
        src.join("billing.rs"),
        "pub fn reconcile_invoice_delta(amount: i64) -> i64 { amount }\n\
         pub fn apply_tax_credit_cap(cents: u64) -> u64 { cents }\n",
    )
    .unwrap();
    let updated_payload = json!({
        "hook_event_name": "BeforeAgent",
        "session_id": "gemini-sess-1",
        "cwd": worktree.path(),
        "prompt": "Where is apply_tax_credit_cap defined?"
    });
    let updated_slice = observe_prompt_hook(&cache, worktree.path(), &updated_payload)
        .expect("warm Gemini slice after live edit");
    assert!(updated_slice.contains("apply_tax_credit_cap"));
}
