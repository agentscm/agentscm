use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use postgres::config::{Host, SslMode};
use postgres::{Client, Config, IsolationLevel, NoTls};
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
    CATCHUP_MERGE_COLUMNS, catchup_repository_key, pg_catchup_merge, pg_publication_catchup_merge,
    pg_refresh_publication_coverage, pg_retain_publication_projection,
    pg_try_backfill_catchup_publications,
};
use self::coordination_requests::{
    bind_coordination_request, coordination_event, coordination_is_requester, coordination_lead,
    coordination_payload_bytes, coordination_request_at, create_coordination_request,
    retarget_coordination_requests, save_coordination_version,
};
use self::events::{append, append_all};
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
    adjust_work_payload_capacity, carry_identified_leads, carry_lead_credential,
    charge_work_payload, record_decision, record_work_payload_delta, save_work_version,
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

/// Held for the whole migration transaction so hubs starting together serialize.
const MIGRATION_LOCK: i64 = 0x6167_656e_7473_636d;
/// Serializes event appends so `seq` order is commit order across hub processes.
const EVENT_LOCK: i64 = 0x6167_656e_7473_6576;
/// First key of the advisory lock that serializes intent announces per repository.
const INTENT_LOCK_CLASS: i32 = 0x6167_656e;
/// Serializes briefing delivery creation and acknowledgements per owner and repository scope.
const WORK_DELIVERY_LOCK_CLASS: i32 = 0x6167_6578;
/// Serializes every payload-growing effect in a complete repository identity.
const WORK_CAPACITY_LOCK_CLASS: i32 = 0x6167_6579;
/// Serializes app connects per person and app, so a reconnect always sees the credential
/// it retires.
const APP_CONNECT_LOCK_CLASS: i32 = 0x6167_6561;
/// Serializes records of which session started a session per owner, so no two close a loop.
const SESSION_START_LOCK_CLASS: i32 = 0x6167_6573;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TCP_USER_TIMEOUT: Duration = Duration::from_secs(15);
const KEEPALIVES_IDLE: Duration = Duration::from_secs(30);

// shortcut: one serialized connection, no pool; upgrade when hub load needs concurrent DB work
pub(super) struct PgStore {
    config: Config,
    /// None until connected, and after a poisoned lock.
    client: Mutex<Option<Client>>,
}

impl PgStore {
    pub(super) fn open(url: &str) -> Result<Self> {
        let config = config(url)?;
        let mut client = connect(&config)?;
        migrate(&mut client)?;
        Ok(Self {
            config,
            client: Mutex::new(Some(client)),
        })
    }

    /// An existing, current database only: never migrated here (see
    /// [`super::store::open_existing`]). Connecting never creates a PostgreSQL database.
    pub(super) fn open_existing(url: &str) -> Result<Self> {
        let not_current = |_| HubError::Invalid(super::store::NOT_CURRENT.into());
        let config = config(url)?;
        let mut client = connect(&config)?;
        let versions: Vec<i64> = client
            .query("SELECT version FROM hub_schema_migrations", &[])
            .map_err(not_current)?
            .iter()
            .map(|row| row.get(0))
            .collect();
        let names: Vec<String> = client
            .query("SELECT name FROM hub_named_migrations", &[])
            .map_err(not_current)?
            .iter()
            .map(|row| row.get(0))
            .collect();
        super::store::ensure_current(&versions, &names)?;
        Ok(Self {
            config,
            client: Mutex::new(Some(client)),
        })
    }

    /// Runs `op` on a live connection, reconnecting first if it is known closed.
    /// With `retry`, an error that leaves the connection closed is retried once
    /// on a new connection; only use that for reads, since a lost reply to a
    /// write may have committed.
    fn run<T>(&self, retry: bool, mut op: impl FnMut(&mut Client) -> Result<T>) -> Result<T> {
        let mut slot = match self.client.lock() {
            Ok(slot) => slot,
            Err(poisoned) => {
                self.client.clear_poison();
                let mut slot = poisoned.into_inner();
                *slot = None;
                slot
            }
        };
        match op(live(&mut slot, &self.config)?) {
            Err(_) if retry && slot.as_ref().is_some_and(Client::is_closed) => {
                op(live(&mut slot, &self.config)?)
            }
            result => result,
        }
    }

    fn set_disabled(&self, actor: Option<&str>, user: &str, disabled: bool) -> Result<()> {
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let changed = tx.execute(
                "UPDATE hub_users SET disabled = $2 WHERE id = $1 AND disabled <> $2",
                &[&user, &disabled],
            )?;
            if changed > 0 {
                append(&mut tx, &Event::user_toggled(user, disabled, actor)?)?;
            } else if tx
                .query_opt("SELECT 1 FROM hub_users WHERE id = $1", &[&user])?
                .is_none()
            {
                return Err(HubError::Invalid("unknown user".into()));
            }
            // Enabling someone again must not bring back a browser they were signed in on.
            if disabled {
                tx.execute(
                    "DELETE FROM hub_browser_sessions WHERE owner = $1",
                    &[&user],
                )?;
            }
            Ok(tx.commit()?)
        })
    }

    fn revoke(&self, owner: Option<&str>, token: &str) -> Result<bool> {
        self.run(false, |client| {
            let mut tx = client.transaction()?;
            let changed = tx.execute(
                "UPDATE hub_agent_tokens SET revoked = TRUE
                 WHERE id = $1 AND NOT revoked AND ($2::text IS NULL OR owner = $2)",
                &[&token, &owner],
            )?;
            if changed > 0 {
                append(&mut tx, &Event::token_revoked(token, owner)?)?;
            }
            tx.commit()?;
            Ok(changed > 0)
        })
    }
}

impl Drop for PgStore {
    fn drop(&mut self) {
        let Some(client) = self
            .client
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            return;
        };
        // The sync client panics when dropped inside a tokio runtime; a plain thread has none.
        // ManuallyDrop leaks the socket, rather than panicking here, if the thread can't start.
        let client = std::mem::ManuallyDrop::new(client);
        match std::thread::Builder::new()
            .spawn(move || drop(std::mem::ManuallyDrop::into_inner(client)))
        {
            Ok(thread) => {
                let _ = thread.join();
            }
            Err(error) => crate::hub::error_envelope::log_internal(&error),
        }
    }
}

fn live<'a>(slot: &'a mut Option<Client>, config: &Config) -> Result<&'a mut Client> {
    if slot.as_ref().is_none_or(Client::is_closed) {
        *slot = Some(connect(config)?);
    }
    slot.as_mut()
        .ok_or_else(|| HubError::Unavailable("postgres connection".into()))
}

/// Parse and vet the URL. Errors are fixed text: the URL may hold a password.
fn config(url: &str) -> Result<Config> {
    let mut config = Config::from_str(url)
        .map_err(|_| HubError::Invalid("invalid postgres connection string".into()))?;
    // NoTls with the default sslmode=prefer silently falls back to plaintext.
    let plaintext_ok = config.get_ssl_mode() == SslMode::Disable
        || (all_loopback(&config) && config.get_hostaddrs().iter().all(IpAddr::is_loopback));
    if !plaintext_ok {
        return Err(HubError::Invalid(
            "postgres over TCP needs TLS, which this build lacks; use a unix socket or a \
             loopback IP, or set sslmode=disable to accept plaintext on a private network"
                .into(),
        ));
    }
    config.connect_timeout(CONNECT_TIMEOUT);
    // Bound a black-holed server, which statement_timeout cannot detect.
    if config.get_tcp_user_timeout().is_none() {
        config.tcp_user_timeout(TCP_USER_TIMEOUT);
    }
    config.keepalives_idle(KEEPALIVES_IDLE);
    if config.get_application_name().is_none() {
        config.application_name("agentscm-hub");
    }
    Ok(config)
}

fn all_loopback(config: &Config) -> bool {
    config.get_hosts().iter().all(|host| match host {
        #[cfg(unix)]
        Host::Unix(_) => true,
        // Names, even `localhost`, resolve through the OS and may leave the machine.
        Host::Tcp(name) => name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()),
    })
}

fn connect(config: &Config) -> Result<Client> {
    // The driver's error may echo connection parameters, so keep it off the error path.
    let mut client = config
        .connect(NoTls)
        .map_err(|_| HubError::Unavailable("could not connect to postgres".into()))?;
    client.batch_execute("SET statement_timeout = '10s'; SET lock_timeout = '5s'")?;
    Ok(client)
}

fn migrate(client: &mut Client) -> Result<()> {
    let mut tx = client
        .build_transaction()
        .isolation_level(IsolationLevel::ReadCommitted)
        .start()?;
    tx.execute("SELECT pg_advisory_xact_lock($1)", &[&MIGRATION_LOCK])?;
    tx.batch_execute(
        "CREATE TABLE IF NOT EXISTS hub_schema_migrations (
            version BIGINT PRIMARY KEY, applied_at BIGINT NOT NULL)",
    )?;
    let applied: Vec<i64> = tx
        .query("SELECT version FROM hub_schema_migrations", &[])?
        .iter()
        .map(|row| row.get(0))
        .collect();
    for migration in pending(&applied)? {
        tx.batch_execute(migration.postgres)?;
        tx.execute(
            "INSERT INTO hub_schema_migrations (version, applied_at) VALUES ($1, $2)",
            &[&migration.version, &unix_now()],
        )?;
    }
    tx.batch_execute(
        "CREATE TABLE IF NOT EXISTS hub_named_migrations (
            name TEXT PRIMARY KEY, applied_at BIGINT NOT NULL)",
    )?;
    let applied_names: Vec<String> = tx
        .query("SELECT name FROM hub_named_migrations", &[])?
        .iter()
        .map(|row| row.get(0))
        .collect();
    let applied_refs: Vec<&str> = applied_names.iter().map(String::as_str).collect();
    for migration in plan_named(NAMED_MIGRATIONS, &applied_refs)? {
        tx.batch_execute(migration.postgres).map_err(|error| {
            if error.as_db_error().and_then(|detail| detail.constraint())
                == Some("Map legacy settings to one forge host before upgrading")
            {
                HubError::Unavailable("repository settings migration refused: back up the database, map legacy settings to one forge host and stable repository ID, and archive the original keys before upgrading".into())
            } else {
                HubError::from(error)
            }
        })?;
        tx.execute(
            "INSERT INTO hub_named_migrations (name, applied_at) VALUES ($1, $2)",
            &[&migration.name, &unix_now()],
        )?;
    }
    Ok(tx.commit()?)
}

fn planning_for(
    tx: &mut postgres::Transaction<'_>,
    who: &WorkWho,
    now: i64,
) -> Result<super::planned_issues::PlannedIssuesView> {
    let snapshot: Option<String> = tx.query_opt(
        "SELECT o.data FROM hub_repositories r JOIN hub_connections c ON c.id=r.connection
         JOIN hub_observations o ON o.repository=r.id AND o.kind='planned_issues' AND o.key='_snapshot' AND o.deleted=FALSE
         WHERE c.provider=$1 AND r.host=$2 AND r.repository_id IS NOT DISTINCT FROM $3 LIMIT 1",
        &[&who.owner.identity.provider, &who.owner.identity.host, &who.repository_id])?.map(|row| row.get(0));
    let rows = tx.query(
        "SELECT id, CASE WHEN source_provider=provider AND source_host=host AND source_repository=repository THEN source_issue ELSE NULL END,
         snapshot::jsonb ->> 'issue_link' FROM hub_work_items
         WHERE provider=$1 AND host=$2 AND repository_id IS NOT DISTINCT FROM $3 AND ($3::BIGINT IS NOT NULL OR repository=$4)
         ORDER BY id LIMIT 1001",
        &[&who.owner.identity.provider,&who.owner.identity.host,&who.repository_id,&who.repository])?
        .into_iter().map(|row| (row.get(0),row.get(1),row.get(2))).collect();
    Ok(super::planned_issues::project(
        who,
        snapshot.as_deref(),
        rows,
        now,
    ))
}

fn work_who(tx: &mut postgres::Transaction<'_>, token: &str, now: i64) -> Result<WorkWho> {
    work_who_in(tx, token, now, true)
}

/// Over `hub_agent_tokens t` joined to `hub_users u`, binding the token as `$1` and the time as
/// `$2`: the token is not revoked or expired and its owner is enabled, and, when `refuse_renamed`,
/// its repository has not been renamed since it was minted.
fn live_agent_token(refuse_renamed: bool) -> String {
    let renamed = if refuse_renamed {
        "AND NOT EXISTS (
                 SELECT 1 FROM hub_repositories r JOIN hub_connections c ON c.id = r.connection
                 WHERE c.provider = u.provider AND r.host = u.host
                   AND r.repository_id = t.repository_id AND r.full_name <> t.repository
             )"
    } else {
        ""
    };
    format!("t.id = $1 AND NOT t.revoked AND t.expires_at > $2 AND NOT u.disabled {renamed}")
}

/// `work_who`, optionally without the refusal of a token whose repository was renamed. Only the
/// plain intent announce skips it, as it always has.
fn work_who_in(
    tx: &mut postgres::Transaction<'_>,
    token: &str,
    now: i64,
    refuse_renamed: bool,
) -> Result<WorkWho> {
    let row = tx
        .query_opt(
            &format!(
                "SELECT t.repository, t.repository_id, t.name, t.read_only,
                    u.id, u.provider, u.host, u.forge_user_id, u.login
             FROM hub_agent_tokens t JOIN hub_users u ON u.id = t.owner
             WHERE {}
             FOR SHARE",
                live_agent_token(refuse_renamed)
            ),
            &[&token, &now],
        )?
        .ok_or(HubError::Unauthorized)?;
    Ok(WorkWho {
        token: token.to_owned(),
        repository: row.get(0),
        repository_id: row.get(1),
        agent: row.get(2),
        read_only: row.get(3),
        owner: User {
            id: row.get(4),
            identity: ForgeIdentity {
                provider: row.get(5),
                host: row.get(6),
                user_id: row.get(7),
            },
            login: row.get(8),
            name: None,
            disabled: false,
        },
    })
}

/// Whether `token` still passes the check every agent call makes, read without the row lock
/// `work_who` takes so that listing requests does not hold other people's tokens.
fn agent_can_act(tx: &mut postgres::Transaction<'_>, token: &str, now: i64) -> Result<bool> {
    Ok(tx
        .query_opt(
            &format!(
                "SELECT 1 FROM hub_agent_tokens t JOIN hub_users u ON u.id = t.owner WHERE {}",
                live_agent_token(true)
            ),
            &[&token, &now],
        )?
        .is_some())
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
    Ok(json_string(value)?.trim_matches('"').to_owned())
}

/// The scope a caller's repository rows are kept under, as [`super::store::principal_scope`]
/// finds it: without a repository id, the id of the repository connected under the name.
fn resolved_scope(
    tx: &mut postgres::Transaction<'_>,
    host: &str,
    repository: &str,
    repository_id: Option<i64>,
) -> Result<String> {
    let repository_id = match repository_id {
        Some(id) => Some(id),
        None => tx
            .query_opt(
                "SELECT repository_id FROM hub_repositories
                 WHERE host = $1 AND lower(full_name) = lower($2) ORDER BY created_at, id LIMIT 1",
                &[&host, &repository],
            )?
            .map(|row| row.get(0)),
    };
    Ok(repository_scope(host, repository, repository_id))
}

/// See [`super::store::ADOPT_NAME_SCOPE`]; run when `repo` is connected or renamed.
/// Moves Work recorded under `previous` to the repository's new name. The rename
/// itself must not depend on it: a collision, a size over the online ceiling or any
/// other failure rolls back only this repair, leaving the Work under the old name for
/// `work repair-repository`. Every query runs inside the savepoint, so an error cannot
/// leave the outer transaction aborted, and the outcome is returned for the
/// `repository_renamed` event.
fn repair_renamed_work(
    tx: &mut postgres::Transaction<'_>,
    connection: &str,
    repo: &ConnectedRepository,
    previous: String,
) -> RenameRepair {
    let mut attempt = || -> Result<RenameRepair> {
        let mut savepoint = tx.savepoint("rename_repair")?;
        let outcome = (|| -> Result<RenameRepair> {
            let provider: String = savepoint
                .query_one(
                    "SELECT provider FROM hub_connections WHERE id = $1",
                    &[&connection],
                )?
                .get(0);
            let rows: i64 = savepoint
                .query_one(
                    "SELECT (SELECT COUNT(*) FROM hub_work_items
                             WHERE provider = $1 AND host = $2 AND repository = $3 AND repository_id = $4)
                          + (SELECT COUNT(*) FROM hub_coordination_requests
                             WHERE provider = $1 AND host = $2 AND repository = $3 AND repository_id = $4)",
                    &[&provider, &repo.host, &previous, &repo.repository_id],
                )?
                .get(0);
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
            match repository_rename::repair(&mut savepoint, &repair, unix_now()) {
                Ok(_) => Ok(RenameRepair::Applied),
                Err(error) => {
                    eprintln!("hub: rename Work repair skipped: {error}");
                    Ok(RenameRepair::Skipped(
                        super::store::rename_repair_failure_reason(&error),
                    ))
                }
            }
        })();
        match outcome {
            Ok(RenameRepair::Applied) => savepoint.commit()?,
            _ => savepoint.rollback()?,
        }
        outcome
    };
    attempt().unwrap_or_else(|error| {
        eprintln!("hub: rename Work repair not attempted: {error}");
        RenameRepair::Skipped("unavailable")
    })
}

fn adopt_name_scope(tx: &mut postgres::Transaction<'_>, repo: &ConnectedRepository) -> Result<()> {
    let (scope, named) = (
        repo.repository_scope(),
        repository_scope(&repo.host, &repo.full_name, None),
    );
    for statement in super::store::ADOPT_NAME_SCOPE {
        tx.execute(statement, &[&scope, &named])?;
    }
    Ok(())
}

/// The scope a token's repository rows are kept under; `Unauthorized` for an unknown token.
fn token_scope(tx: &mut postgres::Transaction<'_>, token: &str) -> Result<String> {
    let row = tx
        .query_opt(
            "SELECT u.host, t.repository, t.repository_id
             FROM hub_agent_tokens t JOIN hub_users u ON u.id = t.owner WHERE t.id = $1",
            &[&token],
        )?
        .ok_or(HubError::Unauthorized)?;
    let (host, repository): (String, String) = (row.get(0), row.get(1));
    resolved_scope(tx, &host, &repository, row.get(2))
}

/// Rechecks inside the write transaction that the token is still usable; the
/// share lock makes a concurrent revoke or disable wait for this transaction.
fn active_token(tx: &mut postgres::Transaction<'_>, token: &str, now: i64) -> Result<Who> {
    let row = tx
        .query_opt(
            "SELECT t.repository, t.name, u.id, u.provider, u.host, u.forge_user_id, u.login,
                    t.repository_id
             FROM hub_agent_tokens t JOIN hub_users u ON u.id = t.owner
             WHERE t.id = $1 AND NOT t.revoked AND t.expires_at > $2 AND NOT u.disabled
             FOR SHARE",
            &[&token, &now],
        )?
        .ok_or(HubError::Unauthorized)?;
    let (host, repository): (String, String) = (row.get(4), row.get(0));
    let scope = resolved_scope(tx, &host, &repository, row.get(7))?;
    Ok(Who {
        token: token.to_owned(),
        repository,
        scope,
        agent: row.get(1),
        owner: User {
            id: row.get(2),
            identity: ForgeIdentity {
                provider: row.get(3),
                host,
                user_id: row.get(5),
            },
            login: row.get(6),
            name: None,
            disabled: false,
        },
    })
}

fn intent_row(row: &postgres::Row) -> (Intent, String, Option<String>) {
    (
        Intent {
            id: row.get(0),
            repository: row.get(1),
            task: row.get(2),
            branch: row.get(3),
            base: row.get(4),
            machine: row.get(5),
            paths: Vec::new(),
            expires_at: row.get(6),
            created_at: row.get(14),
            updated_at: row.get(15),
            token: row.get(7),
            agent: row.get(8),
            owner: User {
                id: row.get(9),
                identity: ForgeIdentity {
                    provider: row.get(10),
                    host: row.get(11),
                    user_id: row.get(12),
                },
                login: row.get(13),
                name: None,
                disabled: false,
            },
            via: Vec::new(),
            session: row.get(18),
            started_at: row.get(19),
        },
        row.get(16),
        row.get(17),
    )
}

/// Intents by id, whether or not they are live.
fn load_intents(tx: &mut postgres::Transaction<'_>, ids: &[String]) -> Result<Vec<Intent>> {
    let rows = tx.query(&format!("{INTENT_SELECT} WHERE i.id = ANY($1)"), &[&ids])?;
    finish(rows.iter().map(intent_row).collect())
}

/// Ids of the live intents of other holders in the repository that overlap any of `keys`.
fn probe(
    tx: &mut postgres::Transaction<'_>,
    who: &Who,
    own: &str,
    keys: &[String],
    now: i64,
) -> Result<BTreeSet<String>> {
    let (points, ranges) = probe_set(keys);
    let live = "repository_scope = $1 AND intent <> $2 AND expires_at > $3";
    let mut rows = Vec::new();
    if !points.is_empty() {
        let sql =
            format!("SELECT DISTINCT intent FROM hub_intent_paths WHERE {live} AND key = ANY($4)");
        rows.extend(tx.query(&sql, &[&who.scope, &own, &now, &points])?);
    }
    let sql = format!(
        "SELECT DISTINCT intent FROM hub_intent_paths WHERE {live} AND key >= $4 AND key < $5"
    );
    for (start, end) in &ranges {
        rows.extend(tx.query(&sql, &[&who.scope, &own, &now, start, end])?);
    }
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

/// Announces in one repository serialize, so two racing overlapping ones see each other. Keyed
/// by repository scope, as the rows are: two names of one repository take one lock.
fn lock_repository(tx: &mut postgres::Transaction<'_>, scope: &str) -> Result<()> {
    tx.execute(
        "SELECT pg_advisory_xact_lock($1, hashtext($2))",
        &[&INTENT_LOCK_CLASS, &scope],
    )?;
    Ok(())
}

fn lock_work_delivery(tx: &mut postgres::Transaction<'_>, who: &WorkWho) -> Result<()> {
    let repository = repository_namespace(&who.repository, who.repository_id);
    let scope = json_string(&(
        &who.owner.id,
        &who.owner.identity.provider,
        &who.owner.identity.host,
        &repository,
        who.repository_id,
    ))?;
    tx.execute(
        "SELECT pg_advisory_xact_lock($1, hashtext($2))",
        &[&WORK_DELIVERY_LOCK_CLASS, &scope],
    )?;
    Ok(())
}

fn lock_work_repository(
    tx: &mut postgres::Transaction<'_>,
    provider: &str,
    host: &str,
    repository: &str,
    repository_id: Option<i64>,
) -> Result<()> {
    let repository = repository_namespace(repository, repository_id);
    let scope = json_string(&(provider, host, repository, repository_id))?;
    tx.execute(
        "SELECT pg_advisory_xact_lock($1, hashtext($2))",
        &[&WORK_CAPACITY_LOCK_CLASS, &scope],
    )?;
    Ok(())
}

fn lock_work_repository_shared(
    tx: &mut postgres::Transaction<'_>,
    provider: &str,
    host: &str,
    repository: &str,
    repository_id: Option<i64>,
) -> Result<()> {
    let repository = repository_namespace(repository, repository_id);
    let scope = json_string(&(provider, host, repository, repository_id))?;
    tx.execute(
        "SELECT pg_advisory_xact_lock_shared($1, hashtext($2))",
        &[&WORK_CAPACITY_LOCK_CLASS, &scope],
    )?;
    Ok(())
}

fn lock_work_capacity(tx: &mut postgres::Transaction<'_>, who: &WorkWho) -> Result<()> {
    lock_work_repository(
        tx,
        &who.owner.identity.provider,
        &who.owner.identity.host,
        &who.repository,
        who.repository_id,
    )
}

/// The tokens of one repository as the forge knows it, owned by users of one host and provider.
const TOKEN_SCOPE: &str = "t.repository = $1 AND t.repository_id IS NOT DISTINCT FROM $2
    AND u.host = $3 AND u.provider = $4";

impl PgStore {
    /// Read-only current work, recent decisions/completions and declared-scope overlaps for `reader`.
    fn overview_for(
        &self,
        reader: &WorkReader<'_>,
        query: &WorkOverviewQuery,
        now: i64,
    ) -> Result<WorkOverview> {
        let recent_since = query.validate(now)?;
        self.run(true, |client| {
            let mut tx = client.transaction()?;
            let who = reader.who(|token| work_who(&mut tx, token, now))?;
            lock_work_repository_shared(
                &mut tx,
                &who.owner.identity.provider,
                &who.owner.identity.host,
                &who.repository,
                who.repository_id,
            )?;
            let fetch_limit = i64::try_from(query.limit + 1).unwrap_or(101);
            let catchup_repository = repository_namespace(&who.repository, who.repository_id);
            let catchup_key = catchup_repository_key(who.repository_id);
            let settled =
                settled_work_sql("w", "w.state", "w.branch", "w.snapshot", [1, 2, 6, 7, 8]);
            // A cursor the repository does not have is refused, never read as the end of the list.
            let after_created = match &query.after {
                Some(id) => Some(
                    tx.query_opt(
                        "SELECT created_at FROM hub_work_items
                         WHERE id = $1 AND provider = $2 AND host = $3 AND repository = $4
                           AND repository_id IS NOT DISTINCT FROM $5",
                        &[
                            id,
                            &who.owner.identity.provider,
                            &who.owner.identity.host,
                            &who.repository,
                            &who.repository_id,
                        ],
                    )?
                    .map(|row| row.get::<_, i64>(0))
                    .ok_or_else(|| HubError::Invalid("overview_after_not_found".into()))?,
                ),
                None => None,
            };
            // Newest first: when the list is cut, what is left out is the oldest unfinished Work.
            // The id breaks ties in byte order, as SQLite compares it.
            let current = tx
                .query(
                    &format!(
                        "SELECT w.snapshot, w.reservation_basis IS NOT NULL FROM hub_work_items w
                         WHERE w.provider = $1 AND w.host = $2 AND w.repository = $3
                           AND w.repository_id IS NOT DISTINCT FROM $4 AND w.state <> 'finished'
                           AND (w.reservation_basis IS NOT NULL OR NOT {settled})
                           AND ($9::bigint IS NULL OR w.created_at < $9::bigint
                                OR (w.created_at = $9::bigint AND w.id COLLATE \"C\" < $10::text))
                         ORDER BY w.created_at DESC, w.id COLLATE \"C\" DESC LIMIT $5"
                    ),
                    &[
                        &who.owner.identity.provider,
                        &who.owner.identity.host,
                        &who.repository,
                        &who.repository_id,
                        &fetch_limit,
                        &catchup_repository,
                        &catchup_key,
                        &AUTO_PAUSE_SUMMARY,
                        &after_created,
                        &query.after,
                    ],
                )?
                .into_iter()
                .map(|row| {
                    Ok((
                        json_value::<WorkItem>(&row.get::<_, String>(0))?,
                        row.get::<_, bool>(1),
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            let reserved_ids = current
                .iter()
                .filter(|(_, held)| *held)
                .map(|(item, _)| item.id.clone())
                .collect::<std::collections::HashSet<_>>();
            let mut current = current
                .into_iter()
                .map(|(item, _)| item)
                .collect::<Vec<_>>();
            let settled_count: i64 = tx
                .query_one(
                    &format!(
                        "SELECT COUNT(*)::bigint FROM hub_work_items w
                         WHERE w.provider = $1 AND w.host = $2 AND w.repository = $3
                           AND w.repository_id IS NOT DISTINCT FROM $4 AND w.state <> 'finished'
                           AND w.reservation_basis IS NULL AND {settled} AND $5::bigint IS NOT NULL"
                    ),
                    &[
                        &who.owner.identity.provider,
                        &who.owner.identity.host,
                        &who.repository,
                        &who.repository_id,
                        &0_i64,
                        &catchup_repository,
                        &catchup_key,
                        &AUTO_PAUSE_SUMMARY,
                    ],
                )?
                .get(0);
            let mut current_complete = current.len() <= query.limit;
            current.truncate(query.limit);
            project_claims(&mut tx, &mut current, now)?;
            let overview_part_budget = (MAX_BRIEFING_BYTES - 4096) / 3;
            if fit_json_budget(&mut current, overview_part_budget)? {
                current_complete = false;
            }

            let mut recent = tx
                .query(
                    "SELECT v.event_seq, e.at, v.snapshot, e.kind, e.data FROM hub_work_versions v
                     JOIN hub_work_items w ON w.id = v.work
                     JOIN hub_events e ON e.seq = v.event_seq
                     WHERE w.provider = $1 AND w.host = $2 AND w.repository = $3
                       AND w.repository_id IS NOT DISTINCT FROM $4
                       AND e.at >= $5 AND e.at <= $6
                       AND ((e.kind = 'work_checkpoint'
                             AND v.snapshot::jsonb #>> '{current,kind}' IN ('decision', 'finish'))
                            OR (e.kind = 'work_transition' AND v.state = 'finished'
                                AND e.data::jsonb->>'transition' <> 'prune_participants'))
                       AND NOT (EXISTS (
                           SELECT 1 FROM hub_work_versions v2 JOIN hub_events e2 ON e2.seq = v2.event_seq
                           WHERE v2.work = v.work AND v2.event_seq > v.event_seq AND v2.state = 'finished'
                             AND e2.at <= $6
                             AND ((e2.kind = 'work_transition'
                                   AND e2.data::jsonb->>'transition' <> 'prune_participants')
                                  OR v2.snapshot::jsonb #>> '{current,kind}' = 'finish')))
                     ORDER BY v.event_seq DESC LIMIT $7",
                    &[
                        &who.owner.identity.provider,
                        &who.owner.identity.host,
                        &who.repository,
                        &who.repository_id,
                        &recent_since,
                        &now,
                        &fetch_limit,
                    ],
                )?
                .into_iter()
                .map(|row| {
                    let item: WorkItem = json_value(&row.get::<_, String>(2))?;
                    let kind = if item.state == WorkState::Finished {
                        WorkOutcomeKind::Completion
                    } else {
                        WorkOutcomeKind::Decision
                    };
                    Ok(WorkOutcome {
                        seq: row.get(0),
                        at: row.get(1),
                        kind,
                        item,
                        ended: WorkEnded::from_event(
                            &row.get::<_, String>(3),
                            &row.get::<_, String>(4),
                            row.get(1),
                        ),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let (event_floor, snapshot_floor) = work_retention_floors(&mut tx, &who)?;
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
                for consent in work_overlap::agreements(&mut tx, &who, &pair.left.id, now)? {
                    let other = if consent.target.work_id == pair.left.id {
                        consent.accepted.as_ref().map(|f| f.work_id.as_str())
                    } else { Some(consent.target.work_id.as_str()) };
                    if other == Some(pair.right.id.as_str()) { pair.agreed_paths.extend(consent.paths); }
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
            let planned_issues = planning_for(&mut tx, &who, now)?;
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
        })
    }
}

// The accepted URLs include a Unix socket path.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn plaintext_tcp_needs_loopback_or_explicit_sslmode_disable() {
        for url in [
            "postgres://u:pw@127.0.0.1/db",
            "postgres://u:pw@[::1]/db",
            "postgres://u:pw@/db?host=/var/run/postgresql",
            "postgres://u:pw@db.example.com/db?sslmode=disable",
        ] {
            assert!(config(url).is_ok(), "{url}");
        }
        for url in [
            "postgres://u:pw@db.example.com/db",
            "postgres://u:pw@10.0.0.5/db?sslmode=prefer",
            "postgres://u:pw@localhost/db?hostaddr=10.0.0.5",
            "postgres://u:pw@localhost/db",
            "postgres://u:pw@db.example.com/db?sslmode=require",
        ] {
            let message = config(url).err().unwrap().to_string();
            assert!(message.contains("needs TLS"), "{url}: {message}");
            assert!(!message.contains("pw"), "{message}");
        }
        let message = config("postgres://u:pw@h:notaport/db")
            .err()
            .unwrap()
            .to_string();
        assert!(!message.contains("pw"), "{message}");
    }
}
