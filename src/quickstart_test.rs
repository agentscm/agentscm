use crate::client_setup::Agent;

use super::Live;

#[test]
fn live_line_reports_on_when_repo_connected_and_user_agents_installed() {
    let live = Live {
        hub: Some("http://h".into()),
        hub_up: true,
        repo: Some("acme/widgets".into()),
        agents: Vec::new(),
        installed: vec![Agent::Claude],
        wanted_agents: true,
        ..Default::default()
    };
    assert_eq!(
        live.line("agentscm"),
        "Live warnings: on (hub http://h, repo acme/widgets)"
    );
}

#[test]
fn live_line_reports_per_repo_auto_connect_when_new_hub_not_yet_connected() {
    let live = Live {
        hub: Some("http://new-hub".into()),
        hub_up: true,
        repo: None,
        agents: Vec::new(),
        installed: vec![Agent::Claude],
        wanted_agents: true,
        ..Default::default()
    };
    assert_eq!(
        live.line("agentscm"),
        "Live warnings: on for repositories on http://new-hub; each connects when an agent starts in it"
    );
}
