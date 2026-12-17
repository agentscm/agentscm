use std::sync::Arc;

use reqwest::StatusCode;
use serde_json::{Value, json};

use super::super::HubState;
use super::super::hook::routes as hook_routes;
use super::super::hook_overhead::SessionOverhead;
use super::super::store::{self, ForgeIdentity, unix_now};
use super::*;

fn runtime_savings_obs(
    seq: i64,
    at: i64,
    session: &str,
    counts: RuntimeSavingsCounts,
) -> StoredValueObservation {
    StoredValueObservation {
        sequence: seq,
        at,
        observation: ValueObservation {
            work_id: None,
            generation: None,
            identity: session.to_owned(),
            kind: "runtime_savings".to_owned(),
            state: "reported".to_owned(),
            branch: "main".to_owned(),
            source: "claude".to_owned(),
            recipe: "runtime_savings".to_owned(),
            policy: "savings_ledger".to_owned(),
            gate: "hook".to_owned(),
            evidence_id: None,
            reason: counts.encode_compact(),
        },
    }
}

fn session_overhead(session: &str, hub_calls: u64) -> SessionOverhead {
    SessionOverhead {
        session: session.to_owned(),
        agent: "claude".to_owned(),
        hub_calls,
        first_at: 100,
        updated_at: 150,
        ..Default::default()
    }
}

#[test]
fn value_observation_validates_runtime_savings_state() {
    let valid = runtime_savings_obs(
        1,
        100,
        "sess-1",
        RuntimeSavingsCounts {
            discovery_slices: 2,
            ..Default::default()
        },
    )
    .observation;
    assert!(valid.validate().is_ok());

    for bad_state in ["resolved", "unknown", "observed", ""] {
        let mut invalid = valid.clone();
        invalid.state = bad_state.to_owned();
        assert!(
            invalid.validate().is_err(),
            "state {bad_state:?} should be rejected"
        );
    }
}

#[test]
fn none_observed_serializes_counts_as_null_and_never_zero() {
    let f = tests::facts();
    let metrics = project(vec![f], &ValueMetricsQuery::default(), 200).unwrap();

    assert_eq!(metrics.runtime_savings.availability, "none_observed");
    assert!(!metrics.runtime_savings.partial);
    assert_eq!(metrics.runtime_savings.sessions_reporting, 0);
    assert_eq!(metrics.runtime_savings.sessions_without_report, 0);
    assert_eq!(metrics.runtime_savings.counts, None);

    let json = serde_json::to_value(&metrics).unwrap();
    let rs = json
        .get("runtime_savings")
        .expect("runtime_savings serialized");
    assert_eq!(rs["availability"], "none_observed");
    assert_eq!(rs["partial"], false);
    assert_eq!(rs["sessions_reporting"], 0);
    assert_eq!(rs["sessions_without_report"], 0);
    assert!(
        rs.get("counts").is_some_and(Value::is_null),
        "counts must serialize explicitly as JSON null, got: {rs}"
    );
    assert!(rs.get("cost").is_none());
    assert!(rs.get("cost_usd").is_none());
}

#[test]
fn work_scoped_query_marks_runtime_savings_not_scoped_to_work() {
    let mut f = tests::facts();
    f.observations.push(runtime_savings_obs(
        1,
        120,
        "sess-1",
        RuntimeSavingsCounts {
            discovery_slices: 5,
            thrash_halts: 1,
            ..Default::default()
        },
    ));
    f.overhead.push(session_overhead("sess-1", 4));

    let query = ValueMetricsQuery {
        work_id: Some(format!("wrk_{}", "a".repeat(32))),
        since: Some(0),
        until: Some(200),
        ..Default::default()
    };
    let metrics = project(vec![f], &query, 200).unwrap();

    assert_eq!(metrics.runtime_savings.availability, "not_scoped_to_work");
    assert!(!metrics.runtime_savings.partial);
    assert_eq!(metrics.runtime_savings.sessions_reporting, 0);
    assert_eq!(metrics.runtime_savings.sessions_without_report, 0);
    assert_eq!(metrics.runtime_savings.counts, None);

    let json = serde_json::to_value(&metrics).unwrap();
    assert!(json["runtime_savings"]["counts"].is_null());
}

#[test]
fn same_session_reports_take_component_wise_max_and_distinct_sessions_sum() {
    let mut f = tests::facts();
    f.observations = vec![
        // Outside window (before since=100) — must be ignored.
        runtime_savings_obs(
            1,
            50,
            "sess-old",
            RuntimeSavingsCounts {
                discovery_slices: 99,
                ..Default::default()
            },
        ),
        // Session A: two cumulative reports; must take component-wise max, never sum.
        runtime_savings_obs(
            2,
            110,
            "sess-a",
            RuntimeSavingsCounts {
                discovery_slices: 3,
                thrash_halts: 2,
                ast_auto_merges: 0,
                compact_vetoes: 1,
                mcp_compacts: 0,
            },
        ),
        runtime_savings_obs(
            3,
            140,
            "sess-a",
            RuntimeSavingsCounts {
                discovery_slices: 7,
                thrash_halts: 1,
                ast_auto_merges: 2,
                compact_vetoes: 1,
                mcp_compacts: 3,
            },
        ),
        // Session B: distinct session — must sum with session A's max.
        runtime_savings_obs(
            4,
            160,
            "sess-b",
            RuntimeSavingsCounts {
                discovery_slices: 5,
                thrash_halts: 1,
                ast_auto_merges: 2,
                compact_vetoes: 1,
                mcp_compacts: 2,
            },
        ),
    ];
    f.overhead = vec![
        session_overhead("sess-a", 10),
        session_overhead("sess-b", 6),
    ];

    let query = ValueMetricsQuery {
        since: Some(100),
        until: Some(200),
        ..Default::default()
    };
    let metrics = project(vec![f], &query, 200).unwrap();

    assert_eq!(metrics.runtime_savings.availability, "observed");
    assert!(!metrics.runtime_savings.partial);
    assert_eq!(metrics.runtime_savings.sessions_reporting, 2);
    assert_eq!(metrics.runtime_savings.sessions_without_report, 0);
    assert_eq!(
        metrics.runtime_savings.counts,
        Some(RuntimeSavingsCounts {
            discovery_slices: 12, // max(3,7) + 5
            thrash_halts: 3,      // max(2,1) + 1
            ast_auto_merges: 4,   // max(0,2) + 2
            compact_vetoes: 2,    // max(1,1) + 1
            mcp_compacts: 5,      // max(0,3) + 2
        })
    );
}

#[test]
fn clean_zero_event_and_unknown_sessions_do_not_mark_partial_while_truncation_does() {
    let mut f = tests::facts();
    f.observations = vec![runtime_savings_obs(
        1,
        120,
        "sess-reporting",
        RuntimeSavingsCounts {
            discovery_slices: 4,
            ..Default::default()
        },
    )];
    f.overhead = vec![
        session_overhead("sess-reporting", 5),
        session_overhead("sess-clean-zero", 3),
        session_overhead("unknown", 7),
        session_overhead("", 2),
        session_overhead("sess-zero-calls", 0),
    ];

    // (a) "unknown" and empty session overhead rows are excluded from sessions_without_report.
    // (b) A clean 0-event session increments sessions_without_report without setting partial = true.
    let metrics = project(vec![f.clone()], &ValueMetricsQuery::default(), 200).unwrap();
    assert_eq!(metrics.runtime_savings.availability, "observed");
    assert!(!metrics.runtime_savings.partial);
    assert_eq!(metrics.runtime_savings.sessions_reporting, 1);
    assert_eq!(metrics.runtime_savings.sessions_without_report, 1);
    assert!(
        metrics
            .coverage
            .gaps
            .iter()
            .any(|g| g.contains("sent no runtime savings report"))
    );

    // (c) !observations_complete sets partial = true.
    f.overhead.retain(|row| row.session == "sess-reporting");
    let mut obs_incomplete = f.clone();
    obs_incomplete.complete = false;
    let truncated_obs = project(vec![obs_incomplete], &ValueMetricsQuery::default(), 200).unwrap();
    assert!(truncated_obs.runtime_savings.partial);
    assert_eq!(truncated_obs.runtime_savings.sessions_without_report, 0);
    assert!(
        truncated_obs
            .coverage
            .gaps
            .iter()
            .any(|g| g.contains("Runtime savings for this window are partial"))
    );

    // (c) !overhead_complete also sets partial = true.
    let mut overhead_incomplete = f;
    overhead_incomplete.overhead_complete = false;
    let truncated_overhead = project(
        vec![overhead_incomplete],
        &ValueMetricsQuery::default(),
        200,
    )
    .unwrap();
    assert!(truncated_overhead.runtime_savings.partial);
    assert_eq!(
        truncated_overhead.runtime_savings.sessions_without_report,
        0
    );
    assert!(
        truncated_overhead
            .coverage
            .gaps
            .iter()
            .any(|g| g.contains("Runtime savings for this window are partial"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hook_endpoint_persists_runtime_savings_and_value_metrics_projects_them() {
    let dir = tempfile::tempdir().unwrap();
    let store = store::open(&format!(
        "sqlite://{}",
        dir.path().join("hub.sqlite").display()
    ))
    .unwrap();
    let objects = Arc::new(crate::backend::LocalBackend::open(dir.path().join("objects")).unwrap());
    let user = store
        .upsert_user(
            &ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id: 7,
            },
            "alex",
        )
        .unwrap();
    let (token_id, secret) =
        store::mint_agent_token(store.as_ref(), &user.id, "hook-test", "acme/app", 3600).unwrap();
    let bearer = secret.expose().to_owned();
    let state = HubState::new(store.clone(), objects);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let app = hook_routes().with_state(state);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::new();
    let post_hook = |body: Value| {
        let client = client.clone();
        let url = format!("{base_url}/v1/hub/hook/claude");
        let bearer = bearer.clone();
        async move {
            let resp = client
                .post(url)
                .bearer_auth(bearer)
                .header("content-type", "application/json")
                .body(body.to_string())
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }
    };

    // First report for sess-1 with an oversized counter (capped at 100_000) and a negative value (ignored).
    post_hook(json!({
        "hook_event_name": "PostToolUse",
        "session_id": "sess-1",
        "tool_name": "Read",
        "runtime_savings": {
            "discovery_slices": 3,
            "thrash_halts": -5,
            "ast_auto_merges": 250_000,
            "compact_vetoes": 1,
            "mcp_compacts": "bad"
        }
    }))
    .await;

    // Second report for sess-1 with higher discovery_slices (takes component-wise max).
    post_hook(json!({
        "hook_event_name": "PostToolUse",
        "session_id": "sess-1",
        "tool_name": "Read",
        "runtime_savings": {
            "discovery_slices": 8,
            "thrash_halts": 2,
            "ast_auto_merges": 1,
            "compact_vetoes": 1,
            "mcp_compacts": 4
        }
    }))
    .await;

    // Distinct session sess-2 (sums with sess-1).
    post_hook(json!({
        "hook_event_name": "PostToolUse",
        "session_id": "sess-2",
        "tool_name": "Read",
        "runtime_savings": {
            "discovery_slices": 2,
            "thrash_halts": 1,
            "ast_auto_merges": 0,
            "compact_vetoes": 0,
            "mcp_compacts": 1
        }
    }))
    .await;

    let now = unix_now();
    let query = ValueMetricsQuery {
        since: Some(now - 3600),
        until: Some(now),
        ..Default::default()
    };
    let metrics = store.value_metrics(&token_id, &query, now).unwrap();

    assert_eq!(metrics.runtime_savings.availability, "observed");
    assert_eq!(metrics.runtime_savings.sessions_reporting, 2);
    assert_eq!(
        metrics.runtime_savings.counts,
        Some(RuntimeSavingsCounts {
            discovery_slices: 10,                         // max(3,8) + 2
            thrash_halts: 3,                              // max(0,2) + 1
            ast_auto_merges: MAX_RUNTIME_SAVINGS_COUNTER, // max(100_000,1) + 0
            compact_vetoes: 1,                            // max(1,1) + 0
            mcp_compacts: 5,                              // max(0,4) + 1
        })
    );
}
