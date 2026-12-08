//! Explicit, caller-asserted Work to pull-request relationships.
//!
//! A link records a stable repository identity and a particular head. It does not
//! establish the provider's current head, verify execution, or grant approval.
use serde::{Deserialize, Serialize};

use super::store::Event;
use super::work::{
    CheckpointReceipt, WorkItem, WorkWho, validate_id, work_payload_row_bytes,
    work_transition_payload_bytes,
};
use super::work_reconciliation::WorkDeclarations;
use super::{HubError, Result};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkPrLinkTarget {
    pub repository_id: i64,
    pub number: i64,
    pub head_sha: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkPrLinkUpdate {
    pub work_id: String,
    pub operation_id: String,
    pub generation: i64,
    pub session: String,
    pub expected_updated_seq: i64,
    /// None explicitly removes the single relationship; the JSON field is required.
    #[serde(deserialize_with = "explicit_link")]
    pub link: Option<WorkPrLinkTarget>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkPrLinkQuery {
    pub expected_updated_seq: Option<i64>,
    /// A comparison with the recorded link, never a provider-head assertion.
    pub expected_head: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkPrLink {
    pub target: WorkPrLinkTarget,
    pub author: String,
    pub token: String,
    pub agent: String,
    pub session: String,
    pub generation: i64,
    pub linked_at: i64,
    pub event_seq: i64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkPrSnapshotStatus {
    NotCompared,
    MatchesWork,
    WorkChanged,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkPrHeadStatus {
    NotCompared,
    Unlinked,
    MatchesLink,
    DiffersFromLink,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkPrLinkView {
    pub work_id: String,
    pub repository: String,
    pub repository_id: i64,
    pub generation: i64,
    pub updated_seq: i64,
    pub link: Option<WorkPrLink>,
    pub snapshot_status: WorkPrSnapshotStatus,
    pub head_status: WorkPrHeadStatus,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkPrLinkResult {
    pub view: WorkPrLinkView,
    /// The immutable transition receipt; the view may be newer on replay.
    pub receipt: CheckpointReceipt,
}

fn invalid(message: &str) -> HubError {
    HubError::Invalid(message.into())
}

fn label(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 255
        || value
            .chars()
            .any(|c| c.is_control() || crate::third_party::invisible(c))
    {
        return Err(invalid(
            "PR link operation_id and session must be nonempty labels of at most 255 bytes",
        ));
    }
    Ok(())
}

fn valid_head(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

impl WorkPrLinkQuery {
    pub(super) fn validate(&self) -> Result<()> {
        if self.expected_updated_seq.is_some_and(|seq| seq < 1)
            || self
                .expected_head
                .as_deref()
                .is_some_and(|head| !valid_head(head))
        {
            return Err(invalid(
                "PR link comparison requires a positive sequence and a full lowercase head SHA",
            ));
        }
        Ok(())
    }
}

impl WorkPrLinkUpdate {
    pub(super) fn validate(&self) -> Result<()> {
        validate_id("work", &self.work_id, "wrk")?;
        label(&self.operation_id)?;
        label(&self.session)?;
        if self.generation < 1 || self.expected_updated_seq < 1 {
            return Err(invalid(
                "PR link generation and expected_updated_seq must be positive",
            ));
        }
        if let Some(link) = &self.link
            && (link.repository_id < 1 || link.number < 1 || !valid_head(&link.head_sha))
        {
            return Err(invalid(
                "PR link requires positive repository_id and number and a full lowercase head SHA",
            ));
        }
        Ok(())
    }

    pub(super) fn authorize(&self, who: &WorkWho, item: &WorkItem) -> Result<i64> {
        let repository_id = trusted_repository_id(who)?;
        if who.read_only {
            return Err(HubError::Unauthorized);
        }
        if self
            .link
            .as_ref()
            .is_some_and(|link| link.repository_id != repository_id)
        {
            return Err(invalid(
                "PR link repository_id is outside the authorized Work repository",
            ));
        }
        if item.generation != self.generation {
            return Err(invalid("PR link generation is fenced"));
        }
        if item.lead_token != who.token || item.lead_session != self.session {
            return Err(invalid(
                "only the current Work owner and lead session may change a PR link",
            ));
        }
        Ok(repository_id)
    }
}

pub(super) fn trusted_repository_id(who: &WorkWho) -> Result<i64> {
    who.repository_id
        .filter(|id| *id > 0)
        .ok_or_else(|| invalid("PR relationships require a trusted stable repository ID"))
}

pub(super) fn view(
    item: &WorkItem,
    repository_id: i64,
    link: Option<WorkPrLink>,
    query: &WorkPrLinkQuery,
) -> WorkPrLinkView {
    let snapshot_status = match query.expected_updated_seq {
        None => WorkPrSnapshotStatus::NotCompared,
        Some(seq) if seq == item.updated_seq => WorkPrSnapshotStatus::MatchesWork,
        Some(_) => WorkPrSnapshotStatus::WorkChanged,
    };
    let head_status = match (&query.expected_head, &link) {
        (None, _) => WorkPrHeadStatus::NotCompared,
        (Some(_), None) => WorkPrHeadStatus::Unlinked,
        (Some(head), Some(link)) if *head == link.target.head_sha => WorkPrHeadStatus::MatchesLink,
        (Some(_), Some(_)) => WorkPrHeadStatus::DiffersFromLink,
    };
    WorkPrLinkView {
        work_id: item.id.clone(),
        repository: item.repository.clone(),
        repository_id,
        generation: item.generation,
        updated_seq: item.updated_seq,
        link,
        snapshot_status,
        head_status,
    }
}

pub(super) fn mutation_event(
    item: &WorkItem,
    who: &WorkWho,
    update: &WorkPrLinkUpdate,
    now: i64,
) -> Result<super::store::Event> {
    let mut event = super::store::Event::new(
        "work_pr_link",
        &item.id,
        serde_json::json!({
            "operation": if update.link.is_some() { "pr_link_set" } else { "pr_link_remove" },
            "generation": item.generation, "owner": item.owner,
            "repository": item.repository, "repository_id": who.repository_id,
            "relation": update.link, "author": who.owner.id, "token": who.token,
            "agent": who.agent, "session": update.session
        }),
    )?;
    event.at = now;
    Ok(event)
}

pub(super) fn asserted_link(
    who: &WorkWho,
    update: &WorkPrLinkUpdate,
    seq: i64,
    now: i64,
) -> Option<WorkPrLink> {
    update.link.clone().map(|target| WorkPrLink {
        target,
        author: who.owner.id.clone(),
        token: who.token.clone(),
        agent: who.agent.clone(),
        session: update.session.clone(),
        generation: update.generation,
        linked_at: now,
        event_seq: seq,
    })
}

fn encode_json<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(|error| HubError::Unavailable(error.to_string()))
}

fn decode_json<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T> {
    serde_json::from_str(raw).map_err(|error| HubError::Unavailable(error.to_string()))
}

pub(super) fn decode_pr_link(snapshot: Option<&str>) -> Result<Option<WorkPrLink>> {
    snapshot.map(decode_json).transpose()
}

pub(super) fn decode_pr_target(snapshot: Option<&str>) -> Result<Option<WorkPrLinkTarget>> {
    Ok(decode_pr_link(snapshot)?.map(|link| link.target))
}

pub(super) fn decode_declared_links(snapshot: Option<&str>) -> Result<Vec<WorkPrLinkTarget>> {
    let Some(raw) = snapshot else {
        return Ok(Vec::new());
    };
    let declarations: WorkDeclarations = decode_json(raw)?;
    Ok(declarations
        .links
        .into_iter()
        .map(|link| link.target)
        .collect())
}

/// Stored idempotency receipt row joined with the committed Work snapshot.
#[derive(Clone, Debug)]
pub(super) struct StoredPrLinkOp {
    pub request: String,
    pub committed_snapshot: String,
    pub event_seq: i64,
}

/// Pure decision returned by [`decide_pr_link_set`] for a single repository-scoped Work item.
pub(super) enum PrLinkDecision {
    Replay(Box<WorkPrLinkResult>),
    Apply(Box<PrLinkWrite>),
}

/// Prepared state transition waiting only for the store's monotonic `event_seq` and version write.
pub(super) struct PrLinkWrite {
    pub repository_id: i64,
    pub item: WorkItem,
    pub event: Event,
    old_link_bytes: i64,
    request_bytes: i64,
}

/// Row values for `WORK_PR_LINK_UPSERT` when setting or replacing a link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PrLinkUpsert {
    pub snapshot: String,
    pub number: i64,
    pub head_sha: String,
}

/// Final persistence effects and reply produced once the store assigns `item.updated_seq`.
#[derive(Debug)]
pub(super) struct PrLinkCommit {
    pub upsert: Option<PrLinkUpsert>,
    pub payload_delta: i64,
    pub result: WorkPrLinkResult,
}

/// Canonical idempotency envelope for `work_pr_link_set`.
/// A distinct envelope prevents cross-operation idempotency-key reuse.
pub(super) fn request_envelope(update: &WorkPrLinkUpdate) -> Result<String> {
    encode_json(&serde_json::json!({"operation": "work_pr_link", "update": update}))
}

/// Pure Sans-I/O transition core for `work_pr_link_set` within one `(tenant, repository_id)` scope.
pub(super) fn decide_pr_link_set(
    who: &WorkWho,
    item: WorkItem,
    old_link: Option<&str>,
    existing_op: Option<&StoredPrLinkOp>,
    update: &WorkPrLinkUpdate,
    request: &str,
    now: i64,
) -> Result<PrLinkDecision> {
    if let Some(op) = existing_op {
        if op.request != request {
            return Err(invalid("operation_id was already used for another request"));
        }
        // An exact retry belongs to the committing lead, even after a takeover.
        let committed: WorkItem = decode_json(&op.committed_snapshot)?;
        let repository_id = update.authorize(who, &committed)?;
        let link = decode_pr_link(old_link)?;
        let view = view(&item, repository_id, link, &WorkPrLinkQuery::default());
        return Ok(PrLinkDecision::Replay(Box::new(WorkPrLinkResult {
            view,
            receipt: CheckpointReceipt {
                work_id: item.id,
                operation_id: update.operation_id.clone(),
                generation: committed.generation,
                event_seq: op.event_seq,
                replayed: true,
            },
        })));
    }
    let repository_id = update.authorize(who, &item)?;
    if item.updated_seq != update.expected_updated_seq {
        return Err(invalid("PR link receipt expired or Work changed"));
    }
    let previous_link = decode_pr_link(old_link)?;
    if previous_link.as_ref().map(|link| &link.target) == update.link.as_ref() {
        return Err(invalid("PR relationship is unchanged"));
    }
    let mut next_item = item;
    next_item.updated_at = now;
    let event = mutation_event(&next_item, who, update, now)?;
    let old_link_bytes = old_link
        .map(|s| work_payload_row_bytes(s.len()))
        .transpose()?
        .unwrap_or(0);
    let request_bytes = work_payload_row_bytes(request.len())?;
    Ok(PrLinkDecision::Apply(Box::new(PrLinkWrite {
        repository_id,
        item: next_item,
        event,
        old_link_bytes,
        request_bytes,
    })))
}

impl PrLinkWrite {
    /// Computes the link upsert/delete payload, exact capacity delta and reply after the store
    /// appends `self.event`, updates `self.item.updated_seq` and persists `work_snapshot`.
    pub(super) fn finish(
        &self,
        who: &WorkWho,
        update: &WorkPrLinkUpdate,
        work_snapshot: &str,
        previous_item_bytes: i64,
        now: i64,
    ) -> Result<PrLinkCommit> {
        let seq = self.item.updated_seq;
        let link = asserted_link(who, update, seq, now);
        let new_link = link.as_ref().map(encode_json).transpose()?;
        let new_link_bytes = new_link
            .as_ref()
            .map(|s| work_payload_row_bytes(s.len()))
            .transpose()?
            .unwrap_or(0);
        let payload_delta = work_transition_payload_bytes(work_snapshot, &self.event)?
            .checked_sub(previous_item_bytes)
            .and_then(|v| v.checked_add(self.request_bytes))
            .and_then(|v| v.checked_add(new_link_bytes))
            .and_then(|v| v.checked_sub(self.old_link_bytes))
            .ok_or_else(|| invalid("work payload size is too large"))?;
        let upsert = new_link
            .zip(link.as_ref())
            .map(|(snapshot, link)| PrLinkUpsert {
                snapshot,
                number: link.target.number,
                head_sha: link.target.head_sha.clone(),
            });
        let view = view(
            &self.item,
            self.repository_id,
            link,
            &WorkPrLinkQuery::default(),
        );
        Ok(PrLinkCommit {
            upsert,
            payload_delta,
            result: WorkPrLinkResult {
                view,
                receipt: CheckpointReceipt {
                    work_id: self.item.id.clone(),
                    operation_id: update.operation_id.clone(),
                    generation: update.generation,
                    event_seq: seq,
                    replayed: false,
                },
            },
        })
    }
}

fn explicit_link<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<WorkPrLinkTarget>, D::Error> {
    Option::<WorkPrLinkTarget>::deserialize(deserializer)
}

#[cfg(test)]
#[path = "work_links_test.rs"]
mod tests;
