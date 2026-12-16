//! Pure Sans-I/O decision and state-transition helpers for Work checkpoints and transitions.
//!
//! This module contains no SQLite or PostgreSQL imports; stores supply fetched rows and apply the
//! returned mutations inside their own transactions.
use super::error_envelope::{FieldProblem, InputProblem};
use super::lead_credential::{LeadAccess, lead_access};
use super::store::Event;
use super::work::{
    AUTO_PAUSE_SUMMARY, Checkpoint, CheckpointKind, CheckpointReceipt, ClaimStatus, SourceRef,
    StoredWorkOp, WorkCheckpoint, WorkCheckpointResult, WorkItem, WorkState, WorkWho, decode_json,
    encode_json, work_event,
};
use super::work_transition::{
    self, ActorVia, Prior, WorkLifecycleReader, WorkTransitionActor, WorkTransitionRequest,
    WorkTransitionResult,
};
use super::{HubError, Result};

/// Validates `checkpoint` and produces the canonical idempotency payload stored in
/// `hub_work_checkpoint_ops.request`.
pub(super) fn prepare_request(checkpoint: &WorkCheckpoint) -> Result<String> {
    checkpoint.validate()?;
    encode_json(checkpoint)
}

/// Checks a stored `hub_work_checkpoint_ops` row for an exact retry of `checkpoint`.
pub(super) fn replay_checkpoint(
    op: &StoredWorkOp,
    item: WorkItem,
    token: &str,
    checkpoint: &WorkCheckpoint,
    request: &str,
) -> Result<WorkCheckpointResult> {
    if op.request != request {
        return Err(HubError::Invalid(
            "checkpoint operation_id was already used for another request".into(),
        ));
    }
    let committed: WorkItem = decode_json(&op.committed_snapshot)?;
    if committed.lead_token != token
        || committed.lead_session != checkpoint.session
        || committed.generation != checkpoint.generation
    {
        return Err(HubError::Invalid(
            "checkpoint operation belongs to another lead session".into(),
        ));
    }
    // The transport binding is outside the idempotency payload. A receipt from the
    // original root cannot authorize writing in a different checkout.
    if checkpoint
        .scope
        .as_ref()
        .is_some_and(|scope| !scope.is_empty())
    {
        committed.check_writing_checkout(checkpoint.checkout_id.as_deref())?;
        item.check_writing_checkout(checkpoint.checkout_id.as_deref())?;
    }
    Ok(WorkCheckpointResult {
        overlaps: Vec::new(),
        item,
        receipt: CheckpointReceipt {
            work_id: checkpoint.work_id.clone(),
            operation_id: checkpoint.operation_id.clone(),
            generation: committed.generation,
            event_seq: op.event_seq,
            replayed: true,
        },
    })
}

/// Applies a lead's scoped checkpoint to the Work's checkout binding: the first (or a rebind of
/// scope-less) Work binds `checkout`; a scoped Work registers it as another checkout when
/// `may_add`. A finish passes `false`: its availability is not checked, so it adds none.
pub(super) fn bind_checkout(
    item: &mut WorkItem,
    checkout: Option<&str>,
    may_add: bool,
) -> Result<()> {
    let Some(checkout) = checkout else {
        return item.check_writing_checkout(None);
    };
    if item.checkout_id.is_none() || item.scope.is_empty() {
        item.set_checkouts(vec![checkout.to_owned()]);
        Ok(())
    } else if may_add {
        item.add_checkout(checkout)
    } else {
        item.check_writing_checkout(Some(checkout))
    }
}

/// Checks Work state, generation fence, and lead credential access; returns whether lead carry is
/// required.
pub(super) fn check_state_and_lead(
    item: &WorkItem,
    who: &WorkWho,
    token: &str,
    checkpoint: &WorkCheckpoint,
) -> Result<bool> {
    if item.state == WorkState::Finished {
        return Err(HubError::Invalid(
            "finished work accepts no checkpoint; reopen it first".into(),
        ));
    }
    if item.generation != checkpoint.generation {
        return Err(HubError::Invalid(format!(
            "checkpoint generation is fenced; current generation is {}",
            item.generation
        )));
    }
    match lead_access(item, &who.owner.id, token, &who.agent, &checkpoint.session) {
        LeadAccess::Current => Ok(false),
        LeadAccess::Carry => Ok(true),
        LeadAccess::Refuse { message } => Err(HubError::lead_session_mismatch(message)),
    }
}

/// Enforces that an unheld Work item only accepts resume-safe checkpoint kinds and returns the
/// required `expected_updated_seq` fence.
pub(super) fn require_expected_seq(
    checkpoint: &WorkCheckpoint,
    held: bool,
    last: Option<&work_transition::LastHold>,
    state: WorkState,
) -> Result<i64> {
    if !held {
        // Reporting work on Work that holds nothing would flip it to active with nothing held.
        work_transition::needs_resume(checkpoint.kind, last, state)?;
    }
    checkpoint.expected_updated_seq.ok_or_else(|| {
        HubError::Input(
            InputProblem::new(
                "expected_updated_seq",
                FieldProblem::Missing,
                "Send the Work's current updated_seq as expected_updated_seq for a new checkpoint.",
            )
            .into_iter()
            .collect(),
        )
    })
}

/// Classifies an `expected_updated_seq != item.updated_seq` mismatch as either a clean sequence
/// conflict or an expired-receipt / changed-work refusal.
pub(super) fn sequence_conflict_error(
    expected: i64,
    current_seq: i64,
    event_floor: i64,
    missing_receipt: bool,
) -> HubError {
    if expected >= event_floor && !missing_receipt {
        HubError::WorkCheckpointSequenceConflict { current_seq }
    } else {
        HubError::Invalid(format!(
            "checkpoint receipt expired or work changed; current updated_seq is {current_seq}"
        ))
    }
}

/// Validates every `SourceRef::PriorWorkVersion` reference in order, delegating the retained-row
/// lookup to `is_retained`.
pub(super) fn validate_prior_version_refs(
    checkpoint: &WorkCheckpoint,
    mut is_retained: impl FnMut(&str, i64) -> Result<bool>,
) -> Result<()> {
    for source in &checkpoint.source_refs {
        if let SourceRef::PriorWorkVersion { work_id, event_seq } = source {
            if work_id != &checkpoint.work_id {
                return Err(HubError::Invalid(
                    "prior work version must reference the checkpoint work".into(),
                ));
            }
            if !is_retained(work_id, *event_seq)? {
                return Err(HubError::Invalid(
                    "prior work version is unavailable".into(),
                ));
            }
        }
    }
    Ok(())
}

/// Returns all `SourceRef::Work` target IDs referenced by `checkpoint`.
pub(super) fn referenced_work_ids(checkpoint: &WorkCheckpoint) -> Vec<String> {
    checkpoint
        .source_refs
        .iter()
        .filter_map(|source| match source {
            SourceRef::Work { work_id } => Some(work_id.clone()),
            _ => None,
        })
        .collect()
}

/// Output of [`apply_checkpoint`]: the `work_checkpoint` event to append, newly added legacy
/// `depends_on` work IDs, and scope keys dropped by narrowing a held Work item.
pub(super) struct AppliedCheckpoint {
    pub event: Event,
    pub added_legacy: Vec<String>,
    pub dropped_scope: Vec<String>,
}

/// Applies `checkpoint` to `item` in memory and constructs the `work_checkpoint` event.
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_checkpoint(
    item: &mut WorkItem,
    who: &WorkWho,
    token: &str,
    checkpoint: &WorkCheckpoint,
    finished: Vec<String>,
    normalized_scope: Option<Vec<String>>,
    held: bool,
    now: i64,
) -> Result<AppliedCheckpoint> {
    item.state = checkpoint.state();
    item.claim_status = ClaimStatus::Active;
    item.reported_at =
        if checkpoint.kind == CheckpointKind::Pause && checkpoint.summary == AUTO_PAUSE_SUMMARY {
            item.reported_at.or(Some(item.last_checkin_at))
        } else {
            None
        };
    item.last_checkin_at = now;
    item.next_action = checkpoint.next_action.clone();
    let previous_scope = item.scope.clone();
    if let Some(scope) = normalized_scope {
        item.scope = scope;
    }
    item.finished_paths = finished;
    checkpoint.apply_branches(item);
    if checkpoint.worktree.is_some() {
        item.worktree = checkpoint.worktree.clone();
    }
    let current = Checkpoint {
        kind: checkpoint.kind,
        summary: checkpoint.summary.clone(),
        next_action: checkpoint.next_action.clone(),
        source_refs: checkpoint.source_refs.clone(),
        at: now,
        token: token.to_owned(),
        agent: who.agent.clone(),
        session: checkpoint.session.clone(),
        generation: checkpoint.generation,
    };
    if checkpoint.kind == CheckpointKind::Blocker {
        item.blocker = Some(current.clone());
    } else if checkpoint.resolve_blocker {
        item.blocker = None;
    }
    item.current = Some(current);
    let added_legacy: Vec<String> = checkpoint
        .depends_on
        .iter()
        .filter(|id| !item.depends_on.contains(id))
        .cloned()
        .collect();
    item.depends_on = checkpoint.depends_on.clone();
    item.related_work = checkpoint.related_work.clone();
    item.updated_at = now;
    let event = work_event("work_checkpoint", item)?;
    let dropped_scope =
        if held && checkpoint.kind != CheckpointKind::Finish && item.scope != previous_scope {
            previous_scope
                .into_iter()
                .filter(|key| !item.scope.contains(key))
                .collect()
        } else {
            Vec::new()
        };
    Ok(AppliedCheckpoint {
        event,
        added_legacy,
        dropped_scope,
    })
}

/// Resolves the `WorkWho` and `ActorVia` for a `WorkTransitionActor`, rejecting disabled owners
/// and read-only tokens before any Work lookup.
pub(super) fn resolve_transition_actor(
    actor: &WorkTransitionActor<'_>,
    lookup_token: impl FnOnce(&str) -> Result<WorkWho>,
) -> Result<(WorkWho, ActorVia)> {
    let who = match actor {
        WorkTransitionActor::Agent { token } => lookup_token(token)?,
        WorkTransitionActor::Person {
            user,
            repository,
            repository_id,
            ..
        }
        | WorkTransitionActor::Policy {
            owner: user,
            repository,
            repository_id,
        } => WorkLifecycleReader::Person {
            owner: user,
            repository,
            repository_id: *repository_id,
        }
        .who(|_| unreachable!())?,
    };
    if who.read_only {
        return Err(HubError::Unauthorized);
    }
    let via = match actor {
        WorkTransitionActor::Agent { .. } => ActorVia::Agent,
        WorkTransitionActor::Person { .. } => ActorVia::Person,
        WorkTransitionActor::Policy { .. } => ActorVia::Policy,
    };
    Ok((who, via))
}

/// Checks a stored `hub_work_checkpoint_ops` row for an exact retry of a Work transition.
pub(super) fn replay_transition(
    op: &StoredWorkOp,
    item: WorkItem,
    request: &WorkTransitionRequest,
    envelope: &str,
) -> Result<WorkTransitionResult> {
    if op.request != envelope {
        return Err(HubError::Transition(
            super::work_transition::TransitionRefusal::OperationReused,
            "operation_id was already used for another request".into(),
        ));
    }
    let committed: WorkItem = decode_json(&op.committed_snapshot)?;
    Ok(WorkTransitionResult {
        holder_intents: None,
        overlaps: Vec::new(),
        item,
        receipt: Some(CheckpointReceipt {
            work_id: request.work_id.clone(),
            operation_id: request.operation_id.clone(),
            generation: committed.generation,
            event_seq: op.event_seq,
            replayed: true,
        }),
        conflict: None,
    })
}

/// Builds the [`Prior`] snapshot passed to [`work_transition::apply`] and [`work_transition::event`].
pub(super) fn prior_from_columns(
    item: &WorkItem,
    outcome_column: Option<&str>,
    basis_column: Option<&str>,
) -> Prior {
    Prior {
        lifecycle: super::work_lifecycle::WorkLifecycleState::from_columns(
            item.state,
            outcome_column,
            basis_column,
        ),
        generation: item.generation,
        lead_token: item.lead_token.clone(),
        lead_agent: item.lead_agent.clone(),
        lead_session: item.lead_session.clone(),
    }
}

#[cfg(test)]
#[path = "work_checkpoint_test.rs"]
mod tests;
