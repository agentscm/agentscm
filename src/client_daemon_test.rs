use super::*;

#[test]
fn idle_exit_waits_for_quiet_hooks_and_an_empty_owned_journal() {
    let quiet = IDLE + Duration::from_secs(1);
    assert!(!idle_exit(true, Duration::from_secs(1), Some(0)));
    assert!(!idle_exit(true, quiet - Duration::from_secs(2), Some(0)));
    assert!(idle_exit(true, quiet, Some(0)));
    assert!(
        !idle_exit(true, quiet, Some(1)),
        "pending reports keep it running"
    );
    assert!(
        !idle_exit(true, quiet, None),
        "an unreadable journal keeps it running"
    );
    assert!(!idle_exit(false, Duration::from_secs(1), Some(1)));
    assert!(
        idle_exit(false, STANDBY, Some(1)),
        "a standby leaves the socket to its owner"
    );
}

#[test]
fn superseded_when_binding_binary_or_installed_version_moves() {
    let ours = env!("AGENTSCM_INSTALL_VERSION");
    assert!(!superseded("key", Some("key"), None));
    assert!(!superseded("key", Some("key"), Some(ours)));
    assert!(superseded("key", Some("other"), None));
    assert!(
        superseded("key", None, None),
        "an unreadable binary or binding"
    );
    assert!(superseded("key", Some("key"), Some("0.0.0-elsewhere")));
}
