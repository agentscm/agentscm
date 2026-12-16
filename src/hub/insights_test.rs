use super::*;

fn sample_work() -> WorkItem {
    WorkItem {
        initial_issue_choice: Default::default(),
        issue_link: None,
        id: "wrk_0123456789abcdef0123456789abcdef".into(),
        repository: "sample/repo".into(),
        owner: "alice".into(),
        owner_login: "alice".into(),
        source: super::super::work::WorkSource::Native {
            request_key: "fixture".into(),
        },
        title: "sample".into(),
        description: None,
        state: WorkState::Active,
        claim_status: ClaimStatus::Active,
        last_checkin_at: 1_700_000_000,
        reported_at: None,
        generation: 1,
        lead_token: "tok-1".into(),
        lead_agent: "claude".into(),
        lead_session: "ses-1".into(),
        participants: vec![],
        scope: vec![],
        branch: Some("feat/test".into()),
        branches: Vec::new(),
        checkout_id: None,
        checkouts: Vec::new(),
        worktree: None,
        next_action: None,
        current: None,
        blocker: None,
        depends_on: vec![],
        related_work: vec![],
        created_at: 1_700_000_000,
        updated_at: 1_700_000_000,
        created_seq: 1,
        updated_seq: 1,
        finished_paths: Vec::new(),
    }
}

#[test]
fn provider_cache_accounting_table_covers_disjoint_inclusive_and_unknown() {
    for (provider, model, expected) in [
        (
            "anthropic",
            "claude-sonnet-4-5",
            Some(CacheAccountingMode::DisjointCache),
        ),
        (
            "unknown",
            "claude-opus-4-6",
            Some(CacheAccountingMode::DisjointCache),
        ),
        ("openai", "gpt-5", Some(CacheAccountingMode::InclusiveCache)),
        (
            "codex",
            "unknown",
            Some(CacheAccountingMode::InclusiveCache),
        ),
        (
            "google",
            "gemini-2.5-pro",
            Some(CacheAccountingMode::InclusiveCache),
        ),
        (
            "unknown",
            "gemini-2.5-flash",
            Some(CacheAccountingMode::InclusiveCache),
        ),
        (
            "unknown",
            "o3-mini",
            Some(CacheAccountingMode::InclusiveCache),
        ),
        ("unknown", "unknown", None),
        ("custom-local", "my-model", None),
    ] {
        assert_eq!(
            provider_cache_accounting(provider, model),
            expected,
            "provider={provider} model={model}"
        );
    }
}

#[test]
fn normalize_uncached_input_handles_disjoint_inclusive_cached_only_and_partial_turns() {
    // Disjoint (Anthropic): input_tokens is already uncached.
    assert_eq!(
        normalize_uncached_input(CacheAccountingMode::DisjointCache, Some(120), Some(5_000)),
        Some(120)
    );
    assert_eq!(
        normalize_uncached_input(CacheAccountingMode::DisjointCache, Some(0), Some(5_000)),
        Some(0)
    );
    assert_eq!(
        normalize_uncached_input(CacheAccountingMode::DisjointCache, None, Some(5_000)),
        None
    );

    // Inclusive (OpenAI / Google): subtract cache_read from input_tokens.
    assert_eq!(
        normalize_uncached_input(
            CacheAccountingMode::InclusiveCache,
            Some(5_120),
            Some(5_000)
        ),
        Some(120)
    );
    // Cached-only turn: input == cache_read -> 0 uncached input.
    assert_eq!(
        normalize_uncached_input(
            CacheAccountingMode::InclusiveCache,
            Some(5_000),
            Some(5_000)
        ),
        Some(0)
    );
    // Partial/error turn: missing cache_read stays unknown rather than misclassifying inclusive input.
    assert_eq!(
        normalize_uncached_input(CacheAccountingMode::InclusiveCache, Some(5_000), None),
        None
    );
    // Inconsistent counts (cache_read > input) stay unknown rather than underflowing.
    assert_eq!(
        normalize_uncached_input(CacheAccountingMode::InclusiveCache, Some(100), Some(500)),
        None
    );
}

#[test]
fn inline_usage_normalizes_inclusive_providers_and_sums_cache_write_tiers() {
    let item = sample_work();

    // OpenAI provider_result auto-normalizes inclusive input_tokens.
    let openai = InlineUsageArgs {
        provider: Some("openai".into()),
        model: Some("gpt-5".into()),
        usage_basis: Some(UsageBasis::ProviderResult),
        input_tokens: Some(10_500),
        output_tokens: Some(300),
        cache_read_input_tokens: Some(10_000),
        occurred_at: Some(1_700_000_100),
        ..Default::default()
    }
    .into_record("tok-1", &item, "ses-1", "op-1", AttemptOutcome::Succeeded)
    .unwrap();
    assert_eq!(openai.input_tokens, Some(500));
    assert_eq!(openai.cache_read_input_tokens, Some(10_000));
    assert_eq!(openai.occurred_at, Some(1_700_000_100));

    // Anthropic provider_result preserves disjoint input_tokens and sums 5m + 1h cache writes.
    let anthropic = InlineUsageArgs {
        provider: Some("anthropic".into()),
        model: Some("claude-sonnet-4-5".into()),
        usage_basis: Some(UsageBasis::ProviderResult),
        input_tokens: Some(500),
        output_tokens: Some(300),
        cache_read_input_tokens: Some(10_000),
        cache_creation_5m_input_tokens: Some(1_200),
        cache_creation_1h_input_tokens: Some(800),
        ..Default::default()
    }
    .into_record("tok-1", &item, "ses-1", "op-2", AttemptOutcome::Succeeded)
    .unwrap();
    assert_eq!(anthropic.input_tokens, Some(500));
    assert_eq!(anthropic.cache_creation_input_tokens, Some(2_000));
    assert_eq!(anthropic.cache_creation_5m_input_tokens, Some(1_200));
    assert_eq!(anthropic.cache_creation_1h_input_tokens, Some(800));

    // Explicit input_tokens_include_cache overrides inference even on unknown providers.
    let explicit = InlineUsageArgs {
        provider: Some("custom".into()),
        model: Some("custom-1".into()),
        usage_basis: Some(UsageBasis::Reported),
        input_tokens: Some(4_000),
        cache_read_input_tokens: Some(4_000),
        input_tokens_include_cache: Some(true),
        ..Default::default()
    }
    .into_record("tok-1", &item, "ses-1", "op-3", AttemptOutcome::Succeeded)
    .unwrap();
    assert_eq!(explicit.input_tokens, Some(0));
}

#[test]
fn replay_window_and_cache_write_tiers_summarize_cleanly() {
    let item = sample_work();
    let now = 1_700_700_000;
    let make = |obs: &str, occurred_at: Option<i64>, c5: Option<i64>, c1h: Option<i64>| {
        InlineUsageArgs {
            observation_id: Some(obs.into()),
            provider: Some("anthropic".into()),
            model: Some("claude-opus-4-6".into()),
            usage_basis: Some(UsageBasis::ProviderResult),
            input_tokens: Some(100),
            output_tokens: Some(50),
            cache_read_input_tokens: Some(9_000),
            cache_creation_5m_input_tokens: c5,
            cache_creation_1h_input_tokens: c1h,
            occurred_at,
            ..Default::default()
        }
        .into_record("tok-1", &item, "ses-1", obs, AttemptOutcome::Succeeded)
        .unwrap()
    };

    // Exactly at 7-day boundary passes; 1s older fails.
    assert!(
        make("at-edge", Some(now - MAX_REPLAY_WINDOW_SECS), None, None)
            .validate_replay_window(now)
            .is_ok()
    );
    assert!(
        make(
            "too-old",
            Some(now - MAX_REPLAY_WINDOW_SECS - 1),
            None,
            None
        )
        .validate_replay_window(now)
        .is_err()
    );
    // Future skew within 5m passes; 1s beyond fails.
    assert!(
        make("skew-ok", Some(now + MAX_FUTURE_SKEW_SECS), None, None)
            .validate_replay_window(now)
            .is_ok()
    );
    assert!(
        make("skew-bad", Some(now + MAX_FUTURE_SKEW_SECS + 1), None, None)
            .validate_replay_window(now)
            .is_err()
    );

    // Summarize 5m and 1h cache-write tiers separately.
    let summary = summarize_usage(&[
        UsageObservation {
            received_at: now,
            request: make("r1", Some(now - 60), Some(400), None),
        },
        UsageObservation {
            received_at: now,
            request: make("r2", Some(now - 30), Some(100), Some(2_500)),
        },
    ])
    .unwrap();
    assert_eq!(summary.cache_creation_input_tokens, Some(3_000));
    assert_eq!(summary.cache_creation_5m_input_tokens, Some(500));
    assert_eq!(summary.cache_creation_1h_input_tokens, Some(2_500));
    assert_eq!(summary.cache_creation_5m_input_known_observations, 2);
    assert_eq!(summary.cache_creation_1h_input_known_observations, 1);
    assert_eq!(
        summary.token_groups[0].cache_creation_5m_input_tokens,
        Some(500)
    );
    assert_eq!(
        summary.token_groups[0].cache_creation_1h_input_tokens,
        Some(2_500)
    );
}
