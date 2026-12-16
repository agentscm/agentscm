use std::sync::Arc;
use std::time::Duration;

use super::rows_by;
use crate::hub::{HubError, HubState, store};

fn state() -> (tempfile::TempDir, HubState) {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}", dir.path().join("hub.sqlite").display());
    let objects = Arc::new(crate::backend::LocalBackend::open(dir.path().join("o")).unwrap());
    (dir, HubState::new(store::open(&url).unwrap(), objects))
}

#[tokio::test]
async fn a_row_still_being_read_at_the_deadline_is_left_behind() {
    let (_dir, state) = state();
    let (entered, saw) = std::sync::mpsc::channel();
    let (release, hold) = std::sync::mpsc::channel::<()>();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    let (rows, late) = rows_by(&state, deadline, vec![1, 2, 3], move |n| {
        if n == 2 {
            entered.send(()).unwrap();
            // Held until the test has its answer, so the answer cannot have waited for this row.
            let _ = hold.recv();
        }
        Ok(n)
    })
    .await
    .ok()
    .unwrap();
    saw.try_recv().expect("the second row never started");
    assert_eq!(rows, vec![1]);
    assert_eq!(late, 2);
    drop(release);
}

#[tokio::test]
async fn a_past_deadline_builds_nothing() {
    let (_dir, state) = state();
    let deadline = tokio::time::Instant::now() - Duration::from_secs(1);
    let (rows, late) = rows_by(&state, deadline, vec![1, 2, 3], Ok)
        .await
        .ok()
        .unwrap();
    assert!(rows.is_empty());
    assert_eq!(late, 3);
}

#[tokio::test]
async fn a_far_deadline_builds_every_item_in_order() {
    let (_dir, state) = state();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3600);
    let (rows, late) = rows_by(&state, deadline, vec![1, 2, 3], |n| Ok(n * 10))
        .await
        .ok()
        .unwrap();
    assert_eq!(rows, vec![10, 20, 30]);
    assert_eq!(late, 0);
}

#[tokio::test]
async fn a_build_error_fails_the_whole_list() {
    let (_dir, state) = state();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3600);
    let result = rows_by(&state, deadline, vec![1, 2, 3], |n| {
        if n == 2 {
            Err(HubError::Unavailable("store".into()))
        } else {
            Ok(n)
        }
    })
    .await;
    assert!(result.is_err());
}
