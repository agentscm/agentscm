use super::*;

#[test]
fn detects_client_mcp_command_lines() {
    for matching in [
        "/Users/example/.agentscm/bin/agentscm client mcp",
        "/Users/example/.agentscm/bin/agentscm --no-telemetry client mcp",
        "/Users/example/.agentscm/bin/agentscm --no-telemetry client mcp --root .",
        "/Users/example/.agentscm/bin/agentscm --data-dir /tmp/data client mcp",
        "/Users/example/.agentscm/bin/agentscm --data-dir=/tmp/data client mcp",
        "/Users/example/.agentscm/bin/agentscm --data-dir '/tmp/data dir' --no-telemetry client mcp",
        "/Users/First Last/.agentscm/bin/agentscm-0.12.1 client mcp --root /repo",
        "'/Users/First Last/.agentscm/bin/agentscm' --no-telemetry client mcp",
        "agentscm.exe client mcp",
    ] {
        assert!(
            is_client_mcp_command(matching),
            "expected match: {matching}"
        );
    }
    for non_matching in [
        "/Users/example/.agentscm/bin/agentscm --no-telemetry client run",
        "/Users/example/.agentscm/bin/agentscm --no-telemetry client status",
        "/Users/example/.agentscm/bin/agentscm hook claude --client-connection",
        "/Users/example/.agentscm/bin/agentscm client mcp-status",
        "grep client mcp",
        "sh -c 'agentscm client mcp'",
        "sh -c /Users/example/.agentscm/bin/agentscm client mcp",
        "/Users/example/.agentscm/bin/agentscm-0.12.0 serve --note /Users/example/.agentscm/bin/agentscm client mcp",
        "/Users/example/.agentscm/bin/agentscm-0.12.0 hook generic rel/agentscm client mcp",
    ] {
        assert!(
            !is_client_mcp_command(non_matching),
            "unexpected match: {non_matching}"
        );
    }
}

#[test]
fn compares_proxy_and_installed_semver_precedence() {
    assert!(is_older_version("0.12.1", "0.13.0"));
    assert!(is_older_version("0.12.1+5121a40c36ec", "0.13.0"));
    assert!(is_older_version("0.13.0-alpha.1", "0.13.0"));
    assert!(!is_older_version("0.13.0", "0.13.0"));
    assert!(!is_older_version("0.13.0+abc123", "0.13.0"));
    assert!(!is_older_version("0.14.0", "0.13.0"));
    assert!(!is_older_version("0.13.0+dev", "0.13.0+abc123"));
    assert!(!is_older_version("not-semver", "0.13.0"));
    assert!(!is_older_version("0.12.1", "not-semver"));
}

#[test]
fn correlates_proxy_ancestors_to_single_recorded_session() {
    let dir = tempfile::tempdir().unwrap();
    let host_dir = directory(dir.path());
    let host_one = Process {
        pid: 100,
        started: "Thu Dec 10 09:00:00 2026".into(),
        name: "claude".into(),
    };
    let host_two = Process {
        pid: 200,
        started: "Thu Dec 10 09:05:00 2026".into(),
        name: "codex".into(),
    };
    record_under(&host_dir, &host_one, "session-one").unwrap();
    record_under(&host_dir, &host_two, "session-two-a").unwrap();
    record_under(&host_dir, &host_two, "session-two-b").unwrap();

    let all = records(&host_dir);
    let table = complete_table(
        "100 1 Thu Dec 10 09:00:00 2026 /usr/bin/claude\n\
         101 100 Thu Dec 10 09:01:00 2026 /home/u/.agentscm/bin/agentscm client mcp\n\
         200 1 Thu Dec 10 09:05:00 2026 /usr/bin/codex\n\
         201 200 Thu Dec 10 09:06:00 2026 /home/u/.agentscm/bin/agentscm client mcp\n\
         301 1 Thu Dec 10 09:10:00 2026 /home/u/.agentscm/bin/agentscm client mcp\n",
    )
    .unwrap();

    assert_eq!(
        recorded_in(&all, &chain(&table, 101), None),
        Recorded::One("session-one".into())
    );
    assert_eq!(
        recorded_in(&all, &chain(&table, 201), None),
        Recorded::Several
    );
    assert_eq!(recorded_in(&all, &chain(&table, 301), None), Recorded::None);
}

#[test]
fn extracts_version_from_installed_binary_names() {
    use crate::client_service::version_from_binary_name;
    let exe_suffix = std::env::consts::EXE_SUFFIX;
    assert_eq!(
        version_from_binary_name(Path::new(&format!(
            "/home/u/.agentscm/bin/agentscm-0.13.0{exe_suffix}"
        ))),
        Some("0.13.0".into())
    );
    assert_eq!(
        version_from_binary_name(Path::new(&format!(
            "/home/u/.agentscm/bin/agentscm-0.12.1+5121a40c36ec{exe_suffix}"
        ))),
        Some("0.12.1+5121a40c36ec".into())
    );
    assert_eq!(version_from_binary_name(Path::new("agentscm")), None);
    assert_eq!(version_from_binary_name(Path::new("agentscm-")), None);
    assert_eq!(
        version_from_binary_name(Path::new("agentscm-bad\nver")),
        None
    );
}

#[cfg(unix)]
#[test]
fn formats_stale_mcp_context_note_with_sanitization_and_cap() {
    use crate::client_service::StaleMcpProxy;
    use crate::hook_cli::stale_mcp_context_note;

    assert_eq!(stale_mcp_context_note("0.13.0", &[], Some("s1")), None);

    let sample = vec![
        StaleMcpProxy {
            pid: 10,
            session: Some("s1".into()),
            running_version: "0.12.1".into(),
        },
        StaleMcpProxy {
            pid: 20,
            session: Some("s2".into()),
            running_version: "0.12.0".into(),
        },
        StaleMcpProxy {
            pid: 30,
            session: None,
            running_version: "0.11.0".into(),
        },
        StaleMcpProxy {
            pid: 40,
            session: Some("bad\nsession".into()),
            running_version: "0.10.0".into(),
        },
    ];
    let note = stale_mcp_context_note("0.13.0", &sample, Some("s1")).unwrap();
    assert!(note.contains("installed v0.13.0"), "{note}");
    assert!(
        note.contains("this session \"s1\" (pid 10, v0.12.1)"),
        "{note}"
    );
    assert!(note.contains("session \"s2\" (pid 20, v0.12.0)"), "{note}");
    assert!(note.contains("pid 30 (v0.11.0, session unknown)"), "{note}");
    assert!(note.contains("pid 40 (v0.10.0, session unknown)"), "{note}");
    assert!(!note.contains("bad\nsession"), "{note}");

    let many: Vec<StaleMcpProxy> = (1..=7)
        .map(|pid| StaleMcpProxy {
            pid,
            session: Some(format!("s{pid}")),
            running_version: "0.12.0".into(),
        })
        .collect();
    let capped = stale_mcp_context_note("0.13.0", &many, None).unwrap();
    assert!(capped.contains("pid 5"), "{capped}");
    assert!(!capped.contains("pid 6"), "{capped}");
    assert!(capped.ends_with("; +2 more. Fully quit and reopen affected agents so MCP matches the installed binary (see `agentscm client service status`)."), "{capped}");

    let prioritized = stale_mcp_context_note("0.13.0", &many, Some("s7")).unwrap();
    assert!(
        prioritized.contains("installed v0.13.0: this session \"s7\" (pid 7, v0.12.0);"),
        "{prioritized}"
    );
    assert!(!prioritized.contains("pid 5"), "{prioritized}");
}

#[cfg(unix)]
#[test]
fn stale_mcp_proxies_returns_none_when_uninstalled_or_invalid_semver() {
    let temp = tempfile::tempdir().unwrap();
    assert_eq!(stale_mcp_proxies(temp.path(), temp.path(), "0.13.0"), None);
    assert_eq!(
        stale_mcp_proxies(temp.path(), temp.path(), "not-semver"),
        None
    );
}

#[cfg(unix)]
#[test]
fn live_mcp_proxy_executables_with_collects_only_other_proxies_in_bin_dir() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");

    let table = complete_table(
        "100 1 Thu Dec 10 09:00:00 2026 /home/u/.agentscm/bin/agentscm client mcp\n\
         101 1 Thu Dec 10 09:01:00 2026 /home/u/.agentscm/bin/agentscm-0.11.0 --no-telemetry client mcp --root /repo\n\
         102 1 Thu Dec 10 09:02:00 2026 /home/u/.agentscm/bin/agentscm client mcp\n\
         103 1 Thu Dec 10 09:03:00 2026 /home/u/.agentscm/bin/agentscm --no-telemetry client run\n\
         104 1 Thu Dec 10 09:04:00 2026 /opt/custom/agentscm client mcp\n",
    )
    .unwrap();

    // No install bin dir yet -> empty set.
    assert!(
        live_mcp_proxy_executables_with(&home, 102, &table, |_| None).is_empty(),
        "missing bin dir should return empty set"
    );

    let bin_dir = crate::quickstart::binary::bin_dir(&home);
    std::fs::create_dir_all(&bin_dir).unwrap();
    let current_exe = bin_dir.join("agentscm-0.14.0");
    let older_exe = bin_dir.join("agentscm-0.11.0");
    let self_exe = bin_dir.join("agentscm-0.13.0");
    let outside_dir = temp.path().join("outside");
    std::fs::create_dir_all(&outside_dir).unwrap();
    let outside_exe = outside_dir.join("agentscm-0.12.0");
    for file in [&current_exe, &older_exe, &self_exe, &outside_exe] {
        std::fs::write(file, b"bin").unwrap();
    }

    let live = live_mcp_proxy_executables_with(&home, 102, &table, |pid| match pid {
        100 => Some(current_exe.clone()),
        101 => Some(older_exe.clone()),
        102 => Some(self_exe.clone()),
        103 => Some(current_exe.clone()),
        104 => Some(outside_exe.clone()),
        _ => None,
    });

    let expected = std::collections::BTreeSet::from([
        current_exe.canonicalize().unwrap(),
        older_exe.canonicalize().unwrap(),
    ]);
    assert_eq!(live, expected);
}

#[cfg(unix)]
#[test]
fn a_shim_whose_server_runs_the_installed_version_is_not_stale() {
    let table = complete_table(
        "100 1 Thu Dec 10 09:00:00 2026 /home/u/.agentscm/bin/agentscm-0.11.0 client mcp\n\
         101 100 Thu Dec 10 09:01:00 2026 /home/u/.agentscm/bin/agentscm client mcp --direct\n\
         200 1 Thu Dec 10 09:02:00 2026 /home/u/.agentscm/bin/agentscm-0.11.0 client mcp\n\
         201 200 Thu Dec 10 09:03:00 2026 /home/u/.agentscm/bin/agentscm-0.11.0 client mcp --direct\n\
         300 1 Thu Dec 10 09:04:00 2026 /home/u/.agentscm/bin/agentscm-0.11.0 client mcp\n",
    )
    .unwrap();
    let exe = |pid| {
        Some(PathBuf::from(match pid {
            101 => "/home/u/.agentscm/bin/agentscm-0.14.0",
            _ => "/home/u/.agentscm/bin/agentscm-0.11.0",
        }))
    };
    assert!(reloads_current_server(&table, 100, "0.14.0", exe));
    assert!(
        !reloads_current_server(&table, 200, "0.14.0", exe),
        "its server has not reloaded yet"
    );
    assert!(
        !reloads_current_server(&table, 300, "0.14.0", exe),
        "an older proxy with no server child"
    );
}
