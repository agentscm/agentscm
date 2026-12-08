use super::*;
use crate::hub::work::{
    Checkpoint, CheckpointKind, ClaimStatus, WorkItem, WorkParticipant, WorkRole, WorkSource,
    WorkState,
};
use crate::hub::work_transition::{self, Acting, ParticipantRef, Prior, WorkTransitionRequest};
use std::collections::BTreeSet;
use std::fmt::Write as _;

const ALL_REFUSALS: [Refusal; 3] = [
    Refusal::NotAuthorized,
    Refusal::WrongState,
    Refusal::NoReservation,
];

fn state_str(state: WorkState) -> &'static str {
    match state {
        WorkState::Active => "active",
        WorkState::Blocked => "blocked",
        WorkState::Paused => "paused",
        WorkState::Handover => "handover",
        WorkState::Finished => "finished",
    }
}

fn actor_str(actor: WorkActorKind) -> &'static str {
    match actor {
        WorkActorKind::Lead => "lead",
        WorkActorKind::Owner => "owner",
        WorkActorKind::Admin => "admin",
    }
}

fn via_str(via: ActorVia) -> &'static str {
    match via {
        ActorVia::Agent => "agent",
        ActorVia::Person => "person",
        ActorVia::Policy => "policy",
    }
}

fn refusal_str(refusal: Refusal) -> &'static str {
    match refusal {
        Refusal::NotAuthorized => "not_authorized",
        Refusal::WrongState => "wrong_state",
        Refusal::NoReservation => "no_reservation",
    }
}

fn assert_wire_names<T>(all: &[T], as_str: fn(T) -> &'static str)
where
    T: Copy + std::fmt::Debug + serde::Serialize + serde::de::DeserializeOwned + Eq,
{
    let mut names = BTreeSet::new();
    for &variant in all {
        let name = as_str(variant);
        assert!(
            names.insert(name),
            "duplicate wire name {name:?} for {variant:?}"
        );
        let serialized = serde_json::to_string(&variant).expect("serialize variant");
        assert_eq!(
            serialized,
            format!("\"{name}\""),
            "wire name for {variant:?}"
        );
        let round_tripped: T = serde_json::from_str(&serialized).expect("deserialize variant");
        assert_eq!(round_tripped, variant, "round-trip for {variant:?}");
    }
}

#[test]
fn all_enum_lists_are_exhaustive_and_unique() {
    // Each exhaustive match below has no wildcard arm. Adding a variant to any enum fails to
    // compile here; updating the match without updating `::ALL` fails the `seen` assertion.
    let mut states = [false; 5];
    for state in WorkState::ALL {
        let slot = match state {
            WorkState::Active => 0,
            WorkState::Blocked => 1,
            WorkState::Paused => 2,
            WorkState::Handover => 3,
            WorkState::Finished => 4,
        };
        assert!(!states[slot], "duplicate {state:?} in WorkState::ALL");
        states[slot] = true;
    }
    assert!(
        states.into_iter().all(|s| s),
        "WorkState::ALL missing variant"
    );
    assert_wire_names(&WorkState::ALL, state_str);

    let mut transitions = [false; 8];
    for kind in WorkTransitionKind::ALL {
        let slot = match kind {
            WorkTransitionKind::Release => 0,
            WorkTransitionKind::Retain => 1,
            WorkTransitionKind::Complete => 2,
            WorkTransitionKind::Abandon => 3,
            WorkTransitionKind::Supersede => 4,
            WorkTransitionKind::Reopen => 5,
            WorkTransitionKind::PruneParticipants => 6,
            WorkTransitionKind::ReleasePaths => 7,
        };
        assert!(
            !transitions[slot],
            "duplicate {kind:?} in WorkTransitionKind::ALL"
        );
        transitions[slot] = true;
    }
    assert!(
        transitions.into_iter().all(|s| s),
        "WorkTransitionKind::ALL missing variant"
    );
    assert_wire_names(&WorkTransitionKind::ALL, WorkTransitionKind::as_str);

    let mut actors = [false; 3];
    for actor in WorkActorKind::ALL {
        let slot = match actor {
            WorkActorKind::Lead => 0,
            WorkActorKind::Owner => 1,
            WorkActorKind::Admin => 2,
        };
        assert!(!actors[slot], "duplicate {actor:?} in WorkActorKind::ALL");
        actors[slot] = true;
    }
    assert!(
        actors.into_iter().all(|s| s),
        "WorkActorKind::ALL missing variant"
    );
    assert_wire_names(&WorkActorKind::ALL, actor_str);

    let mut vias = [false; 3];
    for via in ActorVia::ALL {
        let slot = match via {
            ActorVia::Agent => 0,
            ActorVia::Person => 1,
            ActorVia::Policy => 2,
        };
        assert!(!vias[slot], "duplicate {via:?} in ActorVia::ALL");
        vias[slot] = true;
    }
    assert!(vias.into_iter().all(|s| s), "ActorVia::ALL missing variant");
    assert_wire_names(&ActorVia::ALL, via_str);

    let mut refusals = [false; 3];
    let mut refusal_names = BTreeSet::new();
    for refusal in ALL_REFUSALS {
        let slot = match refusal {
            Refusal::NotAuthorized => 0,
            Refusal::WrongState => 1,
            Refusal::NoReservation => 2,
        };
        assert!(!refusals[slot], "duplicate {refusal:?} in ALL_REFUSALS");
        refusals[slot] = true;
        assert!(refusal_names.insert(refusal_str(refusal)));
    }
    assert!(
        refusals.into_iter().all(|s| s),
        "ALL_REFUSALS missing variant"
    );
}

const ALL_LIFECYCLES: [LifecycleShape; 9] = [
    WorkLifecycleState::Unfinished {
        state: UnfinishedState::Active,
        reservation: false,
    },
    WorkLifecycleState::Unfinished {
        state: UnfinishedState::Active,
        reservation: true,
    },
    WorkLifecycleState::Unfinished {
        state: UnfinishedState::Blocked,
        reservation: false,
    },
    WorkLifecycleState::Unfinished {
        state: UnfinishedState::Blocked,
        reservation: true,
    },
    WorkLifecycleState::Unfinished {
        state: UnfinishedState::Paused,
        reservation: false,
    },
    WorkLifecycleState::Unfinished {
        state: UnfinishedState::Paused,
        reservation: true,
    },
    WorkLifecycleState::Unfinished {
        state: UnfinishedState::Handover,
        reservation: false,
    },
    WorkLifecycleState::Unfinished {
        state: UnfinishedState::Handover,
        reservation: true,
    },
    WorkLifecycleState::Finished { outcome: None },
];

fn lifecycle_is_held(lifecycle: LifecycleShape) -> bool {
    matches!(
        lifecycle,
        WorkLifecycleState::Unfinished {
            reservation: true,
            ..
        }
    )
}

/// Independent, wildcard-free oracle for `decide_transition` over every valid
/// `(LifecycleShape × Transition × Actor × Via)` combination.
fn expected_decision(
    kind: WorkTransitionKind,
    actor: WorkActorKind,
    via: ActorVia,
    lifecycle: LifecycleShape,
) -> Decision {
    let authorized = match (actor, via) {
        (WorkActorKind::Lead, ActorVia::Agent) => match kind {
            WorkTransitionKind::Release
            | WorkTransitionKind::Retain
            | WorkTransitionKind::Complete
            | WorkTransitionKind::Abandon
            | WorkTransitionKind::Supersede
            | WorkTransitionKind::Reopen
            | WorkTransitionKind::ReleasePaths => true,
            WorkTransitionKind::PruneParticipants => false,
        },
        (WorkActorKind::Owner, ActorVia::Agent) => match kind {
            WorkTransitionKind::Release
            | WorkTransitionKind::Retain
            | WorkTransitionKind::Complete
            | WorkTransitionKind::Abandon
            | WorkTransitionKind::Supersede
            | WorkTransitionKind::Reopen
            | WorkTransitionKind::PruneParticipants
            | WorkTransitionKind::ReleasePaths => true,
        },
        (WorkActorKind::Owner, ActorVia::Person) => match kind {
            WorkTransitionKind::Release
            | WorkTransitionKind::Retain
            | WorkTransitionKind::Complete
            | WorkTransitionKind::Abandon
            | WorkTransitionKind::Supersede
            | WorkTransitionKind::PruneParticipants
            | WorkTransitionKind::ReleasePaths => true,
            WorkTransitionKind::Reopen => false,
        },
        (WorkActorKind::Owner, ActorVia::Policy) => match kind {
            WorkTransitionKind::Release
            | WorkTransitionKind::Complete
            | WorkTransitionKind::Abandon => true,
            WorkTransitionKind::Retain
            | WorkTransitionKind::Supersede
            | WorkTransitionKind::Reopen
            | WorkTransitionKind::PruneParticipants
            | WorkTransitionKind::ReleasePaths => false,
        },
        (WorkActorKind::Admin, ActorVia::Person) => match kind {
            WorkTransitionKind::Release
            | WorkTransitionKind::Abandon
            | WorkTransitionKind::Supersede
            | WorkTransitionKind::PruneParticipants => true,
            WorkTransitionKind::Retain
            | WorkTransitionKind::Complete
            | WorkTransitionKind::Reopen
            | WorkTransitionKind::ReleasePaths => false,
        },
        (WorkActorKind::Lead, ActorVia::Person)
        | (WorkActorKind::Lead, ActorVia::Policy)
        | (WorkActorKind::Admin, ActorVia::Agent)
        | (WorkActorKind::Admin, ActorVia::Policy) => false,
    };
    if !authorized {
        return Err(Refusal::NotAuthorized);
    }

    match (kind, lifecycle) {
        (WorkTransitionKind::Reopen, WorkLifecycleState::Finished { .. }) => Ok(()),
        (WorkTransitionKind::Reopen, WorkLifecycleState::Unfinished { .. }) => {
            Err(Refusal::WrongState)
        }
        (WorkTransitionKind::PruneParticipants, _) => Ok(()),
        (
            WorkTransitionKind::Complete
            | WorkTransitionKind::Abandon
            | WorkTransitionKind::Supersede,
            WorkLifecycleState::Finished { .. },
        ) => Err(Refusal::WrongState),
        (
            WorkTransitionKind::Complete
            | WorkTransitionKind::Abandon
            | WorkTransitionKind::Supersede,
            WorkLifecycleState::Unfinished { .. },
        ) => Ok(()),
        (
            WorkTransitionKind::Release
            | WorkTransitionKind::Retain
            | WorkTransitionKind::ReleasePaths,
            WorkLifecycleState::Finished { .. },
        ) => Err(Refusal::WrongState),
        (
            WorkTransitionKind::Release
            | WorkTransitionKind::Retain
            | WorkTransitionKind::ReleasePaths,
            WorkLifecycleState::Unfinished {
                reservation: false, ..
            },
        ) => Err(Refusal::NoReservation),
        (
            WorkTransitionKind::Release
            | WorkTransitionKind::Retain
            | WorkTransitionKind::ReleasePaths,
            WorkLifecycleState::Unfinished {
                reservation: true, ..
            },
        ) => Ok(()),
    }
}

#[test]
fn decide_transition_matrix_is_exhaustive() {
    let mut checked = 0usize;
    for lifecycle in ALL_LIFECYCLES {
        for kind in WorkTransitionKind::ALL {
            for actor in WorkActorKind::ALL {
                for via in ActorVia::ALL {
                    let got = decide_transition(kind, actor, via, lifecycle);
                    let want = expected_decision(kind, actor, via, lifecycle);
                    assert_eq!(
                        got, want,
                        "lifecycle={lifecycle:?} kind={kind:?} actor={actor:?} via={via:?}"
                    );
                    checked += 1;
                }
            }
        }
    }
    assert_eq!(
        checked,
        ALL_LIFECYCLES.len()
            * WorkTransitionKind::ALL.len()
            * WorkActorKind::ALL.len()
            * ActorVia::ALL.len()
    );
    assert_eq!(checked, 648);
}

#[test]
fn remedies_match_decide_transition_across_every_state_and_reservation() {
    for lifecycle in ALL_LIFECYCLES {
        let mut want: Vec<WorkTransitionKind> = WorkTransitionKind::ALL
            .into_iter()
            .filter(|kind| {
                !matches!(
                    kind,
                    WorkTransitionKind::PruneParticipants | WorkTransitionKind::ReleasePaths
                )
            })
            .filter(|&kind| {
                WorkActorKind::ALL.into_iter().any(|actor| {
                    ActorVia::ALL
                        .into_iter()
                        .any(|via| decide_transition(kind, actor, via, lifecycle).is_ok())
                })
            })
            .collect();
        want.sort_by_key(|kind| kind.as_str());
        assert_eq!(remedies_for(lifecycle), want, "lifecycle={lifecycle:?}");
    }
}

fn synthetic_item(state: WorkState) -> WorkItem {
    WorkItem {
        initial_issue_choice: Default::default(),
        issue_link: None,
        id: "wrk_01".to_owned(),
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
        lead_token: "lead-tok".to_owned(),
        lead_agent: "agent-a".to_owned(),
        lead_session: "session-a".to_owned(),
        participants: vec![
            WorkParticipant {
                owner: "user-1".to_owned(),
                login: "owner".to_owned(),
                token: "lead-tok".to_owned(),
                agent: "agent-a".to_owned(),
                session: "session-a".to_owned(),
                role: WorkRole::Lead,
            },
            WorkParticipant {
                owner: "user-1".to_owned(),
                login: "owner".to_owned(),
                token: "helper-tok".to_owned(),
                agent: "agent-b".to_owned(),
                session: "session-b".to_owned(),
                role: WorkRole::Helper,
            },
        ],
        scope: vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()],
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
            token: "lead-tok".to_owned(),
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

/// Runs production `work_transition::apply` for one allowed transition and returns the resulting
/// `LifecycleShape`.
fn apply_outcome(
    kind: WorkTransitionKind,
    actor: WorkActorKind,
    via: ActorVia,
    lifecycle: LifecycleShape,
) -> LifecycleShape {
    let state = lifecycle.work_state();
    let mut item = synthetic_item(state);
    let prior = Prior {
        lifecycle: match lifecycle {
            WorkLifecycleState::Unfinished { state, reservation } => {
                WorkLifecycleState::Unfinished {
                    state,
                    reservation: reservation.then_some(ReservationBasis::Admitted),
                }
            }
            WorkLifecycleState::Finished { .. } => WorkLifecycleState::Finished {
                outcome: Some(TerminalOutcome::Completed),
            },
        },
        generation: item.generation,
        lead_token: item.lead_token.clone(),
        lead_agent: item.lead_agent.clone(),
        lead_session: item.lead_session.clone(),
    };
    let acting = Acting {
        kind: actor,
        via,
        user_id: "user-1".to_owned(),
        login: "owner".to_owned(),
        agent: (via == ActorVia::Agent).then(|| {
            (
                "lead-tok".to_owned(),
                "agent-a".to_owned(),
                "session-a".to_owned(),
            )
        }),
    };
    let request = WorkTransitionRequest {
        work_id: item.id.clone(),
        operation_id: "op-1".to_owned(),
        generation: item.generation,
        expected_updated_seq: item.updated_seq,
        session: (via == ActorVia::Agent).then(|| "session-a".to_owned()),
        transition: kind,
        reason: "matrix verification".to_owned(),
        superseded_by: (kind == WorkTransitionKind::Supersede).then(|| "wrk_02".to_owned()),
        participants: if kind == WorkTransitionKind::PruneParticipants {
            vec![ParticipantRef {
                token: "helper-tok".to_owned(),
                session: "session-b".to_owned(),
            }]
        } else {
            Vec::new()
        },
        paths: if kind == WorkTransitionKind::ReleasePaths {
            vec!["src/a.rs".to_owned()]
        } else {
            Vec::new()
        },
    };

    let columns = work_transition::apply(&mut item, &request, &acting, &prior, 20)
        .unwrap_or_else(|err| {
            panic!(
                "apply failed for lifecycle={lifecycle:?} kind={kind:?} actor={actor:?} via={via:?}: {err:?}"
            )
        });
    assert_eq!(item.state, columns.lifecycle.work_state());
    columns.lifecycle.shape()
}

#[test]
fn allowed_transitions_have_actor_invariant_state_and_reservation_outcomes() {
    let mut applied = 0usize;
    for lifecycle in ALL_LIFECYCLES {
        for kind in WorkTransitionKind::ALL {
            let mut expected_outcome: Option<LifecycleShape> = None;
            for actor in WorkActorKind::ALL {
                for via in ActorVia::ALL {
                    if decide_transition(kind, actor, via, lifecycle).is_ok() {
                        let outcome = apply_outcome(kind, actor, via, lifecycle);
                        if let Some(prev) = expected_outcome {
                            assert_eq!(
                                outcome, prev,
                                "state/reservation outcome varied by actor for lifecycle={lifecycle:?} kind={kind:?} actor={actor:?} via={via:?}"
                            );
                        } else {
                            expected_outcome = Some(outcome);
                        }
                        applied += 1;
                    }
                }
            }
        }
    }
    assert!(applied > 0);
}

const MATRIX_BEGIN: &str = "<!-- BEGIN GENERATED: work-transition-matrix -->";
const MATRIX_END: &str = "<!-- END GENERATED: work-transition-matrix -->";
const DIAGRAM_BEGIN: &str = "<!-- BEGIN GENERATED: work-transition-diagram -->";
const DIAGRAM_END: &str = "<!-- END GENERATED: work-transition-diagram -->";

fn held_str(held: bool) -> &'static str {
    if held { "held" } else { "unheld" }
}

fn render_golden_matrix() -> String {
    let total = ALL_LIFECYCLES.len()
        * WorkTransitionKind::ALL.len()
        * WorkActorKind::ALL.len()
        * ActorVia::ALL.len();
    let mut out = String::new();
    writeln!(
        &mut out,
        "# Golden transition matrix for decide_transition + work_transition::apply ({total} rows)"
    )
    .unwrap();
    writeln!(
        &mut out,
        "# state | transition | actor | via | reservation | result"
    )
    .unwrap();
    for state in WorkState::ALL {
        let shapes: Vec<LifecycleShape> = match UnfinishedState::from_work_state(state) {
            Some(unfinished) => vec![
                WorkLifecycleState::Unfinished {
                    state: unfinished,
                    reservation: false,
                },
                WorkLifecycleState::Unfinished {
                    state: unfinished,
                    reservation: true,
                },
            ],
            None => vec![WorkLifecycleState::Finished { outcome: None }],
        };
        for kind in WorkTransitionKind::ALL {
            for actor in WorkActorKind::ALL {
                for via in ActorVia::ALL {
                    for &lifecycle in &shapes {
                        let result = match decide_transition(kind, actor, via, lifecycle) {
                            Ok(()) => {
                                let next = apply_outcome(kind, actor, via, lifecycle);
                                format!(
                                    "ok -> {} ({})",
                                    state_str(next.work_state()),
                                    held_str(lifecycle_is_held(next))
                                )
                            }
                            Err(refusal) => format!("err:{}", refusal_str(refusal)),
                        };
                        writeln!(
                            &mut out,
                            "{} | {} | {} | {} | {} | {}",
                            state_str(state),
                            kind.as_str(),
                            actor_str(actor),
                            via_str(via),
                            held_str(lifecycle_is_held(lifecycle)),
                            result
                        )
                        .unwrap();
                    }
                }
            }
        }
    }
    out
}

fn any_allowed_actor(
    kind: WorkTransitionKind,
    lifecycle: LifecycleShape,
) -> Option<(WorkActorKind, ActorVia)> {
    WorkActorKind::ALL.into_iter().find_map(|actor| {
        ActorVia::ALL
            .into_iter()
            .find(|&via| decide_transition(kind, actor, via, lifecycle).is_ok())
            .map(|via| (actor, via))
    })
}

fn render_markdown_table() -> String {
    const CONSISTENT_ACTORS: [((WorkActorKind, ActorVia), &str); 5] = [
        ((WorkActorKind::Lead, ActorVia::Agent), "Lead (agent)"),
        ((WorkActorKind::Owner, ActorVia::Agent), "Owner (agent)"),
        ((WorkActorKind::Owner, ActorVia::Person), "Owner (person)"),
        ((WorkActorKind::Owner, ActorVia::Policy), "Owner (policy)"),
        ((WorkActorKind::Admin, ActorVia::Person), "Admin (person)"),
    ];

    // Guard: every (actor, via) pair omitted from CONSISTENT_ACTORS must always be refused.
    for actor in WorkActorKind::ALL {
        for via in ActorVia::ALL {
            if CONSISTENT_ACTORS
                .iter()
                .any(|&(pair, _)| pair == (actor, via))
            {
                continue;
            }
            for lifecycle in ALL_LIFECYCLES {
                for kind in WorkTransitionKind::ALL {
                    assert_eq!(
                        decide_transition(kind, actor, via, lifecycle),
                        Err(Refusal::NotAuthorized),
                        "unexpectedly allowed omitted pair ({actor:?}, {via:?})"
                    );
                }
            }
        }
    }

    let mut out = String::new();
    write!(&mut out, "| Transition | Allowed from").unwrap();
    for &(_, label) in &CONSISTENT_ACTORS {
        write!(&mut out, " | {label}").unwrap();
    }
    writeln!(&mut out, " | Next state | Reservation |").unwrap();
    write!(&mut out, "|---|---").unwrap();
    for _ in &CONSISTENT_ACTORS {
        write!(&mut out, "|---").unwrap();
    }
    writeln!(&mut out, "|---|---|").unwrap();

    for kind in WorkTransitionKind::ALL {
        let mut allowed_states = Vec::new();
        let mut requires_held = true;
        let mut transitions = Vec::new();
        for state in WorkState::ALL {
            let unheld_shape = LifecycleShape::from_state_and_held(state, false);
            let unheld = any_allowed_actor(kind, unheld_shape);
            let held_shape = UnfinishedState::from_work_state(state).map(|state| {
                WorkLifecycleState::Unfinished {
                    state,
                    reservation: true,
                }
            });
            let held = held_shape.and_then(|shape| any_allowed_actor(kind, shape));
            if unheld.is_some() || held.is_some() {
                allowed_states.push(state);
                if unheld.is_some() {
                    requires_held = false;
                }
                if let Some((actor, via)) = unheld {
                    let next = apply_outcome(kind, actor, via, unheld_shape);
                    transitions.push((state, false, (next.work_state(), lifecycle_is_held(next))));
                }
                if let (Some(shape), Some((actor, via))) = (held_shape, held) {
                    let next = apply_outcome(kind, actor, via, shape);
                    transitions.push((state, true, (next.work_state(), lifecycle_is_held(next))));
                }
            }
        }
        assert!(
            !allowed_states.is_empty(),
            "{kind:?} is unreachable in all states"
        );

        let allowed_from = if allowed_states.len() == WorkState::ALL.len() && !requires_held {
            "any state".to_owned()
        } else {
            let joined = allowed_states
                .iter()
                .map(|&s| format!("`{}`", state_str(s)))
                .collect::<Vec<_>>()
                .join(", ");
            if requires_held {
                format!("{joined} (held)")
            } else {
                joined
            }
        };

        let mut actor_cells = Vec::new();
        for &((actor, via), _) in &CONSISTENT_ACTORS {
            let allowed = ALL_LIFECYCLES
                .into_iter()
                .any(|lifecycle| decide_transition(kind, actor, via, lifecycle).is_ok());
            actor_cells.push(if allowed { "yes" } else { "no" });
        }

        let all_unchanged = transitions.iter().all(|&(from, _, (to, _))| from == to);
        let first_target = transitions[0].2.0;
        let single_target = transitions
            .iter()
            .all(|&(_, _, (to, _))| to == first_target);
        let next_state = if all_unchanged {
            "unchanged".to_owned()
        } else if single_target {
            format!("`{}`", state_str(first_target))
        } else {
            let mut changes = Vec::new();
            let mut has_kept = false;
            for &state in &allowed_states {
                let target = transitions
                    .iter()
                    .find(|&&(from, _, _)| from == state)
                    .unwrap()
                    .2
                    .0;
                if target == state {
                    has_kept = true;
                } else {
                    changes.push(format!("`{}` -> `{}`", state_str(state), state_str(target)));
                }
            }
            if has_kept {
                format!("{}; others kept", changes.join(", "))
            } else {
                changes.join(", ")
            }
        };

        let reservation = if transitions.iter().all(|&(_, _, (_, next))| !next) {
            "cleared"
        } else if transitions.iter().all(|&(_, _, (_, next))| next) {
            "held"
        } else if transitions
            .iter()
            .all(|&(_, prior, (_, next))| prior == next)
        {
            "unchanged"
        } else {
            "varies"
        };

        write!(&mut out, "| `{}` | {}", kind.as_str(), allowed_from).unwrap();
        for cell in actor_cells {
            write!(&mut out, " | {cell}").unwrap();
        }
        writeln!(&mut out, " | {next_state} | {reservation} |").unwrap();
    }
    out
}

fn render_mermaid_block() -> String {
    let mut out = String::new();
    writeln!(&mut out, "```mermaid").unwrap();
    writeln!(&mut out, "stateDiagram-v2").unwrap();
    for from in WorkState::ALL {
        for to in WorkState::ALL {
            let mut groups: Vec<(&'static str, Vec<&'static str>)> = Vec::new();
            for kind in WorkTransitionKind::ALL {
                let tag = match UnfinishedState::from_work_state(from) {
                    Some(unfinished) => {
                        let unheld_shape = WorkLifecycleState::Unfinished {
                            state: unfinished,
                            reservation: false,
                        };
                        let held_shape = WorkLifecycleState::Unfinished {
                            state: unfinished,
                            reservation: true,
                        };
                        let unheld = any_allowed_actor(kind, unheld_shape)
                            .map(|(a, v)| apply_outcome(kind, a, v, unheld_shape))
                            .filter(|next| next.work_state() == to)
                            .map(lifecycle_is_held);
                        let held = any_allowed_actor(kind, held_shape)
                            .map(|(a, v)| apply_outcome(kind, a, v, held_shape))
                            .filter(|next| next.work_state() == to)
                            .map(lifecycle_is_held);
                        match (unheld, held) {
                            (None, None) => continue,
                            (None, Some(false)) => "held, clears hold",
                            (None, Some(true)) => "held, keeps hold",
                            (Some(false), Some(false)) => "clears hold",
                            (Some(true), Some(true)) => "acquires hold",
                            (Some(false), Some(true)) => "",
                            (Some(false), None) => "unheld, stays unheld",
                            (Some(true), None) => "unheld, acquires hold",
                            (Some(true), Some(false)) => "toggles hold",
                        }
                    }
                    None => {
                        let finished_shape = WorkLifecycleState::Finished { outcome: None };
                        let outcome = any_allowed_actor(kind, finished_shape)
                            .map(|(a, v)| apply_outcome(kind, a, v, finished_shape))
                            .filter(|next| next.work_state() == to)
                            .map(lifecycle_is_held);
                        match outcome {
                            None => continue,
                            Some(true) => "acquires hold",
                            Some(false) => "",
                        }
                    }
                };
                if let Some((_, kinds)) = groups.iter_mut().find(|(t, _)| *t == tag) {
                    kinds.push(kind.as_str());
                } else {
                    groups.push((tag, vec![kind.as_str()]));
                }
            }
            if groups.is_empty() {
                continue;
            }
            let label = groups
                .into_iter()
                .map(|(tag, kinds)| {
                    let joined = kinds.join(", ");
                    if tag.is_empty() {
                        joined
                    } else {
                        format!("{joined} ({tag})")
                    }
                })
                .collect::<Vec<_>>()
                .join(" / ");
            writeln!(
                &mut out,
                "    {} --> {} : {}",
                state_str(from),
                state_str(to),
                label
            )
            .unwrap();
        }
    }
    writeln!(&mut out, "```").unwrap();
    out
}

fn extract_generated_block<'a>(doc: &'a str, begin: &str, end: &str) -> &'a str {
    let begin_matches: Vec<_> = doc.match_indices(begin).collect();
    assert_eq!(
        begin_matches.len(),
        1,
        "expected exactly one `{begin}` marker in work-lifecycle.md"
    );
    let end_matches: Vec<_> = doc.match_indices(end).collect();
    assert_eq!(
        end_matches.len(),
        1,
        "expected exactly one `{end}` marker in work-lifecycle.md"
    );
    let start = begin_matches[0].0 + begin.len();
    let stop = end_matches[0].0;
    assert!(start < stop, "`{begin}` must precede `{end}`");
    doc[start..stop].trim_start_matches('\n')
}

#[test]
fn golden_transition_matrix_matches_snapshot() {
    let generated = render_golden_matrix();
    let expected = include_str!("../../tests/fixtures/work_lifecycle_matrix.snap");
    if generated != expected {
        let first_diff = generated
            .lines()
            .zip(expected.lines())
            .enumerate()
            .find(|(_, (a, b))| a != b);
        panic!(
            "golden transition matrix snapshot drifted (first diff: {first_diff:?}); \
             update engine/tests/fixtures/work_lifecycle_matrix.snap to match render_golden_matrix()"
        );
    }
}

#[test]
fn work_lifecycle_design_doc_matches_generated_table_and_mermaid() {
    let doc = include_str!("../../docs/design/work-lifecycle.md");

    let want_table = render_markdown_table();
    let got_table = extract_generated_block(doc, MATRIX_BEGIN, MATRIX_END);
    assert_eq!(
        got_table, want_table,
        "generated transition table in engine/docs/design/work-lifecycle.md is out of sync;\nexpected:\n{want_table}"
    );

    let want_diagram = render_mermaid_block();
    let got_diagram = extract_generated_block(doc, DIAGRAM_BEGIN, DIAGRAM_END);
    assert_eq!(
        got_diagram, want_diagram,
        "generated Mermaid diagram in engine/docs/design/work-lifecycle.md is out of sync;\nexpected:\n{want_diagram}"
    );
}

#[test]
fn operational_lifecycle_normalizes_invalid_storage_combinations() {
    let lease = Lease {
        renewed_at: 10,
        expires_at: 20,
        grace_at: None,
    };
    let fact = OutcomeFact {
        outcome: TerminalOutcome::Completed,
        provenance: OutcomeProvenance::AgentReport,
    };

    // Finished Work drops stray reservation basis and lease.
    assert_eq!(
        WorkLifecycleState::from_operational_parts(
            WorkState::Finished,
            Some(fact),
            Some(ReservationBasis::Admitted),
            Some(lease),
        ),
        WorkLifecycleState::Finished {
            outcome: Some(fact)
        }
    );

    // Unfinished Work drops stray outcome and drops a lease when unheld.
    for state in [
        WorkState::Active,
        WorkState::Blocked,
        WorkState::Paused,
        WorkState::Handover,
    ] {
        let unfinished = UnfinishedState::from_work_state(state).unwrap();
        assert_eq!(unfinished.work_state(), state);
        assert_eq!(
            WorkLifecycleState::from_operational_parts(state, Some(fact), None, Some(lease)),
            WorkLifecycleState::Unfinished {
                state: unfinished,
                reservation: None,
            }
        );
        assert_eq!(
            WorkLifecycleState::from_operational_parts(
                state,
                Some(fact),
                Some(ReservationBasis::Retained),
                Some(lease),
            ),
            WorkLifecycleState::Unfinished {
                state: unfinished,
                reservation: Some(HeldReservation {
                    basis: ReservationBasis::Retained,
                    lease: Some(lease),
                }),
            }
        );
    }

    // Raw column boundary skips provenance lookup for unfinished Work and for unrecognized outcomes.
    let mut provenance_calls = 0usize;
    let unfinished: Result<_, ()> = WorkLifecycleState::try_from_operational_columns(
        WorkState::Active,
        Some("completed"),
        Some("admitted"),
        Some(lease),
        || {
            provenance_calls += 1;
            Ok(OutcomeProvenance::AgentReport)
        },
    );
    assert_eq!(provenance_calls, 0);
    assert_eq!(
        unfinished.unwrap(),
        WorkLifecycleState::Unfinished {
            state: UnfinishedState::Active,
            reservation: Some(HeldReservation {
                basis: ReservationBasis::Admitted,
                lease: Some(lease),
            }),
        }
    );

    let finished_unknown: Result<_, ()> = WorkLifecycleState::try_from_operational_columns(
        WorkState::Finished,
        Some("bogus"),
        Some("admitted"),
        Some(lease),
        || {
            provenance_calls += 1;
            Ok(OutcomeProvenance::AgentReport)
        },
    );
    assert_eq!(provenance_calls, 0);
    assert_eq!(
        finished_unknown.unwrap(),
        WorkLifecycleState::Finished { outcome: None }
    );

    let finished_known: Result<_, ()> = WorkLifecycleState::try_from_operational_columns(
        WorkState::Finished,
        Some("abandoned"),
        Some("admitted"),
        Some(lease),
        || {
            provenance_calls += 1;
            Ok(OutcomeProvenance::Admin)
        },
    );
    assert_eq!(provenance_calls, 1);
    assert_eq!(
        finished_known.unwrap(),
        WorkLifecycleState::Finished {
            outcome: Some(OutcomeFact {
                outcome: TerminalOutcome::Abandoned,
                provenance: OutcomeProvenance::Admin,
            }),
        }
    );

    // Transition/insight column boundaries also normalize impossible combinations.
    assert_eq!(
        WorkLifecycleState::from_columns(WorkState::Paused, Some("completed"), Some("admitted")),
        WorkLifecycleState::Unfinished {
            state: UnfinishedState::Paused,
            reservation: Some(ReservationBasis::Admitted),
        }
    );
    assert_eq!(
        WorkLifecycleState::from_columns(WorkState::Finished, Some("superseded"), Some("retained")),
        WorkLifecycleState::Finished {
            outcome: Some(TerminalOutcome::Superseded),
        }
    );
    assert_eq!(
        WorkLifecycleState::from_outcome_column(WorkState::Active, Some("completed")),
        WorkLifecycleState::Unfinished {
            state: UnfinishedState::Active,
            reservation: (),
        }
    );
    assert_eq!(
        WorkLifecycleState::from_outcome_column(WorkState::Finished, Some("abandoned")),
        WorkLifecycleState::Finished {
            outcome: Some(TerminalOutcome::Abandoned),
        }
    );
}
