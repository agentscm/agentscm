//! A stateful reference model of Work lifecycle, leases, CAS fences and idempotent replay, checked
//! against generated command sequences. Each sequence runs on SQLite and, when
//! AGENTSCM_TEST_DATABASE_URL is set, on PostgreSQL too; both stores must match the model after
//! every step and report the same outcome for every command. Set PROPTEST_CASES for a longer run.
use crate::hub_pg;

use std::sync::Arc;

use agentscm::hub::HubError;
use agentscm::hub::session::SessionCall;
use agentscm::hub::store::{self, ForgeIdentity, Store, mint_bound_agent_token, unix_now};
use agentscm::hub::work::{CheckpointKind, WorkCheckpoint, WorkConflictKind, WorkRole, WorkStart};
use agentscm::hub::work_lifecycle::LEASE_SECONDS;
use agentscm::hub::work_transition::{
    WorkTransitionActor, WorkTransitionKind, WorkTransitionRequest,
};
use hub_pg::PgSchema;
use postgres::NoTls;
use proptest::prelude::*;
use tempfile::TempDir;

const REPO: &str = "acme/widgets";
const REPOSITORY_ID: i64 = 101;
const TTL: i64 = 3 * 86_400;
/// A lead renews its lease at most this often.
const RENEW_INTERVAL: i64 = 60;
const AGENTS: usize = 2;
/// Scopes by index: two disjoint folders and their parent, which overlaps both.
const SCOPES: [&str; 3] = ["src/a/**", "src/b/**", "src/**"];

fn overlaps(a: usize, b: usize) -> bool {
    a == b || a == 2 || b == 2
}

#[derive(Clone, Copy, Debug)]
enum Fence {
    Current,
    /// A generation the Work never had.
    WrongGeneration,
    /// The `updated_seq` before the current one.
    StaleSeq,
}

#[derive(Clone, Copy, Debug)]
enum Cmd {
    Start {
        agent: usize,
        scope: usize,
    },
    Checkpoint {
        agent: usize,
        fence: Fence,
    },
    Transition {
        agent: usize,
        kind: WorkTransitionKind,
        fence: Fence,
    },
    /// Sends the agent's last committed checkpoint or transition again, unchanged.
    Replay {
        agent: usize,
    },
    /// A hook call of the agent's session, which renews its live leases.
    Touch {
        agent: usize,
    },
    /// The Hub's clock heartbeat once a minute for this many minutes.
    Advance {
        minutes: i64,
    },
}

fn cmd() -> impl Strategy<Value = Cmd> {
    let agent = 0..AGENTS;
    let fence = prop_oneof![
        4 => Just(Fence::Current),
        1 => Just(Fence::WrongGeneration),
        1 => Just(Fence::StaleSeq),
    ];
    let kind = prop_oneof![
        Just(WorkTransitionKind::Release),
        Just(WorkTransitionKind::Complete),
        Just(WorkTransitionKind::Abandon),
        Just(WorkTransitionKind::Reopen),
    ];
    prop_oneof![
        3 => (agent.clone(), 0..SCOPES.len()).prop_map(|(agent, scope)| Cmd::Start { agent, scope }),
        3 => (agent.clone(), fence.clone()).prop_map(|(agent, fence)| Cmd::Checkpoint { agent, fence }),
        3 => (agent.clone(), kind, fence)
            .prop_map(|(agent, kind, fence)| Cmd::Transition { agent, kind, fence }),
        2 => agent.clone().prop_map(|agent| Cmd::Replay { agent }),
        1 => agent.prop_map(|agent| Cmd::Touch { agent }),
        2 => (1_i64..=25).prop_map(|minutes| Cmd::Advance { minutes }),
    ]
}

/// One agent's current Work as the model predicts it. `seq` is the `updated_seq` the store last
/// reported for a committed write; the store assigns it, so the model learns it, then fences on it.
#[derive(Clone, Debug)]
struct ModelWork {
    scope: usize,
    finished: bool,
    /// The reservation is recorded, live or lapsed.
    held: bool,
    renewed: i64,
    expires: i64,
    generation: i64,
    seq: i64,
}

#[derive(Default)]
struct Model {
    now: i64,
    works: [Option<ModelWork>; AGENTS],
}

impl Model {
    fn live(&self, work: &ModelWork) -> bool {
        work.held && work.expires > self.now
    }

    /// The admission rule: Work may hold `scope` for `agent` unless another agent's live hold
    /// overlaps it. A policy change between advisory overlap and exclusive locks changes only this.
    fn admits(&self, agent: usize, scope: usize) -> bool {
        !self.works.iter().enumerate().any(|(other, work)| {
            other != agent
                && work
                    .as_ref()
                    .is_some_and(|work| self.live(work) && overlaps(work.scope, scope))
        })
    }

    /// An admission of `scope` takes it from every lapsed hold that overlaps it; returns their
    /// agents. Taking a hold writes to that Work, so its `updated_seq` moves too.
    fn admit(&mut self, agent: usize, scope: usize) -> Vec<usize> {
        let now = self.now;
        let mut reclaimed = Vec::new();
        for (other, work) in self.works.iter_mut().enumerate() {
            if let Some(work) = work
                && other != agent
                && work.held
                && work.expires <= now
                && overlaps(work.scope, scope)
            {
                work.held = false;
                // Its old lead is fenced out.
                work.generation += 1;
                reclaimed.push(other);
            }
        }
        reclaimed
    }

    /// The lead session's call renews its live, unfinished hold at most once a minute.
    fn renew(&mut self, agent: usize) {
        let now = self.now;
        if let Some(work) = &mut self.works[agent]
            && work.held
            && !work.finished
            && work.expires > now
            && work.renewed <= now - RENEW_INTERVAL
        {
            work.renewed = now;
            work.expires = work.expires.max(now + LEASE_SECONDS);
        }
    }
}

/// A committed write the agent can send again.
#[derive(Clone)]
enum Sent {
    Checkpoint(WorkCheckpoint),
    Transition(WorkTransitionRequest),
}

struct Agent {
    token: String,
    session: String,
    work_id: Option<String>,
    last: Option<Sent>,
}

struct Db {
    url: String,
    pg: Option<PgSchema>,
    _dir: Option<TempDir>,
}

impl Db {
    fn sqlite() -> Self {
        let dir = TempDir::new().unwrap();
        Self {
            url: format!("sqlite://{}", dir.path().join("hub.sqlite").display()),
            pg: None,
            _dir: Some(dir),
        }
    }

    fn postgres() -> Option<Self> {
        let pg = PgSchema::create()?;
        Some(Self {
            url: pg.url.clone(),
            pg: Some(pg),
            _dir: None,
        })
    }

    /// State, generation, updated_seq, reservation basis and expiry of one Work item, as stored.
    fn stored(&self, id: &str) -> Stored {
        let sql = format!(
            "SELECT state, generation, updated_seq, reservation_basis, reservation_expires_at
             FROM hub_work_items WHERE id = '{id}'"
        );
        let row: Vec<Option<String>> = if self.pg.is_some() {
            postgres::Client::connect(&self.url, NoTls)
                .unwrap()
                .simple_query(&sql)
                .unwrap()
                .into_iter()
                .find_map(|message| match message {
                    postgres::SimpleQueryMessage::Row(row) => Some(
                        (0..row.len())
                            .map(|i| row.get(i).map(str::to_owned))
                            .collect(),
                    ),
                    _ => None,
                })
                .unwrap()
        } else {
            let conn =
                rusqlite::Connection::open(self.url.strip_prefix("sqlite://").unwrap()).unwrap();
            conn.query_row(&sql, [], |row| {
                (0..5)
                    .map(|i| {
                        Ok(match row.get::<_, rusqlite::types::Value>(i)? {
                            rusqlite::types::Value::Null => None,
                            rusqlite::types::Value::Integer(n) => Some(n.to_string()),
                            rusqlite::types::Value::Text(text) => Some(text),
                            other => Some(format!("{other:?}")),
                        })
                    })
                    .collect()
            })
            .unwrap()
        };
        let int = |i: usize| row[i].as_deref().map(|v| v.parse::<i64>().unwrap());
        Stored {
            state: row[0].clone().unwrap(),
            generation: int(1).unwrap(),
            seq: int(2).unwrap(),
            basis: row[3].clone(),
            expires: int(4),
        }
    }
}

#[derive(Debug, PartialEq)]
struct Stored {
    state: String,
    generation: i64,
    seq: i64,
    basis: Option<String>,
    expires: Option<i64>,
}

fn new_agent(store: &dyn Store, n: usize) -> Agent {
    let user_id = n as i64 + 1;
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
    let (token, _, _) = mint_bound_agent_token(
        store,
        &owner.id,
        &format!("agent{n}"),
        REPO,
        REPOSITORY_ID,
        TTL,
        false,
    )
    .unwrap();
    Agent {
        token,
        session: format!("session-{n}"),
        work_id: None,
        last: None,
    }
}

fn work_start(key: String, session: &str, scope: usize) -> WorkStart {
    WorkStart {
        issue_choice: None,
        work_id: None,
        source: None,
        request_key: Some(key.clone()),
        title: key,
        description: None,
        session: session.into(),
        role: WorkRole::Lead,
        scope: vec![SCOPES[scope].into()],
        branch: None,
        worktree: None,
        checkout_id: None,
        next_action: None,
        depends_on: vec![],
        related_work: vec![],
        takeover_generation: None,
        preflight: None,
    }
}

/// The variant of a refusal, without its message, which names ids and sequence numbers.
fn refusal(error: &HubError) -> String {
    let debug = format!("{error:?}");
    let variant = debug.split(['(', ' ', '{']).next().unwrap().to_owned();
    match error {
        HubError::Rejected(rejection) => format!("{variant} {:?}", rejection.code()),
        _ => variant,
    }
}

/// The (generation, updated_seq) a command sends for `fence`.
fn fenced(work: &ModelWork, fence: Fence) -> (i64, i64) {
    match fence {
        Fence::Current => (work.generation, work.seq),
        Fence::WrongGeneration => (work.generation + 1, work.seq),
        Fence::StaleSeq => (work.generation, work.seq - 1),
    }
}

/// Runs `cmds` on a fresh store, checking it against the model after every step, and returns one
/// outcome line per command for the cross-store comparison.
fn run(db: &Db, cmds: &[Cmd]) -> Vec<String> {
    let store: Arc<dyn Store> = store::open(&db.url).unwrap();
    let mut agents: Vec<Agent> = (0..AGENTS).map(|n| new_agent(&*store, n)).collect();
    let mut model = Model {
        now: unix_now(),
        ..Model::default()
    };
    store.observe_lease_clock(model.now).unwrap();
    let mut trace = Vec::with_capacity(cmds.len());
    for (step, cmd) in cmds.iter().enumerate() {
        let now = model.now;
        // Agents whose lapsed hold this step reclaimed: the store wrote to their Work.
        let mut resync = Vec::new();
        let outcome = match *cmd {
            Cmd::Start { agent, scope } => {
                if model.works[agent]
                    .as_ref()
                    .is_some_and(|work| !work.finished)
                {
                    "skip".to_owned()
                } else {
                    let a = &mut agents[agent];
                    let start = work_start(format!("w{agent}-{step}"), &a.session, scope);
                    let result = match store.work_start(&a.token, &start, now) {
                        Ok(result) => result,
                        // ponytail: the open coordination-request cap is not modeled; it only
                        // refuses starts the model refuses anyway. Model the count if that changes.
                        Err(HubError::WorkCapacity(capacity)) if !model.admits(agent, scope) => {
                            trace.push(format!("capacity {:?}", capacity.limit));
                            check(db, &model, &agents, step);
                            continue;
                        }
                        Err(error) => panic!("step {step}: {cmd:?} failed: {error:?}"),
                    };
                    if model.admits(agent, scope) {
                        assert!(result.created, "step {step}: {cmd:?} should be admitted");
                        resync = model.admit(agent, scope);
                        assert_eq!(result.reclaimed.len(), resync.len(), "step {step}");
                        a.work_id = Some(result.item.id.clone());
                        a.last = None;
                        model.works[agent] = Some(ModelWork {
                            scope,
                            finished: false,
                            held: true,
                            renewed: now,
                            expires: now + LEASE_SECONDS,
                            generation: result.item.generation,
                            seq: result.item.updated_seq,
                        });
                        "created".to_owned()
                    } else {
                        assert!(
                            !result.created && !result.took_over,
                            "step {step}: {cmd:?} overlaps a live hold"
                        );
                        assert_eq!(
                            result.conflict.as_ref().map(|conflict| conflict.kind),
                            Some(WorkConflictKind::ScopeOverlap),
                            "step {step}: {cmd:?}"
                        );
                        format!(
                            "overlap, coordination request {}",
                            result.coordination_request.is_some()
                        )
                    }
                }
            }
            Cmd::Checkpoint { agent, fence } => match model.works[agent].clone() {
                None => "skip".to_owned(),
                Some(work) => {
                    let a = &mut agents[agent];
                    let (generation, seq) = fenced(&work, fence);
                    let checkpoint = WorkCheckpoint {
                        work_id: a.work_id.clone().unwrap(),
                        operation_id: format!("cp-{step}"),
                        generation,
                        session: a.session.clone(),
                        expected_updated_seq: Some(seq),
                        kind: CheckpointKind::Progress,
                        summary: "progress".into(),
                        next_action: None,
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
                    };
                    // Progress needs a recorded hold, even a lapsed one nobody took yet.
                    let expect_ok = matches!(fence, Fence::Current) && !work.finished && work.held;
                    match store.work_checkpoint(&a.token, &checkpoint, now) {
                        Ok(result) => {
                            assert!(expect_ok, "step {step}: {cmd:?} should be refused");
                            assert!(!result.receipt.replayed);
                            let w = model.works[agent].as_mut().unwrap();
                            w.seq = result.item.updated_seq;
                            w.generation = result.item.generation;
                            a.last = Some(Sent::Checkpoint(checkpoint));
                            model.renew(agent);
                            "ok".to_owned()
                        }
                        Err(error) => {
                            assert!(
                                !expect_ok,
                                "step {step}: {cmd:?} should commit, got {error:?}"
                            );
                            refusal(&error)
                        }
                    }
                }
            },
            Cmd::Transition { agent, kind, fence } => match model.works[agent].clone() {
                None => "skip".to_owned(),
                Some(work) => {
                    let a = &mut agents[agent];
                    let (generation, seq) = fenced(&work, fence);
                    let request = WorkTransitionRequest {
                        work_id: a.work_id.clone().unwrap(),
                        operation_id: format!("tr-{step}"),
                        generation,
                        expected_updated_seq: seq,
                        session: Some(a.session.clone()),
                        transition: kind,
                        reason: "model".into(),
                        superseded_by: None,
                        participants: Vec::new(),
                        paths: Vec::new(),
                    };
                    // The lead's decision table: reopen needs finished Work, the rest unfinished
                    // Work, and release a recorded reservation.
                    let allowed = match kind {
                        WorkTransitionKind::Reopen => work.finished,
                        WorkTransitionKind::Release => !work.finished && work.held,
                        _ => !work.finished,
                    };
                    let expect_ok = allowed && matches!(fence, Fence::Current);
                    let actor = WorkTransitionActor::Agent { token: &a.token };
                    match store.work_transition(&actor, &request, now) {
                        Ok(result) => {
                            assert!(expect_ok, "step {step}: {cmd:?} should be refused");
                            let Some(receipt) = result.receipt else {
                                // A reopen that met a live overlapping hold changes nothing.
                                assert!(
                                    matches!(kind, WorkTransitionKind::Reopen)
                                        && !model.admits(agent, work.scope),
                                    "step {step}: {cmd:?} returned no receipt"
                                );
                                trace.push("reopen overlap".to_owned());
                                check(db, &model, &agents, step);
                                continue;
                            };
                            assert!(!receipt.replayed);
                            let w = model.works[agent].as_mut().unwrap();
                            w.seq = result.item.updated_seq;
                            w.generation = result.item.generation;
                            match kind {
                                WorkTransitionKind::Reopen => {
                                    assert!(
                                        model.admits(agent, work.scope),
                                        "step {step}: {cmd:?} reopened over a live hold"
                                    );
                                    resync = model.admit(agent, work.scope);
                                    assert_eq!(result.reclaimed.len(), resync.len(), "step {step}");
                                    let w = model.works[agent].as_mut().unwrap();
                                    w.finished = false;
                                    w.held = true;
                                    w.renewed = now;
                                    w.expires = now + LEASE_SECONDS;
                                }
                                WorkTransitionKind::Release => w.held = false,
                                _ => {
                                    w.finished = true;
                                    w.held = false;
                                }
                            }
                            a.last = Some(Sent::Transition(request));
                            "ok".to_owned()
                        }
                        Err(error) => {
                            assert!(
                                !expect_ok,
                                "step {step}: {cmd:?} should commit, got {error:?}"
                            );
                            refusal(&error)
                        }
                    }
                }
            },
            Cmd::Replay { agent } => match agents[agent].last.clone() {
                None => "skip".to_owned(),
                Some(sent) => {
                    let a = &agents[agent];
                    let id = a.work_id.clone().unwrap();
                    let events = store.latest_event_seq().unwrap();
                    let before = db.stored(&id);
                    let replayed = match &sent {
                        Sent::Checkpoint(checkpoint) => store
                            .work_checkpoint(&a.token, checkpoint, now)
                            .map(|result| result.receipt.replayed),
                        Sent::Transition(request) => store
                            .work_transition(
                                &WorkTransitionActor::Agent { token: &a.token },
                                request,
                                now,
                            )
                            .map(|result| result.receipt.is_some_and(|r| r.replayed)),
                    };
                    assert!(
                        matches!(replayed, Ok(true)),
                        "step {step}: {cmd:?} should replay, got {replayed:?}"
                    );
                    assert_eq!(store.latest_event_seq().unwrap(), events, "step {step}");
                    assert_eq!(
                        db.stored(&id),
                        before,
                        "step {step}: replay changed the Work"
                    );
                    "replayed".to_owned()
                }
            },
            Cmd::Touch { agent } => {
                let a = &agents[agent];
                store
                    .touch_session(
                        &a.token,
                        &SessionCall {
                            session: Some(a.session.clone()),
                            via: "hook:claude".into(),
                            task: None,
                            paths: Vec::new(),
                            deny: false,
                            report: false,
                        },
                        now,
                    )
                    .unwrap();
                model.renew(agent);
                "touched".to_owned()
            }
            Cmd::Advance { minutes } => {
                for _ in 0..minutes {
                    model.now += 60;
                    store.observe_lease_clock(model.now).unwrap();
                }
                "advanced".to_owned()
            }
        };
        trace.push(outcome);
        for other in resync {
            let id = agents[other].work_id.as_ref().unwrap();
            model.works[other].as_mut().unwrap().seq = db.stored(id).seq;
        }
        check(db, &model, &agents, step);
    }
    trace
}

/// The safety invariants and the model's prediction of every Work item, after each step.
fn check(db: &Db, model: &Model, agents: &[Agent], step: usize) {
    for (work, agent) in model.works.iter().zip(agents) {
        let (Some(work), Some(id)) = (work, &agent.work_id) else {
            continue;
        };
        let stored = db.stored(id);
        assert!(
            stored.state != "finished" || stored.basis.is_none(),
            "step {step}: finished Work holds a reservation: {stored:?}"
        );
        assert_eq!(
            stored.state == "finished",
            work.finished,
            "step {step}: {stored:?}"
        );
        assert_eq!(
            stored.basis.is_some(),
            work.held,
            "step {step}: {stored:?} vs {work:?}"
        );
        if work.held {
            assert_eq!(
                stored.expires,
                Some(work.expires),
                "step {step}: lease expiry"
            );
        }
        assert_eq!(stored.generation, work.generation, "step {step}");
        // A refused or replayed command leaves the sequence the model last saw.
        assert_eq!(stored.seq, work.seq, "step {step}: Work changed unseen");
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: std::env::var("PROPTEST_CASES").ok().and_then(|n| n.parse().ok()).unwrap_or(32),
        ..ProptestConfig::default()
    })]

    #[test]
    fn stores_follow_the_work_model(cmds in prop::collection::vec(cmd(), 1..40)) {
        let sqlite = run(&Db::sqlite(), &cmds);
        if let Some(pg) = Db::postgres() {
            prop_assert_eq!(&sqlite, &run(&pg, &cmds), "SQLite and PostgreSQL disagree");
        }
    }
}

/// A sequence random runs reach rarely: refused overlapping starts until the open
/// coordination-request cap refuses them too.
#[test]
fn refused_starts_reach_the_coordination_cap() {
    let mut cmds = vec![Cmd::Start { agent: 0, scope: 2 }];
    cmds.extend((0..39).map(|_| Cmd::Start { agent: 1, scope: 0 }));
    let sqlite = run(&Db::sqlite(), &cmds);
    assert!(sqlite.last().unwrap().starts_with("capacity"), "{sqlite:?}");
    if let Some(pg) = Db::postgres() {
        assert_eq!(sqlite, run(&pg, &cmds));
    }
}
