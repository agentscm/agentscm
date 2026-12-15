use std::time::Duration;

use super::{POOL_IDLE_TIMEOUT, TCP_KEEPALIVE, client};

#[test]
fn forge_http_client_sets_bounded_idle_timeout_and_tcp_keepalive() {
    assert!(POOL_IDLE_TIMEOUT > Duration::ZERO);
    assert!(POOL_IDLE_TIMEOUT <= Duration::from_secs(60));
    assert!(TCP_KEEPALIVE > Duration::ZERO);
    assert!(TCP_KEEPALIVE <= Duration::from_secs(60));
    assert!(client().is_ok());
}
