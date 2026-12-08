//! Pure rules for durable Work outcomes and temporary scope reservations.
//!
//! This module holds no store access. It decides which transitions an actor may request from a
//! state and builds the `WorkOperationalV1` projection from facts the caller has already read.
//! The design is in `docs/design/work-lifecycle.md`.
use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::work::{CheckpointKind, ClaimStatus, ReclaimedHold, WorkItem, WorkState};

/// Version 1 of the reports that embed these types without `activity`, such as reconciliation.
pub(super) const SCHEMA_VERSION_V1: u16 = 1;
/// The operational projection's version: 2 added the reservation lease to `activity`.
pub(super) const OPERATIONAL_SCHEMA_VERSION: u16 = 2;
/// A reservation lapses this long after its lead session last renewed it.
pub const LEASE_SECONDS: i64 = 1200;
/// A hook's session end cuts the reservation to this much longer, unless the session comes back:
/// a client that ends its session every turn keeps its hold, one that never returns frees it.
pub const SESSION_END_LEASE_SECONDS: i64 = 300;
/// A `retain` keeps the reservation at most this long without lead activity.
pub const RETAIN_CAP_SECONDS: i64 = 7200;
/// The lead session renews its lease at most this often.
pub(super) const RENEW_INTERVAL_SECONDS: i64 = 60;
/// A shell call that is still running keeps its session's leases live at most this long.
pub const IN_FLIGHT_CAP_SECONDS: i64 = 3600;
/// The start of the refusal a lead meets after its reservation lapsed; every surface shows it.
pub const LEASE_LAPSED: &str = "LEASE_LAPSED";
/// The start of the refusal of an edit not linked to a current assignment of its session. Like
/// `LEASE_LAPSED`, it holds for every repeat until a start or checkpoint links the edit.
pub const EDIT_UNLINKED: &str = "EDIT_UNLINKED";
/// The start of the one refusal a session meets at its first edit while it has declared no Work.
/// Unlike `EDIT_UNLINKED`, a repeat of the edit passes.
pub const WORK_UNDECLARED: &str = "WORK_UNDECLARED";
/// Participants from owners other than the Work's own. The rest of the 100 participants stay for
/// the owner's sessions, so other owners cannot block a resume or slow cleanup without bound.
pub const MAX_OTHER_OWNER_PARTICIPANTS: usize = 25;

/// Whole minutes from a hold's last renewal to its lapse: 20 for an idle lease, longer after a
/// shell call or a retain.
fn held_minutes(renewed: i64, expired: i64) -> i64 {
    (expired - renewed).max(0) / 60
}

/// What met a lapsed hold that nothing took.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Unheld {
    Edit,
    Retain,
    /// A start whose session the Hub resolved because the call named none.
    UnnamedStart,
}

/// How a lead whose MCP tools are bound to another repository reaches this one: the CLI, run in
/// the file's own checkout, which is bound to it.
pub(super) const OTHER_REPOSITORY_ROUTE: &str = "If your AgentSCM tools are bound to another repository, that call reaches the wrong one: run `agentscm work start` inside this file's checkout instead, with the same work_id, takeover_generation and session, and the Work's title, as JSON on standard input.";

/// The refusal on Work `id` at `generation` whose lease, last renewed at `renewed`, lapsed at
/// `expired` while nothing took its scope: it must be held again through fresh admission first,
/// which needs the current generation.
pub(super) fn lapsed_unheld_text(
    id: &str,
    generation: i64,
    renewed: i64,
    expired: i64,
    what: Unheld,
) -> String {
    let start = format!("agentscm_start with work_id {id}, takeover_generation {generation}");
    let what = match what {
        Unheld::Edit => {
            format!("Hold it again before editing: the lead runs {start} and its session")
        }
        Unheld::Retain => {
            format!("A retain cannot revive it: hold it again with {start} and its session")
        }
        Unheld::UnnamedStart => format!(
            "This start names no session, so it cannot hold it again: the lead runs {start} and its session named"
        ),
    };
    format!(
        "{LEASE_LAPSED}: the hold on {id} lapsed at Unix {expired}, {} minutes after its lead session last renewed it. Nothing held the scope when this was refused, but other Work may take it at any time. {what}; a helper rejoins after that. {OTHER_REPOSITORY_ROUTE}",
        held_minutes(renewed, expired)
    )
}

/// The refusal of an edit or a start by the lead of Work `id` whose reservation lapsed, from the
/// `reservation_lapsed` event `data`: when it lapsed, which Work took the scope and how to resume.
pub(super) fn lapsed_refusal_text(
    id: &str,
    generation: i64,
    data: &serde_json::Value,
    holder: &str,
    holder_agent: Option<&str>,
) -> String {
    let expired = data["expires_at"].as_i64().unwrap_or_default();
    let renewed = data["renewed_at"].as_i64().unwrap_or(expired);
    let branch = data["branch"].as_str().map_or_else(
        || "Its branch".to_owned(),
        |branch| format!("Branch {branch}"),
    );
    let holder = match holder_agent {
        Some(agent) => format!(
            "{holder} (led by agent {} when this was refused)",
            super::advice::agent_name(agent)
        ),
        None => holder.to_owned(),
    };
    format!(
        "{LEASE_LAPSED}: your hold on {id} lapsed at Unix {expired}, {} minutes after this session last renewed it, and {holder} took the scope then. {branch} may hold unpushed work: push or set it aside before you continue. Resume with agentscm_start work_id {id} takeover_generation {generation}, a fresh admission that conflicts while the scope is held. {OTHER_REPOSITORY_ROUTE}",
        held_minutes(renewed, expired)
    )
}

/// What an admission tells its caller about the lapsed hold of `item`, which lapsed at `expired`,
/// whose scope it took.
pub(super) fn reclaimed_hold(item: &WorkItem, expired: i64) -> ReclaimedHold {
    let branch = item.branch.as_deref().map_or_else(
        || "its branch".to_owned(),
        |branch| format!("branch {branch}"),
    );
    ReclaimedHold {
        work_id: item.id.clone(),
        lead_agent: item.lead_agent.clone(),
        branch: item.branch.clone(),
        lapsed_at: expired,
        notice: format!(
            "AgentSCM: this admission took the scope of {id}, whose hold lapsed at Unix {expired}. Its lead agent {agent} may have edits on {branch} that it never pushed: check with that agent or its owner before you change the same files.",
            id = item.id,
            agent = super::advice::agent_name(&item.lead_agent),
        ),
    }
}

/// Where a hook saw a tool call: a shell call may run longer than a lease, so its start and end
/// are counted; any other call only renews.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallPhase {
    Tick,
    Start,
    End,
}

/// What renews the lead session's lease, from what the Hub saw of that session.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RenewalCoverage {
    /// A hook reported the session's tool calls, so every tool call renews.
    ToolCalls,
    /// The only hook reports each tool call's end and none's start (Cursor's `postToolUse`), so a
    /// session inside one long call does not renew.
    ToolEnds,
    /// Hooks report only edits (an older `client setup`): edits, MCP calls and checkpoints renew.
    Edits,
    /// MCP only: named MCP calls and checkpoints renew.
    McpOnly,
    /// The Hub keeps no record of the lead session.
    Unknown,
}

impl RenewalCoverage {
    /// From the lead session's stored `via` modes and whether a hook reported a tool call.
    pub(super) fn of(via: Option<&str>, tool_activity: bool) -> Self {
        let Some(via) = via else {
            return Self::Unknown;
        };
        let modes: Vec<String> = serde_json::from_str(via).unwrap_or_default();
        let mut hooks = modes
            .iter()
            .filter(|mode| mode.starts_with("hook:"))
            .peekable();
        let hooked = hooks.peek().is_some();
        if tool_activity && hooked && hooks.all(|mode| mode == "hook:cursor") {
            Self::ToolEnds
        } else if tool_activity {
            Self::ToolCalls
        } else if hooked {
            Self::Edits
        } else {
            Self::McpOnly
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::ToolCalls => "It renews on every tool call.",
            Self::ToolEnds => {
                "Its agent reports only the end of each tool call, so a session inside one call longer than the lease lapses meanwhile."
            }
            Self::Edits => {
                "Its agent reports only edits, so a busy session that edits nothing lapses; run agentscm client setup in its checkout to renew on every tool call."
            }
            Self::McpOnly => {
                "It renews only on named MCP calls and checkpoints; a busy session that makes neither lapses."
            }
            Self::Unknown => {
                "The Hub keeps no record of the lead session, so nothing is known to renew it."
            }
        }
    }
}
/// Largest number of reservation-holding Work in one operational overview.
pub(super) const MAX_OPERATIONAL_WORK: usize = 100;

/// Why a finished Work item ended. Stored beside `WorkState::Finished`, never as a state.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TerminalOutcome {
    Completed,
    Abandoned,
    Superseded,
}

impl TerminalOutcome {
    /// The `hub_work_items.terminal_outcome` column value.
    pub(super) fn column(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Abandoned => "abandoned",
            Self::Superseded => "superseded",
        }
    }

    pub fn from_column(value: &str) -> Option<Self> {
        match value {
            "completed" => Some(Self::Completed),
            "abandoned" => Some(Self::Abandoned),
            "superseded" => Some(Self::Superseded),
            _ => None,
        }
    }
}

/// How a reservation was acquired. No reservation is represented by the absence of a basis.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReservationBasis {
    /// Backfilled or left behind by a pause or handover without an explicit decision.
    #[serde(rename = "implicit")]
    LegacyImplicit,
    Admitted,
    Retained,
}

/// How long a reservation with the `reservation_basis` column value `basis` lasts from the
/// admission, decision or renewal that set it.
pub(super) fn lease_seconds(basis: &str) -> i64 {
    if basis == ReservationBasis::Retained.column() {
        RETAIN_CAP_SECONDS
    } else {
        LEASE_SECONDS
    }
}

/// A held reservation's last renewal and its expiry, in server Unix seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Lease {
    pub(super) renewed_at: i64,
    pub(super) expires_at: i64,
    /// When the Hub's clock heartbeat last extended the lease after a restart or a forward clock
    /// jump; None once the lead's activity, an admission or a decision set it again.
    pub(super) grace_at: Option<i64>,
}

impl ReservationBasis {
    /// The `hub_work_items.reservation_basis` column value.
    pub(super) fn column(self) -> &'static str {
        match self {
            Self::LegacyImplicit => "legacy_implicit",
            Self::Admitted => "admitted",
            Self::Retained => "retained",
        }
    }

    pub fn from_column(value: &str) -> Option<Self> {
        match value {
            "legacy_implicit" => Some(Self::LegacyImplicit),
            "admitted" => Some(Self::Admitted),
            "retained" => Some(Self::Retained),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkTransitionKind {
    Release,
    Retain,
    Complete,
    Abandon,
    Supersede,
    Reopen,
    /// Removes named non-lead participants from the Work. A participant repair: it changes no
    /// state, outcome or reservation, so a state never lists it among its operational remedies;
    /// recovery offers it when the participant list needs repair.
    PruneParticipants,
    /// Releases named paths from the reservation and keeps the rest. It needs the paths, so a
    /// state never lists it among its operational remedies.
    ReleasePaths,
}

impl WorkTransitionKind {
    /// Decodes a stored `data.transition` string; `None` for an unrecognised value.
    pub(super) fn from_stored(value: &str) -> Option<Self> {
        serde_json::from_value(serde_json::Value::String(value.to_owned())).ok()
    }

    pub(super) const ALL: [Self; 8] = [
        Self::Release,
        Self::Retain,
        Self::Complete,
        Self::Abandon,
        Self::Supersede,
        Self::Reopen,
        Self::PruneParticipants,
        Self::ReleasePaths,
    ];

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Retain => "retain",
            Self::Complete => "complete",
            Self::Abandon => "abandon",
            Self::Supersede => "supersede",
            Self::Reopen => "reopen",
            Self::PruneParticipants => "prune_participants",
            Self::ReleasePaths => "release_paths",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkActorKind {
    Lead,
    Owner,
    Admin,
}

impl WorkActorKind {
    pub const ALL: [Self; 3] = [Self::Lead, Self::Owner, Self::Admin];
}

/// How the actor authenticated. Only an agent session can become the lead of reopened Work.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ActorVia {
    Agent,
    Person,
    /// The Hub acting on provider facts for the Work's owner: a repository's opted-in release,
    /// the completion of Work whose pull request it observed merge, or abandoning quiet Work. It
    /// has no login and may only release, complete or abandon.
    Policy,
}

impl ActorVia {
    pub const ALL: [Self; 3] = [Self::Agent, Self::Person, Self::Policy];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    /// The actor kind may not request this transition at all.
    NotAuthorized,
    /// The state does not allow the transition.
    WrongState,
    /// Release and retain need a held reservation.
    NoReservation,
}

pub(super) type Decision = std::result::Result<(), Refusal>;

/// Decides one transition. Authorization is checked first, then state, then the reservation.
pub(super) fn decide_transition(
    kind: WorkTransitionKind,
    actor: WorkActorKind,
    via: ActorVia,
    lifecycle: LifecycleShape,
) -> Decision {
    use WorkActorKind::{Admin, Lead, Owner};
    use WorkTransitionKind::{
        Abandon, Complete, PruneParticipants, Release, ReleasePaths, Reopen, Retain, Supersede,
    };
    let authorized = match kind {
        _ if via == ActorVia::Policy => matches!(kind, Release | Complete | Abandon),
        Release | Abandon | Supersede => true,
        PruneParticipants => actor != Lead,
        Retain | Complete | ReleasePaths => actor != Admin,
        Reopen => actor != Admin && via == ActorVia::Agent,
    };
    // A lead is an agent session by definition; an administrator acts through a web sign-in.
    let consistent = match actor {
        Lead => via == ActorVia::Agent,
        Admin => via == ActorVia::Person,
        Owner => true,
    };
    if !authorized || !consistent {
        return Err(Refusal::NotAuthorized);
    }
    match (kind, lifecycle) {
        (Reopen, WorkLifecycleState::Finished { .. }) => Ok(()),
        (Reopen, WorkLifecycleState::Unfinished { .. }) => Err(Refusal::WrongState),
        (PruneParticipants, _) => Ok(()),
        (_, WorkLifecycleState::Finished { .. }) => Err(Refusal::WrongState),
        (
            Release | Retain | ReleasePaths,
            WorkLifecycleState::Unfinished {
                reservation: false, ..
            },
        ) => Err(Refusal::NoReservation),
        (_, WorkLifecycleState::Unfinished { .. }) => Ok(()),
    }
}

/// Transitions the lifecycle state allows, sorted by wire name, without regard to who may request
/// them.
pub(super) fn remedies_for(lifecycle: LifecycleShape) -> Vec<WorkTransitionKind> {
    let mut found: Vec<_> = WorkTransitionKind::ALL
        .into_iter()
        .filter(|kind| {
            !matches!(
                kind,
                WorkTransitionKind::PruneParticipants | WorkTransitionKind::ReleasePaths
            )
        })
        .filter(|kind| {
            // Each kind is allowed to at least one actor in the matrix; probe with the actor
            // that is allowed most often so the answer depends only on state and reservation.
            [
                (WorkActorKind::Lead, ActorVia::Agent),
                (WorkActorKind::Owner, ActorVia::Agent),
                (WorkActorKind::Admin, ActorVia::Person),
            ]
            .into_iter()
            .any(|(actor, via)| decide_transition(*kind, actor, via, lifecycle).is_ok())
        })
        .collect();
    found.sort_by_key(|kind| kind.as_str());
    found
}

/// Compatibility adapter for frozen labs callers (`work_reconciliation.rs`); new callers use
/// [`remedies_for`].
pub(super) fn remedies(state: WorkState, reservation_held: bool) -> Vec<WorkTransitionKind> {
    remedies_for(LifecycleShape::from_state_and_held(state, reservation_held))
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeValue {
    Completed,
    Abandoned,
    Superseded,
    /// Finished before outcomes were recorded.
    Unstated,
    /// Not finished.
    None,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeProvenance {
    AgentReport,
    Person,
    Admin,
    /// The Hub completed the Work after it observed the Work's pull request merge.
    HubObservedMerge,
    /// The Hub completed the Work after it observed the Work's issue close as completed.
    HubObservedIssueClose,
    /// The Hub abandoned the Work after a week with no check-in, hold or pull request.
    HubLapsed,
    Unknown,
}

/// A stored outcome with who stated it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OutcomeFact {
    pub(super) outcome: TerminalOutcome,
    pub(super) provenance: OutcomeProvenance,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OutcomeV1 {
    pub value: OutcomeValue,
    pub provenance: OutcomeProvenance,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReservationStatus {
    /// The reservation blocks overlapping Work: its lease is live or not known.
    Held,
    /// The lease expired. The reservation blocks nobody and the next admission over its scope
    /// clears it; its lead resumes it through fresh admission.
    Lapsed,
    None,
}

/// The holder is the lead agent and session only. No token identifier is ever exposed.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReservationV1 {
    pub status: ReservationStatus,
    pub basis: Option<ReservationBasis>,
    pub scope: Vec<String>,
    pub holder_agent: Option<String>,
    pub holder_session: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReportV1 {
    pub at: i64,
    pub kind: CheckpointKind,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ActivityStatus {
    Unknown,
    /// The lead session renewed the reservation's lease and it has not expired.
    Live,
    /// The lease expired: the reservation blocks nobody and the next admission over it clears it.
    Lapsed,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ActivityV1 {
    pub status: ActivityStatus,
    pub reason: String,
    /// The lead session's last renewal of the lease, None while no lease is known.
    pub lease_renewed_at: Option<i64>,
    /// When the lease lapses without another renewal, None while no lease is known.
    pub lease_expires_at: Option<i64>,
    /// When the Hub last extended the lease by one lease after a restart or a forward clock jump,
    /// which is not activity of the lead session. None when the lease was set since.
    #[serde(default)]
    pub lease_grace_at: Option<i64>,
    /// What renews the lease; anything but `tool_calls` lists `activity_coverage` as unknown.
    pub coverage: RenewalCoverage,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MergeStatus {
    Observed,
    None,
    Unknown,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MergeV1 {
    pub hidden_by_merged_pr: bool,
    pub status: MergeStatus,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Recipient {
    Lead,
    Owner,
    Admin,
    None,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ActionableV1 {
    pub recipient: Recipient,
    pub reason: String,
}

/// A transition the state allows. Whether this caller may request it is decided on request.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RemedyV1 {
    pub transition: WorkTransitionKind,
    pub requires_authorization: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CompletenessV1 {
    pub complete: bool,
    pub unknown: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkOperationalV1 {
    pub schema_version: u16,
    pub work_id: String,
    pub state: WorkState,
    pub generation: i64,
    pub updated_seq: i64,
    pub outcome: OutcomeV1,
    pub reservation: ReservationV1,
    pub report: Option<ReportV1>,
    /// The existing request-time claim projection.
    pub freshness: ClaimStatus,
    pub activity: ActivityV1,
    pub merge: MergeV1,
    pub actionable: ActionableV1,
    pub remedies: Vec<RemedyV1>,
    pub completeness: CompletenessV1,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OperationalOverviewV1 {
    pub schema_version: u16,
    pub work: Vec<WorkOperationalV1>,
    /// False when more reservation-holding Work exists than `work` lists.
    pub complete: bool,
}

/// Non-terminal states of a Work item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UnfinishedState {
    Active,
    Blocked,
    Paused,
    Handover,
}

impl UnfinishedState {
    #[cfg(test)]
    pub(super) const ALL: [Self; 4] = [Self::Active, Self::Blocked, Self::Paused, Self::Handover];

    pub(super) fn work_state(self) -> WorkState {
        match self {
            Self::Active => WorkState::Active,
            Self::Blocked => WorkState::Blocked,
            Self::Paused => WorkState::Paused,
            Self::Handover => WorkState::Handover,
        }
    }

    pub(super) fn from_work_state(state: WorkState) -> Option<Self> {
        match state {
            WorkState::Active => Some(Self::Active),
            WorkState::Blocked => Some(Self::Blocked),
            WorkState::Paused => Some(Self::Paused),
            WorkState::Handover => Some(Self::Handover),
            WorkState::Finished => None,
        }
    }
}

/// A reservation held by unfinished Work and its optional lease timestamps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct HeldReservation {
    pub(super) basis: ReservationBasis,
    pub(super) lease: Option<Lease>,
}

/// Internal lifecycle state of a Work item: unfinished Work carries its non-terminal state and
/// reservation representation `R` (never an outcome); finished Work carries an optional outcome
/// `O` (never a reservation or lease).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WorkLifecycleState<R = Option<ReservationBasis>, O = TerminalOutcome> {
    Unfinished {
        state: UnfinishedState,
        reservation: R,
    },
    Finished {
        outcome: Option<O>,
    },
}

impl<R, O> WorkLifecycleState<R, O> {
    pub(super) fn work_state(&self) -> WorkState {
        match self {
            Self::Unfinished { state, .. } => state.work_state(),
            Self::Finished { .. } => WorkState::Finished,
        }
    }
}

/// Lifecycle shape without outcome or reservation payloads, used by transition decisions and
/// remedies so finished Work can never be paired with a held reservation.
pub(super) type LifecycleShape = WorkLifecycleState<bool, ()>;

impl LifecycleShape {
    pub(super) fn from_state_and_held(state: WorkState, held: bool) -> Self {
        match UnfinishedState::from_work_state(state) {
            Some(state) => Self::Unfinished {
                state,
                reservation: held,
            },
            None => Self::Finished { outcome: None },
        }
    }
}

impl<T, O> WorkLifecycleState<Option<T>, O> {
    pub(super) fn shape(&self) -> LifecycleShape {
        match self {
            Self::Unfinished { state, reservation } => WorkLifecycleState::Unfinished {
                state: *state,
                reservation: reservation.is_some(),
            },
            Self::Finished { .. } => WorkLifecycleState::Finished { outcome: None },
        }
    }
}

impl WorkLifecycleState<Option<ReservationBasis>, TerminalOutcome> {
    /// Normalizes separate state, outcome and reservation basis columns at a storage boundary.
    pub(super) fn from_columns(
        state: WorkState,
        outcome_column: Option<&str>,
        basis_column: Option<&str>,
    ) -> Self {
        match UnfinishedState::from_work_state(state) {
            Some(state) => Self::Unfinished {
                state,
                reservation: basis_column.and_then(ReservationBasis::from_column),
            },
            None => Self::Finished {
                outcome: outcome_column.and_then(TerminalOutcome::from_column),
            },
        }
    }

    pub(super) fn reservation_basis(&self) -> Option<ReservationBasis> {
        match *self {
            Self::Unfinished { reservation, .. } => reservation,
            Self::Finished { .. } => None,
        }
    }

    pub(super) fn terminal_outcome(&self) -> Option<TerminalOutcome> {
        match *self {
            Self::Unfinished { .. } => None,
            Self::Finished { outcome } => outcome,
        }
    }
}

impl WorkLifecycleState<(), TerminalOutcome> {
    /// Normalizes separate state and terminal outcome column at a storage boundary.
    pub(super) fn from_outcome_column(state: WorkState, outcome_column: Option<&str>) -> Self {
        match UnfinishedState::from_work_state(state) {
            Some(state) => Self::Unfinished {
                state,
                reservation: (),
            },
            None => Self::Finished {
                outcome: outcome_column.and_then(TerminalOutcome::from_column),
            },
        }
    }
}

impl WorkLifecycleState<Option<HeldReservation>, OutcomeFact> {
    /// Normalizes separate state, outcome, basis and lease inputs at a test boundary.
    /// Finished Work drops any stray basis or lease; unfinished Work drops any stray outcome;
    /// an unheld unfinished Work drops any stray lease.
    #[cfg(test)]
    pub(super) fn from_operational_parts(
        state: WorkState,
        outcome: Option<OutcomeFact>,
        basis: Option<ReservationBasis>,
        lease: Option<Lease>,
    ) -> Self {
        match UnfinishedState::from_work_state(state) {
            Some(state) => Self::Unfinished {
                state,
                reservation: basis.map(|basis| HeldReservation { basis, lease }),
            },
            None => Self::Finished { outcome },
        }
    }

    /// Normalizes raw database columns for one operational row, invoking `provenance` only when
    /// the Work is finished and has a recognized terminal outcome column.
    pub(super) fn try_from_operational_columns<E>(
        state: WorkState,
        outcome_column: Option<&str>,
        basis_column: Option<&str>,
        lease: Option<Lease>,
        provenance: impl FnOnce() -> std::result::Result<OutcomeProvenance, E>,
    ) -> std::result::Result<Self, E> {
        match UnfinishedState::from_work_state(state) {
            Some(state) => Ok(Self::Unfinished {
                state,
                reservation: basis_column
                    .and_then(ReservationBasis::from_column)
                    .map(|basis| HeldReservation { basis, lease }),
            }),
            None => {
                let outcome = match outcome_column.and_then(TerminalOutcome::from_column) {
                    Some(outcome) => Some(OutcomeFact {
                        outcome,
                        provenance: provenance()?,
                    }),
                    None => None,
                };
                Ok(Self::Finished { outcome })
            }
        }
    }
}

/// Facts the caller read for one Work item.
pub(super) struct OperationalFacts<'a> {
    pub(super) item: &'a WorkItem,
    pub(super) lifecycle: WorkLifecycleState<Option<HeldReservation>, OutcomeFact>,
    pub(super) hidden_by_merged_pr: bool,
    pub(super) merge: MergeStatus,
    pub(super) coverage: RenewalCoverage,
    /// The request time that decides whether the lease is live, like `freshness`.
    pub(super) now: i64,
}

const ACTIVITY_UNKNOWN_REASON: &str = "Activity is not observed; the Work holds no lease.";
const ACTIVITY_LIVE_REASON: &str =
    "The lead session renewed the lease; it lapses at lease_expires_at unless renewed again.";
const ACTIVITY_LAPSED_REASON: &str = "The lead session did not renew the lease in time. The reservation blocks nobody and the next admission over its scope clears it; the lead resumes with agentscm_start, the work_id and the current takeover_generation.";
const ACTIVITY_GRACE_REASON: &str = "The Hub, not the lead session, last extended the lease: it gave one lease of grace at lease_grace_at after a restart or a clock gap. The lead session last renewed it at lease_renewed_at; it lapses at lease_expires_at unless the lead renews it.";
const ACTIVITY_LAPSED_AFTER_GRACE: &str = "Its last extension was the Hub's restart grace at lease_grace_at, not activity of the lead session.";

pub(super) fn work_operational(facts: &OperationalFacts<'_>) -> WorkOperationalV1 {
    let item = facts.item;
    let state = facts.lifecycle.work_state();
    debug_assert_eq!(item.state, state);
    let (outcome, basis, lease) = match facts.lifecycle {
        WorkLifecycleState::Finished { outcome } => (
            match outcome {
                Some(fact) => OutcomeV1 {
                    value: match fact.outcome {
                        TerminalOutcome::Completed => OutcomeValue::Completed,
                        TerminalOutcome::Abandoned => OutcomeValue::Abandoned,
                        TerminalOutcome::Superseded => OutcomeValue::Superseded,
                    },
                    provenance: fact.provenance,
                },
                None => OutcomeV1 {
                    value: OutcomeValue::Unstated,
                    provenance: OutcomeProvenance::Unknown,
                },
            },
            None,
            None,
        ),
        WorkLifecycleState::Unfinished { reservation, .. } => (
            OutcomeV1 {
                value: OutcomeValue::None,
                provenance: OutcomeProvenance::Unknown,
            },
            reservation.map(|held| held.basis),
            reservation.and_then(|held| held.lease),
        ),
    };
    let held = basis.is_some();
    let lapsed = lease.is_some_and(|lease| lease.expires_at <= facts.now);
    let reservation = ReservationV1 {
        status: if !held {
            ReservationStatus::None
        } else if lapsed {
            ReservationStatus::Lapsed
        } else {
            ReservationStatus::Held
        },
        basis,
        scope: if held { item.scope.clone() } else { Vec::new() },
        holder_agent: held.then(|| item.lead_agent.clone()),
        holder_session: held.then(|| item.lead_session.clone()),
    };
    let status = reservation.status;
    let activity = match lease {
        Some(lease) => ActivityV1 {
            status: if lapsed {
                ActivityStatus::Lapsed
            } else {
                ActivityStatus::Live
            },
            reason: [
                match (lapsed, lease.grace_at) {
                    (false, None) => ACTIVITY_LIVE_REASON,
                    (false, Some(_)) => ACTIVITY_GRACE_REASON,
                    (true, _) => ACTIVITY_LAPSED_REASON,
                },
                if lapsed && lease.grace_at.is_some() {
                    ACTIVITY_LAPSED_AFTER_GRACE
                } else {
                    ""
                },
                facts.coverage.hint(),
            ]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
            lease_renewed_at: Some(lease.renewed_at),
            lease_expires_at: Some(lease.expires_at),
            lease_grace_at: lease.grace_at,
            coverage: facts.coverage,
        },
        None => ActivityV1 {
            status: ActivityStatus::Unknown,
            reason: ACTIVITY_UNKNOWN_REASON.to_owned(),
            lease_renewed_at: None,
            lease_expires_at: None,
            lease_grace_at: None,
            coverage: facts.coverage,
        },
    };
    let mut unknown = BTreeSet::new();
    if activity.status == ActivityStatus::Unknown {
        unknown.insert("activity".to_owned());
    } else if activity.coverage != RenewalCoverage::ToolCalls {
        unknown.insert("activity_coverage".to_owned());
    }
    if facts.merge == MergeStatus::Unknown {
        unknown.insert("merge".to_owned());
    }
    if outcome.value == OutcomeValue::Unstated {
        unknown.insert("outcome".to_owned());
    } else if matches!(facts.lifecycle, WorkLifecycleState::Finished { .. })
        && outcome.provenance == OutcomeProvenance::Unknown
    {
        // The outcome is stored but the event that stated it is gone, so nobody can say who did.
        unknown.insert("outcome_provenance".to_owned());
    }
    if item.claim_status == ClaimStatus::Unknown {
        unknown.insert("freshness".to_owned());
    }
    let unknown: Vec<String> = unknown.into_iter().collect();
    WorkOperationalV1 {
        schema_version: OPERATIONAL_SCHEMA_VERSION,
        work_id: item.id.clone(),
        state,
        generation: item.generation,
        updated_seq: item.updated_seq,
        outcome,
        reservation,
        report: item.current.as_ref().map(|checkpoint| ReportV1 {
            at: checkpoint.at,
            kind: checkpoint.kind,
        }),
        freshness: item.claim_status,
        activity,
        merge: MergeV1 {
            hidden_by_merged_pr: facts.hidden_by_merged_pr,
            status: facts.merge,
        },
        actionable: actionable(facts.lifecycle, status, facts.hidden_by_merged_pr),
        remedies: remedies_for(facts.lifecycle.shape())
            .into_iter()
            .map(|transition| RemedyV1 {
                transition,
                requires_authorization: true,
            })
            .collect(),
        completeness: CompletenessV1 {
            complete: unknown.is_empty(),
            unknown,
        },
    }
}

/// Who should look at the Work, from stored facts and the lease. Claim currency is request-time
/// and is reported as `freshness`; mixing it in here would make this field change with the clock.
/// A lapsed lease blocks nobody, so it names nobody, as a release does.
fn actionable(
    lifecycle: WorkLifecycleState<Option<HeldReservation>, OutcomeFact>,
    reservation: ReservationStatus,
    hidden_by_merged_pr: bool,
) -> ActionableV1 {
    let (recipient, reason) = match lifecycle {
        WorkLifecycleState::Finished { .. } => (Recipient::None, "Work is finished."),
        WorkLifecycleState::Unfinished {
            reservation: None, ..
        } => (
            Recipient::None,
            "No reservation is held, so this Work blocks nobody.",
        ),
        WorkLifecycleState::Unfinished {
            reservation: Some(_),
            ..
        } if reservation == ReservationStatus::Lapsed => (
            Recipient::None,
            "The hold lapsed, so this Work blocks nobody; it stays unfinished until someone resumes, releases or ends it.",
        ),
        WorkLifecycleState::Unfinished {
            reservation: Some(_),
            ..
        } if hidden_by_merged_pr => (
            Recipient::Owner,
            "A merged pull request was observed; the owner decides whether to release or finish.",
        ),
        WorkLifecycleState::Unfinished {
            state: UnfinishedState::Paused | UnfinishedState::Handover,
            reservation: Some(_),
        } => (
            Recipient::Owner,
            "The lead paused or handed over the Work but its reservation is still held; the owner decides whether to retain, release or finish it.",
        ),
        WorkLifecycleState::Unfinished {
            state: UnfinishedState::Active | UnfinishedState::Blocked,
            reservation: Some(_),
        } => (
            Recipient::Lead,
            "The lead holds the reservation; freshness says whether its claim is current.",
        ),
    };
    ActionableV1 {
        recipient,
        reason: reason.to_owned(),
    }
}

/// Orders by Work id and bounds the list. `more` says the caller already dropped some Work.
pub(super) fn operational_overview(
    mut work: Vec<WorkOperationalV1>,
    more: bool,
) -> OperationalOverviewV1 {
    work.sort_by(|left, right| left.work_id.cmp(&right.work_id));
    let truncated = work.len() > MAX_OPERATIONAL_WORK;
    work.truncate(MAX_OPERATIONAL_WORK);
    OperationalOverviewV1 {
        schema_version: OPERATIONAL_SCHEMA_VERSION,
        work,
        complete: !more && !truncated,
    }
}

/// One Work row as a store read it: the snapshot and the facts kept beside it.
#[derive(Clone)]
pub struct OperationalRow {
    pub(super) item: WorkItem,
    pub(super) lifecycle: WorkLifecycleState<Option<HeldReservation>, OutcomeFact>,
    /// Computed by the stores' shared settled rule, never by this module.
    pub(super) hidden_by_merged_pr: bool,
    pub(super) coverage: RenewalCoverage,
}

/// What a merge observation says about one Work item.
///
/// A hidden item has an observed merge. Otherwise `none` needs two things: the settled rule
/// applies to the item (it has a branch, is not blocked or finished, and carries no blocker), and
/// the forge pull-request source was read for a window that reaches back to the item's creation.
/// Anything else is unknown, so a merge the rule would not hide is never reported as absent.
pub(super) fn merge_status(
    item: &WorkItem,
    hidden_by_merged_pr: bool,
    forge_window_from: Option<i64>,
) -> MergeStatus {
    if hidden_by_merged_pr {
        return MergeStatus::Observed;
    }
    let judged = item.branch.is_some()
        && item.blocker.is_none()
        && !matches!(item.state, WorkState::Finished | WorkState::Blocked);
    if judged && forge_window_from.is_some_and(|from| from <= item.created_at) {
        MergeStatus::None
    } else {
        MergeStatus::Unknown
    }
}

/// Builds the overview from rows ordered or not, as `viewer` may see their holders. `more` says
/// the reader found more rows than it returned. `forge_window_from` is the start of the last
/// complete forge pull-request read, if any.
pub(super) fn operational_page(
    rows: Vec<OperationalRow>,
    forge_window_from: Option<i64>,
    more: bool,
    now: i64,
    viewer: super::viewer::Viewer<'_>,
) -> OperationalOverviewV1 {
    let work = rows
        .into_iter()
        .map(|mut row| {
            viewer.work(&mut row.item);
            work_operational(&OperationalFacts {
                item: &row.item,
                lifecycle: row.lifecycle,
                hidden_by_merged_pr: row.hidden_by_merged_pr,
                merge: merge_status(&row.item, row.hidden_by_merged_pr, forge_window_from),
                coverage: row.coverage,
                now,
            })
        })
        .collect();
    operational_overview(work, more)
}

/// Room kept for the JSON around the projection.
const OPERATIONAL_ENVELOPE_BYTES: usize = 1024;

/// The projection with trailing entries shed until the `work` array fits `budget` bytes.
fn fit_operational(operational: &OperationalOverviewV1, budget: usize) -> OperationalOverviewV1 {
    let mut fitted = operational.clone();
    match super::work::fit_json_budget(&mut fitted.work, budget) {
        Ok(false) => {}
        Ok(true) => fitted.complete = false,
        Err(_) => {
            fitted.work.clear();
            fitted.complete = false;
        }
    }
    fitted
}

/// An overview value (a serialized `WorkOverview`, perhaps with `stages`) with the operational
/// projection beside it, as the HTTP and MCP surfaces emit it when asked. The projection stays out of `WorkOverview`
/// itself, which older clients decode strictly. It gets what the overview left of `MAX_BRIEFING_BYTES`; entries that do not
/// fit are shed and `complete` turns false, so the response never grows past the briefing bound.
pub(super) fn attach_operational(
    mut value: serde_json::Value,
    operational: &OperationalOverviewV1,
) -> serde_json::Value {
    let used = value.to_string().len();
    let budget = super::work::MAX_BRIEFING_BYTES
        .saturating_sub(used)
        .saturating_sub(OPERATIONAL_ENVELOPE_BYTES);
    let fitted = fit_operational(operational, budget);
    if let (Some(object), Ok(operational)) = (value.as_object_mut(), serde_json::to_value(&fitted))
    {
        object.insert("operational".to_owned(), operational);
    }
    value
}

#[cfg(test)]
#[path = "work_lifecycle_test.rs"]
mod matrix_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::work::{Checkpoint, WorkSource};

    #[test]
    fn inconsistent_actor_and_via_is_refused() {
        let active_held = WorkLifecycleState::Unfinished {
            state: UnfinishedState::Active,
            reservation: true,
        };
        for kind in WorkTransitionKind::ALL {
            assert_eq!(
                decide_transition(kind, WorkActorKind::Lead, ActorVia::Person, active_held),
                Err(Refusal::NotAuthorized)
            );
            assert_eq!(
                decide_transition(kind, WorkActorKind::Admin, ActorVia::Agent, active_held),
                Err(Refusal::NotAuthorized)
            );
        }
    }

    #[test]
    fn policy_may_only_release_complete_or_abandon() {
        let paused_held = WorkLifecycleState::Unfinished {
            state: UnfinishedState::Paused,
            reservation: true,
        };
        for kind in WorkTransitionKind::ALL {
            let want = if matches!(
                kind,
                WorkTransitionKind::Release
                    | WorkTransitionKind::Complete
                    | WorkTransitionKind::Abandon
            ) {
                Ok(())
            } else {
                Err(Refusal::NotAuthorized)
            };
            assert_eq!(
                decide_transition(kind, WorkActorKind::Owner, ActorVia::Policy, paused_held),
                want,
                "{kind:?}"
            );
            for actor in [WorkActorKind::Lead, WorkActorKind::Admin] {
                assert_eq!(
                    decide_transition(kind, actor, ActorVia::Policy, paused_held),
                    Err(Refusal::NotAuthorized)
                );
            }
        }
    }

    #[test]
    fn admin_may_not_complete_or_retain() {
        for kind in [WorkTransitionKind::Complete, WorkTransitionKind::Retain] {
            for state in UnfinishedState::ALL {
                for held in [false, true] {
                    assert_eq!(
                        decide_transition(
                            kind,
                            WorkActorKind::Admin,
                            ActorVia::Person,
                            WorkLifecycleState::Unfinished {
                                state,
                                reservation: held,
                            }
                        ),
                        Err(Refusal::NotAuthorized)
                    );
                }
            }
            assert_eq!(
                decide_transition(
                    kind,
                    WorkActorKind::Admin,
                    ActorVia::Person,
                    WorkLifecycleState::Finished { outcome: None }
                ),
                Err(Refusal::NotAuthorized)
            );
        }
    }

    #[test]
    fn a_person_cannot_reopen() {
        for actor in [WorkActorKind::Owner, WorkActorKind::Admin] {
            assert_eq!(
                decide_transition(
                    WorkTransitionKind::Reopen,
                    actor,
                    ActorVia::Person,
                    WorkLifecycleState::Finished { outcome: None }
                ),
                Err(Refusal::NotAuthorized)
            );
        }
    }

    #[test]
    fn finished_work_only_has_reopen_as_a_remedy() {
        assert_eq!(
            remedies_for(WorkLifecycleState::Finished { outcome: None }),
            vec![WorkTransitionKind::Reopen]
        );
    }

    #[test]
    fn remedies_are_sorted_and_depend_on_the_reservation() {
        let names = |state, reservation| {
            remedies_for(WorkLifecycleState::Unfinished { state, reservation })
                .into_iter()
                .map(WorkTransitionKind::as_str)
                .collect::<Vec<_>>()
        };
        for state in UnfinishedState::ALL {
            assert_eq!(
                names(state, true),
                ["abandon", "complete", "release", "retain", "supersede"]
            );
            assert_eq!(names(state, false), ["abandon", "complete", "supersede"]);
        }
    }

    #[test]
    fn wire_names_are_stable() {
        let json = |value: &dyn erased::Json| value.json();
        assert_eq!(json(&ReservationBasis::LegacyImplicit), "\"implicit\"");
        assert_eq!(json(&ReservationBasis::Admitted), "\"admitted\"");
        assert_eq!(json(&ReservationBasis::Retained), "\"retained\"");
        assert_eq!(json(&TerminalOutcome::Superseded), "\"superseded\"");
        assert_eq!(json(&WorkTransitionKind::Supersede), "\"supersede\"");
        assert_eq!(
            json(&WorkTransitionKind::PruneParticipants),
            "\"prune_participants\""
        );
        assert_eq!(json(&WorkTransitionKind::ReleasePaths), "\"release_paths\"");
        assert_eq!(json(&WorkActorKind::Admin), "\"admin\"");
        assert_eq!(json(&OutcomeProvenance::AgentReport), "\"agent_report\"");
        assert_eq!(
            json(&OutcomeProvenance::HubObservedMerge),
            "\"hub_observed_merge\""
        );
        assert_eq!(
            json(&OutcomeProvenance::HubObservedIssueClose),
            "\"hub_observed_issue_close\""
        );
        assert_eq!(json(&OutcomeProvenance::HubLapsed), "\"hub_lapsed\"");
        assert_eq!(json(&OutcomeValue::Unstated), "\"unstated\"");
        assert!(serde_json::from_str::<ReservationBasis>("\"legacy_implicit\"").is_err());
        assert!(serde_json::from_str::<TerminalOutcome>("\"finished\"").is_err());
    }

    mod erased {
        pub(super) trait Json {
            fn json(&self) -> String;
        }
        impl<T: serde::Serialize> Json for T {
            fn json(&self) -> String {
                serde_json::to_string(self).unwrap()
            }
        }
    }

    fn item(state: WorkState) -> WorkItem {
        WorkItem {
            initial_issue_choice: Default::default(),
            issue_link: None,
            id: "work-1".to_owned(),
            repository: "example/repo".to_owned(),
            owner: "user-1".to_owned(),
            owner_login: "owner".to_owned(),
            source: WorkSource::Native {
                request_key: "key".to_owned(),
            },
            title: "Synthetic".to_owned(),
            description: None,
            state,
            claim_status: ClaimStatus::Active,
            last_checkin_at: 10,
            reported_at: None,
            generation: 3,
            lead_token: "secret-token-id".to_owned(),
            lead_agent: "agent-a".to_owned(),
            lead_session: "session-a".to_owned(),
            participants: Vec::new(),
            scope: vec!["src/a".to_owned()],
            branch: None,
            branches: Vec::new(),
            checkout_id: None,
            worktree: None,
            next_action: None,
            current: Some(Checkpoint {
                kind: CheckpointKind::Progress,
                summary: "s".to_owned(),
                next_action: None,
                source_refs: Vec::new(),
                at: 9,
                token: "secret-token-id".to_owned(),
                agent: "agent-a".to_owned(),
                session: "session-a".to_owned(),
                generation: 3,
            }),
            blocker: None,
            depends_on: Vec::new(),
            related_work: Vec::new(),
            created_at: 1,
            updated_at: 10,
            created_seq: 1,
            updated_seq: 7,
            finished_paths: Vec::new(),
        }
    }

    fn facts(item: &WorkItem, basis: Option<ReservationBasis>) -> OperationalFacts<'_> {
        facts_with_lease(item, basis, None)
    }

    fn facts_with_lease(
        item: &WorkItem,
        basis: Option<ReservationBasis>,
        lease: Option<Lease>,
    ) -> OperationalFacts<'_> {
        OperationalFacts {
            item,
            lifecycle: WorkLifecycleState::from_operational_parts(item.state, None, basis, lease),
            hidden_by_merged_pr: false,
            merge: MergeStatus::None,
            coverage: RenewalCoverage::ToolCalls,
            now: 100,
        }
    }

    #[test]
    fn a_held_lease_is_live_until_it_expires_then_lapsed() {
        let item = item(WorkState::Active);
        let lease = Lease {
            renewed_at: 40,
            expires_at: 100 + 1,
            grace_at: None,
        };
        let mut input = facts_with_lease(&item, Some(ReservationBasis::Admitted), Some(lease));
        let live = work_operational(&input);
        assert_eq!(live.activity.status, ActivityStatus::Live);
        assert_eq!(live.activity.lease_expires_at, Some(101));
        assert!(!live.completeness.unknown.contains(&"activity".to_owned()));
        assert_eq!(live.reservation.status, ReservationStatus::Held);
        assert_eq!(live.actionable.recipient, Recipient::Lead);
        input.now = 101;
        let lapsed = work_operational(&input);
        assert_eq!(lapsed.activity.status, ActivityStatus::Lapsed);
        assert_eq!(lapsed.activity.lease_renewed_at, Some(40));
        // A lapsed hold blocks nobody, so it is not reported as held and names nobody.
        assert_eq!(lapsed.reservation.status, ReservationStatus::Lapsed);
        assert_eq!(lapsed.reservation.scope, item.scope);
        assert_eq!(lapsed.actionable.recipient, Recipient::None);
        assert!(lapsed.actionable.reason.contains("lapsed"));
        // Release still clears its basis.
        assert!(
            lapsed
                .remedies
                .iter()
                .any(|r| r.transition == WorkTransitionKind::Release)
        );
        // A lease without a reservation is dropped at the boundary and never reported.
        let unheld = facts_with_lease(&item, None, Some(lease));
        assert_eq!(
            work_operational(&unheld).activity.status,
            ActivityStatus::Unknown
        );
        assert_eq!(lease_seconds("retained"), RETAIN_CAP_SECONDS);
        assert_eq!(lease_seconds("legacy_implicit"), LEASE_SECONDS);
    }

    #[test]
    fn restart_grace_is_never_reported_as_a_renewal() {
        for state in [WorkState::Paused, WorkState::Active] {
            let item = item(state);
            let mut input = facts_with_lease(
                &item,
                Some(ReservationBasis::Admitted),
                Some(Lease {
                    renewed_at: 10,
                    expires_at: 100 + LEASE_SECONDS,
                    grace_at: Some(100),
                }),
            );
            let graced = work_operational(&input);
            assert_eq!(graced.activity.status, ActivityStatus::Live);
            assert_eq!(graced.activity.lease_grace_at, Some(100));
            assert_eq!(graced.activity.lease_renewed_at, Some(10));
            assert!(
                graced
                    .activity
                    .reason
                    .starts_with("The Hub, not the lead session"),
                "{}",
                graced.activity.reason
            );
            assert!(!graced.activity.reason.contains("The lead session renewed"));
            input.now = 100 + LEASE_SECONDS;
            let lapsed = work_operational(&input);
            assert_eq!(lapsed.reservation.status, ReservationStatus::Lapsed);
            assert!(lapsed.activity.reason.contains("restart grace"));
            assert_eq!(
                serde_json::to_value(&lapsed).unwrap()["reservation"]["status"],
                "lapsed"
            );
        }
    }

    #[test]
    fn the_reclaimed_hold_notice_masks_a_stored_host_label() {
        let mut held = item(WorkState::Active);
        held.lead_agent = "client-synthetic-host-abcdef12".into();
        let notice = reclaimed_hold(&held, 3600).notice;
        assert!(notice.contains("Its lead agent Agent abcd may"), "{notice}");
        assert!(!notice.contains("synthetic-host"), "{notice}");
    }

    #[test]
    fn the_lapse_refusal_says_when_who_and_how_to_resume() {
        // A shell call kept this hold for an hour, so the text gives that, not the idle lease.
        let data = serde_json::json!({"renewed_at": 0, "expires_at": 3600, "branch": "feature/a"});
        let text = lapsed_refusal_text("wrk_a", 2, &data, "wrk_b", Some("agent-b"));
        assert!(text.starts_with(LEASE_LAPSED));
        for part in [
            "lapsed at Unix 3600, 60 minutes after this session last renewed it",
            "wrk_b (led by agent agent-b when this was refused) took the scope then",
            "Branch feature/a may hold unpushed work",
            "agentscm_start work_id wrk_a takeover_generation 2",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
    }

    #[test]
    fn coverage_follows_what_the_hub_saw_and_is_listed_unless_every_call_renews() {
        assert_eq!(
            RenewalCoverage::of(Some(r#"["hook:claude","mcp"]"#), true),
            RenewalCoverage::ToolCalls
        );
        assert_eq!(
            RenewalCoverage::of(Some(r#"["hook:cursor","mcp"]"#), true),
            RenewalCoverage::ToolEnds
        );
        assert_eq!(
            RenewalCoverage::of(Some(r#"["hook:codex"]"#), false),
            RenewalCoverage::Edits
        );
        assert_eq!(
            RenewalCoverage::of(Some(r#"["mcp"]"#), false),
            RenewalCoverage::McpOnly
        );
        assert_eq!(RenewalCoverage::of(None, false), RenewalCoverage::Unknown);
        let item = item(WorkState::Active);
        let mut input = facts_with_lease(
            &item,
            Some(ReservationBasis::Admitted),
            Some(Lease {
                renewed_at: 90,
                expires_at: 200,
                grace_at: None,
            }),
        );
        input.coverage = RenewalCoverage::McpOnly;
        let view = work_operational(&input);
        assert_eq!(view.activity.coverage, RenewalCoverage::McpOnly);
        assert!(view.activity.reason.contains("only on named MCP calls"));
        assert!(
            view.completeness
                .unknown
                .contains(&"activity_coverage".to_owned())
        );
        input.coverage = RenewalCoverage::ToolCalls;
        assert!(
            !work_operational(&input)
                .completeness
                .unknown
                .contains(&"activity_coverage".to_owned())
        );
    }

    #[test]
    fn projection_never_exposes_a_token() {
        let item = item(WorkState::Active);
        let view = work_operational(&facts(&item, Some(ReservationBasis::Admitted)));
        let json = serde_json::to_string(&view).unwrap();
        assert!(!json.contains("secret-token-id"));
        assert!(!json.contains("token"));
        assert_eq!(view.reservation.holder_agent.as_deref(), Some("agent-a"));
        assert_eq!(
            view.reservation.holder_session.as_deref(),
            Some("session-a")
        );
    }

    #[test]
    fn activity_is_always_unknown_and_listed() {
        for state in WorkState::ALL {
            let item = item(state);
            let view = work_operational(&facts(&item, Some(ReservationBasis::Retained)));
            assert_eq!(view.activity.status, ActivityStatus::Unknown);
            assert!(view.completeness.unknown.contains(&"activity".to_owned()));
            assert!(!view.completeness.complete);
        }
    }

    #[test]
    fn unfinished_work_without_a_reservation_holds_nothing() {
        let item = item(WorkState::Paused);
        let view = work_operational(&facts(&item, None));
        assert_eq!(view.reservation.status, ReservationStatus::None);
        assert!(view.reservation.scope.is_empty());
        assert_eq!(view.reservation.holder_agent, None);
        assert_eq!(view.outcome.value, OutcomeValue::None);
        assert_eq!(view.actionable.recipient, Recipient::None);
        assert!(
            view.remedies
                .iter()
                .all(|r| r.transition != WorkTransitionKind::Release)
        );
    }

    #[test]
    fn finished_work_drops_a_stray_basis_and_reports_reopen_only() {
        let item = item(WorkState::Finished);
        let mut input = facts(&item, Some(ReservationBasis::Admitted));
        input.lifecycle = WorkLifecycleState::from_operational_parts(
            item.state,
            Some(OutcomeFact {
                outcome: TerminalOutcome::Abandoned,
                provenance: OutcomeProvenance::Admin,
            }),
            Some(ReservationBasis::Admitted),
            None,
        );
        let view = work_operational(&input);
        assert_eq!(view.reservation.status, ReservationStatus::None);
        assert_eq!(view.reservation.basis, None);
        assert_eq!(view.outcome.value, OutcomeValue::Abandoned);
        assert_eq!(view.outcome.provenance, OutcomeProvenance::Admin);
        let transitions: Vec<_> = view.remedies.iter().map(|r| r.transition).collect();
        assert_eq!(transitions, [WorkTransitionKind::Reopen]);
        assert!(view.remedies.iter().all(|r| r.requires_authorization));
        assert!(!view.completeness.unknown.contains(&"outcome".to_owned()));
    }

    #[test]
    fn finished_without_an_outcome_is_unstated_and_unknown() {
        let item = item(WorkState::Finished);
        let view = work_operational(&facts(&item, None));
        assert_eq!(view.outcome.value, OutcomeValue::Unstated);
        assert_eq!(view.outcome.provenance, OutcomeProvenance::Unknown);
        assert_eq!(view.completeness.unknown, ["activity", "outcome"]);
    }

    #[test]
    fn merge_unknown_is_listed_and_a_merge_changes_nothing_else() {
        let item = item(WorkState::Paused);
        let mut input = facts(&item, Some(ReservationBasis::LegacyImplicit));
        input.hidden_by_merged_pr = true;
        input.merge = MergeStatus::Observed;
        let view = work_operational(&input);
        assert_eq!(view.state, WorkState::Paused);
        assert_eq!(view.reservation.status, ReservationStatus::Held);
        assert_eq!(view.outcome.value, OutcomeValue::None);
        assert_eq!(view.actionable.recipient, Recipient::Owner);
        input.merge = MergeStatus::Unknown;
        let view = work_operational(&input);
        assert_eq!(view.completeness.unknown, ["activity", "merge"]);
    }

    #[test]
    fn only_freshness_follows_the_claim_clock() {
        let mut item = item(WorkState::Active);
        let current = work_operational(&facts(&item, Some(ReservationBasis::Admitted)));
        item.claim_status = ClaimStatus::Stale;
        let mut stale = work_operational(&facts(&item, Some(ReservationBasis::Admitted)));
        assert_eq!(stale.freshness, ClaimStatus::Stale);
        stale.freshness = current.freshness;
        assert_eq!(stale, current);
    }

    #[test]
    fn projection_round_trips_and_decode_is_strict() {
        let item = item(WorkState::Active);
        let view = work_operational(&facts(&item, Some(ReservationBasis::Admitted)));
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(json["schema_version"], 2);
        assert_eq!(json["reservation"]["basis"], "admitted");
        assert_eq!(json["activity"]["status"], "unknown");
        let back: WorkOperationalV1 = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(back, view);

        let mut extra = json.clone();
        extra["surprise"] = true.into();
        assert!(serde_json::from_value::<WorkOperationalV1>(extra).is_err());
        let mut nested = json;
        nested["reservation"]["token"] = "x".into();
        assert!(serde_json::from_value::<WorkOperationalV1>(nested).is_err());
    }

    #[test]
    fn overview_is_ordered_bounded_and_flags_incompleteness() {
        let make = |id: &str| {
            let mut item = item(WorkState::Active);
            item.id = id.to_owned();
            work_operational(&facts(&item, Some(ReservationBasis::Admitted)))
        };
        let view = operational_overview(vec![make("b"), make("a"), make("c")], false);
        let ids: Vec<_> = view.work.iter().map(|w| w.work_id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"]);
        assert!(view.complete);
        assert!(!operational_overview(vec![make("a")], true).complete);

        let many: Vec<_> = (0..=MAX_OPERATIONAL_WORK)
            .map(|n| make(&format!("w{n:04}")))
            .collect();
        let view = operational_overview(many, false);
        assert_eq!(view.work.len(), MAX_OPERATIONAL_WORK);
        assert!(!view.complete);
        let json = serde_json::to_value(&view).unwrap();
        let mut extra = json;
        extra["extra"] = 1.into();
        assert!(serde_json::from_value::<OperationalOverviewV1>(extra).is_err());
    }

    #[test]
    fn actionable_follows_state_reservation_and_merge_only() {
        let recipient = |state, basis, hidden| {
            let item = item(state);
            let mut input = facts(&item, basis);
            input.hidden_by_merged_pr = hidden;
            work_operational(&input).actionable
        };
        let held = Some(ReservationBasis::Admitted);
        for state in WorkState::ALL {
            for hidden in [false, true] {
                let none = recipient(state, None, hidden);
                assert_eq!(none.recipient, Recipient::None, "{state:?} unheld");
                assert!(!none.reason.is_empty());
            }
        }
        assert_eq!(
            recipient(WorkState::Finished, held, true).recipient,
            Recipient::None
        );
        for state in [WorkState::Active, WorkState::Blocked] {
            assert_eq!(recipient(state, held, false).recipient, Recipient::Lead);
            assert_eq!(recipient(state, held, true).recipient, Recipient::Owner);
        }
        for state in [WorkState::Paused, WorkState::Handover] {
            assert_eq!(recipient(state, held, false).recipient, Recipient::Owner);
            assert_eq!(recipient(state, held, true).recipient, Recipient::Owner);
        }
    }

    #[test]
    fn unknown_freshness_and_provenance_are_listed() {
        let mut active = item(WorkState::Active);
        active.claim_status = ClaimStatus::Unknown;
        let view = work_operational(&facts(&active, Some(ReservationBasis::Admitted)));
        assert_eq!(view.completeness.unknown, ["activity", "freshness"]);

        let finished = item(WorkState::Finished);
        let mut input = facts(&finished, None);
        input.lifecycle = WorkLifecycleState::Finished {
            outcome: Some(OutcomeFact {
                outcome: TerminalOutcome::Completed,
                provenance: OutcomeProvenance::Unknown,
            }),
        };
        let view = work_operational(&input);
        assert_eq!(view.outcome.value, OutcomeValue::Completed);
        assert_eq!(
            view.completeness.unknown,
            ["activity", "outcome_provenance"]
        );
        input.lifecycle = WorkLifecycleState::Finished {
            outcome: Some(OutcomeFact {
                outcome: TerminalOutcome::Completed,
                provenance: OutcomeProvenance::AgentReport,
            }),
        };
        assert_eq!(work_operational(&input).completeness.unknown, ["activity"]);
    }

    #[test]
    fn the_operational_overview_sheds_entries_to_fit_a_budget() {
        let make = |n: usize| {
            let mut item = item(WorkState::Active);
            item.id = format!("w{n:04}");
            work_operational(&facts(&item, Some(ReservationBasis::Admitted)))
        };
        let all = operational_overview((0..10).map(make).collect(), false);
        assert!(fit_operational(&all, usize::MAX).complete);
        assert_eq!(fit_operational(&all, usize::MAX).work.len(), 10);
        let one = serde_json::to_string(&all.work[0]).unwrap().len();
        let fitted = fit_operational(&all, 2 * one + 3);
        assert_eq!(fitted.work.len(), 2);
        assert_eq!(fitted.work[0].work_id, "w0000");
        assert!(!fitted.complete);
        let none = fit_operational(&all, 0);
        assert!(none.work.is_empty() && !none.complete);
    }
}
