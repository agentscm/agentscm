//! Shared change-record projection over authoritative work and retained capture facts.

use crate::change_record::{
    ActionFinishV1, ActionKindV1, ActionMutationReceiptV1, ActionOutcomeV1, ActionStartV1,
    ActionSummaryV1, AgentHarnessV1, ApplicabilityV1, AssuranceBasisV1, CaptureBatchV1,
    CapturedAttributionV1, CapturedEventKindV1, CapturedEventV1, ChangeRecordSummaryV1,
    CheckResultV1, CompletenessV1, ContentAvailabilityV1, ConversationEntryV1, CoverageV1,
    DecisionAuthorKindV1, DecisionSourceRefV1, DecisionStatusV1, DecisionSummaryV1,
    DiffReferenceV1, DriftV1, IngestReceiptV1, IntentSummaryV1, MAX_PROJECTED_DECISION_REFS,
    MAX_PROJECTED_SCOPE, RecipeProvenanceV1, ReviewProjectionV1, SessionCoverageV1, SessionSetupV1,
    SourceBindingV1, SubjectSummaryV1, UnknownFactV1,
};

use super::capacity::CapacityLimit;
use super::viewer::Viewer;
use super::work::{
    Checkpoint, SourceRef, WorkItem, WorkState, WorkWho, decode_json, encode_json,
    work_payload_row_bytes,
};
use super::work_http::actionable_status;
use super::{HubError, Result};

pub(super) const MAX_CHANGE_EVENTS_PER_SESSION: i64 = 100_000;
pub(super) const MAX_CHANGE_ACTIONS_PER_WORK: i64 = 10_000;
pub(super) const MAX_CHANGE_OPERATIONS_PER_WORK: i64 = 120_000;
pub(super) const SHARED_BODY_COLUMN_COUNT: usize = 17;

/// Lifecycle of one shared-conversation body declaration, keyed by (work, digest, author).
/// `Declared` means an accepted event named the body but its author uploaded no bytes. The object
/// is shared by every author's row for the same digest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SharedBodyState {
    Declared,
    Available,
    Expired,
    Deleted,
}

impl SharedBodyState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Declared => "declared",
            Self::Available => "available",
            Self::Expired => "expired",
            Self::Deleted => "deleted",
        }
    }

    pub(super) fn parse(value: &str) -> Result<Self> {
        match value {
            "declared" => Ok(Self::Declared),
            "available" => Ok(Self::Available),
            "expired" => Ok(Self::Expired),
            "deleted" => Ok(Self::Deleted),
            other => Err(HubError::Unavailable(format!(
                "unknown shared body state {other}"
            ))),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedBodyRow {
    pub work: String,
    pub digest: String,
    /// The human user whose token declared the body. Only they and Hub admins delete it; readers
    /// follow the repository's conversation sharing (see `change_record_http`).
    pub author: String,
    pub size_bytes: u64,
    pub session_id: String,
    pub generation: i64,
    pub event_id: String,
    pub sequence: u64,
    pub declared_token: String,
    pub declared_at: i64,
    pub state: SharedBodyState,
    pub uploaded_at: Option<i64>,
    pub expires_at: Option<i64>,
    pub deleted_at: Option<i64>,
    pub deleted_by: Option<String>,
    pub physical_deleted_at: Option<i64>,
    /// Failed object removals so far; drives the sweep's retry backoff.
    pub delete_attempts: i64,
}

impl SharedBodyRow {
    /// The state a reader must act on at `now`: a body is expired from its `expires_at` even
    /// before the sweep records it.
    pub fn state_at(&self, now: i64) -> SharedBodyState {
        match (self.state, self.expires_at) {
            (SharedBodyState::Available, Some(expires)) if now >= expires => {
                SharedBodyState::Expired
            }
            (state, _) => state,
        }
    }

    /// What a listing says about the body at `now`. A missing or corrupt object is not visible
    /// here; reading the body reports it.
    fn availability_at(&self, now: i64) -> ContentAvailabilityV1 {
        match self.state_at(now) {
            SharedBodyState::Declared => ContentAvailabilityV1::Local,
            SharedBodyState::Available => ContentAvailabilityV1::Shared,
            SharedBodyState::Expired => ContentAvailabilityV1::Expired,
            SharedBodyState::Deleted => ContentAvailabilityV1::Deleted,
        }
    }

    /// The listing entry for this body and the retained JSON of the event that declared it.
    pub(super) fn conversation_entry(
        &self,
        event: &str,
        session: &str,
        observed_at: i64,
        now: i64,
    ) -> Result<ConversationEntryV1> {
        let event: CapturedEventV1 = serde_json::from_str(event)
            .map_err(|error| HubError::Unavailable(error.to_string()))?;
        let session: crate::change_record::SessionIdentityV1 = serde_json::from_str(session)
            .map_err(|error| HubError::Unavailable(error.to_string()))?;
        Ok(ConversationEntryV1 {
            session_id: self.session_id.clone(),
            generation: Some(self.generation),
            harness: Some(session.harness),
            tool: event.tool,
            sequence: self.sequence,
            event_id: self.event_id.clone(),
            kind: event.kind,
            observed_at,
            digest: self.digest.clone(),
            size_bytes: self.size_bytes,
            availability: self.availability_at(now),
            expires_at: self.expires_at,
            // The user id; the read swaps in the login (`conversation_page`).
            author: Some(self.author.clone()),
        })
    }
}

/// The one access rule for shared conversation bodies and their listing, for reading and
/// deleting alike: the human who declared the body (through any of their tokens) and Hub admins.
/// The Work owner has no access of their own. Every HTTP and MCP path goes through this; the
/// listing applies it in the store query.
pub fn conversation_readable(author: &str, caller: &str, admin: bool) -> bool {
    admin || author == caller
}

/// Whose shared bodies a listing covers besides the caller's own, which it always covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConversationAudience {
    /// Nobody else's.
    Own,
    /// Every author who has not opted out of sharing in the repository: what a reader sees while
    /// the repository shares. Opting out hides what the author shared before as well.
    Sharing,
    /// Every author's: a Hub admin.
    Everyone,
}

/// Every declaration of one digest in a Work, with who is asking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedBodyAccess {
    pub rows: Vec<SharedBodyRow>,
    /// The caller's human owner.
    pub caller: String,
}

impl SharedBodyAccess {
    /// The caller's own declaration, whatever its state.
    pub fn own(&self) -> Option<&SharedBodyRow> {
        self.rows.iter().find(|row| row.author == self.caller)
    }

    /// The declaration a read or delete acts on: an available one (the caller's own first), else
    /// the caller's own, else for an admin the first of the others. `None` means the caller may not act, whether or not the digest
    /// exists.
    pub fn accessible(&self, admin: bool, now: i64) -> Option<&SharedBodyRow> {
        self.rows
            .iter()
            .filter(|row| conversation_readable(&row.author, &self.caller, admin))
            .min_by_key(|row| {
                (
                    row.state_at(now) != SharedBodyState::Available,
                    row.author != self.caller,
                )
            })
    }
}

#[derive(Clone, Debug)]
pub struct StoredActionV1 {
    pub start: ActionStartV1,
    pub finish: Option<ActionFinishV1>,
    pub source_id: String,
    pub author_token: String,
}

#[derive(Clone, Debug, Default)]
pub struct SessionStatsV1 {
    pub count: usize,
    pub gap_count: usize,
    pub complete_count: usize,
    pub setup_observation_count: usize,
    pub usage_observation_count: usize,
    /// Latest setup per session (at most `MAX_PROJECTED_SESSION_SETUPS`) and the count beyond them.
    pub setups: Vec<SessionSetupV1>,
    pub setups_omitted: u64,
}

#[derive(Clone, Debug)]
pub struct StoredDecisionV1 {
    pub event_seq: i64,
    pub checkpoint: Checkpoint,
}

/// The record as `viewer` may see it: another owner's captured sessions by their digests.
pub fn project(
    item: &WorkItem,
    sessions: SessionStatsV1,
    action: Option<StoredActionV1>,
    decision: Option<StoredDecisionV1>,
    as_of: i64,
    viewer: Viewer<'_>,
) -> ChangeRecordSummaryV1 {
    let session_coverage = if sessions.count == 0 {
        CoverageV1::Unknown
    } else if sessions.gap_count == 0 && sessions.complete_count == sessions.count {
        CoverageV1::Complete
    } else {
        CoverageV1::Partial
    };
    let subject = action.as_ref().map(|stored| SubjectSummaryV1 {
        source_id: stored.source_id.clone(),
        source_kind: stored.start.source.kind(),
        source: stored.start.source.clone(),
    });
    let latest_action = action.as_ref().map(|stored| action_summary(item, stored));
    let captured_by = action.as_ref().and_then(|stored| {
        let participant = item.participants.iter().find(|participant| {
            participant.token == stored.author_token
                && participant.session == stored.start.session_id
        })?;
        let mut session_id = stored.start.session_id.clone();
        viewer.session(
            Some(&participant.owner),
            &participant.token,
            &mut session_id,
        );
        let mut agent = participant.agent.clone();
        viewer.label(Some(&participant.owner), &mut agent);
        Some(CapturedAttributionV1 { agent, session_id })
    });
    let diff = action.as_ref().map(|stored| match &stored.start.source {
        SourceBindingV1::Native {
            repository,
            revision,
            change_id,
            ..
        } => DiffReferenceV1::Native {
            repository: repository.clone(),
            revision: revision.clone(),
            change_id: change_id.clone(),
        },
        SourceBindingV1::Git {
            repository,
            worktree_id,
            base,
            head,
            dirty,
            untracked_count,
            omissions,
            snapshot_coverage,
            ..
        } => DiffReferenceV1::Git {
            repository: repository.clone(),
            worktree_id: worktree_id.clone(),
            base: base.clone(),
            head: head.clone(),
            dirty: *dirty,
            untracked_count: *untracked_count,
            omissions: omissions.clone(),
            snapshot_coverage: *snapshot_coverage,
        },
    });
    let result_coverage = latest_action
        .as_ref()
        .map_or(CoverageV1::Unknown, |action| {
            if action.result == CheckResultV1::Unknown {
                CoverageV1::Unknown
            } else {
                action.coverage
            }
        });
    let setup_coverage = if sessions.setup_observation_count == 0 {
        CoverageV1::Unknown
    } else {
        CoverageV1::Partial
    };
    let usage_coverage = if sessions.usage_observation_count == 0 {
        CoverageV1::Unknown
    } else {
        CoverageV1::Partial
    };
    let mut unknowns = Vec::new();
    if session_coverage == CoverageV1::Unknown {
        unknowns.push(UnknownFactV1::CaptureCoverage);
    }
    if latest_action.is_none() {
        unknowns.extend([
            UnknownFactV1::SourceApplicability,
            UnknownFactV1::RecipeIdentity,
            UnknownFactV1::Result,
        ]);
    } else if let Some(action) = &latest_action {
        if action.recipe_provenance != RecipeProvenanceV1::ConfiguredExactMatch {
            unknowns.push(UnknownFactV1::RecipeIdentity);
        }
        if action.applicability == ApplicabilityV1::Unknown {
            unknowns.push(UnknownFactV1::SourceApplicability);
        }
        if action.result == CheckResultV1::Unknown {
            unknowns.push(UnknownFactV1::Result);
        }
    }
    if setup_coverage == CoverageV1::Unknown {
        unknowns.push(UnknownFactV1::SetupIdentity);
    }
    if usage_coverage == CoverageV1::Unknown {
        unknowns.push(UnknownFactV1::Usage);
    }
    unknowns.push(UnknownFactV1::HumanDecision);
    let decision = decision_summary(item, decision, viewer);
    let mut session_setups = sessions.setups;
    for setup in &mut session_setups {
        // Capture comes from a participant's session; a parent session is that same agent's.
        let (owner, token) = Viewer::capturer(
            &item.participants,
            &setup.session_id,
            (None, &item.lead_token),
        );
        let sessions = std::iter::once(&mut setup.session_id).chain(&mut setup.parent_session_id);
        for session in sessions {
            viewer.session(owner, token, session);
        }
    }
    let review_concerns =
        review_concerns(session_coverage, latest_action.as_ref(), action.as_ref());
    let encoded_repository = item.repository.replace('/', "%2F");
    ChangeRecordSummaryV1 {
        schema_version: crate::change_record::SCHEMA_VERSION_V1,
        work_id: item.id.clone(),
        generation: item.generation,
        updated_seq: item.updated_seq,
        as_of,
        intent: IntentSummaryV1 {
            title: item.title.clone(),
            description: item.description.clone(),
            repository: item.repository.clone(),
            branch: item.branch.clone(),
            provenance: match item.source {
                super::work::WorkSource::Native { .. } => "native",
                super::work::WorkSource::Forge { .. } => "forge",
            }
            .into(),
            scope: item
                .scope
                .iter()
                .take(MAX_PROJECTED_SCOPE)
                .cloned()
                .collect(),
            scope_omitted: item.scope.len().saturating_sub(MAX_PROJECTED_SCOPE),
        },
        subject,
        sessions: SessionCoverageV1 {
            count: sessions.count,
            coverage: session_coverage,
            gaps: sessions.gap_count,
        },
        session_setups,
        session_setups_omitted: sessions.setups_omitted,
        latest_action,
        decision,
        next_action: item.next_action.clone(),
        completeness: CompletenessV1 {
            events: session_coverage,
            source: action
                .as_ref()
                .map_or(CoverageV1::Unknown, |stored| stored.start.source.coverage()),
            // Digests supplied by the capture caller identify bytes but do not prove setup provenance.
            setup: setup_coverage,
            recipe: action.as_ref().map_or(CoverageV1::Unknown, |stored| {
                if stored.start.recipe_provenance == RecipeProvenanceV1::ConfiguredExactMatch {
                    CoverageV1::Partial
                } else {
                    CoverageV1::Unknown
                }
            }),
            result: result_coverage,
            usage: usage_coverage,
        },
        unknowns,
        review: Some(ReviewProjectionV1 {
            captured_by,
            diff,
            actual_scope: CoverageV1::Unknown,
            concerns: review_concerns,
            detail_links: vec![
                format!(
                    "/v1/hub/repos/{}/change-records/{}",
                    encoded_repository, item.id
                ),
                format!(
                    "/v1/hub/repos/{}/change-records/{}/conversation",
                    encoded_repository, item.id
                ),
                "/v1/hub/standup/status".into(),
            ],
            next_actor: None,
            supported_action: None,
            establishes_approval: false,
        }),
    }
}

/// Add operational guidance only when a non-atomic status read names the exact Work version.
/// A missing, failed or stale status read leaves the bounded capture projection explicitly
/// unknown; it never promotes older evidence to current.
pub fn enrich_actionable_status(
    summary: &mut ChangeRecordSummaryV1,
    status: Option<&actionable_status::ActionableStatus>,
) {
    let Some(review) = summary.review.as_mut() else {
        return;
    };
    let Some(row) = status.and_then(|status| {
        status.work.iter().find(|row| {
            row.work_id == summary.work_id
                && row.generation == summary.generation
                && row.updated_seq == summary.updated_seq
        })
    }) else {
        if !review
            .concerns
            .iter()
            .any(|value| value == "actionable_status_unavailable_or_stale")
        {
            review
                .concerns
                .push("actionable_status_unavailable_or_stale".into());
        }
        return;
    };
    review.next_actor = Some(actionable_status::recipient_label(&row.recipient));
    review.supported_action = Some(row.action.clone());
    review
        .concerns
        .retain(|value| value != "supported_next_action_requires_actionable_status");
}

fn review_concerns(
    sessions: CoverageV1,
    latest: Option<&ActionSummaryV1>,
    stored: Option<&StoredActionV1>,
) -> Vec<String> {
    let mut concerns = Vec::new();
    if sessions != CoverageV1::Complete {
        concerns.push("capture_history_incomplete_or_unknown".into());
    }
    if latest.is_none() {
        concerns.push("no_captured_action".into());
    }
    if latest.is_some_and(|action| action.outcome != ActionOutcomeV1::Succeeded) {
        concerns.push("latest_execution_not_successful".into());
    }
    if latest.is_some_and(|action| action.result != CheckResultV1::Passed) {
        concerns.push("latest_check_not_passing".into());
    }
    if latest.is_some_and(|action| action.applicability != ApplicabilityV1::Current) {
        concerns.push("current_source_applicability_not_established".into());
    }
    if let Some(stored) = stored
        && let SourceBindingV1::Git {
            dirty,
            untracked_count,
            omissions,
            ..
        } = &stored.start.source
    {
        if *dirty || *untracked_count > 0 {
            concerns.push("captured_source_dirty_or_untracked".into());
        }
        if !omissions.is_empty() {
            concerns.push("captured_source_has_omissions".into());
        }
    }
    concerns.push("actual_changed_scope_requires_source_diff".into());
    concerns.push("supported_next_action_requires_actionable_status".into());
    concerns.push("approval_and_readiness_not_established".into());
    concerns
}

fn decision_summary(
    item: &WorkItem,
    stored: Option<StoredDecisionV1>,
    viewer: Viewer<'_>,
) -> DecisionSummaryV1 {
    let Some(mut stored) = stored else {
        return DecisionSummaryV1 {
            status: DecisionStatusV1::Missing,
            reference: None,
            summary: None,
            source_refs: Vec::new(),
            source_refs_omitted: 0,
            author_kind: None,
            author_agent: None,
            at: None,
            generation: None,
        };
    };
    let source_refs_omitted = stored
        .checkpoint
        .source_refs
        .len()
        .saturating_sub(MAX_PROJECTED_DECISION_REFS);
    let author = item
        .participants
        .iter()
        .find(|p| p.token == stored.checkpoint.token && p.session == stored.checkpoint.session)
        .map(|p| p.owner.as_str());
    viewer.label(author, &mut stored.checkpoint.agent);
    let reporter = (author, stored.checkpoint.token.as_str());
    DecisionSummaryV1 {
        // A Work Decision is an authorized agent checkpoint. It does not prove human approval.
        status: DecisionStatusV1::Proposed,
        reference: Some(format!("work:{}:event:{}", item.id, stored.event_seq)),
        summary: Some(stored.checkpoint.summary),
        source_refs: stored
            .checkpoint
            .source_refs
            .into_iter()
            .take(MAX_PROJECTED_DECISION_REFS)
            .map(|reference| match reference {
                SourceRef::RepositoryPath { path, line } => {
                    DecisionSourceRefV1::RepositoryPath { path, line }
                }
                SourceRef::Commit { oid, path } => DecisionSourceRefV1::Commit { oid, path },
                SourceRef::Work { work_id } => DecisionSourceRefV1::Work { work_id },
                SourceRef::CapturedEvent {
                    mut session_id,
                    event_id,
                } => {
                    let (owner, token) =
                        Viewer::capturer(&item.participants, &session_id, reporter);
                    viewer.session(owner, token, &mut session_id);
                    DecisionSourceRefV1::CapturedEvent {
                        session_id,
                        event_id,
                    }
                }
                SourceRef::PriorWorkVersion { work_id, event_seq } => {
                    DecisionSourceRefV1::PriorWorkVersion { work_id, event_seq }
                }
            })
            .collect(),
        source_refs_omitted,
        author_kind: Some(DecisionAuthorKindV1::Agent),
        author_agent: Some(stored.checkpoint.agent),
        at: Some(stored.checkpoint.at),
        generation: Some(stored.checkpoint.generation),
    }
}

fn action_summary(item: &WorkItem, stored: &StoredActionV1) -> ActionSummaryV1 {
    let (outcome, result, assurance, coverage, finished_at, drift, availability) =
        stored.finish.as_ref().map_or_else(
            || {
                (
                    ActionOutcomeV1::Unknown,
                    CheckResultV1::Unknown,
                    AssuranceBasisV1::CallerAsserted,
                    CoverageV1::Unknown,
                    None,
                    DriftV1::Unknown,
                    ContentAvailabilityV1::Missing,
                )
            },
            |finish| {
                (
                    finish.outcome,
                    finish.result,
                    finish.assurance,
                    finish.coverage,
                    Some(finish.finished_at),
                    finish.drift,
                    aggregate_availability(&finish.output_artifacts),
                )
            },
        );
    let applicability = if stored.start.generation != item.generation
        || !matches!(drift, DriftV1::NoneObserved | DriftV1::Unknown)
    {
        ApplicabilityV1::Stale
    } else {
        // The stored work generation alone cannot prove the Git/native source is still current.
        ApplicabilityV1::Unknown
    };
    ActionSummaryV1 {
        action_id: stored.start.action_id.clone(),
        source_id: stored.source_id.clone(),
        kind: stored.start.kind,
        outcome,
        recipe_provenance: stored.start.recipe_provenance,
        recipe_digest: stored.start.recipe_digest.clone(),
        setup_digest: stored.start.setup_digest.clone(),
        result,
        applicability,
        assurance,
        coverage,
        evidence_availability: availability,
        started_at: stored.start.started_at,
        finished_at,
        drift,
    }
}

fn aggregate_availability(
    artifacts: &[crate::change_record::ArtifactRefV1],
) -> ContentAvailabilityV1 {
    use ContentAvailabilityV1 as Availability;
    for state in [
        Availability::IntegrityFailure,
        Availability::Denied,
        Availability::Deleted,
        Availability::Expired,
        Availability::Missing,
    ] {
        if artifacts
            .iter()
            .any(|artifact| artifact.availability == state)
        {
            return state;
        }
    }
    if artifacts.is_empty() {
        Availability::Missing
    } else if artifacts
        .iter()
        .all(|artifact| artifact.availability == Availability::Shared)
    {
        Availability::Shared
    } else if artifacts
        .iter()
        .all(|artifact| artifact.availability == Availability::Local)
    {
        Availability::Local
    } else if artifacts
        .iter()
        .all(|artifact| artifact.availability == Availability::External)
    {
        Availability::External
    } else {
        Availability::Mixed
    }
}

/// Stored idempotency receipt row from `hub_change_operations`.
pub(super) struct StoredChangeOp {
    pub author_token: String,
    pub kind: String,
    pub request: String,
    pub response: String,
}

pub(super) fn replay_ingest_op(
    op: &StoredChangeOp,
    token: &str,
    request: &str,
) -> Result<IngestReceiptV1> {
    if op.author_token == token && op.kind == "event_batch" && op.request == request {
        let mut receipt: IngestReceiptV1 = decode_json(&op.response)?;
        receipt.replayed = true;
        return Ok(receipt);
    }
    Err(HubError::Invalid(
        "operation_id is already used by a different capture request".into(),
    ))
}

pub(super) fn replay_action_op(
    op: &StoredChangeOp,
    token: &str,
    expected_kind: &str,
    request: &str,
) -> Result<ActionMutationReceiptV1> {
    if op.author_token == token && op.kind == expected_kind && op.request == request {
        let mut receipt: ActionMutationReceiptV1 = decode_json(&op.response)?;
        receipt.replayed = true;
        return Ok(receipt);
    }
    Err(HubError::Invalid(
        "operation_id is already used by a different action request".into(),
    ))
}

/// Retained per-session capture lifecycle counters updated incrementally in O(batch).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SessionLifecycle {
    pub retained_events: i64,
    pub retained_watermark: i64,
    pub start_count: i64,
    pub start_sequence: Option<i64>,
    pub end_count: i64,
    pub end_sequence: Option<i64>,
}

impl SessionLifecycle {
    pub(super) fn record_event(&mut self, event: &CapturedEventV1) {
        let sequence = event.sequence as i64;
        self.retained_events += 1;
        self.retained_watermark = self.retained_watermark.max(sequence);
        // A compaction restart continues the same session, not a second origin. A boundary
        // sequence is kept only while exactly one such event is retained.
        if event.kind == CapturedEventKindV1::SessionStarted
            && event.boundary.as_deref() != Some("compact")
        {
            self.start_count += 1;
            self.start_sequence = (self.start_count == 1).then_some(sequence);
        }
        if event.kind == CapturedEventKindV1::SessionEnded {
            self.end_count += 1;
            self.end_sequence = (self.end_count == 1).then_some(sequence);
        }
    }

    pub(super) fn lifecycle_valid(&self) -> bool {
        self.start_sequence == Some(1)
            && self.end_sequence == Some(self.retained_watermark)
            && self.retained_watermark > 1
    }
}

pub(super) fn check_shared_body_size(declared: Option<i64>, size: i64) -> Result<()> {
    if declared.is_some_and(|declared| declared != size) {
        return Err(HubError::Invalid(
            "shared body digest was already declared with a different size".into(),
        ));
    }
    Ok(())
}

pub(super) fn check_existing_event(
    stored_sequence: i64,
    stored_encoded: &str,
    event: &CapturedEventV1,
    encoded: &str,
) -> Result<()> {
    if stored_sequence == event.sequence as i64 && stored_encoded == encoded {
        return Ok(());
    }
    Err(HubError::Invalid(
        "event_id is already used by different capture data".into(),
    ))
}

pub(super) fn check_ingest_capacity(
    who: &WorkWho,
    retained_events: i64,
    retained_operations: i64,
) -> Result<()> {
    if retained_events > MAX_CHANGE_EVENTS_PER_SESSION
        || retained_operations >= MAX_CHANGE_OPERATIONS_PER_WORK
    {
        return Err(who.capacity(CapacityLimit::ChangeRecords));
    }
    Ok(())
}

pub(super) fn ingest_capture_bytes(request_len: usize, new_event_bytes: i64) -> Result<i64> {
    work_payload_row_bytes(request_len)?
        .checked_add(new_event_bytes)
        .ok_or_else(|| HubError::Invalid("change capture size is too large".into()))
}

/// Permits an MCP-only lead session to record its final turn summary immediately after a
/// `Finish` or `Handover` checkpoint commits, matching `work_usage`'s post-finish allowance.
pub(super) fn allows_mcp_terminal_turn_summary(
    item: &WorkItem,
    token: &str,
    batch: &CaptureBatchV1,
) -> bool {
    matches!(item.state, WorkState::Finished | WorkState::Handover)
        && item.generation == batch.generation
        && item.lead_token == token
        && item.lead_session == batch.session.session_id
        && batch.session.harness == AgentHarnessV1::Mcp
        && batch
            .events
            .iter()
            .all(|event| event.kind == CapturedEventKindV1::AssistantMessage)
}

pub(super) fn validate_action_start(start: &ActionStartV1, now: i64) -> Result<String> {
    start.validate()?;
    let request = encode_json(start)?;
    if start.started_at > now.saturating_add(300) {
        return Err(HubError::Invalid(
            "action start time is too far in the future".into(),
        ));
    }
    Ok(request)
}

pub(super) fn check_action_start_scope(
    who: &WorkWho,
    item: &WorkItem,
    start: &ActionStartV1,
) -> Result<()> {
    if !item.state.accepts_capture() || item.generation != start.generation {
        return Err(HubError::Invalid("action work is no longer current".into()));
    }
    if start.source.repository() != who.repository {
        return Err(HubError::Invalid(
            "action source belongs to another repository".into(),
        ));
    }
    Ok(())
}

pub(super) fn check_action_start_capacity(
    who: &WorkWho,
    action_count: i64,
    operation_count: i64,
) -> Result<()> {
    if action_count >= MAX_CHANGE_ACTIONS_PER_WORK
        || operation_count >= MAX_CHANGE_OPERATIONS_PER_WORK
    {
        return Err(who.capacity(CapacityLimit::ChangeRecords));
    }
    Ok(())
}

pub(super) fn validate_action_finish(finish: &ActionFinishV1, now: i64) -> Result<String> {
    finish.validate()?;
    if finish.assurance != AssuranceBasisV1::CallerAsserted {
        return Err(HubError::Invalid(
            "agent capture can only record caller_asserted assurance".into(),
        ));
    }
    let request = encode_json(finish)?;
    if finish.finished_at > now.saturating_add(300) {
        return Err(HubError::Invalid(
            "action finish time is too far in the future".into(),
        ));
    }
    Ok(request)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn check_action_finish_state(
    token: &str,
    finish: &ActionFinishV1,
    author: &str,
    generation: i64,
    started_at: i64,
    already_finished: bool,
    start_request: &str,
) -> Result<()> {
    if author != token || generation != finish.generation {
        return Err(HubError::Invalid(
            "action finish author or generation changed".into(),
        ));
    }
    let retained_start: ActionStartV1 = decode_json(start_request)?;
    if retained_start.kind == ActionKindV1::Execution && finish.result != CheckResultV1::Unknown {
        return Err(HubError::Invalid(
            "execution actions cannot assert verification results".into(),
        ));
    }
    if retained_start.kind == ActionKindV1::Verification
        && retained_start.recipe_provenance != RecipeProvenanceV1::ConfiguredExactMatch
        && matches!(finish.result, CheckResultV1::Passed | CheckResultV1::Failed)
    {
        return Err(HubError::Invalid(
            "verification result requires an exact configured recipe".into(),
        ));
    }
    if already_finished {
        return Err(HubError::Invalid("action is already finished".into()));
    }
    if finish.finished_at < started_at {
        return Err(HubError::Invalid("action finish precedes its start".into()));
    }
    Ok(())
}

pub(super) fn action_capture_bytes(request_len: usize) -> Result<i64> {
    work_payload_row_bytes(request_len)?
        .checked_mul(2)
        .ok_or_else(|| HubError::Invalid("change capture size is too large".into()))
}

pub(super) fn decode_stored_action(
    start: &str,
    finish: Option<&str>,
    source_id: String,
    author_token: String,
) -> Result<StoredActionV1> {
    Ok(StoredActionV1 {
        start: decode_json(start)?,
        finish: finish.map(decode_json).transpose()?,
        source_id,
        author_token,
    })
}

pub(super) fn decode_stored_decision(event_seq: i64, snapshot: &str) -> Result<StoredDecisionV1> {
    let retained: WorkItem = decode_json(snapshot)?;
    Ok(StoredDecisionV1 {
        event_seq,
        checkpoint: retained.current.ok_or_else(|| {
            HubError::Unavailable("retained decision checkpoint is missing".into())
        })?,
    })
}

#[cfg(test)]
#[path = "change_record_test.rs"]
mod store_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn summary_for_status() -> ChangeRecordSummaryV1 {
        serde_json::from_value(json!({
            "schema_version":1,"work_id":format!("wrk_{}", "a".repeat(32)),"generation":2,
            "updated_seq":17,"as_of":20,
            "intent":{"title":"status fixture","repository":"acme/widgets","provenance":"forge","scope":[],"scope_omitted":0},
            "subject":null,"sessions":{"count":0,"coverage":"unknown","gaps":0},
            "latest_action":null,
            "decision":{"status":"missing","reference":null,"summary":null,"source_refs":[],"source_refs_omitted":0,"author_kind":null,"author_agent":null,"at":null,"generation":null},
            "next_action":"agent-reported follow-up",
            "completeness":{"events":"unknown","source":"unknown","setup":"unknown","recipe":"unknown","result":"unknown","usage":"unknown"},
            "unknowns":["human_decision"],
            "review":{"captured_by":null,"diff":null,"actual_scope":"unknown","concerns":["supported_next_action_requires_actionable_status"],"detail_links":[],"next_actor":null,"supported_action":null,"establishes_approval":false}
        })).unwrap()
    }

    fn status_for(summary: &ChangeRecordSummaryV1) -> actionable_status::ActionableStatus {
        let mut status: actionable_status::ActionableStatus =
            serde_json::from_str(include_str!("fixtures/actionable-status.json")).unwrap();
        let row = status.work.first_mut().unwrap();
        row.work_id = summary.work_id.clone();
        row.generation = summary.generation;
        row.updated_seq = summary.updated_seq;
        row.action = "Ask the owner for a decision.".into();
        row.recipient.kind = actionable_status::RecipientKind::Person;
        row.recipient.login = Some("builder".into());
        status
    }

    fn row(author: &str, state: SharedBodyState) -> SharedBodyRow {
        SharedBodyRow {
            work: "w".into(),
            digest: "0".repeat(64),
            author: author.into(),
            size_bytes: 1,
            session_id: "s".into(),
            generation: 1,
            event_id: "e".into(),
            sequence: 1,
            declared_token: "t".into(),
            declared_at: 1,
            state,
            uploaded_at: Some(1),
            expires_at: Some(10),
            deleted_at: None,
            deleted_by: None,
            physical_deleted_at: None,
            delete_attempts: 0,
        }
    }

    #[test]
    fn only_the_author_and_admins_may_act_and_an_admin_prefers_a_live_copy() {
        assert!(conversation_readable("a", "a", false));
        assert!(!conversation_readable("a", "b", false));
        assert!(conversation_readable("a", "b", true));
        let access = SharedBodyAccess {
            rows: vec![
                row("a", SharedBodyState::Deleted),
                row("b", SharedBodyState::Available),
            ],
            caller: "c".into(),
        };
        assert!(access.own().is_none() && access.accessible(false, 0).is_none());
        assert_eq!(access.accessible(true, 0).unwrap().author, "b");
        // Past its deadline the available copy is no better than the deleted one.
        assert_eq!(access.accessible(true, 10).unwrap().author, "a");
        let access = SharedBodyAccess {
            caller: "a".into(),
            ..access
        };
        assert_eq!(access.accessible(false, 0).unwrap().author, "a");
        // An admin prefers a live copy even over their own deleted one; others only see their own.
        assert_eq!(access.accessible(true, 0).unwrap().author, "b");
        assert!(
            SharedBodyAccess {
                rows: vec![],
                caller: "a".into()
            }
            .accessible(true, 0)
            .is_none()
        );
    }

    #[test]
    fn available_bodies_expire_at_their_deadline_before_any_sweep() {
        let mut row = row("a", SharedBodyState::Available);
        assert_eq!(row.state_at(9), SharedBodyState::Available);
        assert_eq!(row.state_at(10), SharedBodyState::Expired);
        row.state = SharedBodyState::Deleted;
        assert_eq!(row.state_at(99), SharedBodyState::Deleted);
    }

    #[test]
    fn availability_is_not_inferred_from_result() {
        assert_eq!(aggregate_availability(&[]), ContentAvailabilityV1::Missing);
    }

    #[test]
    fn actionable_status_enrichment_requires_the_exact_work_version() {
        let mut exact = summary_for_status();
        let status = status_for(&exact);
        enrich_actionable_status(&mut exact, Some(&status));
        let review = exact.review.as_ref().unwrap();
        assert_eq!(review.next_actor.as_deref(), Some("builder"));
        assert_eq!(
            review.supported_action.as_deref(),
            Some("Ask the owner for a decision.")
        );
        assert!(exact.unknowns.contains(&UnknownFactV1::HumanDecision));

        let mut stale = summary_for_status();
        stale.updated_seq += 1;
        enrich_actionable_status(&mut stale, Some(&status));
        let review = stale.review.as_ref().unwrap();
        assert!(review.supported_action.is_none());
        assert!(
            review
                .concerns
                .iter()
                .any(|value| value == "actionable_status_unavailable_or_stale")
        );

        let mut unavailable = summary_for_status();
        enrich_actionable_status(&mut unavailable, None);
        assert!(
            unavailable
                .review
                .unwrap()
                .concerns
                .iter()
                .any(|value| value == "actionable_status_unavailable_or_stale")
        );
    }
}
