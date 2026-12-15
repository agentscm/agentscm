use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

use super::Watchdog;

const MS: fn(u64) -> Duration = Duration::from_millis;

fn spawn(normal: u64, session: u64) -> (std::sync::Arc<Watchdog>, mpsc::Receiver<Value>) {
    spawn_for("claude", normal, session)
}

fn spawn_for(
    agent: &str,
    normal: u64,
    session: u64,
) -> (std::sync::Arc<Watchdog>, mpsc::Receiver<Value>) {
    let (send, receive) = mpsc::channel();
    let dog = Watchdog::spawn(agent, (MS(normal), MS(session)), move |reply| {
        let _ = send.send(reply);
    });
    (dog, receive)
}

#[test]
fn a_blocked_main_thread_still_gets_exactly_one_fail_open_reply() {
    let (dog, receive) = spawn(50, 400);
    dog.observe(&json!({"hook_event_name": "PreToolUse", "session_id": "s"}));
    std::thread::sleep(MS(300)); // the "main thread" is stuck
    let reply = receive.try_recv().expect("a reply within the deadline");
    assert!(reply.is_object(), "{reply}");
    assert!(reply.to_string().contains("out of time"), "{reply}");
    assert!(receive.try_recv().is_err());
}

#[test]
fn a_session_start_extends_the_deadline() {
    let (dog, receive) = spawn(50, 500);
    dog.observe(&json!({"hook_event_name": "SessionStart", "session_id": "s"}));
    std::thread::sleep(MS(250));
    assert!(receive.try_recv().is_err());
    assert!(receive.recv_timeout(MS(1000)).is_ok());
}

#[test]
fn a_disarmed_watchdog_never_fires() {
    let (dog, receive) = spawn(50, 400);
    assert!(dog.disarm());
    std::thread::sleep(MS(250));
    assert!(receive.try_recv().is_err());
}

#[test]
fn the_normal_path_winning_the_guard_silences_the_watchdog() {
    let (dog, receive) = spawn(50, 400);
    assert!(dog.claim());
    assert!(!dog.claim());
    std::thread::sleep(MS(250));
    assert!(receive.try_recv().is_err());
}

#[test]
fn a_hold_cannot_begin_once_the_watchdog_has_claimed_the_reply() {
    // Watchdog first: it fires, and the late disarm is refused.
    let (dog, receive) = spawn(30, 400);
    assert!(receive.recv_timeout(MS(1000)).is_ok());
    assert!(!dog.disarm());
    // Disarm first: it is accepted, and the watchdog never answers.
    let (dog, receive) = spawn(60, 400);
    assert!(dog.disarm());
    std::thread::sleep(MS(250));
    assert!(receive.try_recv().is_err());
    assert!(dog.claim());
}

#[test]
fn the_reply_follows_the_normalized_payload_of_the_agent() {
    let table = super::table("antigravity").unwrap();
    let mut start = json!({"hookEventName": "SessionStart", "conversationId": "c"});
    super::prepare_table_payload(table, &mut start);
    let (dog, receive) = spawn_for("antigravity", 50, 500);
    dog.observe(&start);
    std::thread::sleep(MS(250));
    assert!(receive.try_recv().is_err(), "a camelCase start is a start");
    assert!(receive.recv_timeout(MS(1000)).is_ok());

    let mut pre = json!({"hookEventName": "PreToolUse", "conversationId": "c",
        "toolCall": {"name": "write_file", "args": {}}});
    super::prepare_table_payload(table, &mut pre);
    let reply = super::watchdog_reply("antigravity", &pre);
    assert_eq!(reply["decision"], "allow", "{reply}");
    let claude = super::watchdog_reply("claude", &json!({"hook_event_name": "PreToolUse"}));
    assert_eq!(
        claude.to_string().matches("coordination unknown").count(),
        1
    );
    assert!(!claude.to_string().contains("reconnect"), "{claude}");
}

fn route_key(checkout: &str) -> super::RouteKey {
    (
        "/r".into(),
        "github.com".into(),
        "o/r".into(),
        checkout.into(),
    )
}

#[test]
fn a_verified_route_is_resolved_once_and_a_failure_is_not_cached() {
    let memo = std::sync::Mutex::new(std::collections::HashMap::new());
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let check = |ok: bool| {
        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        ok
    };
    assert!(super::current_memo(&memo, route_key("/a"), || check(true)));
    assert!(super::current_memo(&memo, route_key("/a"), || check(true)));
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    // A different checkout is its own lookup.
    assert!(super::current_memo(&memo, route_key("/b"), || check(true)));
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    // A failure is looked up again, never replayed as a success or a failure.
    assert!(!super::current_memo(&memo, route_key("/c"), || check(
        false
    )));
    assert!(super::current_memo(&memo, route_key("/c"), || check(true)));
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 4);
}

#[test]
fn a_route_verified_longer_ago_than_the_hook_deadline_is_asked_again() {
    let memo = std::sync::Mutex::new(std::collections::HashMap::new());
    assert!(super::current_memo(&memo, route_key("/a"), || true));
    let slot = memo.lock().unwrap().values().next().unwrap().clone();
    *slot.lock().unwrap() =
        Some(std::time::Instant::now() - super::WATCHDOG_SESSION_START_LIMIT - MS(1));
    // The stale answer is not replayed, whichever way the new lookup goes.
    assert!(!super::current_memo(&memo, route_key("/a"), || false));
    assert!(super::current_memo(&memo, route_key("/a"), || true));
}
