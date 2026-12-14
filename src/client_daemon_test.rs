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

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn decode_nul(buf: &[u16]) -> String {
    assert_eq!(buf.last(), Some(&0));
    String::from_utf16(&buf[..buf.len() - 1]).unwrap()
}

#[test]
fn windows_command_line_quotes_spaced_exe_and_rejects_unsafe_inputs() {
    let cmd = windows_daemon_command_line(
        &wide(r"C:\Users\Jane Doe\.agentscm\bin\agentscm.exe"),
        "http://127.0.0.1:55717",
    )
    .unwrap();
    assert_eq!(
        decode_nul(&cmd),
        r#""C:\Users\Jane Doe\.agentscm\bin\agentscm.exe" --no-telemetry client run --on-demand "http://127.0.0.1:55717""#
    );
    assert!(windows_daemon_command_line(&[], "http://127.0.0.1:1").is_none());
    assert!(windows_daemon_command_line(&wide(r"C:\bin\"), "http://127.0.0.1:1").is_none());
    assert!(windows_daemon_command_line(&wide(r#"C:\bad"exe"#), "http://127.0.0.1:1").is_none());
    assert!(windows_daemon_command_line(&[65, 0, 66], "http://127.0.0.1:1").is_none());
    assert!(windows_daemon_command_line(&wide(r"C:\a.exe"), "http://127.0.0.1:1 x").is_none());
    assert!(windows_daemon_command_line(&wide(r"C:\a.exe"), r#"http://127.0.0.1/"x"#).is_none());
}

#[test]
fn windows_cwd_strips_verbatim_drive_and_unc_prefixes() {
    assert_eq!(
        decode_nul(&windows_cwd_wide(&wide(r"\\?\C:\Users\Jane Doe")).unwrap()),
        r"C:\Users\Jane Doe"
    );
    assert_eq!(
        decode_nul(&windows_cwd_wide(&wide(r"\\?\UNC\files\homes\jane")).unwrap()),
        r"\\files\homes\jane"
    );
    assert_eq!(
        decode_nul(&windows_cwd_wide(&wide(r"C:\Users\Jane")).unwrap()),
        r"C:\Users\Jane"
    );
    assert!(windows_cwd_wide(&[]).is_none());
    assert!(windows_cwd_wide(&[67, 0]).is_none());
}

#[test]
fn windows_cwd_keeps_verbatim_paths_that_normalization_would_change() {
    // `\\?\C:\Users\Alice.` names its own directory; `C:\Users\Alice.` resolves to `C:\Users\Alice`.
    for path in [
        r"\\?\C:\Users\Alice.",
        r"\\?\C:\Users\Alice ",
        r"\\?\C:\Users\.\Alice",
        r"\\?\C:\Users\..\Alice",
        r"\\?\C:\Users\\Alice",
        r"\\?\C:\Users/Alice",
        r"\\?\C:/Users",
        r"\\?\UNC\files\homes\jane.",
        r"\\?\UNC\files",
        r"\\?\UNC\files\",
        r"\\?\UNC\",
        r"\\?\GLOBALROOT\Device\X",
    ] {
        assert!(windows_cwd_wide(&wide(path)).is_none(), "{path}");
    }
    assert_eq!(
        decode_nul(&windows_cwd_wide(&wide(r"\\?\C:\Users\Jane\")).unwrap()),
        r"C:\Users\Jane\"
    );
    assert_eq!(
        decode_nul(&windows_cwd_wide(&wide(r"\\?\C:\")).unwrap()),
        r"C:\"
    );
}
