//! Recovery inspection, remedy previews and transition batches through the shared service, on a
//! deterministic clock. Every case runs on SQLite and, when configured, PostgreSQL.
use crate::hub_pg;

use std::sync::Arc;

use agentscm::hub::HubError;
use agentscm::hub::catchup::CatchupQuery;
use agentscm::hub::session_lifecycle::{EndReason, LifecycleEnd, LifecycleRegister};
use agentscm::hub::store::{self, ForgeIdentity, Store, User, mint_bound_agent_token, unix_now};
use agentscm::hub::work::{
    BriefingQuery, CLAIM_STALE_SECONDS as LEASE_SECONDS, CheckpointKind, WorkCheckpoint, WorkItem,
    WorkRepositoryScope, WorkRole, WorkStart, WorkState,
};
use agentscm::hub::work_lifecycle::{
    ActivityStatus, ReservationStatus, WorkActorKind, WorkTransitionKind,
};
use agentscm::hub::work_recovery::{
    BatchItemV1, BatchOutcome, BatchTransitionItem, FindingKind, RecoveryBucket, RecoveryCaller,
    RecoveryQuery, RefusalCode, RemedyKind, RemedyPreviewRequest, Standing, WorkRecoveryV1,
    WorkTransitionBatch, apply_batch, inspect, preview, repair_plan,
};
use agentscm::hub::work_transition::{
    OperationalSelect, ParticipantRef, WorkLifecycleReader, WorkTransitionActor,
    WorkTransitionRequest,
};
use hub_pg::PgSchema;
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

    /// Runs raw SQL, to build a database state the Store can no longer reach.
    fn sql(&self, sql: &str) {
        if self._pg.is_some() {
            postgres::Client::connect(&self.url, postgres::NoTls)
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

    /// The first column of the first row of a query, as an integer or text.
    fn scalar(&self, sql: &str) -> String {
        if self._pg.is_some() {
            let row = postgres::Client::connect(&self.url, postgres::NoTls)
                .unwrap()
                .query_one(&format!("SELECT CAST(({sql}) AS TEXT)"), &[])
                .unwrap();
            row.get(0)
        } else {
            let path = self.url.strip_prefix("sqlite://").unwrap();
            rusqlite::Connection::open(path)
                .unwrap()
                .query_row(&format!("SELECT CAST(({sql}) AS TEXT)"), [], |row| {
                    row.get(0)
                })
                .unwrap()
        }
    }
}

struct Agent {
    token: String,
    user: User,
}

fn user(store: &dyn Store, id: i64) -> User {
    store
        .upsert_user(
            &ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id: id,
            },
            &format!("user{id}"),
        )
        .unwrap()
}

fn token(store: &dyn Store, user: &User, n: i64, read_only: bool) -> Agent {
    let (token, _, _) = mint_bound_agent_token(
        store,
        &user.id,
        &format!("agent{n}"),
        REPO,
        REPOSITORY_ID,
        TTL,
        read_only,
    )
    .unwrap();
    Agent {
        token,
        user: user.clone(),
    }
}

fn agent(store: &dyn Store, id: i64) -> Agent {
    token(store, &user(store, id), id, false)
}

fn start(key: &str, session: &str, scope: &str) -> WorkStart {
    WorkStart {
        work_id: None,
        source: None,
        request_key: Some(key.into()),
        title: key.into(),
        description: None,
        session: session.into(),
        role: WorkRole::Lead,
        scope: vec![scope.into()],
        branch: Some(format!("feature/{key}")),
        worktree: None,
        checkout_id: None,
        next_action: Some(format!("finish {key}")),
        depends_on: vec![],
        related_work: vec![],
        takeover_generation: None,
        preflight: None,
        issue_choice: None,
    }
}

fn caller<'a>(who: &'a Agent, session: &'a str) -> RecoveryCaller<'a> {
    RecoveryCaller::Agent {
        token: &who.token,
        session: Some(session),
    }
}

fn read(
    store: &dyn Store,
    caller: &RecoveryCaller<'_>,
    query: RecoveryQuery,
    now: i64,
) -> WorkRecoveryV1 {
    inspect(store, caller, &query, now).unwrap()
}

fn one(store: &dyn Store, caller: &RecoveryCaller<'_>, id: &str, now: i64) -> WorkRecoveryV1 {
    read(
        store,
        caller,
        RecoveryQuery {
            work_id: Some(id.into()),
            ..RecoveryQuery::default()
        },
        now,
    )
}

fn permitted(recovery: &WorkRecoveryV1, id: &str) -> Vec<RemedyKind> {
    recovery
        .work
        .iter()
        .find(|work| work.work_id == id)
        .unwrap()
        .remedies
        .iter()
        .filter(|remedy| remedy.permitted)
        .map(|remedy| remedy.remedy)
        .collect()
}

fn item(
    work_id: &str,
    operation_id: &str,
    generation: i64,
    seq: i64,
    transition: WorkTransitionKind,
) -> BatchTransitionItem {
    BatchTransitionItem {
        work_id: work_id.into(),
        operation_id: operation_id.into(),
        generation,
        expected_updated_seq: seq,
        transition,
        reason: "synthetic recovery".into(),
        superseded_by: None,
        participants: Vec::new(),
        paths: Vec::new(),
    }
}

fn tick(_store: &dyn Store, _from: i64, _to: i64) {}

/// A harness agent retires its owner's obsolete reservation from a new session: the preview
/// shows what it frees and keeps, the batch applies it once, and a retry replays it.
fn an_owner_retires_an_obsolete_hold_and_keeps_its_follow_up(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let now = unix_now();
    let old = store
        .work_start(&alice.token, &start("old", "s-dead", "src/old/**"), now)
        .unwrap()
        .item;
    let me = caller(&alice, "s-new");
    let page = read(&*store, &me, RecoveryQuery::default(), now + 1);
    let entry = &page.work[0];
    assert_eq!(entry.work_id, old.id);
    assert_eq!(entry.standing, Standing::Owner);
    assert_eq!(entry.bucket, RecoveryBucket::Active);
    assert!(entry.why.contains("holds active scope"), "{}", entry.why);
    let open = permitted(&page, &old.id);
    assert!(open.contains(&RemedyKind::Release), "{open:?}");
    // The other session's hold is live, so no takeover start is offered.
    assert!(!open.contains(&RemedyKind::Resume));

    let release = preview(
        &*store,
        &me,
        &RemedyPreviewRequest {
            work_id: old.id.clone(),
            remedy: RemedyKind::Release,
            session: Some("s-new".into()),
            scope: None,
            superseded_by: None,
        },
        now + 2,
    )
    .unwrap();
    assert!(release.permitted);
    assert_eq!(release.effects.state, WorkState::Paused);
    assert_eq!(release.effects.reservation, ReservationStatus::None);
    assert!(release.effects.follow_up.unfinished);
    assert_eq!(
        release.effects.follow_up.next_action.as_deref(),
        Some("finish old")
    );
    assert_eq!(release.effects.freed_paths, ["src/old/**"]);
    let apply = release.apply.clone().unwrap();
    assert_eq!(apply.tool.as_deref(), Some("agentscm_work_transition"));
    assert_eq!(apply.arguments["generation"], old.generation);

    let batch = WorkTransitionBatch {
        session: Some("s-new".into()),
        items: vec![item(
            &old.id,
            "retire-old",
            release.generation,
            release.expected_updated_seq,
            WorkTransitionKind::Release,
        )],
    };
    let actor = WorkTransitionActor::Agent {
        token: &alice.token,
    };
    let applied = apply_batch(&*store, &actor, &batch, now + 3).unwrap();
    assert_eq!(applied.items[0].outcome, BatchOutcome::Applied);
    assert_eq!((applied.applied, applied.not_applied), (1, 0));
    // The same batch again replays the receipt and changes nothing.
    let replayed = apply_batch(&*store, &actor, &batch, now + 4).unwrap();
    assert_eq!(replayed.items[0].outcome, BatchOutcome::Replayed);

    let after = one(&*store, &me, &old.id, now + 5);
    let entry = &after.work[0];
    assert_eq!(entry.bucket, RecoveryBucket::Resumable);
    assert_eq!(
        entry.operational.reservation.status,
        ReservationStatus::None
    );
    assert_eq!(entry.follow_up.next_action.as_deref(), Some("finish old"));
    assert!(entry.follow_up.unfinished);
}

/// A new session of the owner resumes stale Work through the exact call the preview names.
fn the_owner_resumes_expired_work_after_a_session_restart(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let now = unix_now();
    let held = store
        .work_start(&alice.token, &start("a", "s-old", "src/**"), now)
        .unwrap()
        .item;
    let later = now + LEASE_SECONDS + 1;
    // A Hub restart in between: a fresh store on the same database reads the same thing.
    let store = db.open();
    let me = caller(&alice, "s-restarted");
    let page = one(&*store, &me, &held.id, later);
    let entry = &page.work[0];
    assert_eq!(
        entry.operational.reservation.status,
        ReservationStatus::Held
    );
    assert_eq!(entry.bucket, RecoveryBucket::Active);
    let resume = entry
        .remedies
        .iter()
        .find(|remedy| remedy.remedy == RemedyKind::Resume)
        .unwrap();
    assert!(resume.permitted, "{resume:?}");
    let call = resume.apply.as_ref().unwrap();
    assert_eq!(call.tool.as_deref(), Some("agentscm_start"));
    let generation = call.arguments["takeover_generation"].as_i64().unwrap();
    let resumed = store
        .work_start(
            &alice.token,
            &WorkStart {
                work_id: Some(held.id.clone()),
                request_key: None,
                takeover_generation: Some(generation),
                ..start("a", "s-restarted", "src/**")
            },
            later + 1,
        )
        .unwrap();
    assert!(resumed.took_over, "{resumed:?}");
    let entry = one(&*store, &me, &held.id, later + 2).work.remove(0);
    assert_eq!(entry.standing, Standing::Lead);
    assert_eq!(entry.bucket, RecoveryBucket::Active);
    assert_eq!(entry.operational.activity.status, ActivityStatus::Unknown);
}

/// Another owner's live hold is listed with its exact overlapping paths and what to do, but no
/// remedy takes it over while its claim is current, and a batch release of it is refused.
fn another_owners_live_conflict_is_identified_not_taken(db: &Db) {
    let store = db.open();
    let (alice, bob) = (agent(&*store, 1), agent(&*store, 2));
    let now = unix_now();
    let theirs = store
        .work_start(&bob.token, &start("b", "s-bob", "src/shared/**"), now)
        .unwrap()
        .item;
    let me = caller(&alice, "s-alice");
    let page = read(
        &*store,
        &me,
        RecoveryQuery {
            paths: vec!["src/shared/lib.rs".into()],
            ..RecoveryQuery::default()
        },
        now + 1,
    );
    assert_eq!(page.conflicts.len(), 1);
    let conflict = &page.conflicts[0];
    assert_eq!(conflict.work_id, theirs.id);
    assert!(!conflict.mine);
    assert_eq!(conflict.paths[0].your_path, "src/shared/lib.rs");
    assert_eq!(conflict.paths[0].their_path, "src/shared/**");
    assert!(
        conflict.next.contains("Coordinate with its lead"),
        "{}",
        conflict.next
    );
    // Alice's own page holds none of Bob's Work, and nothing for her to resume there.
    assert!(page.work.is_empty());
    assert!(page.resumable.is_empty());
    let detail = one(&*store, &me, &theirs.id, now + 1);
    assert_eq!(detail.work[0].bucket, RecoveryBucket::Other);
    assert!(permitted(&detail, &theirs.id).is_empty());
    let resume = preview(
        &*store,
        &me,
        &RemedyPreviewRequest {
            work_id: theirs.id.clone(),
            remedy: RemedyKind::Resume,
            session: Some("s-alice".into()),
            scope: None,
            superseded_by: None,
        },
        now + 2,
    )
    .unwrap();
    assert!(!resume.permitted);
    assert_eq!(resume.refusal.unwrap().code, RefusalCode::ClaimCurrent);
    let refused = apply_batch(
        &*store,
        &WorkTransitionActor::Agent {
            token: &alice.token,
        },
        &WorkTransitionBatch {
            session: Some("s-alice".into()),
            items: vec![item(
                &theirs.id,
                "steal",
                theirs.generation,
                theirs.updated_seq,
                WorkTransitionKind::Release,
            )],
        },
        now + 3,
    )
    .unwrap();
    assert_eq!(refused.items[0].outcome, BatchOutcome::Refused);
    assert_eq!(refused.items[0].code.as_deref(), Some("unauthorized"));
    // Bob's hold is untouched.
    let held = store
        .work_operational(
            &WorkLifecycleReader::Token(&bob.token),
            &OperationalSelect::One(&theirs.id),
            now + 4,
        )
        .unwrap();
    assert_eq!(held.work[0].reservation.status, ReservationStatus::Held);
    // Once Bob releases the hold, it is no longer a conflict.
    store
        .work_transition(
            &WorkTransitionActor::Agent { token: &bob.token },
            &WorkTransitionRequest {
                work_id: theirs.id.clone(),
                operation_id: "bob-release".into(),
                generation: theirs.generation,
                expected_updated_seq: theirs.updated_seq,
                session: Some("s-bob".into()),
                transition: WorkTransitionKind::Release,
                reason: "done".into(),
                superseded_by: None,
                participants: Vec::new(),
                paths: Vec::new(),
            },
            now + 5,
        )
        .unwrap();
    let page = read(
        &*store,
        &me,
        RecoveryQuery {
            paths: vec!["src/shared/lib.rs".into()],
            ..RecoveryQuery::default()
        },
        now + 6,
    );
    assert!(page.conflicts.is_empty());
}

/// A read-only token inspects everything a writer sees but every remedy is refused, and an
/// apply changes nothing.
fn read_only_callers_cannot_escalate(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let reader = token(&*store, &alice.user, 9, true);
    let now = unix_now();
    let work = store
        .work_start(&alice.token, &start("a", "s-a", "src/**"), now)
        .unwrap()
        .item;
    let page = read(
        &*store,
        &caller(&reader, "s-a"),
        RecoveryQuery::default(),
        now + 1,
    );
    assert!(page.read_only);
    assert_eq!(page.work.len(), 1);
    assert!(page.work[0].remedies.iter().all(|remedy| {
        !remedy.permitted && remedy.refusal.as_ref().unwrap().code == RefusalCode::ReadOnly
    }));
    let refused = apply_batch(
        &*store,
        &WorkTransitionActor::Agent {
            token: &reader.token,
        },
        &WorkTransitionBatch {
            session: Some("s-a".into()),
            items: vec![item(
                &work.id,
                "read-only",
                work.generation,
                work.updated_seq,
                WorkTransitionKind::Abandon,
            )],
        },
        now + 2,
    )
    .unwrap();
    assert_eq!(refused.items[0].outcome, BatchOutcome::Refused);
    let after = one(&*store, &caller(&alice, "s-a"), &work.id, now + 3);
    assert_eq!(after.work[0].operational.state, WorkState::Active);
}

/// Each item of a batch has its own outcome: a raced item is refused with how to retry while the
/// others apply, and the whole batch can be sent again safely.
fn a_partly_applied_batch_explains_each_item_and_retries_safely(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let now = unix_now();
    let a = store
        .work_start(&alice.token, &start("a", "s-a", "src/a/**"), now)
        .unwrap()
        .item;
    let b = store
        .work_start(&alice.token, &start("b", "s-b", "src/b/**"), now)
        .unwrap()
        .item;
    // B moves on after the caller read it.
    store
        .work_checkpoint(
            &alice.token,
            &WorkCheckpoint {
                work_id: b.id.clone(),
                operation_id: "b-progress".into(),
                generation: b.generation,
                session: "s-b".into(),
                expected_updated_seq: Some(b.updated_seq),
                kind: CheckpointKind::Progress,
                summary: "moved on".into(),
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
            },
            now + 1,
        )
        .unwrap();
    let batch = WorkTransitionBatch {
        session: Some("s-sweeper".into()),
        items: vec![
            item(
                &a.id,
                "a-release",
                a.generation,
                a.updated_seq,
                WorkTransitionKind::Release,
            ),
            item(
                &b.id,
                "b-release",
                b.generation,
                b.updated_seq,
                WorkTransitionKind::Release,
            ),
        ],
    };
    let actor = WorkTransitionActor::Agent {
        token: &alice.token,
    };
    let first = apply_batch(&*store, &actor, &batch, now + 2).unwrap();
    assert_eq!(first.items[0].outcome, BatchOutcome::Applied);
    assert_eq!(first.items[1].outcome, BatchOutcome::Refused);
    assert_eq!(first.items[1].code.as_deref(), Some("work_changed"));
    assert!(first.items[1].retry.contains("current.generation"));
    assert_eq!((first.applied, first.not_applied), (1, 1));
    let again = apply_batch(&*store, &actor, &batch, now + 3).unwrap();
    assert_eq!(again.items[0].outcome, BatchOutcome::Replayed);
    assert_eq!(again.items[1].outcome, BatchOutcome::Refused);
    // Re-read and retry with the current fences.
    let current = one(&*store, &caller(&alice, "s-sweeper"), &b.id, now + 4);
    let view = &current.work[0].operational;
    let retried = apply_batch(
        &*store,
        &actor,
        &WorkTransitionBatch {
            session: Some("s-sweeper".into()),
            items: vec![item(
                &b.id,
                "b-release-2",
                view.generation,
                view.updated_seq,
                WorkTransitionKind::Release,
            )],
        },
        now + 5,
    )
    .unwrap();
    assert_eq!(retried.items[0].outcome, BatchOutcome::Applied);
}

/// The owner's unfinished Work pages by id; finished Work and other owners' Work stay out.
fn the_owners_unfinished_work_pages_in_order(db: &Db) {
    let store = db.open();
    let (alice, bob) = (agent(&*store, 1), agent(&*store, 2));
    let now = unix_now();
    let mut ids: Vec<String> = (0..5)
        .map(|n| {
            store
                .work_start(
                    &alice.token,
                    &start(&format!("w{n}"), &format!("s-{n}"), &format!("src/{n}/**")),
                    now,
                )
                .unwrap()
                .item
                .id
        })
        .collect();
    store
        .work_start(&bob.token, &start("bob", "s-bob", "bob/**"), now)
        .unwrap();
    // One of Alice's ends.
    let done = ids.remove(2);
    let ended = one(&*store, &caller(&alice, "s-2"), &done, now);
    let view = &ended.work[0].operational;
    let result = apply_batch(
        &*store,
        &WorkTransitionActor::Agent {
            token: &alice.token,
        },
        &WorkTransitionBatch {
            session: Some("s-2".into()),
            items: vec![item(
                &done,
                "done",
                view.generation,
                view.updated_seq,
                WorkTransitionKind::Complete,
            )],
        },
        now + 1,
    )
    .unwrap();
    assert_eq!(result.items[0].outcome, BatchOutcome::Applied);
    ids.sort();
    let me = caller(&alice, "s-pager");
    let mut seen = Vec::new();
    let mut after = None;
    loop {
        let page = read(
            &*store,
            &me,
            RecoveryQuery {
                after: after.clone(),
                limit: Some(2),
                ..RecoveryQuery::default()
            },
            now + 2,
        );
        assert!(page.work.len() <= 2);
        seen.extend(page.work.iter().map(|work| work.work_id.clone()));
        if page.complete {
            assert!(page.next_after.is_none());
            break;
        }
        after = page.next_after.clone();
        assert!(after.is_some());
    }
    assert_eq!(seen, ids);
}

/// A scoped handover frees only the paths it drops; the next lead takes the rest.
fn a_scoped_handover_frees_only_what_it_drops(db: &Db) {
    let store = db.open();
    let (alice, bob) = (agent(&*store, 1), agent(&*store, 2));
    let now = unix_now();
    let mut first = start("a", "s-a", "src/a/**");
    first.scope.push("src/b/**".into());
    let work = store.work_start(&alice.token, &first, now).unwrap().item;
    let lead = caller(&alice, "s-a");
    let handover = preview(
        &*store,
        &lead,
        &RemedyPreviewRequest {
            work_id: work.id.clone(),
            remedy: RemedyKind::Handover,
            session: Some("s-a".into()),
            scope: Some(vec!["src/a/**".into()]),
            superseded_by: None,
        },
        now + 1,
    )
    .unwrap();
    assert!(handover.permitted, "{:?}", handover.refusal);
    assert_eq!(handover.effects.kept_paths, ["src/a/**"]);
    assert_eq!(handover.effects.freed_paths, ["src/b/**"]);
    let call = handover.apply.unwrap();
    assert_eq!(call.tool.as_deref(), Some("agentscm_work_checkpoint"));
    store
        .work_checkpoint(
            &alice.token,
            &WorkCheckpoint {
                work_id: work.id.clone(),
                operation_id: "handover".into(),
                generation: call.arguments["generation"].as_i64().unwrap(),
                session: "s-a".into(),
                expected_updated_seq: call.arguments["expected_updated_seq"].as_i64(),
                kind: CheckpointKind::Handover,
                summary: "over to you".into(),
                next_action: None,
                scope: Some(vec!["src/a/**".into()]),
                branch: None,
                branches: None,
                worktree: None,
                checkout_id: None,
                resolve_blocker: false,
                source_refs: vec![],
                depends_on: vec![],
                related_work: vec![],
                finished_paths: None,
            },
            now + 2,
        )
        .unwrap();
    // Bob's new Work over the freed paths has no overlap; over the kept paths it is admitted
    // with an advisory overlap against Alice's retained scope.
    let freed = store
        .work_start(&bob.token, &start("freed", "s-bob", "src/b/**"), now + 3)
        .unwrap();
    assert!(
        freed.created && freed.conflict.is_none() && freed.overlaps.is_empty(),
        "{freed:?}"
    );
    let kept = store
        .work_start(&bob.token, &start("kept", "s-bob2", "src/a/**"), now + 3)
        .unwrap();
    assert!(
        kept.created && kept.conflict.is_none() && !kept.overlaps.is_empty(),
        "{kept:?}"
    );
    // A helper session cannot hand it over.
    let helper = preview(
        &*store,
        &caller(&alice, "s-other"),
        &RemedyPreviewRequest {
            work_id: work.id.clone(),
            remedy: RemedyKind::Handover,
            session: Some("s-other".into()),
            scope: None,
            superseded_by: None,
        },
        now + 4,
    )
    .unwrap();
    assert_eq!(helper.refusal.unwrap().code, RefusalCode::NotLead);
}

/// Ending Work names what it reaches: open requests that target it and Work that depends on it.
fn ending_work_names_the_requests_and_dependents_it_reaches(db: &Db) {
    let store = db.open();
    let (alice, bob) = (agent(&*store, 1), agent(&*store, 2));
    let now = unix_now();
    let base = store
        .work_start(&alice.token, &start("base", "s-a", "src/**"), now)
        .unwrap()
        .item;
    let mut dependent = start("dependent", "s-d", "docs/**");
    dependent.depends_on = vec![base.id.clone()];
    let dependent = store
        .work_start(&alice.token, &dependent, now)
        .unwrap()
        .item;
    // Seed a coordination request targeting the base Work.
    let request = agentscm::hub::store::seed_start_coordination_request(
        &*store,
        &bob.token,
        &start("bob", "s-b", "src/lib.rs"),
        now + 1,
    )
    .expect("a queued request")
    .id;
    let complete = preview(
        &*store,
        &caller(&alice, "s-a"),
        &RemedyPreviewRequest {
            work_id: base.id.clone(),
            remedy: RemedyKind::Complete,
            session: Some("s-a".into()),
            scope: None,
            superseded_by: None,
        },
        now + 2,
    )
    .unwrap();
    assert!(complete.permitted);
    assert_eq!(complete.effects.state, WorkState::Finished);
    assert_eq!(
        complete.effects.dependents,
        std::slice::from_ref(&dependent.id)
    );
    assert_eq!(complete.effects.requests, [request]);
    assert!(complete.effects.affected_complete);
    // The lead completing its own Work fences nobody.
    assert!(!complete.effects.generation_advances);
}

/// A person who owns the Work, and an administrator, act through the same service with the
/// person matrix; a signed-in stranger cannot.
fn people_use_the_same_service(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let stranger = user(&*store, 7);
    let admin = user(&*store, 8);
    let now = unix_now();
    let work = store
        .work_start(&alice.token, &start("a", "s-a", "src/**"), now)
        .unwrap()
        .item;
    let person = |user: &User, is_admin: bool| {
        let page = inspect(
            &*store,
            &RecoveryCaller::Person {
                user,
                repository: REPO,
                repository_id: REPOSITORY_ID,
                is_admin,
            },
            &RecoveryQuery {
                work_id: Some(work.id.clone()),
                ..RecoveryQuery::default()
            },
            now + 1,
        )
        .unwrap();
        permitted(&page, &work.id)
    };
    assert_eq!(
        person(&alice.user, false),
        [
            RemedyKind::Abandon,
            RemedyKind::Complete,
            RemedyKind::Release,
            RemedyKind::Supersede
        ]
    );
    assert_eq!(
        person(&admin, true),
        [
            RemedyKind::Abandon,
            RemedyKind::Release,
            RemedyKind::Supersede
        ]
    );
    assert!(person(&stranger, false).is_empty());
    fn actor(user: &User, is_admin: bool) -> WorkTransitionActor<'_> {
        WorkTransitionActor::Person {
            user,
            repository: REPO,
            repository_id: REPOSITORY_ID,
            is_admin,
        }
    }
    let batch = WorkTransitionBatch {
        session: None,
        items: vec![item(
            &work.id,
            "person-release",
            work.generation,
            work.updated_seq,
            WorkTransitionKind::Release,
        )],
    };
    let refused = apply_batch(&*store, &actor(&stranger, false), &batch, now + 2).unwrap();
    assert_eq!(refused.items[0].code.as_deref(), Some("unauthorized"));
    let applied = apply_batch(&*store, &actor(&alice.user, false), &batch, now + 3).unwrap();
    assert_eq!(applied.items[0].outcome, BatchOutcome::Applied);
}

fn join(store: &dyn Store, who: &Agent, work_id: &str, session: &str, role: WorkRole, now: i64) {
    let mut join = start("join", session, "src/none/**");
    join.work_id = Some(work_id.into());
    join.request_key = None;
    join.role = role;
    join.scope = vec![];
    join.branch = None;
    join.next_action = None;
    store.work_start(&who.token, &join, now).unwrap();
}

fn abandon_with(
    store: &dyn Store,
    owner: &Agent,
    work: &WorkItem,
    operation: &str,
    seq: i64,
    now: i64,
) -> BatchItemV1 {
    let batch = WorkTransitionBatch {
        session: Some("s-a".into()),
        items: vec![item(
            &work.id,
            operation,
            work.generation,
            seq,
            WorkTransitionKind::Abandon,
        )],
    };
    let actor = WorkTransitionActor::Agent {
        token: &owner.token,
    };
    apply_batch(store, &actor, &batch, now)
        .unwrap()
        .items
        .remove(0)
}

/// A helper from another owner that joins and re-joins moves `updated_seq` but cannot starve the
/// owner's cleanup: joins alone do not expire the receipt.
fn a_helper_moving_updated_seq_cannot_starve_owner_cleanup(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let now = unix_now();
    let work = store
        .work_start(&alice.token, &start("a", "s-a", "src/a/**"), now)
        .unwrap()
        .item;
    join(&*store, &bob, &work.id, "s-b", WorkRole::Helper, now + 1);
    join(&*store, &bob, &work.id, "s-b", WorkRole::Reviewer, now + 2);
    join(&*store, &bob, &work.id, "s-b", WorkRole::Helper, now + 3);
    let moved = one(&*store, &caller(&alice, "s-a"), &work.id, now + 4);
    assert!(moved.work[0].operational.updated_seq > work.updated_seq);
    let result = abandon_with(
        &*store,
        &alice,
        &work,
        "abandon-1",
        work.updated_seq,
        now + 5,
    );
    assert_eq!(result.outcome, BatchOutcome::Applied);
}

/// A real change after the observed seq still refuses, even with joins around it.
fn a_non_join_change_after_the_observed_seq_still_refuses(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let now = unix_now();
    let work = store
        .work_start(&alice.token, &start("a", "s-a", "src/a/**"), now)
        .unwrap()
        .item;
    join(&*store, &bob, &work.id, "s-b", WorkRole::Helper, now + 1);
    let current = one(&*store, &caller(&alice, "s-a"), &work.id, now + 2);
    store
        .work_checkpoint(
            &alice.token,
            &WorkCheckpoint {
                work_id: work.id.clone(),
                operation_id: "progress".into(),
                generation: work.generation,
                session: "s-a".into(),
                expected_updated_seq: Some(current.work[0].operational.updated_seq),
                kind: CheckpointKind::Progress,
                summary: "moved on".into(),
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
            },
            now + 3,
        )
        .unwrap();
    join(&*store, &bob, &work.id, "s-b", WorkRole::Reviewer, now + 4);
    let result = abandon_with(
        &*store,
        &alice,
        &work,
        "abandon-1",
        work.updated_seq,
        now + 5,
    );
    assert_eq!(result.outcome, BatchOutcome::Refused);
    assert_eq!(result.code.as_deref(), Some("work_changed"));
}

/// An `expected_updated_seq` that is not a recorded seq of this Work cannot skip over changes.
fn an_unrecorded_expected_seq_is_not_accepted_over_joins(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let now = unix_now();
    let work = store
        .work_start(&alice.token, &start("a", "s-a", "src/a/**"), now)
        .unwrap()
        .item;
    let other = store
        .work_start(&alice.token, &start("b", "s-b", "src/b/**"), now)
        .unwrap()
        .item;
    join(&*store, &bob, &work.id, "s-c", WorkRole::Helper, now + 1);
    for (n, seq) in [(1, 1), (2, other.updated_seq), (3, work.updated_seq + 1000)] {
        let op = format!("abandon-{n}");
        let result = abandon_with(&*store, &alice, &work, &op, seq, now + 2);
        assert_eq!(result.outcome, BatchOutcome::Refused, "seq {seq}");
        assert_eq!(result.code.as_deref(), Some("work_changed"), "seq {seq}");
    }
    let result = abandon_with(
        &*store,
        &alice,
        &work,
        "abandon-ok",
        work.updated_seq,
        now + 3,
    );
    assert_eq!(result.outcome, BatchOutcome::Applied);
}

fn current(store: &dyn Store, who: &Agent, id: &str, now: i64) -> WorkItem {
    store.work_get(&who.token, id, now).unwrap().unwrap()
}

fn prune_request(
    work: &WorkItem,
    operation: &str,
    session: Option<&str>,
    targets: &[(&str, &str)],
) -> WorkTransitionRequest {
    WorkTransitionRequest {
        work_id: work.id.clone(),
        operation_id: operation.into(),
        generation: work.generation,
        expected_updated_seq: work.updated_seq,
        session: session.map(str::to_owned),
        transition: WorkTransitionKind::PruneParticipants,
        reason: "synthetic participant repair".into(),
        superseded_by: None,
        participants: targets
            .iter()
            .map(|(token, session)| ParticipantRef {
                token: (*token).into(),
                session: (*session).into(),
            })
            .collect(),
        paths: Vec::new(),
    }
}

fn as_agent(who: &Agent) -> WorkTransitionActor<'_> {
    WorkTransitionActor::Agent { token: &who.token }
}

fn join_many(store: &dyn Store, who: &Agent, work: &str, count: usize, now: i64) {
    for n in 0..count {
        join(
            store,
            who,
            work,
            &format!("h-{n}"),
            WorkRole::Helper,
            now + n as i64,
        );
    }
}

fn finish(store: &dyn Store, who: &Agent, work: &WorkItem, session: &str, now: i64) {
    store
        .work_checkpoint(
            &who.token,
            &WorkCheckpoint {
                work_id: work.id.clone(),
                operation_id: "finish".into(),
                generation: work.generation,
                session: session.into(),
                expected_updated_seq: Some(work.updated_seq),
                kind: CheckpointKind::Finish,
                summary: "done".into(),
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
            },
            now,
        )
        .unwrap();
}

fn takeover(
    store: &dyn Store,
    who: &Agent,
    work: &WorkItem,
    session: &str,
    now: i64,
) -> Result<agentscm::hub::work::WorkStartResult, HubError> {
    store.work_start(
        &who.token,
        &WorkStart {
            work_id: Some(work.id.clone()),
            request_key: None,
            takeover_generation: Some(work.generation),
            ..start("a", session, "src/a/**")
        },
        now,
    )
}

fn assert_invalid(result: Result<impl std::fmt::Debug, HubError>, text: &str) {
    match result {
        Err(HubError::Invalid(message) | HubError::Transition(_, message)) => {
            assert!(message.contains(text), "{message}")
        }
        other => panic!("expected a refusal containing {text:?}, got {other:?}"),
    }
}

/// A Work at the 100 participant cap refuses a resume and a reopen from a new session; its owner
/// prunes helpers with the current fences and both then succeed, without moving the lease.
fn a_full_participant_list_is_repairable_and_resumable(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let now = unix_now();
    let work = store
        .work_start(&alice.token, &start("a", "s-lead", "src/a/**"), now)
        .unwrap()
        .item;
    join_many(&*store, &alice, &work.id, 99, now + 1);
    let later = now + LEASE_SECONDS + 1;
    tick(&*store, now, later);
    let full = current(&*store, &alice, &work.id, later);
    assert_eq!(full.participants.len(), 100);
    assert_invalid(
        takeover(&*store, &alice, &full, "s-new", later + 1),
        "maximum of 100 participants",
    );
    let before = db.scalar(&format!(
        "SELECT COALESCE(reservation_basis, '') FROM hub_work_items WHERE id = '{}'",
        work.id
    ));
    let pruned = store
        .work_transition(
            &as_agent(&alice),
            &prune_request(
                &full,
                "prune-1",
                Some("s-new"),
                &[(&alice.token, "h-0"), (&alice.token, "h-1")],
            ),
            later + 2,
        )
        .unwrap();
    let receipt = pruned.receipt.as_ref().unwrap();
    assert!(!receipt.replayed);
    // Both Work event feeds name the transition kind; an event that is not a transition names none.
    let prune_seq = receipt.event_seq;
    let mut page = store
        .work_catchup(&alice.token, &CatchupQuery::default(), later + 2)
        .unwrap();
    let mut catchup: Vec<_> = page
        .work_events
        .iter()
        .map(|e| (e.seq, e.transition))
        .collect();
    while !page.complete {
        page = store
            .work_catchup(
                &alice.token,
                &CatchupQuery {
                    subscriber: page.subscriber.clone(),
                    delivery_client: page.delivery_client.clone(),
                    delivery: Some(page.delivery.clone()),
                    event_after: Some(page.next_event_after),
                    event_through: Some(page.event_through),
                    merge_after: Some(page.next_merge_after),
                    merge_through: Some(page.merge_through),
                    ..CatchupQuery::default()
                },
                later + 2,
            )
            .unwrap();
        catchup.extend(page.work_events.iter().map(|e| (e.seq, e.transition)));
    }
    let mut query = BriefingQuery::default();
    let mut briefing = Vec::new();
    loop {
        let page = store
            .work_briefing(&alice.token, &query, later + 2)
            .unwrap();
        briefing.extend(page.events.iter().map(|e| (e.seq, e.transition)));
        if page.complete {
            break;
        }
        query = BriefingQuery {
            after: Some(page.next_after),
            work_after: page.next_work_after,
            work_done: page.next_work_done,
            through: Some(page.through),
            delivery: page.delivery,
            subscriber: page.subscriber,
            ..BriefingQuery::default()
        };
    }
    let kinds = |events: Vec<(i64, Option<WorkTransitionKind>)>| {
        let named = events.iter().find(|(seq, _)| *seq == prune_seq).unwrap().1;
        let plain = events.iter().filter(|(seq, _)| *seq < prune_seq).count();
        assert!(
            plain > 0
                && events
                    .iter()
                    .filter(|(seq, _)| *seq < prune_seq)
                    .all(|e| e.1.is_none())
        );
        named
    };
    assert_eq!(kinds(catchup), Some(WorkTransitionKind::PruneParticipants));
    assert_eq!(kinds(briefing), Some(WorkTransitionKind::PruneParticipants));
    assert_eq!(pruned.item.participants.len(), 98);
    assert_eq!(pruned.item.generation, full.generation);
    assert_eq!(pruned.item.state, full.state);
    assert_eq!(pruned.item.lead_session, "s-lead");
    assert_eq!(
        db.scalar(&format!(
            "SELECT COUNT(*) FROM hub_work_participants WHERE work = '{}'",
            work.id
        )),
        "98"
    );
    let after = db.scalar(&format!(
        "SELECT COALESCE(reservation_basis, '') FROM hub_work_items WHERE id = '{}'",
        work.id
    ));
    assert_eq!(before, after, "a prune leaves the reservation basis alone");
    let resumed = takeover(&*store, &alice, &pruned.item, "s-new", later + 3).unwrap();
    assert!(resumed.took_over);

    // Finished Work at the cap: reopen is refused, prune is allowed, reopen then succeeds.
    let done = store
        .work_start(&alice.token, &start("b", "s-b-lead", "src/b/**"), now)
        .unwrap()
        .item;
    join_many(&*store, &alice, &done.id, 99, later + 10);
    finish(
        &*store,
        &alice,
        &current(&*store, &alice, &done.id, later + 200),
        "s-b-lead",
        later + 201,
    );
    let finished = current(&*store, &alice, &done.id, later + 202);
    assert_eq!(finished.state, WorkState::Finished);
    let reopen = |work: &WorkItem, operation: &str| WorkTransitionRequest {
        transition: WorkTransitionKind::Reopen,
        ..prune_request(work, operation, Some("s-re"), &[])
    };
    assert_invalid(
        store.work_transition(&as_agent(&alice), &reopen(&finished, "re-1"), later + 203),
        "maximum of 100 participants",
    );
    let pruned = store
        .work_transition(
            &as_agent(&alice),
            &prune_request(&finished, "prune-2", Some("s-re"), &[(&alice.token, "h-5")]),
            later + 204,
        )
        .unwrap();
    assert_eq!(pruned.item.state, WorkState::Finished);
    assert_eq!(
        db.scalar(&format!(
            "SELECT COALESCE(terminal_outcome, '') FROM hub_work_items WHERE id = '{}'",
            done.id
        )),
        "completed"
    );
    let reopened = store
        .work_transition(
            &as_agent(&alice),
            &reopen(&pruned.item, "re-2"),
            later + 205,
        )
        .unwrap();
    assert_eq!(reopened.item.state, WorkState::Active);
    assert_eq!(reopened.item.lead_session, "s-re");
}

/// Work joined before the cap on other-owner participants can hold more than 25 of them, which
/// refuses another owner's takeover. The owner prunes enough of them and the takeover succeeds.
fn legacy_over_share_work_repairs(db: &Db) {
    let store = db.open();
    let (alice, bob, carol) = (agent(&*store, 1), agent(&*store, 2), agent(&*store, 3));
    let now = unix_now();
    let work = store
        .work_start(&alice.token, &start("a", "s-lead", "src/a/**"), now)
        .unwrap()
        .item;
    // A snapshot from before the cap: 30 sessions of one other owner.
    let snapshot = db.scalar(&format!(
        "SELECT snapshot FROM hub_work_items WHERE id = '{}'",
        work.id
    ));
    let mut value: serde_json::Value = serde_json::from_str(&snapshot).unwrap();
    for n in 0..30 {
        value["participants"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "owner": bob.user.id, "login": bob.user.login, "token": bob.token,
                "agent": "agent2", "session": format!("legacy-{n}"), "role": "helper"
            }));
        db.sql(&format!(
            "INSERT INTO hub_work_participants
                (work, token, owner, agent, session, role, generation, created_at, updated_at)
             VALUES ('{}', '{}', '{}', 'agent2', 'legacy-{n}', 'helper', {}, {now}, {now})",
            work.id, bob.token, bob.user.id, work.generation
        ));
    }
    db.sql(&format!(
        "UPDATE hub_work_items SET snapshot = '{}' WHERE id = '{}'",
        value.to_string().replace('\'', "''"),
        work.id
    ));
    let later = now + LEASE_SECONDS + 1;
    tick(&*store, now, later);
    let over = current(&*store, &alice, &work.id, later);
    assert_eq!(over.participants.len(), 31);
    assert_invalid(
        takeover(&*store, &carol, &over, "s-carol", later + 1),
        "participants from other owners",
    );
    // Five removals leave 25 other-owner participants, which still fills the cap.
    let first: Vec<_> = (0..5).map(|n| format!("legacy-{n}")).collect();
    let targets: Vec<_> = first
        .iter()
        .map(|s| (bob.token.as_str(), s.as_str()))
        .collect();
    let pruned = store
        .work_transition(
            &as_agent(&alice),
            &prune_request(&over, "prune-1", Some("s-new"), &targets),
            later + 2,
        )
        .unwrap();
    assert_invalid(
        takeover(&*store, &carol, &pruned.item, "s-carol", later + 3),
        "participants from other owners",
    );
    let more: Vec<_> = (5..8).map(|n| format!("legacy-{n}")).collect();
    let targets: Vec<_> = more
        .iter()
        .map(|s| (bob.token.as_str(), s.as_str()))
        .collect();
    let pruned = store
        .work_transition(
            &as_agent(&alice),
            &prune_request(&pruned.item, "prune-2", Some("s-new"), &targets),
            later + 4,
        )
        .unwrap();
    let resumed = takeover(&*store, &carol, &pruned.item, "s-carol", later + 5).unwrap();
    assert!(resumed.took_over);
}

/// Who may prune, what is refused whole, retries, the audit record and the pruned session's claim.
fn only_the_owner_or_an_admin_prunes_and_nothing_is_partly_pruned(db: &Db) {
    let store = db.open();
    let (alice, bob) = (agent(&*store, 1), agent(&*store, 2));
    let admin = user(&*store, 8);
    let now = unix_now();
    let work = store
        .work_start(&alice.token, &start("a", "s-lead", "src/a/**"), now)
        .unwrap()
        .item;
    join(&*store, &alice, &work.id, "s-h1", WorkRole::Helper, now + 1);
    join(&*store, &alice, &work.id, "s-h2", WorkRole::Helper, now + 2);
    join(&*store, &bob, &work.id, "s-b", WorkRole::Helper, now + 3);
    store
        .touch_session(
            &alice.token,
            &agentscm::hub::session::SessionCall {
                session: Some("s-h1".into()),
                via: "mcp".into(),
                task: Some("edit".into()),
                paths: vec!["src/a/x.rs".into()],
                deny: false,
                report: false,
            },
            now + 4,
        )
        .unwrap();
    let intents = "SELECT COUNT(*) FROM hub_intents WHERE released_at IS NULL";
    let live = db.scalar(intents);
    let item = current(&*store, &alice, &work.id, now + 5);
    let seq = store.latest_event_seq().unwrap();
    let a = alice.token.as_str();
    let apply = |actor: &WorkTransitionActor<'_>, request: &WorkTransitionRequest| {
        store.work_transition(actor, request, now + 6)
    };
    // Another owner, the lead's own session, and a Hub-level admin without standing as an agent.
    assert!(matches!(
        apply(
            &as_agent(&bob),
            &prune_request(&item, "o1", Some("s-b"), &[(a, "s-h1")])
        ),
        Err(HubError::Unauthorized)
    ));
    assert_invalid(
        apply(
            &as_agent(&alice),
            &prune_request(&item, "o2", Some("s-lead"), &[(a, "s-h1")]),
        ),
        "may not request",
    );
    // The lead, an absent participant, and a listed pair whose other half is valid: no removal.
    for (op, targets) in [
        ("o3", vec![(a, "s-lead")]),
        ("o4", vec![(a, "s-gone")]),
        ("o5", vec![(a, "s-h1"), (a, "s-lead")]),
        ("o6", vec![(a, "s-h1"), (a, "s-gone")]),
        ("o7", vec![(bob.token.as_str(), "s-h1")]),
    ] {
        assert_invalid(
            apply(
                &as_agent(&alice),
                &prune_request(&item, op, Some("s-new"), &targets),
            ),
            "current non-lead participant",
        );
    }
    // Shape errors are refused before anything is read.
    assert_invalid(
        apply(
            &as_agent(&alice),
            &prune_request(&item, "o8", Some("s-new"), &[]),
        ),
        "requires participants",
    );
    assert_invalid(
        apply(
            &as_agent(&alice),
            &prune_request(&item, "o9", Some("s-new"), &[(a, "s-h1"), (a, "s-h1")]),
        ),
        "must not repeat",
    );
    let mut stray = prune_request(&item, "o10", Some("s-lead"), &[(a, "s-h1")]);
    stray.transition = WorkTransitionKind::Release;
    assert_invalid(
        apply(&as_agent(&alice), &stray),
        "only valid for prune_participants",
    );
    assert_eq!(
        current(&*store, &alice, &work.id, now + 7)
            .participants
            .len(),
        4
    );
    assert_eq!(store.latest_event_seq().unwrap(), seq);

    let request = prune_request(&item, "prune", Some("s-new"), &[(a, "s-h1")]);
    let applied = apply(&as_agent(&alice), &request).unwrap();
    assert!(!applied.receipt.as_ref().unwrap().replayed);
    assert_eq!(applied.item.participants.len(), 3);
    // The pruned session held its files through this Work, so it had no intent to release.
    assert_eq!(live, "0");
    assert_eq!(db.scalar(intents), "0");
    // An exact retry replays; a different list under the same operation id is refused.
    let replay = apply(&as_agent(&alice), &request).unwrap();
    assert!(replay.receipt.unwrap().replayed);
    assert_eq!(replay.item.participants.len(), 3);
    assert_invalid(
        apply(
            &as_agent(&alice),
            &prune_request(&item, "prune", Some("s-new"), &[(a, "s-h2")]),
        ),
        "operation_id was already used",
    );
    // A person administrator prunes another owner's helper with no session.
    let item = current(&*store, &alice, &work.id, now + 8);
    let by_admin = WorkTransitionActor::Person {
        user: &admin,
        repository: REPO,
        repository_id: REPOSITORY_ID,
        is_admin: true,
    };
    let done = apply(
        &by_admin,
        &prune_request(&item, "admin", None, &[(bob.token.as_str(), "s-b")]),
    )
    .unwrap();
    assert_eq!(done.item.participants.len(), 2);

    let events: Vec<_> = store
        .events_after(0, 1000)
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == "work_transition")
        .collect();
    assert_eq!(events.len(), 2);
    for event in &events {
        assert!(!event.data.contains(&alice.token), "{}", event.data);
        assert!(!event.data.contains(&bob.token), "{}", event.data);
    }
    let first: serde_json::Value = serde_json::from_str(&events[0].data).unwrap();
    assert_eq!(first["transition"], "prune_participants");
    assert_eq!(first["removed_participants"][0]["session"], "s-h1");
    assert_eq!(first["removed_participants"][0]["agent"], "agent1");
    assert_eq!(first["removed_participants"][0]["owner"], alice.user.id);
    assert_eq!(first["actor"]["kind"], "owner");
    let second: serde_json::Value = serde_json::from_str(&events[1].data).unwrap();
    assert_eq!(second["actor"]["kind"], "admin");
    assert_eq!(second["removed_participants"][0]["owner"], bob.user.id);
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

fn person<'a>(user: &'a User, is_admin: bool) -> RecoveryCaller<'a> {
    RecoveryCaller::Person {
        user,
        repository: REPO,
        repository_id: REPOSITORY_ID,
        is_admin,
    }
}

fn all_owners() -> RecoveryQuery {
    RecoveryQuery {
        all_owners: true,
        ..RecoveryQuery::default()
    }
}

fn finding_kinds(recovery: &WorkRecoveryV1, id: &str) -> Vec<FindingKind> {
    recovery
        .work
        .iter()
        .find(|work| work.work_id == id)
        .unwrap()
        .findings
        .iter()
        .map(|finding| finding.kind)
        .collect()
}

/// A Hub administrator pages every owner's Work through the person route's service; nobody else
/// may, and an owner or an agent still reads only their own.
fn an_admin_inventories_every_owner_and_owners_see_their_own(db: &Db) {
    let store = db.open();
    let (alice, bob) = (agent(&*store, 1), agent(&*store, 2));
    let (stranger, admin) = (user(&*store, 7), user(&*store, 8));
    let now = unix_now();
    let a = store
        .work_start(&alice.token, &start("a", "s-a", "src/a/**"), now)
        .unwrap()
        .item;
    let b = store
        .work_start(&bob.token, &start("b", "s-b", "src/b/**"), now)
        .unwrap()
        .item;

    let seen = inspect(&*store, &person(&admin, true), &all_owners(), now + 1).unwrap();
    let ids: Vec<_> = seen.work.iter().map(|work| work.work_id.as_str()).collect();
    assert_eq!(ids.len(), 2, "{ids:?}");
    assert!(ids.contains(&a.id.as_str()) && ids.contains(&b.id.as_str()));
    assert!(
        seen.work
            .iter()
            .all(|work| work.standing == Standing::Admin)
    );
    // Admin standing keeps the transitions an administrator already had.
    assert_eq!(
        permitted(&seen, &a.id),
        [
            RemedyKind::Abandon,
            RemedyKind::Release,
            RemedyKind::Supersede
        ]
    );
    // Without all_owners an administrator reads their own Work, which is none.
    let own = read(
        &*store,
        &person(&admin, true),
        RecoveryQuery::default(),
        now + 1,
    );
    assert!(own.work.is_empty());

    for refused in [
        inspect(&*store, &person(&stranger, false), &all_owners(), now + 1),
        inspect(&*store, &person(&alice.user, false), &all_owners(), now + 1),
        inspect(&*store, &caller(&alice, "s-a"), &all_owners(), now + 1),
        inspect(
            &*store,
            &person(&admin, true),
            &RecoveryQuery {
                work_id: Some(a.id.clone()),
                all_owners: true,
                ..RecoveryQuery::default()
            },
            now + 1,
        ),
    ] {
        match refused {
            Err(HubError::Invalid(message) | HubError::Transition(_, message)) => assert!(
                message.contains("Hub administrator") || message.contains("work_id"),
                "{message}"
            ),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    let mine = read(
        &*store,
        &caller(&alice, "s-a"),
        RecoveryQuery::default(),
        now + 1,
    );
    assert_eq!(mine.work.len(), 1);
    assert_eq!(mine.work[0].work_id, a.id);
    assert_eq!(mine.work[0].standing, Standing::Lead);
    let theirs = read(
        &*store,
        &person(&alice.user, false),
        RecoveryQuery::default(),
        now + 1,
    );
    assert_eq!(theirs.work.len(), 1);
}

/// A Work left alone for a long time gets findings, but none proposes `complete`, and the
/// remedies it lists are the ones it had without them.
fn inventory_never_proposes_complete_from_age(db: &Db) {
    let store = db.open();
    let (alice, bob) = (agent(&*store, 1), agent(&*store, 2));
    let admin = user(&*store, 8);
    let now = unix_now();
    let work = store
        .work_start(&alice.token, &start("a", "s-a", "src/a/**"), now)
        .unwrap()
        .item;
    let later = now + 2 * 86_400;

    let mine = read(
        &*store,
        &caller(&alice, "s-new"),
        RecoveryQuery::default(),
        later,
    );
    let kinds = finding_kinds(&mine, &work.id);
    assert!(kinds.contains(&FindingKind::AbandonedSession), "{kinds:?}");
    let entry = &mine.work[0];
    let abandoned = entry
        .findings
        .iter()
        .find(|finding| finding.kind == FindingKind::AbandonedSession)
        .unwrap();
    assert_eq!(abandoned.proposed, Some(RemedyKind::Resume));
    // Other standing is told, never proposed, a takeover of a stale claim.
    let theirs = read(
        &*store,
        &caller(&bob, "s-b"),
        RecoveryQuery {
            work_id: Some(work.id.clone()),
            ..RecoveryQuery::default()
        },
        later,
    );
    assert!(
        theirs.work[0]
            .findings
            .iter()
            .all(|finding| finding.proposed.is_none())
    );
    let everyone = inspect(&*store, &person(&admin, true), &all_owners(), later).unwrap();
    for recovery in [&mine, &theirs, &everyone] {
        for work in &recovery.work {
            assert!(
                work.findings
                    .iter()
                    .all(|finding| finding.proposed != Some(RemedyKind::Complete)),
                "{:?}",
                work.findings
            );
        }
    }
    // The remedies are the same with or without the inventory's findings: complete stays refused
    // to the admin and is never added.
    assert_eq!(
        permitted(&everyone, &work.id),
        [
            RemedyKind::Abandon,
            RemedyKind::Release,
            RemedyKind::Supersede
        ]
    );
}

/// Reading an inventory with findings writes nothing.
fn read_only_inventory_changes_nothing(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let admin = user(&*store, 8);
    let now = unix_now();
    let work = store
        .work_start(&alice.token, &start("a", "s-a", "src/a/**"), now)
        .unwrap()
        .item;
    let later = now + LEASE_SECONDS + 1;
    tick(&*store, now, later);
    let state = || {
        (
            db.scalar("SELECT COUNT(*) FROM hub_events"),
            db.scalar(&format!(
                "SELECT updated_seq FROM hub_work_items WHERE id = '{}'",
                work.id
            )),
            db.scalar("SELECT COUNT(*) FROM hub_work_participants"),
        )
    };
    let before = state();
    let page = inspect(&*store, &person(&admin, true), &all_owners(), later).unwrap();
    assert!(!page.work[0].findings.is_empty());
    let mine = read(
        &*store,
        &caller(&alice, "s-new"),
        RecoveryQuery::default(),
        later,
    );
    assert!(!mine.work[0].findings.is_empty());
    assert_eq!(state(), before);
    assert_eq!(
        current(&*store, &alice, &work.id, later).updated_seq,
        work.updated_seq
    );
}

/// A full participant list is reported, the prune the inventory proposes previews and applies
/// as returned, and a new session can then take the Work over.
fn the_inventory_proposes_a_prune_that_frees_a_full_list(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let now = unix_now();
    let work = store
        .work_start(&alice.token, &start("a", "s-lead", "src/a/**"), now)
        .unwrap()
        .item;
    join_many(&*store, &alice, &work.id, 99, now + 1);
    let later = now + LEASE_SECONDS + 1;
    tick(&*store, now, later);
    let me = caller(&alice, "s-new");
    let page = one(&*store, &me, &work.id, later);
    let cap = page.work[0]
        .findings
        .iter()
        .find(|finding| finding.kind == FindingKind::ParticipantCap)
        .expect("a full list is reported");
    assert_eq!(cap.proposed, Some(RemedyKind::PruneParticipants));
    assert!(cap.complete);
    assert!(
        cap.evidence.contains("100 participants"),
        "{}",
        cap.evidence
    );
    assert!(permitted(&page, &work.id).contains(&RemedyKind::PruneParticipants));

    let previewed = preview(
        &*store,
        &me,
        &RemedyPreviewRequest {
            work_id: work.id.clone(),
            remedy: RemedyKind::PruneParticipants,
            session: Some("s-new".into()),
            scope: None,
            superseded_by: None,
        },
        later + 1,
    )
    .unwrap();
    assert!(previewed.permitted, "{:?}", previewed.refusal);
    assert_eq!(previewed.effects.fenced.len(), 1);
    assert_eq!(
        previewed.effects.reservation,
        previewed.operational.reservation.status
    );
    let json = serde_json::to_string(&previewed.effects).unwrap();
    assert!(
        !json.contains(&alice.token) && !json.contains("h-0"),
        "{json}"
    );
    let apply = previewed.apply.clone().unwrap();
    assert_eq!(apply.tool.as_deref(), Some("agentscm_work_transition"));
    assert_eq!(apply.arguments["transition"], "prune_participants");
    assert_eq!(apply.arguments["participants"].as_array().unwrap().len(), 1);
    // The call carries a digest, never a native session id.
    assert!(
        !apply.arguments.to_string().contains("h-"),
        "{}",
        apply.arguments
    );

    let mut request: WorkTransitionRequest = serde_json::from_value(serde_json::json!({
        "work_id": apply.arguments["work_id"],
        "operation_id": "prune-from-preview",
        "generation": apply.arguments["generation"],
        "expected_updated_seq": apply.arguments["expected_updated_seq"],
        "session": apply.arguments["session"],
        "transition": apply.arguments["transition"],
        "reason": "synthetic participant repair",
        "participants": apply.arguments["participants"],
    }))
    .unwrap();
    let pruned = store
        .work_transition(&as_agent(&alice), &request, later + 2)
        .unwrap();
    assert_eq!(pruned.item.participants.len(), 99);
    // The same call again replays.
    request.operation_id = "prune-from-preview".into();
    assert!(
        store
            .work_transition(&as_agent(&alice), &request, later + 3)
            .unwrap()
            .receipt
            .unwrap()
            .replayed
    );
    // With room left, the finding and the prune are gone.
    let after = one(&*store, &me, &work.id, later + 4);
    assert!(!finding_kinds(&after, &work.id).contains(&FindingKind::ParticipantCap));
    assert!(!permitted(&after, &work.id).contains(&RemedyKind::PruneParticipants));
    let resumed = takeover(&*store, &alice, &pruned.item, "s-new", later + 5).unwrap();
    assert!(resumed.took_over);
}

/// A Work whose participant list is not full lists no prune option, even for its owner, and a
/// direct preview of one refuses it as not needed.
fn a_healthy_work_lists_no_prune_option(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let now = unix_now();
    let work = store
        .work_start(&alice.token, &start("a", "s-lead", "src/a/**"), now)
        .unwrap()
        .item;
    let later = now + LEASE_SECONDS + 1;
    tick(&*store, now, later);
    let me = caller(&alice, "s-new");
    let page = one(&*store, &me, &work.id, later);
    assert!(
        page.work[0]
            .remedies
            .iter()
            .all(|remedy| remedy.remedy != RemedyKind::PruneParticipants)
    );
    let refused = preview(
        &*store,
        &me,
        &RemedyPreviewRequest {
            work_id: work.id.clone(),
            remedy: RemedyKind::PruneParticipants,
            session: Some("s-new".into()),
            scope: None,
            superseded_by: None,
        },
        later + 1,
    )
    .unwrap();
    assert!(!refused.permitted);
    assert_eq!(
        refused.refusal.as_ref().unwrap().code,
        RefusalCode::WrongState
    );
}

/// Another owner's agent can read a Work but is offered no transition and no prune on it.
fn other_owners_items_are_refused_not_taken(db: &Db) {
    let store = db.open();
    let (alice, bob) = (agent(&*store, 1), agent(&*store, 2));
    let now = unix_now();
    let work = store
        .work_start(&alice.token, &start("a", "s-lead", "src/a/**"), now)
        .unwrap()
        .item;
    join_many(&*store, &alice, &work.id, 99, now + 1);
    let later = now + LEASE_SECONDS + 1;
    tick(&*store, now, later);
    let theirs = read(
        &*store,
        &caller(&bob, "s-b"),
        RecoveryQuery {
            work_id: Some(work.id.clone()),
            ..RecoveryQuery::default()
        },
        later,
    );
    let entry = &theirs.work[0];
    assert_eq!(entry.standing, Standing::Other);
    assert!(
        entry
            .remedies
            .iter()
            .all(|remedy| !remedy.permitted || remedy.remedy == RemedyKind::Resume)
    );
    // Prune is not offered at all to a caller without standing, and a direct preview refuses it.
    assert!(
        entry
            .remedies
            .iter()
            .all(|remedy| remedy.remedy != RemedyKind::PruneParticipants)
    );
    let refused = preview(
        &*store,
        &caller(&bob, "s-b"),
        &RemedyPreviewRequest {
            work_id: work.id.clone(),
            remedy: RemedyKind::PruneParticipants,
            session: Some("s-b".into()),
            scope: None,
            superseded_by: None,
        },
        later + 1,
    )
    .unwrap();
    assert!(!refused.permitted);
    assert_eq!(
        refused.refusal.as_ref().unwrap().code,
        RefusalCode::NotAuthorized
    );
    assert!(
        entry
            .findings
            .iter()
            .all(|finding| finding.proposed.is_none())
    );
}

/// One Work of the owner whose participant list is full, read after its lead went quiet.
fn crowded(store: &dyn Store, alice: &Agent) -> (String, i64) {
    let now = unix_now();
    let work = store
        .work_start(&alice.token, &start("a", "s-lead", "src/a/**"), now)
        .unwrap()
        .item;
    join_many(store, alice, &work.id, 99, now + 1);
    let later = now + LEASE_SECONDS + 1;
    tick(store, now, later);
    (work.id, later)
}

fn repair_batch(plan: &agentscm::hub::work_recovery::RepairPlanV1) -> WorkTransitionBatch {
    WorkTransitionBatch {
        session: Some("s-sweeper".into()),
        items: plan.planned.iter().map(|p| p.item.clone()).collect(),
    }
}

/// A client that lost the reply sends the same plan again: every item replays, nothing is written
/// twice, and a fresh inventory no longer proposes the repair.
fn interrupted_repair_replays_applied_items(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let (id, later) = crowded(&*store, &alice);
    let me = caller(&alice, "s-sweeper");
    let inventory = || read(&*store, &me, RecoveryQuery::default(), later + 1);
    let plan = repair_plan(&inventory());
    // The lapsed hold's facts are incomplete without hook coverage, so only the prune is planned.
    assert_eq!(plan.planned.len(), 1, "{plan:?}");
    assert_eq!(plan.planned[0].remedy, RemedyKind::PruneParticipants);
    assert_eq!(plan.planned[0].work_id, id);
    assert_eq!(plan.planned[0].item.participants.len(), 1);
    assert_eq!(
        plan.planned[0].item.operation_id,
        format!(
            "repair:{id}:{}:{}:prune_participants",
            plan.planned[0].item.generation, plan.planned[0].item.expected_updated_seq
        )
    );
    let actor = WorkTransitionActor::Agent {
        token: &alice.token,
    };
    let batch = repair_batch(&plan);
    let first = apply_batch(&*store, &actor, &batch, later + 2).unwrap();
    assert!(
        first
            .items
            .iter()
            .all(|i| i.outcome == BatchOutcome::Applied),
        "{first:?}"
    );
    let events = || db.scalar("SELECT COUNT(*) FROM hub_events");
    let before = events();
    let again = apply_batch(&*store, &actor, &batch, later + 3).unwrap();
    assert!(
        again
            .items
            .iter()
            .all(|i| i.outcome == BatchOutcome::Replayed),
        "{again:?}"
    );
    assert_eq!(events(), before, "a replay writes no second audit event");
    let after = repair_plan(&inventory());
    assert!(
        after.planned.is_empty(),
        "an applied repair is not proposed again: {after:?}"
    );
}

/// Once compaction has removed the receipts, the same plan is refused, never applied
/// a second time.
fn retention_gap_retry_refuses_not_replays(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let (_, later) = crowded(&*store, &alice);
    let me = caller(&alice, "s-sweeper");
    let plan = repair_plan(&read(&*store, &me, RecoveryQuery::default(), later + 1));
    assert_eq!(plan.planned.len(), 1);
    let actor = WorkTransitionActor::Agent {
        token: &alice.token,
    };
    let batch = repair_batch(&plan);
    let first = apply_batch(&*store, &actor, &batch, later + 2).unwrap();
    assert!(
        first
            .items
            .iter()
            .all(|i| i.outcome == BatchOutcome::Applied),
        "{first:?}"
    );
    let scope = WorkRepositoryScope {
        provider: "github".into(),
        host: "github.com".into(),
        repository: REPO.into(),
        repository_id: Some(REPOSITORY_ID),
    };
    let compact_at = later + 10 * 86_400;
    let pass = store
        .work_compact(&scope, later + 86_400, true, compact_at)
        .unwrap();
    assert!(pass.applied);
    // A new token of the same owner, valid at the retry: the retry is judged on the fences.
    let (fresh_token, _, _) = mint_bound_agent_token(
        &*store,
        &alice.user.id,
        "agent-retry",
        REPO,
        REPOSITORY_ID,
        30 * 86_400,
        false,
    )
    .unwrap();
    let fresh = WorkTransitionActor::Agent {
        token: &fresh_token,
    };
    let events = db.scalar("SELECT COUNT(*) FROM hub_events");
    let retry = apply_batch(&*store, &fresh, &batch, compact_at + 1).unwrap();
    for item in &retry.items {
        assert_eq!(item.outcome, BatchOutcome::Refused, "{item:?}");
        assert_eq!(item.code.as_deref(), Some("work_changed"), "{item:?}");
    }
    assert_eq!(retry.applied, 0);
    assert_eq!(db.scalar("SELECT COUNT(*) FROM hub_events"), events);
}

/// An expected seq that is still a recorded event of the Work, with only joins after it, is
/// refused once it lies below the repository's event floor.
fn a_recorded_seq_below_the_event_floor_is_refused(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let now = unix_now();
    let work = store
        .work_start(&alice.token, &start("a", "s-a", "src/a/**"), now)
        .unwrap()
        .item;
    join(&*store, &bob, &work.id, "s-b", WorkRole::Helper, now + 1);
    // A synthetic snapshot: the floor sits above the recorded start event.
    let floor = work.updated_seq + 1;
    db.sql("DELETE FROM hub_work_retention");
    db.sql(&format!(
        "INSERT INTO hub_work_retention (provider, host, repository, repository_id, event_floor_seq, snapshot_floor_seq, updated_at) \
         VALUES ('github', 'github.com', '{REPO}', {REPOSITORY_ID}, {floor}, 0, {now})"
    ));
    let refused = abandon_with(
        &*store,
        &alice,
        &work,
        "abandon-1",
        work.updated_seq,
        now + 2,
    );
    assert_eq!(refused.outcome, BatchOutcome::Refused, "{refused:?}");
    assert_eq!(refused.code.as_deref(), Some("work_changed"));
    // At or above the floor the same shape passes.
    db.sql(&format!(
        "UPDATE hub_work_retention SET event_floor_seq = {}",
        work.updated_seq
    ));
    let applied = abandon_with(
        &*store,
        &alice,
        &work,
        "abandon-2",
        work.updated_seq,
        now + 3,
    );
    assert_eq!(applied.outcome, BatchOutcome::Applied, "{applied:?}");
}

/// Pruning finished Work changes neither who stated its outcome nor its recent outcome.
fn pruning_finished_work_keeps_its_outcome_and_provenance(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let now = unix_now();
    let work = store
        .work_start(&alice.token, &start("a", "s-a", "src/a/**"), now)
        .unwrap()
        .item;
    join(&*store, &bob, &work.id, "s-b", WorkRole::Helper, now + 1);
    let live = current(&*store, &alice, &work.id, now + 2);
    let complete = WorkTransitionRequest {
        transition: WorkTransitionKind::Complete,
        ..prune_request(&live, "complete-1", Some("s-a"), &[])
    };
    let done = store
        .work_transition(&as_agent(&alice), &complete, now + 3)
        .unwrap()
        .item;
    assert_eq!(done.state, WorkState::Finished);
    let overview = |at: i64| {
        let query = agentscm::hub::work::WorkOverviewQuery {
            recent_since: Some(now - 10),
            ..Default::default()
        };
        store
            .work_overview(&alice.token, &query, at)
            .unwrap()
            .recent
    };
    let provenance = |at: i64| {
        one(&*store, &caller(&alice, "s-a"), &work.id, at).work[0]
            .operational
            .outcome
            .provenance
    };
    let (before_recent, before) = (overview(now + 4), provenance(now + 4));
    assert_eq!(before_recent.len(), 1, "{before_recent:?}");
    assert_eq!(
        before,
        agentscm::hub::work_lifecycle::OutcomeProvenance::AgentReport
    );
    let pruned = store
        .work_transition(
            &as_agent(&alice),
            &prune_request(&done, "prune-1", Some("s-owner"), &[(&bob.token, "s-b")]),
            now + 5,
        )
        .unwrap();
    assert_eq!(pruned.item.participants.len(), 1);
    assert_eq!(provenance(now + 6), before);
    assert_eq!(overview(now + 6), before_recent);
}

/// A participant that rejoined after the plan was read is not removed: prune needs the exact
/// `expected_updated_seq`, with no allowance for joins.
fn a_prune_refuses_after_a_rejoin_since_the_plan(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let now = unix_now();
    let work = store
        .work_start(&alice.token, &start("a", "s-a", "src/a/**"), now)
        .unwrap()
        .item;
    join(&*store, &bob, &work.id, "s-b", WorkRole::Helper, now + 1);
    let planned = current(&*store, &alice, &work.id, now + 2);
    join(&*store, &bob, &work.id, "s-b", WorkRole::Reviewer, now + 3);
    assert_invalid(
        store.work_transition(
            &as_agent(&alice),
            &prune_request(&planned, "prune-1", Some("s-owner"), &[(&bob.token, "s-b")]),
            now + 4,
        ),
        "work changed",
    );
    assert_eq!(
        current(&*store, &alice, &work.id, now + 5)
            .participants
            .len(),
        2
    );
}

/// The lead session acts under a renewed token at `at`, which writes a `work_lead_credential`
/// event and moves the Work's `updated_seq`.
fn carry_lead_credential(
    store: &dyn Store,
    alice: &Agent,
    id: &str,
    session: &str,
    at: i64,
) -> Agent {
    let renewed = token(store, &alice.user, 11, false);
    let item = store.work_get(&renewed.token, id, at).unwrap().unwrap();
    let carry = WorkCheckpoint {
        work_id: id.into(),
        operation_id: "carry-credential".into(),
        generation: item.generation,
        session: session.into(),
        expected_updated_seq: Some(item.updated_seq),
        kind: CheckpointKind::Progress,
        summary: "same session, renewed token".into(),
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
    };
    let carried = store.work_checkpoint(&renewed.token, &carry, at).unwrap();
    assert_eq!(carried.item.lead_token, renewed.token);
    assert!(carried.item.updated_seq > item.updated_seq);
    assert!(store.revoke_agent_token(&alice.token).unwrap());
    renewed
}

/// A lead-credential carry after the plan was read moves the Work, so the stale plan is
/// refused with nothing written, and a fresh inventory plans again at the new seq.
fn a_lead_credential_carried_mid_repair_refuses_the_stale_plan(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let (id, later) = crowded(&*store, &alice);
    let me = caller(&alice, "s-sweeper");
    let stale = repair_plan(&read(&*store, &me, RecoveryQuery::default(), later + 1));
    assert_eq!(stale.planned.len(), 1, "{stale:?}");
    assert_eq!(stale.planned[0].remedy, RemedyKind::PruneParticipants);
    let renewed = carry_lead_credential(&*store, &alice, &id, "s-lead", later + 2);
    let participants = current(&*store, &renewed, &id, later + 3)
        .participants
        .len();
    let events = db.scalar("SELECT COUNT(*) FROM hub_events");
    let refused = apply_batch(
        &*store,
        &as_agent(&renewed),
        &repair_batch(&stale),
        later + 4,
    )
    .unwrap();
    assert_eq!(refused.applied, 0, "{refused:?}");
    for item in &refused.items {
        assert_eq!(item.outcome, BatchOutcome::Refused, "{item:?}");
        assert_eq!(item.code.as_deref(), Some("work_changed"), "{item:?}");
    }
    assert_eq!(db.scalar("SELECT COUNT(*) FROM hub_events"), events);
    assert_eq!(
        current(&*store, &renewed, &id, later + 5)
            .participants
            .len(),
        participants
    );
    let me = caller(&renewed, "s-sweeper");
    let fresh = repair_plan(&read(&*store, &me, RecoveryQuery::default(), later + 6));
    assert_eq!(fresh.planned.len(), 1, "{fresh:?}");
    assert!(
        fresh.planned[0].item.expected_updated_seq > stale.planned[0].item.expected_updated_seq
    );
    let applied = apply_batch(
        &*store,
        &as_agent(&renewed),
        &repair_batch(&fresh),
        later + 7,
    )
    .unwrap();
    assert!(
        applied
            .items
            .iter()
            .all(|i| i.outcome == BatchOutcome::Applied),
        "{applied:?}"
    );
}

/// Joins after the plan are tolerated, but a carry among them is not a join and still refuses.
fn a_lead_credential_carry_among_joins_still_refuses(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let (id, later) = crowded(&*store, &alice);
    let me = caller(&alice, "s-sweeper");
    let stale = repair_plan(&read(&*store, &me, RecoveryQuery::default(), later + 1));
    assert_eq!(stale.planned.len(), 1, "{stale:?}");
    join(&*store, &alice, &id, "h-0", WorkRole::Reviewer, later + 2);
    let renewed = carry_lead_credential(&*store, &alice, &id, "s-lead", later + 3);
    let refused = apply_batch(
        &*store,
        &as_agent(&renewed),
        &repair_batch(&stale),
        later + 4,
    )
    .unwrap();
    assert_eq!(refused.applied, 0, "{refused:?}");
    assert_eq!(refused.items[0].outcome, BatchOutcome::Refused);
    assert_eq!(refused.items[0].code.as_deref(), Some("work_changed"));
}

/// Applies one transition as a batch from `session` and returns its item.
fn attempt(
    store: &dyn Store,
    actor: &WorkTransitionActor<'_>,
    session: Option<&str>,
    entry: BatchTransitionItem,
    now: i64,
) -> BatchItemV1 {
    let batch = WorkTransitionBatch {
        session: session.map(str::to_owned),
        items: vec![entry],
    };
    apply_batch(store, actor, &batch, now)
        .unwrap()
        .items
        .remove(0)
}

/// A refusal with this code whose retry advice mentions `advice`.
fn assert_refused(got: &BatchItemV1, code: &str, advice: &str) {
    assert_eq!(got.outcome, BatchOutcome::Refused, "{got:?}");
    assert_eq!(got.code.as_deref(), Some(code), "{got:?}");
    assert!(got.retry.contains(advice), "{got:?}");
}

fn one_work(store: &dyn Store, who: &Agent) -> WorkItem {
    store
        .work_start(&who.token, &start("a", "s-a", "src/a/**"), unix_now())
        .unwrap()
        .item
}

/// Each stale fence names itself and carries the values that make the same request apply.
fn a_stale_fence_refusal_carries_the_current_fences(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let work = one_work(&*store, &alice);
    let now = unix_now();
    for (operation, generation, seq, code, message) in [
        (
            "old-generation",
            work.generation + 1,
            work.updated_seq,
            "generation_changed",
            "current generation is",
        ),
        (
            "old-seq",
            work.generation,
            work.updated_seq + 1000,
            "work_changed",
            "current updated_seq is",
        ),
    ] {
        let entry = item(
            &work.id,
            operation,
            generation,
            seq,
            WorkTransitionKind::Release,
        );
        let got = attempt(&*store, &as_agent(&alice), Some("s-a"), entry, now);
        assert_refused(&got, code, "current.generation");
        assert!(got.message.as_deref().unwrap().contains(message), "{got:?}");
        let current = got.current.unwrap();
        assert_eq!(
            (current.generation, current.updated_seq),
            (work.generation, work.updated_seq)
        );
    }
    let entry = item(
        &work.id,
        "fresh",
        work.generation,
        work.updated_seq + 1000,
        WorkTransitionKind::Release,
    );
    let got = attempt(&*store, &as_agent(&alice), Some("s-a"), entry, now);
    let current = got.current.unwrap();
    let entry = item(
        &work.id,
        "retry",
        current.generation,
        current.updated_seq,
        WorkTransitionKind::Release,
    );
    let applied = attempt(&*store, &as_agent(&alice), Some("s-a"), entry, now);
    assert_eq!(applied.outcome, BatchOutcome::Applied, "{applied:?}");
}

/// Another owner and an administrator are told who may act, and no session or token.
fn a_permission_refusal_names_who_may_act(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let bob = agent(&*store, 2);
    let work = one_work(&*store, &alice);
    let now = unix_now();
    let entry = |operation: &str| {
        item(
            &work.id,
            operation,
            work.generation,
            work.updated_seq,
            WorkTransitionKind::Complete,
        )
    };
    let got = attempt(&*store, &as_agent(&bob), Some("s-b"), entry("bob"), now);
    assert_refused(&got, "unauthorized", "current.may_act");
    let may_act = got.current.clone().unwrap().may_act;
    assert_eq!(may_act.owner, alice.user.login);
    assert_eq!(may_act.roles, [WorkActorKind::Lead, WorkActorKind::Owner]);
    let wire = serde_json::to_string(&got).unwrap();
    assert!(
        !wire.contains("s-a") && !wire.contains(&alice.token),
        "{wire}"
    );

    let admin = WorkTransitionActor::Person {
        user: &bob.user,
        repository: REPO,
        repository_id: REPOSITORY_ID,
        is_admin: true,
    };
    let got = attempt(&*store, &admin, None, entry("admin"), now);
    assert_refused(&got, "not_authorized", "current.may_act");

    let got = attempt(&*store, &as_agent(&alice), Some("s-a"), entry("owner"), now);
    assert_eq!(got.outcome, BatchOutcome::Applied, "{got:?}");
}

/// A finished Work lists what still applies, and that transition applies.
fn a_wrong_state_refusal_lists_the_allowed_transitions(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let work = one_work(&*store, &alice);
    finish(&*store, &alice, &work, "s-a", unix_now());
    let done = current(&*store, &alice, &work.id, unix_now());
    let entry =
        |operation: &str, kind| item(&work.id, operation, done.generation, done.updated_seq, kind);
    let got = attempt(
        &*store,
        &as_agent(&alice),
        Some("s-a"),
        entry("again", WorkTransitionKind::Abandon),
        unix_now(),
    );
    assert_refused(&got, "wrong_state", "current.allowed_transitions");
    let allowed = got.current.unwrap().allowed_transitions;
    assert_eq!(allowed, [WorkTransitionKind::Reopen]);
    // The owner signed in as a person cannot reopen, but is told their agent can.
    let got = attempt(
        &*store,
        &WorkTransitionActor::Person {
            user: &alice.user,
            repository: REPO,
            repository_id: REPOSITORY_ID,
            is_admin: false,
        },
        None,
        entry("person", allowed[0]),
        unix_now(),
    );
    assert_refused(&got, "not_authorized", "current.may_act");
    let roles = got.current.unwrap().may_act.roles;
    assert_eq!(roles, [WorkActorKind::Lead, WorkActorKind::Owner]);
    let got = attempt(
        &*store,
        &as_agent(&alice),
        Some("s-a"),
        entry("reopen", allowed[0]),
        unix_now(),
    );
    assert_eq!(got.outcome, BatchOutcome::Applied, "{got:?}");
}

/// An agent that names no session, or an ended one, is told to name its live session; naming
/// it applies.
fn a_session_refusal_says_which_session_to_name(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1);
    let now = unix_now();
    let view = store
        .lifecycle_register(
            &alice.token,
            &LifecycleRegister {
                session: "s-a".into(),
                start_nonce: "nonce".into(),
                operation_id: "register".into(),
                observed_at: now,
                expected_incarnation: None,
                qualified: true,
            },
            now,
        )
        .unwrap();
    let work = one_work(&*store, &alice);
    store
        .lifecycle_end(
            &alice.token,
            &LifecycleEnd {
                session: "s-a".into(),
                incarnation: view.incarnation,
                operation_id: "end".into(),
                observed_at: now,
                reason: EndReason::ExplicitEnd,
                work: store.lifecycle_fences(&alice.token, "s-a", now).unwrap(),
            },
            now,
        )
        .unwrap();
    let work = current(&*store, &alice, &work.id, now);
    let entry = |operation: &str| {
        item(
            &work.id,
            operation,
            work.generation,
            work.updated_seq,
            WorkTransitionKind::Complete,
        )
    };
    let got = attempt(&*store, &as_agent(&alice), None, entry("none"), now);
    assert_refused(&got, "session_required", "current agent session ID");
    let got = attempt(&*store, &as_agent(&alice), Some("s-a"), entry("ended"), now);
    assert_refused(&got, "invalid_session", "current live session");
    assert!(got.current.is_some(), "{got:?}");
    let got = attempt(
        &*store,
        &as_agent(&alice),
        Some("s-resumed"),
        entry("live"),
        now,
    );
    assert_eq!(got.outcome, BatchOutcome::Applied, "{got:?}");
}

conformance!(
    a_stale_fence_refusal_carries_the_current_fences,
    a_permission_refusal_names_who_may_act,
    a_wrong_state_refusal_lists_the_allowed_transitions,
    a_session_refusal_says_which_session_to_name,
    an_owner_retires_an_obsolete_hold_and_keeps_its_follow_up,
    the_owner_resumes_expired_work_after_a_session_restart,
    another_owners_live_conflict_is_identified_not_taken,
    read_only_callers_cannot_escalate,
    a_partly_applied_batch_explains_each_item_and_retries_safely,
    the_owners_unfinished_work_pages_in_order,
    a_scoped_handover_frees_only_what_it_drops,
    ending_work_names_the_requests_and_dependents_it_reaches,
    people_use_the_same_service,
    a_helper_moving_updated_seq_cannot_starve_owner_cleanup,
    a_non_join_change_after_the_observed_seq_still_refuses,
    an_unrecorded_expected_seq_is_not_accepted_over_joins,
    a_full_participant_list_is_repairable_and_resumable,
    legacy_over_share_work_repairs,
    only_the_owner_or_an_admin_prunes_and_nothing_is_partly_pruned,
    an_admin_inventories_every_owner_and_owners_see_their_own,
    inventory_never_proposes_complete_from_age,
    read_only_inventory_changes_nothing,
    the_inventory_proposes_a_prune_that_frees_a_full_list,
    a_healthy_work_lists_no_prune_option,
    other_owners_items_are_refused_not_taken,
    interrupted_repair_replays_applied_items,
    retention_gap_retry_refuses_not_replays,
    a_recorded_seq_below_the_event_floor_is_refused,
    pruning_finished_work_keeps_its_outcome_and_provenance,
    a_prune_refuses_after_a_rejoin_since_the_plan,
    a_lead_credential_carried_mid_repair_refuses_the_stale_plan,
    a_lead_credential_carry_among_joins_still_refuses,
);
