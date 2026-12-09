//! Durable work coordination store conformance. Every case runs on SQLite and,
//! when configured, PostgreSQL.
use crate::hub_pg;
use agentscm::hub::capacity::CapacityLimit;

use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::Duration;

use agentscm::hub::HubError;
use agentscm::hub::User;
use agentscm::hub::catchup::{CatchupPreviewQuery, CatchupQuery};
use agentscm::hub::coordination::{
    CoordinationAck, CoordinationReply, CoordinationResponseKind, CoordinationStatus,
    CoordinationWithdraw,
};
use agentscm::hub::store::{
    self, ForgeIdentity, Store, mint_agent_token, mint_bound_agent_token, unix_now,
};
use agentscm::hub::work::{
    BriefingAck, BriefingQuery, CLAIM_STALE_SECONDS, CheckpointKind, ClaimStatus, ForgeWorkRef,
    SourceRef, WORK_DELIVERY_RESERVATION_BYTES, WORK_PAYLOAD_CAPACITY_BYTES, WorkCheckpoint,
    WorkConflictKind, WorkOverviewQuery, WorkRepositoryScope, WorkRole, WorkStart, WorkState,
};
use agentscm::hub::work_lifecycle::LEASE_SECONDS as LEASE;
use agentscm::hub::work_links::{
    WorkPrHeadStatus, WorkPrLinkQuery, WorkPrLinkTarget, WorkPrLinkUpdate, WorkPrSnapshotStatus,
};
use agentscm::hub::work_reconciliation::{
    DeclaredPrLink, WorkDeclarations, WorkDeclarationsUpdate,
};
use agentscm::hub::work_transition::{
    OperationalSelect, OutcomeProvenance, ReservationBasis, TerminalOutcome, WorkLifecycleReader,
    WorkTransitionActor, WorkTransitionKind, WorkTransitionRequest,
};
use hub_pg::PgSchema;
use postgres::NoTls;
use tempfile::TempDir;

const REPO: &str = "acme/widgets";
const REPOSITORY_ID: i64 = 101;
const TTL: i64 = 3600;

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

    fn assert_event_delete_boundary(&self) {
        const GUARDED: &[&str] = &[
            "reservation_lapsed",
            "session_started",
            "intent_created",
            "workflow_started",
            "work_checkpoint_extra",
        ];
        const COMPACTABLE: &[&str] = &[
            "work_started",
            "work_joined",
            "work_takeover",
            "work_checkpoint",
            "work_pr_link",
            "work_issue_link",
            "work_transition",
            "work_lead_credential",
            "coordination_target_released",
        ];
        if self._pg.is_some() {
            let mut client = postgres::Client::connect(&self.url, NoTls).unwrap();
            for (index, kind) in GUARDED.iter().chain(COMPACTABLE).enumerate() {
                let id = format!("event-guard-{index}");
                client
                    .execute(
                        "INSERT INTO hub_events (id, at, kind, subject, data)
                         VALUES ($1, 1, $2, 'event-guard', '{}')",
                        &[&id, kind],
                    )
                    .unwrap();
            }
            assert!(
                client
                    .execute("UPDATE hub_events SET data = '{}'", &[])
                    .is_err()
            );
            for kind in GUARDED {
                assert!(
                    client
                        .execute("DELETE FROM hub_events WHERE kind = $1", &[kind])
                        .is_err()
                );
            }
            for kind in COMPACTABLE {
                assert_eq!(
                    client
                        .execute("DELETE FROM hub_events WHERE kind = $1", &[kind])
                        .unwrap(),
                    1
                );
            }
        } else {
            let path = self.url.strip_prefix("sqlite://").unwrap();
            let conn = rusqlite::Connection::open(path).unwrap();
            for (index, kind) in GUARDED.iter().chain(COMPACTABLE).enumerate() {
                conn.execute(
                    "INSERT INTO hub_events (id, at, kind, subject, data)
                     VALUES (?1, 1, ?2, 'event-guard', '{}')",
                    rusqlite::params![format!("event-guard-{index}"), kind],
                )
                .unwrap();
            }
            assert!(
                conn.execute("UPDATE hub_events SET data = '{}'", [])
                    .is_err()
            );
            for kind in GUARDED {
                assert!(
                    conn.execute("DELETE FROM hub_events WHERE kind = ?1", [*kind])
                        .is_err()
                );
            }
            for kind in COMPACTABLE {
                assert_eq!(
                    conn.execute("DELETE FROM hub_events WHERE kind = ?1", [*kind])
                        .unwrap(),
                    1
                );
            }
        }
    }

    fn set_work_usage(&self, charged_bytes: i64) {
        if self._pg.is_some() {
            let mut client = postgres::Client::connect(&self.url, NoTls).unwrap();
            client
                .execute(
                    "INSERT INTO hub_work_usage
                        (provider, host, repository, repository_id, charged_bytes, updated_at)
                     VALUES ('github', 'github.com', $1, $2, $3, 1)",
                    &[&REPO, &REPOSITORY_ID, &charged_bytes],
                )
                .unwrap();
        } else {
            let path = self.url.strip_prefix("sqlite://").unwrap();
            let conn = rusqlite::Connection::open(path).unwrap();
            conn.execute(
                "INSERT INTO hub_work_usage
                    (provider, host, repository, repository_id, charged_bytes, updated_at)
                 VALUES ('github', 'github.com', ?1, ?2, ?3, 1)",
                rusqlite::params![REPO, REPOSITORY_ID, charged_bytes],
            )
            .unwrap();
        }
    }

    fn work_usage_and_aggregate(&self) -> (i64, i64) {
        let union = "SELECT octet_length(snapshot)::bigint + 256 AS bytes FROM hub_work_items
                       WHERE provider = 'github' AND host = 'github.com' AND repository = $1
                         AND repository_id IS NOT DISTINCT FROM $2
                     UNION ALL
                     SELECT octet_length(v.snapshot)::bigint + 256 FROM hub_work_versions v
                       JOIN hub_work_items w ON w.id = v.work
                       WHERE w.provider = 'github' AND w.host = 'github.com'
                         AND w.repository = $1 AND w.repository_id IS NOT DISTINCT FROM $2
                     UNION ALL
                     SELECT octet_length(d.snapshot)::bigint + 256 FROM hub_work_declarations d
                       JOIN hub_work_items w ON w.id = d.work
                       WHERE w.provider = 'github' AND w.host = 'github.com'
                         AND w.repository = $1 AND w.repository_id IS NOT DISTINCT FROM $2
                     UNION ALL
                     SELECT octet_length(d.snapshot)::bigint + 256 FROM hub_work_reconciliation_state d
                       JOIN hub_work_items w ON w.id = d.work
                       WHERE w.provider = 'github' AND w.host = 'github.com'
                         AND w.repository = $1 AND w.repository_id IS NOT DISTINCT FROM $2
                     UNION ALL
                     SELECT octet_length(l.snapshot)::bigint + 256 FROM hub_work_pr_links l
                       JOIN hub_work_items w ON w.id = l.work
                       WHERE w.provider = 'github' AND w.host = 'github.com'
                         AND w.repository = $1 AND w.repository_id IS NOT DISTINCT FROM $2
                     UNION ALL
                     SELECT octet_length(o.request)::bigint + 256 FROM hub_work_checkpoint_ops o
                       JOIN hub_work_items w ON w.id = o.work
                       WHERE w.provider = 'github' AND w.host = 'github.com'
                         AND w.repository = $1 AND w.repository_id IS NOT DISTINCT FROM $2
                     UNION ALL
                     SELECT CASE WHEN NOT acknowledged THEN 4194304::bigint
                                 ELSE octet_length(page)::bigint + 256 END
                       FROM hub_work_deliveries
                       WHERE provider = 'github' AND host = 'github.com' AND repository = $1
                         AND repository_id IS NOT DISTINCT FROM $2
                     UNION ALL
                     SELECT octet_length(e.data)::bigint + octet_length(e.kind)::bigint
                            + octet_length(e.subject)::bigint + 256
                       FROM hub_events e JOIN hub_work_items w ON w.id = e.subject
                       WHERE w.provider = 'github' AND w.host = 'github.com'
                         AND w.repository = $1 AND w.repository_id IS NOT DISTINCT FROM $2
                         AND e.kind IN
                            ('work_started', 'work_joined', 'work_takeover', 'work_checkpoint', 'work_pr_link', 'work_issue_link',
                             'work_transition', 'work_lead_credential')";
        if self._pg.is_some() {
            let mut client = postgres::Client::connect(&self.url, NoTls).unwrap();
            let used: i64 = client
                .query_one(
                    "SELECT charged_bytes FROM hub_work_usage
                     WHERE provider = 'github' AND host = 'github.com' AND repository = $1
                       AND repository_id IS NOT DISTINCT FROM $2",
                    &[&REPO, &REPOSITORY_ID],
                )
                .unwrap()
                .get(0);
            let aggregate: i64 = client
                .query_one(
                    &format!("SELECT COALESCE(SUM(bytes), 0)::bigint FROM ({union}) payloads"),
                    &[&REPO, &REPOSITORY_ID],
                )
                .unwrap()
                .get(0);
            (used, aggregate)
        } else {
            let path = self.url.strip_prefix("sqlite://").unwrap();
            let conn = rusqlite::Connection::open(path).unwrap();
            let used: i64 = conn
                .query_row(
                    "SELECT charged_bytes FROM hub_work_usage
                     WHERE provider = 'github' AND host = 'github.com' AND repository = ?1
                       AND repository_id IS ?2",
                    rusqlite::params![REPO, REPOSITORY_ID],
                    |row| row.get(0),
                )
                .unwrap();
            let aggregate: i64 = conn
                .query_row(
                    "SELECT COALESCE(SUM(bytes), 0) FROM (
                         SELECT length(CAST(snapshot AS BLOB)) + 256 AS bytes FROM hub_work_items
                          WHERE provider = 'github' AND host = 'github.com' AND repository = ?1
                            AND repository_id IS ?2
                         UNION ALL SELECT length(CAST(v.snapshot AS BLOB)) + 256
                          FROM hub_work_versions v JOIN hub_work_items w ON w.id = v.work
                          WHERE w.provider = 'github' AND w.host = 'github.com'
                            AND w.repository = ?1 AND w.repository_id IS ?2
                         UNION ALL SELECT length(CAST(d.snapshot AS BLOB)) + 256
                          FROM hub_work_declarations d JOIN hub_work_items w ON w.id = d.work
                          WHERE w.provider = 'github' AND w.host = 'github.com'
                            AND w.repository = ?1 AND w.repository_id IS ?2
                         UNION ALL SELECT length(CAST(d.snapshot AS BLOB)) + 256
                          FROM hub_work_reconciliation_state d JOIN hub_work_items w ON w.id = d.work
                          WHERE w.provider = 'github' AND w.host = 'github.com'
                            AND w.repository = ?1 AND w.repository_id IS ?2
                         UNION ALL SELECT length(CAST(l.snapshot AS BLOB)) + 256
                          FROM hub_work_pr_links l JOIN hub_work_items w ON w.id = l.work
                          WHERE w.provider = 'github' AND w.host = 'github.com'
                            AND w.repository = ?1 AND w.repository_id IS ?2
                         UNION ALL SELECT length(CAST(o.request AS BLOB)) + 256
                          FROM hub_work_checkpoint_ops o JOIN hub_work_items w ON w.id = o.work
                          WHERE w.provider = 'github' AND w.host = 'github.com'
                            AND w.repository = ?1 AND w.repository_id IS ?2
                         UNION ALL SELECT CASE WHEN acknowledged = 0 THEN 4194304
                            ELSE length(CAST(page AS BLOB)) + 256 END FROM hub_work_deliveries
                          WHERE provider = 'github' AND host = 'github.com' AND repository = ?1
                            AND repository_id IS ?2
                         UNION ALL SELECT length(CAST(e.data AS BLOB))
                            + length(CAST(e.kind AS BLOB)) + length(CAST(e.subject AS BLOB)) + 256
                          FROM hub_events e JOIN hub_work_items w ON w.id = e.subject
                          WHERE w.provider = 'github' AND w.host = 'github.com'
                            AND w.repository = ?1 AND w.repository_id IS ?2
                            AND e.kind IN ('work_started', 'work_joined', 'work_takeover',
                                           'work_checkpoint', 'work_pr_link', 'work_issue_link', 'work_transition',
                                           'work_lead_credential')
                     )",
                    rusqlite::params![REPO, REPOSITORY_ID],
                    |row| row.get(0),
                )
                .unwrap();
            (used, aggregate)
        }
    }

    /// Runs raw SQL, to build or inspect a database state the Store cannot reach.
    fn sql(&self, sql: &str) {
        if self._pg.is_some() {
            postgres::Client::connect(&self.url, NoTls)
                .unwrap()
                .batch_execute(sql)
                .unwrap();
        } else {
            let path = self.url.strip_prefix("sqlite://").unwrap();
            rusqlite::Connection::open(path)
                .unwrap()
                .execute_batch(sql)
                .unwrap();
        }
    }

    /// The stored `(terminal_outcome, reservation_basis)` of one Work item.
    fn reservation(&self, id: &str) -> (Option<String>, Option<String>) {
        let sql = "SELECT terminal_outcome, reservation_basis FROM hub_work_items WHERE id = ";
        if self._pg.is_some() {
            let row = postgres::Client::connect(&self.url, NoTls)
                .unwrap()
                .query_one(&format!("{sql}$1"), &[&id])
                .unwrap();
            (row.get(0), row.get(1))
        } else {
            let path = self.url.strip_prefix("sqlite://").unwrap();
            rusqlite::Connection::open(path)
                .unwrap()
                .query_row(&format!("{sql}?1"), [id], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .unwrap()
        }
    }

    /// Runs a query and returns every column as text, with NULL as the empty string.
    fn rows(&self, sql: &str) -> Vec<Vec<String>> {
        if self._pg.is_some() {
            postgres::Client::connect(&self.url, NoTls)
                .unwrap()
                .simple_query(sql)
                .unwrap()
                .into_iter()
                .filter_map(|message| match message {
                    postgres::SimpleQueryMessage::Row(row) => Some(
                        (0..row.len())
                            .map(|index| row.get(index).unwrap_or("").to_owned())
                            .collect(),
                    ),
                    _ => None,
                })
                .collect()
        } else {
            let path = self.url.strip_prefix("sqlite://").unwrap();
            let conn = rusqlite::Connection::open(path).unwrap();
            let mut statement = conn.prepare(sql).unwrap();
            let columns = statement.column_count();
            statement
                .query_map([], |row| {
                    (0..columns)
                        .map(|index| {
                            Ok(match row.get::<_, rusqlite::types::Value>(index)? {
                                rusqlite::types::Value::Null => String::new(),
                                rusqlite::types::Value::Integer(value) => value.to_string(),
                                rusqlite::types::Value::Text(value) => value,
                                other => format!("{other:?}"),
                            })
                        })
                        .collect()
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        }
    }

    fn delivery_count(&self) -> i64 {
        if self._pg.is_some() {
            postgres::Client::connect(&self.url, NoTls)
                .unwrap()
                .query_one(
                    "SELECT COUNT(*) FROM hub_work_deliveries WHERE repository = $1
                       AND repository_id = $2",
                    &[&REPO, &REPOSITORY_ID],
                )
                .unwrap()
                .get(0)
        } else {
            let path = self.url.strip_prefix("sqlite://").unwrap();
            rusqlite::Connection::open(path)
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM hub_work_deliveries WHERE repository = ?1
                       AND repository_id = ?2",
                    rusqlite::params![REPO, REPOSITORY_ID],
                    |row| row.get(0),
                )
                .unwrap()
        }
    }
}

#[derive(Clone)]
struct Agent {
    token: String,
    owner: String,
    expires_at: i64,
}

struct AgentSpec<'a> {
    provider: &'a str,
    host: &'a str,
    user_id: i64,
    repository: &'a str,
    repository_id: Option<i64>,
    read_only: bool,
    ttl: i64,
}

fn agent_with(store: &dyn Store, spec: AgentSpec<'_>) -> Agent {
    let owner = store
        .upsert_user(
            &ForgeIdentity {
                provider: spec.provider.into(),
                host: spec.host.into(),
                user_id: spec.user_id,
            },
            &format!("user{}", spec.user_id),
        )
        .unwrap();
    let (token, expires_at) = if let Some(repository_id) = spec.repository_id {
        let (token, _, expires_at) = mint_bound_agent_token(
            store,
            &owner.id,
            &format!("agent{}", spec.user_id),
            spec.repository,
            repository_id,
            spec.ttl,
            spec.read_only,
        )
        .unwrap();
        (token, expires_at)
    } else {
        assert!(!spec.read_only);
        let (token, _) = mint_agent_token(
            store,
            &owner.id,
            &format!("agent{}", spec.user_id),
            spec.repository,
            spec.ttl,
        )
        .unwrap();
        (token, unix_now() + spec.ttl)
    };
    Agent {
        token,
        owner: owner.id,
        expires_at,
    }
}

fn agent(store: &dyn Store, user_id: i64) -> Agent {
    agent_with(
        store,
        AgentSpec {
            provider: "github",
            host: "github.com",
            user_id,
            repository: REPO,
            repository_id: Some(REPOSITORY_ID),
            read_only: false,
            ttl: TTL,
        },
    )
}

fn another_token(store: &dyn Store, owner: &Agent, agent: &str) -> Agent {
    let (token, _, expires_at) =
        mint_bound_agent_token(store, &owner.owner, agent, REPO, REPOSITORY_ID, TTL, false)
            .unwrap();
    Agent {
        token,
        owner: owner.owner.clone(),
        expires_at,
    }
}

fn start_with(
    request_key: Option<&str>,
    title: &str,
    session: &str,
    work_id: Option<&str>,
    role: WorkRole,
) -> WorkStart {
    WorkStart {
        issue_choice: None,
        work_id: work_id.map(str::to_owned),
        source: None,
        request_key: request_key.map(str::to_owned),
        title: title.into(),
        description: None,
        session: session.into(),
        role,
        scope: vec!["src/**".into()],
        branch: Some("feature/work".into()),
        worktree: Some("worktree-a".into()),
        checkout_id: None,
        next_action: Some("continue".into()),
        depends_on: vec![],
        related_work: vec![],
        takeover_generation: None,
        preflight: None,
    }
}

fn native_start(key: &str, title: &str, session: &str) -> WorkStart {
    start_with(Some(key), title, session, None, WorkRole::Lead)
}

fn automatic_start(title: &str, session: &str) -> WorkStart {
    start_with(None, title, session, None, WorkRole::Lead)
}

fn forge_start(issue: &str, session: &str) -> WorkStart {
    let mut start = start_with(None, "forge work", session, None, WorkRole::Lead);
    start.source = Some(ForgeWorkRef {
        provider: "github".into(),
        host: "github.com".into(),
        repository: REPO.into(),
        issue: issue.into(),
    });
    start
}

fn forge_start_for(provider: &str, host: &str, issue: &str, session: &str) -> WorkStart {
    let mut start = forge_start(issue, session);
    let source = start.source.as_mut().unwrap();
    source.provider = provider.into();
    source.host = host.into();
    start
}

fn join(work_id: &str, session: &str, role: WorkRole) -> WorkStart {
    start_with(None, "join", session, Some(work_id), role)
}

fn takeover(work_id: &str, session: &str, generation: Option<i64>) -> WorkStart {
    let mut start = start_with(None, "take over", session, Some(work_id), WorkRole::Lead);
    start.takeover_generation = generation;
    start
}

fn checkpoint(
    work_id: &str,
    operation_id: &str,
    generation: i64,
    session: &str,
    kind: CheckpointKind,
    summary: &str,
) -> WorkCheckpoint {
    WorkCheckpoint {
        work_id: work_id.into(),
        operation_id: operation_id.into(),
        generation,
        session: session.into(),
        expected_updated_seq: None,
        kind,
        summary: summary.into(),
        next_action: Some("next".into()),
        scope: None,
        branch: None,
        branches: None,
        worktree: None,
        checkout_id: None,
        resolve_blocker: false,
        source_refs: vec![],
        depends_on: vec![],
        related_work: vec![],
        finished_paths: None,
    }
}

fn work_event_count(store: &dyn Store, kind: &str) -> usize {
    store
        .events_after(0, 1000)
        .unwrap()
        .iter()
        .filter(|event| event.kind == kind)
        .count()
}

fn assert_input_field<T>(result: Result<T, HubError>, field: &str) {
    match result {
        Err(HubError::Input(problems)) => {
            assert_eq!(
                problems.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
                [field]
            );
        }
        _ => panic!("expected input problem naming {field:?}"),
    }
}

fn assert_invalid<T>(result: Result<T, HubError>, message: &str) {
    match result {
        Err(HubError::Invalid(actual)) => assert_eq!(actual, message),
        Err(HubError::Rejected(rejection)) => assert_eq!(rejection.message(), message),
        _ => panic!("expected invalid {message:?}"),
    }
}

fn concurrent_forge_start_has_one_work_and_one_lead(db: &Db) {
    let setup = db.open();
    let alice = agent(&*setup, 1);
    let bob = agent(&*setup, 2);
    drop(setup);

    let stores = [db.open(), db.open()];
    let barrier = Arc::new(Barrier::new(2));
    let handles = [alice, bob]
        .into_iter()
        .zip(stores)
        .map(|(who, store)| {
            let barrier = barrier.clone();
            thread::spawn(move || {
                barrier.wait();
                store.work_start(
                    &who.token,
                    &forge_start("42", &format!("session-{}", who.owner)),
                    unix_now(),
                )
            })
        })
        .collect::<Vec<_>>();
    let results = handles
        .into_iter()
        .map(|handle| handle.join().unwrap().unwrap())
        .collect::<Vec<_>>();

    assert_eq!(results[0].item.id, results[1].item.id);
    assert_eq!(results.iter().filter(|result| result.created).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|result| result.conflict.is_some())
            .count(),
        1
    );
    let item = results.iter().find(|result| result.created).unwrap();
    assert_eq!(
        item.item
            .participants
            .iter()
            .filter(|participant| participant.role == WorkRole::Lead)
            .count(),
        1
    );
    assert_eq!(work_event_count(&*db.open(), "work_started"), 1);
}

fn checkout_id(byte: char) -> String {
    format!("checkout_{}", byte.to_string().repeat(64))
}

fn checkout_occupied(error: &agentscm::hub::HubError) {
    assert_eq!(
        agentscm::hub::error_envelope::from_hub_error(error).code,
        "work_checkout_occupied"
    );
}

fn legacy_work_binds_checkout_at_explicit_scope_checkpoint(db: &Db) {
    let store = db.open();
    let lead = agent(&*store, 1);
    let now = unix_now();
    let mut request = native_start("legacy", "legacy", "legacy");
    let item = store.work_start(&lead.token, &request, now).unwrap().item;
    assert!(item.checkout_id.is_none());
    request.checkout_id = Some(checkout_id('c'));
    let retry = store
        .work_start(&lead.token, &request, now + 1)
        .unwrap_err();
    assert!(retry.to_string().contains("checkpoint its current scope"));
    let mut bind = checkpoint(
        &item.id,
        "bind",
        item.generation,
        "legacy",
        CheckpointKind::Decision,
        "bind legacy checkout",
    );
    bind.next_action.clone_from(&item.next_action);
    // Requests use the declared folder glob. The stored key normalizes it to a trailing slash.
    bind.scope = Some(request.scope.clone());
    bind.expected_updated_seq = Some(item.updated_seq);
    bind.checkout_id.clone_from(&request.checkout_id);
    let bound = store
        .work_checkpoint(&lead.token, &bind, now + 2)
        .unwrap()
        .item;
    assert!(
        store
            .work_checkpoint(&lead.token, &bind, now + 3)
            .unwrap()
            .receipt
            .replayed
    );
    let mut wrong_root = bind.clone();
    wrong_root.checkout_id = Some(checkout_id('e'));
    assert!(
        store
            .work_checkpoint(&lead.token, &wrong_root, now + 3)
            .is_err()
    );
    assert_eq!(bound.checkout_id, request.checkout_id);
    assert!(
        store
            .work_start(&lead.token, &request, now + 3)
            .unwrap()
            .conflict
            .is_none()
    );
    for wrong in [None, Some(checkout_id('d'))] {
        request.checkout_id = wrong;
        let error = store
            .work_start(&lead.token, &request, now + 4)
            .unwrap_err();
        assert!(error.to_string().contains("assigned Git checkout"));
    }
}

fn concurrent_disjoint_writers_reserve_one_checkout(db: &Db) {
    let setup = db.open();
    let first = agent(&*setup, 1);
    let second = agent(&*setup, 2);
    let barrier = Arc::new(Barrier::new(2));
    let now = unix_now();
    let mut handles = vec![];
    for (agent, path) in [(first, "first.rs"), (second, "second.rs")] {
        let store = db.open();
        let mut request = native_start(path, path, path);
        request.checkout_id = Some(checkout_id('a'));
        request.scope = vec![path.into()];
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || {
            barrier.wait();
            let result = store.work_start(&agent.token, &request, now);
            (agent, request, result)
        }));
    }
    let mut writers = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .collect::<Vec<_>>();
    writers.sort_by_key(|(_, _, result)| result.is_err());
    let (waiting, mut next, refused) = writers.pop().unwrap();
    checkout_occupied(&refused.unwrap_err());
    let (holder, initial, admitted) = writers.pop().unwrap();
    let admitted = admitted.unwrap();
    assert!(admitted.created);
    assert_eq!(admitted.item.checkout_id, initial.checkout_id);
    checkout_occupied(
        &setup
            .work_scope_check_in_checkout(
                &waiting.token,
                &next.session,
                &next.scope,
                next.checkout_id.as_deref(),
                now,
            )
            .unwrap_err(),
    );
    assert!(
        setup
            .work_start(&holder.token, &initial, now + 1)
            .unwrap()
            .conflict
            .is_none()
    );
    next.checkout_id = Some(checkout_id('b'));
    next.scope.clone_from(&initial.scope);
    assert_live_overlap(&*setup, &waiting.token, &next, now + 1);
    next.scope = vec![next.title.clone()];
    let assigned = setup.work_start(&waiting.token, &next, now + 2).unwrap();
    assert!(assigned.created);
    assert_eq!(assigned.item.checkout_id, next.checkout_id);
    let mut helper = join(&admitted.item.id, "same-checkout-helper", WorkRole::Helper);
    helper.scope = initial.scope;
    helper.checkout_id = initial.checkout_id;
    assert!(
        setup
            .work_start(&holder.token, &helper, now + 3)
            .unwrap()
            .joined
    );
}

fn checkout_reservation_follows_write_scope_and_lease(db: &Db) {
    let store = db.open();
    let a = agent(&*store, 1);
    let b = agent(&*store, 2);
    let now = unix_now();
    let mut original = native_start("original", "original", "one");
    original.checkout_id = Some(checkout_id('c'));
    original.scope = vec!["original.rs".into()];
    let first = store.work_start(&a.token, &original, now).unwrap().item;
    let mut planned = native_start("planned", "planned", "two");
    planned.checkout_id.clone_from(&original.checkout_id);
    planned.scope.clear();
    let second = store.work_start(&b.token, &planned, now + 1).unwrap().item;
    let mut expand = checkpoint(
        &second.id,
        "expand",
        second.generation,
        "two",
        CheckpointKind::Decision,
        "begin writing",
    );
    expand.expected_updated_seq = Some(second.updated_seq);
    expand.scope = Some(vec!["different.rs".into()]);
    expand.checkout_id.clone_from(&original.checkout_id);
    checkout_occupied(
        &store
            .work_checkpoint(&b.token, &expand, now + 2)
            .unwrap_err(),
    );
    tick(&*store, now, now + LEASE / 2);
    let refreshed = lead_checkpoint(
        &*store,
        &b,
        &second,
        "keep",
        "two",
        CheckpointKind::Progress,
        now + LEASE / 2,
    );
    expand.expected_updated_seq = Some(refreshed.item.updated_seq);
    tick(&*store, now + LEASE / 2, now + LEASE + 1);
    let expanded = store
        .work_checkpoint(&b.token, &expand, now + LEASE + 2)
        .unwrap();
    assert_eq!(
        expanded
            .reclaimed
            .iter()
            .map(|r| &r.work_id)
            .collect::<Vec<_>>(),
        vec![&first.id]
    );
    // A successful fresh start after an intervening lapse cannot revive the old writer.
    checkout_occupied(
        &store
            .work_scope_check_in_checkout(
                &a.token,
                "one",
                &original.scope,
                original.checkout_id.as_deref(),
                now + LEASE + 3,
            )
            .unwrap_err(),
    );
    lead_checkpoint(
        &*store,
        &b,
        &expanded.item,
        "release",
        "two",
        CheckpointKind::Finish,
        now + LEASE + 4,
    );
    let mut third = native_start("new", "new", "three");
    third.checkout_id = original.checkout_id;
    assert!(
        store
            .work_start(&a.token, &third, now + LEASE + 5)
            .unwrap()
            .created
    );
}

fn native_and_automatic_starts_have_explicit_retry_rules(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let now = unix_now();

    let explicit = native_start("request-1", "explicit", "explicit-session");
    let first = store.work_start(&alice.token, &explicit, now).unwrap();
    assert!(first.created);
    let retry = store.work_start(&alice.token, &explicit, now + 1).unwrap();
    assert_eq!(retry.item.id, first.item.id);
    assert!(!retry.created && retry.conflict.is_none());
    let changed = store
        .work_start(
            &alice.token,
            &native_start("request-1", "changed", "explicit-session"),
            now + 2,
        )
        .unwrap();
    assert_eq!(
        changed.conflict.unwrap().kind,
        WorkConflictKind::MetadataChanged
    );

    let mut automatic = automatic_start("automatic", "auto-session");
    automatic.scope = vec!["automatic/**".into()];
    let auto_first = store
        .work_start_auto(&alice.token, &automatic, now + 3)
        .unwrap();
    let auto_retry = store
        .work_start_auto(&alice.token, &automatic, now + 4)
        .unwrap();
    assert_eq!(auto_retry.item.id, auto_first.item.id);
    assert!(!auto_retry.created && auto_retry.conflict.is_none());
    let auto_changed = store
        .work_start_auto(
            &alice.token,
            &{
                let mut changed = automatic_start("different", "auto-session");
                changed.scope = vec!["automatic/**".into()];
                changed
            },
            now + 5,
        )
        .unwrap();
    assert_eq!(
        auto_changed.conflict.unwrap().kind,
        WorkConflictKind::SessionGoalChanged
    );

    let other_session = store
        .work_start_auto(
            &alice.token,
            &{
                let mut other = automatic_start("automatic", "other-session");
                other.scope = vec!["other/**".into()];
                other
            },
            now + 6,
        )
        .unwrap();
    assert!(other_session.created);
    assert_ne!(other_session.item.id, auto_first.item.id);
    assert_eq!(work_event_count(&*store, "work_started"), 3);
}

fn the_overview_lists_newest_work_first_and_pages(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let now = unix_now();
    // Two started in one second, then two later. Ids are random, so only time orders them.
    let ids = [now, now, now + 1, now + 2]
        .into_iter()
        .enumerate()
        .map(|(n, at)| {
            let mut start = native_start(&format!("page-{n}"), "Paged", &format!("page-{n}"));
            start.scope = vec![format!("page-{n}/**")];
            store.work_start(&alice.token, &start, at).unwrap().item.id
        })
        .collect::<Vec<_>>();
    let page = |after: Option<&String>| {
        let query = WorkOverviewQuery {
            limit: 2,
            after: after.cloned(),
            ..Default::default()
        };
        let overview = store.work_overview(&alice.token, &query, now + 3).unwrap();
        let listed = overview
            .current
            .iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>();
        (
            listed,
            overview.current_complete,
            overview.overlaps_complete,
        )
    };
    let (first, complete, _) = page(None);
    assert_eq!(first, [ids[3].clone(), ids[2].clone()]);
    assert!(
        !complete,
        "two older tasks are left out, and the page says so"
    );
    // The two of one second follow, the greater id first.
    let mut tied = vec![ids[0].clone(), ids[1].clone()];
    tied.sort_by(|a, b| b.cmp(a));
    let (second, complete, overlaps_complete) = page(Some(&ids[2]));
    assert_eq!(second, tied);
    assert!(complete && !overlaps_complete);
    assert_eq!(page(Some(&tied[0])).0, [tied[1].clone()]);
    assert!(page(Some(&tied[1])).0.is_empty());
    // A cursor this repository does not have is refused, not read as the end of the list.
    let unknown = WorkOverviewQuery {
        after: Some(format!("wrk_{}", "0".repeat(32))),
        ..Default::default()
    };
    assert!(matches!(
        store.work_overview(&alice.token, &unknown, now + 3),
        Err(HubError::Invalid(_))
    ));
}

fn a_description_is_kept_from_creation_and_read_back(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let now = unix_now();
    let text = "Adds a plain description to Work so a teammate can tell what it changes and why.";
    let mut described = native_start("described", "Describe Work", "described-session");
    described.description = Some(text.into());
    let created = store.work_start(&alice.token, &described, now).unwrap();
    assert!(created.created);
    assert_eq!(created.item.description.as_deref(), Some(text));
    let id = created.item.id.clone();

    let read = store.work_get(&alice.token, &id, now + 1).unwrap().unwrap();
    assert_eq!(read.description.as_deref(), Some(text));
    let overview = store
        .work_overview(&alice.token, &WorkOverviewQuery::default(), now + 1)
        .unwrap();
    let listed = overview.current.iter().find(|item| item.id == id).unwrap();
    assert_eq!(listed.description.as_deref(), Some(text));
    let briefing = store
        .work_briefing(&alice.token, &BriefingQuery::default(), now + 1)
        .unwrap();
    assert!(
        briefing
            .events
            .iter()
            .any(|event| event.work_id == id && event.item.description.as_deref() == Some(text))
    );

    // A later start by the lead is not refused for a changed or missing description, and the one
    // from creation stays, so Work made before descriptions existed can still be resumed.
    let retry = store.work_start(&alice.token, &described, now + 2).unwrap();
    assert!(!retry.created && retry.conflict.is_none());
    for changed in [None, Some("Something else.".to_owned())] {
        let mut start = described.clone();
        start.description = changed;
        let result = store.work_start(&alice.token, &start, now + 3).unwrap();
        assert!(result.conflict.is_none());
        assert_eq!(result.item.description.as_deref(), Some(text));
    }

    // A task-only start keeps it the same way.
    let mut automatic = automatic_start("Describe automatic Work", "auto-session");
    automatic.scope = vec!["automatic/**".into()];
    automatic.description = Some(text.into());
    let auto_first = store
        .work_start_auto(&alice.token, &automatic, now + 4)
        .unwrap();
    assert_eq!(auto_first.item.description.as_deref(), Some(text));
    automatic.description = Some("Something else.".into());
    let auto_changed = store
        .work_start_auto(&alice.token, &automatic, now + 5)
        .unwrap();
    assert!(auto_changed.conflict.is_none());
    assert_eq!(auto_changed.item.description.as_deref(), Some(text));

    // Without one, the Work has none and its JSON has no key.
    let mut plain = native_start("plain", "Plain Work", "plain-session");
    plain.scope = vec!["plain/**".into()];
    let plain = store.work_start(&alice.token, &plain, now + 6).unwrap();
    assert!(plain.created && plain.item.description.is_none());
    assert!(
        serde_json::to_value(&plain.item)
            .unwrap()
            .get("description")
            .is_none()
    );

    for refused in ["x".repeat(501), "line\nbreak".into(), String::new()] {
        let mut start = native_start("refused", "Refused Work", "refused-session");
        start.scope = vec!["refused/**".into()];
        start.description = Some(refused);
        assert_invalid(
            store.work_start(&alice.token, &start, now + 7),
            "description must be 1-500 bytes without control characters",
        );
    }
    assert_eq!(work_event_count(&*store, "work_started"), 3);
}

fn authorization_and_claim_projection_keep_old_claims_visible(db: &Db) {
    let store = db.open();
    let lead = agent(&*store, 1);
    let viewer = agent(&*store, 2);
    let read_only = agent_with(
        &*store,
        AgentSpec {
            provider: "github",
            host: "github.com",
            user_id: 3,
            repository: REPO,
            repository_id: Some(REPOSITORY_ID),
            read_only: true,
            ttl: TTL,
        },
    );
    let now = unix_now();
    let started = store
        .work_start(&lead.token, &native_start("claim", "claim", "lead"), now)
        .unwrap();
    let id = started.item.id;

    assert_eq!(
        store
            .work_get(&viewer.token, &id, now)
            .unwrap()
            .unwrap()
            .claim_status,
        ClaimStatus::Active
    );
    assert_eq!(
        store
            .work_get(&viewer.token, &id, now - 1)
            .unwrap()
            .unwrap()
            .claim_status,
        ClaimStatus::Unknown
    );
    let stale_at = now + CLAIM_STALE_SECONDS + 1;
    assert_eq!(
        store
            .work_get(&viewer.token, &id, stale_at)
            .unwrap()
            .unwrap()
            .claim_status,
        ClaimStatus::Stale
    );
    // A stale report alone does not open takeover while the lead's lease is live.
    let contested = store
        .work_start(&viewer.token, &takeover(&id, "viewer", None), stale_at)
        .unwrap();
    assert_eq!(
        contested.conflict.unwrap().kind,
        WorkConflictKind::ClaimHeld
    );
    let lapsed_at = now + LEASE + 1;
    tick(&*store, now, lapsed_at);
    let contested = store
        .work_start(&viewer.token, &takeover(&id, "viewer", None), lapsed_at)
        .unwrap();
    assert_eq!(
        contested.conflict.unwrap().kind,
        WorkConflictKind::StaleTakeoverRequired
    );

    assert!(store.revoke_agent_token(&lead.token).unwrap());
    assert_eq!(
        store
            .work_get(&viewer.token, &id, now + 1)
            .unwrap()
            .unwrap()
            .claim_status,
        ClaimStatus::Stale
    );
    assert!(matches!(
        store.work_checkpoint(
            &lead.token,
            &checkpoint(&id, "revoked", 1, "lead", CheckpointKind::Progress, "x"),
            now + 1,
        ),
        Err(HubError::Unauthorized)
    ));

    let expiring = agent_with(
        &*store,
        AgentSpec {
            provider: "github",
            host: "github.com",
            user_id: 4,
            repository: REPO,
            repository_id: Some(REPOSITORY_ID),
            read_only: false,
            ttl: 1,
        },
    );
    let expiring_now = expiring.expires_at - 1;
    let expired_work = store
        .work_start(
            &expiring.token,
            &native_start("expires", "expires", "expires"),
            expiring_now,
        )
        .unwrap();
    assert!(matches!(
        store.work_get(&expiring.token, &expired_work.item.id, expiring.expires_at),
        Err(HubError::Unauthorized)
    ));
    assert_eq!(
        store
            .work_get(&viewer.token, &expired_work.item.id, expiring.expires_at)
            .unwrap()
            .unwrap()
            .claim_status,
        ClaimStatus::Stale
    );

    let disabled = agent(&*store, 5);
    let disabled_work = store
        .work_start(
            &disabled.token,
            &native_start("disabled", "disabled", "disabled"),
            now,
        )
        .unwrap();
    store.set_user_disabled(&disabled.owner, true).unwrap();
    assert!(matches!(
        store.work_get(&disabled.token, &disabled_work.item.id, now + 1),
        Err(HubError::Unauthorized)
    ));
    assert_eq!(
        store
            .work_get(&viewer.token, &disabled_work.item.id, now + 1)
            .unwrap()
            .unwrap()
            .claim_status,
        ClaimStatus::Stale
    );

    assert!(matches!(
        store.work_start(
            &read_only.token,
            &native_start("readonly", "readonly", "readonly"),
            now,
        ),
        Err(HubError::Unauthorized)
    ));
    assert!(matches!(
        store.work_checkpoint(
            &read_only.token,
            &checkpoint(
                &id,
                "readonly-checkpoint",
                1,
                "readonly",
                CheckpointKind::Progress,
                "readonly",
            ),
            now,
        ),
        Err(HubError::Unauthorized)
    ));
    let briefing = store
        .work_briefing(&read_only.token, &BriefingQuery::default(), now)
        .unwrap();
    assert!(briefing.delivery.is_none());
    assert!(matches!(
        store.work_ack(
            &read_only.token,
            &BriefingAck {
                delivery: format!("dlv_{:032x}", 1),
            },
            now,
        ),
        Err(HubError::Unauthorized)
    ));
}

fn repository_namespaces_fence_work_and_relations(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let now = unix_now();
    let mut target_start = native_start("target", "target", "target");
    target_start.scope = vec!["target/**".into()];
    let target = store
        .work_start(&alice.token, &target_start, now)
        .unwrap()
        .item;
    let mut local_start = native_start("local", "local", "local");
    local_start.scope = vec!["local/**".into()];
    let local = store
        .work_start(&alice.token, &local_start, now)
        .unwrap()
        .item;

    let outsiders = [
        AgentSpec {
            provider: "gitlab",
            host: "gitlab.com",
            user_id: 2,
            repository: REPO,
            repository_id: Some(REPOSITORY_ID),
            read_only: false,
            ttl: TTL,
        },
        AgentSpec {
            provider: "github",
            host: "github.example",
            user_id: 3,
            repository: REPO,
            repository_id: Some(REPOSITORY_ID),
            read_only: false,
            ttl: TTL,
        },
        AgentSpec {
            provider: "github",
            host: "github.com",
            user_id: 4,
            repository: REPO,
            repository_id: Some(REPOSITORY_ID + 1),
            read_only: false,
            ttl: TTL,
        },
        AgentSpec {
            provider: "github",
            host: "github.com",
            user_id: 5,
            repository: REPO,
            repository_id: None,
            read_only: false,
            ttl: TTL,
        },
        AgentSpec {
            provider: "github",
            host: "github.com",
            user_id: 6,
            repository: "acme/other",
            repository_id: Some(REPOSITORY_ID),
            read_only: false,
            ttl: TTL,
        },
    ]
    .map(|spec| agent_with(&*store, spec));
    for (index, outsider) in outsiders.iter().enumerate() {
        assert!(
            store
                .work_get(&outsider.token, &target.id, now)
                .unwrap()
                .is_none()
        );
        let foreign = store
            .work_start(
                &outsider.token,
                &native_start(
                    &format!("foreign-{index}"),
                    "foreign",
                    &format!("foreign-{index}"),
                ),
                now,
            )
            .unwrap()
            .item;
        for (suffix, source_refs, related_work) in [
            (
                "source",
                vec![SourceRef::Work {
                    work_id: foreign.id.clone(),
                }],
                vec![],
            ),
            ("relation", vec![], vec![foreign.id.clone()]),
        ] {
            let mut cross_scope = checkpoint(
                &target.id,
                &format!("cross-{index}-{suffix}"),
                1,
                "target",
                CheckpointKind::Progress,
                "cross scope",
            );
            cross_scope.expected_updated_seq = Some(target.updated_seq);
            cross_scope.source_refs = source_refs;
            cross_scope.related_work = related_work;
            assert_invalid(
                store.work_checkpoint(&alice.token, &cross_scope, now + 1),
                &format!(
                    "related work {} is outside the repository or unknown",
                    foreign.id
                ),
            );
        }
    }

    let mut same_scope = checkpoint(
        &target.id,
        "same-scope",
        1,
        "target",
        CheckpointKind::Progress,
        "same scope",
    );
    same_scope.expected_updated_seq = Some(target.updated_seq);
    same_scope.source_refs = vec![SourceRef::Work {
        work_id: local.id.clone(),
    }];
    same_scope.depends_on = vec![local.id.clone()];
    let updated = store
        .work_checkpoint(&alice.token, &same_scope, now + 2)
        .unwrap();
    assert_eq!(updated.item.depends_on, [local.id]);
    assert_eq!(
        updated.item.current.unwrap().source_refs,
        same_scope.source_refs
    );
}

fn intent_provenance_refs_require_exact_same_work_versions_and_replay(db: &Db) {
    let store = db.open();
    let lead = agent(&*store, 1);
    let now = unix_now();
    let work = store
        .work_start(
            &lead.token,
            &native_start("intent-provenance", "intent provenance", "intent-session"),
            now,
        )
        .unwrap()
        .item;
    let mut foreign_start = native_start("other-intent", "other intent", "other-session");
    foreign_start.scope = vec!["other/**".into()];
    let foreign_start = store.work_start(&lead.token, &foreign_start, now).unwrap();
    assert!(foreign_start.created);
    assert!(foreign_start.conflict.is_none());
    let foreign = foreign_start.item;
    assert_ne!(foreign.id, work.id);

    let declared_event = SourceRef::CapturedEvent {
        session_id: "conversation-session".into(),
        event_id: "message:42".into(),
    };
    let mut observed = checkpoint(
        &work.id,
        "intent-observed",
        1,
        "intent-session",
        CheckpointKind::Progress,
        "captured the declared intent event",
    );
    observed.expected_updated_seq = Some(work.updated_seq);
    observed.source_refs = vec![declared_event.clone()];
    let observed = store
        .work_checkpoint(&lead.token, &observed, now + 1)
        .unwrap();
    assert_eq!(
        observed.item.current.as_ref().unwrap().source_refs,
        [declared_event]
    );

    let superseded = SourceRef::PriorWorkVersion {
        work_id: work.id.clone(),
        event_seq: observed.receipt.event_seq,
    };
    let mut correction = checkpoint(
        &work.id,
        "intent-correction",
        1,
        "intent-session",
        CheckpointKind::Decision,
        "correct the prior intent checkpoint",
    );
    correction.expected_updated_seq = Some(observed.item.updated_seq);
    correction.source_refs = vec![superseded.clone()];
    let corrected = store
        .work_checkpoint(&lead.token, &correction, now + 2)
        .unwrap();
    assert_eq!(
        corrected.item.current.as_ref().unwrap().source_refs,
        [superseded]
    );

    let mut later = checkpoint(
        &work.id,
        "intent-later",
        1,
        "intent-session",
        CheckpointKind::Progress,
        "continued after the correction",
    );
    later.expected_updated_seq = Some(corrected.item.updated_seq);
    let later = store.work_checkpoint(&lead.token, &later, now + 3).unwrap();

    let replay = store
        .work_checkpoint(&lead.token, &correction, now + 4)
        .unwrap();
    assert!(replay.receipt.replayed);
    assert_eq!(replay.receipt.event_seq, corrected.receipt.event_seq);
    assert_eq!(replay.item.updated_seq, later.item.updated_seq);

    let mut foreign_version = checkpoint(
        &work.id,
        "foreign-prior-version",
        1,
        "intent-session",
        CheckpointKind::Decision,
        "invalid cross-work correction",
    );
    foreign_version.expected_updated_seq = Some(later.item.updated_seq);
    foreign_version.source_refs = vec![SourceRef::PriorWorkVersion {
        work_id: foreign.id,
        event_seq: foreign.updated_seq,
    }];
    assert_invalid(
        store.work_checkpoint(&lead.token, &foreign_version, now + 5),
        "prior work version must reference the checkpoint work",
    );

    let mut missing_version = foreign_version;
    missing_version.operation_id = "missing-prior-version".into();
    missing_version.summary = "invalid missing correction target".into();
    missing_version.source_refs = vec![SourceRef::PriorWorkVersion {
        work_id: work.id,
        event_seq: i64::MAX,
    }];
    assert_invalid(
        store.work_checkpoint(&lead.token, &missing_version, now + 6),
        "prior work version is unavailable",
    );
}

fn participants_replays_and_takeovers_are_fenced(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let helper = agent(&*store, 2);
    let reviewer = agent(&*store, 3);
    let successor = agent(&*store, 4);
    let now = unix_now();
    let started = store
        .work_start(&alice.token, &native_start("shared", "shared", "lead"), now)
        .unwrap()
        .item;

    assert!(
        store
            .work_start(
                &helper.token,
                &join(&started.id, "helper", WorkRole::Helper),
                now + 1,
            )
            .unwrap()
            .joined
    );
    assert!(
        store
            .work_start(
                &reviewer.token,
                &join(&started.id, "reviewer", WorkRole::Reviewer),
                now + 1,
            )
            .unwrap()
            .joined
    );
    let joined = store
        .work_get(&alice.token, &started.id, now + 1)
        .unwrap()
        .unwrap();
    for (who, session) in [(&helper, "helper"), (&reviewer, "reviewer")] {
        let mut attempted = checkpoint(
            &started.id,
            &format!("{session}-write"),
            1,
            session,
            CheckpointKind::Progress,
            "not allowed",
        );
        attempted.expected_updated_seq = Some(joined.updated_seq);
        assert_invalid(
            store.work_checkpoint(&who.token, &attempted, now + 2),
            "LEAD_SESSION_MISMATCH",
        );
    }

    let mut operation = checkpoint(
        &started.id,
        "operation-1",
        1,
        "lead",
        CheckpointKind::Progress,
        "made progress",
    );
    operation.expected_updated_seq = Some(joined.updated_seq);
    let first = store
        .work_checkpoint(&alice.token, &operation, now + 3)
        .unwrap();
    let event_count = work_event_count(&*store, "work_checkpoint");
    let replay = store
        .work_checkpoint(&alice.token, &operation, now + 4)
        .unwrap();
    assert_eq!(replay.item.updated_seq, first.item.updated_seq);
    assert!(!first.receipt.replayed);
    assert!(replay.receipt.replayed);
    assert_eq!(replay.receipt.event_seq, first.receipt.event_seq);
    assert_eq!(work_event_count(&*store, "work_checkpoint"), event_count);
    assert_invalid(
        store.work_checkpoint(&helper.token, &operation, now + 4),
        "checkpoint operation belongs to another lead session",
    );
    let mut changed_operation = operation.clone();
    changed_operation.summary = "different payload".into();
    assert_invalid(
        store.work_checkpoint(&alice.token, &changed_operation, now + 5),
        "checkpoint operation_id was already used for another request",
    );

    let held = store
        .work_start(
            &successor.token,
            &takeover(&started.id, "successor", Some(1)),
            now + 6,
        )
        .unwrap();
    assert_eq!(held.conflict.unwrap().kind, WorkConflictKind::ClaimHeld);
    let mut handover = checkpoint(
        &started.id,
        "handover",
        1,
        "lead",
        CheckpointKind::Handover,
        "ready for takeover",
    );
    handover.expected_updated_seq = Some(first.item.updated_seq);
    store
        .work_checkpoint(&alice.token, &handover, now + 7)
        .unwrap();
    let wrong_generation = store
        .work_start(
            &successor.token,
            &takeover(&started.id, "successor", Some(2)),
            now + 8,
        )
        .unwrap();
    assert_eq!(
        wrong_generation.conflict.unwrap().kind,
        WorkConflictKind::GenerationChanged
    );
    let taken = store
        .work_start(
            &successor.token,
            &takeover(&started.id, "successor", Some(1)),
            now + 9,
        )
        .unwrap();
    assert!(taken.took_over);
    assert_eq!(taken.item.generation, 2);
    assert_eq!(taken.item.lead_token, successor.token);

    let historical = store
        .work_checkpoint(&alice.token, &operation, now + 10)
        .unwrap();
    assert_eq!(historical.item.generation, 2);
    assert_eq!(historical.item.lead_token, successor.token);
    assert_eq!(historical.receipt.generation, 1);
    assert_eq!(historical.receipt.event_seq, first.receipt.event_seq);
    assert!(historical.receipt.replayed);
    let mut old_generation = checkpoint(
        &started.id,
        "new-old-generation",
        1,
        "lead",
        CheckpointKind::Progress,
        "late new operation",
    );
    old_generation.expected_updated_seq = Some(taken.item.updated_seq);
    assert_invalid(
        store.work_checkpoint(&alice.token, &old_generation, now + 10),
        "checkpoint generation is fenced; current generation is 2",
    );
    let mut late = checkpoint(
        &started.id,
        "late",
        2,
        "lead",
        CheckpointKind::Progress,
        "late",
    );
    late.expected_updated_seq = Some(taken.item.updated_seq);
    assert_invalid(
        store.work_checkpoint(&alice.token, &late, now + 10),
        &format!(
            "LEAD_SESSION_MISMATCH: recorded lead agent agent4, session successor. Take over with agentscm_start work_id {} takeover_generation 2.",
            started.id
        ),
    );

    let read_only = agent_with(
        &*store,
        AgentSpec {
            provider: "github",
            host: "github.com",
            user_id: 5,
            repository: REPO,
            repository_id: Some(REPOSITORY_ID),
            read_only: true,
            ttl: TTL,
        },
    );
    assert!(matches!(
        store.work_checkpoint(&read_only.token, &operation, now + 11),
        Err(HubError::Unauthorized)
    ));
    let outsider = agent_with(
        &*store,
        AgentSpec {
            provider: "github",
            host: "github.com",
            user_id: 6,
            repository: "acme/other",
            repository_id: Some(REPOSITORY_ID),
            read_only: false,
            ttl: TTL,
        },
    );
    assert_invalid(
        store.work_checkpoint(&outsider.token, &operation, now + 11),
        "unknown work item",
    );
    assert!(store.revoke_agent_token(&alice.token).unwrap());
    assert!(matches!(
        store.work_checkpoint(&alice.token, &operation, now + 11),
        Err(HubError::Unauthorized)
    ));
}

fn blocker_metadata_and_restart_are_durable(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let now = unix_now();
    let started = store
        .work_start(
            &alice.token,
            &native_start("durable", "durable", "lead"),
            now,
        )
        .unwrap()
        .item;

    let mut blocked = checkpoint(
        &started.id,
        "blocked",
        1,
        "lead",
        CheckpointKind::Blocker,
        "waiting for a decision",
    );
    blocked.scope = Some(vec!["docs/**".into(), "src/lib.rs".into()]);
    blocked.expected_updated_seq = Some(started.updated_seq);
    blocked.branch = Some("feature/updated".into());
    blocked.worktree = Some("worktree-b".into());
    let blocked_item = store
        .work_checkpoint(&alice.token, &blocked, now + 1)
        .unwrap()
        .item;
    assert_eq!(blocked_item.state, WorkState::Blocked);
    assert_eq!(blocked_item.scope, ["docs/", "src/lib.rs"]);
    assert_eq!(blocked_item.branch.as_deref(), Some("feature/updated"));
    assert_eq!(blocked_item.worktree.as_deref(), Some("worktree-b"));
    assert_eq!(
        blocked_item.blocker.as_ref().unwrap().summary,
        "waiting for a decision"
    );

    let mut pause = checkpoint(
        &started.id,
        "pause",
        1,
        "lead",
        CheckpointKind::Pause,
        "paused",
    );
    pause.expected_updated_seq = Some(blocked_item.updated_seq);
    let paused = store
        .work_checkpoint(&alice.token, &pause, now + 2)
        .unwrap()
        .item;
    assert_eq!(paused.state, WorkState::Paused);
    assert_eq!(
        paused.blocker.as_ref().unwrap().summary,
        "waiting for a decision"
    );

    let mut resolved = checkpoint(
        &started.id,
        "resolve",
        1,
        "lead",
        CheckpointKind::Progress,
        "decision received",
    );
    resolved.resolve_blocker = true;
    resolved.expected_updated_seq = Some(paused.updated_seq);
    let resolved = store
        .work_checkpoint(&alice.token, &resolved, now + 3)
        .unwrap()
        .item;
    assert_eq!(resolved.state, WorkState::Active);
    assert!(resolved.blocker.is_none());
    let final_seq = resolved.updated_seq;
    drop(store);

    let reopened = db.open();
    let durable = reopened
        .work_get(&alice.token, &started.id, now + 4)
        .unwrap()
        .unwrap();
    assert_eq!(durable.updated_seq, final_seq);
    assert_eq!(durable.state, WorkState::Active);
    assert!(durable.blocker.is_none());
    assert_eq!(durable.scope, ["docs/", "src/lib.rs"]);
    assert_eq!(durable.branch.as_deref(), Some("feature/updated"));
    assert_eq!(durable.worktree.as_deref(), Some("worktree-b"));
    let (used, aggregate) = db.work_usage_and_aggregate();
    assert_eq!(used, aggregate);
}

fn stale_observed_pause_cannot_overwrite_newer_checkpoint(db: &Db) {
    let store = db.open();
    let lead = agent(&*store, 1);
    let now = unix_now();

    for (index, kind) in [
        CheckpointKind::Progress,
        CheckpointKind::Blocker,
        CheckpointKind::Finish,
    ]
    .into_iter()
    .enumerate()
    {
        let session = format!("cas-{index}");
        let mut start = native_start(&format!("cas-{index}"), "CAS work", &session);
        start.scope = vec![format!("src/cas-{index}.rs")];
        let started = store
            .work_start(&lead.token, &start, now + index as i64 * 10)
            .unwrap()
            .item;
        let observed = started.updated_seq;
        let mut fresh = checkpoint(
            &started.id,
            &format!("fresh-{index}"),
            1,
            &session,
            kind,
            &format!("fresh {kind:?}"),
        );
        fresh.scope = Some(vec![format!("src/cas-{index}.rs")]);
        fresh.next_action = Some(format!("fresh next {index}"));
        fresh.expected_updated_seq = Some(observed);
        let fresh = store
            .work_checkpoint(&lead.token, &fresh, now + index as i64 * 10 + 1)
            .unwrap()
            .item;

        let mut stale_pause = checkpoint(
            &started.id,
            &format!("stale-pause-{index}"),
            1,
            &session,
            CheckpointKind::Pause,
            "automatic session-end pause",
        );
        stale_pause.expected_updated_seq = Some(observed);
        let attempt = store.work_checkpoint(&lead.token, &stale_pause, now + index as i64 * 10 + 2);
        if kind == CheckpointKind::Finish {
            // Finished work refuses every new checkpoint before the sequence is compared.
            assert_invalid(
                attempt,
                "finished work accepts no checkpoint; reopen it first",
            );
        } else {
            assert!(matches!(
                attempt,
                Err(HubError::WorkCheckpointSequenceConflict { current_seq }) if current_seq == fresh.updated_seq
            ));
        }

        let retained = store
            .work_get(&lead.token, &started.id, now + index as i64 * 10 + 3)
            .unwrap()
            .unwrap();
        assert_eq!(retained.updated_seq, fresh.updated_seq);
        assert_eq!(retained.state, fresh.state);
        assert_eq!(retained.scope, fresh.scope);
        assert_eq!(retained.next_action, fresh.next_action);
        assert_eq!(retained.blocker, fresh.blocker);
        assert_eq!(retained.current, fresh.current);
    }

    let session = "cas-retry";
    let mut retry_start = native_start("cas-retry", "CAS retry", session);
    retry_start.scope = vec!["src/cas-retry.rs".into()];
    let started = store
        .work_start(&lead.token, &retry_start, now + 40)
        .unwrap()
        .item;
    assert_input_field(
        store.work_checkpoint(
            &lead.token,
            &checkpoint(
                &started.id,
                "missing-cas",
                1,
                session,
                CheckpointKind::Progress,
                "missing CAS",
            ),
            now + 40,
        ),
        "expected_updated_seq",
    );
    let mut pause = checkpoint(
        &started.id,
        "cas-pause",
        1,
        session,
        CheckpointKind::Pause,
        "pause",
    );
    pause.expected_updated_seq = Some(started.updated_seq);
    let first = store
        .work_checkpoint(&lead.token, &pause, now + 41)
        .unwrap();
    let replay = store
        .work_checkpoint(&lead.token, &pause, now + 42)
        .unwrap();
    assert_eq!(replay.item.updated_seq, first.item.updated_seq);
    assert_eq!(replay.receipt.event_seq, first.receipt.event_seq);
    assert!(!first.receipt.replayed);
    assert!(replay.receipt.replayed);
    assert_eq!(replay.receipt.work_id, started.id);
}

fn forge_issue_ids_are_canonical_positive_decimals(db: &Db) {
    let store = db.open();
    let now = unix_now();
    for (index, (provider, host)) in [("github", "github.com"), ("gitlab", "gitlab.com")]
        .into_iter()
        .enumerate()
    {
        let lead = agent_with(
            &*store,
            AgentSpec {
                provider,
                host,
                user_id: 50 + index as i64,
                repository: REPO,
                repository_id: Some(REPOSITORY_ID),
                read_only: false,
                ttl: TTL,
            },
        );
        let accepted = store
            .work_start(
                &lead.token,
                &forge_start_for(provider, host, "42", &format!("valid-{provider}")),
                now,
            )
            .unwrap();
        assert!(accepted.created);
        for (case, issue) in ["", "0", "01", "-1", "+1", "1.0", "abc"]
            .into_iter()
            .enumerate()
        {
            assert_invalid(
                store.work_start(
                    &lead.token,
                    &forge_start_for(provider, host, issue, &format!("invalid-{provider}-{case}")),
                    now + case as i64 + 1,
                ),
                "issue must be a canonical positive decimal id",
            );
        }
    }
}

fn concurrent_deliveries_and_acks_are_monotonic_and_retryable(db: &Db) {
    let setup = db.open();
    let first = agent(&*setup, 1);
    let second = another_token(&*setup, &first, "agent-second");
    let now = unix_now();
    let item = setup
        .work_start(
            &first.token,
            &native_start("deliveries", "Delivery concurrency", "delivery-session"),
            now,
        )
        .unwrap()
        .item;
    drop(setup);

    let barrier = Arc::new(Barrier::new(2));
    let handles = [first.token.clone(), second.token.clone()]
        .into_iter()
        .zip([db.open(), db.open()])
        .map(|(token, store)| {
            let barrier = barrier.clone();
            thread::spawn(move || {
                barrier.wait();
                store.work_briefing(&token, &BriefingQuery::default(), now + 1)
            })
        })
        .collect::<Vec<_>>();
    let initial = handles
        .into_iter()
        .map(|handle| handle.join().unwrap().unwrap())
        .collect::<Vec<_>>();
    assert!(initial.iter().all(|page| page.complete));
    assert_ne!(initial[0].delivery, initial[1].delivery);
    assert_eq!(initial[0].from, initial[1].from);
    assert_eq!(initial[0].through, initial[1].through);

    let store = db.open();
    let mut progress = checkpoint(
        &item.id,
        "delivery-progress",
        1,
        "delivery-session",
        CheckpointKind::Progress,
        "new event",
    );
    progress.expected_updated_seq = Some(item.updated_seq);
    store
        .work_checkpoint(&first.token, &progress, now + 2)
        .unwrap();
    let newest = store
        .work_briefing(&second.token, &BriefingQuery::default(), now + 3)
        .unwrap();
    assert!(newest.complete);
    assert!(newest.through > initial[0].through);

    let old_delivery = initial[0].delivery.clone().unwrap();
    let newest_delivery = newest.delivery.clone().unwrap();
    let ack_barrier = Arc::new(Barrier::new(2));
    let ack_handles = [
        (first.token.clone(), old_delivery.clone()),
        (second.token.clone(), newest_delivery),
    ]
    .into_iter()
    .zip([db.open(), db.open()])
    .map(|((token, delivery), store)| {
        let barrier = ack_barrier.clone();
        thread::spawn(move || {
            barrier.wait();
            store.work_ack(&token, &BriefingAck { delivery }, now + 4)
        })
    })
    .collect::<Vec<_>>();
    for handle in ack_handles {
        handle.join().unwrap().unwrap();
    }

    let after = store
        .work_briefing(&first.token, &BriefingQuery::default(), now + 5)
        .unwrap();
    assert_eq!(after.from, initial[0].through);
    assert_eq!(after.through, newest.through);
    assert!(after.complete);
    assert_invalid(
        store.work_ack(
            &second.token,
            &BriefingAck {
                delivery: old_delivery,
            },
            now + 6,
        ),
        "delivery is unknown or incomplete",
    );
    let (used, aggregate) = db.work_usage_and_aggregate();
    assert_eq!(used, aggregate);
    store
        .work_ack(
            &first.token,
            &BriefingAck {
                delivery: after.delivery.unwrap(),
            },
            now + 7,
        )
        .unwrap();

    // Acknowledged receipts remain retryable for 24 hours and do not consume the
    // token's eight-delivery bound.
    for offset in 0..9 {
        let page = store
            .work_briefing(
                &first.token,
                &BriefingQuery::default(),
                now + 10 + offset * 2,
            )
            .unwrap();
        assert!(page.complete);
        store
            .work_ack(
                &first.token,
                &BriefingAck {
                    delivery: page.delivery.unwrap(),
                },
                now + 11 + offset * 2,
            )
            .unwrap();
    }
}

fn a_reader_past_the_floor_is_not_ended_by_later_compactions(db: &Db) {
    let store = db.open();
    let lead = agent(&*store, 1);
    let now = unix_now();
    let old = now - 200_000;
    let scope = WorkRepositoryScope {
        provider: "github".into(),
        host: "github.com".into(),
        repository: REPO.into(),
        repository_id: Some(REPOSITORY_ID),
    };
    let started = store
        .work_start(
            &lead.token,
            &native_start("floor", "Floor work", "floor-session"),
            old,
        )
        .unwrap()
        .item;
    let mut seq = started.updated_seq;
    let mut progress = |id: &str, at: i64| {
        let mut request = checkpoint(
            &started.id,
            id,
            1,
            "floor-session",
            CheckpointKind::Progress,
            id,
        );
        request.expected_updated_seq = Some(seq);
        seq = store
            .work_checkpoint(&lead.token, &request, at)
            .unwrap()
            .item
            .updated_seq;
    };
    progress("first", old + 10);
    progress("second", old + 100);
    progress("third", old + 200);
    progress("fourth", now - 10);
    // The first pass raises the floor; then a reader whose cursor is still at 0, below it, reads
    // its whole delivery and is told of the gap.
    let first = store.work_compact(&scope, old + 50, true, now).unwrap();
    assert!(first.applied);
    let read = store
        .work_briefing(&lead.token, &BriefingQuery::default(), now)
        .unwrap();
    assert!(read.complete);
    assert!(
        read.retention_gap,
        "the reader learns its cursor is below the floor"
    );
    // Two later passes raise the floor again. Its window still starts at 0, but it read past each
    // floor, so it is not ended and can be acknowledged.
    let mut floor = first.retention_floor;
    for before in [old + 150, old + 250] {
        let pass = store.work_compact(&scope, before, true, now).unwrap();
        assert!(pass.applied);
        assert!(pass.retention_floor > floor, "each pass raises the floor");
        floor = pass.retention_floor;
    }
    store
        .work_ack(
            &lead.token,
            &BriefingAck {
                delivery: read.delivery.unwrap(),
            },
            now,
        )
        .unwrap();
}

fn compaction_preserves_baselines_and_expires_old_receipts(db: &Db) {
    let store = db.open();
    let lead = agent(&*store, 1);
    let reader = agent_with(
        &*store,
        AgentSpec {
            provider: "github",
            host: "github.com",
            user_id: 2,
            repository: REPO,
            repository_id: Some(REPOSITORY_ID),
            read_only: true,
            ttl: TTL,
        },
    );
    let now = unix_now();
    let old = now - 200_000;
    let started = store
        .work_start(
            &lead.token,
            &native_start("compact", "Compact work", "compact-session"),
            old,
        )
        .unwrap()
        .item;
    let mut baseline_request = checkpoint(
        &started.id,
        "compact-baseline",
        1,
        "compact-session",
        CheckpointKind::Progress,
        "baseline visible at the old watermark",
    );
    baseline_request.expected_updated_seq = Some(started.updated_seq);
    let baseline = store
        .work_checkpoint(&lead.token, &baseline_request, old + 1)
        .unwrap();
    let fixed = store
        .work_briefing(
            &reader.token,
            &BriefingQuery {
                limit: 1,
                ..BriefingQuery::default()
            },
            old + 2,
        )
        .unwrap();
    assert!(!fixed.complete);
    assert!(fixed.delivery.is_none());

    let mut recent_request = checkpoint(
        &started.id,
        "compact-recent",
        1,
        "compact-session",
        CheckpointKind::Progress,
        "recent progress",
    );
    recent_request.expected_updated_seq = Some(baseline.item.updated_seq);
    let recent = store
        .work_checkpoint(&lead.token, &recent_request, now - 10)
        .unwrap();

    let outsider = agent_with(
        &*store,
        AgentSpec {
            provider: "github",
            host: "github.com",
            user_id: 3,
            repository: "acme/other",
            repository_id: Some(REPOSITORY_ID + 1),
            read_only: false,
            ttl: TTL,
        },
    );
    let outside = store
        .work_start(
            &outsider.token,
            &native_start("outside-compact", "Outside", "outside-session"),
            old,
        )
        .unwrap()
        .item;
    let mut outside_request = checkpoint(
        &outside.id,
        "outside-progress",
        1,
        "outside-session",
        CheckpointKind::Progress,
        "outside progress",
    );
    outside_request.expected_updated_seq = Some(outside.updated_seq);
    let outside_result = store
        .work_checkpoint(&outsider.token, &outside_request, old + 1)
        .unwrap();

    let scope = WorkRepositoryScope {
        provider: "github".into(),
        host: "github.com".into(),
        repository: REPO.into(),
        repository_id: Some(REPOSITORY_ID),
    };
    let open = store
        .work_briefing(
            &lead.token,
            &BriefingQuery {
                limit: 1,
                ..BriefingQuery::default()
            },
            now,
        )
        .unwrap();
    assert!(!open.complete);
    // An open delivery no longer blocks compaction; this half-read one is ended below.
    let open_delivery = open.delivery.unwrap();

    let preview = store
        .work_compact(&scope, now - 86_400, false, now)
        .unwrap();
    assert!(!preview.applied);
    assert_eq!(preview.deleted_operations, 1);
    assert_eq!(preview.deleted_versions, 1);
    assert_eq!(preview.retention_floor, baseline.receipt.event_seq);
    assert!(
        store
            .work_checkpoint(&lead.token, &baseline_request, now)
            .unwrap()
            .receipt
            .replayed
    );

    let compacted = store.work_compact(&scope, now - 86_400, true, now).unwrap();
    assert!(compacted.applied);
    assert_eq!(compacted.deleted_operations, 1);
    assert_eq!(compacted.deleted_versions, 1);
    assert_eq!(compacted.retention_floor, baseline.receipt.event_seq);
    // It has unread records below the raised floor, so acknowledging it now fails.
    assert_invalid(
        store.work_ack(
            &lead.token,
            &BriefingAck {
                delivery: open_delivery,
            },
            now,
        ),
        "delivery is unknown or incomplete",
    );
    let (used, aggregate) = db.work_usage_and_aggregate();
    assert_eq!(used, aggregate);

    let continued = store
        .work_briefing(
            &reader.token,
            &BriefingQuery {
                delivery: None,
                subscriber: None,
                after: Some(fixed.next_after),
                work_after: fixed.next_work_after,
                work_done: fixed.next_work_done,
                through: Some(fixed.through),
                limit: 1,
            },
            now,
        )
        .unwrap();
    assert!(continued.events.iter().any(|event| {
        event
            .item
            .current
            .as_ref()
            .is_some_and(|checkpoint| checkpoint.summary == "baseline visible at the old watermark")
    }));
    // A compacted receipt must remain ambiguous, even when its baseline
    // snapshot survives. A caller must never mint a fresh retry from this error.
    assert_invalid(
        store.work_checkpoint(&lead.token, &baseline_request, now),
        &format!(
            "checkpoint receipt expired or work changed; current updated_seq is {}",
            recent.item.updated_seq
        ),
    );
    let mut definitely_uncommitted = recent_request.clone();
    definitely_uncommitted.operation_id = "post-compaction-stale-uncommitted".into();
    // expected=the retained baseline: every later receipt remains available.
    assert!(matches!(
        store.work_checkpoint(&lead.token, &definitely_uncommitted, now),
        Err(HubError::WorkCheckpointSequenceConflict { current_seq })
            if current_seq == recent.item.updated_seq
    ));
    assert!(
        store
            .work_checkpoint(&lead.token, &recent_request, now)
            .unwrap()
            .receipt
            .replayed
    );
    assert!(
        store
            .work_checkpoint(&outsider.token, &outside_request, now)
            .unwrap()
            .receipt
            .replayed
    );
    assert_eq!(
        store
            .work_get(&lead.token, &started.id, now)
            .unwrap()
            .unwrap()
            .updated_seq,
        recent.item.updated_seq
    );
    assert!(
        !store
            .work_briefing(
                &reader.token,
                &BriefingQuery {
                    after: Some(started.updated_seq),
                    through: Some(recent.item.updated_seq),
                    ..BriefingQuery::default()
                },
                now,
            )
            .unwrap()
            .retention_gap
    );
    assert!(
        store
            .work_briefing(&reader.token, &BriefingQuery::default(), now)
            .unwrap()
            .retention_gap
    );
    assert_invalid(
        store.work_briefing(
            &reader.token,
            &BriefingQuery {
                after: Some(0),
                through: Some(compacted.retention_floor - 1),
                limit: 1,
                ..BriefingQuery::default()
            },
            now,
        ),
        "briefing watermark is older than retained work history",
    );
    assert_eq!(outside_result.receipt.work_id, outside.id);
}

fn compaction_delete_exception_is_exact_and_updates_remain_prohibited(db: &Db) {
    drop(db.open());
    db.assert_event_delete_boundary();
}

fn postgres_read_briefings_share_the_repository_maintenance_lock(db: &Db) {
    if db._pg.is_none() {
        return;
    }
    let store = db.open();
    let reader = agent_with(
        &*store,
        AgentSpec {
            provider: "github",
            host: "github.com",
            user_id: 1,
            repository: REPO,
            repository_id: Some(REPOSITORY_ID),
            read_only: true,
            ttl: TTL,
        },
    );
    let mut lock_client = postgres::Client::connect(&db.url, NoTls).unwrap();
    let scope = serde_json::to_string(&(
        "github",
        "github.com",
        format!("@repo-id:{REPOSITORY_ID}"),
        Some(REPOSITORY_ID),
    ))
    .unwrap();
    for preview in [false, true] {
        lock_client
            .execute(
                "SELECT pg_advisory_lock($1, hashtext($2))",
                &[&0x6167_6579_i32, &scope],
            )
            .unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let child_barrier = Arc::clone(&barrier);
        let child_store = Arc::clone(&store);
        let token = reader.token.clone();
        let (sent, received) = mpsc::channel();
        let handle = thread::spawn(move || {
            child_barrier.wait();
            let result = if preview {
                child_store.work_briefing_preview_for(&token, None, 1, unix_now())
            } else {
                child_store.work_briefing(&token, &BriefingQuery::default(), unix_now())
            };
            sent.send(result).unwrap();
        });
        barrier.wait();
        assert!(received.recv_timeout(Duration::from_millis(250)).is_err());
        assert!(
            lock_client
                .query_one(
                    "SELECT pg_advisory_unlock($1, hashtext($2))",
                    &[&0x6167_6579_i32, &scope],
                )
                .unwrap()
                .get::<_, bool>(0)
        );
        received
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        handle.join().unwrap();
    }
}

fn concurrent_delivery_reservations_enforce_capacity_and_roll_back(db: &Db) {
    const HEADROOM_AFTER_FIRST: i64 = 1024 * 1024;
    let store = db.open();
    let first = agent(&*store, 1);
    let second = agent(&*store, 2);
    db.set_work_usage(
        WORK_PAYLOAD_CAPACITY_BYTES - WORK_DELIVERY_RESERVATION_BYTES - HEADROOM_AFTER_FIRST,
    );

    let barrier = Arc::new(Barrier::new(3));
    let handles = [first.token.clone(), second.token.clone()]
        .into_iter()
        .zip([db.open(), db.open()])
        .map(|(token, store)| {
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                let result = store.work_briefing(&token, &BriefingQuery::default(), unix_now());
                (token, result)
            })
        })
        .collect::<Vec<_>>();
    barrier.wait();
    let results = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect::<Vec<_>>();
    let mut winner = None;
    let mut loser = None;
    for (token, result) in results {
        match result {
            Ok(page) => winner = Some((token, page)),
            Err(HubError::WorkCapacity(c)) if c.limit == CapacityLimit::WorkStorage => {
                loser = Some(token);
            }
            other => panic!("unexpected capacity result: {other:?}"),
        }
    }
    let (winner_token, winner_page) = winner.expect("one delivery must win the reservation");
    let loser_token = loser.expect("one delivery must lose the reservation");
    assert_eq!(db.delivery_count(), 1);
    assert_eq!(
        db.work_usage_and_aggregate().0,
        WORK_PAYLOAD_CAPACITY_BYTES - HEADROOM_AFTER_FIRST
    );

    store
        .work_ack(
            &winner_token,
            &BriefingAck {
                delivery: winner_page.delivery.unwrap(),
            },
            unix_now(),
        )
        .unwrap();
    let retried = store
        .work_briefing(&loser_token, &BriefingQuery::default(), unix_now())
        .unwrap();
    assert!(retried.complete);
    assert_eq!(db.delivery_count(), 2);
}

fn briefing_sessions_on_one_token_have_independent_cursors(db: &Db) {
    let store = db.open();
    let lead = agent(&*store, 1);
    let now = unix_now();
    let item = store
        .work_start(
            &lead.token,
            &native_start("session-cursors", "Session cursors", "lead-session"),
            now,
        )
        .unwrap()
        .item;
    let query = |subscriber: &str| BriefingQuery {
        subscriber: Some(subscriber.into()),
        ..BriefingQuery::default()
    };
    let first_a = store
        .work_briefing(&lead.token, &query("subscriber-a"), now + 1)
        .unwrap();
    let first_b = store
        .work_briefing(&lead.token, &query("subscriber-b"), now + 1)
        .unwrap();
    assert_eq!(first_a.subscriber.as_deref(), Some("subscriber-a"));
    assert_eq!(first_b.subscriber.as_deref(), Some("subscriber-b"));
    assert_eq!(first_a.from, 0);
    assert_eq!(first_b.from, 0);
    assert_eq!(first_a.through, first_b.through);
    store
        .work_ack(
            &lead.token,
            &BriefingAck {
                delivery: first_a.delivery.clone().unwrap(),
            },
            now + 2,
        )
        .unwrap();

    let mut progress = checkpoint(
        &item.id,
        "session-cursor-progress",
        1,
        "lead-session",
        CheckpointKind::Progress,
        "session cursor event",
    );
    progress.expected_updated_seq = Some(item.updated_seq);
    store
        .work_checkpoint(&lead.token, &progress, now + 3)
        .unwrap();

    let next_a = store
        .work_briefing(&lead.token, &query("subscriber-a"), now + 4)
        .unwrap();
    let next_b = store
        .work_briefing(&lead.token, &query("subscriber-b"), now + 4)
        .unwrap();
    assert_eq!(next_a.from, first_a.through);
    assert_eq!(next_b.from, 0);
    assert_eq!(next_a.through, next_b.through);

    let mut wrong_subscriber = query("subscriber-b");
    wrong_subscriber.delivery = next_a.delivery;
    wrong_subscriber.after = Some(next_a.after);
    wrong_subscriber.through = Some(next_a.through);
    assert_invalid(
        store.work_briefing(&lead.token, &wrong_subscriber, now + 5),
        "unknown briefing delivery",
    );
}

fn lead_credential_events(store: &dyn Store, work_id: &str) -> Vec<serde_json::Value> {
    store
        .events_after(0, 1000)
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == "work_lead_credential" && event.subject == work_id)
        .map(|event| {
            assert!(!event.data.contains("tok_"), "{data}", data = event.data);
            serde_json::from_str(&event.data).unwrap()
        })
        .collect()
}

fn lead_credential_carries_for_the_same_owner_and_session(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let replacement = another_token(&*store, &alice, "replacement");
    let outsider = agent(&*store, 2);
    let now = unix_now();
    let started = store
        .work_start(
            &alice.token,
            &native_start("lead-credential", "lead credential", "live"),
            now,
        )
        .unwrap()
        .item;
    assert_eq!(started.generation, 1);
    assert_eq!(started.lead_agent, "agent1");

    let mut fenced = checkpoint(
        &started.id,
        "fenced-generation",
        2,
        "live",
        CheckpointKind::Progress,
        "too new",
    );
    fenced.expected_updated_seq = Some(started.updated_seq);
    assert_invalid(
        store.work_checkpoint(&replacement.token, &fenced, now + 1),
        "checkpoint generation is fenced; current generation is 1",
    );
    let unchanged = store
        .work_get(&alice.token, &started.id, now + 1)
        .unwrap()
        .unwrap();
    assert_eq!(unchanged.updated_seq, started.updated_seq);
    assert_eq!(unchanged.lead_token, alice.token);
    assert!(lead_credential_events(&*store, &started.id).is_empty());

    let mut carried = checkpoint(
        &started.id,
        "carry-credential",
        1,
        "live",
        CheckpointKind::Progress,
        "same session, new token",
    );
    carried.expected_updated_seq = Some(started.updated_seq);
    let result = store
        .work_checkpoint(&replacement.token, &carried, now + 2)
        .unwrap();
    assert_eq!(result.item.generation, 1);
    assert_eq!(result.item.lead_token, replacement.token);
    assert_eq!(result.item.lead_agent, "replacement");
    assert_eq!(result.item.lead_session, "live");
    let lead = result
        .item
        .participants
        .iter()
        .find(|participant| participant.role == WorkRole::Lead)
        .unwrap();
    assert_eq!(lead.token, replacement.token);
    assert_eq!(lead.agent, "replacement");
    assert_eq!(lead.session, "live");
    let events = lead_credential_events(&*store, &started.id);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["session"], "live");
    assert_eq!(events[0]["previous_agent"], "agent1");
    assert_eq!(events[0]["agent"], "replacement");
    assert_eq!(events[0]["generation"], 1);

    let mut foreign = checkpoint(
        &started.id,
        "other-owner",
        1,
        "live",
        CheckpointKind::Progress,
        "different owner",
    );
    foreign.expected_updated_seq = Some(result.item.updated_seq);
    assert_invalid(
        store.work_checkpoint(&outsider.token, &foreign, now + 3),
        "LEAD_SESSION_MISMATCH",
    );
    let error = store
        .work_checkpoint(&outsider.token, &foreign, now + 3)
        .unwrap_err();
    let envelope = agentscm::hub::error_envelope::from_hub_error(&error);
    assert_eq!(envelope.code, "lead_session_mismatch");
    assert_eq!(envelope.message, "LEAD_SESSION_MISMATCH");
    assert!(!envelope.render().contains(&started.id));
    assert!(!envelope.render().contains("replacement"));
    let after_foreign = store
        .work_get(&alice.token, &started.id, now + 3)
        .unwrap()
        .unwrap();
    assert_eq!(after_foreign.updated_seq, result.item.updated_seq);
    assert_eq!(lead_credential_events(&*store, &started.id).len(), 1);

    let mut other_session = checkpoint(
        &started.id,
        "other-session",
        1,
        "other",
        CheckpointKind::Progress,
        "same owner, different session",
    );
    other_session.expected_updated_seq = Some(result.item.updated_seq);
    let refusal = format!(
        "LEAD_SESSION_MISMATCH: recorded lead agent replacement, session live. Take over with agentscm_start work_id {} takeover_generation 1.",
        started.id
    );
    assert!(!refusal.contains("tok_"));
    assert_invalid(
        store.work_checkpoint(&alice.token, &other_session, now + 4),
        &refusal,
    );
    let after_other = store
        .work_get(&alice.token, &started.id, now + 4)
        .unwrap()
        .unwrap();
    assert_eq!(after_other.updated_seq, result.item.updated_seq);

    let mut touch_start = native_start("touch-credential", "touch credential", "touch");
    touch_start.scope = vec!["docs/**".into()];
    let touch_result = store
        .work_start(&alice.token, &touch_start, now + 5)
        .unwrap();
    assert!(touch_result.created);
    let touch_work = touch_result.item;
    db.sql(&format!(
        "INSERT INTO hub_sessions (token, session, via, created_at, updated_at) VALUES ('{token}', 'touch', '[\"hook:claude\"]', {at}, {at})",
        token = replacement.token,
        at = now + 5,
    ));
    let omitted = store
        .touch_session(
            &replacement.token,
            &agentscm::hub::session::SessionCall {
                session: None,
                via: "mcp".into(),
                task: None,
                paths: vec![],
                deny: false,
                report: true,
            },
            now + 6,
        )
        .unwrap();
    assert!(omitted.lead_notes.is_empty());
    let still = store
        .work_get(&alice.token, &touch_work.id, now + 6)
        .unwrap()
        .unwrap();
    assert_eq!(still.lead_token, alice.token);
    assert_eq!(still.generation, 1);
    assert!(lead_credential_events(&*store, &touch_work.id).is_empty());

    let named = store
        .touch_session(
            &replacement.token,
            &agentscm::hub::session::SessionCall {
                session: Some("touch".into()),
                via: "mcp".into(),
                task: None,
                paths: vec![],
                deny: false,
                report: true,
            },
            now + 7,
        )
        .unwrap();
    assert!(
        named
            .lead_notes
            .iter()
            .any(|note| note.contains(&touch_work.id) && note.contains("agent1"))
    );
    assert!(named.lead_notes.iter().all(|note| !note.contains("tok_")));
    let healed = store
        .work_get(&replacement.token, &touch_work.id, now + 7)
        .unwrap()
        .unwrap();
    assert_eq!(healed.lead_token, replacement.token);
    assert_eq!(healed.lead_agent, "replacement");
    assert_eq!(healed.lead_session, "touch");
    assert_eq!(healed.generation, 1);
    assert!(healed.updated_seq > still.updated_seq);
    assert_eq!(lead_credential_events(&*store, &touch_work.id).len(), 1);

    let mut follow = checkpoint(
        &touch_work.id,
        "after-touch",
        1,
        "touch",
        CheckpointKind::Progress,
        "credential already carried",
    );
    follow.expected_updated_seq = Some(healed.updated_seq);
    store
        .work_checkpoint(&replacement.token, &follow, now + 8)
        .unwrap();
    assert_eq!(lead_credential_events(&*store, &touch_work.id).len(), 1);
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
    legacy_work_binds_checkout_at_explicit_scope_checkpoint,
    concurrent_disjoint_writers_reserve_one_checkout,
    checkout_reservation_follows_write_scope_and_lease,
    pr_links_are_explicit_durable_and_snapshot_compared,
    pr_links_require_trusted_repository_and_current_lead,
    pr_links_fence_stale_updates_and_idempotency_collisions,
    pr_link_receipts_replay_after_takeover_changes_and_removal,
    pr_links_survive_compaction_with_correct_capacity,
    issue_links_survive_compaction_with_correct_capacity,
    pr_link_noops_leave_no_mutation_or_receipt,
    concurrent_pr_link_updates_fence_and_replay,
    scoped_pr_target_and_declared_links_respect_readers_and_scope,
    concurrent_forge_start_has_one_work_and_one_lead,
    native_and_automatic_starts_have_explicit_retry_rules,
    the_overview_lists_newest_work_first_and_pages,
    a_description_is_kept_from_creation_and_read_back,
    authorization_and_claim_projection_keep_old_claims_visible,
    repository_namespaces_fence_work_and_relations,
    intent_provenance_refs_require_exact_same_work_versions_and_replay,
    participants_replays_and_takeovers_are_fenced,
    lead_credential_carries_for_the_same_owner_and_session,
    blocker_metadata_and_restart_are_durable,
    stale_observed_pause_cannot_overwrite_newer_checkpoint,
    forge_issue_ids_are_canonical_positive_decimals,
    concurrent_deliveries_and_acks_are_monotonic_and_retryable,
    compaction_preserves_baselines_and_expires_old_receipts,
    a_reader_past_the_floor_is_not_ended_by_later_compactions,
    checkpoint_rejection_respects_removed_history_without_a_checkpoint_baseline,
    compaction_delete_exception_is_exact_and_updates_remain_prohibited,
    postgres_read_briefings_share_the_repository_maintenance_lock,
    concurrent_delivery_reservations_enforce_capacity_and_roll_back,
    briefing_sessions_on_one_token_have_independent_cursors,
    reservation_migration_backfills_unfinished_work_and_leaves_finished_unstated,
    finish_frees_scope_for_a_new_start_and_pause_keeps_blocking,
    finished_work_refuses_checkpoints_but_replays_the_finish_receipt,
    stale_finished_work_cannot_be_taken_over,
    helper_join_on_finished_work_acquires_nothing,
    unreserved_work_needs_fresh_admission_to_be_taken_over,
    transition_matrix_covers_every_actor_and_kind,
    transition_state_rules_refuse_without_mutation,
    transition_refuses_foreign_read_only_and_unrelated_callers,
    owner_and_admin_act_after_the_lead_token_is_revoked,
    release_alone_leaves_no_outcome_and_frees_the_scope,
    old_session_after_release_is_fenced_and_not_reacquired,
    concurrent_release_checkpoint_and_reopen_have_one_winner,
    transition_retries_replay_after_later_transitions,
    reopen_conflicts_on_overlap_and_fences_the_old_session,
    responded_request_stays_responded_after_release,
    release_succeeds_at_payload_quota_and_retain_refuses,
    compaction_runs_after_transition_events_exist,
    abandoned_work_is_not_a_reported_completion,
    cleanup_succeeds_for_a_token_with_more_work_than_the_announce_bound,
    a_helper_with_many_work_cannot_block_the_owners_release,
    finish_checkpoint_cleans_up_like_a_terminal_transition,
    finish_at_payload_quota_succeeds_in_its_cleanup,
    an_exact_finish_replay_repeats_no_release,
    released_work_resumes_in_any_state_and_refuses_reports_until_then,
    resuming_released_work_conflicts_on_overlap_without_mutation,
    reopen_by_another_session_retargets_open_requests,
    resuming_released_work_retargets_requests_only_when_the_lead_changes,
    pause_and_handover_keep_a_retained_reservation,
    requests_that_propose_ended_work_are_marked_released_too,
    read_only_transition_on_an_unknown_id_is_unauthorized_in_both_stores,
    a_paused_item_frees_its_session_for_another_goal,
    an_idle_lease_lapses_and_the_next_admission_clears_it,
    lead_activity_renews_the_lease_without_reviving_it,
    every_basis_lapses_and_retain_is_capped,
    a_gap_in_the_clock_grants_one_lease_of_grace,
    lease_migration_starts_existing_reservations_now,
    release_one_of_three,
    an_ask_lapses_when_its_work_releases_the_file,
    an_ask_lapses_when_release_paths_frees_the_file,
    release_paths_is_for_the_lead_and_the_owner_and_names_what_it_refuses,
    release_paths_never_takes_another_works_file,
    release_paths_releases_a_directory_entry_exactly,
    finished_paths_follow_the_scope_and_never_change_admission,
    finished_paths_survive_a_carry_and_a_resume_but_not_another_lead,
    advisory_start_checkpoint_and_reopen_admit_overlap_and_notify_peers,
    work_overlap_retire_migration_drops_table_trigger_and_column,
    finished_paths_clear_when_another_session_of_the_owner_takes_over,
);

fn finished_paths_clear_when_another_session_of_the_owner_takes_over(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let now = unix_now();
    let started = store
        .work_start(&alice.token, &native_start("fin", "finished", "live"), now)
        .unwrap()
        .item;
    let mut report = checkpoint(
        &started.id,
        "report",
        1,
        "live",
        CheckpointKind::Handover,
        "p",
    );
    report.expected_updated_seq = Some(started.updated_seq);
    report.finished_paths = Some(vec!["src/**".into()]);
    let handed = store
        .work_checkpoint(&alice.token, &report, now + 1)
        .unwrap()
        .item;
    assert_eq!(handed.finished_paths, ["src/"]);
    let taken = store
        .work_start(
            &alice.token,
            &takeover(&started.id, "other", Some(handed.generation)),
            now + 2,
        )
        .unwrap();
    assert!(taken.took_over, "{:?}", taken.conflict);
    assert!(taken.item.finished_paths.is_empty());
}

fn finished_paths_survive_a_carry_and_a_resume_but_not_another_lead(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let replacement = another_token(&*store, &alice, "replacement");
    let successor = agent(&*store, 2);
    let now = unix_now();
    let started = store
        .work_start(&alice.token, &native_start("fin", "finished", "live"), now)
        .unwrap()
        .item;
    let step = |token: &str, op: &str, generation: i64, kind: CheckpointKind, seq: i64| {
        let mut request = checkpoint(&started.id, op, generation, "live", kind, "step");
        request.expected_updated_seq = Some(seq);
        store
            .work_checkpoint(token, &request, now + 1)
            .unwrap()
            .item
    };
    let mut report = checkpoint(
        &started.id,
        "report",
        1,
        "live",
        CheckpointKind::Progress,
        "p",
    );
    report.expected_updated_seq = Some(started.updated_seq);
    report.finished_paths = Some(vec!["src/**".into()]);
    let reported = store
        .work_checkpoint(&alice.token, &report, now + 1)
        .unwrap()
        .item;
    assert_eq!(reported.finished_paths, ["src/"]);
    // The same session on a new token is still the lead: the report stays.
    let carried = step(
        &replacement.token,
        "carry",
        1,
        CheckpointKind::Progress,
        reported.updated_seq,
    );
    assert_eq!(carried.lead_token, replacement.token);
    assert_eq!(carried.finished_paths, ["src/"]);
    // The same session resuming its own handed-over Work keeps it too.
    let handed = step(
        &replacement.token,
        "hand",
        1,
        CheckpointKind::Handover,
        carried.updated_seq,
    );
    let resumed = store
        .work_start(
            &replacement.token,
            &takeover(&started.id, "live", Some(1)),
            now + 2,
        )
        .unwrap();
    assert!(resumed.took_over, "{:?}", resumed.conflict);
    assert_eq!(resumed.item.finished_paths, ["src/"]);
    assert!(handed.generation < resumed.item.generation);
    // Another owner's session does not inherit the old lead's report, even under the same label.
    let handed = step(
        &replacement.token,
        "hand2",
        resumed.item.generation,
        CheckpointKind::Handover,
        resumed.item.updated_seq,
    );
    let taken = store
        .work_start(
            &successor.token,
            &takeover(&started.id, "live", Some(handed.generation)),
            now + 3,
        )
        .unwrap();
    assert!(taken.took_over, "{:?}", taken.conflict);
    assert!(taken.item.finished_paths.is_empty());
}

fn pr_link_update(item: &agentscm::hub::work::WorkItem, operation_id: &str) -> WorkPrLinkUpdate {
    WorkPrLinkUpdate {
        work_id: item.id.clone(),
        operation_id: operation_id.into(),
        generation: item.generation,
        session: item.lead_session.clone(),
        expected_updated_seq: item.updated_seq,
        link: Some(WorkPrLinkTarget {
            repository_id: REPOSITORY_ID,
            number: 17,
            head_sha: "a".repeat(40),
        }),
    }
}

fn pr_links_are_explicit_durable_and_snapshot_compared(db: &Db) {
    let store = db.open();
    let now = unix_now();
    let lead = agent(&*store, 1);
    let item = store
        .work_start(
            &lead.token,
            &native_start("pr-link", "Explicit PR", "lead"),
            now,
        )
        .unwrap()
        .item;
    assert!(
        store
            .work_pr_link_get(&lead.token, &item.id, &WorkPrLinkQuery::default(), now)
            .unwrap()
            .unwrap()
            .link
            .is_none()
    );
    let update = pr_link_update(&item, "link-first");
    let result = store
        .work_pr_link_set(&lead.token, &update, now + 1)
        .unwrap();
    let retained = result.view.link.as_ref().unwrap();
    assert_eq!(retained.author, lead.owner);
    assert_eq!(retained.token, lead.token);
    assert_eq!(retained.linked_at, now + 1);
    assert_eq!(retained.event_seq, result.receipt.event_seq);
    assert_eq!(retained.target, update.link.clone().unwrap());
    let events = store.events_after(item.updated_seq, 20).unwrap();
    let event = events
        .iter()
        .find(|event| event.kind == "work_pr_link")
        .unwrap();
    let data: serde_json::Value = serde_json::from_str(&event.data).unwrap();
    assert_eq!(data["operation"], "pr_link_set");
    assert_eq!(data["relation"]["head_sha"], "a".repeat(40));
    let preview_query = CatchupPreviewQuery {
        subscriber: "human".into(),
    };
    let before = store
        .work_catchup_preview(&lead.token, &preview_query, now + 2)
        .unwrap();
    let page = store
        .work_catchup(&lead.token, &CatchupQuery::default(), now + 2)
        .unwrap();
    assert!(
        page.work_events
            .iter()
            .any(|event| event.kind == "work_pr_link" && event.seq == result.receipt.event_seq)
    );
    let query = WorkPrLinkQuery {
        expected_updated_seq: Some(item.updated_seq),
        expected_head: Some("b".repeat(40)),
    };
    let current = store
        .work_pr_link_get(&lead.token, &item.id, &query, now + 2)
        .unwrap()
        .unwrap();
    assert_eq!(current.snapshot_status, WorkPrSnapshotStatus::WorkChanged);
    assert_eq!(current.head_status, WorkPrHeadStatus::DiffersFromLink);
    let after = store
        .work_catchup_preview(&lead.token, &preview_query, now + 2)
        .unwrap();
    assert_eq!(before.event_ack, after.event_ack);
    assert_eq!(after.event_ack, 0);
    let exact = WorkPrLinkQuery {
        expected_updated_seq: Some(result.view.updated_seq),
        expected_head: Some("a".repeat(40)),
    };
    let reopened = db
        .open()
        .work_pr_link_get(&lead.token, &item.id, &exact, now + 3)
        .unwrap()
        .unwrap();
    assert_eq!(reopened.snapshot_status, WorkPrSnapshotStatus::MatchesWork);
    assert_eq!(reopened.head_status, WorkPrHeadStatus::MatchesLink);
    assert_eq!(reopened.link, result.view.link);
}

fn pr_links_require_trusted_repository_and_current_lead(db: &Db) {
    let store = db.open();
    let now = unix_now();
    let lead = agent(&*store, 1);
    let item = store
        .work_start(
            &lead.token,
            &native_start("pr-auth", "PR authorization", "lead"),
            now,
        )
        .unwrap()
        .item;
    let update = pr_link_update(&item, "link-auth");
    let reader = agent_with(
        &*store,
        AgentSpec {
            provider: "github",
            host: "github.com",
            user_id: 2,
            repository: REPO,
            repository_id: Some(REPOSITORY_ID),
            read_only: true,
            ttl: TTL,
        },
    );
    assert!(
        store
            .work_pr_link_get(&reader.token, &item.id, &WorkPrLinkQuery::default(), now)
            .unwrap()
            .is_some()
    );
    assert!(matches!(
        store.work_pr_link_set(&reader.token, &update, now),
        Err(HubError::Unauthorized)
    ));
    let other = agent(&*store, 3);
    assert_invalid(
        store.work_pr_link_set(&other.token, &update, now),
        "only the current Work owner and lead session may change a PR link",
    );
    let wrong = agent_with(
        &*store,
        AgentSpec {
            provider: "github",
            host: "github.com",
            user_id: 4,
            repository: REPO,
            repository_id: Some(REPOSITORY_ID + 1),
            read_only: false,
            ttl: TTL,
        },
    );
    assert!(
        store
            .work_pr_link_get(&wrong.token, &item.id, &WorkPrLinkQuery::default(), now)
            .unwrap()
            .is_none()
    );
    assert_invalid(
        store.work_pr_link_set(&wrong.token, &update, now),
        "unknown work item",
    );
    let mut wrong_target = update.clone();
    wrong_target.link.as_mut().unwrap().repository_id += 1;
    assert_invalid(
        store.work_pr_link_set(&lead.token, &wrong_target, now),
        "PR link repository_id is outside the authorized Work repository",
    );
    let unbound = agent_with(
        &*store,
        AgentSpec {
            provider: "github",
            host: "github.com",
            user_id: 5,
            repository: REPO,
            repository_id: None,
            read_only: false,
            ttl: TTL,
        },
    );
    let mut unbound_start = native_start("unbound", "Missing identity", "unbound");
    unbound_start.scope.clear();
    let unbound_item = store
        .work_start(&unbound.token, &unbound_start, now)
        .unwrap()
        .item;
    assert_invalid(
        store.work_pr_link_get(
            &unbound.token,
            &unbound_item.id,
            &WorkPrLinkQuery::default(),
            now,
        ),
        "PR relationships require a trusted stable repository ID",
    );
    assert_invalid(
        store.work_pr_link_set(
            &unbound.token,
            &pr_link_update(&unbound_item, "unbound-link"),
            now,
        ),
        "PR relationships require a trusted stable repository ID",
    );
    let first = store
        .work_pr_link_set(&lead.token, &update, now + 1)
        .unwrap();
    assert!(
        store
            .work_pr_link_get(
                &reader.token,
                &item.id,
                &WorkPrLinkQuery::default(),
                now + 1
            )
            .unwrap()
            .unwrap()
            .link
            .is_some()
    );
    let successor = agent(&*store, 6);
    tick(&*store, now, now + LEASE + 2);
    let taken = store
        .work_start(
            &successor.token,
            &takeover(&item.id, "successor", Some(1)),
            now + LEASE + 2,
        )
        .unwrap();
    assert!(taken.took_over);
    let after_takeover = store
        .work_pr_link_get(
            &successor.token,
            &item.id,
            &WorkPrLinkQuery::default(),
            now + LEASE + 3,
        )
        .unwrap()
        .unwrap();
    assert_eq!(after_takeover.generation, 2);
    assert_eq!(after_takeover.link, first.view.link);
    let original_link = after_takeover.link.as_ref().unwrap();
    assert_eq!(original_link.author, lead.owner);
    assert_eq!(original_link.token, lead.token);
    assert_eq!(original_link.session, "lead");
    assert_eq!(original_link.generation, 1);
    assert_eq!(original_link.linked_at, now + 1);
    assert_eq!(original_link.event_seq, first.receipt.event_seq);
    let replayed = store
        .work_pr_link_set(&lead.token, &update, now + LEASE + 3)
        .unwrap();
    assert!(replayed.receipt.replayed);
    assert_eq!(replayed.receipt.generation, 1);
    assert_eq!(replayed.receipt.event_seq, first.receipt.event_seq);
    assert_eq!(replayed.view, after_takeover);
    let mut old_lead_new_operation = update.clone();
    old_lead_new_operation.operation_id = "old-lead-new-operation".into();
    assert_invalid(
        store.work_pr_link_set(&lead.token, &old_lead_new_operation, now + LEASE + 3),
        "PR link generation is fenced",
    );
    let mut removal = pr_link_update(&taken.item, "successor-remove");
    removal.link = None;
    let removed = store
        .work_pr_link_set(&successor.token, &removal, now + LEASE + 3)
        .unwrap();
    assert!(removed.view.link.is_none());
    assert!(removed.view.updated_seq > first.view.updated_seq);
}

fn pr_links_fence_stale_updates_and_idempotency_collisions(db: &Db) {
    let store = db.open();
    let now = unix_now();
    let lead = agent(&*store, 1);
    let item = store
        .work_start(
            &lead.token,
            &native_start("pr-fence", "PR fencing", "lead"),
            now,
        )
        .unwrap()
        .item;
    let update = pr_link_update(&item, "link-fence");
    let first = store
        .work_pr_link_set(&lead.token, &update, now + 1)
        .unwrap();
    let replay = store
        .work_pr_link_set(&lead.token, &update, now + 2)
        .unwrap();
    assert!(replay.receipt.replayed);
    assert_eq!(replay.receipt.event_seq, first.receipt.event_seq);
    assert_eq!(work_event_count(&*store, "work_pr_link"), 1);
    let mut conflict = update.clone();
    conflict.link.as_mut().unwrap().number += 1;
    assert_invalid(
        store.work_pr_link_set(&lead.token, &conflict, now + 2),
        "operation_id was already used for another request",
    );
    conflict.operation_id = "stale".into();
    assert_invalid(
        store.work_pr_link_set(&lead.token, &conflict, now + 2),
        "PR link receipt expired or Work changed",
    );
    conflict.expected_updated_seq = first.view.updated_seq;
    conflict.generation += 1;
    assert_invalid(
        store.work_pr_link_set(&lead.token, &conflict, now + 2),
        "PR link generation is fenced",
    );
    let mut cp = checkpoint(
        &item.id,
        "link-fence",
        item.generation,
        "lead",
        CheckpointKind::Progress,
        "progress",
    );
    cp.expected_updated_seq = Some(first.view.updated_seq);
    assert_invalid(
        store.work_checkpoint(&lead.token, &cp, now + 2),
        "checkpoint operation_id was already used for another request",
    );
    cp.operation_id = "checkpoint-key".into();
    let progress = store.work_checkpoint(&lead.token, &cp, now + 2).unwrap();
    let mut second = pr_link_update(&progress.item, "checkpoint-key");
    assert_invalid(
        store.work_pr_link_set(&lead.token, &second, now + 3),
        "operation_id was already used for another request",
    );
    second.operation_id = "new-head".into();
    second.link.as_mut().unwrap().head_sha = "b".repeat(40);
    let updated = store
        .work_pr_link_set(&lead.token, &second, now + 3)
        .unwrap();
    assert_eq!(
        updated.view.link.as_ref().unwrap().target.head_sha,
        "b".repeat(40)
    );
    let old_replay = store
        .work_pr_link_set(&lead.token, &update, now + 4)
        .unwrap();
    assert_eq!(old_replay.view.link, updated.view.link);
    assert_eq!(old_replay.receipt.event_seq, first.receipt.event_seq);
    let mut removal = second.clone();
    removal.operation_id = "remove".into();
    removal.expected_updated_seq = updated.view.updated_seq;
    removal.link = None;
    let removed = store
        .work_pr_link_set(&lead.token, &removal, now + 4)
        .unwrap();
    assert!(removed.view.link.is_none());
    assert!(
        store
            .work_pr_link_set(&lead.token, &removal, now + 5)
            .unwrap()
            .receipt
            .replayed
    );
    let event = store
        .events_after(updated.view.updated_seq, 10)
        .unwrap()
        .into_iter()
        .find(|e| e.kind == "work_pr_link")
        .unwrap();
    let data: serde_json::Value = serde_json::from_str(&event.data).unwrap();
    assert_eq!(data["operation"], "pr_link_remove");
    assert!(data["relation"].is_null());
}

fn pr_links_survive_compaction_with_correct_capacity(db: &Db) {
    let store = db.open();
    let now = unix_now();
    let old = now - 3 * 86_400;
    let lead = agent(&*store, 1);
    let item = store
        .work_start(
            &lead.token,
            &native_start("pr-retain", "PR retention", "lead"),
            old,
        )
        .unwrap()
        .item;
    let update = pr_link_update(&item, "retained-link");
    let linked = store
        .work_pr_link_set(&lead.token, &update, old + 1)
        .unwrap();
    let mut cp = checkpoint(
        &item.id,
        "retained-progress",
        1,
        "lead",
        CheckpointKind::Progress,
        "new baseline",
    );
    cp.expected_updated_seq = Some(linked.view.updated_seq);
    let progress = store.work_checkpoint(&lead.token, &cp, old + 2).unwrap();
    let (charged, aggregate) = db.work_usage_and_aggregate();
    assert_eq!(charged, aggregate);
    let scope = WorkRepositoryScope {
        provider: "github".into(),
        host: "github.com".into(),
        repository: REPO.into(),
        repository_id: Some(REPOSITORY_ID),
    };
    store
        .work_compact(&scope, now - 2 * 86_400, true, now)
        .unwrap();
    let current = store
        .work_pr_link_get(&lead.token, &item.id, &WorkPrLinkQuery::default(), now)
        .unwrap()
        .unwrap();
    assert_eq!(current.link, linked.view.link);
    assert_eq!(current.updated_seq, progress.item.updated_seq);
    assert!(
        !store
            .events_after(0, 100)
            .unwrap()
            .iter()
            .any(|e| e.seq == linked.receipt.event_seq)
    );
    assert_invalid(
        store.work_pr_link_set(&lead.token, &update, now),
        "PR link receipt expired or Work changed",
    );
    let (charged, aggregate) = db.work_usage_and_aggregate();
    assert_eq!(charged, aggregate);
    let mut removal = pr_link_update(&progress.item, "retained-remove");
    removal.link = None;
    store.work_pr_link_set(&lead.token, &removal, now).unwrap();
    let (charged, aggregate) = db.work_usage_and_aggregate();
    assert_eq!(charged, aggregate);
}

fn pr_link_noops_leave_no_mutation_or_receipt(db: &Db) {
    let store = db.open();
    let now = unix_now();
    let lead = agent(&*store, 1);
    let item = store
        .work_start(
            &lead.token,
            &native_start("pr-noop", "PR no-op", "lead"),
            now,
        )
        .unwrap()
        .item;
    let mut update = pr_link_update(&item, "noop-absent");
    update.link = None;
    let before_event = store.latest_event_seq().unwrap();
    let before_usage = db.work_usage_and_aggregate();
    assert_invalid(
        store.work_pr_link_set(&lead.token, &update, now + 1),
        "PR relationship is unchanged",
    );
    assert_eq!(store.latest_event_seq().unwrap(), before_event);
    assert_eq!(
        store.work_get(&lead.token, &item.id, now).unwrap().unwrap(),
        item
    );
    assert_eq!(db.work_usage_and_aggregate(), before_usage);

    // A rejected operation key has no receipt and remains usable for a real change.
    update.link = pr_link_update(&item, "unused").link;
    let linked = store
        .work_pr_link_set(&lead.token, &update, now + 2)
        .unwrap();
    assert!(!linked.receipt.replayed);
    let current_item = store
        .work_get(&lead.token, &item.id, now + 2)
        .unwrap()
        .unwrap();
    let before_event = store.latest_event_seq().unwrap();
    let before_usage = db.work_usage_and_aggregate();
    let mut repeated = update.clone();
    repeated.operation_id = "noop-present".into();
    repeated.expected_updated_seq = linked.view.updated_seq;
    assert_invalid(
        store.work_pr_link_set(&lead.token, &repeated, now + 3),
        "PR relationship is unchanged",
    );
    assert_eq!(store.latest_event_seq().unwrap(), before_event);
    assert_eq!(
        store
            .work_get(&lead.token, &item.id, now + 2)
            .unwrap()
            .unwrap(),
        current_item
    );
    assert_eq!(db.work_usage_and_aggregate(), before_usage);

    let replay = store
        .work_pr_link_set(&lead.token, &update, now + 3)
        .unwrap();
    assert!(replay.receipt.replayed);
    assert_eq!(replay.receipt.event_seq, linked.receipt.event_seq);
    repeated.link.as_mut().unwrap().number += 1;
    assert!(
        !store
            .work_pr_link_set(&lead.token, &repeated, now + 4)
            .unwrap()
            .receipt
            .replayed
    );
}

fn concurrent_pr_link_updates_fence_and_replay(db: &Db) {
    let store = db.open();
    let now = unix_now();
    let lead = agent(&*store, 1);
    let item = store
        .work_start(
            &lead.token,
            &native_start("pr-race", "Concurrent PR links", "lead"),
            now,
        )
        .unwrap()
        .item;
    let first = pr_link_update(&item, "racing-first");
    let mut second = pr_link_update(&item, "racing-second");
    second.link.as_mut().unwrap().number += 1;
    let barrier = Arc::new(Barrier::new(2));
    let handles = [first, second]
        .into_iter()
        .zip([db.open(), db.open()])
        .map(|(update, connection)| {
            let barrier = barrier.clone();
            let token = lead.token.clone();
            thread::spawn(move || {
                barrier.wait();
                connection.work_pr_link_set(&token, &update, now + 1)
            })
        })
        .collect::<Vec<_>>();
    let results = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(results.iter().filter(|result| matches!(result, Err(HubError::Invalid(message)) if message == "PR link receipt expired or Work changed")).count(), 1);
    let winner = results.into_iter().find_map(Result::ok).unwrap();
    assert_eq!(work_event_count(&*store, "work_pr_link"), 1);
    let current_item = store
        .work_get(&lead.token, &item.id, now + 1)
        .unwrap()
        .unwrap();
    assert_eq!(current_item.updated_seq, winner.view.updated_seq);

    let mut identical = pr_link_update(&current_item, "racing-same-operation");
    identical.link.as_mut().unwrap().head_sha = "b".repeat(40);
    let barrier = Arc::new(Barrier::new(2));
    let handles = [db.open(), db.open()]
        .into_iter()
        .map(|connection| {
            let barrier = barrier.clone();
            let token = lead.token.clone();
            let update = identical.clone();
            thread::spawn(move || {
                barrier.wait();
                connection.work_pr_link_set(&token, &update, now + 2)
            })
        })
        .collect::<Vec<_>>();
    let results = handles
        .into_iter()
        .map(|handle| handle.join().unwrap().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(results[0].receipt.event_seq, results[1].receipt.event_seq);
    assert_eq!(
        results[0].receipt.operation_id,
        results[1].receipt.operation_id
    );
    assert_eq!(results[0].view, results[1].view);
    assert_eq!(
        results
            .iter()
            .filter(|result| result.receipt.replayed)
            .count(),
        1
    );
    assert_eq!(work_event_count(&*store, "work_pr_link"), 2);
    let (charged, aggregate) = db.work_usage_and_aggregate();
    assert_eq!(charged, aggregate);
}

fn pr_link_receipts_replay_after_takeover_changes_and_removal(db: &Db) {
    let store = db.open();
    let now = unix_now();
    let lead = agent(&*store, 1);
    let item = store
        .work_start(
            &lead.token,
            &native_start(
                "pr-replay-takeover",
                "PR replay after takeover",
                "original-session",
            ),
            now,
        )
        .unwrap()
        .item;
    let original_request = pr_link_update(&item, "original-link");
    let original = store
        .work_pr_link_set(&lead.token, &original_request, now + 1)
        .unwrap();
    let successor = agent(&*store, 2);
    let takeover_at = now + LEASE + 2;
    tick(&*store, now, takeover_at);
    let taken = store
        .work_start(
            &successor.token,
            &takeover(&item.id, "successor-session", Some(1)),
            takeover_at,
        )
        .unwrap();
    assert!(taken.took_over);
    let verify_original_replay = |expected_link: Option<agentscm::hub::work_links::WorkPrLink>,
                                  expected_updated_seq: i64,
                                  replay_at: i64| {
        let before_seq = store.latest_event_seq().unwrap();
        let before_usage = db.work_usage_and_aggregate();
        let replay = store
            .work_pr_link_set(&lead.token, &original_request, replay_at)
            .unwrap();
        assert!(replay.receipt.replayed);
        assert_eq!(replay.receipt.work_id, original.receipt.work_id);
        assert_eq!(replay.receipt.operation_id, original.receipt.operation_id);
        assert_eq!(replay.receipt.event_seq, original.receipt.event_seq);
        assert_eq!(replay.receipt.generation, 1);
        assert_eq!(replay.view.generation, 2);
        assert_eq!(replay.view.updated_seq, expected_updated_seq);
        assert_eq!(replay.view.link, expected_link);
        assert_eq!(store.latest_event_seq().unwrap(), before_seq);
        assert_eq!(db.work_usage_and_aggregate(), before_usage);
    };
    verify_original_replay(
        original.view.link.clone(),
        taken.item.updated_seq,
        takeover_at + 1,
    );

    // Exact content alone is insufficient: the committing token must still be valid.
    let same_owner_other_token = another_token(&*store, &lead, "another-original-owner-token");
    for token in [&same_owner_other_token.token, &successor.token] {
        assert_invalid(
            store.work_pr_link_set(token, &original_request, takeover_at + 1),
            "only the current Work owner and lead session may change a PR link",
        );
    }
    let mut wrong_session = original_request.clone();
    wrong_session.session = "unrelated-session".into();
    assert_invalid(
        store.work_pr_link_set(&lead.token, &wrong_session, takeover_at + 1),
        "operation_id was already used for another request",
    );
    let mut wrong_target = original_request.clone();
    wrong_target.link.as_mut().unwrap().repository_id += 1;
    assert_invalid(
        store.work_pr_link_set(&lead.token, &wrong_target, takeover_at + 1),
        "operation_id was already used for another request",
    );
    let mut old_lead_new_operation = original_request.clone();
    old_lead_new_operation.operation_id = "old-lead-new-key".into();
    assert_invalid(
        store.work_pr_link_set(&lead.token, &old_lead_new_operation, takeover_at + 1),
        "PR link generation is fenced",
    );
    assert!(matches!(
        store.work_pr_link_set(&lead.token, &original_request, lead.expires_at),
        Err(HubError::Unauthorized)
    ));

    let mut changed_request = pr_link_update(&taken.item, "successor-change-link");
    changed_request.link.as_mut().unwrap().head_sha = "b".repeat(40);
    let changed = store
        .work_pr_link_set(&successor.token, &changed_request, takeover_at + 2)
        .unwrap();
    verify_original_replay(
        changed.view.link.clone(),
        changed.view.updated_seq,
        takeover_at + 3,
    );

    let mut remove_request = changed_request.clone();
    remove_request.operation_id = "successor-remove-link".into();
    remove_request.expected_updated_seq = changed.view.updated_seq;
    remove_request.link = None;
    let removed = store
        .work_pr_link_set(&successor.token, &remove_request, takeover_at + 3)
        .unwrap();
    verify_original_replay(None, removed.view.updated_seq, takeover_at + 4);

    let reader = agent_with(
        &*store,
        AgentSpec {
            provider: "github",
            host: "github.com",
            user_id: 3,
            repository: REPO,
            repository_id: Some(REPOSITORY_ID),
            read_only: true,
            ttl: TTL,
        },
    );
    assert!(matches!(
        store.work_pr_link_set(&reader.token, &original_request, takeover_at + 4),
        Err(HubError::Unauthorized)
    ));
    assert!(store.revoke_agent_token(&lead.token).unwrap());
    assert!(matches!(
        store.work_pr_link_set(&lead.token, &original_request, takeover_at + 4),
        Err(HubError::Unauthorized)
    ));
}

fn scoped_pr_target_and_declared_links_respect_readers_and_scope(db: &Db) {
    let store = db.open();
    let now = unix_now();
    let lead = agent(&*store, 1);
    let other_repo = agent_with(
        &*store,
        AgentSpec {
            provider: "github",
            host: "github.com",
            user_id: 2,
            repository: "acme/other",
            repository_id: Some(REPOSITORY_ID + 1),
            read_only: false,
            ttl: TTL,
        },
    );
    let person_user = user_of(&*store, &lead);
    let mut disabled_user = person_user.clone();
    disabled_user.disabled = true;

    let item = store
        .work_start(
            &lead.token,
            &native_start("scoped-links", "Scoped links", "lead"),
            now,
        )
        .unwrap()
        .item;

    let token_reader = WorkLifecycleReader::Token(&lead.token);
    let person_reader = WorkLifecycleReader::Person {
        owner: &person_user,
        repository: REPO,
        repository_id: REPOSITORY_ID,
    };
    let disabled_reader = WorkLifecycleReader::Person {
        owner: &disabled_user,
        repository: REPO,
        repository_id: REPOSITORY_ID,
    };
    let foreign_token = WorkLifecycleReader::Token(&other_repo.token);
    let foreign_person = WorkLifecycleReader::Person {
        owner: &person_user,
        repository: "acme/other",
        repository_id: REPOSITORY_ID + 1,
    };

    // Before any links are recorded: PR target is None, declared links is Some([]).
    for reader in [&token_reader, &person_reader] {
        assert_eq!(
            store.work_pr_target_scoped(reader, &item.id, now).unwrap(),
            None
        );
        assert_eq!(
            store
                .work_declared_links_scoped(reader, &item.id, now)
                .unwrap(),
            Some(Vec::new())
        );
        assert_eq!(
            store
                .work_pr_target_scoped(reader, "wrk_00000000000000000000000000000000", now)
                .unwrap(),
            None
        );
        assert_eq!(
            store
                .work_declared_links_scoped(reader, "wrk_00000000000000000000000000000000", now)
                .unwrap(),
            None
        );
    }
    for reader in [&foreign_token, &foreign_person] {
        assert_eq!(
            store.work_pr_target_scoped(reader, &item.id, now).unwrap(),
            None
        );
        assert_eq!(
            store
                .work_declared_links_scoped(reader, &item.id, now)
                .unwrap(),
            None
        );
    }
    assert!(matches!(
        store.work_pr_target_scoped(&disabled_reader, &item.id, now),
        Err(HubError::Unauthorized)
    ));
    assert!(matches!(
        store.work_declared_links_scoped(&disabled_reader, &item.id, now),
        Err(HubError::Unauthorized)
    ));

    // Set both an asserted PR link and declared PR links.
    let link_update = pr_link_update(&item, "scoped-link-set");
    let expected_pr = link_update.link.clone().unwrap();
    let linked = store
        .work_pr_link_set(&lead.token, &link_update, now + 1)
        .unwrap();
    let declared_a = WorkPrLinkTarget {
        repository_id: REPOSITORY_ID,
        number: 51,
        head_sha: "b".repeat(40),
    };
    let declared_b = WorkPrLinkTarget {
        repository_id: REPOSITORY_ID,
        number: 52,
        head_sha: "c".repeat(40),
    };
    let declared = store
        .work_declarations_set(
            &lead.token,
            &WorkDeclarationsUpdate {
                work_id: item.id.clone(),
                operation_id: "scoped-decl-set".into(),
                generation: linked.view.generation,
                session: "lead".into(),
                expected_updated_seq: linked.view.updated_seq,
                declarations: WorkDeclarations {
                    links: vec![
                        DeclaredPrLink {
                            id: "second".into(),
                            target: declared_b.clone(),
                        },
                        DeclaredPrLink {
                            id: "first".into(),
                            target: declared_a.clone(),
                        },
                    ],
                    prerequisites: Vec::new(),
                },
            },
            now + 2,
        )
        .unwrap();

    for reader in [&token_reader, &person_reader] {
        assert_eq!(
            store
                .work_pr_target_scoped(reader, &item.id, now + 2)
                .unwrap(),
            Some(expected_pr.clone())
        );
        // WorkDeclarations normalizes links sorted by id ("first" then "second").
        assert_eq!(
            store
                .work_declared_links_scoped(reader, &item.id, now + 2)
                .unwrap(),
            Some(vec![declared_a.clone(), declared_b.clone()])
        );
    }
    for reader in [&foreign_token, &foreign_person] {
        assert_eq!(
            store
                .work_pr_target_scoped(reader, &item.id, now + 2)
                .unwrap(),
            None
        );
        assert_eq!(
            store
                .work_declared_links_scoped(reader, &item.id, now + 2)
                .unwrap(),
            None
        );
    }

    // Removing the PR link clears work_pr_target_scoped while leaving declared links intact.
    let mut remove = link_update;
    remove.operation_id = "scoped-link-remove".into();
    remove.expected_updated_seq = declared.view.updated_seq;
    remove.link = None;
    store
        .work_pr_link_set(&lead.token, &remove, now + 3)
        .unwrap();
    assert_eq!(
        store
            .work_pr_target_scoped(&token_reader, &item.id, now + 3)
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .work_declared_links_scoped(&person_reader, &item.id, now + 3)
            .unwrap(),
        Some(vec![declared_a, declared_b])
    );
}

fn checkpoint_rejection_respects_removed_history_without_a_checkpoint_baseline(db: &Db) {
    let store = db.open();
    let lead = agent(&*store, 1);
    let now = unix_now();
    let old = now - 200_000;
    let started = store
        .work_start(
            &lead.token,
            &native_start(
                "removed-checkpoint",
                "Removed checkpoint",
                "retention-session",
            ),
            old,
        )
        .unwrap()
        .item;
    let mut request = checkpoint(
        &started.id,
        "removed-operation",
        1,
        "retention-session",
        CheckpointKind::Progress,
        "Committed operation whose receipt expires",
    );
    request.expected_updated_seq = Some(started.updated_seq);
    let committed = store
        .work_checkpoint(&lead.token, &request, old + 1)
        .unwrap();
    // Keep a PR-link baseline, so no retained checkpoint snapshot can reveal the
    // missing operation. Only the durable event floor proves history is incomplete.
    let linked = store
        .work_pr_link_set(
            &lead.token,
            &pr_link_update(&committed.item, "retention-pr-baseline"),
            old + 2,
        )
        .unwrap();
    let mut recent = request.clone();
    recent.operation_id = "recent-operation".into();
    recent.expected_updated_seq = Some(linked.view.updated_seq);
    let current = store
        .work_checkpoint(&lead.token, &recent, now - 1)
        .unwrap();
    let scope = WorkRepositoryScope {
        provider: "github".into(),
        host: "github.com".into(),
        repository: REPO.into(),
        repository_id: Some(REPOSITORY_ID),
    };
    let compacted = store.work_compact(&scope, now - 86_400, true, now).unwrap();
    // Checkpoints and PR-link changes share the operation receipt table. Both
    // old receipts expire, while the PR-link version is retained as the baseline.
    assert_eq!(compacted.deleted_operations, 2);
    assert_eq!(compacted.deleted_versions, 2);
    assert_eq!(compacted.retention_floor, linked.receipt.event_seq);
    assert_invalid(
        store.work_checkpoint(&lead.token, &request, now),
        &format!(
            "checkpoint receipt expired or work changed; current updated_seq is {}",
            current.item.updated_seq
        ),
    );
    let mut uncommitted = recent.clone();
    uncommitted.operation_id = "never-committed-after-baseline".into();
    assert!(
        matches!(store.work_checkpoint(&lead.token, &uncommitted, now),
        Err(HubError::WorkCheckpointSequenceConflict { current_seq }) if current_seq == current.item.updated_seq)
    );
    assert!(
        store
            .work_checkpoint(&lead.token, &recent, now)
            .unwrap()
            .receipt
            .replayed
    );
    assert_eq!(
        store
            .work_get(&lead.token, &started.id, now)
            .unwrap()
            .unwrap()
            .updated_seq,
        current.item.updated_seq
    );
}

fn lead_checkpoint(
    store: &dyn Store,
    who: &Agent,
    item: &agentscm::hub::work::WorkItem,
    operation_id: &str,
    session: &str,
    kind: CheckpointKind,
    now: i64,
) -> agentscm::hub::work::WorkCheckpointResult {
    let mut request = checkpoint(
        &item.id,
        operation_id,
        item.generation,
        session,
        kind,
        "step",
    );
    request.expected_updated_seq = Some(item.updated_seq);
    store.work_checkpoint(&who.token, &request, now).unwrap()
}

fn assert_scope_overlap(result: &agentscm::hub::work::WorkStartResult) {
    assert!(
        (result.created || result.took_over) && result.conflict.is_none(),
        "{result:?}"
    );
    assert!(!result.overlaps.is_empty(), "{result:?}");
}

fn assert_live_overlap(
    store: &dyn Store,
    token: &str,
    start: &agentscm::hub::work::WorkStart,
    now: i64,
) {
    let preflight = store.work_preflight(token, start, now).unwrap();
    assert!(
        !preflight.scope_overlaps.is_empty(),
        "expected active scope overlap in preflight: {preflight:?}"
    );
}

/// Rewind the overlap migrations before replaying an older reservation migration. Reopening the
/// Store replays `work_overlap` and `work_overlap_retire` cleanly.
fn rewind_overlap_migration(db: &Db) {
    if db._pg.is_some() {
        db.sql(
            "DROP TRIGGER IF EXISTS hub_work_overlap_epoch ON hub_work_items;
            DROP FUNCTION IF EXISTS hub_work_overlap_epoch_update();
            DROP TABLE IF EXISTS hub_work_overlap_consents;
            ALTER TABLE hub_work_items DROP COLUMN IF EXISTS overlap_epoch;
            DELETE FROM hub_named_migrations WHERE name IN ('work_overlap', 'work_overlap_retire');",
        );
    } else {
        db.sql(
            "DROP TRIGGER IF EXISTS hub_work_overlap_epoch;
            DROP TABLE IF EXISTS hub_work_overlap_consents;
            DELETE FROM hub_named_migrations WHERE name IN ('work_overlap', 'work_overlap_retire');",
        );
    }
}

fn reservation_migration_backfills_unfinished_work_and_leaves_finished_unstated(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let now = unix_now();
    let start = |key: &str, session: &str, scope: &str| {
        let mut start = native_start(key, key, session);
        start.scope = vec![scope.into()];
        start
    };
    let active = store
        .work_start(&alice.token, &start("active", "s-active", "src/**"), now)
        .unwrap()
        .item;
    let paused = store
        .work_start(&alice.token, &start("paused", "s-paused", "lib/**"), now)
        .unwrap()
        .item;
    lead_checkpoint(
        &*store,
        &alice,
        &paused,
        "pause",
        "s-paused",
        CheckpointKind::Pause,
        now + 1,
    );
    let finished = store
        .work_start(
            &alice.token,
            &start("finished", "s-finished", "docs/**"),
            now,
        )
        .unwrap()
        .item;
    lead_checkpoint(
        &*store,
        &alice,
        &finished,
        "finish",
        "s-finished",
        CheckpointKind::Finish,
        now + 1,
    );
    drop(store);
    rewind_overlap_migration(db);

    // Rebuild the schema a binary without this change leaves behind: no columns, no marker.
    db.sql(
        "DROP INDEX hub_work_reserved;
         ALTER TABLE hub_work_items DROP COLUMN reservation_basis;
         ALTER TABLE hub_work_items DROP COLUMN terminal_outcome;
         DELETE FROM hub_named_migrations WHERE name = 'work_reservations';",
    );

    let store = db.open();
    let implicit = (None, Some("legacy_implicit".to_owned()));
    assert_eq!(db.reservation(&active.id), implicit);
    assert_eq!(db.reservation(&paused.id), implicit);
    assert_eq!(db.reservation(&finished.id), (None, None));
    // Blocking is unchanged: the backfilled Work still holds its scope, finished Work does not.
    let blocked = store
        .work_start(&alice.token, &start("new-src", "s-new", "src/**"), now + 2)
        .unwrap();
    assert_scope_overlap(&blocked);
    let free = store
        .work_start(
            &alice.token,
            &start("new-docs", "s-docs", "docs/**"),
            now + 2,
        )
        .unwrap();
    assert!(free.created);
}

fn finish_frees_scope_for_a_new_start_and_pause_keeps_blocking(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let carol = agent(&*store, 3);
    let now = unix_now();
    let first = store
        .work_start(&alice.token, &native_start("a", "a", "s-a"), now)
        .unwrap()
        .item;
    assert_eq!(db.reservation(&first.id), (None, Some("admitted".into())));
    assert_live_overlap(
        &*store,
        &bob.token,
        &native_start("b1", "b", "s-b"),
        now + 1,
    );

    let finished = lead_checkpoint(
        &*store,
        &alice,
        &first,
        "finish",
        "s-a",
        CheckpointKind::Finish,
        now + 2,
    );
    assert_eq!(finished.item.state, WorkState::Finished);
    assert_eq!(db.reservation(&first.id), (Some("completed".into()), None));

    let second = store
        .work_start(&bob.token, &native_start("b2", "b", "s-b2"), now + 3)
        .unwrap();
    assert!(second.created);
    assert_eq!(
        db.reservation(&second.item.id),
        (None, Some("admitted".into()))
    );

    // A pause keeps the scope held, as an implicit reservation.
    lead_checkpoint(
        &*store,
        &bob,
        &second.item,
        "pause",
        "s-b2",
        CheckpointKind::Pause,
        now + 4,
    );
    assert_eq!(
        db.reservation(&second.item.id),
        (None, Some("legacy_implicit".into()))
    );
    assert_scope_overlap(
        &store
            .work_start(&carol.token, &native_start("c", "c", "s-c"), now + 5)
            .unwrap(),
    );
}

fn finished_work_refuses_checkpoints_but_replays_the_finish_receipt(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let now = unix_now();
    let started = store
        .work_start(&alice.token, &native_start("a", "a", "s-a"), now)
        .unwrap()
        .item;
    let mut finish = checkpoint(
        &started.id,
        "finish",
        1,
        "s-a",
        CheckpointKind::Finish,
        "done",
    );
    finish.expected_updated_seq = Some(started.updated_seq);
    let first = store
        .work_checkpoint(&alice.token, &finish, now + 1)
        .unwrap();
    assert!(!first.receipt.replayed);
    let before = store
        .work_get(&alice.token, &started.id, now + 2)
        .unwrap()
        .unwrap();
    let events = work_event_count(&*store, "work_checkpoint");

    let mut resume = checkpoint(
        &started.id,
        "resume",
        1,
        "s-a",
        CheckpointKind::Progress,
        "again",
    );
    resume.expected_updated_seq = Some(before.updated_seq);
    assert_invalid(
        store.work_checkpoint(&alice.token, &resume, now + 3),
        "finished work accepts no checkpoint; reopen it first",
    );
    let after = store
        .work_get(&alice.token, &started.id, now + 4)
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(&before).unwrap(),
        serde_json::to_value(&after).unwrap()
    );
    assert_eq!(after.state, WorkState::Finished);
    assert_eq!(work_event_count(&*store, "work_checkpoint"), events);
    assert_eq!(
        db.reservation(&started.id),
        (Some("completed".into()), None)
    );

    let replay = store
        .work_checkpoint(&alice.token, &finish, now + 5)
        .unwrap();
    assert!(replay.receipt.replayed);
    assert_eq!(replay.receipt.event_seq, first.receipt.event_seq);
}

fn stale_finished_work_cannot_be_taken_over(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let now = unix_now();
    let started = store
        .work_start(&alice.token, &native_start("a", "a", "s-a"), now)
        .unwrap()
        .item;
    let finished = lead_checkpoint(
        &*store,
        &alice,
        &started,
        "finish",
        "s-a",
        CheckpointKind::Finish,
        now + 1,
    )
    .item;
    let message = "finished work cannot be taken over; reopen it instead";
    for at in [now + 2, now + 1 + CLAIM_STALE_SECONDS + 10] {
        let attempt = takeover(&started.id, "s-b", Some(finished.generation));
        let result = store.work_start(&bob.token, &attempt, at);
        assert!(
            matches!(result, Err(HubError::Invalid(ref actual)) if actual == message && actual.contains("reopen")),
            "takeover at {at} must name reopen"
        );
    }
    let after = store
        .work_get(&alice.token, &started.id, now + 3)
        .unwrap()
        .unwrap();
    assert_eq!(after.lead_token, alice.token);
    assert_eq!(after.generation, finished.generation);
    assert_eq!(after.updated_seq, finished.updated_seq);
    assert_eq!(
        db.reservation(&started.id),
        (Some("completed".into()), None)
    );
}

fn helper_join_on_finished_work_acquires_nothing(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let helper = agent(&*store, 2);
    let carol = agent(&*store, 3);
    let now = unix_now();
    let started = store
        .work_start(&alice.token, &native_start("a", "a", "s-a"), now)
        .unwrap()
        .item;
    let finished = lead_checkpoint(
        &*store,
        &alice,
        &started,
        "finish",
        "s-a",
        CheckpointKind::Finish,
        now + 1,
    )
    .item;

    for (who, session, role) in [
        (&helper, "s-h", WorkRole::Helper),
        (&carol, "s-r", WorkRole::Reviewer),
    ] {
        let joined = store
            .work_start(&who.token, &join(&started.id, session, role), now + 2)
            .unwrap();
        assert!(joined.joined);
        assert_eq!(joined.item.state, WorkState::Finished);
        assert_eq!(joined.item.generation, finished.generation);
        assert_eq!(joined.item.lead_session, "s-a");
    }
    assert_eq!(
        db.reservation(&started.id),
        (Some("completed".into()), None)
    );
    // Participants of finished Work do not hold its scope against new Work.
    let fresh = store
        .work_start(&helper.token, &native_start("h", "h", "s-h2"), now + 3)
        .unwrap();
    assert!(fresh.created);
}

fn unreserved_work_needs_fresh_admission_to_be_taken_over(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let carol = agent(&*store, 3);
    let now = unix_now();
    let started = store
        .work_start(&alice.token, &native_start("a", "a", "s-a"), now)
        .unwrap()
        .item;
    // A real release leaves the Work unfinished with no reservation.
    let released = store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&started, "rel", WorkTransitionKind::Release, Some("s-a")),
            now,
        )
        .unwrap()
        .item;
    let holder = store
        .work_start(&bob.token, &native_start("b", "b", "s-b"), now + 1)
        .unwrap();
    assert!(holder.created, "unreserved Work does not block a new start");

    // Its own scope change checks nothing, so it may overlap the new holder.
    // A progress report on Work that holds nothing is refused; a pause is allowed.
    let mut widen = checkpoint(
        &released.id,
        "widen",
        released.generation,
        "s-a",
        CheckpointKind::Pause,
        "widen",
    );
    widen.expected_updated_seq = Some(released.updated_seq);
    widen.scope = Some(vec!["src/**".into(), "lib/**".into()]);
    let widened = store
        .work_checkpoint(&alice.token, &widen, now + 2)
        .unwrap()
        .item;
    assert_eq!(db.reservation(&released.id), (None, None));

    // Taking it over must win the scope first; the overlap leaves the Work untouched.
    let handover = lead_checkpoint(
        &*store,
        &alice,
        &widened,
        "handover",
        "s-a",
        CheckpointKind::Handover,
        now + 3,
    )
    .item;
    assert_eq!(db.reservation(&released.id), (None, None));
    let admitted = store
        .work_start(
            &carol.token,
            &takeover(&released.id, "s-c", Some(handover.generation)),
            now + 4,
        )
        .unwrap();
    assert_scope_overlap(&admitted);
    assert!(admitted.took_over);
    assert_eq!(admitted.item.generation, handover.generation + 1);
    assert_eq!(admitted.item.lead_session, "s-c");
    assert_eq!(
        db.reservation(&released.id),
        (None, Some("admitted".into()))
    );

    // Releasing again and finishing the holder lets another takeover succeed with no overlaps.
    let re_released = store
        .work_transition(
            &by_agent(&carol),
            &transition_request(
                &admitted.item,
                "rel-2",
                WorkTransitionKind::Release,
                Some("s-c"),
            ),
            now + 5,
        )
        .unwrap()
        .item;
    let handover = lead_checkpoint(
        &*store,
        &carol,
        &re_released,
        "handover-2",
        "s-c",
        CheckpointKind::Handover,
        now + 5,
    )
    .item;

    // Once the holder finishes, the same takeover is admitted with no overlaps.
    lead_checkpoint(
        &*store,
        &bob,
        &holder.item,
        "finish-b",
        "s-b",
        CheckpointKind::Finish,
        now + 6,
    );
    let admitted = store
        .work_start(
            &carol.token,
            &takeover(&released.id, "s-c", Some(handover.generation)),
            now + 7,
        )
        .unwrap();
    assert!(admitted.took_over);
    assert_eq!(
        db.reservation(&released.id),
        (None, Some("admitted".into()))
    );
}

// Work transitions: release, retain, finish and reopen.

fn user_of(store: &dyn Store, who: &Agent) -> User {
    store.user_by_id(&who.owner).unwrap().unwrap()
}

fn person(user: &User, is_admin: bool) -> WorkTransitionActor<'_> {
    WorkTransitionActor::Person {
        user,
        repository: REPO,
        repository_id: REPOSITORY_ID,
        is_admin,
    }
}

fn by_agent(who: &Agent) -> WorkTransitionActor<'_> {
    WorkTransitionActor::Agent { token: &who.token }
}

fn transition_request(
    item: &agentscm::hub::work::WorkItem,
    operation_id: &str,
    transition: WorkTransitionKind,
    session: Option<&str>,
) -> WorkTransitionRequest {
    WorkTransitionRequest {
        work_id: item.id.clone(),
        operation_id: operation_id.into(),
        generation: item.generation,
        expected_updated_seq: item.updated_seq,
        session: session.map(str::to_owned),
        transition,
        reason: "synthetic reason".into(),
        superseded_by: None,
        participants: Vec::new(),
        paths: Vec::new(),
    }
}

fn start_in(
    store: &dyn Store,
    who: &Agent,
    key: &str,
    session: &str,
    scope: &str,
    now: i64,
) -> agentscm::hub::work::WorkItem {
    let mut start = native_start(key, key, session);
    start.scope = vec![scope.into()];
    let result = store.work_start(&who.token, &start, now).unwrap();
    assert!(result.created, "{key} should be created");
    result.item
}

fn current_item(
    store: &dyn Store,
    who: &Agent,
    id: &str,
    now: i64,
) -> agentscm::hub::work::WorkItem {
    store.work_get(&who.token, id, now).unwrap().unwrap()
}

fn transition_events(store: &dyn Store) -> Vec<serde_json::Value> {
    store
        .events_after(0, 1000)
        .unwrap()
        .iter()
        .filter(|event| event.kind == "work_transition")
        .map(|event| serde_json::from_str(&event.data).unwrap())
        .collect()
}

/// Holds `path` for the token's named session, the way a hook or MCP session does.
fn announce(store: &dyn Store, who: &Agent, session: &str, path: &str, now: i64) {
    store
        .touch_session(
            &who.token,
            &agentscm::hub::session::SessionCall {
                session: Some(session.into()),
                via: "mcp".into(),
                task: Some("edit".into()),
                paths: vec![path.into()],
                deny: false,
                report: false,
            },
            now,
        )
        .unwrap();
}

fn transition_matrix_covers_every_actor_and_kind(db: &Db) {
    use WorkTransitionKind::{Abandon, Complete, Release, Reopen, Retain, Supersede};
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let alice_b = another_token(&*store, &alice, "agent-b");
    let admin_agent = agent(&*store, 9);
    let owner = user_of(&*store, &alice);
    let admin = user_of(&*store, &admin_agent);
    // Columns: lead, owner agent, owner person, administrator.
    let table = [
        (Release, [true, true, true, true]),
        (Retain, [true, true, true, false]),
        (Complete, [true, true, true, false]),
        (Abandon, [true, true, true, true]),
        (Supersede, [true, true, true, true]),
        (Reopen, [true, true, false, false]),
    ];
    let mut n = 0_i64;
    for (kind, allowed) in table {
        for (column, allowed) in allowed.into_iter().enumerate() {
            n += 1;
            let lead_session = format!("lead-s{n}");
            let mut item = start_in(
                &*store,
                &alice,
                &format!("m{n}"),
                &lead_session,
                &format!("m{n}/**"),
                now + n,
            );
            let other = start_in(
                &*store,
                &alice,
                &format!("o{n}"),
                &format!("other-s{n}"),
                &format!("o{n}/**"),
                now + n,
            );
            if kind == Reopen {
                item = lead_checkpoint(
                    &*store,
                    &alice,
                    &item,
                    "fin",
                    &lead_session,
                    CheckpointKind::Finish,
                    now + n,
                )
                .item;
            }
            let session = [Some(lead_session.as_str()), Some("owner-s"), None, None][column];
            let mut request = transition_request(&item, "op", kind, session);
            if kind == Supersede {
                request.superseded_by = Some(other.id.clone());
            }
            let actor = match column {
                0 => by_agent(&alice),
                1 => by_agent(&alice_b),
                2 => person(&owner, false),
                _ => person(&admin, true),
            };
            let before = serde_json::to_value(&item).unwrap();
            let before_columns = db.reservation(&item.id);
            let seq = store.latest_event_seq().unwrap();
            let outcome = store.work_transition(&actor, &request, now + 100 + n);
            let label = format!("{kind:?} column {column}");
            if !allowed {
                assert!(matches!(outcome, Err(HubError::Invalid(_))), "{label}");
                assert_eq!(
                    serde_json::to_value(current_item(&*store, &alice, &item.id, now + 200))
                        .unwrap(),
                    before,
                    "{label}"
                );
                assert_eq!(db.reservation(&item.id), before_columns, "{label}");
                assert_eq!(store.latest_event_seq().unwrap(), seq, "{label}");
                continue;
            }
            let result = outcome.unwrap_or_else(|error| panic!("{label}: {error:?}"));
            assert!(result.conflict.is_none(), "{label}");
            let receipt = result.receipt.unwrap();
            assert!(!receipt.replayed, "{label}");
            let after = result.item;
            assert_eq!(receipt.generation, after.generation, "{label}");
            // Reports stay where their author left them.
            assert_eq!(after.current, item.current, "{label}");
            assert_eq!(after.blocker, item.blocker, "{label}");
            let lead = column == 0;
            match kind {
                Release => {
                    assert_eq!(after.state, WorkState::Paused, "{label}");
                    assert_eq!(after.generation, item.generation + 1, "{label}");
                    assert_eq!(db.reservation(&item.id), (None, None), "{label}");
                }
                Retain => {
                    assert_eq!(after.state, WorkState::Active, "{label}");
                    assert_eq!(after.generation, item.generation, "{label}");
                    assert_eq!(
                        db.reservation(&item.id),
                        (None, Some("retained".into())),
                        "{label}"
                    );
                }
                Complete | Abandon | Supersede => {
                    assert_eq!(after.state, WorkState::Finished, "{label}");
                    assert_eq!(
                        after.generation,
                        item.generation + i64::from(!lead),
                        "{label}"
                    );
                    let name = match kind {
                        Complete => "completed",
                        Abandon => "abandoned",
                        _ => "superseded",
                    };
                    assert_eq!(
                        db.reservation(&item.id),
                        (Some(name.into()), None),
                        "{label}"
                    );
                    assert_eq!(
                        after.related_work.contains(&other.id),
                        kind == Supersede,
                        "{label}"
                    );
                }
                Reopen => {
                    assert_eq!(after.state, WorkState::Active, "{label}");
                    assert_eq!(after.generation, item.generation + 1, "{label}");
                    assert_eq!(
                        db.reservation(&item.id),
                        (None, Some("admitted".into())),
                        "{label}"
                    );
                    assert_eq!(after.lead_session, session.unwrap(), "{label}");
                    assert_eq!(
                        after.lead_token,
                        if lead { &alice.token } else { &alice_b.token }.as_str(),
                        "{label}"
                    );
                }
                // Covered by the participant repair tests in hub_recovery.
                WorkTransitionKind::PruneParticipants | WorkTransitionKind::ReleasePaths => {
                    unreachable!("not in the table")
                }
            }
        }
    }
}

fn transition_state_rules_refuse_without_mutation(db: &Db) {
    use WorkTransitionKind::{Complete, Release, Reopen, Retain, Supersede};
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let item = start_in(&*store, &alice, "a", "s-a", "src/**", now);
    let other = start_in(&*store, &alice, "b", "s-b", "lib/**", now);
    let try_it = |item: &agentscm::hub::work::WorkItem,
                  op: &str,
                  kind,
                  edit: &dyn Fn(&mut WorkTransitionRequest)| {
        let mut request = transition_request(item, op, kind, Some("s-a"));
        edit(&mut request);
        store.work_transition(&by_agent(&alice), &request, now + 5)
    };
    let invalid =
        |result: Result<_, HubError>| assert!(matches!(result, Err(HubError::Invalid(_))));
    // Reopen needs finished Work; a stale generation or sequence is fenced.
    invalid(try_it(&item, "r0", Reopen, &|_| {}));
    invalid(try_it(&item, "g", Retain, &|r| r.generation += 1));
    invalid(try_it(&item, "q", Retain, &|r| r.expected_updated_seq -= 1));
    // Supersede names an existing, different Work of the repository.
    invalid(try_it(&item, "s0", Supersede, &|_| {}));
    invalid(try_it(&item, "s1", Supersede, &|r| {
        r.superseded_by = Some(item.id.clone())
    }));
    invalid(try_it(&item, "s2", Supersede, &|r| {
        r.superseded_by = Some(format!("wrk_{:032x}", 7))
    }));
    invalid(try_it(&item, "s3", Complete, &|r| {
        r.superseded_by = Some(other.id.clone())
    }));
    invalid(try_it(&item, "e", Complete, &|r| r.reason = String::new()));
    assert_eq!(
        current_item(&*store, &alice, &item.id, now + 6).updated_seq,
        item.updated_seq
    );
    // Released Work holds nothing to release or retain again.
    let released = store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&item, "rel", Release, Some("s-a")),
            now + 6,
        )
        .unwrap()
        .item;
    for (op, kind) in [("rel2", Release), ("ret", Retain)] {
        let request = transition_request(&released, op, kind, Some("s-a"));
        invalid(store.work_transition(&by_agent(&alice), &request, now + 7));
    }
    let missing = WorkTransitionRequest {
        work_id: format!("wrk_{:032x}", 9),
        ..transition_request(&released, "missing", Release, Some("s-a"))
    };
    assert_invalid(
        store.work_transition(&by_agent(&alice), &missing, now + 7),
        "unknown work item",
    );
}

fn transition_refuses_foreign_read_only_and_unrelated_callers(db: &Db) {
    use WorkTransitionKind::{Abandon, Release, Retain};
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let read_only = agent_with(
        &*store,
        AgentSpec {
            provider: "github",
            host: "github.com",
            user_id: 1,
            repository: REPO,
            repository_id: Some(REPOSITORY_ID),
            read_only: true,
            ttl: TTL,
        },
    );
    let carol = agent(&*store, 3);
    let carol_user = user_of(&*store, &carol);
    let bob_user = user_of(&*store, &bob);
    let item = start_in(&*store, &alice, "a", "s-a", "src/**", now);
    let before = serde_json::to_value(&item).unwrap();
    let before_columns = db.reservation(&item.id);
    let seq = store.latest_event_seq().unwrap();
    for kind in [Release, Retain, Abandon] {
        let mut request = transition_request(&item, "op", kind, Some("s-a"));
        let attempts = [
            store.work_transition(&by_agent(&bob), &request, now + 1),
            store.work_transition(&by_agent(&read_only), &request, now + 1),
            store.work_transition(
                &person(&carol_user, false),
                &{
                    request.session = None;
                    request.clone()
                },
                now + 1,
            ),
            // A foreign person who claims the flag still holds no standing in an owner check,
            // but an administrator is allowed to abandon and release.
        ];
        for (index, attempt) in attempts.into_iter().enumerate() {
            assert!(
                matches!(attempt, Err(HubError::Unauthorized)),
                "{kind:?} caller {index}"
            );
        }
    }
    // A cross-owner person without the admin flag is refused even for read access to the repository.
    let request = transition_request(&item, "op", Abandon, None);
    assert!(matches!(
        store.work_transition(&person(&bob_user, false), &request, now + 1),
        Err(HubError::Unauthorized)
    ));
    assert_eq!(
        serde_json::to_value(current_item(&*store, &alice, &item.id, now + 2)).unwrap(),
        before
    );
    assert_eq!(db.reservation(&item.id), before_columns);
    assert_eq!(store.latest_event_seq().unwrap(), seq);
}

fn owner_and_admin_act_after_the_lead_token_is_revoked(db: &Db) {
    use WorkTransitionKind::{Abandon, Release};
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let helper = agent(&*store, 2);
    let admin_agent = agent(&*store, 9);
    let owner = user_of(&*store, &alice);
    let admin = user_of(&*store, &admin_agent);
    let first = start_in(&*store, &alice, "a", "default", "src/**", now);
    let second = start_in(&*store, &alice, "b", "default2", "lib/**", now);
    assert!(
        store
            .work_start(
                &helper.token,
                &join(&first.id, "default", WorkRole::Helper),
                now + 1
            )
            .unwrap()
            .joined
    );
    announce(&*store, &alice, "default", "src/a.rs", now + 2);
    announce(&*store, &helper, "default", "src/b.rs", now + 2);
    assert_eq!(
        store
            .live_intents(
                &crate::repository_scope::github(REPO, Some(REPOSITORY_ID)),
                now + 3,
                10
            )
            .unwrap()
            .len(),
        2
    );
    assert!(store.revoke_agent_token(&alice.token).unwrap());

    let item = current_item(&*store, &helper, &first.id, now + 4);
    let released = store
        .work_transition(
            &person(&owner, false),
            &transition_request(&item, "owner-release", Release, None),
            now + 4,
        )
        .unwrap();
    assert_eq!(released.item.state, WorkState::Paused);
    assert_eq!(released.item.current, item.current);
    assert_eq!(released.item.blocker, item.blocker);
    // The lead's and the helper's claims on it are both gone; only the other Work holds.
    let live = store
        .live_intents(
            &crate::repository_scope::github(REPO, Some(REPOSITORY_ID)),
            now + 5,
            10,
        )
        .unwrap();
    assert!(
        live.iter().all(|hold| hold.id == second.id),
        "{:?}",
        live.iter()
            .map(|i| (i.agent.clone(), i.session.clone()))
            .collect::<Vec<_>>()
    );

    let second = current_item(&*store, &helper, &second.id, now + 5);
    store
        .work_transition(
            &person(&admin, true),
            &transition_request(&second, "admin-abandon", Abandon, None),
            now + 5,
        )
        .unwrap();
    let events = transition_events(&*store);
    assert_eq!(events.len(), 2);
    assert_eq!(
        events[0]["actor"],
        serde_json::json!({
            "kind": "owner", "id": owner.id, "login": owner.login, "via": "person"
        })
    );
    assert_eq!(events[0]["lead"]["agent"], "agent1");
    assert_eq!(events[0]["lead"]["session"], "default");
    assert_eq!(events[1]["actor"]["kind"], "admin");
    assert_eq!(events[1]["actor"]["login"], admin.login.as_str());
    assert_eq!(events[1]["reason"], "synthetic reason");
    assert_eq!(events[1]["prior_state"], "active");
    let text = serde_json::to_string(&events).unwrap();
    assert!(
        !text.contains(&alice.token),
        "the audit event must not hold a token id"
    );
    let reader = WorkLifecycleReader::Token(&helper.token);
    let view = lifecycle(&*store, &reader, &second.id, now + 6);
    assert_eq!(view.0, Some(TerminalOutcome::Abandoned));
    assert_eq!(view.1, Some(OutcomeProvenance::Admin));
}

/// The stored outcome, who stated it and the reservation basis of one Work item, read through
/// the operational projection.
fn lifecycle(
    store: &dyn Store,
    reader: &WorkLifecycleReader<'_>,
    id: &str,
    now: i64,
) -> (
    Option<TerminalOutcome>,
    Option<OutcomeProvenance>,
    Option<ReservationBasis>,
) {
    use agentscm::hub::work_lifecycle::OutcomeValue;
    let page = store
        .work_operational(reader, &OperationalSelect::One(id), now)
        .unwrap();
    let view = page.work.into_iter().next().unwrap();
    let outcome = match view.outcome.value {
        OutcomeValue::Completed => Some(TerminalOutcome::Completed),
        OutcomeValue::Abandoned => Some(TerminalOutcome::Abandoned),
        OutcomeValue::Superseded => Some(TerminalOutcome::Superseded),
        OutcomeValue::Unstated | OutcomeValue::None => None,
    };
    let provenance = outcome.map(|_| view.outcome.provenance);
    (outcome, provenance, view.reservation.basis)
}

fn release_alone_leaves_no_outcome_and_frees_the_scope(db: &Db) {
    use WorkTransitionKind::Release;
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let item = start_in(&*store, &alice, "a", "s-a", "src/**", now);
    let released = store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&item, "rel", Release, Some("s-a")),
            now + 1,
        )
        .unwrap()
        .item;
    assert_eq!(
        (released.state, released.generation),
        (WorkState::Paused, 2)
    );
    assert_eq!(db.reservation(&item.id), (None, None));
    // Unfinished and unreserved: another start on the scope succeeds.
    let taken = start_in(&*store, &bob, "b", "s-b", "src/**", now + 2);
    assert_ne!(taken.id, item.id);
    let still = current_item(&*store, &alice, &item.id, now + 3);
    assert_eq!(still.state, WorkState::Paused);
    assert_eq!(db.reservation(&item.id), (None, None));
    // Fresh admission of the released Work succeeds with an advisory overlap against bob.
    let resume = store
        .work_start(&alice.token, &takeover(&item.id, "s-a", Some(2)), now + 4)
        .unwrap();
    assert!(resume.took_over && resume.conflict.is_none());
    assert!(!resume.overlaps.is_empty());
    assert_eq!(db.reservation(&item.id), (None, Some("admitted".into())));
}

fn old_session_after_release_is_fenced_and_not_reacquired(db: &Db) {
    use WorkTransitionKind::Release;
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let item = start_in(&*store, &alice, "a", "default", "src/**", now);
    let released = store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&item, "rel", Release, Some("default")),
            now + 1,
        )
        .unwrap()
        .item;
    let mut stale = checkpoint(
        &item.id,
        "late",
        item.generation,
        "default",
        CheckpointKind::Progress,
        "late",
    );
    stale.expected_updated_seq = Some(released.updated_seq);
    assert!(matches!(
        store.work_checkpoint(&alice.token, &stale, now + 2),
        Err(HubError::Invalid(_))
    ));
    // An ordinary start by the same session returns the Work and takes nothing.
    let again = store
        .work_start(
            &alice.token,
            &start_with(None, "a", "default", Some(&item.id), WorkRole::Lead),
            now + 3,
        )
        .unwrap();
    assert!(!again.took_over);
    assert_eq!(db.reservation(&item.id), (None, None));
    // An explicit resume at the new generation is a fresh admission.
    let resumed = store
        .work_start(
            &alice.token,
            &takeover(&item.id, "default", Some(released.generation)),
            now + 5,
        )
        .unwrap();
    assert!(resumed.took_over);
    assert_eq!(db.reservation(&item.id), (None, Some("admitted".into())));
}

fn concurrent_release_checkpoint_and_reopen_have_one_winner(db: &Db) {
    use WorkTransitionKind::{Release, Reopen};
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let alice_b = another_token(&*store, &alice, "agent-b");
    let item = start_in(&*store, &alice, "a", "lead-s", "src/**", now);

    // Release against a checkpoint, both built from the same read.
    let release = transition_request(&item, "race-release", Release, Some("lead-s"));
    let mut progress = checkpoint(
        &item.id,
        "race-progress",
        item.generation,
        "lead-s",
        CheckpointKind::Progress,
        "newer report",
    );
    progress.expected_updated_seq = Some(item.updated_seq);
    let barrier = Arc::new(Barrier::new(2));
    let release_handle = {
        let (connection, barrier, token) = (db.open(), barrier.clone(), alice.token.clone());
        thread::spawn(move || {
            barrier.wait();
            connection.work_transition(
                &WorkTransitionActor::Agent { token: &token },
                &release,
                now + 1,
            )
        })
    };
    let progress_handle = {
        let (connection, barrier, token) = (db.open(), barrier.clone(), alice.token.clone());
        thread::spawn(move || {
            barrier.wait();
            connection.work_checkpoint(&token, &progress, now + 1)
        })
    };
    let (released, progressed) = (
        release_handle.join().unwrap(),
        progress_handle.join().unwrap(),
    );
    assert_eq!(
        usize::from(released.is_ok()) + usize::from(progressed.is_ok()),
        1
    );
    let after = current_item(&*store, &alice, &item.id, now + 2);
    if released.is_ok() {
        assert_eq!(db.reservation(&item.id), (None, None));
        assert_eq!(after.generation, 2);
        assert!(
            after.current.is_none(),
            "the refused report must not be written"
        );
    } else {
        assert_eq!(db.reservation(&item.id), (None, Some("admitted".into())));
        assert_eq!(after.generation, 1);
        assert_eq!(after.current.unwrap().summary, "newer report");
    }
    // Nothing resurrects a reservation afterwards.
    let before = db.reservation(&item.id);
    let _ = store.work_checkpoint(
        &alice.token,
        &checkpoint(
            &item.id,
            "again",
            1,
            "lead-s",
            CheckpointKind::Progress,
            "x",
        ),
        now + 3,
    );
    assert_eq!(db.reservation(&item.id).1.is_some(), before.1.is_some());

    // Two reopens of the same finished Work: one lead, one refusal.
    let other = start_in(&*store, &alice, "b", "lead-b", "lib/**", now + 4);
    let finished = lead_checkpoint(
        &*store,
        &alice,
        &other,
        "fin",
        "lead-b",
        CheckpointKind::Finish,
        now + 5,
    )
    .item;
    let barrier = Arc::new(Barrier::new(2));
    let handles = [(&alice, "lead-b"), (&alice_b, "owner-b")].map(|(who, session)| {
        let (connection, barrier, token) = (db.open(), barrier.clone(), who.token.clone());
        let request = transition_request(&finished, "race-reopen", Reopen, Some(session));
        let request = WorkTransitionRequest {
            operation_id: format!("race-reopen-{session}"),
            ..request
        };
        thread::spawn(move || {
            barrier.wait();
            connection.work_transition(
                &WorkTransitionActor::Agent { token: &token },
                &request,
                now + 6,
            )
        })
    });
    let results = handles.map(|handle| handle.join().unwrap());
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    let winner = results.into_iter().find_map(Result::ok).unwrap();
    let settled = current_item(&*store, &alice, &other.id, now + 7);
    assert_eq!(settled.generation, finished.generation + 1);
    assert_eq!(settled.lead_session, winner.item.lead_session);
    assert_eq!(db.reservation(&other.id), (None, Some("admitted".into())));
    assert_eq!(
        settled
            .participants
            .iter()
            .filter(|p| p.role == WorkRole::Lead)
            .count(),
        1
    );
}

fn transition_retries_replay_after_later_transitions(db: &Db) {
    use WorkTransitionKind::{Complete, Release, Reopen, Retain, Supersede};
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let alice_b = another_token(&*store, &alice, "agent-b");
    let admin_agent = agent(&*store, 9);
    let owner = user_of(&*store, &alice);
    let admin = user_of(&*store, &admin_agent);
    let item = start_in(&*store, &alice, "a", "s-a", "src/**", now);
    let target = start_in(&*store, &alice, "t", "s-t", "lib/**", now);
    let mut at = now;
    let mut step = |actor: WorkTransitionActor<'_>,
                    op: &str,
                    kind,
                    session: Option<&str>,
                    by: Option<&str>| {
        at += 1;
        let current = current_item(&*store, &alice_b, &item.id, at);
        let mut request = transition_request(&current, op, kind, session);
        request.superseded_by = by.map(str::to_owned);
        let result = store.work_transition(&actor, &request, at).unwrap();
        (request, result.receipt.unwrap())
    };
    let history = [
        step(by_agent(&alice), "t-retain", Retain, Some("s-a"), None),
        step(person(&owner, false), "t-release", Release, None, None),
        step(
            by_agent(&alice_b),
            "t-complete",
            Complete,
            Some("owner-s"),
            None,
        ),
        step(by_agent(&alice), "t-reopen", Reopen, Some("s-a"), None),
        step(
            person(&admin, true),
            "t-supersede",
            Supersede,
            None,
            Some(&target.id),
        ),
    ];
    let actors = [
        by_agent(&alice),
        person(&owner, false),
        by_agent(&alice_b),
        by_agent(&alice),
        person(&admin, true),
    ];
    let state = serde_json::to_value(current_item(&*store, &alice_b, &item.id, at + 1)).unwrap();
    let columns = db.reservation(&item.id);
    let seq = store.latest_event_seq().unwrap();
    let usage = db.work_usage_and_aggregate();
    for ((request, receipt), actor) in history.iter().zip(actors) {
        let replay = store.work_transition(&actor, request, at + 2).unwrap();
        let replayed = replay.receipt.unwrap();
        assert!(replayed.replayed, "{}", request.operation_id);
        assert_eq!(replayed.event_seq, receipt.event_seq);
        assert_eq!(replayed.generation, receipt.generation);
        assert_eq!(serde_json::to_value(&replay.item).unwrap(), state);
        // Changed fields under the same operation are refused.
        let mut changed = request.clone();
        changed.reason = "different reason".into();
        assert_invalid(
            store.work_transition(&actor, &changed, at + 3),
            "operation_id was already used for another request",
        );
    }
    assert_eq!(db.reservation(&item.id), columns);
    assert_eq!(columns, (Some("superseded".into()), None));
    assert_eq!(store.latest_event_seq().unwrap(), seq);
    assert_eq!(db.work_usage_and_aggregate(), usage);
    assert_eq!(
        db.work_usage_and_aggregate().0,
        db.work_usage_and_aggregate().1
    );
}

fn reopen_conflicts_on_overlap_and_fences_the_old_session(db: &Db) {
    use WorkTransitionKind::Reopen;
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let alice_b = another_token(&*store, &alice, "agent-b");
    let bob = agent(&*store, 2);
    let item = start_in(&*store, &alice, "a", "s-a", "src/**", now);
    let finished = lead_checkpoint(
        &*store,
        &alice,
        &item,
        "fin",
        "s-a",
        CheckpointKind::Finish,
        now + 1,
    )
    .item;
    let blocker = start_in(&*store, &bob, "b", "s-b", "src/**", now + 2);

    let request = transition_request(&finished, "reopen", Reopen, Some("s-a"));
    let result = store
        .work_transition(&by_agent(&alice), &request, now + 3)
        .unwrap();
    assert!(result.receipt.is_some());
    assert!(result.conflict.is_none());
    assert_eq!(result.overlaps[0].item.id, blocker.id);
    assert_eq!(result.item.state, WorkState::Active);
    assert_eq!(db.reservation(&item.id), (None, Some("admitted".into())));

    // Finish again and finish the overlap; another agent of the owner reopens cleanly with no overlaps.
    let finished = lead_checkpoint(
        &*store,
        &alice,
        &result.item,
        "fin-again",
        "s-a",
        CheckpointKind::Finish,
        now + 4,
    )
    .item;
    lead_checkpoint(
        &*store,
        &bob,
        &blocker,
        "fin-b",
        "s-b",
        CheckpointKind::Finish,
        now + 4,
    );
    let request = transition_request(&finished, "reopen-2", Reopen, Some("s-new"));
    let reopened = store
        .work_transition(&by_agent(&alice_b), &request, now + 5)
        .unwrap();
    assert!(reopened.conflict.is_none());
    assert!(reopened.overlaps.is_empty());
    let item_after = reopened.item;
    assert_eq!(
        (item_after.state, item_after.generation),
        (WorkState::Active, 3)
    );
    assert_eq!(item_after.lead_session, "s-new");
    assert_eq!(item_after.lead_token, alice_b.token);
    assert_eq!(db.reservation(&item.id), (None, Some("admitted".into())));
    let roles: Vec<_> = item_after
        .participants
        .iter()
        .map(|p| (p.session.as_str(), p.role))
        .collect();
    assert!(roles.contains(&("s-new", WorkRole::Lead)));
    assert!(roles.contains(&("s-a", WorkRole::Helper)));
    // The previous session is fenced.
    let mut stale = checkpoint(&item.id, "old", 1, "s-a", CheckpointKind::Progress, "old");
    stale.expected_updated_seq = Some(item_after.updated_seq);
    assert!(matches!(
        store.work_checkpoint(&alice.token, &stale, now + 6),
        Err(HubError::Invalid(_))
    ));

    // The reopened Work is ordinary: once its lease lapsed, another agent takes it over.
    let later = now + LEASE + 20;
    tick(&*store, now, later);
    let taken = store
        .work_start(&bob.token, &takeover(&item.id, "s-bob", Some(3)), later)
        .unwrap();
    assert!(taken.took_over);
    assert_eq!(taken.item.generation, 4);
    assert_eq!(db.reservation(&item.id), (None, Some("admitted".into())));
}

fn responded_request_stays_responded_after_release(db: &Db) {
    use WorkTransitionKind::Release;
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let carol = agent(&*store, 3);
    let item = start_in(&*store, &alice, "a", "s-a", "src/**", now);
    let ask = |who: &Agent, key: &str, at: i64| {
        let mut start = native_start(key, key, &format!("s-{key}"));
        start.scope = vec!["src/**".into()];
        agentscm::hub::store::seed_start_coordination_request(&*store, &who.token, &start, at)
            .unwrap()
    };
    let first = ask(&bob, "b", now + 1);
    let second = ask(&carol, "c", now + 2);
    let ack = CoordinationAck {
        request_id: first.id.clone(),
        target_work_id: Some(item.id.clone()),
        session: "s-a".into(),
        expected_updated_seq: first.updated_seq,
        pickup: None,
    };
    let acked = store.coordination_ack(&alice.token, &ack, now + 3).unwrap();
    let responded = store
        .coordination_reply(
            &alice.token,
            &CoordinationReply {
                release_paths: Vec::new(),
                request_id: first.id.clone(),
                operation_id: "reply".into(),
                target_work_id: item.id.clone(),
                session: "s-a".into(),
                expected_updated_seq: acked.updated_seq,
                kind: CoordinationResponseKind::Join,
                note: None,
                branch: None,
                source_revision: None,
                via: agentscm::hub::handoff::Via::Agent,
            },
            now + 4,
        )
        .unwrap();
    assert_eq!(responded.status, CoordinationStatus::Responded);

    let current = current_item(&*store, &alice, &item.id, now + 5);
    store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&current, "rel", Release, Some("s-a")),
            now + 5,
        )
        .unwrap();
    let statuses = db.rows(&format!(
        "SELECT id, status FROM hub_coordination_requests WHERE id IN ('{}', '{}') ORDER BY id",
        first.id, second.id
    ));
    let mut expected = vec![
        vec![first.id.clone(), "responded".to_owned()],
        vec![second.id.clone(), "pending".to_owned()],
    ];
    expected.sort();
    assert_eq!(statuses, expected);
    let released: Vec<_> = store
        .events_after(0, 1000)
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == "coordination_target_released")
        .map(|event| event.subject)
        .collect();
    let mut want = vec![first.id.clone(), second.id.clone()];
    want.sort();
    let mut got = released;
    got.sort();
    assert_eq!(got, want);
    // The requester can still withdraw its own request afterwards; nothing was closed for it.
    let refreshed = store
        .coordination_list(&bob.token, &Default::default(), now + 6)
        .unwrap();
    let mine = refreshed
        .requests
        .iter()
        .find(|r| r.id == first.id)
        .unwrap();
    store
        .coordination_withdraw(
            &bob.token,
            &CoordinationWithdraw {
                request_id: first.id.clone(),
                operation_id: "withdraw".into(),
                session: "s-b".into(),
                expected_updated_seq: mine.updated_seq,
                target: None,
                via_hub: false,
            },
            now + 7,
        )
        .unwrap();
}

fn release_succeeds_at_payload_quota_and_retain_refuses(db: &Db) {
    use WorkTransitionKind::{Release, Retain};
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let item = start_in(&*store, &alice, "a", "s-a", "src/**", now);
    db.sql(&format!(
        "UPDATE hub_work_usage SET charged_bytes = {WORK_PAYLOAD_CAPACITY_BYTES}
         WHERE repository = '{REPO}'"
    ));
    let seq = store.latest_event_seq().unwrap();
    assert!(matches!(
        store.work_transition(
            &by_agent(&alice),
            &transition_request(&item, "ret", Retain, Some("s-a")),
            now + 1
        ),
        Err(HubError::WorkCapacity(c)) if c.limit == CapacityLimit::WorkStorage
    ));
    assert_eq!(store.latest_event_seq().unwrap(), seq);
    assert_eq!(db.reservation(&item.id), (None, Some("admitted".into())));

    let released = store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&item, "rel", Release, Some("s-a")),
            now + 2,
        )
        .unwrap();
    assert_eq!(released.item.state, WorkState::Paused);
    assert_eq!(db.reservation(&item.id), (None, None));
    let charged: i64 = db.rows(&format!(
        "SELECT charged_bytes FROM hub_work_usage WHERE repository = '{REPO}'"
    ))[0][0]
        .parse()
        .unwrap();
    assert!(
        charged > WORK_PAYLOAD_CAPACITY_BYTES,
        "cleanup is recorded, not refused"
    );
}

fn compaction_runs_after_transition_events_exist(db: &Db) {
    use WorkTransitionKind::{Abandon, Release};
    let store = db.open();
    let now = unix_now();
    let old = now - 3 * 86_400;
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let item = start_in(&*store, &alice, "a", "s-a", "src/**", old);
    let mut start = native_start("b", "b", "s-b");
    start.scope = vec!["src/**".into()];
    let request =
        agentscm::hub::store::seed_start_coordination_request(&*store, &bob.token, &start, old + 1)
            .unwrap();
    let current = current_item(&*store, &alice, &item.id, old + 2);
    let released = store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&current, "rel", Release, Some("s-a")),
            old + 2,
        )
        .unwrap()
        .item;
    let mut abandon = transition_request(&released, "abandon", Abandon, Some("s-a"));
    abandon.generation = released.generation;
    store
        .work_transition(&by_agent(&alice), &abandon, old + 3)
        .unwrap();
    let mine = store
        .coordination_list(&bob.token, &Default::default(), old + 4)
        .unwrap();
    let mine = mine.requests.iter().find(|r| r.id == request.id).unwrap();
    store
        .coordination_withdraw(
            &bob.token,
            &CoordinationWithdraw {
                request_id: request.id.clone(),
                operation_id: "withdraw".into(),
                session: "s-b".into(),
                expected_updated_seq: mine.updated_seq,
                target: None,
                via_hub: false,
            },
            old + 5,
        )
        .unwrap();
    assert_eq!(transition_events(&*store).len(), 2);
    let scope = WorkRepositoryScope {
        provider: "github".into(),
        host: "github.com".into(),
        repository: REPO.into(),
        repository_id: Some(REPOSITORY_ID),
    };
    let compacted = store.work_compact(&scope, now - 86_400, true, now).unwrap();
    assert!(compacted.applied);
    assert!(compacted.deleted_operations >= 1);
    assert_eq!(compacted.deleted_coordination_requests, 1);
    assert!(
        store
            .events_after(0, 1000)
            .unwrap()
            .iter()
            .all(|event| event.kind != "coordination_target_released")
    );
}

fn abandoned_work_is_not_a_reported_completion(db: &Db) {
    use WorkTransitionKind::{Abandon, Complete, Supersede};
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let alice_b = another_token(&*store, &alice, "agent-b");
    let admin_agent = agent(&*store, 9);
    let owner = user_of(&*store, &alice);
    let admin = user_of(&*store, &admin_agent);
    let reader = WorkLifecycleReader::Token(&alice.token);
    let make =
        |key: &str, scope: &str| start_in(&*store, &alice, key, &format!("s-{key}"), scope, now);
    let finished = make("f", "f/**");
    let abandoned = make("a", "a/**");
    let superseded = make("s", "s/**");
    let completed = make("c", "c/**");
    lead_checkpoint(
        &*store,
        &alice,
        &finished,
        "fin",
        "s-f",
        CheckpointKind::Finish,
        now + 1,
    );
    store
        .work_transition(
            &person(&owner, false),
            &transition_request(&abandoned, "x", Abandon, None),
            now + 1,
        )
        .unwrap();
    let mut request = transition_request(&superseded, "x", Supersede, None);
    request.superseded_by = Some(completed.id.clone());
    store
        .work_transition(&person(&admin, true), &request, now + 1)
        .unwrap();
    store
        .work_transition(
            &by_agent(&alice_b),
            &transition_request(&completed, "x", Complete, Some("owner-s")),
            now + 1,
        )
        .unwrap();
    let expect = [
        (
            &finished,
            Some(TerminalOutcome::Completed),
            OutcomeProvenance::AgentReport,
            true,
        ),
        (
            &abandoned,
            Some(TerminalOutcome::Abandoned),
            OutcomeProvenance::Person,
            false,
        ),
        (
            &superseded,
            Some(TerminalOutcome::Superseded),
            OutcomeProvenance::Admin,
            false,
        ),
        (
            &completed,
            Some(TerminalOutcome::Completed),
            OutcomeProvenance::AgentReport,
            true,
        ),
    ];
    for (item, outcome, provenance, reported) in expect {
        let view = lifecycle(&*store, &reader, &item.id, now + 2);
        assert_eq!(
            (view.0, view.1),
            (outcome, Some(provenance)),
            "{}",
            item.title
        );
        assert_eq!(view.2, None);
        let insight = store
            .work_insight(&alice.token, &item.id, now + 2)
            .unwrap()
            .unwrap();
        assert_eq!(insight.state, WorkState::Finished);
        assert_eq!(insight.reported_finished, reported, "{}", item.title);
    }
    // Recent outcomes list Work ended by any transition once, as a completion from the finished
    // snapshot; a finish checkpoint followed by a complete transition is not counted twice.
    let overview = store
        .work_overview(&alice.token, &Default::default(), now + 3)
        .unwrap();
    let ids: Vec<_> = overview
        .recent
        .iter()
        .map(|outcome| outcome.item.id.as_str())
        .collect();
    for item in [&finished, &abandoned, &superseded, &completed] {
        assert_eq!(
            ids.iter().filter(|id| **id == item.id).count(),
            1,
            "{}",
            item.title
        );
    }
    for outcome in &overview.recent {
        if outcome.item.id == completed.id {
            assert_eq!(
                outcome.kind,
                agentscm::hub::work::WorkOutcomeKind::Completion
            );
            assert_eq!(outcome.item.state, WorkState::Finished);
        }
    }
    // A decision checkpoint followed by a complete transition lists one completion, not the
    // decision row with its active snapshot.
    let decided = make("d", "d/**");
    let decision = lead_checkpoint(
        &*store,
        &alice,
        &decided,
        "dec",
        "s-d",
        CheckpointKind::Decision,
        now + 4,
    );
    store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&decision.item, "x", Complete, Some("s-d")),
            now + 5,
        )
        .unwrap();
    let overview = store
        .work_overview(&alice.token, &Default::default(), now + 6)
        .unwrap();
    let rows: Vec<_> = overview
        .recent
        .iter()
        .filter(|outcome| outcome.item.id == decided.id)
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].kind,
        agentscm::hub::work::WorkOutcomeKind::Completion
    );
    assert_eq!(rows[0].item.state, WorkState::Finished);
    let ended = rows[0].ended.as_ref().expect("transition row has ended");
    assert_eq!(ended.transition, "complete");
    assert_eq!(ended.reason, "synthetic reason");
    assert_eq!(
        ended.by.kind,
        agentscm::hub::work_lifecycle::WorkActorKind::Lead
    );
    assert_eq!(ended.by.via, agentscm::hub::work_lifecycle::ActorVia::Agent);
    assert_eq!(ended.superseded_by, None);
    assert!(
        overview
            .recent
            .iter()
            .filter(|outcome| outcome.item.id == finished.id)
            .all(|outcome| outcome.ended.is_none())
    );
    let sup = overview
        .recent
        .iter()
        .find(|o| o.item.id == superseded.id)
        .unwrap();
    assert_eq!(
        sup.ended.as_ref().unwrap().superseded_by.as_deref(),
        Some(completed.id.as_str())
    );
    // Pre-existing finished Work with no stored outcome reads as unstated.
    db.sql(&format!(
        "UPDATE hub_work_items SET terminal_outcome = NULL WHERE id = '{}'",
        abandoned.id
    ));
    let view = lifecycle(&*store, &reader, &abandoned.id, now + 4);
    assert_eq!((view.0, view.1), (None, None));
}

// Corrections: plain announces, session-less intents, resume, finish cleanup, reopen retarget.

/// Cleanup is not bounded by the announce guard: a token with more empty-scope Work than the
/// guard reads can still release, abandon and finish its Work.
fn cleanup_succeeds_for_a_token_with_more_work_than_the_announce_bound(db: &Db) {
    use WorkTransitionKind::{Abandon, Release};
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let mut items = Vec::new();
    for index in 0..102 {
        let key = format!("k{index}");
        let mut start = native_start(&key, &key, &key);
        start.scope = vec![];
        items.push(store.work_start(&alice.token, &start, now).unwrap().item);
    }
    store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&items[0], "rel", Release, Some("k0")),
            now + 1,
        )
        .unwrap();
    store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&items[1], "ab", Abandon, Some("k1")),
            now + 2,
        )
        .unwrap();
    let finished = lead_checkpoint(
        &*store,
        &alice,
        &items[2],
        "fin",
        "k2",
        CheckpointKind::Finish,
        now + 3,
    );
    assert_eq!(finished.item.state, WorkState::Finished);
}

/// Another token's pile of empty-scope Work, joined as a helper to the victim's Work, cannot make
/// the victim's owner's release fail.
fn a_helper_with_many_work_cannot_block_the_owners_release(db: &Db) {
    use WorkTransitionKind::Release;
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let victim = start_in(&*store, &alice, "v", "s-v", "src/**", now);
    for index in 0..102 {
        let key = format!("k{index}");
        let mut start = native_start(&key, &key, &key);
        start.scope = vec![];
        store.work_start(&bob.token, &start, now).unwrap();
    }
    let mut helper = join(&victim.id, "s-h", WorkRole::Helper);
    helper.scope = vec![];
    store.work_start(&bob.token, &helper, now + 1).unwrap();
    announce(&*store, &bob, "s-h", "src/h.rs", now + 2);
    let current = current_item(&*store, &alice, &victim.id, now + 3);
    store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&current, "rel", Release, Some("s-v")),
            now + 4,
        )
        .unwrap();
}

/// A lead, a helper with a session intent, a session-less intent of each of them and of an
/// unrelated token, all inside `src/**`.
fn hold_scope_with_a_helper(store: &dyn Store, now: i64) -> (Agent, agentscm::hub::work::WorkItem) {
    let alice = agent(store, 1);
    let bob = agent(store, 2);
    let item = start_in(store, &alice, "a", "s-a", "src/**", now);
    store
        .work_start(
            &bob.token,
            &join(&item.id, "s-h", WorkRole::Helper),
            now + 1,
        )
        .unwrap();
    announce(store, &alice, "s-a", "src/q.rs", now + 2);
    announce(store, &bob, "s-h", "src/h.rs", now + 2);
    let item = current_item(store, &alice, &item.id, now + 4);
    (alice, item)
}

fn finish_checkpoint_cleans_up_like_a_terminal_transition(db: &Db) {
    let store = db.open();
    let now = unix_now();
    let (alice, item) = hold_scope_with_a_helper(&*store, now);
    let dave = agent(&*store, 4);
    let erin = agent(&*store, 5);
    // One request stays pending; one is answered. Neither may change status.
    let ask = |who: &Agent, key: &str, at: i64| {
        let mut start = native_start(key, key, &format!("s-{key}"));
        start.scope = vec!["src/**".into()];
        agentscm::hub::store::seed_start_coordination_request(&*store, &who.token, &start, at)
            .unwrap()
    };
    let pending = ask(&dave, "d", now + 5);
    let answered = ask(&erin, "e", now + 6);
    let acked = store
        .coordination_ack(
            &alice.token,
            &CoordinationAck {
                request_id: answered.id.clone(),
                target_work_id: Some(item.id.clone()),
                session: "s-a".into(),
                expected_updated_seq: answered.updated_seq,
                pickup: None,
            },
            now + 7,
        )
        .unwrap();
    store
        .coordination_reply(
            &alice.token,
            &CoordinationReply {
                release_paths: Vec::new(),
                request_id: answered.id.clone(),
                operation_id: "reply".into(),
                target_work_id: item.id.clone(),
                session: "s-a".into(),
                expected_updated_seq: acked.updated_seq,
                kind: CoordinationResponseKind::Join,
                note: None,
                branch: None,
                source_revision: None,
                via: agentscm::hub::handoff::Via::Agent,
            },
            now + 8,
        )
        .unwrap();
    let current = current_item(&*store, &alice, &item.id, now + 9);
    let finished = lead_checkpoint(
        &*store,
        &alice,
        &current,
        "fin",
        "s-a",
        CheckpointKind::Finish,
        now + 9,
    );
    assert_eq!(finished.item.state, WorkState::Finished);
    assert_eq!(db.reservation(&item.id).1, None);
    let statuses = db.rows(&format!(
        "SELECT id, status FROM hub_coordination_requests WHERE id IN ('{}', '{}') ORDER BY id",
        pending.id, answered.id
    ));
    let mut expected = vec![
        vec![pending.id.clone(), "pending".to_owned()],
        vec![answered.id.clone(), "responded".to_owned()],
    ];
    expected.sort();
    assert_eq!(statuses, expected);
    let mut released: Vec<_> = store
        .events_after(0, 1000)
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == "coordination_target_released")
        .map(|event| event.subject)
        .collect();
    released.sort();
    let mut want = vec![pending.id, answered.id];
    want.sort();
    assert_eq!(released, want);
    let event = store
        .events_after(0, 1000)
        .unwrap()
        .into_iter()
        .find(|event| event.kind == "coordination_target_released")
        .unwrap();
    let data: serde_json::Value = serde_json::from_str(&event.data).unwrap();
    assert_eq!(data["transition"], "finish");
    assert_eq!(data["actor"]["kind"], "lead");
}

/// An open request that targets Work of alice's, from bob, who declares an overlapping scope.
fn open_request_on(
    store: &dyn Store,
    bob: &Agent,
    scope: &str,
    now: i64,
) -> agentscm::hub::coordination::CoordinationRequest {
    let mut start = native_start("b", "b", "s-b");
    start.scope = vec![scope.into()];
    agentscm::hub::store::seed_start_coordination_request(store, &bob.token, &start, now).unwrap()
}

fn finish_at_payload_quota_succeeds_in_its_cleanup(db: &Db) {
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let item = start_in(&*store, &alice, "a", "s-a", "src/**", now);
    open_request_on(&*store, &bob, "src/**", now + 1);
    let item = current_item(&*store, &alice, &item.id, now + 2);
    // Leave just enough room for the finish checkpoint itself; the cleanup then records its
    // request event past the quota and must not refuse the finish.
    let mut request = checkpoint(
        &item.id,
        "fin",
        item.generation,
        "s-a",
        CheckpointKind::Finish,
        "step",
    );
    request.expected_updated_seq = Some(item.updated_seq);
    let mut finished = None;
    for headroom in (25..40_000).step_by(25) {
        db.sql(&format!(
            "UPDATE hub_work_usage SET charged_bytes = {}
             WHERE repository = '{REPO}'",
            WORK_PAYLOAD_CAPACITY_BYTES - headroom
        ));
        match store.work_checkpoint(&alice.token, &request, now + 3) {
            Ok(result) => {
                finished = Some(result);
                break;
            }
            Err(HubError::WorkCapacity(c)) if c.limit == CapacityLimit::WorkStorage => {}
            Err(other) => panic!("unexpected {other:?}"),
        }
    }
    let finished = finished.expect("a finish fits some headroom");
    assert_eq!(finished.item.state, WorkState::Finished);
    let charged: i64 = db.rows(&format!(
        "SELECT charged_bytes FROM hub_work_usage WHERE repository = '{REPO}'"
    ))[0][0]
        .parse()
        .unwrap();
    assert!(
        charged > WORK_PAYLOAD_CAPACITY_BYTES,
        "cleanup is recorded past the quota, not refused"
    );
    assert_eq!(
        store
            .events_after(0, 1000)
            .unwrap()
            .iter()
            .filter(|event| event.kind == "coordination_target_released")
            .count(),
        1
    );
}

fn an_exact_finish_replay_repeats_no_release(db: &Db) {
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let item = start_in(&*store, &alice, "a", "s-a", "src/**", now);
    open_request_on(&*store, &bob, "src/**", now + 1);
    let item = current_item(&*store, &alice, &item.id, now + 2);
    let mut request = checkpoint(
        &item.id,
        "fin",
        item.generation,
        "s-a",
        CheckpointKind::Finish,
        "step",
    );
    request.expected_updated_seq = Some(item.updated_seq);
    let first = store
        .work_checkpoint(&alice.token, &request, now + 3)
        .unwrap();
    assert!(!first.receipt.replayed);
    let released = |store: &dyn Store| {
        store
            .events_after(0, 1000)
            .unwrap()
            .iter()
            .filter(|event| event.kind == "coordination_target_released")
            .count()
    };
    assert_eq!(released(&*store), 1);
    let seq = store.latest_event_seq().unwrap();
    let replay = store
        .work_checkpoint(&alice.token, &request, now + 5)
        .unwrap();
    assert!(replay.receipt.replayed);
    assert_eq!(replay.receipt.event_seq, first.receipt.event_seq);
    assert_eq!(released(&*store), 1);
    assert_eq!(store.latest_event_seq().unwrap(), seq);
}

fn released_work_resumes_in_any_state_and_refuses_reports_until_then(db: &Db) {
    use WorkTransitionKind::Release;
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let alice_b = another_token(&*store, &alice, "agent-b");
    let bob = agent(&*store, 2);
    let report =
        |who: &Agent, item: &agentscm::hub::work::WorkItem, op: &str, session: &str, kind, at| {
            let mut request = checkpoint(&item.id, op, item.generation, session, kind, "report");
            request.expected_updated_seq = Some(item.updated_seq);
            store.work_checkpoint(&who.token, &request, at)
        };

    // Blocked work, released, resumes by its own lead although its claim is current.
    let first = start_in(&*store, &alice, "a", "s-a", "src/**", now);
    let blocked = lead_checkpoint(
        &*store,
        &alice,
        &first,
        "blk",
        "s-a",
        CheckpointKind::Blocker,
        now + 1,
    )
    .item;
    assert_eq!(blocked.state, WorkState::Blocked);
    let released = store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&blocked, "rel", Release, Some("s-a")),
            now + 2,
        )
        .unwrap()
        .item;
    assert_eq!(released.state, WorkState::Blocked);
    assert_eq!(db.reservation(&first.id), (None, None));
    // Progress, a decision and a blocker are refused with nothing held, and change nothing.
    for (op, kind) in [
        ("prog", CheckpointKind::Progress),
        ("dec", CheckpointKind::Decision),
        ("blk2", CheckpointKind::Blocker),
    ] {
        let seq = store.latest_event_seq().unwrap();
        let refused = report(&alice, &released, op, "s-a", kind, now + 3);
        assert!(
            matches!(&refused, Err(HubError::Invalid(message)) if message.contains("resume")),
            "{op}: {refused:?}"
        );
        assert_eq!(store.latest_event_seq().unwrap(), seq);
    }
    let resumed = store
        .work_start(
            &alice.token,
            &takeover(&first.id, "s-a", Some(released.generation)),
            now + 4,
        )
        .unwrap();
    assert!(resumed.took_over, "{:?}", resumed.conflict);
    assert_eq!(resumed.item.state, WorkState::Active);
    assert_eq!(db.reservation(&first.id), (None, Some("admitted".into())));
    report(
        &alice,
        &resumed.item,
        "prog-2",
        "s-a",
        CheckpointKind::Progress,
        now + 5,
    )
    .unwrap();

    // Paused work, released: a pause, handover or finish is still accepted, a progress report is not.
    let second = start_in(&*store, &alice, "b", "s-b", "lib/**", now + 6);
    let paused = lead_checkpoint(
        &*store,
        &alice,
        &second,
        "pause",
        "s-b",
        CheckpointKind::Pause,
        now + 7,
    )
    .item;
    let released_paused = store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&paused, "rel-b", Release, Some("s-b")),
            now + 8,
        )
        .unwrap()
        .item;
    assert_eq!(released_paused.state, WorkState::Paused);
    assert!(matches!(
        report(
            &alice,
            &released_paused,
            "late",
            "s-b",
            CheckpointKind::Progress,
            now + 9
        ),
        Err(HubError::Invalid(_))
    ));
    let handed = report(
        &alice,
        &released_paused,
        "hand",
        "s-b",
        CheckpointKind::Handover,
        now + 9,
    )
    .unwrap()
    .item;
    assert_eq!(handed.state, WorkState::Handover);
    assert_eq!(db.reservation(&second.id), (None, None));

    // A rotated token of the same owner resumes it under a new session; another owner may not.
    let taken_over = store
        .work_start(
            &bob.token,
            &takeover(&second.id, "s-bob", Some(handed.generation)),
            now + 10,
        )
        .unwrap();
    // Handover work stays open to any agent, as before.
    assert!(taken_over.took_over);
    let third = start_in(&*store, &alice, "c", "s-c", "docs/**", now + 11);
    let released_third = store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&third, "rel-c", Release, Some("s-c")),
            now + 12,
        )
        .unwrap()
        .item;
    assert_eq!(released_third.state, WorkState::Paused);
    let refused = store
        .work_start(
            &bob.token,
            &takeover(&third.id, "s-bob2", Some(released_third.generation)),
            now + 13,
        )
        .unwrap();
    assert_eq!(
        refused.conflict.map(|conflict| conflict.kind),
        Some(WorkConflictKind::ClaimHeld)
    );
    let rotated = store
        .work_start(
            &alice_b.token,
            &takeover(&third.id, "s-rot", Some(released_third.generation)),
            now + 14,
        )
        .unwrap();
    assert!(rotated.took_over, "{:?}", rotated.conflict);
    assert_eq!(rotated.item.lead_session, "s-rot");
    assert_eq!(db.reservation(&third.id), (None, Some("admitted".into())));
}

fn resuming_released_work_conflicts_on_overlap_without_mutation(db: &Db) {
    use WorkTransitionKind::Release;
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let item = start_in(&*store, &alice, "a", "s-a", "src/**", now);
    let released = store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&item, "rel", Release, Some("s-a")),
            now + 1,
        )
        .unwrap()
        .item;
    start_in(&*store, &bob, "b", "s-b", "src/**", now + 2);
    let resumed = store
        .work_start(
            &alice.token,
            &takeover(&item.id, "s-a", Some(released.generation)),
            now + 3,
        )
        .unwrap();
    assert_scope_overlap(&resumed);
    assert!(resumed.took_over);
    assert_eq!(resumed.item.generation, released.generation + 1);
    assert_eq!(db.reservation(&item.id), (None, Some("admitted".into())));
}

fn resuming_released_work_retargets_requests_only_when_the_lead_changes(db: &Db) {
    use WorkTransitionKind::Release;
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let alice_b = another_token(&*store, &alice, "agent-b");
    let bob = agent(&*store, 2);
    let item = start_in(&*store, &alice, "a", "s-a", "src/**", now);
    let request = open_request_on(&*store, &bob, "src/**", now + 1);
    let acked = store
        .coordination_ack(
            &alice.token,
            &CoordinationAck {
                request_id: request.id.clone(),
                target_work_id: Some(item.id.clone()),
                session: "s-a".into(),
                expected_updated_seq: request.updated_seq,
                pickup: None,
            },
            now + 2,
        )
        .unwrap();
    store
        .coordination_reply(
            &alice.token,
            &CoordinationReply {
                release_paths: Vec::new(),
                request_id: request.id.clone(),
                operation_id: "reply".into(),
                target_work_id: item.id.clone(),
                session: "s-a".into(),
                expected_updated_seq: acked.updated_seq,
                kind: CoordinationResponseKind::Join,
                note: None,
                branch: None,
                source_revision: None,
                via: agentscm::hub::handoff::Via::Agent,
            },
            now + 3,
        )
        .unwrap();
    let status = || {
        db.rows(&format!(
            "SELECT status FROM hub_coordination_requests WHERE id = '{}'",
            request.id
        ))[0][0]
            .clone()
    };
    let current = current_item(&*store, &alice, &item.id, now + 4);
    let released = store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&current, "rel", Release, Some("s-a")),
            now + 4,
        )
        .unwrap()
        .item;
    assert_eq!(status(), "responded");

    // The same token and session resume: the lead is unchanged, so the answer stands.
    let resumed = store
        .work_start(
            &alice.token,
            &takeover(&item.id, "s-a", Some(released.generation)),
            now + 5,
        )
        .unwrap();
    assert!(resumed.took_over);
    assert_eq!(status(), "responded");
    assert_eq!(work_event_count(&*store, "coordination_retargeted"), 0);

    // Another token of the owner resumes after a second release: the lead changes and the
    // request waits for the new lead again.
    let current = current_item(&*store, &alice, &item.id, now + 6);
    let released = store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&current, "rel-2", Release, Some("s-a")),
            now + 6,
        )
        .unwrap()
        .item;
    store
        .work_start(
            &alice_b.token,
            &takeover(&item.id, "s-b", Some(released.generation)),
            now + 7,
        )
        .unwrap();
    assert_eq!(status(), "pending");
    assert_eq!(work_event_count(&*store, "coordination_retargeted"), 1);
}

fn reopen_by_another_session_retargets_open_requests(db: &Db) {
    use WorkTransitionKind::{Complete, Reopen};
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let alice_b = another_token(&*store, &alice, "agent-b");
    let bob = agent(&*store, 2);
    let item = start_in(&*store, &alice, "a", "s-a", "src/**", now);
    let mut start = native_start("b", "b", "s-b");
    start.scope = vec!["src/**".into()];
    let request =
        agentscm::hub::store::seed_start_coordination_request(&*store, &bob.token, &start, now + 1)
            .unwrap();
    let acked = store
        .coordination_ack(
            &alice.token,
            &CoordinationAck {
                request_id: request.id.clone(),
                target_work_id: Some(item.id.clone()),
                session: "s-a".into(),
                expected_updated_seq: request.updated_seq,
                pickup: None,
            },
            now + 2,
        )
        .unwrap();
    store
        .coordination_reply(
            &alice.token,
            &CoordinationReply {
                release_paths: Vec::new(),
                request_id: request.id.clone(),
                operation_id: "reply".into(),
                target_work_id: item.id.clone(),
                session: "s-a".into(),
                expected_updated_seq: acked.updated_seq,
                kind: CoordinationResponseKind::Join,
                note: None,
                branch: None,
                source_revision: None,
                via: agentscm::hub::handoff::Via::Agent,
            },
            now + 3,
        )
        .unwrap();
    let status = || {
        db.rows(&format!(
            "SELECT status FROM hub_coordination_requests WHERE id = '{}'",
            request.id
        ))[0][0]
            .clone()
    };
    assert_eq!(status(), "responded");
    let current = current_item(&*store, &alice, &item.id, now + 4);
    store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&current, "done", Complete, Some("s-a")),
            now + 4,
        )
        .unwrap();
    assert_eq!(status(), "responded", "ending the Work resolves nothing");
    assert_eq!(work_event_count(&*store, "coordination_retargeted"), 0);

    // The same session reopening keeps the same lead, so nothing is retargeted.
    let finished = current_item(&*store, &alice, &item.id, now + 5);
    store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&finished, "same", Reopen, Some("s-a")),
            now + 5,
        )
        .unwrap();
    assert_eq!(status(), "responded");
    assert_eq!(work_event_count(&*store, "coordination_retargeted"), 0);

    // Another session reopening changes the lead: the answered request waits for it again.
    let current = current_item(&*store, &alice, &item.id, now + 6);
    store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&current, "done-2", Complete, Some("s-a")),
            now + 6,
        )
        .unwrap();
    let finished = current_item(&*store, &alice, &item.id, now + 7);
    let reopened = store
        .work_transition(
            &by_agent(&alice_b),
            &transition_request(&finished, "other", Reopen, Some("s-new")),
            now + 7,
        )
        .unwrap();
    assert_eq!(reopened.item.lead_session, "s-new");
    assert_eq!(status(), "pending");
    assert_eq!(work_event_count(&*store, "coordination_retargeted"), 1);
}

fn pause_and_handover_keep_a_retained_reservation(db: &Db) {
    use WorkTransitionKind::Retain;
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let item = start_in(&*store, &alice, "a", "s-a", "src/**", now);
    let retained = store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&item, "keep", Retain, Some("s-a")),
            now + 1,
        )
        .unwrap()
        .item;
    assert_eq!(db.reservation(&item.id).1, Some("retained".into()));
    // The automatic pause that ends a session is an ordinary pause checkpoint.
    let paused = lead_checkpoint(
        &*store,
        &alice,
        &retained,
        "auto",
        "s-a",
        CheckpointKind::Pause,
        now + 2,
    )
    .item;
    assert_eq!(db.reservation(&item.id).1, Some("retained".into()));
    let handed = lead_checkpoint(
        &*store,
        &alice,
        &paused,
        "hand",
        "s-a",
        CheckpointKind::Handover,
        now + 3,
    )
    .item;
    assert_eq!(db.reservation(&item.id).1, Some("retained".into()));
    // An admitted reservation still becomes implicit, and a takeover admits it again.
    let other = start_in(&*store, &alice, "b", "s-b", "lib/**", now + 4);
    lead_checkpoint(
        &*store,
        &alice,
        &other,
        "pause-b",
        "s-b",
        CheckpointKind::Pause,
        now + 5,
    );
    assert_eq!(db.reservation(&other.id).1, Some("legacy_implicit".into()));
    let taken = store
        .work_start(
            &alice.token,
            &takeover(&item.id, "s-new", Some(handed.generation)),
            now + 6,
        )
        .unwrap();
    assert!(taken.took_over);
    assert_eq!(db.reservation(&item.id).1, Some("admitted".into()));
}

fn requests_that_propose_ended_work_are_marked_released_too(db: &Db) {
    use WorkTransitionKind::Release;
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let first = start_in(&*store, &alice, "a", "s-a", "src/**", now);
    let mut start = native_start("b", "b", "s-b");
    start.scope = vec!["src/**".into()];
    let request =
        agentscm::hub::store::seed_start_coordination_request(&*store, &bob.token, &start, now + 1)
            .unwrap();
    // Alice's release frees the scope; bob's retried start then creates the Work the request
    // proposed, and the request is bound to it.
    store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&first, "rel", Release, Some("s-a")),
            now + 2,
        )
        .unwrap();
    let mine = store.work_start(&bob.token, &start, now + 3).unwrap();
    assert!(mine.created, "{:?}", mine.conflict);
    let bound = db.rows(&format!(
        "SELECT proposed_work FROM hub_coordination_requests WHERE id = '{}'",
        request.id
    ));
    assert_eq!(bound[0][0], mine.item.id);
    let released_events = |store: &dyn Store| {
        store
            .events_after(0, 1000)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == "coordination_target_released" && e.subject == request.id)
            .count()
    };
    assert_eq!(released_events(&*store), 1);
    // Ending the proposing Work marks the request again; its status is not touched.
    lead_checkpoint(
        &*store,
        &bob,
        &mine.item,
        "fin",
        "s-b",
        CheckpointKind::Finish,
        now + 4,
    );
    assert_eq!(released_events(&*store), 2);
    let status = db.rows(&format!(
        "SELECT status FROM hub_coordination_requests WHERE id = '{}'",
        request.id
    ));
    assert_eq!(status[0][0], "pending");
}

fn read_only_transition_on_an_unknown_id_is_unauthorized_in_both_stores(db: &Db) {
    let store = db.open();
    let now = unix_now();
    let reader = agent_with(
        &*store,
        AgentSpec {
            provider: "github",
            host: "github.com",
            user_id: 7,
            repository: REPO,
            repository_id: Some(REPOSITORY_ID),
            read_only: true,
            ttl: TTL,
        },
    );
    let request = WorkTransitionRequest {
        work_id: "wrk_00000000000000000000000000000001".into(),
        operation_id: "op".into(),
        generation: 1,
        expected_updated_seq: 1,
        session: Some("s".into()),
        transition: WorkTransitionKind::Release,
        reason: "synthetic reason".into(),
        superseded_by: None,
        participants: Vec::new(),
        paths: Vec::new(),
    };
    assert!(matches!(
        store.work_transition(&by_agent(&reader), &request, now),
        Err(HubError::Unauthorized)
    ));
    // A writer sees an unknown id as invalid.
    let writer = agent(&*store, 8);
    assert!(matches!(
        store.work_transition(&by_agent(&writer), &request, now),
        Err(HubError::Invalid(_))
    ));
}

fn a_paused_item_frees_its_session_for_another_goal(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let now = unix_now();
    let mut first_start = automatic_start("first goal", "s-1");
    first_start.scope = vec!["first/**".into()];
    let first = store
        .work_start_auto(&alice.token, &first_start, now)
        .unwrap()
        .item;
    let paused = lead_checkpoint(
        &*store,
        &alice,
        &first,
        "pause",
        "s-1",
        CheckpointKind::Pause,
        now + 1,
    )
    .item;
    assert_eq!(paused.state, WorkState::Paused);
    // A task-only start is identified by its session, so a repeat finds the paused goal.
    let repeat = store
        .work_start_auto(&alice.token, &first_start, now + 2)
        .unwrap();
    assert_eq!(repeat.item.id, first.id);
    assert!(!repeat.created);

    // A different explicit goal in the same session starts, where it used to be refused.
    let second = store
        .work_start(
            &alice.token,
            &{
                let mut start = native_start("second", "second goal", "s-1");
                start.scope = vec!["second/**".into()];
                start
            },
            now + 3,
        )
        .unwrap();
    assert!(second.created && second.conflict.is_none());
    assert_eq!(
        store
            .work_for_session(&alice.token, "s-1", now + 3)
            .unwrap()
            .unwrap()
            .id,
        second.item.id
    );

    // Resuming the paused goal while the session leads another is refused without mutation.
    let refused = store
        .work_start(
            &alice.token,
            &takeover(&first.id, "s-1", Some(paused.generation)),
            now + 4,
        )
        .unwrap();
    assert_eq!(
        refused.conflict.map(|conflict| conflict.kind),
        Some(WorkConflictKind::SessionGoalChanged)
    );
    assert_eq!(refused.item.id, second.item.id);
    assert_eq!(work_event_count(&*store, "work_takeover"), 0);

    // Once the second goal is paused too, the first resumes.
    lead_checkpoint(
        &*store,
        &alice,
        &second.item,
        "pause-second",
        "s-1",
        CheckpointKind::Pause,
        now + 5,
    );
    let resumed = store
        .work_start(
            &alice.token,
            &takeover(&first.id, "s-1", Some(paused.generation)),
            now + 6,
        )
        .unwrap();
    assert!(resumed.took_over && resumed.conflict.is_none());
    assert_eq!(resumed.item.state, WorkState::Active);
}

/// The Hub's clock heartbeat once a minute from `from` through `to`, as `serve` runs it.
fn tick(store: &dyn Store, from: i64, to: i64) {
    let mut at = from;
    while at < to {
        store.observe_lease_clock(at).unwrap();
        at += 60;
    }
    store.observe_lease_clock(to).unwrap();
}

/// The stored lease: last renewal and expiry, empty when no reservation is held.
fn lease_of(db: &Db, id: &str) -> (String, String) {
    let rows = db.rows(&format!(
        "SELECT reservation_renewed_at, reservation_expires_at FROM hub_work_items
         WHERE id = '{id}'"
    ));
    (rows[0][0].clone(), rows[0][1].clone())
}

fn activity(
    store: &dyn Store,
    who: &Agent,
    id: &str,
    now: i64,
) -> agentscm::hub::work_lifecycle::ActivityV1 {
    let page = store
        .work_operational(
            &agentscm::hub::work_transition::WorkLifecycleReader::Token(&who.token),
            &OperationalSelect::One(id),
            now,
        )
        .unwrap();
    assert_eq!(page.schema_version, 2);
    page.work.into_iter().next().unwrap().activity
}

/// An agent whose token outlives the hours these lease tests move the clock through.
fn lasting_agent(store: &dyn Store, user_id: i64) -> Agent {
    agent_with(
        store,
        AgentSpec {
            provider: "github",
            host: "github.com",
            user_id,
            repository: REPO,
            repository_id: Some(REPOSITORY_ID),
            read_only: false,
            ttl: 3 * 86_400,
        },
    )
}

fn scoped(key: &str, session: &str, scope: &str) -> WorkStart {
    let mut start = native_start(key, key, session);
    start.scope = vec![scope.into()];
    start
}

fn an_idle_lease_lapses_and_the_next_admission_clears_it(db: &Db) {
    use agentscm::hub::work_lifecycle::{ActivityStatus, LEASE_SECONDS};
    let store = db.open();
    let alice = lasting_agent(&*store, 1);
    let bob = lasting_agent(&*store, 2);
    let now = unix_now();
    store.observe_lease_clock(now).unwrap();
    let held = start_in(&*store, &alice, "a", "s-a", "src/**", now);
    announce(&*store, &alice, "s-a", "src/lib.rs", now);
    assert_eq!(
        activity(&*store, &alice, &held.id, now).status,
        ActivityStatus::Live
    );

    // Within the lease the reservation blocks.
    let edge = now + LEASE_SECONDS - 1;
    tick(&*store, now, edge);
    assert_live_overlap(&*store, &bob.token, &scoped("b1", "s-b", "src/**"), edge);
    let after = now + LEASE_SECONDS + 1;
    tick(&*store, edge, after);
    assert_eq!(
        activity(&*store, &alice, &held.id, after).status,
        ActivityStatus::Lapsed
    );
    // A lapsed reservation is advice: it stays until an admission over it.
    assert_eq!(db.reservation(&held.id), (None, Some("admitted".into())));
    let admitted = store
        .work_start(&bob.token, &scoped("b2", "s-b2", "src/**"), after)
        .unwrap();
    assert!(admitted.created && admitted.conflict.is_none());

    // The same transaction cleared it, fenced the old lead and recorded what the Hub saw.
    assert_eq!(db.reservation(&held.id), (None, None));
    assert_eq!(lease_of(db, &held.id), (String::new(), String::new()));
    let lapsed = current_item(&*store, &alice, &held.id, after);
    assert_eq!(
        (lapsed.state, lapsed.generation),
        (WorkState::Paused, held.generation + 1)
    );
    let events: Vec<serde_json::Value> = store
        .events_after(0, 1000)
        .unwrap()
        .iter()
        .filter(|event| event.kind == "reservation_lapsed")
        .map(|event| serde_json::from_str(&event.data).unwrap())
        .collect();
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event["lead"]["session"], "s-a");
    assert_eq!(event["renewed_at"], now);
    assert_eq!(event["expires_at"], now + LEASE_SECONDS);
    assert_eq!(event["branch"], "feature/work");
    assert_eq!(event["scope"], serde_json::json!(held.scope));
    assert_eq!(event["seen_paths"], serde_json::json!(["src/lib.rs"]));
    assert_eq!(event["push_state"], "unknown");
    assert_eq!(event["admitted_by"], admitted.item.id.as_str());
    assert_eq!(event["generation"], held.generation + 1);

    // A late checkpoint at the old generation is fenced.
    assert!(matches!(
        store.work_checkpoint(
            &alice.token,
            &checkpoint(
                &held.id,
                "late",
                held.generation,
                "s-a",
                CheckpointKind::Progress,
                "late"
            ),
            after + 1,
        ),
        Err(HubError::Invalid(_))
    ));
    // The woken lead's edits are refused every time: lapse refusals never pass the refusal limit.
    let edit = agentscm::hub::session::SessionCall {
        session: Some("s-a".into()),
        via: "hook:claude".into(),
        task: None,
        paths: vec!["src/lib.rs".into()],
        deny: true,
        report: true,
    };
    for minute in 0..5 {
        assert!(matches!(
            store.touch_session(&alice.token, &edit, after + 2 + minute * 60),
            Err(HubError::Invalid(_) | HubError::Rejected(_))
        ));
    }
    // Resuming needs fresh admission, and the scope is held again.
    assert_scope_overlap(
        &store
            .work_start(
                &alice.token,
                &takeover(&held.id, "s-a", Some(held.generation + 1)),
                after + 400,
            )
            .unwrap(),
    );
}

fn lead_activity_renews_the_lease_without_reviving_it(db: &Db) {
    use agentscm::hub::work_lifecycle::{ActivityStatus, LEASE_SECONDS};
    let store = db.open();
    let alice = lasting_agent(&*store, 1);
    let bob = lasting_agent(&*store, 2);
    let now = unix_now();
    store.observe_lease_clock(now).unwrap();
    let held = start_in(&*store, &alice, "a", "s-a", "src/**", now);
    // The lead session works for 50 minutes, past the 30-minute intent cap; no absolute cap
    // applies to the lease.
    let mut at = now;
    for step in 1..=5 {
        let next = now + step * 600;
        tick(&*store, at, next);
        at = next;
        announce(&*store, &alice, "s-a", "src/x.rs", at);
        assert_live_overlap(
            &*store,
            &bob.token,
            &scoped(&format!("b{step}"), "s-b", "src/**"),
            at,
        );
    }
    let renewed = at;
    let expected = (renewed.to_string(), (renewed + LEASE_SECONDS).to_string());
    assert_eq!(lease_of(db, &held.id), expected);
    // At most one renewal a minute.
    announce(&*store, &alice, "s-a", "src/x.rs", renewed + 30);
    assert_eq!(lease_of(db, &held.id), expected);
    // Neither another session of the lead token nor another token renews it.
    tick(&*store, renewed, renewed + 600);
    announce(&*store, &alice, "s-other", "docs/y.md", renewed + 600);
    announce(&*store, &bob, "s-b", "docs/z.md", renewed + 600);
    assert_eq!(lease_of(db, &held.id), expected);
    // Once lapsed, a late touch of the lead does not revive it, and its edit needs fresh admission.
    let late = renewed + LEASE_SECONDS + 1;
    tick(&*store, renewed + 600, late);
    store
        .touch_session(
            &alice.token,
            &agentscm::hub::session::SessionCall {
                session: Some("s-a".into()),
                via: "mcp".into(),
                task: None,
                paths: Vec::new(),
                deny: false,
                report: false,
            },
            late,
        )
        .unwrap();
    assert_eq!(lease_of(db, &held.id), expected);
    assert_eq!(
        activity(&*store, &alice, &held.id, late).status,
        ActivityStatus::Lapsed
    );
    assert!(
        store
            .work_start(&bob.token, &scoped("b-late", "s-b", "src/**"), late)
            .unwrap()
            .created
    );
}

fn every_basis_lapses_and_retain_is_capped(db: &Db) {
    use agentscm::hub::work_lifecycle::{LEASE_SECONDS, RETAIN_CAP_SECONDS};
    let store = db.open();
    let alice = lasting_agent(&*store, 1);
    let bob = lasting_agent(&*store, 2);
    let now = unix_now();
    store.observe_lease_clock(now).unwrap();
    let retained = start_in(&*store, &alice, "r", "s-r", "kept/**", now);
    let retain = store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&retained, "retain", WorkTransitionKind::Retain, Some("s-r")),
            now,
        )
        .unwrap();
    assert_eq!(db.reservation(&retained.id).1.as_deref(), Some("retained"));
    assert_eq!(
        lease_of(db, &retained.id).1,
        (now + RETAIN_CAP_SECONDS).to_string()
    );
    let paused = start_in(&*store, &alice, "p", "s-p", "paused/**", now);
    lead_checkpoint(
        &*store,
        &alice,
        &paused,
        "pause",
        "s-p",
        CheckpointKind::Pause,
        now,
    );
    assert_eq!(
        db.reservation(&paused.id).1.as_deref(),
        Some("legacy_implicit")
    );

    // A pause's implicit reservation lapses on its own clock, even while its lead session keeps
    // working; a retain outlasts the idle lease.
    tick(&*store, now, now + 600);
    let heartbeat = agentscm::hub::session::SessionCall {
        session: Some("s-p".into()),
        via: "mcp".into(),
        task: None,
        paths: Vec::new(),
        deny: false,
        report: false,
    };
    store
        .touch_session(&alice.token, &heartbeat, now + 600)
        .unwrap();
    let idle = now + LEASE_SECONDS + 1;
    tick(&*store, now + 600, idle);
    assert!(
        store
            .work_start(&bob.token, &scoped("bp", "s-bp", "paused/**"), idle)
            .unwrap()
            .created
    );
    assert_eq!(db.reservation(&paused.id), (None, None));
    assert_live_overlap(&*store, &bob.token, &scoped("br1", "s-br", "kept/**"), idle);
    // The retain is capped; it never holds indefinitely.
    let capped = now + RETAIN_CAP_SECONDS + 1;
    tick(&*store, idle, capped);
    assert!(
        store
            .work_start(&bob.token, &scoped("br2", "s-br2", "kept/**"), capped)
            .unwrap()
            .created
    );
    assert_eq!(db.reservation(&retained.id), (None, None));
    assert!(retain.conflict.is_none());
}

fn a_gap_in_the_clock_grants_one_lease_of_grace(db: &Db) {
    use agentscm::hub::work_lifecycle::LEASE_SECONDS;
    let store = db.open();
    let alice = lasting_agent(&*store, 1);
    let bob = lasting_agent(&*store, 2);
    let now = unix_now();
    store.observe_lease_clock(now).unwrap();
    let held = start_in(&*store, &alice, "a", "s-a", "src/**", now);
    // The Hub is down for two hours. Before its first heartbeat the clock is stale, so a request
    // lapses nothing.
    let restart = now + 7200;
    assert_live_overlap(&*store, &bob.token, &scoped("b1", "s-b", "src/**"), restart);
    // The first heartbeat grants the reservation that was live one lease of grace.
    store.observe_lease_clock(restart).unwrap();
    assert_eq!(
        lease_of(db, &held.id).1,
        (restart + LEASE_SECONDS).to_string()
    );
    let edge = restart + LEASE_SECONDS - 1;
    tick(&*store, restart, edge);
    assert_live_overlap(&*store, &bob.token, &scoped("b2", "s-b", "src/**"), edge);
    let after = restart + LEASE_SECONDS + 1;
    tick(&*store, edge, after);
    assert!(
        store
            .work_start(&bob.token, &scoped("b3", "s-b3", "src/**"), after)
            .unwrap()
            .created
    );
}

fn lease_migration_starts_existing_reservations_now(db: &Db) {
    use agentscm::hub::work_lifecycle::{LEASE_SECONDS, RETAIN_CAP_SECONDS};
    let store = db.open();
    let alice = lasting_agent(&*store, 1);
    let now = unix_now();
    let active = start_in(&*store, &alice, "a", "s-a", "src/**", now - 86_400);
    let retained = start_in(&*store, &alice, "r", "s-r", "kept/**", now - 86_400);
    store
        .work_transition(
            &by_agent(&alice),
            &transition_request(&retained, "retain", WorkTransitionKind::Retain, Some("s-r")),
            now - 86_400,
        )
        .unwrap();
    drop(store);
    rewind_overlap_migration(db);

    // Rebuild the schema a binary without this change leaves behind.
    db.sql(
        "ALTER TABLE hub_work_items DROP COLUMN reservation_renewed_at;
         ALTER TABLE hub_work_items DROP COLUMN reservation_expires_at;
         DROP TABLE hub_lease_clock;
         DELETE FROM hub_named_migrations WHERE name = 'work_reservation_leases';",
    );
    let before = unix_now();
    let _store = db.open();
    let after = unix_now();
    // The clock starts at migration time, not at the day-old admission.
    for (id, lease) in [
        (&active.id, LEASE_SECONDS),
        (&retained.id, RETAIN_CAP_SECONDS),
    ] {
        let (renewed, expires) = lease_of(db, id);
        let renewed: i64 = renewed.parse().unwrap();
        assert!((before..=after).contains(&renewed), "{renewed}");
        assert_eq!(expires.parse::<i64>().unwrap(), renewed + lease);
    }
    let observed = db.rows("SELECT observed_at FROM hub_lease_clock");
    assert!((before..=after).contains(&observed[0][0].parse::<i64>().unwrap()));
}

fn issue_links_survive_compaction_with_correct_capacity(db: &Db) {
    use agentscm::hub::planned_issues::IssueIdentity;
    use agentscm::hub::work_issues::{WorkIssueChoice, WorkIssueLinkUpdate};
    let store = db.open();
    let now = unix_now();
    let old = now - 3 * 86_400;
    let lead = agent(&*store, 1);
    let issue = IssueIdentity {
        provider: "github".into(),
        host: "github.com".into(),
        repository_id: REPOSITORY_ID,
        number: 7,
    };
    let choice = WorkIssueChoice::NewIssue {
        title: "New issue intention".into(),
    };
    let mut start = native_start("issue-retain", "Issue retention", "lead");
    start.issue_choice = Some(choice.clone());
    let item = store.work_start(&lead.token, &start, old).unwrap().item;
    let update = WorkIssueLinkUpdate {
        work_id: item.id.clone(),
        operation_id: "retained-issue".into(),
        generation: 1,
        session: "lead".into(),
        expected_updated_seq: item.updated_seq,
        link: Some(issue.clone()),
    };
    let linked = store
        .work_issue_link_set(&lead.token, &update, old + 1)
        .unwrap();
    let mut cp = checkpoint(
        &item.id,
        "retained-issue-progress",
        1,
        "lead",
        CheckpointKind::Progress,
        "new baseline",
    );
    cp.expected_updated_seq = Some(linked.item.updated_seq);
    let progress = store.work_checkpoint(&lead.token, &cp, old + 2).unwrap();
    let (charged, aggregate) = db.work_usage_and_aggregate();
    assert_eq!(charged, aggregate);
    let scope = WorkRepositoryScope {
        provider: "github".into(),
        host: "github.com".into(),
        repository: REPO.into(),
        repository_id: Some(REPOSITORY_ID),
    };
    store
        .work_compact(&scope, now - 2 * 86_400, true, now)
        .unwrap();
    let current = store.work_get(&lead.token, &item.id, now).unwrap().unwrap();
    assert_eq!(current.issue_link, Some(issue));
    assert_eq!(current.initial_issue_choice, choice);
    assert_eq!(current.updated_seq, progress.item.updated_seq);
    assert!(
        !store
            .events_after(0, 100)
            .unwrap()
            .iter()
            .any(|e| e.seq == linked.receipt.event_seq)
    );
    assert_invalid(
        store.work_issue_link_set(&lead.token, &update, now),
        "issue link receipt expired or Work changed",
    );
    let mut finish = checkpoint(
        &item.id,
        "issue-finished",
        1,
        "lead",
        CheckpointKind::Finish,
        "finished report",
    );
    finish.expected_updated_seq = Some(current.updated_seq);
    let finished = store
        .work_checkpoint(&lead.token, &finish, now)
        .unwrap()
        .item;
    let before = lifecycle(
        &*store,
        &WorkLifecycleReader::Token(&lead.token),
        &item.id,
        now,
    );
    let removal = WorkIssueLinkUpdate {
        work_id: item.id.clone(),
        operation_id: "finished-issue-remove".into(),
        generation: 1,
        session: "lead".into(),
        expected_updated_seq: finished.updated_seq,
        link: None,
    };
    let removed = store
        .work_issue_link_set(&lead.token, &removal, now + 1)
        .unwrap()
        .item;
    assert_eq!(removed.current, finished.current);
    assert_eq!(
        lifecycle(
            &*store,
            &WorkLifecycleReader::Token(&lead.token),
            &item.id,
            now + 1
        ),
        before
    );
    let (charged, aggregate) = db.work_usage_and_aggregate();
    assert_eq!(charged, aggregate);
}

fn start_scope(
    store: &dyn Store,
    who: &Agent,
    key: &str,
    session: &str,
    scope: &[&str],
    now: i64,
) -> agentscm::hub::work::WorkStartResult {
    let mut start = native_start(key, key, session);
    start.scope = scope.iter().map(|path| (*path).to_owned()).collect();
    store.work_start(&who.token, &start, now).unwrap()
}

fn release_paths_request(
    item: &agentscm::hub::work::WorkItem,
    operation_id: &str,
    session: Option<&str>,
    paths: &[&str],
) -> WorkTransitionRequest {
    let mut request = transition_request(
        item,
        operation_id,
        WorkTransitionKind::ReleasePaths,
        session,
    );
    request.paths = paths.iter().map(|path| (*path).to_owned()).collect();
    request
}

/// A legacy ask for a file the holder's Work releases lapses in the release's own transaction, so
/// both owners see it as lapsed before the requester calls, and the requester is told once.
fn assert_ask_lapses_at_release(
    db: &Db,
    release: impl Fn(&dyn Store, &Agent, &agentscm::hub::work::WorkItem, i64),
) {
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let a = start_scope(&*store, &alice, "a", "s-a", &["src/a.rs", "src/b.rs"], now).item;
    announce(&*store, &alice, "s-a", "src/a.rs", now + 1);
    announce(&*store, &bob, "s-b", "src/z.rs", now + 1);
    assert!(matches!(
        store
            .ask_handoff(&bob.token, Some("s-b"), "src/a.rs", None, now + 2)
            .unwrap(),
        agentscm::hub::handoff::Asked::Requested { .. }
    ));
    let scope = crate::repository_scope::github(REPO, Some(REPOSITORY_ID));
    let state = |owner: &Agent, at: i64| {
        let views = store
            .handoffs_of_owner(&owner.owner, &scope, at, 10)
            .unwrap();
        assert_eq!(views.len(), 1);
        (views[0].state, views[0].requester_told)
    };
    assert_eq!(state(&alice, now + 3), ("pending", false));
    release(&*store, &alice, &a, now + 4);
    // Before the requester touches the Hub, the holder's and the requester's views agree.
    assert_eq!(state(&alice, now + 5), ("lapsed", false));
    assert_eq!(state(&bob, now + 5), ("lapsed", false));
    let touch = |at: i64| {
        store
            .touch_session(
                &bob.token,
                &agentscm::hub::session::SessionCall {
                    session: Some("s-b".into()),
                    via: "hook:claude".into(),
                    task: None,
                    paths: Vec::new(),
                    deny: false,
                    report: true,
                },
                at,
            )
            .unwrap()
    };
    let told = touch(now + 6);
    assert_eq!(told.handoffs.len(), 1);
    assert_eq!(told.handoffs[0].kind, "lapse");
    assert_eq!(state(&bob, now + 7), ("lapsed", true));
    assert!(touch(now + 8).handoffs.is_empty());
}

fn an_ask_lapses_when_its_work_releases_the_file(db: &Db) {
    assert_ask_lapses_at_release(db, |store, alice, a, now| {
        let release = transition_request(a, "rel", WorkTransitionKind::Release, Some("s-a"));
        store
            .work_transition(&by_agent(alice), &release, now)
            .unwrap();
    });
}

fn an_ask_lapses_when_release_paths_frees_the_file(db: &Db) {
    assert_ask_lapses_at_release(db, |store, alice, a, now| {
        let release = release_paths_request(a, "rp", Some("s-a"), &["src/a.rs"]);
        store
            .work_transition(&by_agent(alice), &release, now)
            .unwrap();
    });
}

fn release_one_of_three(db: &Db) {
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let carol = agent(&*store, 3);
    let a = start_scope(
        &*store,
        &alice,
        "a",
        "s-a",
        &["src/a.rs", "src/b.rs", "src/c.rs"],
        now,
    )
    .item;
    announce(&*store, &alice, "s-a", "src/a.rs", now + 1);
    let mut req_a = native_start("b", "b", "s-b");
    req_a.scope = vec!["src/a.rs".into()];
    let mut req_b = native_start("c", "c", "s-c");
    req_b.scope = vec!["src/b.rs".into()];
    let (ask_a, ask_b) = (
        agentscm::hub::store::seed_start_coordination_request(&*store, &bob.token, &req_a, now + 2)
            .unwrap(),
        agentscm::hub::store::seed_start_coordination_request(
            &*store,
            &carol.token,
            &req_b,
            now + 2,
        )
        .unwrap(),
    );

    let before = current_item(&*store, &alice, &a.id, now + 3);
    let reservation = db.reservation(&a.id);
    let lease = lease_of(db, &a.id);
    let seq = store.latest_event_seq().unwrap();
    let released = store
        .work_transition(
            &by_agent(&alice),
            &release_paths_request(&before, "rp", Some("s-a"), &["src/a.rs"]),
            now + 4,
        )
        .unwrap();
    let after = released.item;
    assert_eq!(after.scope, ["src/b.rs", "src/c.rs"]);
    assert_eq!(
        (after.state, after.generation, after.lead_session.as_str()),
        (before.state, before.generation, "s-a")
    );
    assert_eq!(db.reservation(&a.id), reservation);
    assert_eq!(
        lease_of(db, &a.id),
        lease,
        "a partial release keeps the lease"
    );
    let events = store.events_after(seq, 1000).unwrap();
    let transition: Vec<serde_json::Value> = events
        .iter()
        .filter(|event| event.kind == "work_transition")
        .map(|event| serde_json::from_str(&event.data).unwrap())
        .collect();
    assert_eq!(transition.len(), 1);
    assert_eq!(transition[0]["transition"], "release_paths");
    assert_eq!(
        transition[0]["released_paths"],
        serde_json::json!(["src/a.rs"])
    );
    // Only the request that asked for the released path is told.
    let told: Vec<(String, serde_json::Value)> = events
        .iter()
        .filter(|event| event.kind == "coordination_target_released")
        .map(|event| {
            (
                event.subject.clone(),
                serde_json::from_str(&event.data).unwrap(),
            )
        })
        .collect();
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].0, ask_a.id);
    assert_ne!(told[0].0, ask_b.id);
    assert_eq!(told[0].1["paths"], serde_json::json!(["src/a.rs"]));
    assert_eq!(told[0].1["transition"], "release_paths");

    // The waiting start now takes the released path; the others stay reserved.
    let taken = start_scope(&*store, &bob, "b", "s-b", &["src/a.rs"], now + 5);
    assert!(taken.created, "{:?}", taken.conflict);
    for path in ["src/b.rs", "src/c.rs"] {
        let mut probe = native_start("c-probe", "c-probe", "s-c-probe");
        probe.scope = vec![path.into()];
        assert_live_overlap(&*store, &carol.token, &probe, now + 6);
    }
    let live = current_item(&*store, &alice, &a.id, now + 7);
    assert_eq!(live.scope, ["src/b.rs", "src/c.rs"]);
    assert_eq!(db.reservation(&a.id), reservation);

    // An exact retry replays and changes nothing.
    let replay = store
        .work_transition(
            &by_agent(&alice),
            &release_paths_request(&before, "rp", Some("s-a"), &["src/a.rs"]),
            now + 8,
        )
        .unwrap();
    assert!(replay.receipt.unwrap().replayed);
}

fn assert_refused_naming<T>(result: Result<T, HubError>, text: &str) {
    match result {
        Err(HubError::Invalid(actual)) => assert!(actual.contains(text), "{actual}"),
        Err(HubError::Rejected(rejection)) => assert!(rejection.message().contains(text)),
        _ => panic!("expected a refusal naming {text:?}"),
    }
}

fn helper_join(work_id: &str, session: &str) -> WorkStart {
    let mut start = join(work_id, session, WorkRole::Helper);
    start.scope = vec!["src/a.rs".into()];
    start
}

fn release_paths_is_for_the_lead_and_the_owner_and_names_what_it_refuses(db: &Db) {
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let alice_b = another_token(&*store, &alice, "agent-b");
    let bob = agent(&*store, 2);
    let admin_agent = agent(&*store, 9);
    let owner = user_of(&*store, &alice);
    let admin = user_of(&*store, &admin_agent);
    let a = start_scope(
        &*store,
        &alice,
        "a",
        "s-a",
        &["src/a.rs", "src/b.rs", "lib/**"],
        now,
    )
    .item;
    store
        .work_start(&bob.token, &helper_join(&a.id, "s-h"), now + 1)
        .unwrap();
    let a = current_item(&*store, &alice, &a.id, now + 2);
    let request = |op: &str, session: Option<&str>, paths: &[&str]| {
        release_paths_request(&a, op, session, paths)
    };
    let seq = store.latest_event_seq().unwrap();

    // A helper of another owner has no standing; an administrator and the Hub's policy may not.
    assert!(matches!(
        store.work_transition(
            &by_agent(&bob),
            &request("h", Some("s-h"), &["src/a.rs"]),
            now + 3
        ),
        Err(HubError::Unauthorized)
    ));
    assert_refused_naming(
        store.work_transition(
            &person(&admin, true),
            &request("ad", None, &["src/a.rs"]),
            now + 3,
        ),
        "may not request",
    );
    assert_refused_naming(
        store.work_transition(
            &WorkTransitionActor::Policy {
                owner: &owner,
                repository: REPO,
                repository_id: REPOSITORY_ID,
            },
            &request("po", None, &["src/a.rs"]),
            now + 3,
        ),
        "may not request",
    );
    // Refused paths are named; nothing changes.
    assert_refused_naming(
        store.work_transition(
            &by_agent(&alice),
            &request("x1", Some("s-a"), &["src/z.rs"]),
            now + 3,
        ),
        "src/z.rs",
    );
    assert_refused_naming(
        store.work_transition(
            &by_agent(&alice),
            &request("x2", Some("s-a"), &["src/a.rs", "lib/x.rs"]),
            now + 3,
        ),
        "lib/x.rs",
    );
    assert_refused_naming(
        store.work_transition(
            &by_agent(&alice),
            &request("x3", Some("s-a"), &["src/a.rs", "src/b.rs", "lib/**"]),
            now + 3,
        ),
        "use release",
    );
    assert_refused_naming(
        store.work_transition(&by_agent(&alice), &request("x4", Some("s-a"), &[]), now + 3),
        "requires paths",
    );
    let mut stray = transition_request(&a, "x5", WorkTransitionKind::Release, Some("s-a"));
    stray.paths = vec!["src/a.rs".into()];
    assert_refused_naming(
        store.work_transition(&by_agent(&alice), &stray, now + 3),
        "only valid for release_paths",
    );
    assert_eq!(store.latest_event_seq().unwrap(), seq);

    // A participant's join moves updated_seq, and the exact fence refuses the stale plan.
    store
        .work_start(&bob.token, &helper_join(&a.id, "s-h2"), now + 4)
        .unwrap();
    assert_refused_naming(
        store.work_transition(
            &by_agent(&alice),
            &request("st", Some("s-a"), &["src/a.rs"]),
            now + 5,
        ),
        "work changed",
    );

    // The owner acts through another token of its own or as a person; the lead as itself.
    let a = current_item(&*store, &alice, &a.id, now + 6);
    let by_owner_agent = store
        .work_transition(
            &by_agent(&alice_b),
            &release_paths_request(&a, "o1", Some("s-other"), &["src/a.rs"]),
            now + 6,
        )
        .unwrap();
    assert_eq!(by_owner_agent.item.scope, ["lib/", "src/b.rs"]);
    let a = current_item(&*store, &alice, &a.id, now + 7);
    let by_person = store
        .work_transition(
            &person(&owner, false),
            &release_paths_request(&a, "o2", None, &["lib/**"]),
            now + 7,
        )
        .unwrap();
    assert_eq!(by_person.item.scope, ["src/b.rs"]);
    // One entry is left; releasing it is a whole release.
    assert_refused_naming(
        store.work_transition(
            &by_agent(&alice),
            &release_paths_request(&by_person.item, "o3", Some("s-a"), &["src/b.rs"]),
            now + 8,
        ),
        "use release",
    );
}

fn release_paths_never_takes_another_works_file(db: &Db) {
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let a = start_scope(&*store, &alice, "a", "s-a", &["src/a.rs", "src/b.rs"], now).item;
    let b = start_scope(&*store, &bob, "b", "s-b", &["lib/x.rs"], now + 1).item;
    let b_columns = (db.reservation(&b.id), lease_of(db, &b.id));
    assert_refused_naming(
        store.work_transition(
            &by_agent(&alice),
            &release_paths_request(&a, "rp", Some("s-a"), &["lib/x.rs"]),
            now + 2,
        ),
        "lib/x.rs",
    );
    let released = store
        .work_transition(
            &by_agent(&alice),
            &release_paths_request(&a, "ok", Some("s-a"), &["src/a.rs"]),
            now + 3,
        )
        .unwrap();
    assert_eq!(released.item.scope, ["src/b.rs"]);
    let b_after = current_item(&*store, &bob, &b.id, now + 4);
    assert_eq!(b_after.scope, ["lib/x.rs"]);
    assert_eq!((db.reservation(&b.id), lease_of(db, &b.id)), b_columns);
    // Bob's file is still bob's: a third Work cannot take it.
    let carol = agent(&*store, 3);
    assert_scope_overlap(&start_scope(
        &*store,
        &carol,
        "c",
        "s-c",
        &["lib/x.rs"],
        now + 5,
    ));
}

fn release_paths_releases_a_directory_entry_exactly(db: &Db) {
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let a = start_scope(
        &*store,
        &alice,
        "a",
        "s-a",
        &["src/dir/**", "src/b.rs"],
        now,
    )
    .item;
    let released = store
        .work_transition(
            &by_agent(&alice),
            &release_paths_request(&a, "rp", Some("s-a"), &["src/dir/**"]),
            now + 1,
        )
        .unwrap();
    assert_eq!(released.item.scope, ["src/b.rs"]);
    let bob = agent(&*store, 2);
    assert!(
        start_scope(&*store, &bob, "b", "s-b", &["src/dir/x.rs"], now + 2)
            .conflict
            .is_none()
    );
}

fn finished_paths_follow_the_scope_and_never_change_admission(db: &Db) {
    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let a = start_scope(
        &*store,
        &alice,
        "a",
        "s-a",
        &["src/a.rs", "src/b.rs", "src/c.rs"],
        now,
    )
    .item;
    assert!(a.finished_paths.is_empty());
    let progress = |item: &agentscm::hub::work::WorkItem, op: &str, finished: &[&str]| {
        let mut request = checkpoint(&item.id, op, 1, "s-a", CheckpointKind::Progress, "p");
        request.expected_updated_seq = Some(item.updated_seq);
        request.finished_paths = (!finished.is_empty())
            .then(|| finished.iter().map(|path| (*path).to_owned()).collect());
        request
    };
    // A path outside the scope is refused and names the path.
    let a1 = current_item(&*store, &alice, &a.id, now + 1);
    assert_refused_naming(
        store.work_checkpoint(&alice.token, &progress(&a1, "bad", &["src/z.rs"]), now + 2),
        "src/z.rs",
    );
    // Reporting stores the set; a checkpoint without it keeps it; a new set replaces it.
    let reported = store
        .work_checkpoint(
            &alice.token,
            &progress(&a1, "one", &["src/a.rs", "src/b.rs"]),
            now + 3,
        )
        .unwrap()
        .item;
    assert_eq!(reported.finished_paths, ["src/a.rs", "src/b.rs"]);
    let kept = store
        .work_checkpoint(&alice.token, &progress(&reported, "two", &[]), now + 4)
        .unwrap()
        .item;
    assert_eq!(kept.finished_paths, ["src/a.rs", "src/b.rs"]);
    let replaced = store
        .work_checkpoint(
            &alice.token,
            &progress(&kept, "three", &["src/b.rs", "src/c.rs"]),
            now + 5,
        )
        .unwrap()
        .item;
    assert_eq!(replaced.finished_paths, ["src/b.rs", "src/c.rs"]);
    // It is a self-report: another Work is still refused a finished file.
    assert_scope_overlap(&start_scope(
        &*store,
        &bob,
        "b",
        "s-b",
        &["src/b.rs"],
        now + 6,
    ));
    // Narrowing the scope drops the paths that left it.
    let mut narrow = progress(&replaced, "four", &[]);
    narrow.scope = Some(vec!["src/a.rs".into(), "src/b.rs".into()]);
    let narrowed = store
        .work_checkpoint(&alice.token, &narrow, now + 7)
        .unwrap()
        .item;
    assert_eq!(narrowed.finished_paths, ["src/b.rs"]);
    // An empty list clears the set; absence (above) kept it.
    let mut clear = progress(&narrowed, "clear", &[]);
    clear.finished_paths = Some(Vec::new());
    let cleared = store
        .work_checkpoint(&alice.token, &clear, now + 7)
        .unwrap()
        .item;
    assert!(cleared.finished_paths.is_empty());
    let restored = store
        .work_checkpoint(
            &alice.token,
            &progress(&cleared, "again", &["src/b.rs"]),
            now + 7,
        )
        .unwrap()
        .item;
    assert_eq!(restored.finished_paths, ["src/b.rs"]);
    // release_paths drops them too.
    let current = current_item(&*store, &alice, &a.id, now + 8);
    let released = store
        .work_transition(
            &by_agent(&alice),
            &release_paths_request(&current, "rp", Some("s-a"), &["src/b.rs"]),
            now + 9,
        )
        .unwrap();
    assert_eq!(released.item.scope, ["src/a.rs"]);
    assert!(released.item.finished_paths.is_empty());
}

fn advisory_start_checkpoint_and_reopen_admit_overlap_and_notify_peers(db: &Db) {
    use agentscm::hub::work_preflight::WorkPreflightStatus;
    use agentscm::hub::work_transition::WorkTransitionKind::Reopen;

    let store = db.open();
    let now = unix_now();
    let alice = agent(&*store, 601);
    let bob = agent(&*store, 602);
    let carol = agent(&*store, 603);
    let dave = agent(&*store, 604);

    let intent_notices_for = |target_work_id: &str| {
        store
            .events_after(0, 1000)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == "intent_notice" && e.subject == target_work_id)
            .collect::<Vec<_>>()
    };

    // Alice holds an exact file and a folder glob.
    let alice_work = start_scope(
        &*store,
        &alice,
        "alice-hold",
        "s-alice",
        &["src/shared.rs", "src/dir/**"],
        now,
    )
    .item;
    assert!(intent_notices_for(&alice_work.id).is_empty());

    // 1. Preflight reports scope_overlaps without blocking.
    let mut bob_preflight_req = native_start("bob-overlap", "bob-overlap", "s-bob");
    bob_preflight_req.scope = vec!["src/shared.rs".into(), "src/dir/nested.rs".into()];
    bob_preflight_req.preflight = Some(agentscm::hub::work_preflight::WorkPreflightRequest {
        source_revision: "1".repeat(40),
        merge_after: 0,
        merge_through: 0,
        source_relation_checked: true,
        checked_merges: Vec::new(),
    });
    let preflight = store
        .work_preflight(&bob.token, &bob_preflight_req, now + 1)
        .unwrap();
    assert_ne!(
        preflight.status,
        WorkPreflightStatus::ReviewRequired,
        "{preflight:?}"
    );
    assert!(
        preflight
            .scope_overlaps
            .iter()
            .any(|o| o.item.id == alice_work.id),
        "{preflight:?}"
    );

    let bob_req = {
        let mut s = native_start("bob-overlap", "bob-overlap", "s-bob");
        s.scope = vec!["src/shared.rs".into(), "src/dir/nested.rs".into()];
        s
    };

    // 2. New Work start overlapping exact file + dir/** glob admits, returns overlaps, and emits
    //    one factual intent_notice to Alice (with no duplicate on idempotent replay).
    let bob_started = store.work_start(&bob.token, &bob_req, now + 1).unwrap();
    assert!(bob_started.created);
    assert!(bob_started.conflict.is_none());
    assert!(bob_started.coordination_request.is_none());
    let alice_overlap = bob_started
        .overlaps
        .iter()
        .find(|o| o.item.id == alice_work.id)
        .expect("bob start should report alice overlap");
    assert!(
        alice_overlap
            .reasons
            .iter()
            .any(|r| r.your_path == "src/shared.rs" && r.their_path == "src/shared.rs")
            && alice_overlap
                .reasons
                .iter()
                .any(|r| r.your_path == "src/dir/nested.rs" && r.their_path == "src/dir/**"),
        "{alice_overlap:?}"
    );
    let notices_after_bob = intent_notices_for(&alice_work.id);
    assert_eq!(notices_after_bob.len(), 1, "{notices_after_bob:?}");
    let replay = store.work_start(&bob.token, &bob_req, now + 2).unwrap();
    assert!(!replay.created);
    assert_eq!(replay.item.id, bob_started.item.id);
    assert_eq!(intent_notices_for(&alice_work.id).len(), 1);

    // 3. Checkpoint scope widening onto exact file + dir/** glob admits with overlaps and emits
    //    an intent_notice only for newly overlapped paths (not on subsequent unchanged scope).
    let carol_work = start_scope(
        &*store,
        &carol,
        "carol-init",
        "s-carol",
        &["src/c.rs"],
        now + 3,
    )
    .item;
    let mut widen = checkpoint(
        &carol_work.id,
        "widen-1",
        1,
        "s-carol",
        CheckpointKind::Progress,
        "widen",
    );
    widen.expected_updated_seq = Some(carol_work.updated_seq);
    widen.scope = Some(vec!["src/c.rs".into(), "src/dir/sub.rs".into()]);
    let widened = store
        .work_checkpoint(&carol.token, &widen, now + 4)
        .unwrap();
    assert!(widened.overlaps.iter().any(|o| o.item.id == alice_work.id));
    let notices_after_widen = intent_notices_for(&alice_work.id);
    assert_eq!(notices_after_widen.len(), 2, "{notices_after_widen:?}");

    // Re-checkpointing with the same already-overlapped scope emits no duplicate notice.
    let mut same_scope = checkpoint(
        &carol_work.id,
        "widen-2",
        1,
        "s-carol",
        CheckpointKind::Progress,
        "same",
    );
    same_scope.expected_updated_seq = Some(widened.item.updated_seq);
    same_scope.scope = Some(vec!["src/c.rs".into(), "src/dir/sub.rs".into()]);
    let kept = store
        .work_checkpoint(&carol.token, &same_scope, now + 5)
        .unwrap();
    assert!(kept.overlaps.iter().any(|o| o.item.id == alice_work.id));
    assert_eq!(intent_notices_for(&alice_work.id).len(), 2);

    // 4. Reopen on overlapping scope admits with overlaps and notifies peer.
    let carol_finished = lead_checkpoint(
        &*store,
        &carol,
        &kept.item,
        "carol-fin",
        "s-carol",
        CheckpointKind::Finish,
        now + 6,
    )
    .item;
    let reopened = store
        .work_transition(
            &by_agent(&carol),
            &transition_request(&carol_finished, "carol-reopen", Reopen, Some("s-carol")),
            now + 7,
        )
        .unwrap();
    assert!(reopened.conflict.is_none());
    assert!(reopened.overlaps.iter().any(|o| o.item.id == alice_work.id));
    assert_eq!(intent_notices_for(&alice_work.id).len(), 3);

    // 5. Same-lead lapsed re-admission and takeover on overlapping scope both admit with overlaps.
    let dave_work = start_scope(
        &*store,
        &dave,
        "dave-lapse",
        "s-dave",
        &["src/shared.rs"],
        now + 8,
    )
    .item;
    let notices_before_lapse = intent_notices_for(&alice_work.id).len();
    // Advance clock past Dave's lease while renewing Alice's lease so Alice stays live.
    let mut t = now + 9;
    let lapsed = now + 8 + LEASE + 10;
    let mut alice_cur = current_item(&*store, &alice, &alice_work.id, now + 8);
    let mut op_n = 0;
    while t < lapsed {
        store.observe_lease_clock(t).unwrap();
        if t - alice_cur.updated_at >= LEASE / 2 {
            op_n += 1;
            alice_cur = lead_checkpoint(
                &*store,
                &alice,
                &alice_cur,
                &format!("keep-alice-{op_n}"),
                "s-alice",
                CheckpointKind::Progress,
                t,
            )
            .item;
        }
        t += 60;
    }
    store.observe_lease_clock(lapsed).unwrap();

    // Same-lead lapsed re-admission for Dave:
    let mut dave_readmit = native_start("dave-lapse", "dave-lapse", "s-dave");
    dave_readmit.scope = vec!["src/shared.rs".into()];
    let readmitted = store
        .work_start(&dave.token, &dave_readmit, lapsed)
        .unwrap();
    assert!(readmitted.conflict.is_none());
    assert!(readmitted.coordination_request.is_none());
    assert!(
        readmitted
            .overlaps
            .iter()
            .any(|o| o.item.id == alice_work.id)
    );
    assert!(intent_notices_for(&alice_work.id).len() > notices_before_lapse);

    // Handover + takeover for Dave onto Carol's session while Alice still holds src/shared.rs:
    let dave_handover = lead_checkpoint(
        &*store,
        &dave,
        &readmitted.item,
        "dave-ho",
        "s-dave",
        CheckpointKind::Handover,
        lapsed + 1,
    )
    .item;
    let notices_before_takeover = intent_notices_for(&alice_work.id).len();
    let taken = store
        .work_start(
            &carol.token,
            &takeover(
                &dave_work.id,
                "s-carol-take",
                Some(dave_handover.generation),
            ),
            lapsed + 2,
        )
        .unwrap();
    assert!(taken.took_over);
    assert!(taken.conflict.is_none());
    assert!(taken.overlaps.iter().any(|o| o.item.id == alice_work.id));
    assert!(intent_notices_for(&alice_work.id).len() > notices_before_takeover);

    // 6. Widening past 5 already-overlapping paths still notifies the peer for the newly added path.
    let many_a = start_scope(
        &*store,
        &alice,
        "many-a",
        "s-many-a",
        &[
            "m/0.rs", "m/1.rs", "m/2.rs", "m/3.rs", "m/4.rs", "m/5.rs", "m/6.rs",
        ],
        lapsed + 3,
    )
    .item;
    let many_b = start_scope(
        &*store,
        &bob,
        "many-b",
        "s-many-b",
        &["m/0.rs", "m/1.rs", "m/2.rs", "m/3.rs", "m/4.rs", "m/5.rs"],
        lapsed + 4,
    )
    .item;
    assert_eq!(intent_notices_for(&many_a.id).len(), 1);
    let mut widen_many = checkpoint(
        &many_b.id,
        "widen-many",
        1,
        "s-many-b",
        CheckpointKind::Progress,
        "add seventh overlapping path",
    );
    widen_many.expected_updated_seq = Some(many_b.updated_seq);
    widen_many.scope = Some(vec![
        "m/0.rs".into(),
        "m/1.rs".into(),
        "m/2.rs".into(),
        "m/3.rs".into(),
        "m/4.rs".into(),
        "m/5.rs".into(),
        "m/6.rs".into(),
    ]);
    store
        .work_checkpoint(&bob.token, &widen_many, lapsed + 5)
        .unwrap();
    let many_notices = intent_notices_for(&many_a.id);
    assert_eq!(many_notices.len(), 2, "{many_notices:?}");
    assert!(
        many_notices[1].data.contains("m/6.rs"),
        "expected notice for newly overlapped m/6.rs: {}",
        many_notices[1].data
    );
}

fn work_overlap_retire_migration_drops_table_trigger_and_column(db: &Db) {
    let now = unix_now();
    let (alice, alice_work_id, alice_seq, request_id) = {
        let store = db.open();
        let alice = agent(&*store, 701);
        let bob = agent(&*store, 702);
        let alice_work = start_scope(
            &*store,
            &alice,
            "retire-alice",
            "s-retire-alice",
            &["src/shared.rs"],
            now,
        )
        .item;
        let mut bob_start = native_start("retire-bob", "retire-bob", "s-retire-bob");
        bob_start.scope = vec!["src/shared.rs".into()];
        let seeded = agentscm::hub::store::seed_start_coordination_request(
            &*store,
            &bob.token,
            &bob_start,
            now + 1,
        )
        .unwrap();
        (alice, alice_work.id, alice_work.updated_seq, seeded.id)
    };

    // Simulate an existing pre-#783 database that applied `work_overlap` with a stored consent row.
    if db._pg.is_some() {
        db.sql(include_str!(
            "../../src/hub/migrations/named/work_overlap.pg.sql"
        ));
    } else {
        db.sql(include_str!(
            "../../src/hub/migrations/named/work_overlap.sqlite.sql"
        ));
    }
    db.sql(&format!(
        "INSERT INTO hub_work_overlap_consents (id, request, target_work, operation_id, accepted_work, payload, snapshot)
         VALUES ('ovc_00000000000000000000000000000001', '{request_id}', '{alice_work_id}', 'op-1', NULL, '{{}}', '{{}}');
         DELETE FROM hub_named_migrations WHERE name = 'work_overlap_retire';"
    ));

    // Reopening applies `work_overlap_retire` and keeps `work_overlap` recorded.
    let store = db.open();
    if db._pg.is_some() {
        let mut client = postgres::Client::connect(&db.url, NoTls).unwrap();
        let names: Vec<String> = client
            .query(
                "SELECT name FROM hub_named_migrations WHERE name IN ('work_overlap', 'work_overlap_retire') ORDER BY name",
                &[],
            )
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(names, vec!["work_overlap", "work_overlap_retire"]);
        assert!(
            client
                .query("SELECT 1 FROM hub_work_overlap_consents", &[])
                .is_err(),
            "hub_work_overlap_consents must be dropped"
        );
        assert!(
            client
                .query("SELECT overlap_epoch FROM hub_work_items", &[])
                .is_err(),
            "overlap_epoch column must be dropped"
        );
        let triggers: i64 = client
            .query_one(
                "SELECT COUNT(*) FROM pg_trigger WHERE tgname = 'hub_work_overlap_epoch' AND NOT tgisinternal",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(
            triggers, 0,
            "hub_work_overlap_epoch trigger must be dropped"
        );
        let funcs: i64 = client
            .query_one(
                "SELECT COUNT(*) FROM pg_proc WHERE proname = 'hub_work_overlap_epoch_update'
                 AND pronamespace = current_schema()::regnamespace",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(
            funcs, 0,
            "hub_work_overlap_epoch_update function must be dropped"
        );
    } else {
        let path = db.url.strip_prefix("sqlite://").unwrap();
        let conn = rusqlite::Connection::open(path).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT name FROM hub_named_migrations WHERE name IN ('work_overlap', 'work_overlap_retire') ORDER BY name",
            )
            .unwrap();
        let names: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(names, vec!["work_overlap", "work_overlap_retire"]);
        assert!(
            conn.prepare("SELECT 1 FROM hub_work_overlap_consents")
                .is_err(),
            "hub_work_overlap_consents must be dropped"
        );
        assert!(
            conn.prepare("SELECT overlap_epoch FROM hub_work_items")
                .is_err(),
            "overlap_epoch column must be dropped"
        );
        let triggers: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' AND name = 'hub_work_overlap_epoch'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            triggers, 0,
            "hub_work_overlap_epoch trigger must be dropped"
        );
    }

    // Updating hub_work_items (scope checkpoint) still succeeds cleanly after trigger/column drop.
    let mut cp = checkpoint(
        &alice_work_id,
        "after-retire",
        1,
        "s-retire-alice",
        CheckpointKind::Progress,
        "scope update after work_overlap_retire",
    );
    cp.expected_updated_seq = Some(alice_seq);
    cp.scope = Some(vec!["src/shared.rs".into(), "src/extra.rs".into()]);
    let updated = store.work_checkpoint(&alice.token, &cp, now + 2).unwrap();
    assert_eq!(updated.item.scope, vec!["src/extra.rs", "src/shared.rs"]);
}
