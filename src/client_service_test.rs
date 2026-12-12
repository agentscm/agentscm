use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;

#[test]
fn concurrent_atomic_replace_and_unlink_never_reports_permission_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("running.json");
    let make_record = |pid: u32| Running {
        schema: SCHEMA,
        generation: "a".repeat(32),
        executable: PathBuf::from("/opt/agentscm-0.15.0"),
        version: "0.15.0".into(),
        pid,
    };
    write(&path, &make_record(1)).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let writer_stop = Arc::clone(&stop);
    let writer_path = path.clone();
    let writer = std::thread::spawn(move || {
        let mut pid = 2_u32;
        while !writer_stop.load(Ordering::Relaxed) {
            write(&writer_path, &make_record(pid)).unwrap();
            if pid.is_multiple_of(5) {
                let _ = std::fs::remove_file(&writer_path);
            }
            pid = pid.wrapping_add(1).max(2);
        }
    });

    for _ in 0..1000 {
        match read::<Running>(&path) {
            Ok(Some(record)) => assert_eq!(record.schema, SCHEMA),
            Ok(None) => {}
            Err(error) => {
                let text = error.to_string();
                assert!(
                    text.contains("replaced while reading"),
                    "unexpected error during concurrent replace/unlink: {text}"
                );
            }
        }
    }

    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
}

#[test]
fn hardlinked_record_is_still_rejected_as_permissions_or_ownership_changed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("running.json");
    let link = dir.path().join("running.hardlink");
    write(
        &path,
        &Running {
            schema: SCHEMA,
            generation: "b".repeat(32),
            executable: PathBuf::from("/opt/agentscm-0.15.0"),
            version: "0.15.0".into(),
            pid: 42,
        },
    )
    .unwrap();
    std::fs::hard_link(&path, &link).unwrap();

    let Err(err) = read::<Running>(&path) else {
        panic!("expected hardlinked record to be rejected");
    };
    assert!(
        err.to_string()
            .contains("resident record permissions or ownership changed"),
        "{err}"
    );
}

#[test]
fn error_detail_avoids_double_invalid_prefix() {
    let inner = invalid("resident record permissions or ownership changed");
    let wrapped = Error::Invalid(format!(
        "{}; previous resident state restored",
        error_detail(&inner)
    ));
    assert_eq!(
        wrapped.to_string(),
        "invalid: resident record permissions or ownership changed; previous resident state restored"
    );
}
