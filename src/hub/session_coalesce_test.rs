use super::{HEARTBEAT_COALESCE_SECONDS, SessionCall};
use crate::hub::store::{self, ForgeIdentity, Store, mint_agent_token};
use crate::hub::work::{WorkRole, WorkStart};

fn setup_store(url: &str) -> (std::sync::Arc<dyn Store>, String, String) {
    let store = store::open(url).unwrap();
    let user = store
        .upsert_user(
            &ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id: 728,
            },
            "perf-user",
        )
        .unwrap();
    let (tok1, _) = mint_agent_token(&*store, &user.id, "agent-a", "acme/perf", 3600).unwrap();
    let (tok2, _) = mint_agent_token(&*store, &user.id, "agent-b", "acme/perf", 3600).unwrap();
    (store, tok1, tok2)
}

fn hook_call(session: &str, paths: &[&str], task: Option<&str>) -> SessionCall {
    SessionCall {
        session: Some(session.into()),
        via: "hook:claude".into(),
        task: task.map(str::to_owned),
        paths: paths.iter().map(|p| (*p).to_owned()).collect(),
        deny: true,
        report: true,
    }
}

fn work_start_req(
    session: &str,
    role: WorkRole,
    work_id: Option<String>,
    title: &str,
    scope: &[&str],
    branch: Option<&str>,
) -> WorkStart {
    WorkStart {
        issue_choice: None,
        work_id: work_id.clone(),
        source: None,
        request_key: if work_id.is_none() {
            Some(format!("req-{session}"))
        } else {
            None
        },
        title: title.into(),
        description: None,
        session: session.into(),
        role,
        scope: scope.iter().map(|s| (*s).to_owned()).collect(),
        branch: branch.map(str::to_owned),
        worktree: None,
        checkout_id: None,
        next_action: None,
        takeover_generation: None,
        depends_on: Vec::new(),
        related_work: Vec::new(),
        preflight: None,
    }
}

#[test]
fn heartbeat_coalescing_skips_redundant_writes_on_sqlite_and_flushes_on_changes_or_interval() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("coalesce.sqlite");
    let url = format!("sqlite://{}", db_path.display());
    let (store, tok1, tok2) = setup_store(&url);
    let t0 = store::unix_now();

    // Initial touch writes session and intent at t0.
    let first = store
        .touch_session(&tok1, &hook_call("s1", &["src/a.rs"], Some("work")), t0)
        .unwrap();
    let intent_id = first.intent.as_ref().unwrap().id.clone();

    // 20 routine heartbeats within the coalescing window (t0 + 1 .. t0 + 20) must NOT update
    // hub_sessions.updated_at or hub_intents.updated_at.
    for dt in 1..=20 {
        let touched = store
            .touch_session(&tok1, &hook_call("s1", &["src/a.rs"], None), t0 + dt)
            .unwrap();
        assert_eq!(touched.intent.as_ref().unwrap().id, intent_id);
        assert!(touched.added.is_empty());
    }
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let (sess_updated, intent_updated): (i64, i64) = conn
        .query_row(
            "SELECT s.updated_at, i.updated_at FROM hub_sessions s
             JOIN hub_intents i ON i.id = s.intent
             WHERE s.token = ?1 AND s.session = 's1'",
            [&tok1],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        sess_updated, t0,
        "routine heartbeats within 30s must coalesce"
    );
    assert_eq!(
        intent_updated, t0,
        "intent updated_at must coalesce within 30s"
    );

    // Touching a NEW path within 30s must flush immediately (zero loss of overlap accuracy).
    let t_new_path = t0 + 21;
    let added = store
        .touch_session(&tok1, &hook_call("s1", &["src/b.rs"], None), t_new_path)
        .unwrap();
    assert_eq!(added.added, vec!["src/b.rs"]);
    let sess_updated: i64 = conn
        .query_row(
            "SELECT updated_at FROM hub_sessions WHERE token = ?1 AND session = 's1'",
            [&tok1],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(sess_updated, t_new_path);

    // Another agent touching src/b.rs sees the live hold overlap immediately.
    let overlap = store
        .touch_session(
            &tok2,
            &hook_call("s2", &["src/b.rs"], Some("other")),
            t_new_path + 1,
        )
        .unwrap();
    assert_eq!(overlap.live_holds.len() + overlap.overlaps.len(), 1);

    // After HEARTBEAT_COALESCE_SECONDS, a routine heartbeat flushes updated_at.
    let t_flush = t_new_path + HEARTBEAT_COALESCE_SECONDS;
    store
        .touch_session(&tok1, &hook_call("s1", &["src/b.rs"], None), t_flush)
        .unwrap();
    let sess_updated: i64 = conn
        .query_row(
            "SELECT updated_at FROM hub_sessions WHERE token = ?1 AND session = 's1'",
            [&tok1],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(sess_updated, t_flush);

    // Hold-cap coalescing: once a hold reaches HOLD_CAP_SECONDS (1800s from created_at) past
    // created_at + 630s, routine repeat touches within 30s must still coalesce.
    let t_cap = t0 + 700;
    store
        .touch_session(&tok1, &hook_call("s1", &["src/b.rs"], None), t_cap)
        .unwrap();
    for dt in 1..=10 {
        store
            .touch_session(&tok1, &hook_call("s1", &["src/b.rs"], None), t_cap + dt)
            .unwrap();
    }
    let sess_updated: i64 = conn
        .query_row(
            "SELECT updated_at FROM hub_sessions WHERE token = ?1 AND session = 's1'",
            [&tok1],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        sess_updated, t_cap,
        "routine heartbeats past created_at + 630s at hold cap must still coalesce"
    );

    // Work-held session: coalesced routine touch must preserve Touched.intent == Some(work_id)
    // while skipping redundant hub_sessions.updated_at writes.
    let started = store
        .work_start(
            &tok1,
            &work_start_req(
                "s1",
                WorkRole::Lead,
                None,
                "Perf task",
                &["src/perf.rs"],
                Some("feat/perf"),
            ),
            t_cap + 20,
        )
        .unwrap();
    let work_id = started.item.id.clone();
    let t_work = t_cap + 21;
    let first_work_touch = store
        .touch_session(&tok1, &hook_call("s1", &["src/perf.rs"], None), t_work)
        .unwrap();
    assert_eq!(first_work_touch.intent.as_ref().unwrap().id, work_id);
    let coalesced_work_touch = store
        .touch_session(&tok1, &hook_call("s1", &["src/perf.rs"], None), t_work + 5)
        .unwrap();
    assert_eq!(
        coalesced_work_touch.intent.as_ref().unwrap().id,
        work_id,
        "coalesced Work-held touch must preserve own Work intent"
    );
    let sess_updated: i64 = conn
        .query_row(
            "SELECT updated_at FROM hub_sessions WHERE token = ?1 AND session = 's1'",
            [&tok1],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(sess_updated, t_work);
}

#[test]
fn heartbeat_coalescing_and_minor_work_snapshots_on_postgres() {
    let Some(base) = std::env::var("AGENTSCM_TEST_DATABASE_URL")
        .ok()
        .filter(|u| !u.is_empty())
    else {
        eprintln!("skipping pg coalesce test: AGENTSCM_TEST_DATABASE_URL unset");
        return;
    };

    let mut random = [0_u8; 8];
    getrandom::fill(&mut random).unwrap();
    let db_name = format!(
        "hub_coal_{}",
        random
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    let mut parsed = reqwest::Url::parse(&base).unwrap();
    parsed.set_path(&format!("/{db_name}"));
    let db_url = parsed.to_string();

    postgres::Client::connect(&base, postgres::NoTls)
        .unwrap()
        .batch_execute(&format!("CREATE DATABASE {db_name}"))
        .unwrap();

    struct Cleanup(String, String);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if let Ok(mut c) = postgres::Client::connect(&self.0, postgres::NoTls) {
                let _ = c.batch_execute(&format!("DROP DATABASE {} WITH (FORCE)", self.1));
            }
        }
    }
    let _cleanup = Cleanup(base.clone(), db_name);

    let (store, tok1, tok2) = setup_store(&db_url);
    let t0 = store::unix_now();

    // Simulate 50 concurrent-style sessions issuing 20 routine hook touches each (1,000 touches)
    // within 20s: only the first touch per session writes (50 writes instead of 1,000 = 95% cut).
    for i in 0..50 {
        let s = format!("sim-{i}");
        store
            .touch_session(&tok1, &hook_call(&s, &["src/hot.rs"], Some("sim")), t0)
            .unwrap();
        for dt in 1..20 {
            store
                .touch_session(&tok1, &hook_call(&s, &["src/hot.rs"], None), t0 + dt)
                .unwrap();
        }
    }
    let mut client = postgres::Client::connect(&db_url, postgres::NoTls).unwrap();
    let still_at_t0: i64 = client
        .query_one(
            "SELECT COUNT(*) FROM hub_sessions WHERE token = $1 AND updated_at = $2",
            &[&tok1, &t0],
        )
        .unwrap()
        .get(0);
    assert_eq!(
        still_at_t0, 50,
        "all 950 routine repeat heartbeats must coalesce"
    );

    // Verify coalesced Work-held touch preserves own Work intent on Postgres too.
    let started = store
        .work_start(
            &tok1,
            &work_start_req(
                "sim-0",
                WorkRole::Lead,
                None,
                "PG perf",
                &["src/pg.rs"],
                Some("feat/pg"),
            ),
            t0 + 25,
        )
        .unwrap();
    let work_id = started.item.id.clone();
    let t_work = t0 + 26;
    let first_work = store
        .touch_session(&tok1, &hook_call("sim-0", &["src/pg.rs"], None), t_work)
        .unwrap();
    assert_eq!(first_work.intent.as_ref().unwrap().id, work_id);
    let coalesced_work = store
        .touch_session(&tok1, &hook_call("sim-0", &["src/pg.rs"], None), t_work + 5)
        .unwrap();
    assert_eq!(coalesced_work.intent.as_ref().unwrap().id, work_id);
    let updated_at: i64 = client
        .query_one(
            "SELECT updated_at FROM hub_sessions WHERE token = $1 AND session = 'sim-0'",
            &[&tok1],
        )
        .unwrap()
        .get(0);
    assert_eq!(updated_at, t_work);
    let _ = tok2;
}
