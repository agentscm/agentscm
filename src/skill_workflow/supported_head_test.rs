use super::*;

const A: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
const B: &str = "b1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
const C: &str = "c1b2c3d4e5f60718293a4b5c6d7e8f9012345678";

fn pr_gate_manifest() -> SupportedManifest {
    catalog_entry("pr-gate", 1).unwrap().manifest.clone()
}

fn ponytail_manifest() -> SupportedManifest {
    let mut m = pr_gate_manifest();
    m.name = "ponytail-review".into();
    m.roles = vec![Role::Author, Role::Reviewer];
    m.gates
        .retain(|g| matches!(g.id.as_str(), "review" | "fix"));
    m.parameters.clear();
    m
}

fn ponytail_ident() -> RunIdentity {
    RunIdentity {
        run_id: "r1".into(),
        repo: "acme/widgets".into(),
        branch: "feat/x".into(),
        pull_request: None,
        skill_sha256: "0".repeat(64),
        params: Params::new(),
        updated_at: 1,
    }
}

fn ev(
    gate: &str,
    kind: EvidenceKind,
    head: &str,
    session: &str,
    detail: Option<Detail>,
) -> StoredEvidence {
    StoredEvidence {
        id: "e".into(),
        token_id: "t1".into(),
        session: session.into(),
        agent: "claude".into(),
        recorded_at: 10,
        evidence: Evidence {
            skill: None,
            gate: gate.into(),
            kind,
            head_sha: head.into(),
            assurance: Assurance::SelfReported,
            summary: "s".into(),
            url: None,
            branch: Some("feat/x".into()),
            pull_request: None,
            detail,
        },
    }
}

fn new_evidence(gate: &str, kind: EvidenceKind, head: &str) -> Evidence {
    ev(gate, kind, head, "x", None).evidence
}

fn who<'a>(token: &'a str, session: &'a str) -> Who<'a> {
    Who { token, session }
}

fn review(head: &str, findings: &[(&str, bool)]) -> StoredEvidence {
    ev(
        "review",
        EvidenceKind::IndependentReview,
        head,
        "rev",
        Some(Detail {
            findings: findings
                .iter()
                .map(|(id, b)| Finding {
                    id: (*id).into(),
                    blocking: *b,
                    summary: "x".into(),
                })
                .collect(),
            ..Detail::default()
        }),
    )
}

fn fix(head: &str, resolved: &[&str], dismissed: &[(&str, &str)]) -> StoredEvidence {
    ev(
        "fix",
        EvidenceKind::FindingsResolved,
        head,
        "auth",
        Some(Detail {
            resolved: resolved.iter().map(|s| (*s).into()).collect(),
            dismissed: dismissed
                .iter()
                .map(|(id, r)| Dismissal {
                    id: (*id).into(),
                    reason: (*r).into(),
                })
                .collect(),
            ..Detail::default()
        }),
    )
}

#[test]
fn ponytail_review_independent_review_advances_head_on_unseen_commit() {
    let m = ponytail_manifest();
    let id = ponytail_ident();
    let rev_b = new_evidence("review", EvidenceKind::IndependentReview, B);

    // (a) Clean review on A -> CI tweak commit B -> new independent review succeeds without
    // a dummy findings_resolved on B, and advances the evaluated run head to B.
    let mut clean = vec![review(A, &[])];
    assert!(admit(&m, &clean, &rev_b, &who("t2", "rev2")).is_ok());
    clean.push(review(B, &[]));
    let view = evaluate(&m, &id, &clean);
    assert_eq!(view.head_sha, B);
    assert_eq!(view.state, RunState::Completed);
    assert_eq!(view.stale_evidence.len(), 1);
    assert_eq!(view.stale_evidence[0].evidence.head_sha, A);

    // (b) Blocking review on A -> findings_resolved on A -> fix commit B -> new independent
    // review succeeds, advances head to B, and a follow-up findings_resolved on B succeeds.
    let mut round = vec![review(A, &[("f1", true)]), fix(A, &["f1"], &[])];
    let blocking_b = review(B, &[("f2", true)]);
    assert!(admit(&m, &round, &blocking_b.evidence, &who("t2", "rev2")).is_ok());
    round.push(blocking_b);
    let after_b = evaluate(&m, &id, &round);
    assert_eq!(after_b.head_sha, B);
    assert_eq!(after_b.current_gate.as_deref(), Some("fix"));
    let fix_b = fix(B, &["f2"], &[]);
    assert!(admit(&m, &round, &fix_b.evidence, &who("t1", "auth")).is_ok());
    round.push(fix_b);
    let done = evaluate(&m, &id, &round);
    assert_eq!(done.head_sha, B);
    assert_eq!(done.state, RunState::Completed);

    // (c) Already-seen older SHA A is still refused after head advances to B.
    let old_a = new_evidence("review", EvidenceKind::IndependentReview, A);
    let stale_old = admit(&m, &round, &old_a, &who("t2", "rev3")).unwrap_err();
    assert_eq!(stale_old.code, "stale_head");
    assert!(stale_old.message.contains("older than the run head"));

    // (d) Author session from findings_resolved on A is still refused as not_independent on C.
    let rev_c = new_evidence("review", EvidenceKind::IndependentReview, C);
    assert_eq!(
        admit(&m, &round, &rev_c, &who("t1", "auth"))
            .unwrap_err()
            .code,
        "not_independent"
    );
    assert!(admit(&m, &round, &rev_c, &who("t2", "rev3")).is_ok());

    // (e) Unresolved blocking findings on A refuse an independent review on unseen B,
    // including partial resolution or a dismissal with a blank reason.
    let open = vec![review(A, &[("f1", true), ("f2", true)])];
    assert_eq!(
        admit(&m, &open, &rev_b, &who("t2", "rev2"))
            .unwrap_err()
            .code,
        "stale_head"
    );
    let partial = vec![
        review(A, &[("f1", true), ("f2", true)]),
        fix(A, &["f1"], &[("f2", "   ")]),
    ];
    assert_eq!(
        admit(&m, &partial, &rev_b, &who("t2", "rev2"))
            .unwrap_err()
            .code,
        "stale_head"
    );

    // Non-blocking findings alone do not block advancing to B.
    assert!(
        admit(
            &m,
            &[review(A, &[("n1", false)])],
            &rev_b,
            &who("t2", "rev2")
        )
        .is_ok()
    );

    // Single-gate reviewer-only skill (no fix gate) also advances head from A to B.
    let mut style = ponytail_manifest();
    style.gates.retain(|g| g.id == "review");
    let mut style_ev = vec![review(A, &[("f1", true)])];
    assert!(admit(&style, &style_ev, &rev_b, &who("t2", "rev2")).is_ok());
    style_ev.push(review(B, &[]));
    assert_eq!(evaluate(&style, &id, &style_ev).head_sha, B);
}

#[test]
fn stale_head_refusal_names_current_head_and_author_step() {
    // Every EvidenceKind::as_str matches its serde wire name.
    for kind in [
        EvidenceKind::TaskBranch,
        EvidenceKind::RevisionTests,
        EvidenceKind::IndependentReview,
        EvidenceKind::FindingsResolved,
        EvidenceKind::HostedCi,
        EvidenceKind::HumanApproval,
        EvidenceKind::Merged,
        EvidenceKind::PostMergeCheck,
        EvidenceKind::WorkflowReceipt,
    ] {
        assert_eq!(serde_json::to_value(kind).unwrap(), kind.as_str());
    }

    // pr-gate: review and approval on unseen B name revision_tests (gate tests) and head A.
    let pr_gate = pr_gate_manifest();
    let pr_list = vec![
        ev("branch", EvidenceKind::TaskBranch, A, "auth", None),
        ev("tests", EvidenceKind::RevisionTests, A, "auth", None),
    ];
    for (gate, kind) in [
        ("review", EvidenceKind::IndependentReview),
        ("approval", EvidenceKind::HumanApproval),
    ] {
        let err = admit(
            &pr_gate,
            &pr_list,
            &new_evidence(gate, kind, B),
            &who("t2", "other"),
        )
        .unwrap_err();
        assert_eq!(err.code, "stale_head");
        for needle in [A, B, "revision_tests", "gate tests"] {
            assert!(
                err.message.contains(needle),
                "missing {needle:?} in {}",
                err.message
            );
        }
    }

    // ponytail-review with open blocking findings names findings_resolved (gate fix) and head A.
    let rev_b = new_evidence("review", EvidenceKind::IndependentReview, B);
    let err = admit(
        &ponytail_manifest(),
        &[review(A, &[("f1", true)])],
        &rev_b,
        &who("t2", "rev2"),
    )
    .unwrap_err();
    assert_eq!(err.code, "stale_head");
    for needle in [A, B, "unresolved blocking", "findings_resolved", "gate fix"] {
        assert!(
            err.message.contains(needle),
            "missing {needle:?} in {}",
            err.message
        );
    }

    // Non-review non-author gate falls back to a later author gate, or plain heads if none exists.
    let mut custom = pr_gate_manifest();
    custom
        .gates
        .retain(|g| matches!(g.id.as_str(), "review" | "approval" | "fix"));
    let approval_b = new_evidence("approval", EvidenceKind::HumanApproval, B);
    let err = admit(&custom, &[review(A, &[])], &approval_b, &who("t3", "m")).unwrap_err();
    assert_eq!(err.code, "stale_head");
    for needle in [A, "findings_resolved", "gate fix"] {
        assert!(
            err.message.contains(needle),
            "missing {needle:?} in {}",
            err.message
        );
    }
    custom.gates.retain(|g| g.id != "fix");
    let err = admit(&custom, &[review(A, &[])], &approval_b, &who("t3", "m")).unwrap_err();
    assert_eq!(err.code, "stale_head");
    assert!(
        err.message.contains(A) && err.message.contains(B),
        "{}",
        err.message
    );
}
