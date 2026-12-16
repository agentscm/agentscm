//! Why a status row is still open, by how much the Hub knows of its lead.

use super::*;
use crate::hub::work::{ClaimStatus, WorkStart};

#[test]
fn a_claim_the_hub_cannot_see_is_never_reported_as_quiet() {
    let dir = tempfile::tempdir().unwrap();
    let store =
        crate::hub::store::open(&format!("sqlite://{}", dir.path().join("hub.db").display()))
            .unwrap();
    let user = store
        .upsert_user(
            &crate::hub::store::ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id: 1,
            },
            "lead",
        )
        .unwrap();
    let now = crate::hub::store::unix_now();
    let (_, secret, _) = crate::hub::store::mint_bound_agent_token(
        &*store,
        &user.id,
        "laptop",
        "acme/widgets",
        101,
        3600,
        false,
    )
    .unwrap();
    let token = store
        .authenticate(
            &crate::hub::store::agent_token_digest(secret.expose()).unwrap(),
            now,
        )
        .unwrap()
        .unwrap()
        .token_id;
    let start: WorkStart = serde_json::from_value(serde_json::json!({
        "request_key": "quiet", "title": "Quiet", "session": "s", "scope": ["src/q.rs"]
    }))
    .unwrap();
    let item = store.work_start(&token, &start, now).unwrap().item;
    // No pull request of the Work open or merged.
    let facts = MergedFacts {
        merged_pull: None,
        issue: None,
        closure: None,
        hold: MergedHold::NotMerged,
        unreserved: false,
        all_merged: false,
        no_pull: true,
        working: true,
    };
    let why = |freshness| reassessment(&*store, "github", &item, None, &facts, (freshness, false));
    assert!(why(ClaimStatus::Stale).unwrap().0.contains("quiet"));
    // A restarted Hub does not know whether the lead is there, and an active claim is not quiet.
    assert_eq!(why(ClaimStatus::Unknown), None);
    assert_eq!(why(ClaimStatus::Active), None);
}
