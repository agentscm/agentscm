//! A person's own waiting agent session is one direct message; moments between agents are none.
use super::*;
use crate::hub::session_waiting::WaitReason;

/// The coding agent of binding `index` (0 alice, 1 bob) as the Hub authenticates it, which is
/// what a hook reports a wait under.
fn agent(f: &Fixture, index: usize) -> Principal {
    let owner = f.owner(index);
    let (_, secret, _) =
        mint_bound_agent_token(&**f.store(), &owner, "waiter", REPO, 101, 3600, false).unwrap();
    tokio::task::block_in_place(|| {
        f.store()
            .authenticate(&agent_token_digest(secret.expose()).unwrap(), unix_now())
            .unwrap()
            .unwrap()
    })
}

/// Person `index` starts waiting in session `session` at `since`.
fn wait(f: &Fixture, index: usize, session: &str, reason: WaitReason, since: i64) {
    f.state
        .onboarding
        .waiting()
        .record(
            &agent(f, index),
            session,
            session,
            "claude",
            reason,
            None,
            Some("Retry the job?"),
            since,
        )
        .unwrap();
}

/// One worker pass at `now`: collect the waits, then send every due message.
async fn pass(f: &Fixture, now: i64) {
    let (slack, state) = (f.slack(), f.state.clone());
    tokio::task::block_in_place(|| slack.collect_waits(&state, now)).unwrap();
    // Passes run at a synthetic `now` ahead of the real clock, which delivery reads: a message
    // queued at a pass is due at that pass, so make it due. The filler rows of the full-journal
    // test stay queued.
    slack
        .database()
        .unwrap()
        .execute(
            "UPDATE messages SET due=0 WHERE state='queued' AND id NOT LIKE 'waiting%'",
            [],
        )
        .unwrap();
    while slack.deliver(&f.state).await.unwrap() {}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_session_sends_no_slack_message() {
    let f = Fixture::new().await;
    let now = unix_now();
    let a = agent(&f, 0);
    let request: crate::hub::work::WorkStart = serde_json::from_value(json!({
        "request_key": "idle-lead", "title": "Lead", "session": "idle", "scope": ["src/idle.rs"]
    }))
    .unwrap();
    tokio::task::block_in_place(|| f.store().work_start(&a.token_id, &request, now)).unwrap();
    wait(&f, 0, "q1", WaitReason::Question, now - 120);
    wait(&f, 0, "p1", WaitReason::Permission, now - 120);
    f.state
        .onboarding
        .waiting()
        .record(
            &a,
            "idle",
            "idle",
            "claude",
            WaitReason::Idle,
            None,
            None,
            now - 360,
        )
        .unwrap();
    pass(&f, now).await;
    pass(&f, now + 61).await;
    pass(&f, now + 240).await;
    assert!(f.sent().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moments_between_agents_send_nothing() {
    let f = Fixture::new().await;
    // Bob edits a file alice's agent holds: refused once, then repeated.
    f.contest();
    let now = unix_now();
    for n in 0..3 {
        f.run().await;
        pass(&f, now + n * 61).await;
    }
    assert!(f.sent().is_empty());
}
