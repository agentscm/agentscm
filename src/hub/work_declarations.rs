//! Pure Sans-I/O transition core for caller-declared Work PR sets and prerequisites.
use super::store::Event;
use super::work::{
    CheckpointReceipt, StoredWorkOp, WorkItem, WorkWho, decode_json, encode_json,
    work_payload_row_bytes, work_transition_payload_bytes,
};
use super::work_links;
use super::work_reconciliation::{WorkDeclarations, WorkDeclarationsUpdate};
use super::{HubError, Result};

fn invalid(message: &str) -> HubError {
    HubError::Invalid(message.into())
}

pub(super) fn decode_declarations(snapshot: &str) -> Result<WorkDeclarations> {
    decode_json(snapshot)
}

/// Canonicalized declarations update ready for idempotency checks and transition decisions.
pub(super) struct PreparedDeclarations {
    pub repository_id: i64,
    pub canonical: WorkDeclarationsUpdate,
    pub request: String,
}

pub(super) fn prepare_declarations_request(
    who: &WorkWho,
    update: &WorkDeclarationsUpdate,
) -> Result<PreparedDeclarations> {
    let repository_id = work_links::trusted_repository_id(who)?;
    let normalized = update
        .declarations
        .normalized(repository_id, &update.work_id)?;
    let mut canonical = update.clone();
    canonical.declarations = normalized;
    let request = encode_json(&serde_json::json!({
        "operation": "work_declarations",
        "update": canonical
    }))?;
    Ok(PreparedDeclarations {
        repository_id,
        canonical,
        request,
    })
}

/// Verifies an idempotent replay of `work_declarations_set` against the committed Work snapshot.
pub(super) fn decide_declarations_replay(
    who: &WorkWho,
    work_id: &str,
    op: &StoredWorkOp,
    update: &WorkDeclarationsUpdate,
    request: &str,
) -> Result<CheckpointReceipt> {
    if op.request != request {
        return Err(invalid("operation_id was already used for another request"));
    }
    let committed: WorkItem = decode_json(&op.committed_snapshot)?;
    update.authorize(who, &committed)?;
    Ok(CheckpointReceipt {
        work_id: work_id.to_owned(),
        operation_id: update.operation_id.clone(),
        generation: committed.generation,
        event_seq: op.event_seq,
        replayed: true,
    })
}

/// Prepared declarations update waiting for the store's monotonic `event_seq` and version write.
pub(super) struct DeclarationsWrite {
    pub item: WorkItem,
    pub event: Event,
    pub declared_snapshot: String,
    old_bytes: i64,
    request_bytes: i64,
}

/// Pure Sans-I/O transition core for `work_declarations_set` after `authorize`, `check_current`,
/// and repository-scoped `relation_targets` checks have succeeded.
pub(super) fn decide_declarations_set(
    who: &WorkWho,
    item: WorkItem,
    old_snapshot: &str,
    declaration_seq: i64,
    prepared: &PreparedDeclarations,
    now: i64,
) -> Result<DeclarationsWrite> {
    let old_declarations = decode_declarations(old_snapshot)?;
    if declaration_seq > 0 && old_declarations == prepared.canonical.declarations {
        return Err(invalid("declarations are unchanged"));
    }
    let mut next_item = item;
    next_item.updated_at = now;
    let mut event = Event::new(
        "work_pr_link",
        &next_item.id,
        serde_json::json!({
            "operation": "declarations_set",
            "generation": next_item.generation,
            "owner": next_item.owner,
            "repository": next_item.repository,
            "repository_id": prepared.repository_id,
            "declarations": prepared.canonical.declarations,
            "author": who.owner.id,
            "agent": who.agent,
            "session": prepared.canonical.session
        }),
    )?;
    event.at = now;
    let declared_snapshot = encode_json(&prepared.canonical.declarations)?;
    let old_bytes = work_payload_row_bytes(old_snapshot.len())?;
    let request_bytes = work_payload_row_bytes(prepared.request.len())?;
    Ok(DeclarationsWrite {
        item: next_item,
        event,
        declared_snapshot,
        old_bytes,
        request_bytes,
    })
}

impl DeclarationsWrite {
    pub(super) fn finish(
        &self,
        update: &WorkDeclarationsUpdate,
        work_snapshot: &str,
        previous_item_bytes: i64,
    ) -> Result<(i64, CheckpointReceipt)> {
        let seq = self.item.updated_seq;
        let declared_bytes = work_payload_row_bytes(self.declared_snapshot.len())?;
        let payload_delta = work_transition_payload_bytes(work_snapshot, &self.event)?
            .checked_sub(previous_item_bytes)
            .and_then(|v| v.checked_add(self.request_bytes))
            .and_then(|v| v.checked_add(declared_bytes))
            .and_then(|v| v.checked_sub(self.old_bytes))
            .ok_or_else(|| invalid("work payload size is too large"))?;
        Ok((
            payload_delta,
            CheckpointReceipt {
                work_id: self.item.id.clone(),
                operation_id: update.operation_id.clone(),
                generation: update.generation,
                event_seq: seq,
                replayed: false,
            },
        ))
    }
}

#[cfg(test)]
#[path = "work_declarations_test.rs"]
mod tests;
