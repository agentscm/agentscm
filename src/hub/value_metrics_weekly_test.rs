use std::collections::BTreeMap;

use super::insights::{
    AttemptOutcome, AttemptPhase, CostKind, ReportedCost, UsageBasis, UsageMeasurementScope,
    UsageRecord,
};
use super::value_metrics::{
    StoredValueObservation, ValueFacts, ValueMetricsQuery, ValueObservation, ValueScope,
    ValueUsage, project,
};
use super::value_metrics_weekly::{project_weekly, week_start_utc};
use super::work::{ClaimStatus, WorkItem, WorkSource, WorkState};

fn sample_work(id: &str, scope: &[&str], created_at: i64, updated_at: i64) -> WorkItem {
    WorkItem {
        initial_issue_choice: Default::default(),
        issue_link: None,
        id: id.into(),
        repository: "agentscm/monorepo".into(),
        owner: "usr_1".into(),
        owner_login: "alice".into(),
        source: WorkSource::Native {
            request_key: id.into(),
        },
        title: format!("Work {id}"),
        description: None,
        state: WorkState::Active,
        claim_status: ClaimStatus::Active,
        last_checkin_at: updated_at,
        reported_at: None,
        generation: 1,
        lead_token: "tok_1".into(),
        lead_agent: "claude".into(),
        lead_session: "sess_1".into(),
        participants: vec![],
        scope: scope.iter().map(|s| (*s).to_owned()).collect(),
        finished_paths: vec![],
        branch: Some("feat/x".into()),
        branches: vec![],
        worktree: None,
        checkout_id: None,
        next_action: None,
        current: None,
        blocker: None,
        depends_on: vec![],
        related_work: vec![],
        created_at,
        updated_at,
        created_seq: 1,
        updated_seq: 1,
    }
}

fn empty_facts() -> ValueFacts {
    ValueFacts {
        scope: ValueScope {
            provider: "github".into(),
            host: "github.com".into(),
            repository: "agentscm/monorepo".into(),
            repository_id: Some(1),
        },
        current_configuration: vec![],
        works: vec![],
        usage: vec![],
        deliveries: vec![],
        observations: vec![],
        merges: vec![],
        handoffs: vec![],
        handoffs_complete: true,
        capture_failures: false,
        delivery_retained_from: None,
        cap_rejections: 0,
        complete: true,
        request_membership: BTreeMap::new(),
        request_membership_complete: true,
        delivery_pruned_range: None,
        context_population: String::new(),
        contested: vec![],
        contested_complete: true,
        duplicate_starts: vec![],
        duplicate_starts_complete: true,
        overhead: vec![],
        overhead_complete: true,
    }
}

#[allow(clippy::too_many_arguments)]
fn make_obs(
    seq: i64,
    at: i64,
    work_id: Option<&str>,
    identity: &str,
    kind: &str,
    state: &str,
    policy: &str,
    evidence_id: Option<&str>,
) -> StoredValueObservation {
    StoredValueObservation {
        sequence: seq,
        at,
        observation: ValueObservation {
            work_id: work_id.map(str::to_owned),
            generation: work_id.map(|_| 1),
            identity: identity.into(),
            kind: kind.into(),
            state: state.into(),
            branch: "feat/a".into(),
            source: "feat/b".into(),
            recipe: "cargo-test".into(),
            policy: policy.into(),
            gate: "stop".into(),
            evidence_id: evidence_id.map(str::to_owned),
            reason: "rehearsal".into(),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn make_usage(
    work: &str,
    at: i64,
    req_id: &str,
    phase: AttemptPhase,
    scope: UsageMeasurementScope,
    input: i64,
    cache_read: i64,
    output: i64,
    cost_micros: Option<i64>,
) -> ValueUsage {
    ValueUsage {
        owner: "usr_1".into(),
        work: work.into(),
        at,
        request: UsageRecord {
            work_id: work.into(),
            observation_id: format!("obs_{req_id}_{at}"),
            generation: 1,
            provider_request_id: Some(req_id.into()),
            provider_event_id: None,
            measurement_scope: Some(scope),
            session: "sess_1".into(),
            phase,
            outcome: AttemptOutcome::Succeeded,
            agent: "claude".into(),
            provider: "anthropic".into(),
            model: "claude-sonnet-4".into(),
            usage_basis: UsageBasis::ProviderResult,
            source_commit: None,
            action_id: None,
            attempt_id: None,
            input_tokens: Some(input),
            output_tokens: Some(output),
            cache_read_input_tokens: Some(cache_read),
            cache_creation_input_tokens: Some(100),
            cache_creation_5m_input_tokens: None,
            cache_creation_1h_input_tokens: None,
            cost: cost_micros.map(|m| ReportedCost {
                kind: CostKind::ReportedCharge,
                currency: "USD".into(),
                amount_micros: m,
                basis: "provider".into(),
            }),
            occurred_at: Some(at),
        },
    }
}

#[test]
fn week_start_utc_aligns_to_monday_midnight() {
    let thu = 1_796_904_000;
    let mon = 1_796_601_600;
    assert_eq!(week_start_utc(thu), mon);
    assert_eq!(week_start_utc(mon), mon);
    assert_eq!(week_start_utc(mon - 1), mon - 604_800);
}

#[test]
fn value_observation_validates_weekly_kinds_and_rejects_bad_states() {
    let wid = "wrk_1234567890abcdef1234567890abcdef";
    assert!(
        make_obs(
            1,
            100,
            Some(wid),
            "reh-1",
            "rehearsal_result",
            "text_conflict",
            "same_tool,different_person",
            None
        )
        .observation
        .validate()
        .is_ok()
    );
    assert!(
        make_obs(
            2,
            200,
            Some(wid),
            "res-1",
            "collision_resolution",
            "before_finish",
            "same_session",
            Some("reh-1")
        )
        .observation
        .validate()
        .is_ok()
    );
    assert!(
        make_obs(
            3,
            300,
            Some(wid),
            "chk-1",
            "finish_check",
            "held_then_passed",
            "finish_gate",
            None
        )
        .observation
        .validate()
        .is_ok()
    );
    assert!(
        make_obs(
            4,
            400,
            None,
            "bad-1",
            "rehearsal_result",
            "before_finish",
            "same_session",
            None
        )
        .observation
        .validate()
        .is_err()
    );
}

#[test]
fn project_weekly_counts_overlap_rehearsals_resolutions_fix_cost_and_finish_checks() {
    let mon = 1_796_601_600;
    let w1 = "wrk_aaaa1111bbbb2222aaaa1111bbbb2222";
    let w2 = "wrk_cccc3333dddd4444cccc3333dddd4444";
    let w3 = "wrk_eeee5555ffff6666eeee5555ffff6666";
    let mut facts = empty_facts();
    facts.works = vec![
        sample_work(w1, &["src/a.rs"], mon + 100, mon + 500),
        sample_work(w2, &["src/a.rs"], mon + 200, mon + 600),
        sample_work(w3, &["src/b.rs"], mon + 250, mon + 400),
    ];
    facts.observations = vec![
        make_obs(
            1,
            mon + 300,
            Some(w1),
            "reh-conflict",
            "rehearsal_result",
            "text_conflict",
            "different_tool,same_person",
            None,
        ),
        make_obs(
            2,
            mon + 310,
            Some(w3),
            "reh-clean",
            "rehearsal_result",
            "clean",
            "same_tool,same_person",
            None,
        ),
        make_obs(
            3,
            mon + 450,
            Some(w1),
            "res-1",
            "collision_resolution",
            "before_finish",
            "same_session",
            Some("reh-conflict"),
        ),
        // Unmatched collision evidence_id must NOT fall back to epoch 0 and attribute earlier usage.
        make_obs(
            4,
            mon + 455,
            Some(w1),
            "res-unmatched",
            "collision_resolution",
            "before_finish",
            "same_session",
            Some("missing-collision"),
        ),
        make_obs(
            5,
            mon + 460,
            Some(w1),
            "chk-1",
            "finish_check",
            "held_then_passed",
            "finish_gate",
            None,
        ),
    ];
    facts.usage = vec![
        // Complementary reports for req_1: first has tokens, second adds cost.
        make_usage(
            w1,
            mon + 350,
            "req_1",
            AttemptPhase::Repair,
            UsageMeasurementScope::Request,
            1000,
            5000,
            400,
            None,
        ),
        make_usage(
            w1,
            mon + 351,
            "req_1",
            AttemptPhase::Repair,
            UsageMeasurementScope::Request,
            0,
            0,
            0,
            Some(12_000),
        ),
        // SessionCumulative must be excluded.
        make_usage(
            w1,
            mon + 360,
            "req_cum",
            AttemptPhase::Repair,
            UsageMeasurementScope::SessionCumulative,
            99999,
            99999,
            99999,
            Some(999_999),
        ),
        // Early implementation turn before collision -> must be excluded.
        make_usage(
            w1,
            mon + 150,
            "req_early",
            AttemptPhase::Implementation,
            UsageMeasurementScope::Request,
            5000,
            0,
            1000,
            Some(50_000),
        ),
    ];

    let buckets = project_weekly(&facts, mon, mon + 1000, mon + 1000, None);
    assert_eq!(buckets.len(), 1);
    let b = &buckets[0];
    assert_eq!(b.week_start, mon);
    assert_eq!(b.total_works, 3);
    assert_eq!(b.overlapping_works, 2);
    assert_eq!(b.rehearsals.clean, 1);
    assert_eq!(b.rehearsals.text_conflict, 1);
    assert_eq!(b.rehearsals.different_tool_collisions, 1);
    assert_eq!(b.rehearsals.same_person_collisions, 1);
    assert_eq!(b.resolutions.before_finish, 2);
    assert_eq!(b.fix_cost.attributed_collisions, 1);
    assert_eq!(b.fix_cost.uncached_input_tokens, 1000);
    assert_eq!(b.fix_cost.cache_read_input_tokens, 5000);
    assert_eq!(b.fix_cost.cache_creation_input_tokens, 100);
    assert_eq!(b.fix_cost.output_tokens, 400);
    assert_eq!(b.fix_cost.cost_micros_usd, Some(12_000));
    assert_eq!(b.finish_checks.held_then_passed, 1);

    // Regression: new observation kinds must NOT pollute ValueMetrics::evidence, issues, followups,
    // or coverage.observed_works when projected through value_metrics::project().
    let query = ValueMetricsQuery {
        since: Some(mon),
        until: Some(mon + 1000),
        work_id: None,
        repository: None,
        after: None,
        limit: Some(20),
    };
    let metrics = project(vec![facts], &query, mon + 1000).expect("project succeeds");
    assert!(metrics.evidence.iter().all(|e| !matches!(
        e.kind.as_str(),
        "rehearsal_result" | "collision_resolution" | "finish_check"
    )));
    // Only w1 is observed via usage; w3's rehearsal_result must not mark w3 observed.
    assert_eq!(metrics.coverage.observed_works, 1);
    assert_eq!(metrics.weekly_collisions.len(), 1);
    assert_eq!(metrics.weekly_collisions[0].rehearsals.text_conflict, 1);
}
