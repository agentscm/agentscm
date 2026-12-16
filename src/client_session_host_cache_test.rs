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

#[test]
fn a_cached_foreign_host_is_still_refused() {
    let config = tempfile::tempdir().unwrap();
    let (me, file) = recorded(config.path(), "s-1");
    let mut record = route_record(&file).unwrap();
    record["name"] = json!("/Applications/Cursor.app/Contents/MacOS/Cursor");
    write_record(&file, &record).unwrap();
    let host = warm_host(config.path(), "s-1", me).unwrap();
    let versions = claude_versions();
    let name = hook_process_name(&host.name, versions.as_deref());
    let payload = json!({"cursor_version": "1", "conversation_id": "c"});
    assert_ne!(inherited_hook_agent(&payload, name, true), Some("claude"));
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
