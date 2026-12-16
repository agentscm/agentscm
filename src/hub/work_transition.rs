//! Store-level Work transitions: the request, who is acting, and the rules both stores share.
//!
//! The matrix itself is [`super::work_lifecycle::decide_transition`]. This module turns a caller
//! into an actor, validates a request, applies the transition to a Work item and builds the
//! audit event, so the SQLite and PostgreSQL stores differ only in how they read and write rows.
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::intent::text;
use super::store::{Event, User};
use super::work::{
    AUTO_PAUSE_SUMMARY, CheckpointReceipt, ClaimStatus, WorkItem, WorkParticipant, WorkRole,
    WorkStartConflict, WorkState, WorkWho, validate_id,
};
pub use super::work_lifecycle::{
    ActorVia, OperationalOverviewV1, OutcomeProvenance, ReservationBasis, TerminalOutcome,
    WorkActorKind, WorkOperationalV1, WorkTransitionKind,
};
use super::work_lifecycle::{
    LifecycleShape, MAX_OTHER_OWNER_PARTICIPANTS, Refusal, UnfinishedState, WorkLifecycleState,
    decide_transition,
};
use super::{HubError, Result};

const MAX_REASON_BYTES: usize = 500;
const MAX_LABEL_BYTES: usize = 255;
pub(super) const MAX_PARTICIPANTS: usize = 100;
const MAX_RELATIONS: usize = 100;

/// Who asks for a transition. The caller establishes a person's identity and administrator flag;
/// the store derives lead, owner or admin from the current item inside its transaction.
#[derive(Clone, Copy, Debug)]
pub enum WorkTransitionActor<'a> {
    /// An agent token. Needs a named session in the request.
    Agent { token: &'a str },
    /// A signed-in person on one connected repository whose read role the caller has checked.
    /// No agent token is required or consulted.
    Person {
        user: &'a User,
        repository: &'a str,
        repository_id: i64,
        is_admin: bool,
    },
    /// The Hub acting on provider facts for the Work's owner, who is not asked: a repository's
    /// opted-in release, the completion of Work whose pull request merged, or abandoning quiet
    /// Work. It has the owner's standing, may only release, complete or abandon, and the event
    /// records no login.
    Policy {
        owner: &'a User,
        repository: &'a str,
        repository_id: i64,
    },
}

/// Whose view a lifecycle read is.
#[derive(Clone, Copy, Debug)]
pub enum WorkLifecycleReader<'a> {
    Token(&'a str),
    Person {
        owner: &'a User,
        repository: &'a str,
        repository_id: i64,
    },
}

impl WorkLifecycleReader<'_> {
    /// The reader's scope, resolving a token through `token` and rejecting disabled people.
    pub(super) fn who(&self, token: impl FnOnce(&str) -> Result<WorkWho>) -> Result<WorkWho> {
        match *self {
            Self::Token(id) => token(id),
            Self::Person {
                owner,
                repository,
                repository_id,
            } => {
                if owner.disabled {
                    return Err(HubError::Unauthorized);
                }
                Ok(person_who(owner, repository, repository_id))
            }
        }
    }
}

/// Which Work an operational read covers.
#[derive(Clone, Copy, Debug)]
pub enum OperationalSelect<'a> {
    /// One Work item; the page is empty when it is not in the reader's repository.
    One(&'a str),
    /// These Work items, whether or not they hold a reservation.
    Many(&'a [String]),
    /// Every Work item of the repository that holds a reservation, including Work hidden by a
    /// merged pull request.
    Holders,
}

/// The most Work ids one `Many` read accepts.
pub const MAX_OPERATIONAL_IDS: usize = 100;

impl OperationalSelect<'_> {
    /// The ids to read, validated, or None for the reservation holders.
    pub(super) fn ids(&self) -> Result<Option<Vec<String>>> {
        let ids: Vec<String> = match self {
            Self::One(id) => vec![(*id).to_owned()],
            Self::Many(ids) => ids.to_vec(),
            Self::Holders => return Ok(None),
        };
        if ids.len() > MAX_OPERATIONAL_IDS {
            return Err(invalid("more than 100 work ids"));
        }
        for id in &ids {
            validate_id("work", id, "wrk")?;
        }
        let mut ids = ids;
        ids.sort();
        ids.dedup();
        Ok(Some(ids))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkTransitionRequest {
    pub work_id: String,
    /// Stable caller-chosen idempotency key.
    pub operation_id: String,
    pub generation: i64,
    pub expected_updated_seq: i64,
    /// The acting agent session. Required for an agent actor, absent for a person.
    #[serde(default)]
    pub session: Option<String>,
    pub transition: WorkTransitionKind,
    pub reason: String,
    /// The Work that replaces this one; required for `supersede` and refused otherwise.
    #[serde(default)]
    pub superseded_by: Option<String>,
    /// The non-lead participants to remove; required for `prune_participants` and refused
    /// otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub participants: Vec<ParticipantRef>,
    /// The scope entries to release; required for `release_paths` and refused otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
}

/// One participant of a Work, named the way the Work lists it. A session may be its native id or
/// the digest a Work shows for another owner's session; both name the same participant.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ParticipantRef {
    pub token: String,
    pub session: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkTransitionResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder_intents: Option<super::work_intent::HolderIntents>,
    /// The current authorized projection, which can be newer than a replayed operation.
    pub item: WorkItem,
    /// Absent when a transition changed nothing.
    pub receipt: Option<CheckpointReceipt>,
    pub conflict: Option<WorkStartConflict>,
    /// Overlapping live Work found when reopening this Work (advisory).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlaps: Vec<super::work::WorkScopeOverlap>,
}

impl WorkTransitionRequest {
    pub(super) fn validate(&self) -> Result<()> {
        validate_id("work", &self.work_id, "wrk")?;
        text("operation_id", &self.operation_id, MAX_LABEL_BYTES)?;
        if self.generation < 1 {
            return Err(invalid("generation must be positive"));
        }
        if self.expected_updated_seq < 1 {
            return Err(invalid("expected_updated_seq must be positive"));
        }
        if let Some(session) = &self.session {
            text("session", session, MAX_LABEL_BYTES)?;
        }
        text("reason", &self.reason, MAX_REASON_BYTES)?;
        match (&self.transition, &self.superseded_by) {
            (WorkTransitionKind::Supersede, Some(by)) => {
                validate_id("superseded_by", by, "wrk")?;
                if by == &self.work_id {
                    return Err(invalid("work cannot supersede itself"));
                }
            }
            (WorkTransitionKind::Supersede, None) => {
                return Err(invalid("supersede requires superseded_by"));
            }
            (_, Some(_)) => {
                return Err(invalid("superseded_by is only valid for supersede"));
            }
            _ => {}
        }
        match (self.transition, self.paths.is_empty()) {
            (WorkTransitionKind::ReleasePaths, true) => {
                return Err(invalid("release_paths requires paths"));
            }
            (WorkTransitionKind::ReleasePaths, false) => {
                self.released_keys()?;
            }
            (_, false) => return Err(invalid("paths is only valid for release_paths")),
            _ => {}
        }
        match (self.transition, self.participants.is_empty()) {
            (WorkTransitionKind::PruneParticipants, true) => {
                return Err(invalid("prune_participants requires participants"));
            }
            (WorkTransitionKind::PruneParticipants, false) => {
                if self.participants.len() > MAX_PARTICIPANTS {
                    return Err(invalid("more than 100 participants"));
                }
                for participant in &self.participants {
                    text("token", &participant.token, MAX_LABEL_BYTES)?;
                    text("session", &participant.session, MAX_LABEL_BYTES)?;
                }
                let mut seen: Vec<_> = self
                    .participants
                    .iter()
                    .map(|p| (&p.token, &p.session))
                    .collect();
                seen.sort();
                seen.dedup();
                if seen.len() != self.participants.len() {
                    return Err(invalid("participants must not repeat"));
                }
            }
            (_, false) => {
                return Err(invalid("participants is only valid for prune_participants"));
            }
            _ => {}
        }
        Ok(())
    }

    /// The paths a `release_paths` names as sorted, deduplicated scope keys.
    pub(super) fn released_keys(&self) -> Result<Vec<String>> {
        super::work::normalized_scope(&self.paths)
    }

    /// The exact-retry identity: every request field and who asked, never the actor's role.
    pub(super) fn envelope(&self, via: ActorVia, user: &str) -> Result<String> {
        serde_json::to_string(&json!({
            "operation": "work_transition",
            "request": self,
            "actor": {"via": via, "user": user},
        }))
        .map_err(|error| HubError::Unavailable(format!("encode transition request: {error}")))
    }
}

/// Refuses a new participant from an owner other than the Work's own once such participants fill
/// `MAX_OTHER_OWNER_PARTICIPANTS`. Joins, takeovers and reopens all add participants; a session
/// that already takes part is not new.
pub(super) fn check_other_owner_share(
    item: &WorkItem,
    owner: &str,
    token: &str,
    session: &str,
) -> Result<()> {
    let known = item
        .participants
        .iter()
        .any(|participant| participant.token == token && participant.session == session);
    let others = item
        .participants
        .iter()
        .filter(|participant| participant.owner != item.owner)
        .count();
    if owner == item.owner || known || others < MAX_OTHER_OWNER_PARTICIPANTS {
        return Ok(());
    }
    Err(HubError::Invalid(format!(
        "work has the maximum of {MAX_OTHER_OWNER_PARTICIPANTS} participants from other owners"
    )))
}

fn invalid(message: &str) -> HubError {
    HubError::Invalid(message.to_owned())
}

/// The scope a person acts in. Reads need no token, so none is held.
pub(super) fn person_who(user: &User, repository: &str, repository_id: i64) -> WorkWho {
    WorkWho {
        token: String::new(),
        repository: repository.to_owned(),
        repository_id: Some(repository_id),
        agent: String::new(),
        read_only: false,
        owner: user.clone(),
    }
}

/// The identity of whoever acts, resolved against the current item.
pub(super) struct Acting {
    pub kind: WorkActorKind,
    pub via: ActorVia,
    pub user_id: String,
    pub login: String,
    /// The agent's token, name and session, absent for a person.
    pub agent: Option<(String, String, String)>,
}

/// Why a transition was refused, set where the refusal is decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransitionRefusal {
    NotAuthorized,
    WrongState,
    NoReservation,
    GenerationChanged,
    WorkChanged,
    OperationReused,
}

/// Derives the actor kind from the current item, or None when the caller has no standing.
/// A lead is checked first, so a lead that is also the owner acts as the lead.
pub(super) fn classify(
    item: &WorkItem,
    who: &WorkWho,
    actor: &WorkTransitionActor<'_>,
    session: Option<&str>,
) -> Result<Option<Acting>> {
    match actor {
        WorkTransitionActor::Agent { .. } => {
            if who.read_only {
                return Err(HubError::Unauthorized);
            }
            let session = session.ok_or_else(HubError::session_required)?;
            let kind = if item.lead_token == who.token && item.lead_session == session {
                WorkActorKind::Lead
            } else if who.owner.id == item.owner {
                WorkActorKind::Owner
            } else {
                return Ok(None);
            };
            Ok(Some(Acting {
                kind,
                via: ActorVia::Agent,
                user_id: who.owner.id.clone(),
                login: who.owner.login.clone(),
                agent: Some((who.token.clone(), who.agent.clone(), session.to_owned())),
            }))
        }
        WorkTransitionActor::Policy { owner, .. } => {
            if session.is_some() {
                return Err(invalid("a policy does not act through a session"));
            }
            if owner.id != item.owner {
                return Ok(None);
            }
            Ok(Some(Acting {
                kind: WorkActorKind::Owner,
                via: ActorVia::Policy,
                user_id: owner.id.clone(),
                login: String::new(),
                agent: None,
            }))
        }
        WorkTransitionActor::Person { user, is_admin, .. } => {
            if session.is_some() {
                return Err(invalid("a person does not act through a session"));
            }
            let kind = if user.id == item.owner {
                WorkActorKind::Owner
            } else if *is_admin {
                WorkActorKind::Admin
            } else {
                return Ok(None);
            };
            Ok(Some(Acting {
                kind,
                via: ActorVia::Person,
                user_id: user.id.clone(),
                login: user.login.clone(),
                agent: None,
            }))
        }
    }
}

/// Applies the matrix and the generation and sequence fences, in that order.
///
/// `only_joins_since` is true when `expected_updated_seq` is a recorded event of this Work and
/// every later event of it is a `work_joined`, so the sequence fence is met.
pub(super) fn check(
    item: &WorkItem,
    lifecycle: LifecycleShape,
    acting: &Acting,
    request: &WorkTransitionRequest,
    only_joins_since: bool,
) -> Result<()> {
    debug_assert_eq!(item.state, lifecycle.work_state());
    decide_transition(request.transition, acting.kind, acting.via, lifecycle).map_err(
        |refusal| {
            let (cause, message) = match refusal {
                Refusal::NotAuthorized => (
                    TransitionRefusal::NotAuthorized,
                    "this actor may not request this transition",
                ),
                Refusal::WrongState => (
                    TransitionRefusal::WrongState,
                    "the Work state does not allow this transition",
                ),
                Refusal::NoReservation => (
                    TransitionRefusal::NoReservation,
                    "the Work holds no reservation",
                ),
            };
            HubError::Transition(cause, message.to_owned())
        },
    )?;
    if item.generation != request.generation {
        return Err(HubError::Transition(
            TransitionRefusal::GenerationChanged,
            format!(
                "transition generation is fenced; current generation is {}",
                item.generation
            ),
        ));
    }
    if item.updated_seq != request.expected_updated_seq && !only_joins_since {
        return Err(HubError::Transition(
            TransitionRefusal::WorkChanged,
            format!(
                "transition receipt expired or work changed; current updated_seq is {}",
                item.updated_seq
            ),
        ));
    }
    Ok(())
}

/// What the item was before the transition, for the audit event.
pub(super) struct Prior {
    pub lifecycle: WorkLifecycleState,
    pub generation: i64,
    pub lead_token: String,
    pub lead_agent: String,
    pub lead_session: String,
}

impl Prior {
    /// Whether the item now has another lead session than before the transition.
    pub(super) fn lead_changed(&self, item: &WorkItem) -> bool {
        self.lead_token != item.lead_token || self.lead_session != item.lead_session
    }
}

/// The lifecycle columns after the transition.
pub(super) struct Columns {
    pub lifecycle: WorkLifecycleState,
    /// The participants a prune removed; empty for every other transition.
    pub removed: Vec<WorkParticipant>,
}

/// Changes the item in memory. `current` and `blocker` are never touched. Reopen makes the
/// caller the lead; the previous lead becomes a helper.
pub(super) fn apply(
    item: &mut WorkItem,
    request: &WorkTransitionRequest,
    acting: &Acting,
    prior: &Prior,
    now: i64,
) -> Result<Columns> {
    use WorkTransitionKind::{
        Abandon, Complete, PruneParticipants, Release, ReleasePaths, Reopen, Supersede,
    };
    debug_assert_eq!(item.state, prior.lifecycle.work_state());
    let lead = acting.kind == WorkActorKind::Lead;
    item.updated_at = now;
    Ok(match request.transition {
        Release => {
            let next_state = match prior.lifecycle {
                WorkLifecycleState::Unfinished {
                    state: UnfinishedState::Active,
                    ..
                } => UnfinishedState::Paused,
                WorkLifecycleState::Unfinished { state, .. } => state,
                WorkLifecycleState::Finished { .. } => {
                    return Err(invalid("the Work state does not allow this transition"));
                }
            };
            item.finished_paths.clear();
            item.generation += 1;
            let lifecycle = WorkLifecycleState::Unfinished {
                state: next_state,
                reservation: None,
            };
            item.state = lifecycle.work_state();
            Columns {
                lifecycle,
                removed: Vec::new(),
            }
        }
        ReleasePaths => {
            let released = request.released_keys()?;
            let absent: Vec<String> = released
                .iter()
                .filter(|key| !item.scope.contains(key))
                .map(|key| super::intent::display(key))
                .collect();
            if !absent.is_empty() {
                return Err(HubError::Invalid(format!(
                    "release_paths names paths that are not exact entries of the Work's scope: {}",
                    absent.join(", ")
                )));
            }
            item.scope.retain(|key| !released.contains(key));
            item.finished_paths.retain(|key| !released.contains(key));
            if item.scope.is_empty() {
                return Err(invalid(
                    "release_paths would release the whole scope; use release instead",
                ));
            }
            Columns {
                lifecycle: prior.lifecycle,
                removed: Vec::new(),
            }
        }
        PruneParticipants => {
            let names = |participant: &WorkParticipant, wanted: &ParticipantRef| {
                participant.token == wanted.token
                    && (participant.session == wanted.session
                        || super::store::session_key(&participant.token, &participant.session)
                            == wanted.session)
            };
            let leads = |participant: &WorkParticipant| {
                participant.role == WorkRole::Lead
                    || (participant.token == item.lead_token
                        && participant.session == item.lead_session)
            };
            let listed = |participant: &WorkParticipant| {
                !leads(participant) && request.participants.iter().any(|p| names(participant, p))
            };
            let removable = request.participants.iter().all(|wanted| {
                item.participants
                    .iter()
                    .any(|participant| names(participant, wanted) && !leads(participant))
            });
            if !removable {
                return Err(invalid(
                    "every listed participant must be a current non-lead participant",
                ));
            }
            let (removed, kept) = std::mem::take(&mut item.participants)
                .into_iter()
                .partition(listed);
            item.participants = kept;
            // The reservation and outcome stay as stored.
            Columns {
                lifecycle: prior.lifecycle,
                removed,
            }
        }
        Complete | Abandon | Supersede => {
            if let Some(by) = &request.superseded_by
                && !item.depends_on.contains(by)
                && !item.related_work.contains(by)
            {
                if item.depends_on.len() + item.related_work.len() >= MAX_RELATIONS {
                    return Err(invalid("work has more than 100 relations"));
                }
                item.related_work.push(by.clone());
            }
            if !lead {
                item.generation += 1;
            }
            let lifecycle = WorkLifecycleState::Finished {
                outcome: Some(match request.transition {
                    Complete => TerminalOutcome::Completed,
                    Abandon => TerminalOutcome::Abandoned,
                    _ => TerminalOutcome::Superseded,
                }),
            };
            item.state = lifecycle.work_state();
            Columns {
                lifecycle,
                removed: Vec::new(),
            }
        }
        Reopen => {
            let (token, agent, session) = acting
                .agent
                .as_ref()
                .ok_or_else(|| invalid("only an agent session can reopen Work"))?;
            let known = item
                .participants
                .iter()
                .any(|participant| participant.token == *token && participant.session == *session);
            if !known && item.participants.len() >= MAX_PARTICIPANTS {
                return Err(invalid("work has the maximum of 100 participants"));
            }
            check_other_owner_share(item, &acting.user_id, token, session)?;
            for participant in &mut item.participants {
                if participant.role == WorkRole::Lead {
                    participant.role = WorkRole::Helper;
                }
            }
            item.participants
                .retain(|p| p.token != *token || p.session != *session);
            item.participants.push(WorkParticipant {
                owner: acting.user_id.clone(),
                login: acting.login.clone(),
                token: token.clone(),
                agent: agent.clone(),
                session: session.clone(),
                role: WorkRole::Lead,
            });
            item.participants.sort_by(|a, b| {
                (&a.owner, &a.token, &a.session).cmp(&(&b.owner, &b.token, &b.session))
            });
            item.lead_token = token.clone();
            item.lead_agent = agent.clone();
            item.lead_session = session.clone();
            item.finished_paths.clear();
            item.generation += 1;
            let lifecycle = WorkLifecycleState::Unfinished {
                state: UnfinishedState::Active,
                reservation: Some(ReservationBasis::Admitted),
            };
            item.state = lifecycle.work_state();
            item.last_checkin_at = now;
            item.reported_at = None;
            item.claim_status = ClaimStatus::Active;
            Columns {
                lifecycle,
                removed: Vec::new(),
            }
        }
    })
}

/// The `work_transition` audit event. It names the actor, never a token, and for an owner or
/// administrator the lead it acted on.
pub(super) fn event(
    item: &WorkItem,
    request: &WorkTransitionRequest,
    acting: &Acting,
    prior: &Prior,
    columns: &Columns,
) -> Result<Event> {
    let lead_acted_on = (acting.kind != WorkActorKind::Lead)
        .then(|| json!({"agent": prior.lead_agent, "session": prior.lead_session}));
    // Removed participants are named by owner, agent and session, never by token.
    let removed: Vec<serde_json::Value> = columns
        .removed
        .iter()
        .map(|p| json!({"owner": p.owner, "agent": p.agent, "session": p.session}))
        .collect();
    let mut event = Event::new(
        "work_transition",
        &item.id,
        json!({
            "transition": request.transition,
            "actor": {"kind": acting.kind, "id": acting.user_id,
                      "login": (acting.via != ActorVia::Policy).then_some(&acting.login),
                      "via": acting.via},
            "reason": request.reason,
            "operation_id": request.operation_id,
            "prior_state": prior.lifecycle.work_state(),
            "prior_basis": prior.lifecycle.reservation_basis(),
            "prior_outcome": prior.lifecycle.terminal_outcome(),
            "prior_generation": prior.generation,
            "outcome": columns.lifecycle.terminal_outcome(),
            "basis": columns.lifecycle.reservation_basis(),
            "superseded_by": request.superseded_by,
            "removed_participants": (!removed.is_empty()).then_some(removed),
            "released_paths": (request.transition == WorkTransitionKind::ReleasePaths)
                .then(|| request.released_keys().map(|keys| super::intent::display_all(&keys)))
                .transpose()?,
            "lead": lead_acted_on,
            "generation": item.generation, "owner": item.owner,
            "repository": item.repository, "state": item.state,
        }),
    )?;
    event.at = item.updated_at;
    Ok(event)
}

/// The Work's latest event that cleared or made its hold: what it did, when, and by what.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct LastHold {
    pub(super) change: HoldChange,
    pub(super) at: i64,
    /// Who or what did it, as a refusal words it.
    pub(super) cause: String,
}

/// What an event of a Work did to its hold, read back from the retained events.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum HoldChange {
    /// The pause of the lead session's own end or plain `agentscm_done`.
    OwnEnd,
    /// A person, policy, remedy or lead released it by transition.
    Released,
    /// A takeover or reopen took it again.
    Taken,
}

impl LastHold {
    /// `data` is the event's data, or for a checkpoint its stored request, and `operation` that
    /// request's operation id. `None` for an event that left the hold as it was.
    pub(super) fn of(
        kind: &str,
        data: &str,
        operation: Option<&str>,
        at: i64,
    ) -> Result<Option<Self>> {
        let hold = |change, cause| Some(Self { change, at, cause });
        Ok(match kind {
            // `WorkCheckpoint::auto_pause` names its operation `{via}-done-…` and says
            // `AUTO_PAUSE_SUMMARY`; a caller's operation id alone proves nothing.
            "work_checkpoint" => {
                let request = super::work::decode_json::<serde_json::Value>(data)?;
                operation
                    .and_then(|operation| operation.split_once("-done-"))
                    .filter(|_| {
                        request["kind"] == "pause" && request["summary"] == AUTO_PAUSE_SUMMARY
                    })
                    .and_then(|(via, _)| {
                        hold(
                            HoldChange::OwnEnd,
                            format!("the lead session's own end (via {via})"),
                        )
                    })
            }
            "work_takeover" => hold(HoldChange::Taken, "a takeover".into()),
            "work_transition" => {
                let data = super::work::decode_json::<serde_json::Value>(data)?;
                let actor = &data["actor"];
                match data["transition"].as_str() {
                    Some("release") => {
                        let via = actor["via"].as_str().unwrap_or("unknown");
                        let kind = actor["kind"].as_str().unwrap_or("unknown");
                        let by = if via == "policy" {
                            "repository policy".into()
                        } else {
                            let login = actor["login"].as_str().unwrap_or("an unnamed actor");
                            format!("{login} ({kind}, via {via})")
                        };
                        let reason = data["reason"].as_str().unwrap_or_default();
                        hold(HoldChange::Released, format!("a release by {by}: {reason}"))
                    }
                    Some("reopen") => hold(HoldChange::Taken, "a reopen".into()),
                    _ => None,
                }
            }
            _ => None,
        })
    }
}

/// Why Work stopped holding its scope: what the audit event of an affected request records.
pub(super) struct ReleaseCause {
    transition: &'static str,
    actor: serde_json::Value,
    /// The released paths of a partial release; empty for a whole one.
    paths: Vec<String>,
}

impl ReleaseCause {
    pub(super) fn transition(request: &WorkTransitionRequest, acting: &Acting) -> Self {
        Self {
            transition: request.transition.as_str(),
            actor: json!({"kind": acting.kind, "id": acting.user_id, "via": acting.via}),
            paths: request
                .released_keys()
                .map(|keys| super::intent::display_all(&keys))
                .unwrap_or_default(),
        }
    }

    /// A checkpoint by the lead session of an agent token owned by `owner` that narrowed the
    /// scope and dropped these keys.
    pub(super) fn narrowing(owner: &str, dropped: &[String]) -> Self {
        Self {
            transition: "checkpoint",
            actor: json!({"kind": WorkActorKind::Lead, "id": owner, "via": ActorVia::Agent}),
            paths: super::intent::display_all(dropped),
        }
    }

    /// The end of the lead session of an agent token owned by `owner`, which paused its Work.
    pub(super) fn session_end(owner: &str) -> Self {
        Self {
            transition: "pause",
            actor: json!({"kind": WorkActorKind::Lead, "id": owner, "via": ActorVia::Agent}),
            paths: Vec::new(),
        }
    }

    /// A `finish` checkpoint by the lead session of an agent token owned by `owner`.
    pub(super) fn finish_checkpoint(owner: &str) -> Self {
        Self {
            transition: "finish",
            actor: json!({"kind": WorkActorKind::Lead, "id": owner, "via": ActorVia::Agent}),
            paths: Vec::new(),
        }
    }
}

/// The `coordination_target_released` event for one open request. The request keeps its status.
pub(super) fn released_target_event(
    request_id: &str,
    item: &WorkItem,
    cause: &ReleaseCause,
) -> Result<Event> {
    let mut data = json!({"work_id": item.id, "transition": cause.transition,
        "actor": cause.actor, "generation": item.generation});
    if !cause.paths.is_empty() {
        data["paths"] = json!(cause.paths);
    }
    let mut event = Event::new("coordination_target_released", request_id, data)?;
    event.at = item.updated_at;
    Ok(event)
}

/// The basis a pause or handover checkpoint leaves behind. Only a basis that was never an
/// explicit decision becomes implicit; an implicit one stays as it is.
pub(super) fn basis_after_pause(prior: Option<ReservationBasis>) -> Option<ReservationBasis> {
    match prior {
        Some(ReservationBasis::Admitted) => Some(ReservationBasis::LegacyImplicit),
        other => other,
    }
}

/// The refusal for a checkpoint that reports work on Work that holds nothing. It names when the
/// hold was cleared and by what, when the Work's events still say.
pub(super) fn needs_resume(
    kind: super::work::CheckpointKind,
    last: Option<&LastHold>,
    state: WorkState,
) -> Result<()> {
    use super::work::CheckpointKind::{Blocker, Decision, Progress};
    if !matches!(kind, Progress | Decision | Blocker) {
        return Ok(());
    }
    let mut cleared = String::new();
    let mut resume = "resume it with a takeover start";
    if let Some(hold) = last.filter(|hold| hold.change != HoldChange::Taken) {
        cleared = format!(
            ", cleared at {} by {}",
            crate::civil::rfc3339(hold.at),
            hold.cause
        );
        // A start regains only paused Work; a later handover needs a takeover.
        if hold.change == HoldChange::OwnEnd && state == WorkState::Paused {
            resume = "resume it from that session with a start naming its work_id";
        }
    }
    Err(invalid(&format!(
        "this work holds no reservation{cleared}; {resume} before reporting progress, a decision or a blocker"
    )))
}

impl WorkTransitionKind {
    /// Kinds that refuse the `only_joins_since` exception: the exact `expected_updated_seq` is
    /// required, so a change after the plan was read is never overridden.
    pub(super) fn needs_exact_seq(self) -> bool {
        matches!(self, Self::PruneParticipants | Self::ReleasePaths)
    }
}

/// Whether the transition frees the lead's and participants' file claims and open requests.
/// These are cleanup, so they record their size without a quota check.
pub(super) fn releases_claims(kind: WorkTransitionKind) -> bool {
    matches!(
        kind,
        WorkTransitionKind::Release
            | WorkTransitionKind::Complete
            | WorkTransitionKind::Abandon
            | WorkTransitionKind::Supersede
    )
}

/// Who stated a terminal outcome, from the latest terminal event of the Work.
pub(super) fn provenance_from_event(kind: &str, data: &str) -> OutcomeProvenance {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(data) else {
        return OutcomeProvenance::Unknown;
    };
    match kind {
        // A finish checkpoint is the lead agent's own report.
        "work_checkpoint" if value["state"] == "finished" => OutcomeProvenance::AgentReport,
        "work_transition"
            if matches!(
                value["transition"].as_str(),
                Some("complete" | "abandon" | "supersede")
            ) =>
        {
            match (
                value["actor"]["via"].as_str(),
                value["actor"]["kind"].as_str(),
            ) {
                (Some("agent"), _) => OutcomeProvenance::AgentReport,
                (Some("person"), Some("admin")) => OutcomeProvenance::Admin,
                (Some("person"), _) => OutcomeProvenance::Person,
                // The policy actor states an outcome only for a merge or an issue close it observed,
                // or a week of quiet.
                (Some("policy"), _)
                    if value["operation_id"]
                        .as_str()
                        .is_some_and(|id| id.starts_with(super::merged_holds::LAPSE_OPERATION)) =>
                {
                    OutcomeProvenance::HubLapsed
                }
                (Some("policy"), _)
                    if value["operation_id"].as_str().is_some_and(|id| {
                        id.starts_with(super::merged_holds::ISSUE_CLOSE_OPERATION)
                    }) =>
                {
                    OutcomeProvenance::HubObservedIssueClose
                }
                (Some("policy"), _) => OutcomeProvenance::HubObservedMerge,
                _ => OutcomeProvenance::Unknown,
            }
        }
        _ => OutcomeProvenance::Unknown,
    }
}
