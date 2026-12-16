//! Durable shared engineering work for stand-ups and agent hand-offs.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::coordination::CoordinationRequest;
use super::github::valid_ref_name;
use super::intent::{display, overlaps, spec_key, text};
use super::store::{Event, User, validate_repository};
use super::work_lifecycle::WorkTransitionKind;
use super::work_preflight::{WorkPreflightRequest, WorkPreflightResult};
use super::{HubError, Result};

pub const MAX_WORK_PAGE: usize = 100;
pub const MAX_BRIEFING_BYTES: usize = 2 * 1024 * 1024;
pub const CLAIM_STALE_SECONDS: i64 = 15 * 60;
pub const DEFAULT_RECENT_WORK_SECONDS: i64 = 24 * 60 * 60;
pub const WORK_PAYLOAD_CAPACITY_BYTES: i64 = 128 * 1024 * 1024;
pub const WORK_DELIVERY_RESERVATION_BYTES: i64 = 4 * 1024 * 1024;
pub(super) const WORK_PAYLOAD_ROW_BYTES: i64 = 256;
const MAX_RELATIONS: usize = 100;
const MAX_REFS: usize = 100;
pub const MAX_WORK_BRANCHES: usize = 16;
const MAX_WORK_CHECKOUTS: usize = 16;
const MAX_SCOPE: usize = 256;
const MAX_LABEL_BYTES: usize = 255;
const MAX_TEXT_BYTES: usize = 500;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ForgeWorkRef {
    pub provider: String,
    pub host: String,
    pub repository: String,
    pub issue: String,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkRole {
    #[default]
    Lead,
    Helper,
    Reviewer,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkStart {
    /// Explicit caller choice; omission remains unassessed compatibility advice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_choice: Option<super::work_issues::WorkIssueChoice>,
    pub work_id: Option<String>,
    pub source: Option<ForgeWorkRef>,
    pub request_key: Option<String>,
    #[serde(alias = "task")]
    pub title: String,
    /// What the new Work changes and why, for a teammate; set only when Work is created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub session: String,
    #[serde(default)]
    pub role: WorkRole,
    #[serde(default)]
    pub scope: Vec<String>,
    pub branch: Option<String>,
    pub worktree: Option<String>,
    /// Local transport metadata, supplied independently of the caller's request document.
    #[serde(skip)]
    pub checkout_id: Option<String>,
    pub next_action: Option<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub related_work: Vec<String>,
    pub takeover_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preflight: Option<WorkPreflightRequest>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointKind {
    #[default]
    Progress,
    Decision,
    Blocker,
    Pause,
    Finish,
    Handover,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SourceRef {
    RepositoryPath {
        path: String,
        line: Option<u32>,
    },
    Commit {
        oid: String,
        path: Option<String>,
    },
    Work {
        work_id: String,
    },
    CapturedEvent {
        session_id: String,
        event_id: String,
    },
    PriorWorkVersion {
        work_id: String,
        event_seq: i64,
    },
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkCheckpoint {
    pub work_id: String,
    /// Stable caller-chosen idempotency key for this transition.
    pub operation_id: String,
    pub generation: i64,
    pub session: String,
    /// Reject a new transition if the item changed after the caller read it.
    #[serde(default)]
    pub expected_updated_seq: Option<i64>,
    pub kind: CheckpointKind,
    pub summary: String,
    pub next_action: Option<String>,
    pub scope: Option<Vec<String>>,
    pub branch: Option<String>,
    /// The Work's whole branch list, primary first; replaces it when present, `[]` clears.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branches: Option<Vec<String>>,
    pub worktree: Option<String>,
    /// Local transport metadata, supplied independently of the caller's request document.
    #[serde(skip)]
    pub checkout_id: Option<String>,
    #[serde(default)]
    pub resolve_blocker: bool,
    #[serde(default)]
    pub source_refs: Vec<SourceRef>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub related_work: Vec<String>,
    /// Scope entries the lead reports as finished; a self-report that changes no admission.
    /// Replaces the stored set when present (an empty list clears it); absent keeps it. Each
    /// must be an exact entry of the scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_paths: Option<Vec<String>>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkSource {
    Native {
        request_key: String,
    },
    Forge {
        provider: String,
        host: String,
        repository: String,
        issue: String,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkState {
    Active,
    Blocked,
    Paused,
    Finished,
    Handover,
}

impl WorkState {
    pub const ALL: [Self; 5] = [
        Self::Active,
        Self::Blocked,
        Self::Paused,
        Self::Handover,
        Self::Finished,
    ];

    /// Change capture continues while the Work is still the session's own. A session end
    /// pauses the Work and a resumed session keeps capturing, so Paused and Blocked count;
    /// Finished and Handover end the session's claim.
    pub(super) fn accepts_capture(self) -> bool {
        matches!(self, Self::Active | Self::Paused | Self::Blocked)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClaimStatus {
    Active,
    Stale,
    Unknown,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkParticipant {
    pub owner: String,
    pub login: String,
    pub token: String,
    pub agent: String,
    pub session: String,
    pub role: WorkRole,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Checkpoint {
    pub kind: CheckpointKind,
    pub summary: String,
    pub next_action: Option<String>,
    pub source_refs: Vec<SourceRef>,
    pub at: i64,
    pub token: String,
    pub agent: String,
    pub session: String,
    pub generation: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CheckpointReceipt {
    pub work_id: String,
    pub operation_id: String,
    pub generation: i64,
    pub event_seq: i64,
    pub replayed: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkItem {
    /// Immutable initial caller choice, independent of subsequent issue links.
    #[serde(default)]
    pub initial_issue_choice: super::work_issues::WorkIssueChoice,
    /// Current caller assertion, never provider-confirmed assignment.
    #[serde(default)]
    pub issue_link: Option<super::planned_issues::IssueIdentity>,
    pub id: String,
    pub repository: String,
    pub owner: String,
    pub owner_login: String,
    pub source: WorkSource,
    pub title: String,
    /// What this Work changes and why, from the start that created it; absent when it had none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub state: WorkState,
    /// A request-time projection. Stale and unknown claims remain claimed.
    pub claim_status: ClaimStatus,
    pub last_checkin_at: i64,
    /// Set only on the automatic pause written at session end: the last check-in time before it.
    /// Later auto-pauses keep it, so the pause does not make the session look newly checked in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_at: Option<i64>,
    pub generation: i64,
    pub lead_token: String,
    pub lead_agent: String,
    pub lead_session: String,
    pub participants: Vec<WorkParticipant>,
    pub scope: Vec<String>,
    /// Scope entries the lead reports as finished; never authority, always within `scope`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub finished_paths: Vec<String>,
    pub branch: Option<String>,
    /// Set only for Work with two or more branches; then `branch` is its first entry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub branches: Vec<String>,
    pub worktree: Option<String>,
    /// Opaque physical Git checkout supplied by a coordinating client. Older and non-Git
    /// Work may have no binding. File reservations remain scoped to the repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_id: Option<String>,
    /// Every checkout bound to this Work, primary first; empty unless there are 2+ (then
    /// `checkouts[0] == checkout_id`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checkouts: Vec<String>,
    pub next_action: Option<String>,
    pub current: Option<Checkpoint>,
    pub blocker: Option<Checkpoint>,
    pub depends_on: Vec<String>,
    pub related_work: Vec<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub created_seq: i64,
    pub updated_seq: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkCheckpointResult {
    /// The current authorized projection, which can be newer than a replayed operation.
    pub item: WorkItem,
    /// The immutable commit identity for the requested operation.
    pub receipt: CheckpointReceipt,
    /// Overlapping live Work found when updating scope (advisory).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlaps: Vec<WorkScopeOverlap>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkRepositoryScope {
    pub provider: String,
    pub host: String,
    pub repository: String,
    pub repository_id: Option<i64>,
}

/// Local operator repair; the destination must match a connected stable repository ID.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkRepositoryRename {
    pub scope: WorkRepositoryScope,
    pub destination: String,
    pub apply: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct WorkRepositoryRenameResult {
    pub work_items: usize,
    pub coordination_requests: usize,
    pub applied: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkCompaction {
    pub scope: WorkRepositoryScope,
    pub before: i64,
    pub applied: bool,
    pub deleted_operations: u64,
    pub deleted_versions: u64,
    pub retention_floor: i64,
    pub deleted_coordination_requests: u64,
    pub coordination_retention_floor: i64,
    #[serde(default)]
    pub deleted_merge_observations: u64,
    #[serde(default)]
    pub merge_retention_floor: i64,
}

/// The floors below which a compaction ends open deliveries: one that still has unread events
/// below the first returned seq, or unread merges below the second. A delivery that already read
/// past a floor keeps paging and is not ended again by later passes; each of its pages reports the
/// gap while its window starts below the floor. Each floor is compared with its own old value and
/// the highest raised one cuts; a pass that raised none returns 0.
pub fn delivery_cuts(
    old_event_floors: [i64; 3],
    new_event_floors: [i64; 3],
    old_merge_floor: i64,
    new_merge_floor: i64,
) -> (i64, i64) {
    let raised = |old: i64, new: i64| if new > old { new } else { 0 };
    let event = old_event_floors
        .into_iter()
        .zip(new_event_floors)
        .map(|(old, new)| raised(old, new))
        .max()
        .unwrap_or(0);
    (event, raised(old_merge_floor, new_merge_floor))
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkStartResult {
    /// Read-time explanatory context; absent on legacy responses and durable records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder_intents: Option<super::work_intent::HolderIntents>,
    pub item: WorkItem,
    pub created: bool,
    pub joined: bool,
    pub took_over: bool,
    pub conflict: Option<WorkStartConflict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<WorkOverview>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordination_request: Option<CoordinationRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preflight: Option<WorkPreflightResult>,
    /// Overlapping live Work found when admitting or re-admitting this Work (advisory).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlaps: Vec<WorkScopeOverlap>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkConflictKind {
    ClaimHeld,
    StaleTakeoverRequired,
    GenerationChanged,
    SessionGoalChanged,
    MetadataChanged,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkStartConflict {
    pub kind: WorkConflictKind,
    pub current_generation: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlaps: Vec<WorkScopeOverlap>,
    /// The operational projection of each overlapping Work. Filled only by a surface that was
    /// asked for it; the stores leave it empty so an older strict client never sees the key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub operational: Vec<super::work_lifecycle::WorkOperationalV1>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkPathOverlap {
    pub your_path: String,
    pub their_path: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkScopeOverlap {
    pub item: WorkItem,
    pub your_scope: Vec<String>,
    pub their_scope: Vec<String>,
    pub reasons: Vec<WorkPathOverlap>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkOverviewQuery {
    pub recent_since: Option<i64>,
    #[serde(default = "default_limit")]
    pub limit: usize,
    /// Continue `current`, which lists the newest Work first, after this Work id: the last id
    /// of the previous page.
    #[serde(default)]
    pub after: Option<String>,
}

impl Default for WorkOverviewQuery {
    fn default() -> Self {
        Self {
            recent_since: None,
            limit: default_limit(),
            after: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkOutcomeKind {
    Decision,
    Completion,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkOutcome {
    pub seq: i64,
    pub at: i64,
    pub kind: WorkOutcomeKind,
    pub item: WorkItem,
    /// Set only on a completion row built from a `work_transition` event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<WorkEnded>,
}

/// Who ended Work through a transition and why, as the `work_transition` event records it. The
/// event stores the actor's kind, user login and how they authenticated, not an agent label.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkEnded {
    pub transition: String,
    pub reason: String,
    pub by: WorkEndedBy,
    pub at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkEndedBy {
    pub kind: super::work_lifecycle::WorkActorKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    pub via: super::work_lifecycle::ActorVia,
}

impl WorkEnded {
    /// Reads a `work_transition` event's data; None for any other event kind or unreadable data.
    pub(super) fn from_event(kind: &str, data: &str, at: i64) -> Option<Self> {
        if kind != "work_transition" {
            return None;
        }
        let v: serde_json::Value = serde_json::from_str(data).ok()?;
        // Removing participants or releasing some paths neither ends nor reopens the Work.
        if matches!(
            v.get("transition")?.as_str()?,
            "prune_participants" | "release_paths"
        ) {
            return None;
        }
        let actor = v.get("actor")?;
        Some(Self {
            transition: v.get("transition")?.as_str()?.to_owned(),
            reason: v.get("reason")?.as_str()?.to_owned(),
            by: WorkEndedBy {
                kind: serde_json::from_value(actor.get("kind")?.clone()).ok()?,
                login: actor
                    .get("login")
                    .and_then(|l| l.as_str())
                    .map(str::to_owned),
                via: serde_json::from_value(actor.get("via")?.clone()).ok()?,
            },
            at,
            superseded_by: v
                .get("superseded_by")
                .and_then(|l| l.as_str())
                .map(str::to_owned),
        })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkPathPair {
    pub left_path: String,
    pub right_path: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkOverlapPair {
    pub left: WorkItem,
    pub right: WorkItem,
    pub reasons: Vec<WorkPathPair>,
    pub reasons_complete: bool,
}

/// One work item found by [`Store::work_search`]; enough to pick it, not to read it.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct WorkSearchItem {
    pub id: String,
    pub title: String,
    pub state: String,
    pub lead_agent: String,
    pub owner: Option<String>,
    pub branch: Option<String>,
    pub source_issue: Option<String>,
    pub updated_at: i64,
    /// Creation time: the immutable position the paging cursor is built from.
    pub created_at: i64,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct WorkSearchPage {
    pub items: Vec<WorkSearchItem>,
    pub next_cursor: Option<String>,
    pub complete: bool,
}

/// Reads a [`WorkSearchPage`] cursor, `<created_at>:<id>`, as the position to continue after.
pub(super) fn parse_search_cursor(cursor: &str) -> Result<(i64, String)> {
    let (at, id) = cursor
        .split_once(':')
        .filter(|(at, _)| {
            !at.is_empty() && at.len() <= 18 && at.bytes().all(|b| b.is_ascii_digit())
        })
        .ok_or_else(|| HubError::Invalid("malformed cursor".into()))?;
    validate_id("cursor", id, "wrk")?;
    let at = at
        .parse()
        .map_err(|_| HubError::Invalid("malformed cursor".into()))?;
    Ok((at, id.to_owned()))
}

impl WorkSearchPage {
    /// `items` read with `limit + 1`: the extra row only says more exist.
    pub(super) fn of(mut items: Vec<WorkSearchItem>, limit: usize) -> Self {
        let more = items.len() > limit;
        items.truncate(limit);
        let next_cursor = more
            .then(|| items.last().map(|i| format!("{}:{}", i.created_at, i.id)))
            .flatten();
        Self {
            items,
            next_cursor,
            complete: !more,
        }
    }
}

/// Work search page size by default and at most.
pub const DEFAULT_WORK_SEARCH: usize = 20;
pub const MAX_WORK_SEARCH: usize = 50;

/// Summary of the pause checkpoint written when a session ends without a reported outcome. Work
/// holding it is not settled by a merge that predates the session's last check-in.
pub(super) const AUTO_PAUSE_SUMMARY: &str = "Session ended without a reported final work outcome.";

/// An open observed pull request no unfinished Work claims. Text is third-party and bounded.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct UnclaimedPull {
    pub number: i64,
    pub title: String,
    pub author: String,
    pub html_url: String,
    pub head_ref: String,
    pub files: usize,
    /// The forge cut the file list, so `files` is a lower bound.
    pub files_truncated: bool,
}

/// Open pull requests that no Work claims, from `claimed_branches` and `claimed_numbers`. A
/// branch claims only a pull request from the same repository, so a fork's pull request with that
/// branch name stays unclaimed. Newest (highest number) first, cut at `limit`. The flag is true
/// only when nothing was left out and nothing is unknown: `open` is `None` when the repository
/// has no connected forge row, `claims_complete` is false when some Work's claims were not read,
/// and a cut observation read may miss pull requests.
pub(super) fn unclaimed_pulls(
    open: Option<&[super::sync::OpenPull]>,
    claimed_branches: &[&str],
    claimed_numbers: &[i64],
    claims_complete: bool,
    limit: usize,
) -> (Vec<UnclaimedPull>, bool) {
    let Some(open) = open else {
        return (Vec::new(), false);
    };
    let mut pulls: Vec<UnclaimedPull> = open
        .iter()
        .filter(|p| {
            let by_branch = claimed_branches.contains(&p.head_ref.as_str())
                && p.head_repository_id.is_some()
                && p.head_repository_id == p.repository_id;
            p.pull.number > 0 && !by_branch && !claimed_numbers.contains(&p.pull.number)
        })
        .map(|p| p.pull.clone())
        .collect();
    pulls.sort_by_key(|p| std::cmp::Reverse(p.number));
    let complete =
        pulls.len() <= limit && claims_complete && (open.len() as i64) < super::store::LIST_LIMIT;
    pulls.truncate(limit);
    (pulls, complete)
}

/// `value` (an overview reply) with the pull requests no Work claims beside it. Like
/// `recent_merges` they stay out of `WorkOverview`, which older clients decode strictly.
pub(super) fn attach_unclaimed_pulls(
    mut value: serde_json::Value,
    pulls: &(Vec<UnclaimedPull>, bool),
) -> serde_json::Value {
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "unclaimed_pulls".to_owned(),
            serde_json::to_value(&pulls.0).unwrap_or_default(),
        );
        object.insert("unclaimed_pulls_complete".to_owned(), pulls.1.into());
    }
    value
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkOverview {
    #[serde(default)]
    pub planned_issues: super::planned_issues::PlannedIssuesView,

    pub recent_since: i64,
    pub until: i64,
    pub current: Vec<WorkItem>,
    pub recent: Vec<WorkOutcome>,
    pub overlaps: Vec<WorkOverlapPair>,
    pub current_complete: bool,
    pub recent_complete: bool,
    pub overlaps_complete: bool,
    pub history_retention_gap: bool,
    /// Unfinished Work not listed in `current` because its branch has a merged pull request.
    /// "Settled" never means finished. It does not affect `current_complete`.
    #[serde(default)]
    pub settled_count: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkScopeCheck {
    pub item: Option<WorkItem>,
    pub requested_scope: Vec<String>,
    pub uncovered_scope: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BriefingQuery {
    /// Optional session/subscriber identity. Omitted calls retain token-level catch-up.
    #[serde(default)]
    pub subscriber: Option<String>,
    pub delivery: Option<String>,
    pub after: Option<i64>,
    pub work_after: Option<String>,
    #[serde(default)]
    pub work_done: bool,
    pub through: Option<i64>,
    #[serde(default = "default_limit")]
    pub limit: usize,
}

impl Default for BriefingQuery {
    fn default() -> Self {
        Self {
            subscriber: None,
            delivery: None,
            after: None,
            work_after: None,
            work_done: false,
            through: None,
            limit: default_limit(),
        }
    }
}

const fn default_limit() -> usize {
    MAX_WORK_PAGE
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkEvent {
    pub seq: i64,
    pub at: i64,
    pub kind: String,
    pub work_id: String,
    pub item: WorkItem,
    /// The transition kind, present only on `work_transition` events. An unrecognised stored
    /// kind is dropped rather than failing the feed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition: Option<WorkTransitionKind>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Briefing {
    #[serde(default)]
    pub planned_issues: super::planned_issues::PlannedIssuesView,

    /// The explicit subscriber identity, or `None` for the token-level compatibility cursor.
    #[serde(default)]
    pub subscriber: Option<String>,
    pub delivery: Option<String>,
    pub from: i64,
    pub through: i64,
    pub after: i64,
    pub work_after: Option<String>,
    pub next_after: i64,
    pub next_work_after: Option<String>,
    pub next_work_done: bool,
    pub items: Vec<WorkItem>,
    pub events: Vec<WorkEvent>,
    pub retention_gap: bool,
    pub complete: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BriefingAck {
    pub delivery: String,
}

pub(super) struct WorkWho {
    pub token: String,
    pub repository: String,
    pub repository_id: Option<i64>,
    pub agent: String,
    pub read_only: bool,
    pub owner: User,
}

impl WorkWho {
    /// `limit` refused a write to this caller's repository.
    pub(super) fn capacity(&self, limit: super::capacity::CapacityLimit) -> HubError {
        HubError::capacity(
            limit,
            Some(super::capacity::CapacityRepository {
                provider: self.owner.identity.provider.clone(),
                host: self.owner.identity.host.clone(),
                repository: self.repository.clone(),
                repository_id: self.repository_id,
            }),
        )
    }
}

/// Whose view a work read is: an agent token's, or a person's on one connected repository whose
/// role the caller has just checked (the web pages' repository list, which holds no token).
pub(super) enum WorkReader<'a> {
    Token(&'a str),
    Person {
        owner: &'a User,
        repository: &'a str,
        repository_id: i64,
    },
}

impl WorkReader<'_> {
    /// The reader's scope, resolving a token through `token`.
    pub(super) fn who(&self, token: impl FnOnce(&str) -> Result<WorkWho>) -> Result<WorkWho> {
        match *self {
            Self::Token(id) => token(id),
            Self::Person {
                owner,
                repository,
                repository_id,
            } => Ok(WorkWho {
                token: String::new(),
                repository: repository.to_owned(),
                repository_id: Some(repository_id),
                agent: String::new(),
                read_only: true,
                owner: owner.clone(),
            }),
        }
    }
}

impl WorkStart {
    pub(super) fn validate(&self, who: &WorkWho) -> Result<Vec<String>> {
        if usize::from(self.work_id.is_some())
            + usize::from(self.source.is_some())
            + usize::from(self.request_key.is_some())
            != 1
        {
            let problem =
                if self.work_id.is_none() && self.source.is_none() && self.request_key.is_none() {
                    super::error_envelope::FieldProblem::Missing
                } else {
                    super::error_envelope::FieldProblem::Conflict
                };
            return Err(HubError::Input(
                ["work_id", "source", "request_key"]
                    .into_iter()
                    .filter_map(|name| {
                        super::error_envelope::InputProblem::new(
                            name,
                            problem,
                            "Provide exactly one of work_id, source or request_key.",
                        )
                    })
                    .collect(),
            ));
        }
        if self.work_id.is_none() && self.role != WorkRole::Lead {
            return Err(invalid("new work must start with a lead"));
        }
        if let Some(id) = &self.work_id {
            validate_id("work", id, "wrk")?;
        }
        if let Some(source) = &self.source {
            source.validate(who)?;
        }
        if let Some(key) = &self.request_key {
            label("request_key", key)?;
        }
        text("title", &self.title, MAX_TEXT_BYTES)?;
        option_text("description", &self.description, MAX_TEXT_BYTES)?;
        label("session", &self.session)?;
        option_text("next_action", &self.next_action, MAX_TEXT_BYTES)?;
        option_label("worktree", &self.worktree)?;
        validate_checkout_id(self.checkout_id.as_deref())?;
        if let Some(branch) = &self.branch {
            branch_name(branch)?;
        }
        let scope = paths(&self.scope)?;
        relations(&self.depends_on, &self.related_work)?;
        if self
            .takeover_generation
            .is_some_and(|generation| generation < 1)
        {
            return Err(invalid("takeover_generation must be positive"));
        }
        if let Some(choice) = &self.issue_choice {
            choice.validate(who)?;
            if self.source.is_some() {
                return Err(invalid("issue_choice applies only to native Work"));
            }
        }
        if let Some(preflight) = &self.preflight {
            preflight.validate()?;
        }
        Ok(scope)
    }
}

impl ForgeWorkRef {
    fn validate(&self, who: &WorkWho) -> Result<()> {
        validate_repository(&self.repository)?;
        if self.issue.is_empty()
            || self.issue.starts_with('0')
            || !self.issue.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err(invalid("issue must be a canonical positive decimal id"));
        }
        label("issue", &self.issue)?;
        if self.provider != who.owner.identity.provider
            || self.host != who.owner.identity.host
            || self.repository != who.repository
        {
            return Err(invalid("forge source is outside the token repository"));
        }
        Ok(())
    }
}

impl WorkItem {
    /// A writing participant must target this Work's checkout once it has a binding.
    pub(super) fn check_writing_checkout(&self, actual: Option<&str>) -> Result<()> {
        if let Some(assigned) = self.checkout_id.as_deref()
            && !actual.is_some_and(|c| self.has_checkout(c))
        {
            return Err(HubError::invalid_or_changed(format!(
                "Target this Work's assigned Git checkout ({assigned}) and retry from its verified root. \
                 If that checkout is gone or you are working from another worktree, hand over or supersede \
                 Work {}, or start separate Work with new_work: true and related_work: [\"{}\"]. \
                 Its lead can add another worktree by checkpointing the Work's scope from it \
                 (agentscm_work_checkpoint with scope and root).",
                self.id, self.id
            )));
        }
        if self.checkout_id.is_none() && actual.is_some() {
            return Err(HubError::invalid_or_changed(
                "This Work has no verified Git checkout yet. Its lead must checkpoint its current scope from the intended checkout before writing. Supply folder scopes as dir/**.".into(),
            ));
        }
        Ok(())
    }

    /// `checkouts` when non-empty, else `checkout_id`; primary first.
    pub fn checkout_list(&self) -> Vec<&str> {
        if self.checkouts.is_empty() {
            self.checkout_id.as_deref().into_iter().collect()
        } else {
            self.checkouts.iter().map(String::as_str).collect()
        }
    }

    pub fn has_checkout(&self, checkout: &str) -> bool {
        self.checkout_list().contains(&checkout)
    }

    /// Normalizes per the invariant (0/1 -> checkouts empty; 2+ -> checkout_id = list[0]).
    pub(super) fn set_checkouts(&mut self, mut list: Vec<String>) {
        self.checkout_id = list.first().cloned();
        if list.len() < 2 {
            list.clear();
        }
        self.checkouts = list;
    }

    /// Registers another checkout after the primary; a no-op when already registered.
    pub(super) fn add_checkout(&mut self, checkout: &str) -> Result<()> {
        if self.has_checkout(checkout) {
            return Ok(());
        }
        let mut list: Vec<String> = self
            .checkout_list()
            .into_iter()
            .map(str::to_owned)
            .collect();
        if list.len() >= MAX_WORK_CHECKOUTS {
            return Err(invalid("Work has too many checkouts"));
        }
        list.push(checkout.to_owned());
        self.set_checkouts(list);
        Ok(())
    }

    /// `branches` when non-empty, else `branch`; primary first.
    pub fn branch_list(&self) -> Vec<&str> {
        if self.branches.is_empty() {
            self.branch.as_deref().into_iter().collect()
        } else {
            self.branches.iter().map(String::as_str).collect()
        }
    }

    pub(super) fn set_primary_branch(&mut self, primary: &str) {
        let mut list: Vec<_> = self
            .branch_list()
            .into_iter()
            .skip(1)
            .map(str::to_owned)
            .collect();
        list.retain(|b| b != primary);
        list.insert(0, primary.to_owned());
        self.set_branches(list);
    }

    /// Normalizes per the invariant (0/1 -> branches empty; 2+ -> branch = list[0]).
    pub(super) fn set_branches(&mut self, mut list: Vec<String>) {
        self.branch = list.first().cloned();
        if list.len() < 2 {
            list.clear();
        }
        self.branches = list;
    }
}

impl WorkCheckpoint {
    /// The pause that ends a session whose Work reported no outcome. It keeps the next action and
    /// relations. Its operation id follows the Work's generation and sequence, so a repeat of the
    /// same end is a replay, and any change to the Work fences it.
    pub(super) fn auto_pause(item: &WorkItem, via: &str) -> Self {
        Self {
            work_id: item.id.clone(),
            operation_id: format!("{via}-done-{}-{}", item.generation, item.updated_seq),
            generation: item.generation,
            expected_updated_seq: Some(item.updated_seq),
            session: item.lead_session.clone(),
            kind: CheckpointKind::Pause,
            summary: AUTO_PAUSE_SUMMARY.into(),
            next_action: item
                .next_action
                .clone()
                .or_else(|| Some("Resume or deliberately hand over this unfinished work.".into())),
            scope: None,
            branch: None,
            branches: None,
            worktree: None,
            checkout_id: None,
            resolve_blocker: false,
            source_refs: Vec::new(),
            depends_on: item.depends_on.clone(),
            related_work: item.related_work.clone(),
            finished_paths: None,
        }
    }

    pub(super) fn validate(&self) -> Result<()> {
        validate_id("work", &self.work_id, "wrk")?;
        label("operation_id", &self.operation_id)?;
        if self.generation < 1 {
            return Err(invalid("generation must be positive"));
        }
        if self.expected_updated_seq.is_some_and(|seq| seq < 1) {
            return Err(invalid("expected_updated_seq must be positive"));
        }
        label("session", &self.session)?;
        text("summary", &self.summary, MAX_TEXT_BYTES)?;
        option_text("next_action", &self.next_action, MAX_TEXT_BYTES)?;
        if let Some(scope) = &self.scope {
            paths(scope)?;
        }
        if let Some(finished) = &self.finished_paths {
            paths(finished)?;
        }
        if let Some(branch) = &self.branch {
            branch_name(branch)?;
        }
        if let Some(list) = &self.branches {
            if list.len() > MAX_WORK_BRANCHES {
                return Err(invalid("branches has more than 16 entries"));
            }
            for (index, branch) in list.iter().enumerate() {
                branch_name(branch)?;
                if list[..index].contains(branch) {
                    return Err(invalid("duplicate branch in branches"));
                }
            }
            if self
                .branch
                .as_ref()
                .is_some_and(|branch| list.first() != Some(branch))
            {
                return Err(invalid("branch must equal the first entry of branches"));
            }
        }
        option_label("worktree", &self.worktree)?;
        validate_checkout_id(self.checkout_id.as_deref())?;
        if self.source_refs.len() > MAX_REFS {
            return Err(invalid("source_refs has more than 100 entries"));
        }
        for source in &self.source_refs {
            source.validate()?;
        }
        relations(&self.depends_on, &self.related_work)
    }

    /// Applies `branches` / `branch` per the wire contract; the only writer stores call.
    pub(super) fn apply_branches(&self, item: &mut WorkItem) {
        if let Some(list) = &self.branches {
            item.set_branches(list.clone());
        } else if let Some(primary) = &self.branch {
            let mut list = vec![primary.clone()];
            list.extend(
                item.branch_list()
                    .into_iter()
                    .skip(1)
                    .filter(|branch| *branch != primary)
                    .map(str::to_owned),
            );
            item.set_branches(list);
        }
    }

    pub(super) fn state(&self) -> WorkState {
        match self.kind {
            CheckpointKind::Progress | CheckpointKind::Decision => WorkState::Active,
            CheckpointKind::Blocker => WorkState::Blocked,
            CheckpointKind::Pause => WorkState::Paused,
            CheckpointKind::Finish => WorkState::Finished,
            CheckpointKind::Handover => WorkState::Handover,
        }
    }

    pub(super) fn normalized_scope(&self) -> Result<Option<Vec<String>>> {
        self.scope.as_deref().map(paths).transpose()
    }

    /// The finished paths the Work has after this checkpoint, given the scope it will have: the
    /// supplied set when there is one, else the previous set, minus paths the scope dropped.
    pub(super) fn finished_after(
        &self,
        previous: &[String],
        scope: &[String],
    ) -> Result<Vec<String>> {
        let mut finished = if let Some(supplied) = &self.finished_paths {
            let supplied = paths(supplied)?;
            let outside: Vec<_> = supplied
                .iter()
                .filter(|key| !scope.contains(key))
                .map(|key| super::intent::display(key))
                .collect();
            if !outside.is_empty() {
                return Err(invalid(&format!(
                    "finished_paths names paths that are not exact entries of the Work's scope: {}",
                    outside.join(", ")
                )));
            }
            supplied
        } else {
            previous.to_vec()
        };
        finished.retain(|key| scope.contains(key));
        Ok(finished)
    }
}

impl WorkRepositoryScope {
    /// The repository a repository-bound token works in.
    pub(super) fn of(principal: &super::Principal) -> Self {
        Self {
            provider: principal.owner.identity.provider.clone(),
            host: principal.owner.identity.host.clone(),
            repository: principal.repository.clone(),
            repository_id: principal.repository_id,
        }
    }

    pub(super) fn validate(&self) -> Result<()> {
        label("provider", &self.provider)?;
        label("host", &self.host)?;
        validate_repository(&self.repository)?;
        if self.repository_id.is_some_and(|id| id < 1) {
            return Err(invalid("repository_id must be positive"));
        }
        Ok(())
    }
}

impl SourceRef {
    fn validate(&self) -> Result<()> {
        match self {
            Self::RepositoryPath { path, line } => {
                spec_key(path)?;
                if line.is_some_and(|line| line == 0) {
                    return Err(invalid("source line must be positive"));
                }
            }
            Self::Commit { oid, path } => {
                if !matches!(oid.len(), 40 | 64)
                    || !oid.bytes().all(|byte| byte.is_ascii_hexdigit())
                {
                    return Err(invalid(
                        "commit oid must be 40 or 64 hexadecimal characters",
                    ));
                }
                if let Some(path) = path {
                    spec_key(path)?;
                }
            }
            Self::Work { work_id } => validate_id("work", work_id, "wrk")?,
            Self::CapturedEvent {
                session_id,
                event_id,
            } => {
                captured_identifier("captured event session_id", session_id)?;
                captured_identifier("captured event event_id", event_id)?;
            }
            Self::PriorWorkVersion { work_id, event_seq } => {
                validate_id("prior work version", work_id, "wrk")?;
                if *event_seq < 1 {
                    return Err(invalid("prior work version event_seq must be positive"));
                }
            }
        }
        Ok(())
    }
}

impl BriefingQuery {
    pub(super) fn validate(&self) -> Result<()> {
        if !(1..=MAX_WORK_PAGE).contains(&self.limit) {
            return Err(invalid("briefing limit must be 1 to 100"));
        }
        if self.after.is_some_and(|after| after < 0)
            || self.through.is_some_and(|through| through < 0)
        {
            return Err(invalid("briefing cursors must be non-negative"));
        }
        if let Some(id) = &self.delivery {
            validate_id("delivery", id, "dlv")?;
        }
        if let Some(subscriber) = &self.subscriber {
            label("briefing subscriber", subscriber)?;
        }
        if let Some(id) = &self.work_after {
            validate_id("work_after", id, "wrk")?;
        }
        Ok(())
    }
}

impl WorkOverviewQuery {
    pub(super) fn validate(&self, now: i64) -> Result<i64> {
        if !(1..=MAX_WORK_PAGE).contains(&self.limit) {
            return Err(invalid("overview limit must be 1 to 100"));
        }
        if let Some(id) = &self.after {
            validate_id("overview after", id, "wrk")?;
        }
        let since = self
            .recent_since
            .unwrap_or_else(|| now.saturating_sub(DEFAULT_RECENT_WORK_SECONDS));
        if since < 0 || since > now {
            return Err(invalid(
                "overview recent_since must be between zero and now",
            ));
        }
        Ok(since)
    }
}

pub(super) fn scope_overlap_reasons(
    your_scope: &[String],
    their_scope: &[String],
) -> Vec<WorkPathOverlap> {
    let mut reasons = Vec::new();
    for yours in your_scope {
        for theirs in their_scope {
            if overlaps(yours, theirs) {
                reasons.push(WorkPathOverlap {
                    your_path: display(yours),
                    their_path: display(theirs),
                });
                // Four displayed witnesses plus one overflow witness let
                // callers report incomplete reasons without materializing the
                // Cartesian product of two 256-path scopes.
                if reasons.len() == 5 {
                    return reasons;
                }
            }
        }
    }
    reasons
}

/// The first `max` overlapping pairs in item order; callers pass one past their page limit.
pub(super) fn work_overlap_pairs(items: &[WorkItem], max: usize) -> Vec<WorkOverlapPair> {
    let mut pairs = Vec::new();
    for (index, left) in items.iter().enumerate() {
        for right in &items[index + 1..] {
            if pairs.len() == max {
                return pairs;
            }
            let all_reasons = scope_overlap_reasons(&left.scope, &right.scope);
            let reasons_complete = all_reasons.len() <= 4;
            let reasons = all_reasons
                .into_iter()
                .take(4)
                .map(|reason| WorkPathPair {
                    left_path: reason.your_path,
                    right_path: reason.their_path,
                })
                .collect::<Vec<_>>();
            if !reasons.is_empty() {
                pairs.push(WorkOverlapPair {
                    left: left.clone(),
                    right: right.clone(),
                    reasons,
                    reasons_complete,
                });
            }
        }
    }
    pairs
}

/// Drops trailing items until the compact JSON array fits `budget`; true when any were dropped.
/// Each item is serialized once instead of re-serializing the whole array per drop.
pub(super) fn fit_json_budget<T: Serialize>(items: &mut Vec<T>, budget: usize) -> Result<bool> {
    let mut lengths = items
        .iter()
        .map(|item| serde_json::to_string(item).map(|json| json.len()))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|error| HubError::Unavailable(error.to_string()))?;
    // `[`, the items joined by `,`, then `]`: exactly what serde_json writes for the array.
    let mut total = 2 + lengths.iter().sum::<usize>() + lengths.len().saturating_sub(1);
    let mut dropped = false;
    while total > budget
        && let Some(length) = lengths.pop()
    {
        items.pop();
        total -= length + usize::from(!lengths.is_empty());
        dropped = true;
    }
    Ok(dropped)
}

impl WorkItem {
    /// The lead will not answer a request soon: it paused, or its claim is no longer active.
    pub(super) fn lead_idle(&self) -> bool {
        self.state == WorkState::Paused || self.claim_status != ClaimStatus::Active
    }
}

/// A lead's claim is active while its token is valid and it checked in recently.
pub(super) fn claim_status(last_checkin_at: i64, lead_valid: bool, now: i64) -> ClaimStatus {
    if now < last_checkin_at {
        ClaimStatus::Unknown
    } else if lead_valid && last_checkin_at >= now - CLAIM_STALE_SECONDS {
        ClaimStatus::Active
    } else {
        ClaimStatus::Stale
    }
}

/// Effective claim freshness once live session activity and an active lead wait are folded in.
/// `session_live` must be true only when the lead's token is valid and its session called within
/// `SESSION_TTL_SECONDS`. Shared by `agentscm_work_status` and the edit hook so both apply the
/// same staleness rule.
pub(super) fn effective_claim_status(
    projected: ClaimStatus,
    session_live: bool,
    lead_waiting: bool,
) -> ClaimStatus {
    if lead_waiting || (session_live && projected == ClaimStatus::Stale) {
        ClaimStatus::Active
    } else {
        projected
    }
}

impl BriefingAck {
    pub(super) fn validate(&self) -> Result<()> {
        validate_id("delivery", &self.delivery, "dlv")
    }
}

pub(super) fn relations(depends_on: &[String], related: &[String]) -> Result<()> {
    if depends_on.len() + related.len() > MAX_RELATIONS {
        return Err(invalid("work has more than 100 relations"));
    }
    let mut seen = BTreeSet::new();
    for id in depends_on.iter().chain(related) {
        validate_id("related work", id, "wrk")?;
        if !seen.insert(id) {
            return Err(invalid("work relations must be unique"));
        }
    }
    Ok(())
}

fn paths(input: &[String]) -> Result<Vec<String>> {
    if input.len() > MAX_SCOPE {
        return Err(invalid("scope has more than 256 paths"));
    }
    let mut paths = input
        .iter()
        .map(|path| spec_key(path))
        .collect::<Result<Vec<_>>>()?;
    paths.sort();
    paths.dedup();
    Ok(paths)
}

pub(super) fn normalized_scope(input: &[String]) -> Result<Vec<String>> {
    paths(input)
}

pub(super) fn uncovered_scope(declared: &[String], requested: &[String]) -> Vec<String> {
    requested
        .iter()
        .filter(|requested| {
            !declared.iter().any(|declared| {
                declared == *requested
                    || (declared.ends_with('/') && requested.starts_with(declared))
            })
        })
        .cloned()
        .collect()
}

fn label(name: &str, value: &str) -> Result<()> {
    text(name, value, MAX_LABEL_BYTES)
}

pub(super) fn branch_name(branch: &str) -> Result<()> {
    label("branch", branch)?;
    if !valid_ref_name(branch) {
        return Err(invalid("branch is not a valid git ref name"));
    }
    Ok(())
}

/// A full commit id: the immutable source a holder pushed, never an abbreviation or a ref.
pub(super) fn source_revision(revision: &str) -> Result<()> {
    if !matches!(revision.len(), 40 | 64) || !revision.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid(
            "source_revision must be a full commit id of 40 or 64 hexadecimal characters",
        ));
    }
    Ok(())
}

/// Hook-only marker for a client that found Git but could not verify this checkout.
pub const UNKNOWN_CHECKOUT: &str = "unverified";
pub const CHECKOUT_HEADER: &str = "x-agentscm-checkout-id";

pub(super) fn checkout_header(headers: &axum::http::HeaderMap) -> Result<Option<String>> {
    let id = headers
        .get(CHECKOUT_HEADER)
        .map(|header| {
            header
                .to_str()
                .map_err(|_| invalid("invalid Git checkout identity"))
        })
        .transpose()?;
    validate_checkout_id(id)?;
    Ok(id.map(str::to_owned))
}

pub fn validate_checkout_id(value: Option<&str>) -> Result<()> {
    if let Some(id) = value
        && !id.strip_prefix("checkout_").is_some_and(|hex| {
            hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
    {
        return Err(invalid("invalid Git checkout identity"));
    }
    Ok(())
}

fn option_label(name: &str, value: &Option<String>) -> Result<()> {
    value
        .as_deref()
        .map(|value| label(name, value))
        .transpose()
        .map(|_| ())
}

fn option_text(name: &str, value: &Option<String>, max: usize) -> Result<()> {
    value
        .as_deref()
        .map(|value| text(name, value, max))
        .transpose()
        .map(|_| ())
}

fn captured_identifier(name: &str, value: &str) -> Result<()> {
    let valid = !value.is_empty()
        && value.len() <= MAX_LABEL_BYTES
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':' | b'@')
        });
    if valid {
        Ok(())
    } else {
        Err(invalid(&format!(
            "{name} must be 1..{MAX_LABEL_BYTES} bytes of identifier characters"
        )))
    }
}

pub(super) fn validate_id(name: &str, value: &str, prefix: &str) -> Result<()> {
    let valid = value
        .strip_prefix(&format!("{prefix}_"))
        .is_some_and(|hex| {
            hex.len() == 32
                && hex
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        });
    if valid {
        Ok(())
    } else {
        Err(HubError::Invalid(format!(
            "{name} must be {prefix}_ and 32 lowercase hex"
        )))
    }
}

pub(super) fn invalid(message: &str) -> HubError {
    HubError::Invalid(message.to_owned())
}

/// The caller attaches its repository; see `WorkWho::capacity`.
pub(super) fn check_work_payload_capacity(used: i64, delta: i64, limit: i64) -> Result<()> {
    if used.checked_add(delta).is_none_or(|total| total > limit) {
        return Err(HubError::capacity(
            super::capacity::CapacityLimit::WorkStorage,
            None,
        ));
    }
    Ok(())
}

pub(super) fn work_payload_row_bytes(payload_len: usize) -> Result<i64> {
    i64::try_from(payload_len)
        .ok()
        .and_then(|len| len.checked_add(WORK_PAYLOAD_ROW_BYTES))
        .ok_or_else(|| invalid("work payload size is too large"))
}

pub(super) fn work_event_payload_bytes(event: &Event) -> Result<i64> {
    work_payload_row_bytes(
        event
            .data
            .len()
            .saturating_add(event.kind.len())
            .saturating_add(event.subject.len()),
    )
}

pub(super) fn work_transition_payload_bytes(snapshot: &str, event: &Event) -> Result<i64> {
    let snapshot = work_payload_row_bytes(snapshot.len())?;
    let event = work_event_payload_bytes(event)?;
    snapshot
        .checked_mul(2)
        .and_then(|bytes| bytes.checked_add(event))
        .ok_or_else(|| invalid("work payload size is too large"))
}

pub(super) fn work_checkpoint_payload_delta(
    snapshot: &str,
    event: &Event,
    previous_item_bytes: i64,
    request_len: usize,
) -> Result<i64> {
    let request_bytes = work_payload_row_bytes(request_len)?;
    work_transition_payload_bytes(snapshot, event)?
        .checked_sub(previous_item_bytes)
        .and_then(|bytes| bytes.checked_add(request_bytes))
        .ok_or_else(|| invalid("work payload size is too large"))
}

pub(super) fn state_name(state: WorkState) -> &'static str {
    match state {
        WorkState::Active => "active",
        WorkState::Blocked => "blocked",
        WorkState::Paused => "paused",
        WorkState::Finished => "finished",
        WorkState::Handover => "handover",
    }
}

pub(super) fn work_event(kind: &'static str, item: &WorkItem) -> Result<Event> {
    let mut event = Event::new(
        kind,
        &item.id,
        serde_json::json!({
            "generation": item.generation,
            "owner": item.owner,
            "repository": item.repository,
            "state": state_name(item.state),
        }),
    )?;
    if kind == "work_started" {
        let mut data: serde_json::Value = decode_json(&event.data)?;
        data["initial_issue_choice"] = serde_json::json!(&item.initial_issue_choice);
        data["issue_choice_provenance"] = serde_json::json!("caller_asserted");
        event.data = encode_json(&data)?;
    }
    event.at = item.updated_at;
    Ok(event)
}

pub(super) fn work_takeover_event(
    item: &WorkItem,
    previous_checkout_id: Option<&str>,
) -> Result<Event> {
    let mut event = work_event("work_takeover", item)?;
    if previous_checkout_id != item.checkout_id.as_deref() {
        let mut data: serde_json::Value = decode_json(&event.data)?;
        data["previous_checkout_id"] = serde_json::json!(previous_checkout_id);
        data["checkout_id"] = serde_json::json!(&item.checkout_id);
        event.data = encode_json(&data)?;
    }
    Ok(event)
}

/// Stored idempotency receipt row joined with the committed Work snapshot.
#[derive(Clone, Debug)]
pub(super) struct StoredWorkOp {
    pub request: String,
    pub committed_snapshot: String,
    pub event_seq: i64,
}

pub(super) fn encode_json<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(|error| HubError::Unavailable(error.to_string()))
}

pub(super) fn decode_json<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T> {
    serde_json::from_str(raw).map_err(|error| HubError::Unavailable(error.to_string()))
}

pub(super) fn check_work_delivery_page(page: &str) -> Result<()> {
    if work_payload_row_bytes(page.len())? > WORK_DELIVERY_RESERVATION_BYTES {
        return Err(invalid(
            "serialized briefing exceeds the 4194304-byte delivery reservation",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        WORK_DELIVERY_RESERVATION_BYTES, WORK_PAYLOAD_ROW_BYTES, check_work_delivery_page,
        check_work_payload_capacity, delivery_cuts, unclaimed_pulls,
    };
    use crate::hub::sync::OpenPull;

    fn pull(number: i64, head: &str) -> OpenPull {
        pull_from(number, head, 7)
    }

    fn pull_from(number: i64, head: &str, head_repository: i64) -> OpenPull {
        OpenPull::from_observation(&serde_json::json!({
            "number": number, "title": "T", "head_ref": head,
            "repository_id": 7, "head_repository_id": head_repository,
            "author": {"login": "a"}, "html_url": "https://x/p", "files": ["f"],
            "files_truncated": true}))
    }

    fn numbers(pulls: &[super::UnclaimedPull]) -> Vec<i64> {
        pulls.iter().map(|p| p.number).collect()
    }

    #[test]
    fn unclaimed_pulls_skip_claimed_branches_and_links() {
        let open = [
            pull(3, "cloud/c"),
            pull(1, "mine"),
            pull(2, "multi-b"),
            pull(4, "linked"),
            pull_from(5, "mine", 99),
        ];
        let (pulls, complete) =
            unclaimed_pulls(Some(&open), &["mine", "multi-a", "multi-b"], &[4], true, 10);
        // The fork's pull request (5) shares a claimed branch name but is not that branch.
        assert_eq!(numbers(&pulls), [5, 3]);
        assert_eq!((pulls[1].files, pulls[1].files_truncated), (1, true));
        assert_eq!(pulls[1].author, "a");
        assert!(complete);
    }

    #[test]
    fn unclaimed_pulls_report_truncation_and_keep_the_newest() {
        let open = [pull(2, "b"), pull(1, "a")];
        let (pulls, complete) = unclaimed_pulls(Some(&open), &[], &[], true, 1);
        assert_eq!(numbers(&pulls), [2]);
        assert!(!complete);
    }

    #[test]
    fn unclaimed_pulls_are_unknown_without_a_repository_or_full_claims() {
        let open = [pull(1, "a")];
        assert_eq!(unclaimed_pulls(None, &[], &[], true, 10), (vec![], false));
        let (pulls, complete) = unclaimed_pulls(Some(&open), &[], &[], false, 10);
        assert_eq!((numbers(&pulls), complete), (vec![1], false));
        let many: Vec<_> = (1..=1000).map(|n| pull(n, "b")).collect();
        assert!(!unclaimed_pulls(Some(&many), &[], &[], true, 5).1);
    }

    #[test]
    fn compaction_ends_only_deliveries_below_a_raised_floor() {
        // Nothing raised: no delivery ends.
        assert_eq!(delivery_cuts([5, 9, 2], [5, 9, 2], 4, 4), (0, 0));
        // Any raised event floor cuts at the highest new floor; merges are separate.
        assert_eq!(delivery_cuts([5, 9, 2], [12, 9, 2], 4, 4), (12, 0));
        assert_eq!(delivery_cuts([5, 9, 2], [5, 9, 2], 4, 7), (0, 7));
        // A raised floor below another, unraised one still cuts: events 600-950 were removed.
        assert_eq!(
            delivery_cuts([500, 900, 1000], [950, 900, 1000], 0, 0),
            (950, 0)
        );
    }

    #[test]
    fn overlap_witnesses_bound_dense_scope_expansions() {
        let requested = (0..256).map(|i| format!("src/{i}/")).collect::<Vec<_>>();
        let assigned = (0..256)
            .map(|i| format!("src/0/{i}.rs"))
            .collect::<Vec<_>>();
        let reasons = super::scope_overlap_reasons(&requested, &assigned);
        assert_eq!(reasons.len(), 5, "four witnesses and one overflow marker");
        assert!(reasons.iter().all(|r| r.your_path == "src/0/**"));
        assert!(super::scope_overlap_reasons(&["docs/".into()], &assigned).is_empty());
    }

    #[test]
    fn work_payload_capacity_is_atomic_math_and_allows_non_growing_effects() {
        assert!(check_work_payload_capacity(90, 10, 100).is_ok());
        assert!(check_work_payload_capacity(100, 0, 100).is_ok());
        assert!(check_work_payload_capacity(100, -10, 100).is_ok());
        assert!(check_work_payload_capacity(91, 10, 100).is_err());
        assert!(check_work_payload_capacity(i64::MAX, 1, i64::MAX).is_err());
    }

    #[test]
    fn json_budget_matches_whole_array_serialization() {
        let items = ["a", "bb", "", "dddd"].map(String::from).to_vec();
        for budget in 0..30 {
            let mut fitted = items.clone();
            let dropped = super::fit_json_budget(&mut fitted, budget).unwrap();
            let mut expected = items.clone();
            while !expected.is_empty() && serde_json::to_string(&expected).unwrap().len() > budget {
                expected.pop();
            }
            assert_eq!(
                (fitted, dropped),
                (expected.clone(), expected.len() < items.len())
            );
        }
    }

    #[test]
    fn delivery_page_must_fit_its_reserved_bytes() {
        let payload = (WORK_DELIVERY_RESERVATION_BYTES - WORK_PAYLOAD_ROW_BYTES) as usize;
        assert!(check_work_delivery_page(&"x".repeat(payload)).is_ok());
        assert!(check_work_delivery_page(&"x".repeat(payload + 1)).is_err());
    }

    #[test]
    fn a_snapshot_stored_before_descriptions_still_decodes() {
        let mut snapshot = serde_json::json!({
            "id": "wrk_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "repository": "acme/widgets",
            "owner": "usr_alice", "owner_login": "alice",
            "source": {"kind": "native", "request_key": "synthetic"},
            "title": "Synthetic", "state": "active", "claim_status": "active",
            "last_checkin_at": 1, "generation": 1, "lead_token": "tok_alice",
            "lead_agent": "agent", "lead_session": "session",
            "participants": [{"owner": "usr_alice", "login": "alice", "token": "tok_alice",
                "agent": "agent", "session": "session", "role": "lead"}],
            "scope": [], "branch": null, "worktree": null, "next_action": null,
            "current": null, "blocker": null, "depends_on": [], "related_work": [],
            "created_at": 1, "updated_at": 1, "created_seq": 1, "updated_seq": 1
        });
        let old: super::WorkItem = serde_json::from_value(snapshot.clone()).unwrap();
        assert_eq!(old.description, None);
        // Work without a description keeps the snapshot shape older readers decode.
        assert!(
            serde_json::to_value(&old)
                .unwrap()
                .get("description")
                .is_none()
        );
        snapshot["description"] = "Says what the Work changes and why.".into();
        let described: super::WorkItem = serde_json::from_value(snapshot).unwrap();
        assert_eq!(
            described.description.as_deref(),
            Some("Says what the Work changes and why.")
        );
    }

    mod branches {
        use super::super::*;

        fn item(branch: Option<&str>) -> WorkItem {
            WorkItem {
                initial_issue_choice: Default::default(),
                issue_link: None,
                id: "wrk_1".to_owned(),
                repository: "example/repo".to_owned(),
                owner: "user-1".to_owned(),
                owner_login: "owner".to_owned(),
                source: WorkSource::Native {
                    request_key: "key".to_owned(),
                },
                title: "Synthetic".to_owned(),
                description: None,
                state: WorkState::Active,
                claim_status: ClaimStatus::Active,
                last_checkin_at: 10,
                reported_at: None,
                generation: 1,
                lead_token: "token".to_owned(),
                lead_agent: "agent".to_owned(),
                lead_session: "session".to_owned(),
                participants: Vec::new(),
                scope: Vec::new(),
                finished_paths: Vec::new(),
                branch: branch.map(str::to_owned),
                branches: Vec::new(),
                checkout_id: None,
                checkouts: Vec::new(),
                worktree: None,
                next_action: None,
                current: None,
                blocker: None,
                depends_on: Vec::new(),
                related_work: Vec::new(),
                created_at: 1,
                updated_at: 10,
                created_seq: 1,
                updated_seq: 1,
            }
        }

        fn strings(list: &[&str]) -> Vec<String> {
            list.iter().map(|s| (*s).to_owned()).collect()
        }

        fn checkpoint(branch: Option<&str>, branches: Option<&[&str]>) -> WorkCheckpoint {
            let mut checkpoint = WorkCheckpoint::auto_pause(&item(None), "test");
            checkpoint.work_id = format!("wrk_{}", "a".repeat(32));
            checkpoint.branch = branch.map(str::to_owned);
            checkpoint.branches = branches.map(strings);
            checkpoint
        }

        #[test]
        fn set_branches_keeps_one_branch_work_in_todays_shape() {
            let mut work = item(Some("old"));
            work.set_branches(strings(&["a"]));
            assert_eq!(
                (work.branch.as_deref(), work.branches.len()),
                (Some("a"), 0)
            );
            work.set_branches(strings(&["a", "b"]));
            assert_eq!(work.branch.as_deref(), Some("a"));
            assert_eq!(work.branch_list(), ["a", "b"]);
            work.set_branches(Vec::new());
            assert_eq!((work.branch.as_deref(), work.branches.len()), (None, 0));
            assert!(work.branch_list().is_empty());
            // An old snapshot with no `branches` key reads as one-branch Work.
            let mut value = serde_json::to_value(item(Some("a"))).unwrap();
            assert!(value.get("branches").is_none());
            value.as_object_mut().unwrap().remove("branches");
            let old: WorkItem = serde_json::from_value(value).unwrap();
            assert_eq!(old.branch_list(), ["a"]);
        }

        #[test]
        fn checkouts_stay_out_of_single_checkout_snapshots_and_cap_at_the_limit() {
            let mut work = item(None);
            work.set_checkouts(strings(&["a"]));
            let mut value = serde_json::to_value(&work).unwrap();
            assert_eq!(value["checkout_id"], "a");
            assert!(value.get("checkouts").is_none());
            // An old snapshot with no `checkouts` key reads as a one-checkout Work.
            let old: WorkItem = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(old.checkout_list(), ["a"]);
            work.add_checkout("b").unwrap();
            work.add_checkout("a").unwrap();
            assert_eq!(work.checkout_list(), ["a", "b"]);
            assert_eq!(work.checkout_id.as_deref(), Some("a"));
            value = serde_json::to_value(&work).unwrap();
            assert_eq!(value["checkouts"], serde_json::json!(["a", "b"]));
            for i in 2..MAX_WORK_CHECKOUTS {
                work.add_checkout(&format!("c{i}")).unwrap();
            }
            assert!(work.add_checkout("overflow").is_err());
            assert!(!work.has_checkout("overflow"));
        }

        #[test]
        fn branch_alone_replaces_the_primary_and_keeps_the_rest() {
            let mut work = item(None);
            work.set_branches(strings(&["a", "b", "c"]));
            checkpoint(Some("c"), None).apply_branches(&mut work);
            assert_eq!(work.branch_list(), ["c", "b"]);
            checkpoint(None, None).apply_branches(&mut work);
            assert_eq!(work.branch_list(), ["c", "b"]);
            checkpoint(None, Some(&[])).apply_branches(&mut work);
            assert!(work.branch.is_none() && work.branches.is_empty());
        }

        #[test]
        fn branches_are_validated() {
            let many: Vec<String> = (0..=MAX_WORK_BRANCHES).map(|i| format!("b{i}")).collect();
            let many: Vec<&str> = many.iter().map(String::as_str).collect();
            for (branch, branches, message) in [
                (None, &many[..], "branches has more than 16 entries"),
                (None, &["a", "a"][..], "duplicate branch in branches"),
                (
                    None,
                    &["a", "bad..ref"][..],
                    "branch is not a valid git ref name",
                ),
                (
                    Some("b"),
                    &["a", "b"][..],
                    "branch must equal the first entry of branches",
                ),
                (
                    Some("a"),
                    &[][..],
                    "branch must equal the first entry of branches",
                ),
            ] {
                let error = checkpoint(branch, Some(branches)).validate().unwrap_err();
                assert!(error.to_string().contains(message), "{error}");
            }
            assert!(checkpoint(Some("a"), Some(&["a", "b"])).validate().is_ok());
            assert!(checkpoint(None, Some(&[])).validate().is_ok());
            assert!(
                checkpoint(None, Some(&many[..MAX_WORK_BRANCHES]))
                    .validate()
                    .is_ok()
            );
        }
    }
}

#[cfg(test)]
#[path = "work_checkout_resume_test.rs"]
mod checkout_resume_test;
