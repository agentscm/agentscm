//! Work participant share, rotated lead token carry, and retired lease schema invariants.
//! Every case runs on SQLite and, when configured, PostgreSQL.
use crate::hub_pg;

use std::sync::Arc;

use agentscm::hub::HubError;
use agentscm::hub::session::{SESSION_TTL_SECONDS, SessionCall};
use agentscm::hub::store::{self, ForgeIdentity, Store, mint_bound_agent_token, unix_now};
use agentscm::hub::work::{
    CLAIM_STALE_SECONDS, WorkConflictKind, WorkRole, WorkStart, WorkStartResult,
};
use agentscm::hub::work_lifecycle::MAX_OTHER_OWNER_PARTICIPANTS;
use hub_pg::PgSchema;
use postgres::NoTls;
use tempfile::TempDir;

const REPO: &str = "acme/widgets";
const REPOSITORY_ID: i64 = 101;
const TTL: i64 = 3 * 86_400;

struct Db {
    url: String,
    _pg: Option<PgSchema>,
    _dir: Option<TempDir>,
}

impl Db {
    fn sqlite() -> Self {
        let dir = TempDir::new().unwrap();
        Self {
            url: format!("sqlite://{}", dir.path().join("hub.sqlite").display()),
            _pg: None,
            _dir: Some(dir),
        }
    }

    fn postgres() -> Option<Self> {
        let pg = PgSchema::create()?;
        Some(Self {
            url: pg.url.clone(),
            _pg: Some(pg),
            _dir: None,
        })
    }

    fn open(&self) -> Arc<dyn Store> {
        store::open(&self.url).unwrap()
    }

    fn table_exists(&self, table: &str) -> bool {
        if self._pg.is_some() {
            let sql = format!(
                "SELECT EXISTS(SELECT 1 FROM information_schema.tables \
                 WHERE table_schema = current_schema() AND table_name = '{table}')"
            );
            postgres::Client::connect(&self.url, NoTls)
                .unwrap()
                .simple_query(&sql)
                .unwrap()
                .into_iter()
                .find_map(|m| match m {
                    postgres::SimpleQueryMessage::Row(row) => Some(row.get(0) == Some("t")),
                    _ => None,
                })
                .unwrap()
        } else {
            let path = self.url.strip_prefix("sqlite://").unwrap();
            let conn = rusqlite::Connection::open(path).unwrap();
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    [table],
                    |row| row.get(0),
                )
                .unwrap();
            count > 0
        }
    }

    fn column_exists(&self, table: &str, column: &str) -> bool {
        if self._pg.is_some() {
            let sql = format!(
                "SELECT EXISTS(SELECT 1 FROM information_schema.columns \
                 WHERE table_schema = current_schema() AND table_name = '{table}' \
                 AND column_name = '{column}')"
            );
            postgres::Client::connect(&self.url, NoTls)
                .unwrap()
                .simple_query(&sql)
                .unwrap()
                .into_iter()
                .find_map(|m| match m {
                    postgres::SimpleQueryMessage::Row(row) => Some(row.get(0) == Some("t")),
                    _ => None,
                })
                .unwrap()
        } else {
            let path = self.url.strip_prefix("sqlite://").unwrap();
            let conn = rusqlite::Connection::open(path).unwrap();
            let mut stmt = conn
                .prepare(&format!("PRAGMA table_info({table})"))
                .unwrap();
            let cols: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            cols.iter().any(|c| c == column)
        }
    }
}

struct Agent {
    token: String,
    owner: String,
}

fn agent(store: &dyn Store, user_id: i64) -> Agent {
    let owner = store
        .upsert_user(
            &ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id,
            },
            &format!("user{user_id}"),
        )
        .unwrap();
    another_token(store, &owner.id, user_id)
}

fn another_token(store: &dyn Store, owner: &str, n: i64) -> Agent {
    let (token, _, _) = mint_bound_agent_token(
        store,
        owner,
        &format!("agent{n}"),
        REPO,
        REPOSITORY_ID,
        TTL,
        false,
    )
    .unwrap();
    Agent {
        token,
        owner: owner.to_owned(),
    }
}

fn start(key: &str, session: &str, scope: &str) -> WorkStart {
    WorkStart {
        issue_choice: None,
        work_id: None,
        source: None,
        request_key: Some(key.into()),
        title: format!("Work {key}"),
        description: None,
        session: session.into(),
        role: WorkRole::Lead,
        scope: vec![scope.into()],
        branch: Some(format!("feat/{key}")),
        worktree: None,
        checkout_id: None,
        next_action: None,
        depends_on: Vec::new(),
        related_work: Vec::new(),
        takeover_generation: None,
        preflight: None,
    }
}

fn joined(work_id: &str, session: &str, role: WorkRole) -> WorkStart {
    WorkStart {
        work_id: Some(work_id.into()),
        request_key: None,
        role,
        scope: Vec::new(),
        ..start("join", session, "src/**")
    }
}

fn takeover(work_id: &str, session: &str, generation: i64) -> WorkStart {
    WorkStart {
        work_id: Some(work_id.into()),
        request_key: None,
        takeover_generation: Some(generation),
        ..start("take", session, "src/**")
    }
}

fn admitted(store: &dyn Store, who: &Agent, start: &WorkStart, now: i64) -> WorkStartResult {
    let result = store.work_start(&who.token, start, now).unwrap();
    assert!(result.conflict.is_none(), "{result:?}");
    result
}

fn retired_lease_tables_and_columns_are_dropped(db: &Db) {
    let _store = db.open();
    assert!(!db.table_exists("hub_lease_clock"));
    for col in [
        "reservation_renewed_at",
        "reservation_expires_at",
        "reservation_grace_at",
    ] {
        assert!(
            !db.column_exists("hub_work_items", col),
            "hub_work_items.{col} should be dropped"
        );
    }
    assert!(
        db.column_exists("hub_work_items", "reservation_basis"),
        "hub_work_items.reservation_basis stays"
    );
    for col in ["tool_activity_at", "open_calls", "open_call_at"] {
        assert!(
            !db.column_exists("hub_sessions", col),
            "hub_sessions.{col} should be dropped"
        );
    }
}

fn takeovers_by_other_owners_respect_their_share(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let now = unix_now();
    let held = admitted(&*store, &alice, &start("a", "s-a", "src/**"), now).item;
    for n in 0..MAX_OTHER_OWNER_PARTICIPANTS {
        let other = agent(&*store, 100 + n as i64);
        assert!(
            store
                .work_start(
                    &other.token,
                    &joined(&held.id, &format!("s-{n}"), WorkRole::Reviewer),
                    now + 1,
                )
                .unwrap()
                .joined
        );
    }
    let after = now + CLAIM_STALE_SECONDS + 1;
    let taker = agent(&*store, 999);
    assert!(matches!(
        store.work_start(&taker.token, &takeover(&held.id, "s-take", held.generation), after),
        Err(HubError::Invalid(message)) if message.contains("participants from other owners")
    ));
    use agentscm::hub::work_transition::{
        WorkTransitionActor, WorkTransitionKind, WorkTransitionRequest,
    };
    let reopen = WorkTransitionRequest {
        work_id: held.id.clone(),
        operation_id: "reopen-other-owner".into(),
        generation: held.generation,
        expected_updated_seq: held.updated_seq,
        session: Some("s-take".into()),
        transition: WorkTransitionKind::Reopen,
        reason: "synthetic reason".into(),
        superseded_by: None,
        participants: Vec::new(),
        paths: Vec::new(),
    };
    assert!(matches!(
        store.work_transition(
            &WorkTransitionActor::Agent {
                token: &taker.token
            },
            &reopen,
            after
        ),
        Err(HubError::Unauthorized)
    ));
}

fn other_owners_fill_at_most_their_share_of_participants(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let now = unix_now();
    let held = admitted(&*store, &alice, &start("a", "s-a", "src/**"), now).item;
    for n in 0..MAX_OTHER_OWNER_PARTICIPANTS {
        let other = agent(&*store, 100 + n as i64);
        let joined_now = store
            .work_start(
                &other.token,
                &joined(&held.id, &format!("s-{n}"), WorkRole::Reviewer),
                now + 1,
            )
            .unwrap();
        assert!(joined_now.joined);
    }
    let one_more = agent(&*store, 999);
    assert!(matches!(
        store.work_start(
            &one_more.token,
            &joined(&held.id, "s-more", WorkRole::Helper),
            now + 2,
        ),
        Err(HubError::Invalid(message)) if message.contains("participants from other owners")
    ));
    let own = another_token(&*store, &alice.owner, 11);
    assert!(
        store
            .work_start(
                &own.token,
                &joined(&held.id, "s-own", WorkRole::Helper),
                now + 3
            )
            .unwrap()
            .joined
    );
}

fn a_renewed_token_keeps_its_lead_from_sibling_sessions(db: &Db) {
    let store = db.open();
    let (alice, bob) = (agent(&*store, 1), agent(&*store, 2));
    let now = unix_now();
    let held = admitted(&*store, &alice, &start("a", "s-a", "src/**"), now).item;
    let call = SessionCall {
        session: Some("s-a".into()),
        via: "hook:claude".into(),
        task: None,
        paths: Vec::new(),
        deny: false,
        report: false,
    };
    store
        .session_activity(&alice.token, &call, now + 10)
        .unwrap();
    // Token renewal: a new token, the old one revoked, and the lead session carries its credential.
    let rotated = another_token(&*store, &alice.owner, 11);
    assert!(store.revoke_agent_token(&alice.token).unwrap());
    store
        .session_activity(&rotated.token, &call, now + 20)
        .unwrap();
    // While the claim is active under the carried token, sibling sessions and other owners cannot take over.
    for (who, session) in [(&rotated, "s-sibling"), (&bob, "s-b")] {
        let refused = store
            .work_start(
                &who.token,
                &takeover(&held.id, session, held.generation),
                now + 60,
            )
            .unwrap();
        assert!(!refused.took_over, "{refused:?}");
        assert_eq!(
            refused.conflict.map(|conflict| conflict.kind),
            Some(WorkConflictKind::ClaimHeld)
        );
    }
    // Once the lead has stopped calling, another session can explicitly take it over.
    let after = now + 20 + SESSION_TTL_SECONDS + 1;
    let taken = store
        .work_start(
            &rotated.token,
            &takeover(&held.id, "s-sibling", held.generation),
            after,
        )
        .unwrap();
    assert!(taken.took_over, "{taken:?}");
}

macro_rules! conformance {
    ($($case:ident),* $(,)?) => {
        mod on_sqlite {
            $(#[test] fn $case() { super::$case(&super::Db::sqlite()); })*
        }
        mod on_postgres {
            $(#[test] fn $case() {
                if let Some(db) = super::Db::postgres() { super::$case(&db); }
            })*
        }
    };
}

conformance!(
    retired_lease_tables_and_columns_are_dropped,
    takeovers_by_other_owners_respect_their_share,
    other_owners_fill_at_most_their_share_of_participants,
    a_renewed_token_keeps_its_lead_from_sibling_sessions,
);
