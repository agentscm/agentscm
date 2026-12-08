//! Declared behavior dependencies and versioned notices, never inferred semantic conflicts.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::store::Event;
use super::work::{WorkItem, WorkState, work_event_payload_bytes, work_payload_row_bytes};
use super::work_reconciliation::{
    self as declarations, ConditionDisposition, PrerequisiteCondition, PrerequisiteRequirement,
    ReconciliationEvidence, WorkDeclarations, WorkDeclarationsView,
};
use super::{HubError, Result};

pub const MAX_DEPENDENCY_NOTICE_BYTES: usize = 128 * 1024;
pub const MAX_DEPENDENCY_PAGE_BYTES: usize = 1024 * 1024;
pub(super) const MAX_DEPENDENTS: usize = 100;
const MAX_LEGACY_PREREQUISITES: usize = 100;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkDependency {
    pub condition: PrerequisiteCondition,
    pub disposition: ConditionDisposition,
    pub prerequisite_updated_seq: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkDependencyProjection {
    /// None identifies proposed legacy depends_on edges that have not been admitted.
    pub declaration_seq: Option<i64>,
    pub conditions: Vec<WorkDependency>,
    pub evidence_digest: String,
    pub observed_at: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DependencyVersion {
    pub work_id: String,
    pub updated_seq: Option<i64>,
    pub generation: Option<i64>,
}

/// A relevant prerequisite transition observed independently of whether the declared merge
/// condition is satisfied. These facts are notification inputs, never completion authority.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DependencyTransition {
    PullRequestClosed {
        condition_id: String,
        work_id: String,
        repository_id: i64,
        number: i64,
        head_sha: String,
    },
    WorkHandover {
        condition_id: String,
        work_id: String,
        generation: i64,
        updated_seq: i64,
    },
}

/// The latest recorded relationship version. A current projection is read separately below;
/// neither an old notice nor a completed Work establishes prerequisite success.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DependencyNoticeRecord {
    pub work_id: String,
    pub generation: i64,
    pub declaration_seq: i64,
    #[serde(default)]
    pub semantic_version: i64,
    #[serde(default)]
    pub semantic_fingerprint: String,
    pub evidence_digest: String,
    pub conditions: Vec<ConditionDisposition>,
    pub notification_fanout_complete: bool,
    pub prerequisites: Vec<DependencyVersion>,
    #[serde(default)]
    pub transitions: Vec<DependencyTransition>,
    /// Current dependent and prerequisite Work IDs; removed targets lose mailbox access.
    pub recipients: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkDependencyNotice {
    pub sequence: i64,
    pub recorded: DependencyNoticeRecord,
    pub current: WorkDependencyProjection,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkDependencyNoticeQuery {
    pub session: String,
    pub after: i64,
    pub through: Option<i64>,
    pub limit: usize,
}
impl WorkDependencyNoticeQuery {
    pub(super) fn validate(&self) -> Result<()> {
        super::intent::text("session", &self.session, 255)?;
        if self.after < 0
            || self.through.is_some_and(|through| through < self.after)
            || !(1..=100).contains(&self.limit)
        {
            return Err(HubError::Invalid(
                "invalid dependency notice cursor or limit".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkDependencyNoticePage {
    pub through: i64,
    pub next_after: i64,
    pub complete: bool,
    pub notices: Vec<WorkDependencyNotice>,
    /// This mailbox retains the latest version per dependent Work; audit history is separate.
    pub latest_only: bool,
    /// Pages are current transactional reads, not a retained immutable delivery.
    pub atomic_snapshot: bool,
    pub coverage_complete: bool,
}

fn encode_json<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(|error| HubError::Unavailable(error.to_string()))
}

fn decode_json<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T> {
    serde_json::from_str(raw).map_err(|error| HubError::Unavailable(error.to_string()))
}

pub(super) fn project(
    declared: &WorkDeclarationsView,
    evidence: &ReconciliationEvidence,
    admitted: bool,
    now: i64,
) -> WorkDependencyProjection {
    let dispositions = declarations::prerequisite_dispositions(declared, evidence);
    let conditions = declared
        .declarations
        .prerequisites
        .iter()
        .zip(dispositions)
        .map(|(condition, disposition)| WorkDependency {
            condition: condition.clone(),
            prerequisite_updated_seq: evidence
                .prerequisites
                .iter()
                .find(|v| v.work_id == condition.requirement.work_id())
                .and_then(|v| v.updated_seq),
            disposition,
        })
        .collect();
    WorkDependencyProjection {
        declaration_seq: admitted.then_some(declared.declaration_seq),
        conditions,
        evidence_digest: evidence.digest(),
        observed_at: now,
    }
}

pub(super) fn legacy_start_declarations(depends_on: &[String]) -> WorkDeclarationsView {
    WorkDeclarationsView {
        schema_version: 2,
        work_id: String::new(),
        generation: 0,
        updated_seq: 0,
        declaration_seq: 0,
        compatibility_link: None,
        declarations: WorkDeclarations {
            links: Vec::new(),
            prerequisites: depends_on
                .iter()
                .map(|id| PrerequisiteCondition {
                    id: format!("legacy-{id}"),
                    requirement: PrerequisiteRequirement::LegacyWork {
                        work_id: id.clone(),
                    },
                })
                .collect(),
        },
    }
}

pub(super) fn sorted_targets(declared: &WorkDeclarationsView) -> Vec<String> {
    let mut targets = declared.declarations.targets();
    targets.sort();
    targets.dedup();
    targets
}

pub(super) struct RefreshPlan {
    pub previous_record: Option<DependencyNoticeRecord>,
    pub fanout_complete: bool,
}

/// Decodes any previous notice and resolves fanout completeness; returns `None` when a
/// Work with no prerequisites and no prior notice needs no refresh query at all.
pub(super) fn plan_refresh(
    declared: &WorkDeclarationsView,
    previous: Option<&str>,
    fanout_complete: Option<bool>,
) -> Result<Option<RefreshPlan>> {
    let previous_record = previous
        .map(decode_json::<DependencyNoticeRecord>)
        .transpose()?;
    let fanout_complete = fanout_complete.unwrap_or_else(|| {
        previous_record
            .as_ref()
            .is_none_or(|record| record.notification_fanout_complete)
    });
    if declared.declarations.prerequisites.is_empty() && previous.is_none() && fanout_complete {
        return Ok(None);
    }
    Ok(Some(RefreshPlan {
        previous_record,
        fanout_complete,
    }))
}

pub(super) struct RefreshWrite {
    pub snapshot: String,
    pub event: Event,
    pub payload_delta: i64,
}

/// Pure Sans-I/O decision for `work_dependencies::refresh` within one `(tenant, repository_id)` scope.
#[allow(clippy::too_many_arguments)]
pub(super) fn decide_refresh(
    item: &WorkItem,
    declared: &WorkDeclarationsView,
    previous: Option<&str>,
    plan: &RefreshPlan,
    prerequisite_works: &BTreeMap<String, Option<WorkItem>>,
    evidence: &ReconciliationEvidence,
    now: i64,
) -> Result<Option<RefreshWrite>> {
    let targets = sorted_targets(declared);
    let mut prerequisites = Vec::with_capacity(targets.len());
    let mut recipients = Vec::with_capacity(targets.len() + 1);
    recipients.push(item.id.clone());
    for target in targets {
        let other = prerequisite_works.get(&target).and_then(Option::as_ref);
        prerequisites.push(DependencyVersion {
            work_id: target.clone(),
            updated_seq: other.map(|v| v.updated_seq),
            generation: other.map(|v| v.generation),
        });
        recipients.push(target);
    }
    recipients.sort();
    recipients.dedup();
    let conditions = declarations::prerequisite_dispositions(declared, evidence);
    let mut transitions = Vec::new();
    for condition in &declared.declarations.prerequisites {
        let work_id = condition.requirement.work_id();
        if let Some(other) = prerequisite_works.get(work_id).and_then(Option::as_ref)
            && other.state == WorkState::Handover
        {
            transitions.push(DependencyTransition::WorkHandover {
                condition_id: condition.id.clone(),
                work_id: work_id.to_owned(),
                generation: other.generation,
                updated_seq: other.updated_seq,
            });
        }
        if let PrerequisiteRequirement::MergedPullRequest { target, .. } = &condition.requirement
            && evidence.pulls.iter().any(|pull| {
                pull.target == *target
                    && pull.observed_state == "closed_unmerged"
                    && pull.observed_head.as_deref() == Some(target.head_sha.as_str())
            })
        {
            transitions.push(DependencyTransition::PullRequestClosed {
                condition_id: condition.id.clone(),
                work_id: work_id.to_owned(),
                repository_id: target.repository_id,
                number: target.number,
                head_sha: target.head_sha.clone(),
            });
        }
    }
    let semantic_fingerprint =
        super::notices::dependency_fingerprint(declared, &conditions, &transitions);
    let semantic_version = match &plan.previous_record {
        Some(previous)
            if previous.generation == item.generation
                && previous.declaration_seq == declared.declaration_seq
                && !previous.semantic_fingerprint.is_empty() =>
        {
            previous.semantic_version
                + i64::from(previous.semantic_fingerprint != semantic_fingerprint)
        }
        _ => 0,
    };
    let record = DependencyNoticeRecord {
        work_id: item.id.clone(),
        generation: item.generation,
        declaration_seq: declared.declaration_seq,
        semantic_version,
        semantic_fingerprint,
        evidence_digest: evidence.digest(),
        conditions,
        notification_fanout_complete: plan.fanout_complete,
        prerequisites,
        transitions,
        recipients,
    };
    // Current projections retain fresh evidence; polling-only changes do not append notice events.
    if plan.previous_record.as_ref().is_some_and(|previous| {
        previous.generation == record.generation
            && previous.declaration_seq == record.declaration_seq
            && previous.semantic_fingerprint == record.semantic_fingerprint
            && previous.notification_fanout_complete == record.notification_fanout_complete
            && previous.recipients == record.recipients
            && previous.prerequisites == record.prerequisites
    }) {
        return Ok(None);
    }
    let snapshot = encode_json(&record)?;
    if snapshot.len() > MAX_DEPENDENCY_NOTICE_BYTES {
        return Err(HubError::Invalid(
            "dependency notice exceeds bounded capacity".into(),
        ));
    }
    if previous == Some(snapshot.as_str()) {
        return Ok(None);
    }
    let mut event = Event::new(
        "work_pr_link",
        &item.id,
        serde_json::json!({
            "operation": "dependency_notice",
            "generation": item.generation,
            "owner": item.owner,
            "repository": item.repository,
            "declaration_seq": declared.declaration_seq,
            "prerequisite_versions": record.prerequisites
        }),
    )?;
    event.at = now;
    let previous_bytes = previous
        .map(|v| work_payload_row_bytes(v.len()))
        .transpose()?
        .unwrap_or(0);
    let payload_delta = work_payload_row_bytes(snapshot.len())? - previous_bytes
        + work_event_payload_bytes(&event)?;
    Ok(Some(RefreshWrite {
        snapshot,
        event,
        payload_delta,
    }))
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct LegacyDeclarationsWrite {
    pub snapshot: String,
    pub payload_delta: i64,
}

/// Pure decision for appending unbound legacy prerequisite edges without erasing durable ones.
pub(super) fn decide_add_legacy(
    declarations: &WorkDeclarations,
    added: &[String],
) -> Result<Option<LegacyDeclarationsWrite>> {
    if added.is_empty() {
        return Ok(None);
    }
    let old = encode_json(declarations)?;
    let mut next = declarations.clone();
    for id in added {
        if !next
            .prerequisites
            .iter()
            .any(|p| p.requirement.work_id() == id)
        {
            next.prerequisites.push(PrerequisiteCondition {
                id: format!("legacy-{id}"),
                requirement: PrerequisiteRequirement::LegacyWork {
                    work_id: id.clone(),
                },
            });
        }
    }
    if next.prerequisites.len() > MAX_LEGACY_PREREQUISITES {
        return Err(HubError::Invalid(
            "too many durable prerequisite conditions".into(),
        ));
    }
    next.prerequisites.sort_by(|a, b| a.id.cmp(&b.id));
    let snapshot = encode_json(&next)?;
    if snapshot == old {
        return Ok(None);
    }
    let payload_delta =
        work_payload_row_bytes(snapshot.len())? - work_payload_row_bytes(old.len())?;
    Ok(Some(LegacyDeclarationsWrite {
        snapshot,
        payload_delta,
    }))
}

pub(super) fn enforce_capacity(state: WorkState) -> bool {
    matches!(state, WorkState::Active | WorkState::Blocked)
}

pub(super) fn owner_notices_query() -> WorkDependencyNoticeQuery {
    WorkDependencyNoticeQuery {
        session: String::new(),
        after: 0,
        through: None,
        limit: 100,
    }
}

pub(super) fn delivery_query(session: &str, after: i64) -> WorkDependencyNoticeQuery {
    WorkDependencyNoticeQuery {
        session: session.to_owned(),
        after,
        through: None,
        limit: 3,
    }
}

pub(super) fn delivery_should_advance(after: i64, page: &WorkDependencyNoticePage) -> bool {
    page.next_after > after
}

pub(super) fn delivery_visible(page: WorkDependencyNoticePage) -> Option<WorkDependencyNoticePage> {
    (!page.notices.is_empty() || !page.coverage_complete).then_some(page)
}

pub(super) struct NoticePageBuilder {
    through: i64,
    after: i64,
    complete: bool,
    coverage_complete: bool,
    bytes: usize,
    notices: Vec<WorkDependencyNotice>,
}

impl NoticePageBuilder {
    pub(super) fn new(
        through: i64,
        after: i64,
        has_more_rows: bool,
        coverage_complete: bool,
    ) -> Self {
        Self {
            through,
            after,
            complete: !has_more_rows,
            coverage_complete,
            bytes: 0,
            notices: Vec::new(),
        }
    }

    pub(super) fn try_push(
        &mut self,
        sequence: i64,
        recorded_snapshot: &str,
        current: WorkDependencyProjection,
    ) -> Result<bool> {
        let notice = WorkDependencyNotice {
            sequence,
            recorded: decode_json(recorded_snapshot)?,
            current,
        };
        let size = encode_json(&notice)?.len();
        if self.bytes + size > MAX_DEPENDENCY_PAGE_BYTES {
            self.complete = false;
            return Ok(false);
        }
        self.bytes += size;
        self.notices.push(notice);
        Ok(true)
    }

    pub(super) fn finish(self) -> WorkDependencyNoticePage {
        let next_after = if self.complete {
            self.through
        } else {
            self.notices.last().map_or(self.after, |n| n.sequence)
        };
        WorkDependencyNoticePage {
            through: self.through,
            next_after,
            complete: self.complete,
            notices: self.notices,
            latest_only: true,
            atomic_snapshot: false,
            coverage_complete: self.coverage_complete,
        }
    }
}

#[cfg(test)]
#[path = "work_dependencies_test.rs"]
mod tests;
