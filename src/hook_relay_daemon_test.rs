//! The daemon host's view of the relay: activity for idle exit and a drain that loses no call.
use super::*;
use serde_json::json;

fn address_in(scratch: &tempfile::TempDir, hub: &str) -> Address {
    let address = Address::new(scratch.path(), hub).unwrap();
    #[cfg(unix)]
    let address = Address {
        directory: scratch.path().join("relay"),
        ..address
    };
    address
}

fn request(session: &str) -> HookRequest {
    HookRequest {
        native: Some(crate::hub::cooperation::NativeMetadata {
            session: session.into(),
            incarnation: "synthetic-incarnation".into(),
        }),
        agent: "claude".into(),
        repo: Some("acme/widgets".into()),
        token: "synthetic-token".into(),
        root: None,
        checkout_id: None,
        client: None,
        auth_status: false,
        pickup: false,
        silent_mode: false,
        branch: None,
        report_completion: false,
        report: None,
        cli_version: None,
        body: b"{}".to_vec(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drain_finishes_accepted_calls_then_unbinds_and_activity_counts_sessions() {
    let hub = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    #[cfg(unix)]
    let scratch = tempfile::tempdir_in("/tmp").unwrap();
    #[cfg(not(unix))]
    let scratch = tempfile::tempdir().unwrap();
    let address = address_in(&scratch, &format!("http://{}", hub.local_addr().unwrap()));
    let (posted, mut seen) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = hub.accept().await.unwrap();
            let posted = posted.clone();
            tokio::spawn(async move {
                let mut bytes = Vec::new();
                let mut chunk = [0; 4096];
                while !bytes.ends_with(b"\r\n\r\n{}") {
                    let read = stream.read(&mut chunk).await.unwrap();
                    if read == 0 {
                        return;
                    }
                    bytes.extend_from_slice(&chunk[..read]);
                }
                let _ = posted.send(());
                // Slow enough that the drain starts while this call is in flight.
                tokio::time::sleep(Duration::from_millis(300)).await;
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                    .await
                    .unwrap();
            });
        }
    });
    let relay = Relay::spawn(address.clone());
    let activity = relay.activity();
    let deadline = || Instant::now() + Duration::from_secs(2);
    let first = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(reply) = try_forward(&address, &request("one"), deadline()).await {
                break reply;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(first, (200, json!({})));
    assert!(activity.owner());
    assert!(activity.idle_for() < Duration::from_secs(1));
    seen.recv().await.unwrap();
    let forward = address.clone();
    let in_flight =
        tokio::spawn(async move { try_forward(&forward, &request("two"), deadline()).await });
    seen.recv().await.unwrap();
    assert_eq!(activity.sessions(Duration::from_secs(60)), 2);
    relay.drain().await;
    assert_eq!(
        in_flight.await.unwrap().unwrap().unwrap(),
        (200, json!({})),
        "a call accepted before the drain must still be answered"
    );
    assert!(
        try_forward(&address, &request("three"), deadline())
            .await
            .is_none(),
        "a drained relay unbinds so hooks spawn a new daemon or go direct"
    );
    assert_eq!(activity.sessions(Duration::ZERO), 0);
}
