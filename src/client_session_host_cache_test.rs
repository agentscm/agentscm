use super::*;

fn spawns() -> usize {
    PS_SPAWNS.with(std::cell::Cell::get)
}

/// A host record for this very process, as session start writes it.
fn recorded(config: &Path, session: &str) -> (u32, PathBuf) {
    let me = std::process::id();
    let host = Process {
        pid: me,
        started: "Mon Jan 1 00:00:00 2024".into(),
        name: "/opt/agent/claude".into(),
    };
    record_under(&directory(config), &host, session).unwrap();
    (me, directory(config).join(format!("{me}.{}", tag(session))))
}

#[test]
fn a_warm_hook_reads_its_host_without_ps() {
    let config = tempfile::tempdir().unwrap();
    let (me, _) = recorded(config.path(), "s-1");
    let before = spawns();
    let host = warm_host(config.path(), "s-1", me).expect("warm host");
    assert_eq!((host.pid, host.name.as_str()), (me, "/opt/agent/claude"));
    assert_eq!(host.started, "Mon Jan 1 00:00:00 2024");
    assert_eq!(spawns(), before);
}

#[test]
fn a_reused_pid_falls_back_to_ps() {
    let config = tempfile::tempdir().unwrap();
    let (me, file) = recorded(config.path(), "s-1");
    let mut record = route_record(&file).unwrap();
    record["raw_start"] = json!("1.1");
    write_record(&file, &record).unwrap();
    assert!(warm_host(config.path(), "s-1", me).is_none());
}

#[test]
fn an_old_record_without_the_field_falls_back_to_ps() {
    let config = tempfile::tempdir().unwrap();
    let (me, file) = recorded(config.path(), "s-1");
    let mut record = route_record(&file).unwrap();
    record.as_object_mut().unwrap().remove("raw_start");
    record.as_object_mut().unwrap().remove("name");
    write_record(&file, &record).unwrap();
    assert!(warm_host(config.path(), "s-1", me).is_none());
}

#[test]
fn another_sessions_host_is_not_borrowed() {
    let config = tempfile::tempdir().unwrap();
    let (me, _) = recorded(config.path(), "s-1");
    assert!(warm_host(config.path(), "s-2", me).is_none());
}

const SESSION: &str = "s-1";
const ISOLATED_HOOK: &str = "AGENTSCM_TEST_ISOLATED_HOOK";

/// Only the re-executed test enables the process-wide hook caches.
fn run_isolated_hook(test: &str, config: &Path) {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("client_session::client_session_host_cache_test::{test}"),
            "--nocapture",
        ])
        .env(ISOLATED_HOOK, "1")
        .env("XDG_CONFIG_HOME", config)
        .env_remove("CURSOR_VERSION")
        .env_remove("CURSOR_PROJECT_DIR")
        .env_remove("DEVIN_PROJECT_DIR")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed;"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn qualified_record(config: &Path, host: &Process) -> PathBuf {
    record_under(&directory(config), host, SESSION).unwrap();
    let file = directory(config).join(format!("{}.{}", host.pid, tag(SESSION)));
    let mut record = route_record(&file).unwrap();
    record["proof"] = json!({"qualified": true, "identity": host_fingerprint(host)});
    write_record(&file, &record).unwrap();
    file
}

#[test]
fn a_resumed_warm_hook_qualifies_without_ps() {
    if std::env::var_os(ISOLATED_HOOK).is_none() {
        let config = tempfile::tempdir().unwrap();
        let current = &read_table().unwrap()[&std::process::id()].1;
        qualified_record(config.path(), current);
        run_isolated_hook("a_resumed_warm_hook_qualifies_without_ps", config.path());
        return;
    }

    let config = crate::hub_cli::config_dir().unwrap();
    let start_sleep = || {
        std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap()
    };
    let mut exited = start_sleep();
    let mut live = start_sleep();
    let processes = read_table().unwrap();
    qualified_record(&config, &processes[&exited.id()].1);
    let live_file = qualified_record(&config, &processes[&live.id()].1);
    let current = &processes[&cheap_info(std::process::id()).unwrap().0].1;
    exited.kill().unwrap();
    exited.wait().unwrap();
    assert!(pid_is_absent(exited.id()));

    // Keep the printable start time identical to exercise PID reuse even within one second.
    let live_record = route_record(&live_file).unwrap();
    let mut reused_record = live_record.clone();
    reused_record["raw_start"] = json!("a previous process start");
    write_record(&live_file, &reused_record).unwrap();

    memoize_for_hook();
    let before = spawns();
    assert_eq!(
        qualified_host_in(&config, SESSION),
        Some(host_fingerprint(current))
    );
    assert_eq!(
        registration_host_for(&config, SESSION),
        Some(host_fingerprint(current))
    );
    assert_eq!(spawns(), before);

    // A versioned binary or a rewritten title changes the recorded name, not the process: the
    // matching pid and raw start keep it live, so two live hosts still refuse.
    let mut renamed_record = live_record.clone();
    renamed_record["name"] = json!("/opt/agent/agentscm-0.17.0+abc");
    write_record(&live_file, &renamed_record).unwrap();
    assert!(qualified_host_in(&config, SESSION).is_none());
    assert_eq!(spawns(), before);

    write_record(&live_file, &live_record).unwrap();
    assert!(qualified_host_in(&config, SESSION).is_none());
    assert_eq!(spawns(), before);

    let mut legacy_record = live_record;
    legacy_record.as_object_mut().unwrap().remove("raw_start");
    write_record(&live_file, &legacy_record).unwrap();
    assert!(qualified_host_in(&config, SESSION).is_none());
    assert_eq!(spawns(), before + 1);

    live.kill().unwrap();
    live.wait().unwrap();
}

#[test]
fn a_cached_cursor_host_is_detected_from_a_claude_payload() {
    if std::env::var_os(ISOLATED_HOOK).is_none() {
        let config = tempfile::tempdir().unwrap();
        let (_, file) = recorded(config.path(), SESSION);
        let mut record = route_record(&file).unwrap();
        record["name"] = json!("/opt/agent/cursor-agent");
        write_record(&file, &record).unwrap();
        run_isolated_hook(
            "a_cached_cursor_host_is_detected_from_a_claude_payload",
            config.path(),
        );
        return;
    }

    memoize_for_hook();
    let payload = json!({"session_id": SESSION, "hook_event_name": "PreToolUse"});
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    assert_eq!(
        runtime.block_on(hook_agent("claude", &payload)),
        Some("cursor")
    );
}

#[cfg(unix)]
#[test]
fn a_long_lived_process_sees_a_host_exit_after_an_earlier_read() {
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let pid = child.id();
    let process = table().unwrap().get(&pid).unwrap().1.clone();
    let host = host_fingerprint(&process);
    assert_eq!(observe_host(&host), HostObservation::Same);
    child.kill().unwrap();
    child.wait().unwrap();
    let before = spawns();
    assert_eq!(observe_host(&host), HostObservation::Exited);
    assert!(spawns() > before, "not memoized outside a hook");
}
