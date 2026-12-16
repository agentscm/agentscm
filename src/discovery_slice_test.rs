use std::fs;
use std::time::{Duration, Instant};

use serde_json::json;
use tempfile::TempDir;

use super::*;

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
        let slice = idx.slice_for_prompt(&q, SLICE_BUDGET).expect("slice");
        latencies.push(start.elapsed());
        assert!(slice.contains(&format!("module_{:03}.rs", i % 120)));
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

    let cache = DiscoveryCache::new();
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
    let (idx, rs_slice) = LiveWorktreeIndex::build_for_prompt(
        dir.path(),
        "Fix bug in thrash_breaker.rs record_thrash_event",
        Duration::from_millis(25),
    )
    .expect("cold build_for_prompt");
    let rs_slice = rs_slice.expect("cold thrash_breaker slice");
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
