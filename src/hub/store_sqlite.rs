use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, ToSql, Transaction, TransactionBehavior, params};
use serde_json::json;

use crate::change_record::{
    ActionFinishV1, ActionMutationReceiptV1, ActionStartV1, ArtifactRefV1, CaptureBatchV1,
    CapturedEventKindV1, CapturedEventV1, ChangeRecordSummaryV1, ConversationEntryV1,
    IngestReceiptV1, MAX_CONVERSATION_PAGE_ENTRIES, MAX_PROJECTED_SESSION_SETUPS, RetentionClassV1,
    SessionSetupV1, parse_conversation_cursor,
};

use super::capacity::{self, CapacityLimit, CapacityRefusal, CapacityRepository};
use super::catchup::{
    BranchMerge, BranchMergeRows, CATCHUP_AGENT_DELIVERY_CAPACITY_BYTES,
    CATCHUP_AGENT_TOKEN_DELIVERY_CAPACITY_BYTES, CATCHUP_DELIVERY_CAPACITY_BYTES,
    CATCHUP_PREVIEW_LIMIT, CatchupAck, CatchupAckResult, CatchupAckStatus,
    CatchupCoordinationEvent, CatchupMergeObservation, CatchupMergeSource, CatchupOwnerNotice,
    CatchupPage, CatchupPageWindow, CatchupPreview, CatchupPreviewQuery, CatchupPublicationRepair,
    CatchupPublicationRepairResult, CatchupQuery, CatchupRepositoryScope, CatchupRetention,
    CatchupSourceCoverage, CatchupSourceStatus, CatchupWorkEvent, HUMAN_SUBSCRIBER,
    MAX_ACTIVE_AGENT_DELIVERIES, MAX_ACTIVE_AGENT_DELIVERIES_PER_TOKEN,
    MAX_ACTIVE_CATCHUP_DELIVERIES, MAX_ACTIVE_HUMAN_DELIVERIES, MAX_CATCHUP_MERGE_BYTES,
    MAX_CATCHUP_MERGE_ROWS, MAX_CATCHUP_OWNER_NOTICES, MAX_CATCHUP_PAGE_PAYLOAD_BYTES,
    NewCatchupMerge, RecentMergeRow, TrackedPublicationMergeInput, coverage_name, parse_coverage,
    parse_source, repository_namespace, source_name, tracked_publication_merge,
};
use super::change_record::{
    ConversationAudience, SessionStatsV1, SharedBodyAccess, SharedBodyRow, SharedBodyState,
    StoredActionV1, StoredDecisionV1, project as project_change_record,
};
use super::connection::{
    CONNECTION_SELECT, ConnectedRepository, Connection as ForgeConnection, DELIVERY_KEEP_SECONDS,
    ForgeCheck, ForgeCheckReserve, MergeGroup, NewConnection, NewForgeCheck, NewMergeGroup,
    Observation, Observed, Outbound, REPOSITORY_SELECT, RepositoryTransfer, gone_event,
    is_lower_hex, observation_kinds, publication_mid_write, validate_check_key,
    validate_check_phase, validate_group_note, validate_observation, validate_repository_row,
    validate_status,
};
use super::coordination::{
    CoordinationAck, CoordinationAcknowledgement, CoordinationAgent, CoordinationInbox,
    CoordinationInboxQuery, CoordinationListQuery, CoordinationProposal, CoordinationReply,
    CoordinationRequest, CoordinationResolve, CoordinationResponse, CoordinationResponseKind,
    CoordinationStatus, CoordinationTarget, CoordinationWithdraw, MAX_ACTIVE_COORDINATION_REQUESTS,
    MAX_ACTIVE_COORDINATION_REQUESTS_PER_OWNER, MAX_ACTIVE_COORDINATION_REQUESTS_PER_TOKEN,
    MAX_COORDINATION_REASONS_PER_TARGET, MAX_COORDINATION_UPDATES,
    MAX_PROJECTED_COORDINATION_UPDATES, MAX_RELEASE_EVENTS, MAX_RELEASED_PATHS, RequestedPathsHold,
    helper_join_editable, join_uncovered, parse_response_kind, parse_status, response_kind_name,
    status_name, with_released, with_via,
};
use super::device::{
    DEVICE_IDLE_SECONDS, DEVICE_TOUCH_SECONDS, Device, DevicePrincipal, MAX_DEVICES, MAX_REFUSALS,
    REFUSAL_SECONDS, Refusal, RepositoryUsage, validate_device_name,
};
use super::external_runs::{
    EXTERNAL_RUN_COLUMNS, ExternalKind, ExternalObserved, ExternalOutcome, ExternalRun,
    ExternalSource, supersedes,
};
use super::handoff::{
    Answered, Asked, HandoffNote, HandoffParty, HandoffView, MAX_OPEN, PER_TOUCH, Request,
    SessionRef, Verdict, Via, answer_kind, clean_note, cutoff, file_key, grant_call, judge,
    remaining, still_holds, view_state,
};
use super::insights::{
    CostGroup, HistoryPoint, InsightCursor, InsightInput, InsightPage, InsightQuery, MAX_HISTORY,
    MAX_OBSERVATIONS, MAX_PUBLICATIONS, PublicationEvidence, RecordedCheck, TokenGroup,
    UsageReceipt, UsageRecord, UsageReport, UsageReportPage, UsageReportQuery, UsageSummary,
    WorkInsight,
};
use super::intent::{
    Announced, Existing, INTENT_SELECT, Intent, NewIntent, Overlap, Plan, Who, announced,
    display_all, finish, notice_events, plan, probe_set, validate_ttl,
};
use super::lead_credential::{KIND, LeadAccess, apply_carry, carry_notice, lead_access};
use super::notices::{
    DependencyNoticeAck, DependencyRefresh, NewOwnerNotice, NoticeAcknowledgement, NoticeOffer,
    NoticeOfferRequest, NoticeReceipt, NoticeRefreshPage, NoticeTransportReport, OwnerNotice,
    OwnerNoticeDeliveryProof, OwnerNoticePage, OwnerNoticeRecipientStatus,
};
use super::pickup::Pickup;
use super::promise::{
    PromiseAdoptV1, PromiseChangeAuthority, PromiseChangeV1, PromiseCreateV1,
    PromiseCurrentAdmissionsV1, PromiseHistoryPageV1, PromiseInputPageV1, PromiseInputReceiptV1,
    PromiseInputV1, PromiseInputViewV1, PromisePageV1, PromiseReceiptV1,
    PromiseRepositoryAdmissionV1, PromiseStateV1, PromiseVersionKindV1, PromiseVersionV1,
    PromiseViewV1, admissions_current, current_admission, decode_current_scope, decode_input_view,
    decode_lifetime_scope, decode_version, encode as encode_promise, encoded_admissions_authorized,
    ensure_admissions_digest, extend_lifetime, operation_fingerprint,
    payload_admissions_authorized, scope_authorized, valid_promise_id, valid_promise_input_id,
};
use super::publish::{
    Create, MAX_UNFINISHED, NewPublication, PUBLICATION_SELECT, Publication, PublicationSearch,
    SEARCH_SCAN_ROWS, Update,
};
use super::session::{
    Checked, DEFAULT_SESSION, NOTICES_PER_TOUCH, Row, SESSION_TTL_SECONDS, STALE_SESSION_SECONDS,
    SessionCall, SessionEnd, Touched, check, check_name, expiry_cause, guard, held,
    plan as plan_touch,
};
use super::session_lifecycle::{
    LifecycleEnd, LifecycleEndResult, LifecycleRegister, LifecycleView,
};
use super::skills::{EvidenceRow, RunHead, SkillAdoption};
use super::store::{
    ACTIVITY_KINDS, ActivityEvent, AgentToken, BROWSER_SESSION_MAX_SECONDS, Event, ForgeIdentity,
    HubEvent, LIST_LIMIT, LOCAL_CI_SELECT, LocalCiDevice, LocalCiDeviceWrite, LocalCiPlan,
    LocalCiRefusal, LocalCiRequest, LocalCiRow, MAX_BROWSER_SESSIONS, NAMED_MIGRATIONS,
    NewAgentToken, Principal, PromiseInputScope, RenameRepair, SESSION_START_RETAIN_SECONDS,
    SESSION_STARTS_MAX, SLIDE_STEP_SECONDS, SessionView, Store, TokenDigest, User,
    check_session_start, event_limit, like_pattern, local_ci_label, lower_hex_of, new_id,
    owner_session, pending, plan_local_ci_change, plan_local_ci_enroll, plan_named,
    repository_scope, search_number, session_key, unix_now, validate_display_name, validate_login,
};
use super::why::{self, WhyAnswer, WhyPullRequest, WhyRelation, WhySubject};
use super::work::{
    AUTO_PAUSE_SUMMARY, Briefing, BriefingAck, BriefingQuery, Checkpoint, CheckpointReceipt,
    ClaimStatus, MAX_BRIEFING_BYTES, ReclaimedHold, SourceRef, WORK_DELIVERY_RESERVATION_BYTES,
    WORK_PAYLOAD_CAPACITY_BYTES, WorkCheckpoint, WorkCheckpointResult, WorkCompaction,
    WorkConflictKind, WorkEnded, WorkEvent, WorkItem, WorkOutcome, WorkOutcomeKind, WorkOverview,
    WorkOverviewQuery, WorkParticipant, WorkReader, WorkRepositoryScope, WorkRole, WorkScopeCheck,
    WorkScopeOverlap, WorkSearchItem, WorkSearchPage, WorkSource, WorkStart, WorkStartConflict,
    WorkStartResult, WorkState, WorkWho, check_work_delivery_page, check_work_payload_capacity,
    claim_status, delivery_cuts, fit_json_budget, normalized_scope, scope_overlap_reasons,
    uncovered_scope, work_overlap_pairs, work_payload_row_bytes,
};
use super::work_lifecycle::{
    CallPhase, IN_FLIGHT_CAP_SECONDS, LEASE_SECONDS, Lease, OperationalRow, OutcomeFact,
    RENEW_INTERVAL_SECONDS, RenewalCoverage, Unheld, lapsed_refusal_text, lapsed_unheld_text,
    lease_seconds, operational_page, reclaimed_hold,
};
use super::work_links::{
    self, WorkPrLink, WorkPrLinkQuery, WorkPrLinkResult, WorkPrLinkUpdate, WorkPrLinkView,
};
use super::work_preflight::{WorkPreflightResult, WorkPreflightStatus};
use super::work_reconciliation::{
    self as declarations, WorkDeclarations, WorkDeclarationsResult, WorkDeclarationsUpdate,
    WorkDeclarationsView,
};
use super::work_recovery::{
    MAX_RECOVERY_LISTED, ParticipantMark, RecoveryFacts, RecoveryRead, RecoveryRow, RecoveryViewer,
};
use super::work_transition::{
    self, MAX_TOKEN_WORK_SCOPES, OperationalOverviewV1, OperationalSelect, WorkLifecycleReader,
    WorkTransitionActor, WorkTransitionRequest, WorkTransitionResult,
};
use super::{HubError, Result, store_sql};
use crate::local_ci::DeviceAuthorization;

use self::catchup::{
    CATCHUP_MERGE_COLUMNS, catchup_repository_key, sqlite_catchup_merge, sqlite_catchup_merge_row,
    sqlite_clear_publication_failure, sqlite_publication_catchup_merge,
    sqlite_record_catchup_merge, sqlite_record_publication_failure,
    sqlite_refresh_publication_coverage, sqlite_try_backfill_catchup_publications,
};
use self::coordination_requests::{
    bind_coordination_request, coordination_event, coordination_is_requester, coordination_lead,
    coordination_payload_bytes, coordination_request_at, create_coordination_request,
    retarget_coordination_requests, save_coordination_version,
};
use self::events::append;
use self::metrics::{contested_in, contested_settle, duplicate_start_in, settled_work_sql};
use self::pickups::pickup_in;
use self::publications::publication_by_id;
use self::session_intents::{
    end_session_in, other_eligible_scopes, release_in, release_session_intent,
    session_eligible_elsewhere, session_name, trim_intent, trim_session_intents,
};
use self::work_leases::{
    lapse_notice, lapse_reservations, lapsed_at, lapsed_hold_refusal, lapsed_overlapping,
    lease_lapsed, renew_leases, session_tool_call, set_work_basis, set_work_reservation,
    work_holds_reservation, work_reservation_basis, work_scope_overlaps,
};
use self::work_lifecycle::{
    checkpoint_overlap_in, release_work_holds, start_overlap_in, work_checkpoint_in,
    work_transition_in,
};
use self::work_queries::{
    declaration_view, lead_title, paused_for_session, project_claim, project_claims,
    reconciliation_evidence, reconciliation_read, relation_targets, replace_relations,
    resolve_work, scoped_work, unfinished_for_session,
};
use self::work_storage::{
    adjust_work_payload_capacity, carry_lead_credential, charge_work_payload,
    identified_lead_notes, record_decision, record_work_payload_delta, save_work_version,
    stored_work_item_bytes, work_event, work_event_high_water, work_event_payload_bytes,
    work_payload_bytes, work_retention_floors, work_transition_payload_bytes,
};

mod accounts;
mod catchup;
mod change_records;
mod coordination_requests;
mod devices;
mod dispatch;
mod events;
mod forge_sync;
mod memory;
mod metrics;
mod native_question_coverage;
mod notices;
mod pickups;
mod preflight;
mod promises;
mod publications;
mod receipts;
mod repository_rename;
mod session_intents;
mod session_lifecycle;
mod settings;
mod skills;
mod validation_evidence;
mod work_dependencies;
mod work_intent;
mod work_leases;
mod work_lifecycle;
mod work_overlap;
mod work_queries;
mod work_storage;

fn require_clear_preflight(
    who: &WorkWho,
    start: &WorkStart,
    result: &WorkPreflightResult,
) -> Result<()> {
    if start.preflight.is_none()
        || (result.status == WorkPreflightStatus::ClearWithinCheckedWindow && result.complete)
    {
        return Ok(());
    }
    let own_explicit_resume = result.subject_match.as_ref().is_some_and(|item| {
        start.role == WorkRole::Lead
            && start.work_id.as_deref() == Some(item.id.as_str())
            && item.lead_token == who.token
            && ((item.lead_session == start.session && start.takeover_generation.is_none())
                || (item.state == WorkState::Paused
                    && start.takeover_generation == Some(item.generation)))
    });
    if own_explicit_resume {
        Ok(())
    } else {
        Err(HubError::WorkPreflight(Box::new(result.clone())))
    }
}

// Keep the bounded target identity set outermost and seek both expression-index keys.
// DISTINCT prevents compatible own reports from multiplying membership; the outer cap
// needs no sort because complete sets are normalized and incomplete sets fail closed.
const VALUE_MEMBERSHIP_SQL: &str = r#"WITH target_reports AS MATERIALIZED (
SELECT own.model_provider AS model_provider,json_extract(own.request,'$.provider_request_id') AS request_id
FROM hub_work_model_usage own JOIN hub_work_items subject ON subject.id=own.work
WHERE subject.provider=?1 AND subject.host=?2 AND subject.repository=?3 AND subject.repository_id IS ?4
AND own.work=?5 AND own.received_at>=?6 AND own.received_at<=?7
AND json_extract(own.request,'$.measurement_scope')='request'
AND json_extract(own.request,'$.provider_request_id') IS NOT NULL
ORDER BY own.received_at DESC,own.observation_id DESC LIMIT ?9
),target_ids AS MATERIALIZED(SELECT DISTINCT model_provider,request_id FROM target_reports)
SELECT u.work,u.model_provider,json_extract(u.request,'$.provider_request_id')
FROM target_ids ids
CROSS JOIN hub_work_model_usage u INDEXED BY hub_value_request_identity
CROSS JOIN hub_work_items w
WHERE u.model_provider=ids.model_provider AND json_extract(u.request,'$.provider_request_id')=ids.request_id
AND w.id=u.work AND w.provider=?1 AND w.host=?2 AND w.repository=?3 AND w.repository_id IS ?4
LIMIT ?8"#;

// shortcut: one serialized connection, no pool; upgrade when hub load needs concurrent DB work
pub(super) struct SqliteStore {
    conn: Mutex<Connection>,
}

impl SqliteStore {
    /// Creates the file (mode 0600 on unix) if absent; the parent directory must exist.
    pub(super) fn open(path: &Path) -> Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // SQLite gives the -wal and -shm files the database file's mode.
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(path)?;
        }
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        enable_wal(&conn)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        migrate(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// An existing, current database only: never created or migrated here (see
    /// [`super::store::open_existing`]).
    pub(super) fn open_existing(path: &Path) -> Result<Self> {
        let not_current = || HubError::Invalid(super::store::NOT_CURRENT.into());
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(|_| not_current())?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let versions = conn
            .prepare("SELECT version FROM hub_schema_migrations")
            .map_err(|_| not_current())?
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<Vec<i64>, _>>()?;
        let names = conn
            .prepare("SELECT name FROM hub_named_migrations")
            .map_err(|_| not_current())?
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<Vec<String>, _>>()?;
        super::store::ensure_current(&versions, &names)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_disabled(&self, actor: Option<&str>, user: &str, disabled: bool) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE hub_users SET disabled = ?2 WHERE id = ?1 AND disabled <> ?2",
            params![user, disabled],
        )?;
        if changed > 0 {
            append(&tx, &Event::user_toggled(user, disabled, actor)?)?;
        } else if tx
            .query_row("SELECT 1 FROM hub_users WHERE id = ?1", [user], |_| Ok(()))
            .optional()?
            .is_none()
        {
            return Err(HubError::Invalid("unknown user".into()));
        }
        // Enabling someone again must not bring back a browser they were signed in on.
        if disabled {
            tx.execute("DELETE FROM hub_browser_sessions WHERE owner = ?1", [user])?;
        }
        Ok(tx.commit()?)
    }

    fn revoke(&self, owner: Option<&str>, token: &str) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE hub_agent_tokens SET revoked = 1
             WHERE id = ?1 AND revoked = 0 AND (?2 IS NULL OR owner = ?2)",
            params![token, owner],
        )?;
        if changed > 0 {
            append(&tx, &Event::token_revoked(token, owner)?)?;
        }
        tx.commit()?;
        Ok(changed > 0)
    }
}

/// The busy timeout does not cover the exclusive lock that switching to WAL
/// needs, so hubs starting together on a new file retry briefly.
fn enable_wal(conn: &Connection) -> Result<()> {
    for _ in 0..50 {
        match conn.pragma_update(None, "journal_mode", "WAL") {
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.code == rusqlite::ErrorCode::DatabaseBusy =>
            {
                std::thread::sleep(Duration::from_millis(100));
            }
            result => return Ok(result?),
        }
    }
    Err(HubError::Unavailable("database is locked".into()))
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS hub_schema_migrations (
            version INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL)",
    )?;
    let applied = tx
        .prepare("SELECT version FROM hub_schema_migrations")?
        .query_map([], |row| row.get(0))?
        .collect::<std::result::Result<Vec<i64>, _>>()?;
    for migration in pending(&applied)? {
        tx.execute_batch(migration.sqlite)?;
        tx.execute(
            "INSERT INTO hub_schema_migrations (version, applied_at) VALUES (?1, ?2)",
            params![migration.version, unix_now()],
        )?;
    }
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS hub_named_migrations (
            name TEXT PRIMARY KEY, applied_at INTEGER NOT NULL)",
    )?;
    let applied_names: Vec<String> = tx
        .prepare("SELECT name FROM hub_named_migrations")?
        .query_map([], |row| row.get(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let applied_refs: Vec<&str> = applied_names.iter().map(String::as_str).collect();
    for migration in plan_named(NAMED_MIGRATIONS, &applied_refs)? {
        tx.execute_batch(migration.sqlite)?;
        tx.execute(
            "INSERT INTO hub_named_migrations (name, applied_at) VALUES (?1, ?2)",
            params![migration.name, unix_now()],
        )?;
    }
    Ok(tx.commit()?)
}

fn planning_for(
    tx: &Transaction<'_>,
    who: &WorkWho,
    now: i64,
) -> Result<super::planned_issues::PlannedIssuesView> {
    let snapshot: Option<String> = tx.query_row(
        "SELECT o.data FROM hub_repositories r JOIN hub_connections c ON c.id=r.connection
         JOIN hub_observations o ON o.repository=r.id AND o.kind='planned_issues' AND o.key='_snapshot' AND o.deleted=0
         WHERE c.provider=?1 AND r.host=?2 AND r.repository_id IS ?3 LIMIT 1",
        params![who.owner.identity.provider, who.owner.identity.host, who.repository_id], |row| row.get(0)).optional()?;
    let rows = tx.prepare(
        "SELECT id, CASE WHEN source_provider=provider AND source_host=host AND source_repository=repository THEN source_issue ELSE NULL END,
         json_extract(snapshot,'$.issue_link') FROM hub_work_items
         WHERE provider=?1 AND host=?2 AND repository_id IS ?3 AND (?3 IS NOT NULL OR repository=?4)
         ORDER BY id LIMIT 1001")?
        .query_map(params![who.owner.identity.provider,who.owner.identity.host,who.repository_id,who.repository],
            |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)))?
        .collect::<std::result::Result<Vec<_>,_>>()?;
    Ok(super::planned_issues::project(
        who,
        snapshot.as_deref(),
        rows,
        now,
    ))
}

fn work_who(tx: &Transaction<'_>, token: &str, now: i64) -> Result<WorkWho> {
    tx.query_row(
        "SELECT t.repository, t.repository_id, t.name, t.read_only,
                u.id, u.provider, u.host, u.forge_user_id, u.login
         FROM hub_agent_tokens t JOIN hub_users u ON u.id = t.owner
         WHERE t.id = ?1 AND t.revoked = 0 AND t.expires_at > ?2 AND u.disabled = 0 AND NOT EXISTS (
                 SELECT 1 FROM hub_repositories r JOIN hub_connections c ON c.id = r.connection
                 WHERE c.provider = u.provider AND r.host = u.host
                   AND r.repository_id = t.repository_id AND r.full_name <> t.repository
             )",
        params![token, now],
        |row| {
            Ok(WorkWho {
                token: token.to_owned(),
                repository: row.get(0)?,
                repository_id: row.get(1)?,
                agent: row.get(2)?,
                read_only: row.get(3)?,
                owner: User {
                    id: row.get(4)?,
                    identity: ForgeIdentity {
                        provider: row.get(5)?,
                        host: row.get(6)?,
                        user_id: row.get(7)?,
                    },
                    login: row.get(8)?,
                    name: None,
                    disabled: false,
                },
            })
        },
    )
    .map_err(|error| match error {
        rusqlite::Error::QueryReturnedNoRows => HubError::Unauthorized,
        error => error.into(),
    })
}

/// Whether `token` still passes the check every agent call makes: not revoked or expired, and its
/// owner enabled.
fn agent_can_act(tx: &Transaction<'_>, token: &str, now: i64) -> Result<bool> {
    match work_who(tx, token, now) {
        Ok(_) => Ok(true),
        Err(HubError::Unauthorized) => Ok(false),
        Err(error) => Err(error),
    }
}

fn role_name(role: WorkRole) -> &'static str {
    match role {
        WorkRole::Lead => "lead",
        WorkRole::Helper => "helper",
        WorkRole::Reviewer => "reviewer",
    }
}

fn state_name(state: WorkState) -> &'static str {
    match state {
        WorkState::Active => "active",
        WorkState::Blocked => "blocked",
        WorkState::Paused => "paused",
        WorkState::Finished => "finished",
        WorkState::Handover => "handover",
    }
}

fn json_string<T: serde::Serialize>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(|error| HubError::Unavailable(error.to_string()))
}

fn json_value<T: serde::de::DeserializeOwned>(value: &str) -> Result<T> {
    serde_json::from_str(value).map_err(|error| HubError::Unavailable(error.to_string()))
}

fn enum_name<T: serde::Serialize>(value: &T) -> Result<String> {
    let value = json_string(value)?;
    Ok(value.trim_matches('"').to_owned())
}

/// Rechecks inside the write transaction that the token is still usable.
fn active_token(tx: &Transaction<'_>, token: &str, now: i64) -> Result<Who> {
    let (mut who, repository_id) = tx
        .query_row(
            "SELECT t.repository, t.name, u.id, u.provider, u.host, u.forge_user_id, u.login,
                    t.repository_id
             FROM hub_agent_tokens t JOIN hub_users u ON u.id = t.owner
             WHERE t.id = ?1 AND t.revoked = 0 AND t.expires_at > ?2 AND u.disabled = 0",
            params![token, now],
            |row| {
                let who = Who {
                    token: token.to_owned(),
                    repository: row.get(0)?,
                    scope: String::new(),
                    agent: row.get(1)?,
                    owner: User {
                        id: row.get(2)?,
                        identity: ForgeIdentity {
                            provider: row.get(3)?,
                            host: row.get(4)?,
                            user_id: row.get(5)?,
                        },
                        login: row.get(6)?,
                        name: None,
                        disabled: false,
                    },
                };
                Ok((who, row.get::<_, Option<i64>>(7)?))
            },
        )
        .optional()?
        .ok_or(HubError::Unauthorized)?;
    who.scope = resolved_scope(tx, &who.owner.identity.host, &who.repository, repository_id)?;
    Ok(who)
}

/// The scope a caller's repository rows are kept under, as [`super::store::principal_scope`]
/// finds it: without a repository id, the id of the repository connected under the name.
fn resolved_scope(
    tx: &Connection,
    host: &str,
    repository: &str,
    repository_id: Option<i64>,
) -> Result<String> {
    let repository_id = match repository_id {
        Some(id) => Some(id),
        None => tx
            .query_row(
                "SELECT repository_id FROM hub_repositories
                 WHERE host = ?1 AND lower(full_name) = lower(?2) ORDER BY created_at, id LIMIT 1",
                params![host, repository],
                |row| row.get(0),
            )
            .optional()?,
    };
    Ok(repository_scope(host, repository, repository_id))
}

/// See [`super::store::ADOPT_NAME_SCOPE`]; run when `repo` is connected or renamed.
/// Moves Work recorded under `previous` to the repository's new name. The rename
/// itself must not depend on it: a collision, a size over the online ceiling or any
/// other failure rolls back only this repair, leaving the Work under the old name for
/// `work repair-repository`. Every query runs inside the savepoint, and the outcome is
/// returned for the `repository_renamed` event.
fn repair_renamed_work(
    tx: &Transaction<'_>,
    connection: &str,
    repo: &ConnectedRepository,
    previous: String,
) -> RenameRepair {
    let attempt = || -> Result<RenameRepair> {
        tx.execute_batch("SAVEPOINT rename_repair")?;
        let inner = || -> Result<RenameRepair> {
            let provider: String = tx.query_row(
                "SELECT provider FROM hub_connections WHERE id = ?1",
                [connection],
                |row| row.get(0),
            )?;
            let rows: i64 = tx.query_row(
                "SELECT (SELECT COUNT(*) FROM hub_work_items
                         WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id = ?4)
                      + (SELECT COUNT(*) FROM hub_coordination_requests
                         WHERE provider = ?1 AND host = ?2 AND repository = ?3 AND repository_id = ?4)",
                params![provider, repo.host, previous, repo.repository_id],
                |row| row.get(0),
            )?;
            if rows == 0 {
                return Ok(RenameRepair::None);
            }
            if rows > super::store::MAX_ONLINE_RENAME_REPAIR_ROWS {
                eprintln!("hub: rename Work repair skipped: {rows} rows exceed the online ceiling");
                return Ok(RenameRepair::Skipped("too_many"));
            }
            let repair = super::work::WorkRepositoryRename {
                scope: WorkRepositoryScope {
                    provider,
                    host: repo.host.clone(),
                    repository: previous.clone(),
                    repository_id: Some(repo.repository_id),
                },
                destination: repo.full_name.clone(),
                apply: true,
            };
            match repository_rename::repair(tx, &repair, unix_now()) {
                Ok(_) => Ok(RenameRepair::Applied),
                Err(error) => {
                    eprintln!("hub: rename Work repair skipped: {error}");
                    Ok(RenameRepair::Skipped(
                        super::store::rename_repair_failure_reason(&error),
                    ))
                }
            }
        };
        let outcome = inner();
        match outcome {
            Ok(RenameRepair::Applied) => tx.execute_batch("RELEASE rename_repair")?,
            _ => tx.execute_batch("ROLLBACK TO rename_repair; RELEASE rename_repair")?,
        }
        outcome
    };
    attempt().unwrap_or_else(|error| {
        eprintln!("hub: rename Work repair not attempted: {error}");
        RenameRepair::Skipped("unavailable")
    })
}

fn adopt_name_scope(tx: &Connection, repo: &ConnectedRepository) -> Result<()> {
    let named = repository_scope(&repo.host, &repo.full_name, None);
    for statement in super::store::ADOPT_NAME_SCOPE {
        tx.execute(
            &super::store_sql::sqlite(statement),
            params![repo.repository_scope(), named],
        )?;
    }
    Ok(())
}

/// The scope a token's repository rows are kept under; `Unauthorized` for an unknown token.
fn token_scope(tx: &Connection, token: &str) -> Result<String> {
    let (host, repository, repository_id): (String, String, Option<i64>) = tx
        .query_row(
            "SELECT u.host, t.repository, t.repository_id
             FROM hub_agent_tokens t JOIN hub_users u ON u.id = t.owner WHERE t.id = ?1",
            [token],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?
        .ok_or(HubError::Unauthorized)?;
    resolved_scope(tx, &host, &repository, repository_id)
}

fn intent_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(Intent, String, Option<String>)> {
    Ok((
        Intent {
            id: row.get(0)?,
            repository: row.get(1)?,
            task: row.get(2)?,
            branch: row.get(3)?,
            base: row.get(4)?,
            machine: row.get(5)?,
            paths: Vec::new(),
            expires_at: row.get(6)?,
            created_at: row.get(14)?,
            updated_at: row.get(15)?,
            token: row.get(7)?,
            agent: row.get(8)?,
            owner: User {
                id: row.get(9)?,
                identity: ForgeIdentity {
                    provider: row.get(10)?,
                    host: row.get(11)?,
                    user_id: row.get(12)?,
                },
                login: row.get(13)?,
                name: None,
                disabled: false,
            },
            via: Vec::new(),
            session: row.get(18)?,
            started_at: row.get(19)?,
        },
        row.get(16)?,
        row.get(17)?,
    ))
}

/// Intents by id, whether or not they are live.
fn load_intents(tx: &Transaction<'_>, ids: &[String]) -> Result<Vec<Intent>> {
    let ids = serde_json::json!(ids).to_string();
    let mut statement = tx.prepare(&format!(
        "{INTENT_SELECT} WHERE i.id IN (SELECT value FROM json_each(?1))"
    ))?;
    let rows = statement
        .query_map([ids], intent_row)?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    finish(rows)
}

/// Live intents of other holders in the repository that overlap any of `keys`.
fn probe(
    tx: &Transaction<'_>,
    who: &Who,
    own: &str,
    keys: &[String],
    now: i64,
) -> Result<BTreeSet<String>> {
    let (points, ranges) = probe_set(keys);
    let mut ids = BTreeSet::new();
    let live = "repository_scope = ?1 AND intent <> ?2 AND expires_at > ?3";
    if !points.is_empty() {
        let points = serde_json::json!(points).to_string();
        let sql = format!(
            "SELECT DISTINCT intent FROM hub_intent_paths WHERE {live}
             AND key IN (SELECT value FROM json_each(?4))"
        );
        collect(tx, &sql, params![who.scope, own, now, points], &mut ids)?;
    }
    for (start, end) in ranges {
        let sql = format!(
            "SELECT DISTINCT intent FROM hub_intent_paths WHERE {live} AND key >= ?4 AND key < ?5"
        );
        let args = params![who.scope, own, now, start, end];
        collect(tx, &sql, args, &mut ids)?;
    }
    Ok(ids)
}

fn collect(
    tx: &Transaction<'_>,
    sql: &str,
    args: &[&dyn ToSql],
    ids: &mut BTreeSet<String>,
) -> Result<()> {
    let mut statement = tx.prepare_cached(sql)?;
    let mut rows = statement.query(args)?;
    while let Some(row) = rows.next()? {
        ids.insert(row.get(0)?);
    }
    Ok(())
}

/// The tokens of one repository as the forge knows it, owned by users of one host and provider.
const TOKEN_SCOPE: &str =
    "t.repository = ?1 AND t.repository_id IS ?2 AND u.host = ?3 AND u.provider = ?4";

impl SqliteStore {
    /// Read-only current work, recent decisions/completions and declared-scope overlaps for `reader`.
    fn overview_for(
        &self,
        reader: &WorkReader<'_>,
        query: &WorkOverviewQuery,
        now: i64,
    ) -> Result<WorkOverview> {
        let recent_since = query.validate(now)?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let who = reader.who(|token| work_who(&tx, token, now))?;
        let fetch_limit = i64::try_from(query.limit + 1).unwrap_or(101);
        let catchup_repository = repository_namespace(&who.repository, who.repository_id);
        let catchup_key = catchup_repository_key(who.repository_id);
        let settled = settled_work_sql("w", "w.state", "w.branch", "w.snapshot", [1, 2, 6, 7, 8]);
        // A cursor the repository does not have is refused, never read as the end of the list.
        let after_created = match &query.after {
            Some(id) => Some(
                tx.query_row(
                    "SELECT created_at FROM hub_work_items
                     WHERE id = ?1 AND provider = ?2 AND host = ?3 AND repository = ?4
                       AND repository_id IS ?5",
                    params![
                        id,
                        who.owner.identity.provider,
                        who.owner.identity.host,
                        who.repository,
                        who.repository_id
                    ],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .ok_or_else(|| HubError::Invalid("overview_after_not_found".into()))?,
            ),
            None => None,
        };
        // Newest first: when the list is cut, what is left out is the oldest unfinished Work.
        let current_rows = {
            let mut statement = tx.prepare(&format!(
                "SELECT w.snapshot, w.reservation_basis IS NOT NULL FROM hub_work_items w
                 WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3 AND w.repository_id IS ?4
                   AND w.state <> 'finished' AND (w.reservation_basis IS NOT NULL OR NOT {settled})
                   AND (?9 IS NULL OR w.created_at < ?9 OR (w.created_at = ?9 AND w.id < ?10))
                 ORDER BY w.created_at DESC, w.id DESC LIMIT ?5"
            ))?;
            statement
                .query_map(
                    params![
                        who.owner.identity.provider,
                        who.owner.identity.host,
                        who.repository,
                        who.repository_id,
                        fetch_limit,
                        catchup_repository,
                        catchup_key,
                        AUTO_PAUSE_SUMMARY,
                        after_created,
                        query.after
                    ],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        let settled_count: i64 = tx.query_row(
            &format!(
                "SELECT COUNT(*) FROM hub_work_items w
                 WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3 AND w.repository_id IS ?4
                   AND w.state <> 'finished' AND w.reservation_basis IS NULL AND {settled}"
            ),
            params![
                who.owner.identity.provider,
                who.owner.identity.host,
                who.repository,
                who.repository_id,
                0,
                catchup_repository,
                catchup_key,
                AUTO_PAUSE_SUMMARY
            ],
            |row| row.get(0),
        )?;
        let mut current = Vec::new();
        let mut reserved_ids = std::collections::HashSet::new();
        for (snapshot, held) in current_rows {
            let item = json_value::<WorkItem>(&snapshot)?;
            if held {
                reserved_ids.insert(item.id.clone());
            }
            current.push(item);
        }
        let mut current_complete = current.len() <= query.limit;
        current.truncate(query.limit);
        project_claims(&tx, &mut current, now)?;
        let overview_part_budget = (MAX_BRIEFING_BYTES - 4096) / 3;
        if fit_json_budget(&mut current, overview_part_budget)? {
            current_complete = false;
        }

        let recent_rows = {
            let mut statement = tx.prepare(
                "SELECT v.event_seq, e.at, v.snapshot, e.kind, e.data FROM hub_work_versions v
                 JOIN hub_work_items w ON w.id = v.work
                 JOIN hub_events e ON e.seq = v.event_seq
                 WHERE w.provider = ?1 AND w.host = ?2 AND w.repository = ?3
                   AND w.repository_id IS ?4 AND e.at >= ?5 AND e.at <= ?6
                   AND ((e.kind = 'work_checkpoint'
                         AND json_extract(v.snapshot, '$.current.kind') IN ('decision', 'finish'))
                        OR (e.kind = 'work_transition' AND v.state = 'finished'
                            AND json_extract(e.data, '$.transition') <> 'prune_participants'))
                   AND NOT (EXISTS (
                       SELECT 1 FROM hub_work_versions v2 JOIN hub_events e2 ON e2.seq = v2.event_seq
                       WHERE v2.work = v.work AND v2.event_seq > v.event_seq AND v2.state = 'finished'
                         AND e2.at <= ?6
                         AND ((e2.kind = 'work_transition'
                               AND json_extract(e2.data, '$.transition') <> 'prune_participants')
                              OR json_extract(v2.snapshot, '$.current.kind') = 'finish')))
                 ORDER BY v.event_seq DESC LIMIT ?7",
            )?;
            statement
                .query_map(
                    params![
                        who.owner.identity.provider,
                        who.owner.identity.host,
                        who.repository,
                        who.repository_id,
                        recent_since,
                        now,
                        fetch_limit
                    ],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, String>(4)?,
                        ))
                    },
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        let mut recent = recent_rows
            .into_iter()
            .map(|(seq, at, snapshot, event_kind, data)| {
                let item: WorkItem = json_value(&snapshot)?;
                let kind = if item.state == WorkState::Finished {
                    WorkOutcomeKind::Completion
                } else {
                    WorkOutcomeKind::Decision
                };
                Ok(WorkOutcome {
                    seq,
                    at,
                    kind,
                    item,
                    ended: WorkEnded::from_event(&event_kind, &data, at),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let (event_floor, snapshot_floor) = work_retention_floors(&tx, &who)?;
        let history_retention_gap = event_floor > 0 || snapshot_floor > 0;
        let mut recent_complete = recent.len() <= query.limit && !history_retention_gap;
        recent.truncate(query.limit);
        if fit_json_budget(&mut recent, overview_part_budget)? {
            recent_complete = false;
        }
        // Only Work that holds its scope can overlap; released Work is listed but claims nothing.
        let reserved = current
            .iter()
            .filter(|item| reserved_ids.contains(&item.id))
            .cloned()
            .collect::<Vec<_>>();
        let mut overlaps = work_overlap_pairs(&reserved, query.limit + 1);
        for pair in &mut overlaps {
            for consent in work_overlap::agreements(&tx, &who, &pair.left.id, now)? {
                let other = if consent.target.work_id == pair.left.id {
                    consent.accepted.as_ref().map(|f| f.work_id.as_str())
                } else {
                    Some(consent.target.work_id.as_str())
                };
                if other == Some(pair.right.id.as_str()) {
                    pair.agreed_paths.extend(consent.paths);
                }
            }
            pair.agreed_paths.sort();
            pair.agreed_paths.dedup();
        }
        // A continuation page sees only its own items, so its overlaps are never the whole set.
        let mut overlaps_complete =
            query.after.is_none() && current_complete && overlaps.len() <= query.limit;
        overlaps.truncate(query.limit);
        if fit_json_budget(&mut overlaps, overview_part_budget)? {
            overlaps_complete = false;
        }
        let planned_issues = planning_for(&tx, &who, now)?;
        tx.commit()?;
        Ok(WorkOverview {
            planned_issues,
            recent_since,
            until: now,
            current,
            recent,
            overlaps,
            current_complete,
            recent_complete,
            overlaps_complete,
            history_retention_gap,
            settled_count: u64::try_from(settled_count).unwrap_or(0),
        })
    }
}

#[cfg(test)]
mod value_metrics_lookup_tests {
    use super::super::value_metrics::MAX_FACTS;
    use super::*;
    use rusqlite::StatementStatus;

    const TARGET: &str = "wrk_fffffffffffffffffffffffffffffffe";
    struct Measurement {
        rows: usize,
        steps: i32,
        members: BTreeMap<String, BTreeSet<String>>,
    }

    fn setup(unrelated: usize, duplicate_reports: usize, shared: bool) -> Connection {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE hub_work_items(id TEXT PRIMARY KEY,provider TEXT,host TEXT,repository TEXT,repository_id INTEGER);CREATE TABLE hub_work_model_usage(work TEXT,observation_id TEXT,model_provider TEXT,request TEXT,received_at INTEGER,PRIMARY KEY(work,observation_id));").unwrap();
        db.execute_batch(include_str!(
            "migrations/named/value_metrics_capture_coverage.sqlite.sql"
        ))
        .unwrap();
        let tx = db.transaction().unwrap();
        for (id, repository, repository_id) in [
            (TARGET, "example/repo", 42),
            ("peer", "example/repo", 42),
            ("foreign", "other/repo", 99),
        ] {
            tx.execute(
                "INSERT INTO hub_work_items VALUES(?1,'github','forge.example',?2,?3)",
                params![id, repository, repository_id],
            )
            .unwrap();
        }
        for n in 0..duplicate_reports {
            tx.execute(
                "INSERT INTO hub_work_model_usage VALUES(?1,?2,'provider',?3,150)",
                params![
                    TARGET,
                    format!("own-{n:04}"),
                    r#"{"provider_request_id":"exclusive","measurement_scope":"request"}"#
                ],
            )
            .unwrap();
        }
        tx.execute(
            "INSERT INTO hub_work_model_usage VALUES('foreign','foreign','provider',?1,150)",
            [r#"{"provider_request_id":"exclusive","measurement_scope":"request"}"#],
        )
        .unwrap();
        if shared {
            tx.execute(
                "INSERT INTO hub_work_model_usage VALUES(?1,'own-shared','provider',?2,150)",
                params![
                    TARGET,
                    r#"{"provider_request_id":"shared","measurement_scope":"request"}"#
                ],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO hub_work_model_usage VALUES('peer','before-window','provider',?1,20)",
                [r#"{"provider_request_id":"shared","measurement_scope":"request"}"#],
            )
            .unwrap();
        }
        for n in 0..unrelated {
            let work = format!("filler-{}", n / 500);
            if n % 500 == 0 {
                tx.execute("INSERT INTO hub_work_items VALUES(?1,'github','forge.example','example/repo',42)",[&work]).unwrap();
            }
            tx.execute(
                "INSERT INTO hub_work_model_usage VALUES(?1,?2,'provider',?3,20)",
                params![
                    work,
                    format!("unrelated-{n}"),
                    format!(
                        r#"{{"provider_request_id":"other-{n}","measurement_scope":"request"}}"#
                    )
                ],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        db
    }

    fn measure(db: &Connection, repository: &str, repository_id: i64) -> Measurement {
        let mut statement = db.prepare(VALUE_MEMBERSHIP_SQL).unwrap();
        let rows = statement
            .query_map(
                params![
                    "github",
                    "forge.example",
                    repository,
                    repository_id,
                    TARGET,
                    100,
                    200,
                    (MAX_FACTS + 1) as i64,
                    MAX_OBSERVATIONS as i64
                ],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(2)?)),
            )
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        let steps = statement.get_status(StatementStatus::VmStep);
        let mut members: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (work, request) in &rows {
            members
                .entry(request.clone())
                .or_default()
                .insert(work.clone());
        }
        Measurement {
            rows: rows.len(),
            steps,
            members,
        }
    }

    #[test]
    fn value_metrics_membership_seeks_both_keys_deduplicates_and_stops_at_cap() {
        let version: String = Connection::open_in_memory()
            .unwrap()
            .query_row("SELECT sqlite_version()", [], |row| row.get(0))
            .unwrap();
        let mut steps = Vec::new();
        for unrelated in [2_000, 20_000] {
            let db = setup(unrelated, 2, true);
            let result = measure(&db, "example/repo", 42);
            assert_eq!(result.rows, 4);
            assert_eq!(
                result.members["exclusive"],
                BTreeSet::from([TARGET.to_owned()])
            );
            assert_eq!(
                result.members["shared"],
                BTreeSet::from([TARGET.to_owned(), "peer".to_owned()])
            );
            steps.push(result.steps);
            assert_eq!(measure(&db, "other/repo", 99).rows, 0);
            let mut explain = db
                .prepare(&format!("EXPLAIN QUERY PLAN {VALUE_MEMBERSHIP_SQL}"))
                .unwrap();
            let plan = explain
                .query_map(
                    params![
                        "github",
                        "forge.example",
                        "example/repo",
                        42,
                        TARGET,
                        100,
                        200,
                        (MAX_FACTS + 1) as i64,
                        MAX_OBSERVATIONS as i64
                    ],
                    |row| row.get::<_, String>(3),
                )
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap();
            assert!(
                plan.iter()
                    .any(|line| line.contains("hub_value_request_identity")
                        && line.contains("model_provider=? AND <expr>=?")),
                "SQLite {version}: {plan:?}"
            );
        }
        assert!(
            steps[1] <= steps[0] * 2 + 100,
            "unrelated provider history grew lookup work on SQLite {version}: {steps:?}"
        );
        let duplicate = measure(&setup(20_000, MAX_OBSERVATIONS, false), "example/repo", 42);
        assert_eq!(duplicate.rows, MAX_OBSERVATIONS);
        assert_eq!(duplicate.members.len(), 1);
        let mut cap_steps = Vec::new();
        for relevant in [2_100, 21_000] {
            let db = setup(0, 1, false);
            let tx = db.unchecked_transaction().unwrap();
            for n in 0..relevant {
                let work = format!("relevant-{n}");
                tx.execute("INSERT INTO hub_work_items VALUES(?1,'github','forge.example','example/repo',42)",[&work]).unwrap();
                tx.execute(
                    "INSERT INTO hub_work_model_usage VALUES(?1,'retained','provider',?2,20)",
                    params![
                        work,
                        r#"{"provider_request_id":"exclusive","measurement_scope":"request"}"#
                    ],
                )
                .unwrap();
            }
            tx.commit().unwrap();
            let result = measure(&db, "example/repo", 42);
            assert_eq!(result.rows, MAX_FACTS + 1);
            cap_steps.push(result.steps);
        }
        assert!(
            cap_steps[1] <= cap_steps[0] * 2 + 100,
            "relevant overflow did not stop at cap on SQLite {version}: {cap_steps:?}"
        );
    }
}
