use std::path::PathBuf;
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::client_control::{HarnessHealth, Server, TrafficLight, UnmonitoredRepo};
use crate::client_status::{
    BindingState, BindingStatus, ConnectionStatus, Coverage, CredentialKind, CredentialState,
    CredentialStatus, Health, HubCheck, Snapshot,
};
use crate::client_update::{ManualAttention, State as AutoUpdateState};

fn scratch_dir() -> tempfile::TempDir {
    #[cfg(unix)]
    {
        tempfile::tempdir_in("/tmp").unwrap()
    }
    #[cfg(not(unix))]
    {
        tempfile::tempdir().unwrap()
    }
}

fn synthetic_connection(repo: &str, hub: &str) -> ConnectionStatus {
    ConnectionStatus {
        root: PathBuf::from(format!("/repos/{repo}")),
        repository: repo.into(),
        hub: hub.into(),
        agents: vec!["claude".into()],
        binding: BindingStatus {
            state: BindingState::Current,
            generation: Some("gen-1".into()),
        },
        credential: CredentialStatus {
            kind: CredentialKind::Managed,
            state: CredentialState::Available,
            expires_at: Some(2_000_000_000),
        },
        hub_check: HubCheck::Skipped,
        health: Health::Authenticated,
        coverage: Coverage::Verified,
        recent_participation: Vec::new(),
        capture_mode: None,
        capture_mismatch: None,
        helper_issues: Vec::new(),
    }
}

fn synthetic_service(auto_update_enabled: bool) -> crate::client_service::Status {
    let au = AutoUpdateState {
        enabled: auto_update_enabled,
        ..Default::default()
    };
    crate::client_service::Status {
        managed_startup_supported: true,
        configured: true,
        desired_running: Some(true),
        running: true,
        invoked_version: std::borrow::Cow::Borrowed("0.17.0"),
        installed_version: Some("0.17.0".into()),
        running_version: Some("0.17.0".into()),
        update_pending: false,
        recovery_pending: false,
        stale_mcp_proxies: Some(Vec::new()),
        auto_update: Some(au),
        daemons: Vec::new(),
        pending_journal_items: Some(0),
    }
}

fn base_state() -> SentinelState {
    SentinelState {
        version: 1,
        generated_at: 10_000,
        traffic_light: TrafficLight::Protected,
        hub_checked: true,
        connection_count: 1,
        snapshot: Snapshot {
            version: 1,
            snapshot_at: 10_000,
            connections: vec![synthetic_connection("acme/api", "https://hub.acme.dev")],
        },
        service: Some(synthetic_service(true)),
        service_error: None,
        harnesses: vec![HarnessHealth {
            agent: "claude".into(),
            label: "Claude Code".into(),
            installed: true,
            user_scope_installed: true,
            configured_in_connections: true,
            wired: true,
            helper_issues: Vec::new(),
            manual_attention: Vec::new(),
        }],
        manual_attention: Vec::new(),
        action_reasons: Vec::new(),
        unmonitored_activity: Vec::new(),
        snoozed_until: None,
        snoozed: false,
    }
}

#[test]
fn resolve_control_address_prefers_active_resident_executable_over_current_exe() {
    let scratch = scratch_dir();
    let cfg = scratch.path().join("cfg");
    let resident_exe = scratch.path().join("agentscm-0.17.0");
    let bundle_exe = scratch.path().join("AgentSCM.app-agentscm");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(&resident_exe, b"resident-binary").unwrap();
    std::fs::write(&bundle_exe, b"bundle-binary").unwrap();

    let expected_resident = ControlAddress::for_config_and_exe(&cfg, &resident_exe);
    let expected_bundle = ControlAddress::for_config_and_exe(&cfg, &bundle_exe);
    assert_ne!(expected_resident.slot(), expected_bundle.slot());

    let resolved_with_resident =
        resolve_control_address_with(&cfg, Some(&resident_exe), &bundle_exe);
    assert_eq!(resolved_with_resident.slot(), expected_resident.slot());
    assert_eq!(
        resolved_with_resident.key_path(),
        expected_resident.key_path()
    );

    let resolved_fallback = resolve_control_address_with(&cfg, None, &bundle_exe);
    assert_eq!(resolved_fallback.slot(), expected_bundle.slot());
}

#[test]
fn menu_model_protected_state_shows_green_header_ready_harness_and_hub_url() {
    let model = build_menu_model(&TraySnapshot::Connected(Box::new(base_state())), 10_000);
    assert_eq!(model.badge, TrayBadge::Protected);
    assert!(model.tooltip.contains("Protected"));
    assert!(model.entries.contains(&MenuEntry::Header {
        title: "Protected".into(),
        subtitle: Some("1 repo connected".into()),
    }));
    assert!(
        model
            .entries
            .contains(&MenuEntry::Label("Claude Code: Ready ✓".into()))
    );
    assert!(model.entries.contains(&MenuEntry::Action {
        title: "Snooze 30m".into(),
        action: MenuAction::Snooze { minutes: 30 },
        checked: false,
    }));
    assert!(model.entries.contains(&MenuEntry::Action {
        title: "Auto-Update: On".into(),
        action: MenuAction::SetAutoUpdate { enabled: false },
        checked: true,
    }));
    assert!(model.entries.contains(&MenuEntry::Action {
        title: "Open Hub in Browser".into(),
        action: MenuAction::OpenHub {
            url: "https://hub.acme.dev".into(),
        },
        checked: false,
    }));
    assert!(!model.entries.iter().any(|e| matches!(
        e,
        MenuEntry::Action {
            action: MenuAction::CopyText(_),
            ..
        }
    )));
}

#[test]
fn menu_model_action_needed_surfaces_unwired_harness_codex_copy_hooks_and_auto_update_off() {
    let codex_attn = ManualAttention {
        agent: "codex".into(),
        kind: "hooks".into(),
        summary: "Run /hooks once in Codex".into(),
        action: "/hooks".into(),
        recorded_at: Some(10_000),
    };
    let mut state = base_state();
    state.traffic_light = TrafficLight::ActionNeeded;
    state.connection_count = 2;
    state.service = Some(synthetic_service(false));
    state.harnesses = vec![
        HarnessHealth {
            agent: "cursor".into(),
            label: "Cursor".into(),
            installed: true,
            user_scope_installed: false,
            configured_in_connections: false,
            wired: false,
            helper_issues: Vec::new(),
            manual_attention: Vec::new(),
        },
        HarnessHealth {
            agent: "codex".into(),
            label: "Codex".into(),
            installed: true,
            user_scope_installed: true,
            configured_in_connections: true,
            wired: true,
            helper_issues: Vec::new(),
            manual_attention: vec![codex_attn.clone()],
        },
    ];
    state.manual_attention = vec![codex_attn];

    let model = build_menu_model(&TraySnapshot::Connected(Box::new(state)), 10_000);
    assert_eq!(model.badge, TrayBadge::ActionNeeded);
    assert!(model.entries.contains(&MenuEntry::Header {
        title: "Action Needed".into(),
        subtitle: Some("2 repos connected".into()),
    }));
    assert!(
        model
            .entries
            .contains(&MenuEntry::Label("Cursor: Action needed ⚠".into()))
    );
    assert!(
        model
            .entries
            .contains(&MenuEntry::Label("Codex: Run /hooks once ⚠".into()))
    );
    assert!(model.entries.contains(&MenuEntry::Action {
        title: "Copy /hooks".into(),
        action: MenuAction::CopyText("/hooks".into()),
        checked: false,
    }));
    assert!(model.entries.contains(&MenuEntry::Action {
        title: "Auto-Update: Off".into(),
        action: MenuAction::SetAutoUpdate { enabled: true },
        checked: false,
    }));
}

#[test]
fn menu_model_unmonitored_activity_lists_dirty_repos_and_truncates_large_lists() {
    let mut state = base_state();
    state.traffic_light = TrafficLight::UnmonitoredActivity;
    state.unmonitored_activity = (0..10)
        .map(|i| UnmonitoredRepo {
            root: PathBuf::from(format!("/repos/r{i}")),
            repository: format!("acme/repo-{i}"),
            branch: None,
            dirty_paths: if i == 0 {
                vec!["src/lib.rs".into()]
            } else {
                vec!["a.rs".into(), "b.rs".into(), "c.rs".into()]
            },
        })
        .collect();

    let model = build_menu_model(&TraySnapshot::Connected(Box::new(state)), 10_000);
    assert_eq!(model.badge, TrayBadge::UnmonitoredActivity);
    assert!(
        model
            .entries
            .contains(&MenuEntry::Label("Unmonitored Activity (10)".into()))
    );
    assert!(
        model
            .entries
            .contains(&MenuEntry::Label("  acme/repo-0 — 1 dirty file".into()))
    );
    assert!(
        model
            .entries
            .contains(&MenuEntry::Label("  acme/repo-1 — 3 dirty files".into()))
    );
    assert!(
        model
            .entries
            .contains(&MenuEntry::Label("  +2 more".into()))
    );
}

#[test]
fn menu_model_snoozed_overrides_badge_and_switches_to_resume_action() {
    let mut state = base_state();
    state.traffic_light = TrafficLight::ActionNeeded;
    state.snoozed = true;
    state.snoozed_until = Some(10_000 + 25 * 60);

    let model = build_menu_model(&TraySnapshot::Connected(Box::new(state)), 10_000);
    assert_eq!(model.badge, TrayBadge::Snoozed);
    assert!(model.entries.contains(&MenuEntry::Header {
        title: "Action Needed".into(),
        subtitle: Some("1 repo connected · Snoozed (25m left)".into()),
    }));
    assert!(model.entries.contains(&MenuEntry::Action {
        title: "Resume".into(),
        action: MenuAction::Snooze { minutes: 0 },
        checked: false,
    }));
    assert!(!model.entries.iter().any(|e| matches!(
        e,
        MenuEntry::Action {
            action: MenuAction::Snooze { minutes: 30 },
            ..
        }
    )));
}

#[test]
fn menu_model_starting_and_offline_states_offer_connect_and_fallback_hub() {
    let starting = build_menu_model(&TraySnapshot::Starting, 10_000);
    assert_eq!(starting.badge, TrayBadge::Starting);
    assert!(starting.entries.contains(&MenuEntry::Action {
        title: "Refresh Status".into(),
        action: MenuAction::Refresh,
        checked: false,
    }));

    let offline = build_menu_model(&TraySnapshot::Offline("socket refused".into()), 10_000);
    assert_eq!(offline.badge, TrayBadge::Offline);
    assert!(offline.entries.contains(&MenuEntry::Header {
        title: "Service Offline".into(),
        subtitle: Some("socket refused".into()),
    }));
    assert!(offline.entries.contains(&MenuEntry::Action {
        title: "Start Service / Connect".into(),
        action: MenuAction::StartService,
        checked: false,
    }));
    assert!(offline.entries.contains(&MenuEntry::Action {
        title: "Open Hub in Browser".into(),
        action: MenuAction::OpenHub {
            url: "https://app.agentscm.ai".into(),
        },
        checked: false,
    }));
}

#[test]
fn primary_hub_url_enforces_check_base_url_and_allows_https_or_loopback() {
    let mut state = base_state();
    state.snapshot.connections = vec![
        synthetic_connection("acme/bad1", "javascript:alert(1)"),
        synthetic_connection("acme/bad2", "file:///etc/passwd"),
        synthetic_connection("acme/bad3", "http://evil.example"),
        synthetic_connection("acme/bad4", "https://user:pass@hub.acme.dev"),
        synthetic_connection("acme/bad5", "https://hub.acme.dev?token=secret"),
        synthetic_connection("acme/bad6", "https://hub.acme.dev#frag"),
        synthetic_connection("acme/bad7", "https://hub.acme.dev/with space"),
    ];
    assert_eq!(primary_hub_url(Some(&state)), "https://app.agentscm.ai");

    assert_eq!(
        validate_hub_url("http://127.0.0.1:8080/"),
        Some("http://127.0.0.1:8080".into())
    );
    assert_eq!(
        validate_hub_url("http://[::1]:8080"),
        Some("http://[::1]:8080".into())
    );
    assert_eq!(validate_hub_url("http://10.0.0.1:8080"), None);

    state.snapshot.connections.push(synthetic_connection(
        "acme/good",
        "https://dogfood.agentscm.dev/",
    ));
    assert_eq!(
        primary_hub_url(Some(&state)),
        "https://dogfood.agentscm.dev"
    );
}

#[test]
fn route_open_url_restricts_to_popup_and_connect_without_whitespace_or_control() {
    assert_eq!(route_open_url("agentscm://reopen"), UriRoute::PopupMenu);
    assert_eq!(route_open_url("AGENTSCM://popup?x=1"), UriRoute::PopupMenu);
    assert_eq!(route_open_url("agentscm://menu"), UriRoute::PopupMenu);
    assert_eq!(
        route_open_url("agentscm://connect?hub=https://hub.acme.dev"),
        UriRoute::ForwardCli("agentscm://connect?hub=https://hub.acme.dev".into())
    );
    // Unknown hosts, whitespace, control chars, non-agentscm schemes, and oversized URLs are ignored.
    assert_eq!(
        route_open_url("agentscm://arbitrary?foo=bar"),
        UriRoute::Ignored
    );
    assert_eq!(
        route_open_url("agentscm://connect?hub=https://hub.acme.dev with space"),
        UriRoute::Ignored
    );
    assert_eq!(
        route_open_url("agentscm://connect?hub=https://hub.acme.dev\n"),
        UriRoute::ForwardCli("agentscm://connect?hub=https://hub.acme.dev".into())
    );
    assert_eq!(
        route_open_url("agentscm://connect?hub=bad\x07bell"),
        UriRoute::Ignored
    );
    assert_eq!(route_open_url("https://app.agentscm.ai"), UriRoute::Ignored);
    assert_eq!(route_open_url(""), UriRoute::Ignored);
    assert_eq!(route_open_url("agentscm://connect\0url"), UriRoute::Ignored);
    let huge = format!("agentscm://connect?d={}", "a".repeat(5000));
    assert_eq!(route_open_url(&huge), UriRoute::Ignored);
}

#[tokio::test]
async fn reopen_notifies_tray_popup_socket_and_control_ipc_when_sentinel_is_running() {
    let scratch = scratch_dir();
    let cfg = scratch.path().join("cfg");
    let exe = scratch.path().join("agentscm-test");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(&exe, b"binary").unwrap();

    #[cfg(unix)]
    let address = ControlAddress::for_config_and_exe(&cfg, &exe).with_socket_dir(cfg.join("sock"));
    #[cfg(not(unix))]
    let address = ControlAddress::for_config_and_exe(&cfg, &exe);

    let server = Server::bind(address.clone())
        .await
        .expect("bind control server")
        .expect("server bound");

    let lock_path = tray_lock_path(&cfg);
    let socket_path = tray_socket_path(&cfg);

    #[cfg(unix)]
    let popup_hits = Arc::new(AtomicUsize::new(0));
    #[cfg(unix)]
    let listener = {
        let hits = popup_hits.clone();
        TrayPopupListener::bind(
            &lock_path,
            &socket_path,
            &tokio::runtime::Handle::current(),
            Arc::new(move || {
                hits.fetch_add(1, Ordering::AcqRel);
            }),
        )
        .expect("bind tray popup listener")
        .expect("tray lock available")
    };
    #[cfg(not(unix))]
    let listener = try_acquire_tray_lock(&lock_path)
        .expect("acquire lock")
        .expect("lock available");

    let first = handle_reopen(&address, &lock_path, &socket_path)
        .await
        .expect("first reopen");
    assert_eq!(
        first,
        ReopenOutcome::SignaledRunning {
            tray_notified: cfg!(unix),
            pending_count: 1,
        }
    );
    assert_eq!(server.popup_count(), 1);
    #[cfg(unix)]
    assert_eq!(popup_hits.load(Ordering::Acquire), 1);

    let second = handle_reopen(&address, &lock_path, &socket_path)
        .await
        .expect("second reopen");
    assert_eq!(
        second,
        ReopenOutcome::SignaledRunning {
            tray_notified: cfg!(unix),
            pending_count: 2,
        }
    );
    assert_eq!(server.popup_count(), 2);
    #[cfg(unix)]
    assert_eq!(popup_hits.load(Ordering::Acquire), 2);

    // Drop the listener/lock to simulate no running Sentinel -> should launch and pop.
    drop(listener);
    #[cfg(unix)]
    assert!(!socket_path.exists());
    let launch = handle_reopen(&address, &lock_path, &socket_path)
        .await
        .expect("reopen without running sentinel");
    assert_eq!(launch, ReopenOutcome::LaunchAndPopup);
    assert_eq!(server.popup_count(), 2);

    server.stop().await;
}
