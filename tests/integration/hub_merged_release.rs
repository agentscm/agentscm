//! Opt-in release of the hold of Work whose merged pull request closed its source issue as
//! completed. Store cases run against SQLite always and PostgreSQL when
//! AGENTSCM_TEST_DATABASE_URL is set; the setting route runs against SQLite.
use crate::hub_pg::PgSchema;

use std::collections::BTreeSet;
use std::sync::Arc;

use agentscm::backend::LocalBackend;
use agentscm::hub::catchup::{
    CatchupCoverageState, CatchupMergeSource, CatchupRepositoryScope, CatchupSourceStatus,
    NewCatchupMerge,
};
use agentscm::hub::connection::{ConnectedRepository, NewConnection};
use agentscm::hub::hook::{BRANCH_HEADER, HOOK_MODE_HEADER};
use agentscm::hub::login::{Login, LoginConfig};
use agentscm::hub::merged_holds::{
    CloseReason, IssueClosure, IssueState, OBSERVATION_KIND, QUIET_WEEK_SECONDS, UNSETTLED_SECONDS,
    complete_merged, merged_release_enabled, observation_key, release_settled, repository_facts,
    set_merged_release, settle_refused_release,
};
use agentscm::hub::onboarding::Observations;
use agentscm::hub::planned_issues::IssueIdentity;
use agentscm::hub::session::{SESSION_TTL_SECONDS, SessionCall};
use agentscm::hub::store::{
    self, ForgeIdentity, MAX_AGENT_TOKEN_TTL_SECONDS, Store, agent_token_digest,
    mint_bound_agent_token, new_connection_id, unix_now,
};
use agentscm::hub::work::{
    CHECKOUT_HEADER, ClaimStatus, WorkCheckpoint, WorkItem, WorkStart, WorkState,
};
use agentscm::hub::work_http::actionable_status::{self, StatusState, StatusWork};
use agentscm::hub::work_issues::WorkIssueLinkUpdate;
use agentscm::hub::work_lifecycle::{OutcomeProvenance, OutcomeValue, ReservationStatus};
use agentscm::hub::work_links::{WorkPrLinkTarget, WorkPrLinkUpdate};
use agentscm::hub::work_reconciliation::{
    DeclaredPrLink, WorkDeclarations, WorkDeclarationsUpdate,
};
use agentscm::hub::work_transition::{
    OperationalSelect, WorkLifecycleReader, WorkTransitionActor, WorkTransitionKind,
    WorkTransitionRequest,
};
use agentscm::hub::{HubState, router};
use serde_json::{Value, json};
use tempfile::TempDir;

const REPO: &str = "acme/widgets";
const REPO_ID: i64 = 101;
const SESSION: &str = "lead-session";
const PULL: u64 = 41;

struct Db {
    store: Arc<dyn Store>,
    _pg: Option<PgSchema>,
    dir: Option<TempDir>,
}

impl Db {
    fn sqlite() -> Self {
        let dir = TempDir::new().unwrap();
        let url = format!("sqlite://{}", dir.path().join("hub.sqlite").display());
        Self {
            store: store::open(&url).unwrap(),
            _pg: None,
            dir: Some(dir),
        }
    }

    fn postgres() -> Option<Self> {
        let pg = PgSchema::create()?;
        Some(Self {
            store: store::open(&pg.url).unwrap(),
            _pg: Some(pg),
            dir: None,
        })
    }
}

fn scope() -> CatchupRepositoryScope {
    scope_on("github", "github.com")
}

fn scope_on(provider: &str, host: &str) -> CatchupRepositoryScope {
    CatchupRepositoryScope {
        provider: provider.into(),
        host: host.into(),
        repository: REPO.into(),
        repository_id: Some(REPO_ID),
    }
}

struct World {
    repo: ConnectedRepository,
    token: String,
    secret: String,
    owner: String,
    work: String,
}

fn closure(state: IssueState, reason: CloseReason, closer: Option<u64>) -> IssueClosure {
    IssueClosure {
        state,
        reason,
        closer_pull: closer,
        closer_repository_id: closer.map(|_| REPO_ID),
        closed_at: None,
    }
}

fn completed_by(pull: u64) -> IssueClosure {
    closure(IssueState::Closed, CloseReason::Completed, Some(pull))
}

/// A connected repository and a held Work on a branch whose pull request 41 merged, linked to
/// issue 7. `stored` is the closure observation of issue 7, if any.
fn world(db: &Db, stored: Option<IssueClosure>) -> World {
    world_on(db, "github", "github.com", stored)
}

/// `world` on the forge `provider` at `host`.
fn world_on(db: &Db, provider: &str, host: &str, stored: Option<IssueClosure>) -> World {
    let store = &*db.store;
    let connection = store
        .insert_connection(
            &NewConnection {
                id: new_connection_id().unwrap(),
                provider: provider.into(),
                host: host.into(),
                kind: "pat".into(),
                app_id: None,
                app_slug: None,
                acts_as: Some("robot".into()),
            },
            "usr_admin",
        )
        .unwrap();
    let repo = store
        .upsert_repository(&connection.id, host, REPO_ID, REPO, None, None)
        .unwrap();
    for source in [
        CatchupMergeSource::TrackedPublication,
        CatchupMergeSource::ForgePull,
    ] {
        store
            .record_catchup_source_status(
                &scope_on(provider, host),
                &CatchupSourceStatus {
                    source,
                    state: CatchupCoverageState::ObservedOnly,
                    checked_at: unix_now(),
                    unread_pages: 0,
                    deferred: 0,
                    window_from: None,
                },
            )
            .unwrap();
    }
    let user = store
        .upsert_user(
            &ForgeIdentity {
                provider: provider.into(),
                host: host.into(),
                user_id: 1,
            },
            "merger",
        )
        .unwrap();
    // Long enough for calls made weeks after the Work begins.
    let ttl = MAX_AGENT_TOKEN_TTL_SECONDS;
    let (_, secret, _) =
        mint_bound_agent_token(store, &user.id, "agent", REPO, REPO_ID, ttl, false).unwrap();
    let secret = secret.expose().to_owned();
    let token = store
        .authenticate(&agent_token_digest(&secret).unwrap(), unix_now())
        .unwrap()
        .unwrap()
        .token_id;
    let item = store
        .work_start(
            &token,
            &serde_json::from_value::<WorkStart>(json!({
                "request_key": "merged", "title": "Synthetic merged Work",
                "session": SESSION, "scope": ["src/merged.rs"], "branch": "feature/m"
            }))
            .unwrap(),
            unix_now(),
        )
        .unwrap()
        .item;
    store
        .work_issue_link_set(
            &token,
            &WorkIssueLinkUpdate {
                work_id: item.id.clone(),
                operation_id: "link-7".into(),
                generation: item.generation,
                session: SESSION.into(),
                expected_updated_seq: item.updated_seq,
                link: Some(IssueIdentity {
                    provider: provider.into(),
                    host: host.into(),
                    repository_id: REPO_ID,
                    number: 7,
                }),
            },
            unix_now(),
        )
        .unwrap();
    let at = unix_now() + 5;
    store
        .record_catchup_merge(
            &scope_on(provider, host),
            &NewCatchupMerge {
                source: CatchupMergeSource::ForgePull,
                source_id: "forge-pr-41".into(),
                occurred_at: Some(at),
                title: None,
                branch: "feature/m".into(),
                base: "main".into(),
                head_commit: "b".repeat(40),
                merge_commit: format!("{PULL:040x}"),
                pull_number: i64::try_from(PULL).unwrap(),
                paths: vec!["src/merged.rs".into()],
                paths_complete: true,
                same_repository_head: true,
            },
            at + 1,
        )
        .unwrap();
    if let Some(stored) = stored {
        store
            .observe(
                &repo.id,
                OBSERVATION_KIND,
                &observation_key(7),
                &serde_json::to_string(&stored).unwrap(),
                1_000,
            )
            .unwrap();
    }
    World {
        repo,
        token,
        secret,
        owner: user.id,
        work: item.id,
    }
}

fn held(db: &Db, w: &World) -> (bool, WorkItem) {
    let now = unix_now() + 10;
    let item = db.store.work_get(&w.token, &w.work, now).unwrap().unwrap();
    let owner = db.store.user_by_id(&w.owner).unwrap().unwrap();
    let reader = WorkLifecycleReader::Person {
        owner: &owner,
        repository: REPO,
        repository_id: REPO_ID,
    };
    let overview = db
        .store
        .work_operational(&reader, &OperationalSelect::One(&w.work), now)
        .unwrap();
    let operational = &overview.work[0];
    assert_eq!(operational.outcome.value, OutcomeValue::None);
    (
        operational.reservation.status == ReservationStatus::Held,
        item,
    )
}

fn release(db: &Db, w: &World) -> Vec<String> {
    release_settled(
        &*db.store,
        "github",
        &w.repo,
        &BTreeSet::from([7]),
        unix_now() + 10,
    )
    .unwrap()
}

fn an_issue_not_read_this_poll_is_not_released(db: &Db) {
    let w = world(db, Some(completed_by(41)));
    set_merged_release(&*db.store, "github.com", REPO_ID, true, &w.owner).unwrap();
    let none = BTreeSet::new();
    let other = BTreeSet::from([8]);
    for read in [&none, &other] {
        let now = unix_now() + 10;
        assert!(
            release_settled(&*db.store, "github", &w.repo, read, now)
                .unwrap()
                .is_empty()
        );
    }
    assert!(held(db, &w).0, "the hold stays");
    assert!(
        !db.store
            .merge_prompt_claimed(&w.work, "policy_release")
            .unwrap()
    );
    assert_eq!(release(db, &w), vec![w.work.clone()]);
}

fn off_by_default_keeps_the_hold(db: &Db) {
    let w = world(db, Some(completed_by(41)));
    assert!(!merged_release_enabled(&*db.store, "github.com", REPO_ID));
    assert!(release(db, &w).is_empty());
    assert!(held(db, &w).0);
}

fn on_releases_a_settled_hold_once_and_never_completes(db: &Db) {
    let w = world(db, Some(completed_by(41)));
    set_merged_release(&*db.store, "github.com", REPO_ID, true, &w.owner).unwrap();
    assert_eq!(release(db, &w), vec![w.work.clone()]);
    let (holds, item) = held(db, &w);
    assert!(!holds, "the hold is released");
    assert_ne!(
        format!("{:?}", item.state).to_lowercase(),
        "finished",
        "the Work stays unfinished"
    );
    let events: Vec<_> = db
        .store
        .events_after(0, 1000)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "work_transition" && e.subject == w.work)
        .map(|e| serde_json::from_str::<Value>(&e.data).unwrap())
        .collect();
    let last = events.last().unwrap();
    assert_eq!(last["transition"], "release");
    assert_eq!(last["outcome"], Value::Null);
    // The policy is the actor: not the owner as a person, so no login is attributed.
    assert_eq!(last["actor"]["via"], "policy", "{last}");
    assert_eq!(last["actor"]["kind"], "owner");
    assert_eq!(last["actor"]["login"], Value::Null);
    assert!(
        last["reason"]
            .as_str()
            .unwrap()
            .starts_with("Released by repository policy"),
        "{last}"
    );
    // A second poll finds nothing to release and records nothing more.
    let before = db.store.latest_event_seq().unwrap();
    assert!(release(db, &w).is_empty());
    assert_eq!(db.store.latest_event_seq().unwrap(), before);
    // Turning it off again changes no stored Work.
    set_merged_release(&*db.store, "github.com", REPO_ID, false, &w.owner).unwrap();
    assert!(!merged_release_enabled(&*db.store, "github.com", REPO_ID));
}

fn other_facts_keep_the_hold(db_with: impl Fn() -> Db) {
    let cases = [
        (
            "part of: the issue is open",
            Some(closure(IssueState::Open, CloseReason::Other, None)),
        ),
        (
            "closed as not planned",
            Some(closure(
                IssueState::Closed,
                CloseReason::NotPlanned,
                Some(41),
            )),
        ),
        ("closed by another pull request", Some(completed_by(42))),
        (
            "closed by no pull request",
            Some(closure(IssueState::Closed, CloseReason::Completed, None)),
        ),
        ("no closure observation", None),
    ];
    for (name, stored) in cases {
        let db = db_with();
        let w = world(&db, stored);
        set_merged_release(&*db.store, "github.com", REPO_ID, true, &w.owner).unwrap();
        assert!(release(&db, &w).is_empty(), "{name}");
        assert!(held(&db, &w).0, "{name}: the hold is kept");
    }
}

/// A refused release keeps the claim only when the hold is gone; a race that left the hold
/// gives the claim back so a later run releases.
fn a_refused_release_keeps_the_claim_only_when_the_hold_is_gone(db: &Db) {
    let w = world(db, Some(completed_by(41)));
    set_merged_release(&*db.store, "github.com", REPO_ID, true, &w.owner).unwrap();
    let owner = db.store.user_by_id(&w.owner).unwrap().unwrap();
    let reader = WorkLifecycleReader::Person {
        owner: &owner,
        repository: REPO,
        repository_id: REPO_ID,
    };
    let now = unix_now() + 10;
    // The hold is still there: the claim is given back and a later run releases.
    assert!(
        db.store
            .claim_merge_prompt(&w.work, "policy_release", now)
            .unwrap()
    );
    assert!(!settle_refused_release(&*db.store, &reader, &w.work, now));
    assert!(
        !db.store
            .merge_prompt_claimed(&w.work, "policy_release")
            .unwrap()
    );
    assert_eq!(release(db, &w), vec![w.work.clone()]);
    // The hold is gone: the claim stays.
    assert!(
        db.store
            .merge_prompt_claimed(&w.work, "policy_release")
            .unwrap()
    );
    assert!(settle_refused_release(
        &*db.store,
        &reader,
        &w.work,
        now + 1
    ));
    assert!(
        db.store
            .merge_prompt_claimed(&w.work, "policy_release")
            .unwrap()
    );
}

/// The Work's lead takes it over again, so it holds once more.
fn resume(db: &Db, w: &World) {
    let now = unix_now() + 20;
    let item = db.store.work_get(&w.token, &w.work, now).unwrap().unwrap();
    db.store
        .work_start(
            &w.token,
            &serde_json::from_value::<WorkStart>(json!({
                "work_id": w.work, "title": "resume", "session": SESSION,
                "scope": ["src/merged.rs"], "takeover_generation": item.generation
            }))
            .unwrap(),
            now,
        )
        .unwrap();
    assert!(held(db, w).0, "the Work holds again");
}

fn merge_row(number: u64, branch: &str, same_repository: bool) -> NewCatchupMerge {
    let at = unix_now() + 5;
    NewCatchupMerge {
        source: CatchupMergeSource::ForgePull,
        source_id: format!("forge-pr-{number}"),
        occurred_at: Some(at),
        title: None,
        branch: branch.into(),
        base: "main".into(),
        head_commit: "b".repeat(40),
        merge_commit: format!("{number:040x}"),
        pull_number: i64::try_from(number).unwrap(),
        paths: vec!["src/x.rs".into()],
        paths_complete: true,
        same_repository_head: same_repository,
    }
}

fn a_resumed_work_is_not_released_again(db: &Db) {
    let w = world(db, Some(completed_by(41)));
    set_merged_release(&*db.store, "github.com", REPO_ID, true, &w.owner).unwrap();
    assert_eq!(release(db, &w), vec![w.work.clone()]);
    assert!(!held(db, &w).0);
    resume(db, &w);
    // The decision to resume stands: later polls leave the hold alone.
    assert!(release(db, &w).is_empty());
    assert!(release(db, &w).is_empty());
    assert!(held(db, &w).0, "the resumed hold is kept");
}

fn every_pull_request_must_be_merged(db: &Db) {
    let w = world(db, Some(completed_by(41)));
    set_merged_release(&*db.store, "github.com", REPO_ID, true, &w.owner).unwrap();
    // A second pull request the Work declares (v2) that is not merged.
    let item = db
        .store
        .work_get(&w.token, &w.work, unix_now())
        .unwrap()
        .unwrap();
    db.store
        .work_declarations_set(
            &w.token,
            &WorkDeclarationsUpdate {
                work_id: w.work.clone(),
                operation_id: "declare-77".into(),
                generation: item.generation,
                session: SESSION.into(),
                expected_updated_seq: item.updated_seq,
                declarations: WorkDeclarations {
                    links: vec![DeclaredPrLink {
                        id: "second".into(),
                        target: WorkPrLinkTarget {
                            repository_id: REPO_ID,
                            number: 77,
                            head_sha: "c".repeat(40),
                        },
                    }],
                    prerequisites: vec![],
                },
            },
            unix_now(),
        )
        .unwrap();
    assert!(release(db, &w).is_empty());
    assert!(held(db, &w).0, "a declared pull request is not merged");
    // Once it merges too, the Work is settled.
    db.store
        .record_catchup_merge(
            &scope(),
            &merge_row(77, "feature/second", true),
            unix_now() + 6,
        )
        .unwrap();
    assert_eq!(release(db, &w), vec![w.work.clone()]);
}

fn another_open_pull_request_on_the_branch_blocks_an_explicit_link(db: &Db) {
    let w = world(db, Some(completed_by(41)));
    set_merged_release(&*db.store, "github.com", REPO_ID, true, &w.owner).unwrap();
    let item = db
        .store
        .work_get(&w.token, &w.work, unix_now())
        .unwrap()
        .unwrap();
    db.store
        .work_pr_link_set(
            &w.token,
            &WorkPrLinkUpdate {
                work_id: w.work.clone(),
                operation_id: "link-41".into(),
                generation: item.generation,
                session: SESSION.into(),
                expected_updated_seq: item.updated_seq,
                link: Some(WorkPrLinkTarget {
                    repository_id: REPO_ID,
                    number: i64::try_from(PULL).unwrap(),
                    head_sha: "b".repeat(40),
                }),
            },
            unix_now(),
        )
        .unwrap();
    let observe = |state: &str, stamp: i64| {
        let data = json!({"number": 55, "state": state, "repository_id": REPO_ID,
            "head_repository_id": REPO_ID, "head_sha": "d".repeat(40),
            "head_ref": "feature/m"})
        .to_string();
        db.store
            .observe(&w.repo.id, "pull_request", "55", &data, stamp)
            .unwrap();
    };
    observe("open", 2_000);
    assert!(release(db, &w).is_empty());
    assert!(held(db, &w).0, "a second open pull request on the branch");
    observe("closed", 3_000);
    assert_eq!(release(db, &w), vec![w.work.clone()]);
}

fn a_limited_neighbour_does_not_block_a_clean_work(db: &Db) {
    let w = world(db, Some(completed_by(41)));
    set_merged_release(&*db.store, "github.com", REPO_ID, true, &w.owner).unwrap();
    // A second Work, on a branch whose merge history may be truncated: inference finds its one
    // merged pull request (60) but cannot rule out older ones.
    let other = db
        .store
        .work_start(
            &w.token,
            &serde_json::from_value::<WorkStart>(json!({
                "request_key": "limited", "title": "Limited Work", "session": "other-session",
                "scope": ["src/limited.rs"], "branch": "feature/n"
            }))
            .unwrap(),
            unix_now(),
        )
        .unwrap()
        .item;
    db.store
        .work_issue_link_set(
            &w.token,
            &WorkIssueLinkUpdate {
                work_id: other.id.clone(),
                operation_id: "link-8".into(),
                generation: other.generation,
                session: "other-session".into(),
                expected_updated_seq: other.updated_seq,
                link: Some(IssueIdentity {
                    provider: "github".into(),
                    host: "github.com".into(),
                    repository_id: REPO_ID,
                    number: 8,
                }),
            },
            unix_now(),
        )
        .unwrap();
    db.store
        .observe(
            &w.repo.id,
            OBSERVATION_KIND,
            &observation_key(8),
            &serde_json::to_string(&completed_by(60)).unwrap(),
            1_000,
        )
        .unwrap();
    for number in 100..119 {
        db.store
            .record_catchup_merge(
                &scope(),
                &merge_row(number, "feature/n", false),
                unix_now() + 6,
            )
            .unwrap();
    }
    db.store
        .record_catchup_merge(&scope(), &merge_row(60, "feature/n", true), unix_now() + 6)
        .unwrap();
    assert_eq!(release(db, &w), vec![w.work.clone()]);
    assert!(!held(db, &w).0, "the clean Work is released");
    let now = unix_now() + 10;
    let owner = db.store.user_by_id(&w.owner).unwrap().unwrap();
    let reader = WorkLifecycleReader::Person {
        owner: &owner,
        repository: REPO,
        repository_id: REPO_ID,
    };
    let limited = db
        .store
        .work_operational(&reader, &OperationalSelect::One(&other.id), now)
        .unwrap();
    assert!(
        limited.work[0].reservation.basis.is_some(),
        "the limited Work keeps its hold"
    );
}

fn complete(db: &Db, w: &World, at: i64) -> Vec<String> {
    complete_merged(&*db.store, "github", &w.repo, &BTreeSet::new(), at).unwrap()
}

/// `complete` after a poll that read issue 7.
fn complete_read(db: &Db, w: &World, at: i64) -> Vec<String> {
    complete_merged(&*db.store, "github", &w.repo, &BTreeSet::from([7]), at).unwrap()
}

/// Issue 7 closed with `reason` by a person (no closing pull request) at `at`.
fn closed_by_hand(reason: CloseReason, at: i64) -> IssueClosure {
    IssueClosure {
        closed_at: Some(at),
        ..closure(IssueState::Closed, reason, None)
    }
}

fn an_issue_closed_as_completed_completes_its_merged_work(db_with: impl Fn() -> Db) {
    // Well after the Work begins, even when a second boundary falls in between.
    let later = unix_now() + 60;
    let stays_open = [
        (
            "closed before the Work began",
            closed_by_hand(CloseReason::Completed, 1),
            true,
        ),
        (
            "closed as not planned",
            closed_by_hand(CloseReason::NotPlanned, later),
            true,
        ),
        (
            "not read this poll",
            closed_by_hand(CloseReason::Completed, later),
            false,
        ),
    ];
    for (name, stored, read) in stays_open {
        let db = db_with();
        let w = world(&db, Some(stored));
        let done = if read {
            complete_read(&db, &w, lapsed())
        } else {
            complete(&db, &w, lapsed())
        };
        assert!(done.is_empty(), "{name}");
        assert!(held(&db, &w).0, "{name}: the Work stays open");
    }

    let db = db_with();
    let w = world(&db, Some(closed_by_hand(CloseReason::Completed, later)));
    assert!(
        complete_read(&db, &w, unix_now() + 10).is_empty(),
        "a live hold is left to its lead"
    );
    let at = lapsed();
    assert_eq!(complete_read(&db, &w, at), vec![w.work.clone()]);
    let owner = db.store.user_by_id(&w.owner).unwrap().unwrap();
    let reader = WorkLifecycleReader::Person {
        owner: &owner,
        repository: REPO,
        repository_id: REPO_ID,
    };
    let overview = db
        .store
        .work_operational(&reader, &OperationalSelect::One(&w.work), at)
        .unwrap();
    assert_eq!(overview.work[0].outcome.value, OutcomeValue::Completed);
    assert_eq!(
        overview.work[0].outcome.provenance,
        OutcomeProvenance::HubObservedIssueClose
    );
    let last = db
        .store
        .events_after(0, 1000)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "work_transition" && e.subject == w.work)
        .map(|e| serde_json::from_str::<Value>(&e.data).unwrap())
        .next_back()
        .unwrap();
    assert!(
        last["reason"]
            .as_str()
            .unwrap()
            .starts_with("Completed by the Hub: issue #7 was closed as completed"),
        "{last}"
    );
    // Once ever: a Work its lead reopened stays open on a later poll.
    reopen(&db, &w, at);
    let later = at + agentscm::hub::work::CLAIM_STALE_SECONDS + 300;
    let before = db.store.latest_event_seq().unwrap();
    assert!(complete_read(&db, &w, later).is_empty());
    assert_eq!(db.store.latest_event_seq().unwrap(), before);

    // A pull request of the Work that has not merged keeps it open.
    let db = db_with();
    let w = world(
        &db,
        Some(closed_by_hand(CloseReason::Completed, unix_now() + 60)),
    );
    declare_77(&db, &w);
    assert!(complete_read(&db, &w, lapsed()).is_empty());
    assert!(held(&db, &w).0);

    // A close by a pull request stored by an earlier poll is not trusted: the issue may have
    // reopened since.
    let db = db_with();
    let w = world(
        &db,
        Some(IssueClosure {
            closed_at: Some(unix_now() + 60),
            ..completed_by(42)
        }),
    );
    assert!(complete(&db, &w, lapsed()).is_empty());
    assert_eq!(complete_read(&db, &w, lapsed()), vec![w.work.clone()]);
}

/// The lead's session calls at `at`, checking nothing in.
fn lead_calls(db: &Db, w: &World, at: i64) {
    db.store
        .session_activity(
            &w.token,
            &SessionCall {
                session: Some(SESSION.into()),
                via: "hook:claude".into(),
                task: None,
                paths: Vec::new(),
                deny: false,
                report: true,
            },
            at,
        )
        .unwrap();
}

fn freshness(db: &Db, w: &World, at: i64) -> ClaimStatus {
    let reader = WorkLifecycleReader::Token(&w.token);
    let read = db
        .store
        .work_operational(&reader, &OperationalSelect::One(&w.work), at)
        .unwrap();
    read.work[0].freshness
}

/// A moment after the lead's lease has lapsed.
fn lapsed() -> i64 {
    unix_now() + agentscm::hub::work::CLAIM_STALE_SECONDS + 300
}

fn the_hub_completes_merged_work_while_its_lead_is_live(db_with: impl Fn() -> Db) {
    // Work the merge does not settle stays with a lead who only calls, however long quiet.
    let open = db_with();
    let w = world(
        &open,
        Some(closure(IssueState::Open, CloseReason::Other, None)),
    );
    let quiet = unix_now() + UNSETTLED_SECONDS + 300;
    lead_calls(&open, &w, quiet);
    assert_eq!(freshness(&open, &w, quiet), ClaimStatus::Active);
    assert!(complete(&open, &w, quiet).is_empty(), "the issue is open");

    let first = db_with();
    let db = &first;
    let w = world(db, Some(completed_by(41)));
    // Past the check-in staleness, so only its calls keep the lead's claim live.
    let at = lapsed();
    lead_calls(db, &w, at);
    assert_eq!(freshness(db, &w, at), ClaimStatus::Active);
    assert_eq!(complete(db, &w, at), vec![w.work.clone()]);
    let owner = db.store.user_by_id(&w.owner).unwrap().unwrap();
    let reader = WorkLifecycleReader::Person {
        owner: &owner,
        repository: REPO,
        repository_id: REPO_ID,
    };
    let overview = db
        .store
        .work_operational(&reader, &OperationalSelect::One(&w.work), at)
        .unwrap();
    let operational = &overview.work[0];
    assert_eq!(operational.state, WorkState::Finished);
    assert_eq!(operational.outcome.value, OutcomeValue::Completed);
    assert_eq!(
        operational.outcome.provenance,
        OutcomeProvenance::HubObservedMerge
    );
    assert_eq!(operational.reservation.status, ReservationStatus::None);
    let last = db
        .store
        .events_after(0, 1000)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "work_transition" && e.subject == w.work)
        .map(|e| serde_json::from_str::<Value>(&e.data).unwrap())
        .next_back()
        .unwrap();
    assert_eq!(last["transition"], "complete");
    assert_eq!(last["outcome"], "completed");
    assert_eq!(last["actor"]["via"], "policy", "{last}");
    assert_eq!(last["actor"]["login"], Value::Null);
    assert!(
        last["reason"]
            .as_str()
            .unwrap()
            .starts_with("Completed by the Hub"),
        "{last}"
    );
    // A later poll finds nothing left and records nothing more.
    let before = db.store.latest_event_seq().unwrap();
    assert!(complete(db, &w, at + 60).is_empty());
    assert_eq!(db.store.latest_event_seq().unwrap(), before);
    // Its live lead reopens it, and the next poll leaves it open.
    reopen(db, &w, at + 60);
    lead_calls(db, &w, at + 60);
    assert!(complete(db, &w, at + 90).is_empty());
    assert!(held(db, &w).0, "the reopened Work stays open");
}

/// Its lead reopens the finished Work at `at`.
fn reopen(db: &Db, w: &World, at: i64) {
    let item = db.store.work_get(&w.token, &w.work, at).unwrap().unwrap();
    db.store
        .work_transition(
            &WorkTransitionActor::Agent { token: &w.token },
            &WorkTransitionRequest {
                work_id: w.work.clone(),
                operation_id: "reopen".into(),
                generation: item.generation,
                expected_updated_seq: item.updated_seq,
                session: Some(SESSION.into()),
                transition: WorkTransitionKind::Reopen,
                reason: "more to do".into(),
                superseded_by: None,
                participants: Vec::new(),
                paths: Vec::new(),
            },
            at,
        )
        .unwrap();
}

fn a_reopened_or_resumed_work_is_not_completed_again(db_with: impl Fn() -> Db) {
    let first = db_with();
    let db = &first;
    let w = world(db, Some(completed_by(41)));
    let at = lapsed();
    assert_eq!(complete(db, &w, at), vec![w.work.clone()]);
    // Its lead reopens it to do more, then goes quiet past its lease.
    reopen(db, &w, at);
    let later = at + agentscm::hub::work::CLAIM_STALE_SECONDS + 300;
    let before = db.store.latest_event_seq().unwrap();
    assert!(complete(db, &w, later).is_empty());
    assert_eq!(db.store.latest_event_seq().unwrap(), before);
    let item = db
        .store
        .work_get(&w.token, &w.work, later)
        .unwrap()
        .unwrap();
    assert_ne!(
        item.state,
        WorkState::Finished,
        "the reopened Work stays open"
    );

    // A Work the opted-in policy released and its lead resumed keeps its hold, too.
    let db = db_with();
    let w = world(&db, Some(completed_by(41)));
    set_merged_release(&*db.store, "github.com", REPO_ID, true, &w.owner).unwrap();
    assert_eq!(release(&db, &w), vec![w.work.clone()]);
    resume(&db, &w);
    assert!(complete(&db, &w, lapsed()).is_empty());
}

fn an_open_or_unsettled_issue_keeps_the_work_open(db_with: impl Fn() -> Db) {
    let cases = [
        (
            "part of: the issue is open",
            Some(closure(IssueState::Open, CloseReason::Other, None)),
        ),
        (
            "closed as not planned",
            Some(closure(
                IssueState::Closed,
                CloseReason::NotPlanned,
                Some(41),
            )),
        ),
        ("closed by another pull request", Some(completed_by(42))),
        ("no closure observation", None),
    ];
    for (name, stored) in cases {
        let db = db_with();
        let w = world(&db, stored);
        assert!(complete(&db, &w, lapsed()).is_empty(), "{name}");
        assert!(held(&db, &w).0, "{name}: the Work stays open");
    }
}

fn work_without_an_issue_completes_on_its_merge(db: &Db) {
    let w = world(db, None);
    unlink(db, &w);
    assert_eq!(complete(db, &w, lapsed()), vec![w.work.clone()]);
}

/// A GitLab merge request the Hub observed merge completes its Work as a GitHub pull request does.
fn a_gitlab_merge_completes_its_work(db: &Db) {
    let w = world_on(db, "gitlab", "gitlab.example.com", None);
    unlink(db, &w);
    assert_eq!(
        complete_merged(&*db.store, "gitlab", &w.repo, &BTreeSet::new(), lapsed()).unwrap(),
        vec![w.work.clone()]
    );
}

/// Removes the Work's issue link, so it has no source issue.
fn unlink(db: &Db, w: &World) {
    let item = db
        .store
        .work_get(&w.token, &w.work, unix_now())
        .unwrap()
        .unwrap();
    db.store
        .work_issue_link_set(
            &w.token,
            &WorkIssueLinkUpdate {
                work_id: w.work.clone(),
                operation_id: "unlink-7".into(),
                generation: item.generation,
                session: SESSION.into(),
                expected_updated_seq: item.updated_seq,
                link: None,
            },
            unix_now(),
        )
        .unwrap();
}

/// Declares a second pull request, 77, on the Work; it is not merged.
fn declare_77(db: &Db, w: &World) {
    declare_on(db, w, &w.work, SESSION, 77);
}

/// Declares pull request `number` on Work `work`, led by `session`; it is not merged.
fn declare_on(db: &Db, w: &World, work: &str, session: &str, number: i64) {
    let item = db
        .store
        .work_get(&w.token, work, unix_now())
        .unwrap()
        .unwrap();
    db.store
        .work_declarations_set(
            &w.token,
            &WorkDeclarationsUpdate {
                work_id: work.to_owned(),
                operation_id: format!("declare-{number}"),
                generation: item.generation,
                session: session.into(),
                expected_updated_seq: item.updated_seq,
                declarations: WorkDeclarations {
                    links: vec![DeclaredPrLink {
                        id: "second".into(),
                        target: WorkPrLinkTarget {
                            repository_id: REPO_ID,
                            number,
                            head_sha: "c".repeat(40),
                        },
                    }],
                    prerequisites: vec![],
                },
            },
            unix_now(),
        )
        .unwrap();
}

fn every_pull_request_must_merge_before_completion(db: &Db) {
    let w = world(db, Some(completed_by(41)));
    declare_77(db, &w);
    assert!(complete(db, &w, lapsed()).is_empty());
    db.store
        .record_catchup_merge(
            &scope(),
            &merge_row(77, "feature/second", true),
            unix_now() + 6,
        )
        .unwrap();
    assert_eq!(complete(db, &w, lapsed()), vec![w.work.clone()]);
}

/// Replaces the Work's branch list through a checkpoint.
fn set_branches(db: &Db, w: &World, branches: &[&str]) {
    let item = db
        .store
        .work_get(&w.token, &w.work, unix_now())
        .unwrap()
        .unwrap();
    let checkpoint = serde_json::from_value::<WorkCheckpoint>(json!({
        "work_id": w.work, "operation_id": format!("branches-{}", item.updated_seq),
        "generation": item.generation, "expected_updated_seq": item.updated_seq,
        "session": SESSION, "kind": "progress", "summary": "Synthetic branch list",
        "branches": branches
    }))
    .unwrap();
    db.store
        .work_checkpoint(&w.token, &checkpoint, unix_now())
        .unwrap();
}

fn one_branch_completes_on_its_merge_as_before(db: &Db) {
    let w = world(db, None);
    unlink(db, &w);
    let item = db
        .store
        .work_get(&w.token, &w.work, unix_now())
        .unwrap()
        .unwrap();
    assert!(item.branches.is_empty());
    assert!(
        serde_json::to_value(&item)
            .unwrap()
            .get("branches")
            .is_none()
    );
    assert_eq!(complete(db, &w, lapsed()), vec![w.work.clone()]);
}

fn every_branch_must_merge_before_completion(db: &Db) {
    let w = world(db, None);
    unlink(db, &w);
    set_branches(db, &w, &["feature/m", "feature/n"]);
    assert!(complete(db, &w, lapsed()).is_empty());
    db.store
        .record_catchup_merge(&scope(), &merge_row(42, "feature/n", true), unix_now() + 6)
        .unwrap();
    assert_eq!(complete(db, &w, lapsed()), vec![w.work.clone()]);
}

fn a_dropped_branch_lets_the_work_complete(db: &Db) {
    let w = world(db, None);
    unlink(db, &w);
    set_branches(db, &w, &["feature/m", "feature/n"]);
    assert!(complete(db, &w, lapsed()).is_empty());
    set_branches(db, &w, &["feature/m"]);
    assert_eq!(complete(db, &w, lapsed()), vec![w.work.clone()]);
}

fn an_old_merge_of_an_added_branch_does_not_count(db_with: impl Fn() -> Db) {
    // A merge from before the Work existed is an older use of the name.
    let db = db_with();
    let w = world(&db, None);
    unlink(&db, &w);
    let old = NewCatchupMerge {
        occurred_at: Some(1),
        ..merge_row(42, "feature/n", true)
    };
    db.store.record_catchup_merge(&scope(), &old, 2).unwrap();
    set_branches(&db, &w, &["feature/m", "feature/n"]);
    assert!(complete(&db, &w, lapsed()).is_empty());

    // A merge after the Work started counts even though the branch was added later.
    let db = db_with();
    let w = world(&db, None);
    unlink(&db, &w);
    let created_at = db
        .store
        .work_get(&w.token, &w.work, unix_now())
        .unwrap()
        .unwrap()
        .created_at;
    let early = NewCatchupMerge {
        occurred_at: Some(created_at),
        ..merge_row(43, "feature/n", true)
    };
    db.store
        .record_catchup_merge(&scope(), &early, created_at + 1)
        .unwrap();
    set_branches(&db, &w, &["feature/m", "feature/n"]);
    assert_eq!(complete(&db, &w, lapsed()), vec![w.work.clone()]);
}

#[test]
fn sqlite_one_branch_completes_on_its_merge_as_before() {
    one_branch_completes_on_its_merge_as_before(&Db::sqlite());
}

#[test]
fn postgres_one_branch_completes_on_its_merge_as_before() {
    let Some(db) = Db::postgres() else {
        return;
    };
    one_branch_completes_on_its_merge_as_before(&db);
}

#[test]
fn sqlite_every_branch_must_merge_before_completion() {
    every_branch_must_merge_before_completion(&Db::sqlite());
}

#[test]
fn postgres_every_branch_must_merge_before_completion() {
    let Some(db) = Db::postgres() else {
        return;
    };
    every_branch_must_merge_before_completion(&db);
}

#[test]
fn sqlite_a_dropped_branch_lets_the_work_complete() {
    a_dropped_branch_lets_the_work_complete(&Db::sqlite());
}

#[test]
fn postgres_a_dropped_branch_lets_the_work_complete() {
    let Some(db) = Db::postgres() else {
        return;
    };
    a_dropped_branch_lets_the_work_complete(&db);
}

#[test]
fn sqlite_an_old_merge_of_an_added_branch_does_not_count() {
    an_old_merge_of_an_added_branch_does_not_count(Db::sqlite);
}

#[test]
fn postgres_an_old_merge_of_an_added_branch_does_not_count() {
    if Db::postgres().is_none() {
        return;
    }
    an_old_merge_of_an_added_branch_does_not_count(|| Db::postgres().unwrap());
}

#[test]
fn sqlite_the_hub_completes_merged_work_while_its_lead_is_live() {
    the_hub_completes_merged_work_while_its_lead_is_live(Db::sqlite);
}

#[test]
fn postgres_the_hub_completes_merged_work_while_its_lead_is_live() {
    if Db::postgres().is_none() {
        return;
    }
    the_hub_completes_merged_work_while_its_lead_is_live(|| Db::postgres().unwrap());
}

#[test]
fn sqlite_a_reopened_or_resumed_work_is_not_completed_again() {
    a_reopened_or_resumed_work_is_not_completed_again(Db::sqlite);
}

#[test]
fn postgres_a_reopened_or_resumed_work_is_not_completed_again() {
    if Db::postgres().is_none() {
        return;
    }
    a_reopened_or_resumed_work_is_not_completed_again(|| Db::postgres().unwrap());
}

#[test]
fn sqlite_an_open_or_unsettled_issue_keeps_the_work_open() {
    an_open_or_unsettled_issue_keeps_the_work_open(Db::sqlite);
}

#[test]
fn postgres_an_open_or_unsettled_issue_keeps_the_work_open() {
    if Db::postgres().is_none() {
        return;
    }
    an_open_or_unsettled_issue_keeps_the_work_open(|| Db::postgres().unwrap());
}

#[test]
fn sqlite_an_issue_closed_as_completed_completes_its_merged_work() {
    an_issue_closed_as_completed_completes_its_merged_work(Db::sqlite);
}

#[test]
fn postgres_an_issue_closed_as_completed_completes_its_merged_work() {
    if Db::postgres().is_none() {
        return;
    }
    an_issue_closed_as_completed_completes_its_merged_work(|| Db::postgres().unwrap());
}

#[test]
fn sqlite_work_without_an_issue_completes_on_its_merge() {
    work_without_an_issue_completes_on_its_merge(&Db::sqlite());
}

#[test]
fn postgres_work_without_an_issue_completes_on_its_merge() {
    let Some(db) = Db::postgres() else {
        return;
    };
    work_without_an_issue_completes_on_its_merge(&db);
}

#[test]
fn sqlite_a_gitlab_merge_completes_its_work() {
    a_gitlab_merge_completes_its_work(&Db::sqlite());
}

#[test]
fn postgres_a_gitlab_merge_completes_its_work() {
    let Some(db) = Db::postgres() else {
        return;
    };
    a_gitlab_merge_completes_its_work(&db);
}

#[test]
fn sqlite_every_pull_request_must_merge_before_completion() {
    every_pull_request_must_merge_before_completion(&Db::sqlite());
}

#[test]
fn postgres_every_pull_request_must_merge_before_completion() {
    let Some(db) = Db::postgres() else {
        return;
    };
    every_pull_request_must_merge_before_completion(&db);
}

#[test]
fn sqlite_off_by_default_keeps_the_hold() {
    off_by_default_keeps_the_hold(&Db::sqlite());
}

#[test]
fn postgres_off_by_default_keeps_the_hold() {
    let Some(db) = Db::postgres() else {
        return;
    };
    off_by_default_keeps_the_hold(&db);
}

#[test]
fn sqlite_an_issue_not_read_this_poll_is_not_released() {
    an_issue_not_read_this_poll_is_not_released(&Db::sqlite());
}

#[test]
fn postgres_an_issue_not_read_this_poll_is_not_released() {
    let Some(db) = Db::postgres() else {
        return;
    };
    an_issue_not_read_this_poll_is_not_released(&db);
}

#[test]
fn sqlite_on_releases_a_settled_hold_once_and_never_completes() {
    on_releases_a_settled_hold_once_and_never_completes(&Db::sqlite());
}

#[test]
fn postgres_on_releases_a_settled_hold_once_and_never_completes() {
    let Some(db) = Db::postgres() else {
        return;
    };
    on_releases_a_settled_hold_once_and_never_completes(&db);
}

#[test]
fn sqlite_a_refused_release_keeps_the_claim_only_when_the_hold_is_gone() {
    a_refused_release_keeps_the_claim_only_when_the_hold_is_gone(&Db::sqlite());
}

#[test]
fn postgres_a_refused_release_keeps_the_claim_only_when_the_hold_is_gone() {
    if let Some(db) = Db::postgres() {
        a_refused_release_keeps_the_claim_only_when_the_hold_is_gone(&db);
    }
}

#[test]
fn sqlite_a_resumed_work_is_not_released_again() {
    a_resumed_work_is_not_released_again(&Db::sqlite());
}

#[test]
fn postgres_a_resumed_work_is_not_released_again() {
    let Some(db) = Db::postgres() else {
        return;
    };
    a_resumed_work_is_not_released_again(&db);
}

#[test]
fn sqlite_every_pull_request_must_be_merged() {
    every_pull_request_must_be_merged(&Db::sqlite());
}

#[test]
fn postgres_every_pull_request_must_be_merged() {
    let Some(db) = Db::postgres() else {
        return;
    };
    every_pull_request_must_be_merged(&db);
}

#[test]
fn sqlite_another_open_pull_request_on_the_branch_blocks_an_explicit_link() {
    another_open_pull_request_on_the_branch_blocks_an_explicit_link(&Db::sqlite());
}

#[test]
fn postgres_another_open_pull_request_on_the_branch_blocks_an_explicit_link() {
    let Some(db) = Db::postgres() else {
        return;
    };
    another_open_pull_request_on_the_branch_blocks_an_explicit_link(&db);
}

#[test]
fn sqlite_a_limited_neighbour_does_not_block_a_clean_work() {
    a_limited_neighbour_does_not_block_a_clean_work(&Db::sqlite());
}

#[test]
fn postgres_a_limited_neighbour_does_not_block_a_clean_work() {
    let Some(db) = Db::postgres() else {
        return;
    };
    a_limited_neighbour_does_not_block_a_clean_work(&db);
}

#[test]
fn sqlite_other_facts_keep_the_hold() {
    other_facts_keep_the_hold(Db::sqlite);
}

#[test]
fn postgres_other_facts_keep_the_hold() {
    if Db::postgres().is_none() {
        return;
    }
    // One schema per case.
    other_facts_keep_the_hold(|| Db::postgres().unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_admin_switches_the_release_on_and_it_reads_off_by_default() {
    use reqwest::Method;
    const SETTINGS: &str = "/v1/hub/standup/merged-release/settings";
    let db = Db::sqlite();
    let alice = world(&db, None);
    let admin_user = db
        .store
        .upsert_user(
            &ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id: 900,
            },
            "root",
        )
        .unwrap();
    let (_, admin, _) = mint_bound_agent_token(
        &*db.store,
        &admin_user.id,
        "claude",
        REPO,
        REPO_ID,
        3600,
        false,
    )
    .unwrap();
    let admin = admin.expose().to_owned();
    let login = LoginConfig::from_lookup("", |name| {
        (name == "AGENTSCM_ADMINS").then(|| "github:#900".to_owned())
    })
    .unwrap();
    let objects = LocalBackend::open(db.dir.as_ref().unwrap().path().join("objects")).unwrap();
    let state =
        HubState::new(db.store.clone(), Arc::new(objects)).with_login(Login::new(login).unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router(state)).await });
    let call = |method: Method, secret: String, body: Option<Value>| {
        let base = base.clone();
        async move {
            let mut request = reqwest::Client::new()
                .request(method, format!("{base}{SETTINGS}"))
                .bearer_auth(secret);
            if let Some(body) = body {
                request = request
                    .header("content-type", "application/json")
                    .body(body.to_string());
            }
            let response = request.send().await.unwrap();
            let status = response.status().as_u16();
            let bytes = response.bytes().await.unwrap();
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
            )
        }
    };
    let (status, view) = call(Method::GET, alice.secret.clone(), None).await;
    assert_eq!(status, 200, "{view}");
    assert_eq!(view, json!({"repository": REPO, "enabled": false}));
    let on = Some(json!({"enabled": true}));
    let (status, refusal) = call(Method::PUT, alice.secret.clone(), on.clone()).await;
    assert!((400..500).contains(&status), "{status}: {refusal}");
    assert!(!merged_release_enabled(&*db.store, "github.com", REPO_ID));
    let (status, view) = call(Method::PUT, admin.clone(), on).await;
    assert_eq!(status, 200, "{view}");
    assert_eq!(view["enabled"], true);
    assert!(merged_release_enabled(&*db.store, "github.com", REPO_ID));
    let (_, view) = call(Method::GET, alice.secret.clone(), None).await;
    assert_eq!(view["enabled"], true);
    let (status, view) = call(Method::PUT, admin, Some(json!({"enabled": false}))).await;
    assert_eq!(status, 200, "{view}");
    assert_eq!(view["enabled"], false);
}

// Recovery findings the Work stage read completes after the recovery transaction.

fn recovery_findings(
    db: &Db,
    w: &World,
    session: &str,
    now: i64,
    annotate: bool,
) -> Vec<agentscm::hub::work_recovery::FindingV1> {
    use agentscm::hub::merged_holds::{FindingsReader, annotate_findings};
    use agentscm::hub::work_recovery::{RecoveryCaller, RecoveryQuery, inspect};
    let mut recovery = inspect(
        &*db.store,
        &RecoveryCaller::Agent {
            token: &w.token,
            session: Some(session),
        },
        &RecoveryQuery::default(),
        now,
    )
    .unwrap();
    if annotate {
        let principal = db
            .store
            .authenticate(&agent_token_digest(&w.secret).unwrap(), unix_now())
            .unwrap()
            .unwrap();
        annotate_findings(
            &*db.store,
            &FindingsReader::Agent(&principal),
            &mut recovery,
            now,
        );
    }
    recovery
        .work
        .into_iter()
        .flat_map(|work| work.findings)
        .collect()
}

fn start_unlinked(db: &Db, w: &World, key: &str) -> WorkItem {
    db.store
        .work_start(
            &w.token,
            &serde_json::from_value::<WorkStart>(json!({
                "request_key": key, "title": "Synthetic unlinked Work",
                "session": format!("{key}-session"), "scope": [format!("src/{key}.rs")]
            }))
            .unwrap(),
            unix_now(),
        )
        .unwrap()
        .item
}

/// Work for issue `issue` on branch `feature/{key}`, which has no pull request.
fn start_on_branch(db: &Db, w: &World, key: &str, issue: u64) -> WorkItem {
    db.store
        .work_start(
            &w.token,
            &serde_json::from_value::<WorkStart>(json!({
                "title": "Synthetic branch Work",
                "session": format!("{key}-session"), "scope": [format!("src/{key}.rs")],
                "branch": format!("feature/{key}"),
                "source": {"provider": "github", "host": "github.com", "repository": REPO,
                    "issue": issue.to_string()}
            }))
            .unwrap(),
            unix_now(),
        )
        .unwrap()
        .item
}

fn the_inventory_names_the_merged_pull_of_a_hidden_hold(db: &Db) {
    use agentscm::hub::work_recovery::FindingKind;
    let w = world(db, None);
    let now = unix_now() + 10;
    let bare = recovery_findings(db, &w, SESSION, now, false);
    let hidden: Vec<_> = bare
        .iter()
        .filter(|f| f.kind == FindingKind::HiddenHold)
        .collect();
    assert_eq!(hidden.len(), 1, "{bare:?}");
    assert_eq!(hidden[0].pull_request, None);
    let named = recovery_findings(db, &w, SESSION, now, true);
    let hidden: Vec<_> = named
        .iter()
        .filter(|f| f.kind == FindingKind::HiddenHold)
        .collect();
    assert_eq!(hidden.len(), 1, "{named:?}");
    assert_eq!(hidden[0].pull_request, Some(41));
    assert!(hidden[0].evidence.contains("#41 merged"), "{hidden:?}");
    assert_eq!(hidden[0].proposed, None);
    assert!(named.iter().all(|f| f.kind != FindingKind::NoPrLink));
}

fn an_ambiguous_merge_leaves_the_hidden_hold_unnamed(db: &Db) {
    use agentscm::hub::work_recovery::FindingKind;
    let w = world(db, None);
    db.store
        .record_catchup_merge(&scope(), &merge_row(42, "feature/m", true), unix_now() + 6)
        .unwrap();
    let found = recovery_findings(db, &w, SESSION, unix_now() + 10, true);
    assert!(
        found.iter().any(|f| f.kind == FindingKind::HiddenHold),
        "the hold is still hidden: {found:?}"
    );
    for finding in found.iter().filter(|f| f.kind == FindingKind::HiddenHold) {
        assert_eq!(finding.pull_request, None, "{finding:?}");
        assert!(!finding.evidence.contains('#'), "{finding:?}");
    }
}

fn no_pr_link_is_reported_only_for_retained_work_known_to_have_no_link(db: &Db) {
    use agentscm::hub::work_recovery::{FindingKind, repair_plan};
    let w = world(db, None);
    let plain = start_unlinked(db, &w, "plain");
    let declared = start_unlinked(db, &w, "declared");
    db.store
        .work_declarations_set(
            &w.token,
            &WorkDeclarationsUpdate {
                work_id: declared.id.clone(),
                operation_id: "declare-88".into(),
                generation: declared.generation,
                session: "declared-session".into(),
                expected_updated_seq: declared.updated_seq,
                declarations: WorkDeclarations {
                    links: vec![DeclaredPrLink {
                        id: "second".into(),
                        target: WorkPrLinkTarget {
                            repository_id: REPO_ID,
                            number: 88,
                            head_sha: "d".repeat(40),
                        },
                    }],
                    prerequisites: vec![],
                },
            },
            unix_now(),
        )
        .unwrap();
    // The declared pull request merges: the Work still has a link, so no absence is reported.
    db.store
        .record_catchup_merge(
            &scope(),
            &merge_row(88, "feature/declared", true),
            unix_now() + 7,
        )
        .unwrap();
    let at = lapsed();
    for annotate in [false, true] {
        use agentscm::hub::merged_holds::{FindingsReader, annotate_findings};
        use agentscm::hub::work_recovery::{RecoveryCaller, RecoveryQuery, inspect};
        let mut recovery = inspect(
            &*db.store,
            &RecoveryCaller::Agent {
                token: &w.token,
                session: None,
            },
            &RecoveryQuery::default(),
            at,
        )
        .unwrap();
        if annotate {
            let principal = db
                .store
                .authenticate(&agent_token_digest(&w.secret).unwrap(), unix_now())
                .unwrap()
                .unwrap();
            annotate_findings(
                &*db.store,
                &FindingsReader::Agent(&principal),
                &mut recovery,
                at,
            );
        }
        let kinds = |id: &str| -> Vec<FindingKind> {
            recovery
                .work
                .iter()
                .find(|work| work.work_id == id)
                .unwrap()
                .findings
                .iter()
                .map(|f| f.kind)
                .collect()
        };
        assert_eq!(
            kinds(&plain.id).contains(&FindingKind::NoPrLink),
            annotate,
            "{:?}",
            kinds(&plain.id)
        );
        // A declared link, merged or not, is not an absent link.
        assert!(!kinds(&declared.id).contains(&FindingKind::NoPrLink));
        // The Work whose branch merged has a link.
        assert!(!kinds(&w.work).contains(&FindingKind::NoPrLink));
        if annotate {
            let plan = repair_plan(&recovery);
            assert!(
                plan.planned
                    .iter()
                    .all(|item| item.finding != FindingKind::NoPrLink)
            );
            assert!(plan.skipped.iter().any(|skip| {
                skip.work_id == plain.id
                    && skip.finding == FindingKind::NoPrLink
                    && skip.reason.starts_with("report only")
            }));
            let finding = recovery
                .work
                .iter()
                .find(|work| work.work_id == plain.id)
                .unwrap()
                .findings
                .last()
                .unwrap();
            assert_eq!(finding.kind, FindingKind::NoPrLink);
            assert_eq!(finding.proposed, None);
            assert!(finding.complete);
        }
    }
}

fn a_completed_issue_lists_quiet_work_without_closing_it(db: &Db) {
    use agentscm::hub::merged_holds::{FindingsReader, annotate_findings, reads_closure};
    use agentscm::hub::work_recovery::{
        FindingKind, RecoveryCaller, RecoveryQuery, RemedyKind, inspect, repair_plan,
    };
    let w = world(db, None);
    let plain = start_unlinked(db, &w, "plain");
    db.store
        .work_issue_link_set(
            &w.token,
            &WorkIssueLinkUpdate {
                work_id: plain.id.clone(),
                operation_id: "link-plain".into(),
                generation: plain.generation,
                session: "plain-session".into(),
                expected_updated_seq: plain.updated_seq,
                link: Some(IssueIdentity {
                    provider: "github".into(),
                    host: "github.com".into(),
                    repository_id: REPO_ID,
                    number: 7,
                }),
            },
            unix_now(),
        )
        .unwrap();
    let unlinked = start_unlinked(db, &w, "unlinked");
    let declared = start_unlinked(db, &w, "declared");
    let linked = db
        .store
        .work_issue_link_set(
            &w.token,
            &WorkIssueLinkUpdate {
                work_id: declared.id.clone(),
                operation_id: "link-declared".into(),
                generation: declared.generation,
                session: "declared-session".into(),
                expected_updated_seq: declared.updated_seq,
                link: Some(IssueIdentity {
                    provider: "github".into(),
                    host: "github.com".into(),
                    repository_id: REPO_ID,
                    number: 7,
                }),
            },
            unix_now(),
        )
        .unwrap();
    db.store
        .work_declarations_set(
            &w.token,
            &WorkDeclarationsUpdate {
                work_id: declared.id.clone(),
                operation_id: "declare-88".into(),
                generation: declared.generation,
                session: "declared-session".into(),
                expected_updated_seq: linked.item.updated_seq,
                declarations: WorkDeclarations {
                    links: vec![DeclaredPrLink {
                        id: "second".into(),
                        target: WorkPrLinkTarget {
                            repository_id: REPO_ID,
                            number: 88,
                            head_sha: "d".repeat(40),
                        },
                    }],
                    prerequisites: vec![],
                },
            },
            unix_now(),
        )
        .unwrap();
    let at = lapsed();
    let principal = db
        .store
        .authenticate(&agent_token_digest(&w.secret).unwrap(), unix_now())
        .unwrap()
        .unwrap();
    let stamp = std::cell::Cell::new(2_000);
    // The recovery read with issue 7 as `stored`, at `now`.
    let read = |stored: IssueClosure, now: i64| {
        stamp.set(stamp.get() + 1);
        db.store
            .observe(
                &w.repo.id,
                OBSERVATION_KIND,
                &observation_key(7),
                &serde_json::to_string(&stored).unwrap(),
                stamp.get(),
            )
            .unwrap();
        let mut recovery = inspect(
            &*db.store,
            &RecoveryCaller::Agent {
                token: &w.token,
                session: Some(SESSION),
            },
            &RecoveryQuery::default(),
            now,
        )
        .unwrap();
        annotate_findings(
            &*db.store,
            &FindingsReader::Agent(&principal),
            &mut recovery,
            now,
        );
        recovery
    };
    let listed = |stored: IssueClosure, now: i64| -> Vec<String> {
        read(stored, now)
            .work
            .into_iter()
            .filter(|work| {
                work.findings
                    .iter()
                    .any(|f| f.kind == FindingKind::IssueCompleted)
            })
            .map(|work| work.work_id)
            .collect()
    };
    let closed_at = |closer, closed_at| IssueClosure {
        closed_at,
        ..closure(IssueState::Closed, CloseReason::Completed, closer)
    };
    let after = unix_now() + 60;
    // A person closed it: the Work whose pull request merged and the one that never had one.
    let by_person = closed_at(None, Some(after));
    // A declared pull request not known merged keeps its Work off the list.
    let mut expected = vec![w.work.clone(), plain.id.clone()];
    expected.sort();
    assert_eq!(listed(by_person, at), expected);
    db.store
        .record_catchup_merge(
            &scope(),
            &merge_row(88, "feature/declared", true),
            unix_now() + 7,
        )
        .unwrap();
    expected.push(declared.id.clone());
    expected.sort();
    assert_eq!(listed(by_person, at), expected);
    let recovery = read(by_person, at);
    let finding = |id: &str| {
        recovery
            .work
            .iter()
            .find(|work| work.work_id == id)
            .unwrap()
            .findings
            .iter()
            .find(|f| f.kind == FindingKind::IssueCompleted)
            .unwrap()
    };
    assert_eq!(finding(&w.work).pull_request, Some(41));
    assert_eq!(finding(&plain.id).pull_request, None);
    assert!(finding(&plain.id).evidence.contains("no pull request"));
    assert!(
        finding(&declared.id)
            .evidence
            .contains("every pull request the Work declares merged")
    );
    for id in &expected {
        assert_eq!(finding(id).proposed, Some(RemedyKind::Complete));
        assert!(finding(id).evidence.contains("issue #7"));
    }
    // It is a list, not an action: nothing is planned or closed.
    let plan = repair_plan(&recovery);
    assert!(
        plan.planned
            .iter()
            .all(|i| i.finding != FindingKind::IssueCompleted)
    );
    assert!(plan.skipped.iter().any(|skip| {
        skip.finding == FindingKind::IssueCompleted
            && skip.reason.starts_with("complete is never planned")
    }));
    for id in expected.iter().chain([&unlinked.id]) {
        let item = db.store.work_get(&w.token, id, at).unwrap().unwrap();
        assert_ne!(item.state, WorkState::Finished);
    }
    // The close of the Work's own pull request completes it, so only the others are listed.
    let others: Vec<String> = expected
        .iter()
        .filter(|id| **id != w.work)
        .cloned()
        .collect();
    assert_eq!(listed(closed_at(Some(PULL), Some(after)), at), others);
    // A live session is not quiet Work.
    assert!(listed(by_person, unix_now()).is_empty());
    for other in [
        // No recorded time, or a close before the Work began.
        closed_at(None, None),
        closed_at(None, Some(plain.created_at - 60)),
        IssueClosure {
            closed_at: Some(after),
            ..closure(IssueState::Closed, CloseReason::NotPlanned, None)
        },
        closure(IssueState::Open, CloseReason::Other, None),
    ] {
        assert!(listed(other, at).is_empty(), "{other:?}");
    }
    // The poll reads the issue of merged Work, and of Work with no pull request once it is quiet.
    let reads = |now: i64| -> Vec<String> {
        agentscm::hub::merged_holds::repository_facts(&*db.store, "github", &w.repo, now)
            .unwrap()
            .work
            .iter()
            .filter(|(item, facts)| facts.issue.is_some() && reads_closure(item, facts, now))
            .map(|(item, _)| item.id.clone())
            .collect()
    };
    assert_eq!(reads(at), expected);
    assert_eq!(reads(unix_now()), vec![w.work.clone()]);
    // The poll that reads the close completes what the list showed, Work with no pull request
    // included, and nothing else.
    read(by_person, at);
    let mut done =
        complete_merged(&*db.store, "github", &w.repo, &BTreeSet::from([7]), at).unwrap();
    done.sort();
    assert_eq!(done, expected);
    let item = db
        .store
        .work_get(&w.token, &unlinked.id, at)
        .unwrap()
        .unwrap();
    assert_ne!(item.state, WorkState::Finished);
}

/// Starts native Work with `title` and the start's `issue_choice`, and no branch.
fn start_titled(db: &Db, w: &World, key: &str, title: &str, choice: Value) -> WorkItem {
    db.store
        .work_start(
            &w.token,
            &serde_json::from_value::<WorkStart>(json!({
                "request_key": key, "title": title, "issue_choice": choice,
                "session": format!("{key}-session"), "scope": [format!("src/{key}.rs")]
            }))
            .unwrap(),
            unix_now(),
        )
        .unwrap()
        .item
}

fn quiet_work_completes_on_the_close_of_the_issue_its_title_names(db: &Db) {
    let w = world(db, None);
    let not_provided = json!({"kind": "not_provided"});
    let titled = start_titled(
        db,
        &w,
        "titled",
        "Verify #7 on dogfood",
        not_provided.clone(),
    );
    // None of these qualify: two issues named, another repository's issue, "none applies",
    // and (below) a branch.
    start_titled(db, &w, "two", "Verify #7 and #8", not_provided.clone());
    start_titled(
        db,
        &w,
        "foreign",
        "Verify other/repo#7",
        not_provided.clone(),
    );
    start_titled(
        db,
        &w,
        "declined",
        "Verify #7",
        json!({"kind": "none_applies", "reason": "a check, not the issue's work"}),
    );
    let branched = start_titled(db, &w, "branched", "Verify #7", not_provided);
    let item = db
        .store
        .work_get(&w.token, &branched.id, unix_now())
        .unwrap()
        .unwrap();
    db.store
        .work_checkpoint(
            &w.token,
            &serde_json::from_value::<WorkCheckpoint>(json!({
                "work_id": branched.id, "operation_id": "branch",
                "generation": item.generation, "expected_updated_seq": item.updated_seq,
                "session": "branched-session", "kind": "progress", "summary": "On a branch",
                "branch": "feature/branched"
            }))
            .unwrap(),
            unix_now(),
        )
        .unwrap();
    db.store
        .observe(
            &w.repo.id,
            OBSERVATION_KIND,
            &observation_key(7),
            &serde_json::to_string(&IssueClosure {
                closed_at: Some(unix_now() + 60),
                ..closure(IssueState::Closed, CloseReason::Completed, None)
            })
            .unwrap(),
            2_000,
        )
        .unwrap();
    let ours = |done: Vec<String>| -> Vec<String> {
        done.into_iter().filter(|id| *id != w.work).collect()
    };
    let run = |at: i64| {
        ours(complete_merged(&*db.store, "github", &w.repo, &BTreeSet::from([7]), at).unwrap())
    };
    // Quiet, but not for a day yet: the title stands in for nothing.
    assert!(run(lapsed()).is_empty());
    let day = unix_now() + 24 * 60 * 60 + 600;
    assert_eq!(run(day), vec![titled.id.clone()]);
}

/// A branchless Work its agent linked to a merged pull request completes on that merge, even
/// when its title names an issue that is still open.
fn a_linked_pull_request_outranks_the_title(db: &Db) {
    let w = world(db, None);
    let linked = start_titled(
        db,
        &w,
        "linked",
        "Verify #7",
        json!({"kind": "not_provided"}),
    );
    db.store
        .work_pr_link_set(
            &w.token,
            &WorkPrLinkUpdate {
                work_id: linked.id.clone(),
                operation_id: "link-linked".into(),
                generation: linked.generation,
                session: "linked-session".into(),
                expected_updated_seq: linked.updated_seq,
                link: Some(WorkPrLinkTarget {
                    repository_id: REPO_ID,
                    number: i64::try_from(PULL).unwrap(),
                    head_sha: "b".repeat(40),
                }),
            },
            unix_now(),
        )
        .unwrap();
    let day = unix_now() + 24 * 60 * 60 + 600;
    let done = complete_merged(&*db.store, "github", &w.repo, &BTreeSet::new(), day).unwrap();
    assert!(done.contains(&linked.id), "{done:?}");
}

#[test]
fn sqlite_a_linked_pull_request_outranks_the_title() {
    a_linked_pull_request_outranks_the_title(&Db::sqlite());
}

#[test]
fn postgres_a_linked_pull_request_outranks_the_title() {
    let Some(db) = Db::postgres() else {
        return;
    };
    a_linked_pull_request_outranks_the_title(&db);
}

#[test]
fn sqlite_quiet_work_completes_on_the_close_of_the_issue_its_title_names() {
    quiet_work_completes_on_the_close_of_the_issue_its_title_names(&Db::sqlite());
}

#[test]
fn postgres_quiet_work_completes_on_the_close_of_the_issue_its_title_names() {
    let Some(db) = Db::postgres() else {
        return;
    };
    quiet_work_completes_on_the_close_of_the_issue_its_title_names(&db);
}

#[test]
fn sqlite_a_completed_issue_lists_quiet_work_without_closing_it() {
    a_completed_issue_lists_quiet_work_without_closing_it(&Db::sqlite());
}

#[test]
fn postgres_a_completed_issue_lists_quiet_work_without_closing_it() {
    let Some(db) = Db::postgres() else {
        return;
    };
    a_completed_issue_lists_quiet_work_without_closing_it(&db);
}

#[test]
fn sqlite_the_inventory_names_the_merged_pull_of_a_hidden_hold() {
    the_inventory_names_the_merged_pull_of_a_hidden_hold(&Db::sqlite());
}

#[test]
fn postgres_the_inventory_names_the_merged_pull_of_a_hidden_hold() {
    let Some(db) = Db::postgres() else {
        return;
    };
    the_inventory_names_the_merged_pull_of_a_hidden_hold(&db);
}

#[test]
fn sqlite_an_ambiguous_merge_leaves_the_hidden_hold_unnamed() {
    an_ambiguous_merge_leaves_the_hidden_hold_unnamed(&Db::sqlite());
}

#[test]
fn postgres_an_ambiguous_merge_leaves_the_hidden_hold_unnamed() {
    let Some(db) = Db::postgres() else {
        return;
    };
    an_ambiguous_merge_leaves_the_hidden_hold_unnamed(&db);
}

#[test]
fn sqlite_no_pr_link_is_reported_only_for_retained_work_known_to_have_no_link() {
    no_pr_link_is_reported_only_for_retained_work_known_to_have_no_link(&Db::sqlite());
}

#[test]
fn postgres_no_pr_link_is_reported_only_for_retained_work_known_to_have_no_link() {
    let Some(db) = Db::postgres() else {
        return;
    };
    no_pr_link_is_reported_only_for_retained_work_known_to_have_no_link(&db);
}

fn quiet_work_for_a_week_is_listed_for_abandoning(db: &Db) {
    use agentscm::hub::merged_holds::{FindingsReader, QUIET_WEEK_SECONDS, annotate_findings};
    use agentscm::hub::work_recovery::{
        FindingKind, FindingV1, RecoveryCaller, RecoveryQuery, RemedyKind, WorkRecoveryV1, inspect,
        repair_plan,
    };
    let w = world(db, None);
    let checkpoint = |id: &str, key: &str, fields: Value| {
        let item = db
            .store
            .work_get(&w.token, id, unix_now())
            .unwrap()
            .unwrap();
        let mut body = json!({
            "work_id": id, "operation_id": format!("{key}-checkpoint"),
            "generation": item.generation, "expected_updated_seq": item.updated_seq,
            "session": format!("{key}-session"), "summary": "Synthetic checkpoint"
        });
        body.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        db.store
            .work_checkpoint(
                &w.token,
                &serde_json::from_value::<WorkCheckpoint>(body).unwrap(),
                unix_now(),
            )
            .unwrap();
    };
    let quiet = start_unlinked(db, &w, "quiet");
    checkpoint(
        &quiet.id,
        "quiet",
        json!({"kind": "progress", "next_action": "pick it up again"}),
    );
    let blocked = start_unlinked(db, &w, "blocked");
    checkpoint(&blocked.id, "blocked", json!({"kind": "blocker"}));
    // The owner reads as a person: an agent token would expire before the week is out.
    let owner = db.store.user_by_id(&w.owner).unwrap().unwrap();
    let read = |now: i64| -> WorkRecoveryV1 {
        let mut recovery = inspect(
            &*db.store,
            &RecoveryCaller::Person {
                user: &owner,
                repository: REPO,
                repository_id: REPO_ID,
                is_admin: false,
            },
            &RecoveryQuery::default(),
            now,
        )
        .unwrap();
        annotate_findings(
            &*db.store,
            &FindingsReader::Person {
                user: &owner,
                repository: &w.repo,
            },
            &mut recovery,
            now,
        );
        recovery
    };
    let quiet_of = |recovery: &WorkRecoveryV1| -> Vec<(String, FindingV1)> {
        recovery
            .work
            .iter()
            .flat_map(|work| {
                work.findings
                    .iter()
                    .filter(|f| f.kind == FindingKind::QuietWeek)
                    .map(|f| (work.work_id.clone(), f.clone()))
            })
            .collect()
    };
    let week = unix_now() + QUIET_WEEK_SECONDS + 60;
    // A live session, or a day short of a week, is not quiet Work.
    assert!(quiet_of(&read(unix_now())).is_empty());
    assert!(quiet_of(&read(unix_now() + QUIET_WEEK_SECONDS - 86_400)).is_empty());
    // A week on: the Work with only a next step. The blocked Work stays, and so does the merged
    // Work: it shipped, so it is not abandoned.
    let recovery = read(week);
    let found = quiet_of(&recovery);
    assert_eq!(
        found.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
        vec![quiet.id.clone()]
    );
    let (_, finding) = &found[0];
    assert_eq!(finding.proposed, Some(RemedyKind::Abandon));
    assert_eq!(finding.pull_request, None);
    assert!(finding.evidence.contains("at least 7 days ago"));
    assert!(finding.evidence.contains("no pull request open or merged"));
    // It is a list, not an action: nothing is planned or ended.
    let plan = repair_plan(&recovery);
    assert!(
        plan.planned
            .iter()
            .all(|i| i.finding != FindingKind::QuietWeek)
    );
    assert!(plan.skipped.iter().any(|skip| {
        skip.finding == FindingKind::QuietWeek
            && skip.reason.starts_with("abandon is never planned")
    }));
    for id in [&w.work, &quiet.id, &blocked.id] {
        let item = db
            .store
            .work_get(&w.token, id, unix_now())
            .unwrap()
            .unwrap();
        assert_ne!(item.state, WorkState::Finished);
    }
    // Work on a branch with no pull request, whose issue another pull request closed as
    // completed, shipped without the Hub seeing it: it is not listed. With its issue still open
    // it is.
    let shipped = start_on_branch(db, &w, "shipped", 8);
    let quiet_ids = |now| {
        let mut ids: Vec<_> = quiet_of(&read(now)).into_iter().map(|(id, _)| id).collect();
        ids.sort();
        ids
    };
    let mut both = vec![quiet.id.clone(), shipped.id.clone()];
    both.sort();
    assert_eq!(quiet_ids(week), both);
    db.store
        .observe(
            &w.repo.id,
            OBSERVATION_KIND,
            &observation_key(8),
            &serde_json::to_string(&IssueClosure {
                closed_at: Some(unix_now() + 60),
                ..completed_by(99)
            })
            .unwrap(),
            2_000,
        )
        .unwrap();
    assert_eq!(quiet_ids(week), vec![quiet.id.clone()]);
}

fn the_hub_abandons_quiet_work_once(db: &Db) {
    use agentscm::hub::merged_holds::{QUIET_WEEK_SECONDS, lapse_quiet};
    let w = world(db, None);
    let quiet = start_unlinked(db, &w, "quiet");
    let blocked = start_unlinked(db, &w, "blocked");
    let item = db
        .store
        .work_get(&w.token, &blocked.id, unix_now())
        .unwrap()
        .unwrap();
    db.store
        .work_checkpoint(
            &w.token,
            &serde_json::from_value::<WorkCheckpoint>(json!({
                "work_id": blocked.id, "operation_id": "blocked-checkpoint",
                "generation": item.generation, "expected_updated_seq": item.updated_seq,
                "session": "blocked-session", "summary": "Synthetic blocker", "kind": "blocker"
            }))
            .unwrap(),
            unix_now(),
        )
        .unwrap();
    let branch = start_on_branch(db, &w, "branch", 8);
    // Work that declares a pull request never lapses: open, it is still under way; merged, it
    // shipped.
    let declared = start_unlinked(db, &w, "declared");
    declare_on(db, &w, &declared.id, "declared-session", 78);
    let store_8 = |closure: IssueClosure| {
        db.store
            .observe(
                &w.repo.id,
                OBSERVATION_KIND,
                &observation_key(8),
                &serde_json::to_string(&closure).unwrap(),
                2_000,
            )
            .unwrap();
    };
    let lapse = |fresh: &[u64], at: i64| {
        let mut ids = lapse_quiet(
            &*db.store,
            "github",
            &w.repo,
            &fresh.iter().copied().collect(),
            at,
        )
        .unwrap();
        ids.sort();
        ids
    };
    let week = unix_now() + QUIET_WEEK_SECONDS + 60;
    // A live session, or a day short of a week, keeps everything.
    assert!(lapse(&[8], unix_now() + 10).is_empty());
    assert!(lapse(&[8], week - 86_400).is_empty());
    // A week on, only quiet Work with nothing shipped lapses. The merged Work and the blocked
    // Work stay; the branch Work waits for a read of its issue, and its issue closed as completed
    // keeps it.
    store_8(IssueClosure {
        closed_at: Some(unix_now() + 60),
        ..completed_by(99)
    });
    assert_eq!(lapse(&[8], week), vec![quiet.id.clone()]);
    db.store
        .record_catchup_merge(
            &scope(),
            &merge_row(78, "feature/declared", true),
            unix_now() + 6,
        )
        .unwrap();
    store_8(closure(IssueState::Open, CloseReason::Other, None));
    assert!(lapse(&[], week).is_empty());
    assert_eq!(lapse(&[8], week), vec![branch.id.clone()]);
    for id in [&w.work, &blocked.id, &declared.id] {
        let item = db
            .store
            .work_get(&w.token, id, unix_now())
            .unwrap()
            .unwrap();
        assert_ne!(item.state, WorkState::Finished, "{id}");
    }
    let owner = db.store.user_by_id(&w.owner).unwrap().unwrap();
    let reader = WorkLifecycleReader::Person {
        owner: &owner,
        repository: REPO,
        repository_id: REPO_ID,
    };
    let operational = db
        .store
        .work_operational(&reader, &OperationalSelect::One(&quiet.id), week)
        .unwrap()
        .work
        .remove(0);
    assert_eq!(operational.state, WorkState::Finished);
    assert_eq!(operational.outcome.value, OutcomeValue::Abandoned);
    assert_eq!(operational.outcome.provenance, OutcomeProvenance::HubLapsed);
    let last = db
        .store
        .events_after(0, 1000)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "work_transition" && e.subject == quiet.id)
        .map(|e| serde_json::from_str::<Value>(&e.data).unwrap())
        .next_back()
        .unwrap();
    assert_eq!(last["actor"]["via"], "policy", "{last}");
    assert!(
        last["reason"]
            .as_str()
            .unwrap()
            .starts_with("Abandoned by the Hub after 7 quiet days"),
        "{last}"
    );
    // Once ever: reopened Work stays open, however quiet it gets. The agent token would have
    // expired by `week`, so the lead reopens it now.
    let item = db
        .store
        .work_get(&w.token, &quiet.id, unix_now())
        .unwrap()
        .unwrap();
    db.store
        .work_transition(
            &WorkTransitionActor::Agent { token: &w.token },
            &WorkTransitionRequest {
                work_id: quiet.id.clone(),
                operation_id: "reopen-quiet".into(),
                generation: item.generation,
                expected_updated_seq: item.updated_seq,
                session: Some("quiet-session".into()),
                transition: WorkTransitionKind::Reopen,
                reason: "more to do".into(),
                superseded_by: None,
                participants: Vec::new(),
                paths: Vec::new(),
            },
            unix_now(),
        )
        .unwrap();
    let before = db.store.latest_event_seq().unwrap();
    assert!(lapse(&[8], week + 2 * QUIET_WEEK_SECONDS).is_empty());
    assert_eq!(db.store.latest_event_seq().unwrap(), before);
}

#[test]
fn sqlite_the_hub_abandons_quiet_work_once() {
    the_hub_abandons_quiet_work_once(&Db::sqlite());
}

#[test]
fn postgres_the_hub_abandons_quiet_work_once() {
    let Some(db) = Db::postgres() else {
        return;
    };
    the_hub_abandons_quiet_work_once(&db);
}

#[test]
fn sqlite_quiet_work_for_a_week_is_listed_for_abandoning() {
    quiet_work_for_a_week_is_listed_for_abandoning(&Db::sqlite());
}

#[test]
fn postgres_quiet_work_for_a_week_is_listed_for_abandoning() {
    let Some(db) = Db::postgres() else {
        return;
    };
    quiet_work_for_a_week_is_listed_for_abandoning(&db);
}

fn the_hub_asks_an_idle_session_to_settle_shipped_work(db: &Db) {
    use agentscm::hub::agent_messages::HUB_SENDER;
    use agentscm::hub::merged_holds::{QUIET_WEEK_SECONDS, settle_shipped};
    use std::cell::Cell;
    let w = world(db, None);
    // Shipped as #309 was: its issue closed as completed by another pull request.
    let shipped = start_on_branch(db, &w, "shipped", 8);
    let other = start_on_branch(db, &w, "other", 9);
    let unshipped = start_unlinked(db, &w, "unshipped");
    let close = |issue: u64, at: i64| {
        db.store
            .observe(
                &w.repo.id,
                OBSERVATION_KIND,
                &observation_key(issue),
                &serde_json::to_string(&IssueClosure {
                    closed_at: Some(at),
                    ..completed_by(99)
                })
                .unwrap(),
                2_000,
            )
            .unwrap();
    };
    close(8, 100);
    close(9, 100);
    // The Hub ended the merged Work of `world` once already: it is never asked about.
    assert!(
        db.store
            .claim_merge_prompt(&w.work, "hub_complete", 1)
            .unwrap()
    );
    let idle_now = Cell::new(true);
    let settle = |at: i64| {
        let mut ids = settle_shipped(
            &*db.store,
            "github",
            &w.repo,
            |owner| {
                assert_eq!(owner.id, w.owner, "only the Work's own owner");
                if idle_now.get() {
                    vec![(w.token.clone(), "idle-session".into())]
                } else {
                    Vec::new()
                }
            },
            at,
        )
        .unwrap();
        ids.sort();
        ids
    };
    let messages = || -> Vec<Value> {
        db.store
            .get_setting(&format!("agent_messages:{}:{REPO_ID}", w.owner))
            .unwrap()
            .map(|raw| serde_json::from_str(&raw).unwrap())
            .unwrap_or_default()
    };
    let week = unix_now() + QUIET_WEEK_SECONDS + 60;
    // Live, or a day short of a week: nothing.
    assert!(settle(unix_now() + 10).is_empty());
    assert!(settle(week - 86_400).is_empty());
    // No idle session, or `ignore`: nothing sent and nothing claimed, so a later poll asks.
    idle_now.set(false);
    assert!(settle(week).is_empty());
    idle_now.set(true);
    let mode = format!("agent_message_mode:{}:{REPO_ID}", w.owner);
    db.store.set_setting(&mode, "\"ignore\"", "test").unwrap();
    assert!(settle(week).is_empty());
    assert!(messages().is_empty());
    db.store.set_setting(&mode, "\"manual\"", "test").unwrap();
    let mut both = vec![shipped.id.clone(), other.id.clone()];
    both.sort();
    assert_eq!(settle(week), both);
    let sent = messages();
    assert_eq!(sent.len(), 2);
    for m in &sent {
        assert_eq!(m["from"], HUB_SENDER);
        assert_eq!(m["session"], "idle-session");
        let note = m["note"].as_str().unwrap();
        assert!(note.contains("closed as completed"), "{note}");
        assert!(note.contains("agentscm_work_status"), "{note}");
    }
    assert!(!sent.iter().any(|m| m["work_id"] == unshipped.id.as_str()));
    // Once per evidence: the same facts ask nothing more; a new close asks again.
    assert!(settle(week).is_empty());
    close(8, 200);
    assert_eq!(settle(week), vec![shipped.id.clone()]);
    // Three a day: a fourth waits for the window, then goes.
    close(9, 200);
    assert!(settle(week + 10).is_empty());
    assert_eq!(messages().len(), 3);
    assert_eq!(settle(week + 86_401), vec![other.id.clone()]);
    for id in [&shipped.id, &other.id, &unshipped.id] {
        let item = db
            .store
            .work_get(&w.token, id, unix_now())
            .unwrap()
            .unwrap();
        assert_ne!(item.state, WorkState::Finished, "the Hub only asks: {id}");
    }
}

#[test]
fn a_new_prompt_queues_settlement_only_after_the_hold_lapses() {
    use agentscm::hub::merged_holds::{QUIET_WEEK_SECONDS, settle_at_prompt};

    let db = Db::sqlite();
    let w = world(&db, None);
    assert!(
        db.store
            .claim_merge_prompt(&w.work, "hub_complete", 1)
            .unwrap()
    );
    let shipped = start_on_branch(&db, &w, "prompt-shipped", 8);
    db.store
        .observe(
            &w.repo.id,
            OBSERVATION_KIND,
            &observation_key(8),
            &serde_json::to_string(&IssueClosure {
                closed_at: Some(100),
                ..completed_by(99)
            })
            .unwrap(),
            2_000,
        )
        .unwrap();
    let now = unix_now();
    let principal = db
        .store
        .authenticate(&agent_token_digest(&w.secret).unwrap(), now)
        .unwrap()
        .unwrap();
    let messages = || -> Vec<Value> {
        db.store
            .get_setting(&format!("agent_messages:{}:{REPO_ID}", w.owner))
            .unwrap()
            .map(|raw| serde_json::from_str(&raw).unwrap())
            .unwrap_or_default()
    };
    settle_at_prompt(&*db.store, &principal, "new-session", now).unwrap();
    assert!(
        messages().is_empty(),
        "the existing Work still holds its scope"
    );

    let later = now + QUIET_WEEK_SECONDS + 60;
    let reader = store::Principal {
        read_only: true,
        ..principal.clone()
    };
    settle_at_prompt(&*db.store, &reader, "reader-session", later).unwrap();
    assert!(messages().is_empty());
    settle_at_prompt(&*db.store, &principal, "new-session", later).unwrap();
    settle_at_prompt(&*db.store, &principal, "another-session", later).unwrap();
    let sent = messages();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["work_id"], shipped.id);
    assert_eq!(sent[0]["session"], "new-session");
}

#[test]
fn sqlite_the_hub_asks_an_idle_session_to_settle_shipped_work() {
    the_hub_asks_an_idle_session_to_settle_shipped_work(&Db::sqlite());
}

#[test]
fn postgres_the_hub_asks_an_idle_session_to_settle_shipped_work() {
    let Some(db) = Db::postgres() else {
        return;
    };
    the_hub_asks_an_idle_session_to_settle_shipped_work(&db);
}

/// The lead checkpoints `kind` (`blocker` or `handover`), so the Work is blocked or handed over.
fn checkpoint_kind(db: &Db, w: &World, kind: &str) {
    let item = db
        .store
        .work_get(&w.token, &w.work, unix_now())
        .unwrap()
        .unwrap();
    let checkpoint = serde_json::from_value::<WorkCheckpoint>(json!({
        "work_id": w.work, "operation_id": format!("{kind}-{}", item.updated_seq),
        "generation": item.generation, "expected_updated_seq": item.updated_seq,
        "session": SESSION, "kind": kind, "summary": "Waiting on someone"
    }))
    .unwrap();
    db.store
        .work_checkpoint(&w.token, &checkpoint, unix_now())
        .unwrap();
}

fn merged_blocked_or_handed_over_work_completes(db_with: impl Fn() -> Db) {
    for (kind, state) in [
        ("blocker", WorkState::Blocked),
        ("handover", WorkState::Handover),
    ] {
        let db = db_with();
        let w = world(&db, Some(completed_by(41)));
        checkpoint_kind(&db, &w, kind);
        assert_eq!(held(&db, &w).1.state, state, "{kind}");
        assert_eq!(complete(&db, &w, lapsed()), vec![w.work.clone()], "{kind}");
    }
}

/// Merged Work the Hub could not end on its merge ("Part of", or an issue closed another way)
/// stays open for a quiet week and is completed once nobody settled it for two.
fn unsettled_merged_work_completes_after_two_quiet_weeks(db_with: impl Fn() -> Db) {
    let cases = [
        (
            "part of",
            Some(closure(IssueState::Open, CloseReason::Other, None)),
        ),
        ("closed by another pull request", Some(completed_by(42))),
        ("no closure observation", None),
    ];
    for (name, stored) in cases {
        let db = db_with();
        let w = world(&db, stored);
        let unsettled = unix_now() + UNSETTLED_SECONDS + 300;
        assert!(
            complete(&db, &w, unsettled - QUIET_WEEK_SECONDS).is_empty(),
            "{name}: one quiet week keeps it"
        );
        assert_eq!(complete(&db, &w, unsettled), vec![w.work.clone()], "{name}");
    }
}

/// The hidden merged-Work read continues after the id it is given.
fn the_unreserved_merged_read_pages_by_id(db: &Db) {
    let w = world(db, Some(completed_by(41)));
    set_merged_release(&*db.store, "github.com", REPO_ID, true, &w.owner).unwrap();
    assert_eq!(release(db, &w), vec![w.work.clone()]);
    let owner = db.store.user_by_id(&w.owner).unwrap().unwrap();
    let page = |after: Option<&str>| -> Vec<String> {
        db.store
            .repository_unreserved_merged_work(&owner, REPO, REPO_ID, 1, after, unix_now() + 20)
            .unwrap()
            .into_iter()
            .map(|item| item.id)
            .collect()
    };
    assert_eq!(page(None), vec![w.work.clone()]);
    assert!(page(Some(&w.work)).is_empty());
}

/// The merge scan reads every unfinished Work, past the first overview page of 100, and still
/// completes the merged one.
fn merged_work_past_the_first_page_completes(db: &Db) {
    let w = world(db, Some(completed_by(41)));
    for i in 0..100 {
        db.store
            .work_start(
                &w.token,
                &serde_json::from_value::<WorkStart>(json!({
                    "request_key": format!("newer-{i}"), "title": "Newer Work",
                    "session": format!("s-{i}"), "scope": [format!("src/n{i}.rs")]
                }))
                .unwrap(),
                unix_now(),
            )
            .unwrap();
    }
    let read = repository_facts(&*db.store, "github", &w.repo, lapsed()).unwrap();
    assert_eq!(read.work.len(), 101, "every unfinished Work is read");
    assert_eq!(complete(db, &w, lapsed()), vec![w.work.clone()]);
}

#[test]
fn sqlite_merged_work_past_the_first_page_completes() {
    merged_work_past_the_first_page_completes(&Db::sqlite());
}

#[test]
fn postgres_merged_work_past_the_first_page_completes() {
    let Some(db) = Db::postgres() else {
        return;
    };
    merged_work_past_the_first_page_completes(&db);
}

#[test]
fn sqlite_merged_blocked_or_handed_over_work_completes() {
    merged_blocked_or_handed_over_work_completes(Db::sqlite);
}

#[test]
fn postgres_merged_blocked_or_handed_over_work_completes() {
    if Db::postgres().is_none() {
        return;
    }
    merged_blocked_or_handed_over_work_completes(|| Db::postgres().unwrap());
}

#[test]
fn sqlite_unsettled_merged_work_completes_after_two_quiet_weeks() {
    unsettled_merged_work_completes_after_two_quiet_weeks(Db::sqlite);
}

#[test]
fn postgres_unsettled_merged_work_completes_after_two_quiet_weeks() {
    if Db::postgres().is_none() {
        return;
    }
    unsettled_merged_work_completes_after_two_quiet_weeks(|| Db::postgres().unwrap());
}

#[test]
fn sqlite_the_unreserved_merged_read_pages_by_id() {
    the_unreserved_merged_read_pages_by_id(&Db::sqlite());
}

#[test]
fn postgres_the_unreserved_merged_read_pages_by_id() {
    let Some(db) = Db::postgres() else {
        return;
    };
    the_unreserved_merged_read_pages_by_id(&db);
}

/// Hooks report the branch of whatever checkout they ran in, so they only fill a missing branch;
/// replacing a recorded one kept its merged pull request from completing the Work.
fn hooks_never_replace_a_recorded_branch(db: &Db) {
    let w = world(db, None);
    let checkout = |c: char| format!("checkout_{}", String::from(c).repeat(64));
    let start = |session: &str, path: &str, bound: char, branch: Option<&str>| {
        let mut start = serde_json::from_value::<WorkStart>(json!({
            "request_key": session, "title": "Hooked Work", "session": session,
            "scope": [path], "branch": branch
        }))
        .unwrap();
        start.checkout_id = Some(checkout(bound));
        db.store.work_start(&w.token, &start, unix_now()).unwrap()
    };
    let hooked = start("hooked", "src/hooked.rs", 'a', Some("fix/x")).item.id;
    let stopped = start("stopped", "src/stopped.rs", 'c', None).item.id;
    let edited = start("edited", "src/edited.rs", 'd', None).item.id;
    // Branchless Work bound to checkout E, and one with no checkout at all.
    let foreign = start("foreign", "src/foreign.rs", 'e', None).item.id;
    let mut unbound = serde_json::from_value::<WorkStart>(json!({
        "request_key": "unbound", "title": "Unbound Work", "session": "unbound",
        "scope": ["src/unbound.rs"]
    }))
    .unwrap();
    unbound.checkout_id = None;
    let unbound = db
        .store
        .work_start(&w.token, &unbound, unix_now())
        .unwrap()
        .item
        .id;

    let objects = TempDir::new().unwrap();
    let state = HubState::new(
        db.store.clone(),
        Arc::new(LocalBackend::open(objects.path()).unwrap()),
    );
    // Only the server runs on the runtime: the PostgreSQL store cannot be called from inside one.
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    runtime.spawn(async move { axum::serve(listener, router(state)).await });
    let hook = |session: &str, event: &str, from: char, branch: &str, path: &str| {
        let body = json!({
            "hook_event_name": event, "session_id": session, "asked_nothing": true,
            "tool_name": "Edit", "tool_input": {"file_path": path}
        });
        let request = reqwest::Client::new()
            .post(format!("{base}/v1/hub/hook/claude?repo={REPO}"))
            .bearer_auth(&w.secret)
            .header("content-type", "application/json")
            .header(HOOK_MODE_HEADER, "silent")
            .header(BRANCH_HEADER, branch)
            .header(CHECKOUT_HEADER, checkout(from))
            .body(body.to_string());
        runtime.block_on(async { request.send().await.unwrap().error_for_status().unwrap() });
    };
    let item = |id: &str| {
        db.store
            .work_get(&w.token, id, unix_now())
            .unwrap()
            .unwrap()
    };

    // Bound to checkout A; the session's root checkout B is on another branch.
    let bound = item(&hooked);
    hook("hooked", "Stop", 'b', "other", "");
    assert_eq!(item(&hooked).branch.as_deref(), Some("fix/x"), "stop");
    let stop = item(&hooked);
    assert!(stop.updated_seq > bound.updated_seq, "stop checkpointed");
    hook("hooked", "PreToolUse", 'a', "other", "src/more.rs");
    let after = item(&hooked);
    assert!(after.updated_seq > stop.updated_seq, "edit recorded");
    assert!(
        after.scope.contains(&"src/more.rs".to_owned()),
        "the edit was claimed"
    );
    assert_eq!(after.branch.as_deref(), Some("fix/x"), "edit");

    hook("stopped", "Stop", 'c', "fix/stop", "");
    assert_eq!(item(&stopped).branch.as_deref(), Some("fix/stop"));
    hook("edited", "PreToolUse", 'd', "fix/edit", "src/new.rs");
    assert_eq!(item(&edited).branch.as_deref(), Some("fix/edit"));

    // A hook from another checkout of the repository never names a branch for a Work bound to
    // a different checkout, or to none (the root checkout's `main` was recorded this way).
    hook("foreign", "Stop", 'b', "main", "");
    assert_eq!(item(&foreign).branch, None, "stop from another checkout");
    hook("unbound", "Stop", 'b', "main", "");
    assert_eq!(
        item(&unbound).branch,
        None,
        "stop with no recorded checkout"
    );

    db.store
        .record_catchup_merge(&scope(), &merge_row(42, "fix/x", true), unix_now() + 6)
        .unwrap();
    // Past the hook session's life, which keeps a claim fresh, and then the claim's.
    let at = lapsed() + SESSION_TTL_SECONDS;
    assert!(complete(db, &w, at).contains(&hooked));
    let done = db.store.work_get(&w.token, &hooked, at).unwrap().unwrap();
    assert_eq!(done.state, WorkState::Finished);
    assert_eq!(done.branch.as_deref(), Some("fix/x"));
    let owner = db.store.user_by_id(&w.owner).unwrap().unwrap();
    let reader = WorkLifecycleReader::Person {
        owner: &owner,
        repository: REPO,
        repository_id: REPO_ID,
    };
    let overview = db
        .store
        .work_operational(&reader, &OperationalSelect::One(&hooked), at)
        .unwrap();
    assert_eq!(
        overview.work[0].outcome.provenance,
        OutcomeProvenance::HubObservedMerge
    );
    let last = db
        .store
        .events_after(0, 1000)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "work_transition" && e.subject == hooked)
        .map(|e| serde_json::from_str::<Value>(&e.data).unwrap())
        .next_back()
        .unwrap();
    assert!(last["reason"].as_str().unwrap().contains("#42"), "{last}");
}

/// The Work's row in the shared status read at `at`.
fn status_row(db: &Db, w: &World, at: i64) -> StatusWork {
    let principal = db
        .store
        .authenticate(&agent_token_digest(&w.secret).unwrap(), at)
        .unwrap()
        .unwrap();
    actionable_status::read(&*db.store, &Observations::default(), &principal, at)
        .unwrap()
        .work
        .into_iter()
        .find(|row| row.work_id == w.work)
        .unwrap()
}

/// The reason and action of the Work's reassessment row.
#[track_caller]
fn reassessed(db: &Db, w: &World, at: i64) -> (String, String) {
    let row = status_row(db, w, at);
    assert_eq!(row.state, StatusState::ReassessmentNeeded, "{}", row.action);
    let reason = row
        .reassessment_reason
        .unwrap_or_else(|| panic!("no reason: {}", row.action));
    (reason, row.action)
}

fn a_reassessment_row_says_why_the_hub_did_not_complete(db_with: impl Fn() -> Db) {
    // Read per use: a slow store must not leave the time behind the Work it reads.
    let live = || unix_now() + 10;

    // An unmerged second branch is named, and the merged one is not.
    let db = db_with();
    let w = world(&db, Some(completed_by(41)));
    set_branches(&db, &w, &["feature/m", "feature/n"]);
    let (reason, _) = reassessed(&db, &w, lapsed());
    assert!(reason.contains("feature/n"), "{reason}");
    assert!(!reason.contains("feature/m"), "{reason}");

    // While its lead is live the Work stays active, and still says which branch it waits on.
    let row = status_row(&db, &w, live());
    assert_eq!(row.state, StatusState::Active);
    let reason = row.reassessment_reason.as_deref().expect("reason");
    assert!(reason.contains("feature/n"), "{reason}");
    assert!(!reason.contains("feature/m"), "{reason}");
    assert!(row.action.contains("every listed branch"), "{}", row.action);

    // "Part of": the open issue is named, with whether the lead is still live, and the action
    // names the only way the Hub still ends it.
    let db = db_with();
    let w = world(
        &db,
        Some(closure(IssueState::Open, CloseReason::Other, None)),
    );
    let (reason, action) = reassessed(&db, &w, live());
    assert!(reason.contains("Issue #7 is still open"), "{reason}");
    assert!(reason.contains("lead is still live"), "{reason}");
    assert!(action.contains("two quiet weeks"), "{action}");
    let (reason, _) = reassessed(&db, &w, lapsed());
    assert!(!reason.contains("lead is still live"), "{reason}");

    for (stored, expected) in [
        (
            Some(completed_by(42)),
            "Issue #7 was closed by pull request #42, not #41",
        ),
        (
            Some(closure(
                IssueState::Closed,
                CloseReason::NotPlanned,
                Some(41),
            )),
            "Issue #7 was closed but not as completed",
        ),
        (None, "has not read whether issue #7 is closed"),
        (
            Some(completed_by(41)),
            "Pull request #41 merged; the Hub has not completed it",
        ),
    ] {
        let db = db_with();
        let w = world(&db, stored);
        let (reason, _) = reassessed(&db, &w, live());
        assert!(reason.contains(expected), "{expected}: {reason}");
    }

    // A close the Hub has not read is read on the next sync: no two-week wait is claimed.
    let db = db_with();
    let w = world(&db, None);
    let (_, action) = reassessed(&db, &w, live());
    assert!(action.contains("on its next sync"), "{action}");
    assert!(!action.contains("two quiet weeks"), "{action}");

    // The right number in another or an unknown repository is not this Work's close.
    for closer_repository_id in [Some(REPO_ID + 1), None] {
        let db = db_with();
        let stored = IssueClosure {
            closer_repository_id,
            ..completed_by(41)
        };
        let w = world(&db, Some(stored));
        let (reason, _) = reassessed(&db, &w, live());
        assert!(reason.contains("different or unconfirmed"), "{reason}");
    }

    // The status text the CLI, MCP and Slack show carries the reason.
    let db = db_with();
    let open = closure(IssueState::Open, CloseReason::Other, None);
    let w = world(&db, Some(open));
    let at = live();
    let principal = db
        .store
        .authenticate(&agent_token_digest(&w.secret).unwrap(), at)
        .unwrap()
        .unwrap();
    let status =
        actionable_status::read(&*db.store, &Observations::default(), &principal, at).unwrap();
    let text = actionable_status::render_text(&status);
    assert!(text.contains("Issue #7 is still open"), "{text}");

    // A close by hand completes by the issue's close, not by the merge.
    let db = db_with();
    let w = world(
        &db,
        Some(closed_by_hand(CloseReason::Completed, unix_now() + 60)),
    );
    let (_, action) = reassessed(&db, &w, live());
    assert!(action.contains("on the issue's close"), "{action}");

    // Completed once and reopened: the Hub says it will not do it again.
    let db = db_with();
    let w = world(&db, Some(completed_by(41)));
    assert_eq!(complete(&db, &w, live()), vec![w.work.clone()]);
    reopen(&db, &w, live());
    let (reason, action) = reassessed(&db, &w, lapsed());
    assert!(reason.contains("completed it once"), "{reason}");
    assert!(action.contains("will not complete it again"), "{action}");

    // Released by the policy and resumed.
    let db = db_with();
    let w = world(&db, Some(completed_by(41)));
    set_merged_release(&*db.store, "github.com", REPO_ID, true, &w.owner).unwrap();
    assert_eq!(release(&db, &w), vec![w.work.clone()]);
    resume(&db, &w);
    let (reason, _) = reassessed(&db, &w, lapsed());
    assert!(
        reason.contains("resumed after the automatic release"),
        "{reason}"
    );
    // It stays the reason with another branch unmerged: the Hub still will not complete it.
    set_branches(&db, &w, &["feature/m", "feature/n"]);
    let (reason, _) = reassessed(&db, &w, lapsed());
    assert!(
        reason.contains("resumed after the automatic release"),
        "{reason}"
    );
    // Live, the Work stays active and the Hub still does not promise to complete it.
    let row = status_row(&db, &w, live());
    assert_eq!(row.state, StatusState::Active);
    let reason = row.reassessment_reason.as_deref().expect("reason");
    assert!(
        reason.contains("resumed after the automatic release"),
        "{reason}"
    );
    assert!(!row.action.contains("completes it once"), "{}", row.action);

    // A quiet claim on a branch with no pull request; while the lead is there, no reason at all.
    let db = db_with();
    let w = world(&db, None);
    set_branches(&db, &w, &["feature/z"]);
    let row = status_row(&db, &w, live());
    assert_eq!(row.state, StatusState::Active);
    assert!(
        serde_json::to_value(&row)
            .unwrap()
            .get("reassessment_reason")
            .is_none()
    );
    let (reason, _) = reassessed(&db, &w, lapsed());
    assert!(reason.contains("no pull request"), "{reason}");
}

#[test]
fn sqlite_a_reassessment_row_says_why_the_hub_did_not_complete() {
    a_reassessment_row_says_why_the_hub_did_not_complete(Db::sqlite);
}

#[test]
fn postgres_a_reassessment_row_says_why_the_hub_did_not_complete() {
    if Db::postgres().is_none() {
        return;
    }
    a_reassessment_row_says_why_the_hub_did_not_complete(|| Db::postgres().unwrap());
}

#[test]
fn sqlite_hooks_never_replace_a_recorded_branch() {
    hooks_never_replace_a_recorded_branch(&Db::sqlite());
}

#[test]
fn postgres_hooks_never_replace_a_recorded_branch() {
    let Some(db) = Db::postgres() else {
        return;
    };
    hooks_never_replace_a_recorded_branch(&db);
}
