use serde_json::{Value, json};

use super::finish_exchange;

fn reported(cause: &str) -> Value {
    let mut out = Vec::new();
    let forwarded = Err(agentscm::Error::Invalid(cause.into()));
    assert!(
        finish_exchange(Some(json!(7)), forwarded, &mut out)
            .unwrap()
            .is_none()
    );
    serde_json::from_slice(&out).unwrap()
}

// A request that timed out reached the Hub, which may still apply it; only a failed connection is
// "unreachable" (#1227, #1231).
#[test]
fn a_timed_out_call_is_reported_as_a_timeout_not_an_unreachable_hub() {
    let timed_out = reported("request timed out");
    assert_eq!(timed_out["id"], 7);
    assert_eq!(timed_out["error"]["data"]["error"], "request_timeout");
    assert_eq!(timed_out["error"]["data"]["recovery"]["action"], "retry");

    for cause in ["could not connect", "request failed"] {
        let failed = reported(cause);
        assert_eq!(
            failed["error"]["data"]["error"], "hub_unreachable",
            "{cause}"
        );
        assert_eq!(failed["error"]["data"]["recovery"]["action"], "reconnect");
    }
}
