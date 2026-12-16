use serde_json::{Value, json};

use super::{exchange_error, finish_exchange, refuse};

fn reported(error: agentscm::Error) -> Value {
    let mut out = Vec::new();
    assert!(
        finish_exchange(Some(json!(7)), Err(error), &mut out)
            .unwrap()
            .is_none()
    );
    serde_json::from_slice(&out).unwrap()
}

fn class_and_message(reply: &Value) -> (&str, &str) {
    (
        reply["error"]["data"]["error"].as_str().unwrap(),
        reply["error"]["message"].as_str().unwrap(),
    )
}

// Only a failed connection is "unreachable"; the agent sees the cause (#1227).
#[test]
fn a_failed_connection_is_unreachable_and_names_its_cause() {
    let reply = reported(exchange_error("could not connect"));
    let (class, message) = class_and_message(&reply);
    assert_eq!(class, "hub_unreachable");
    assert!(message.contains("could not connect"), "{message}");
    assert_eq!(reply["error"]["data"]["recovery"]["action"], "reconnect");
}

// A request that timed out reached the Hub, which may still apply it (#1231).
#[test]
fn a_timed_out_call_is_a_timeout_naming_its_cause() {
    let reply = reported(exchange_error("timed out"));
    let (class, message) = class_and_message(&reply);
    assert_eq!(class, "request_timeout");
    assert!(message.contains("timed out"), "{message}");
    assert_eq!(reply["error"]["data"]["recovery"]["action"], "retry");
}

#[test]
fn another_failure_keeps_its_own_cause_and_is_not_unreachable() {
    for error in [
        exchange_error("failed"),
        agentscm::Error::Invalid("local: bad header".into()),
    ] {
        let reply = reported(error);
        let (class, message) = class_and_message(&reply);
        assert_ne!(class, "hub_unreachable", "{message}");
        if message.contains("failed") {
            // A dropped connection is worth retrying, unlike an unreadable reply.
            assert_eq!(class, "unavailable");
            assert_eq!(reply["error"]["data"]["retryable"], true);
        }
        assert!(
            message.contains("failed") || message.contains("local: bad header"),
            "{message}"
        );
    }
}

#[test]
fn a_routing_refusal_never_reads_as_an_unreachable_hub() {
    let mut out = Vec::new();
    refuse(Some(&json!(7)), "this checkout is not routed", &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(!text.contains("unreachable"), "{text}");
}
