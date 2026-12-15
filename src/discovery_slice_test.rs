use std::fs;
use std::time::{Duration, Instant};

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
fn warm_in_memory_slice_meets_50ms_p95_latency_sla() {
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
    let p95 = latencies[(latencies.len() * 95) / 100];
    assert!(
        p95 < Duration::from_millis(50),
        "warm live-worktree slice p95 latency {p95:?} exceeded 50ms SLA"
    );
}
