//! Caller-declared issue choices and links. These confer no provider or execution evidence.
use serde::{Deserialize, Serialize};

use super::planned_issues::IssueIdentity;
use super::store::Event;
use super::work::{
    CheckpointReceipt, StoredWorkOp, WorkCheckpointResult, WorkItem, WorkWho, decode_json,
    encode_json, validate_id, work_payload_row_bytes, work_transition_payload_bytes,
};
use super::{HubError, Result};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkIssueChoice {
    NotProvided {},
    Link { issue: IssueIdentity },
    NewIssue { title: String },
    NoneApplies { reason: String },
}

impl Default for WorkIssueChoice {
    fn default() -> Self {
        Self::NotProvided {}
    }
}

impl WorkIssueChoice {
    pub(super) fn validate(&self, who: &WorkWho) -> Result<()> {
        match self {
            Self::Link { issue } => validate_issue(issue, who),
            Self::NewIssue { title } => label(title, 500),
            Self::NoneApplies { reason } => label(reason, 500),
            Self::NotProvided {} => Ok(()),
        }
    }

    pub fn linked_issue(&self) -> Option<&IssueIdentity> {
        match self {
            Self::Link { issue } => Some(issue),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkIssueLinkUpdate {
    pub work_id: String,
    pub operation_id: String,
    pub generation: i64,
    pub session: String,
    pub expected_updated_seq: i64,
    /// Required explicit null removes the current caller-declared relationship.
    #[serde(deserialize_with = "explicit_link")]
    pub link: Option<IssueIdentity>,
}

impl WorkIssueLinkUpdate {
    pub(super) fn validate(&self) -> Result<()> {
        validate_id("work", &self.work_id, "wrk")?;
        label(&self.operation_id, 255)?;
        label(&self.session, 255)?;
        if self.generation < 1 || self.expected_updated_seq < 1 {
            return Err(invalid(
                "issue link generation and expected_updated_seq must be positive",
            ));
        }
        Ok(())
    }

    pub(super) fn authorize(&self, who: &WorkWho, item: &WorkItem) -> Result<()> {
        if !matches!(item.source, super::work::WorkSource::Native { .. }) {
            return Err(invalid("issue link updates apply only to native Work"));
        }
        if who.read_only {
            return Err(HubError::Unauthorized);
        }
        if let Some(issue) = &self.link {
            validate_issue(issue, who)?;
        }
        if item.generation != self.generation {
            return Err(invalid("issue link generation is fenced"));
        }
        if item.lead_token != who.token || item.lead_session != self.session {
            return Err(invalid(
                "only the current Work lead session may change an issue link",
            ));
        }
        Ok(())
    }
}

fn validate_issue(issue: &IssueIdentity, who: &WorkWho) -> Result<()> {
    if issue.number < 1
        || issue.repository_id < 1
        || Some(issue.repository_id) != who.repository_id
        || issue.provider != who.owner.identity.provider
        || issue.host != who.owner.identity.host
    {
        return Err(invalid(
            "issue link is outside the authorized stable Work repository",
        ));
    }
    Ok(())
}

fn label(value: &str, max: usize) -> Result<()> {
    if value.is_empty()
        || value.len() > max
        || value
            .chars()
            .any(|c| c.is_control() || crate::third_party::invisible(c))
    {
        return Err(invalid(
            "issue choice labels must be nonempty, bounded text without controls",
        ));
    }
    Ok(())
}

fn invalid(message: &str) -> HubError {
    HubError::Invalid(message.into())
}

fn explicit_link<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<IssueIdentity>, D::Error> {
    Option::<IssueIdentity>::deserialize(deserializer)
}

/// Pure decision returned by [`decide_issue_link_set`] for a single repository-scoped Work item.
pub(super) enum IssueLinkDecision {
    Replay(Box<WorkCheckpointResult>),
    Apply(Box<IssueLinkWrite>),
}

/// Prepared state transition waiting only for the store's monotonic `event_seq` and version write.
pub(super) struct IssueLinkWrite {
    pub item: WorkItem,
    pub event: Event,
    request_bytes: i64,
}

pub(super) fn request_envelope(update: &WorkIssueLinkUpdate) -> Result<String> {
    encode_json(&serde_json::json!({"operation": "work_issue_link", "update": update}))
}

/// Pure Sans-I/O transition core for `work_issue_link_set` within one `(tenant, repository_id)` scope.
pub(super) fn decide_issue_link_set(
    who: &WorkWho,
    item: WorkItem,
    existing_op: Option<&StoredWorkOp>,
    update: &WorkIssueLinkUpdate,
    request: &str,
    now: i64,
) -> Result<IssueLinkDecision> {
    if let Some(op) = existing_op {
        if op.request != request {
            return Err(invalid("operation_id was already used for another request"));
        }
        let committed: WorkItem = decode_json(&op.committed_snapshot)?;
        update.authorize(who, &committed)?;
        return Ok(IssueLinkDecision::Replay(Box::new(WorkCheckpointResult {
            item,
            receipt: CheckpointReceipt {
                work_id: update.work_id.clone(),
                operation_id: update.operation_id.clone(),
                generation: committed.generation,
                event_seq: op.event_seq,
                replayed: true,
            },
            reclaimed: Vec::new(),
            overlaps: Vec::new(),
        })));
    }
    update.authorize(who, &item)?;
    if item.updated_seq != update.expected_updated_seq {
        return Err(invalid("issue link receipt expired or Work changed"));
    }
    if item.issue_link == update.link {
        return Err(invalid("issue relationship is unchanged"));
    }
    let mut next_item = item;
    next_item.issue_link = update.link.clone();
    next_item.updated_at = now;
    let mut event = Event::new(
        "work_issue_link",
        &next_item.id,
        serde_json::json!({
            "operation": if update.link.is_some() { "issue_link_set" } else { "issue_link_remove" },
            "generation": next_item.generation,
            "owner": next_item.owner,
            "repository": next_item.repository,
            "repository_id": who.repository_id,
            "issue_link": update.link,
            "author": who.owner.id,
            "token": who.token,
            "agent": who.agent,
            "session": update.session,
            "provenance": "caller_asserted"
        }),
    )?;
    event.at = now;
    let request_bytes = work_payload_row_bytes(request.len())?;
    Ok(IssueLinkDecision::Apply(Box::new(IssueLinkWrite {
        item: next_item,
        event,
        request_bytes,
    })))
}

impl IssueLinkWrite {
    pub(super) fn finish(
        self,
        update: &WorkIssueLinkUpdate,
        work_snapshot: &str,
        previous_item_bytes: i64,
    ) -> Result<(i64, WorkCheckpointResult)> {
        let seq = self.item.updated_seq;
        let payload_delta = work_transition_payload_bytes(work_snapshot, &self.event)?
            .checked_sub(previous_item_bytes)
            .and_then(|v| v.checked_add(self.request_bytes))
            .ok_or_else(|| invalid("work payload size is too large"))?;
        Ok((
            payload_delta,
            WorkCheckpointResult {
                item: self.item,
                receipt: CheckpointReceipt {
                    work_id: update.work_id.clone(),
                    operation_id: update.operation_id.clone(),
                    generation: update.generation,
                    event_seq: seq,
                    replayed: false,
                },
                reclaimed: Vec::new(),
                overlaps: Vec::new(),
            },
        ))
    }
}

#[cfg(test)]
#[path = "work_issues_test.rs"]
mod tests;
