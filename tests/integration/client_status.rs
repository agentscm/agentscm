#![cfg(unix)]

use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn repo(parent: &Path, name: &str) -> std::path::PathBuf {
    let root = parent.join(name);
    std::fs::create_dir(&root).unwrap();
    git(&root, &["init", "--quiet"]);
    git(
        &root,
        &[
            "remote",
            "add",
            "origin",
            &format!("https://github.com/acme/{name}.git"),
        ],
    );
    root.canonicalize().unwrap()
}

fn run(config: &Path, root: Option<&Path>, check: bool) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_agentscm"));
    command.args(["client", "status", "--json"]);
    if check {
        command.arg("--check");
    } else {
        command.arg("--offline");
    }
    if let Some(root) = root {
        command.arg("--root").arg(root);
    }
    command
        .env_clear()
        .env("XDG_CONFIG_HOME", config)
        .env("HOME", config)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .output()
        .unwrap()
}

fn save(config: &Path, connections: serde_json::Value) {
    let directory = config.join("agentscm");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join("connections.json"),
        serde_json::to_vec(&serde_json::json!({"version":1,"connections":connections})).unwrap(),
    )
    .unwrap();
}

#[test]
fn local_json_is_versioned_and_does_not_leak_token_or_token_path() {
    let temp = tempfile::tempdir().unwrap();
    let root = repo(temp.path(), "one");
    let token = temp.path().join("secret-token-file");
    std::fs::write(&token, "synthetic-secret-value\n").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    save(
        temp.path(),
        serde_json::json!([{
            "root":root,"origin_host":"github.com","hub":"http://127.0.0.1:9",
            "repo":"acme/one","token_file":token,"agents":["codex"]
        }]),
    );
    let output = run(temp.path(), Some(&root), false);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("synthetic-secret-value"));
    assert!(!text.contains("secret-token-file"));
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["version"], 1);
    assert_eq!(value["connections"][0]["hub_check"]["state"], "skipped");
    assert_eq!(value["connections"][0]["credential"]["state"], "available");
    assert!(value["connections"][0]["credential"]["expires_at"].is_null());
}

#[test]
fn local_snapshot_keeps_two_hubs_and_binding_generations_isolated() {
    let temp = tempfile::tempdir().unwrap();
    let first = repo(temp.path(), "first");
    let second = repo(temp.path(), "second");
    let token_a = temp.path().join("a");
    let token_b = temp.path().join("b");
    std::fs::write(&token_a, "token-a").unwrap();
    std::fs::write(&token_b, "token-b").unwrap();
    std::fs::set_permissions(&token_a, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::set_permissions(&token_b, std::fs::Permissions::from_mode(0o600)).unwrap();
    save(
        temp.path(),
        serde_json::json!([
            {"root":first,"origin_host":"github.com","hub":"http://127.0.0.1:8","repo":"acme/first","token_file":token_a},
            {"root":second,"origin_host":"github.com","hub":"http://127.0.0.1:9","repo":"acme/second","token_file":token_b}
        ]),
    );
    let output = run(temp.path(), None, false);
    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["connections"].as_array().unwrap().len(), 2);
    assert_ne!(
        value["connections"][0]["binding"]["generation"],
        value["connections"][1]["binding"]["generation"]
    );
}

#[test]
fn rejected_token_is_typed_without_creating_onboarding_proof() {
    let temp = tempfile::tempdir().unwrap();
    let root = repo(temp.path(), "rejected");
    let token = temp.path().join("token");
    std::fs::write(&token, "rejected-token").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        use std::io::{Read, Write};
        let mut request = [0_u8; 4096];
        let read = stream.read(&mut request).unwrap();
        let request = String::from_utf8_lossy(&request[..read]);
        assert!(request.starts_with("GET /v1/hub/whoami "));
        stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").unwrap();
    });
    save(
        temp.path(),
        serde_json::json!([{
            "root":root,"origin_host":"github.com","hub":format!("http://{address}"),
            "repo":"acme/rejected","token_file":token,"agents":["codex"]
        }]),
    );
    let output = run(temp.path(), Some(&root), true);
    server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["connections"][0]["hub_check"]["state"], "rejected");
    assert_eq!(value["connections"][0]["credential"]["state"], "available");
    assert_eq!(
        value["connections"][0]["recent_participation"],
        serde_json::json!([])
    );
}

#[test]
fn in_flight_token_rotation_clears_retired_binding_proof() {
    let temp = tempfile::tempdir().unwrap();
    let root = repo(temp.path(), "rotation");
    let token = temp.path().join("rotation-token");
    std::fs::write(&token, "old-token").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0_u8; 4096];
        let read = stream.read(&mut request).unwrap();
        assert!(String::from_utf8_lossy(&request[..read]).starts_with("GET /v1/hub/whoami "));
        accepted_tx.send(()).unwrap();
        reply_rx.recv().unwrap();
        let expiry = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            + 300;
        let body = serde_json::json!({
            "token":{"repository":"acme/rotation","read_only":false,"expires_at":expiry},
            "owner":{"provider":"github","host":"github.com","login":"synthetic-user"}
        })
        .to_string();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
    });
    save(
        temp.path(),
        serde_json::json!([{
            "root":root,"origin_host":"github.com","hub":format!("http://{address}"),
            "repo":"acme/rotation","token_file":token
        }]),
    );
    let config = temp.path().to_owned();
    let selected = root.clone();
    let command = std::thread::spawn(move || run(&config, Some(&selected), true));
    accepted_rx.recv().unwrap();
    std::fs::write(&token, "new-token").unwrap();
    reply_tx.send(()).unwrap();
    let output = command.join().unwrap();
    server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let status = &value["connections"][0];
    assert_eq!(status["binding"]["state"], "unknown");
    assert!(status["binding"].get("generation").is_none());
    assert_eq!(status["credential"]["state"], "unknown");
    assert_eq!(status["hub_check"]["state"], "unavailable");
    assert_eq!(status["recent_participation"], serde_json::json!([]));
}

#[test]
fn mismatched_checkout_does_not_contact_hub() {
    let temp = tempfile::tempdir().unwrap();
    let root = repo(temp.path(), "mismatch");
    let token = temp.path().join("token");
    std::fs::write(&token, "token").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    save(
        temp.path(),
        serde_json::json!([{
            "root":root,"origin_host":"github.com","hub":format!("http://{}", listener.local_addr().unwrap()),
            "repo":"acme/mismatch","token_file":token
        }]),
    );
    git(
        &root,
        &[
            "remote",
            "set-url",
            "origin",
            "https://gitlab.com/acme/mismatch.git",
        ],
    );
    let output = run(temp.path(), Some(&root), true);
    assert!(output.status.success());
    assert!(
        listener.accept().is_err(),
        "mismatched binding contacted the Hub"
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["connections"][0]["binding"]["state"], "mismatch");
    assert_eq!(value["connections"][0]["hub_check"]["state"], "skipped");
}

#[test]
fn successful_check_sanitizes_onboarding_session_and_token() {
    let temp = tempfile::tempdir().unwrap();
    let root = repo(temp.path(), "success");
    let token = temp.path().join("token");
    std::fs::write(&token, "private-success-token").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let expiry = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            + 300;
        for index in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 8192];
            let read = stream.read(&mut request).unwrap();
            let request = String::from_utf8_lossy(&request[..read]);
            let body = if index == 1 {
                assert!(request.starts_with("GET /v1/hub/health "));
                serde_json::json!({"version":"1.2.3"})
            } else if index == 0 {
                assert!(request.starts_with("GET /v1/hub/whoami "));
                serde_json::json!({
                    "token":{"repository":"acme/success","read_only":false,"expires_at":expiry},
                    "owner":{"provider":"github","host":"github.com","login":"synthetic-user"},
                    "shared_conversation_retention_days": 12
                })
            } else {
                assert!(request.starts_with("GET /v1/hub/onboarding?agent=codex "));
                serde_json::json!([{
                    "agent":"codex","state":"ready","blocker":null,"mcp_verified":true,
                    "native_verified":true,"expires_at":expiry,"next_action":"untrusted repair",
                    "session":"raw-private-session","token":"raw-private-token"
                }])
            };
            let body = body.to_string();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
        }
    });
    save(
        temp.path(),
        serde_json::json!([{
            "root":root,"origin_host":"github.com","hub":format!("http://{address}"),
            "repo":"acme/success","token_file":token,"agents":["codex"]
        }]),
    );
    let output = run(temp.path(), Some(&root), true);
    server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("private-success-token"));
    assert!(!text.contains("raw-private-session"));
    assert!(!text.contains("raw-private-token"));
    assert!(!text.contains("untrusted repair"));
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["connections"][0]["hub_check"]["state"], "valid");
    assert_eq!(
        value["connections"][0]["hub_check"]["shared_conversation_retention_days"],
        12
    );
    assert_eq!(
        value["connections"][0]["recent_participation"][0]["state"],
        "ready"
    );
}

/// Runs `client status --check` against a Hub whose `whoami` also carries `extra`.
fn hub_check_with(extra: serde_json::Value) -> serde_json::Value {
    let temp = tempfile::tempdir().unwrap();
    let root = repo(temp.path(), "retention");
    let token = temp.path().join("token");
    std::fs::write(&token, "private-retention-token").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let expiry = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            + 300;
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0_u8; 8192];
        let _ = stream.read(&mut request).unwrap();
        let mut body = serde_json::json!({
            "token":{"repository":"acme/retention","read_only":false,"expires_at":expiry},
            "owner":{"provider":"github","host":"github.com","login":"synthetic-user"}
        });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let body = body.to_string();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
    });
    save(
        temp.path(),
        serde_json::json!([{
            "root":root,"origin_host":"github.com","hub":format!("http://{address}"),
            "repo":"acme/retention","token_file":token
        }]),
    );
    let output = run(temp.path(), Some(&root), true);
    server.join().unwrap();
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    value["connections"][0]["hub_check"].clone()
}

#[test]
fn hub_retention_is_reported_only_when_the_hub_says_a_valid_number() {
    let reported = hub_check_with(serde_json::json!({"shared_conversation_retention_days": 3650}));
    assert_eq!(reported["state"], "valid");
    assert_eq!(reported["shared_conversation_retention_days"], 3650);
    // 0: the Hub keeps no bodies for this repository.
    let none = hub_check_with(serde_json::json!({"shared_conversation_retention_days": 0}));
    assert_eq!(none["shared_conversation_retention_days"], 0);
    // An older Hub, or a value no Hub would configure, is unknown rather than a guessed number.
    for extra in [
        serde_json::json!({}),
        serde_json::json!({"shared_conversation_retention_days": -1}),
        serde_json::json!({"shared_conversation_retention_days": 3651}),
        serde_json::json!({"shared_conversation_retention_days": "30"}),
    ] {
        let check = hub_check_with(extra.clone());
        assert_eq!(check["state"], "valid", "{extra}");
        assert!(
            check.get("shared_conversation_retention_days").is_none(),
            "{extra}"
        );
    }
}

#[test]
fn slow_hub_is_bounded_and_reported_unavailable() {
    let temp = tempfile::tempdir().unwrap();
    let root = repo(temp.path(), "slow");
    let token = temp.path().join("token");
    std::fs::write(&token, "slow-token").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (_stream, _) = listener.accept().unwrap();
        let accepted = std::time::Instant::now();
        std::thread::sleep(std::time::Duration::from_secs(6));
        accepted
    });
    save(
        temp.path(),
        serde_json::json!([{
            "root":root,"origin_host":"github.com","hub":format!("http://{address}"),
            "repo":"acme/slow","token_file":token
        }]),
    );
    let output = run(temp.path(), Some(&root), true);
    let completed = std::time::Instant::now();
    let accepted = server.join().unwrap();
    // Measure the Hub timeout independently of OS process-loader delays.
    assert!(completed.duration_since(accepted) < std::time::Duration::from_secs(6));
    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["connections"][0]["hub_check"]["state"], "unavailable");
    assert_eq!(
        value["connections"][0]["recent_participation"],
        serde_json::json!([])
    );
}

#[test]
fn unanswered_health_route_keeps_a_fast_rejection() {
    use std::io::{Read, Write};
    let temp = tempfile::tempdir().unwrap();
    let root = repo(temp.path(), "nohealth");
    let token = temp.path().join("token");
    std::fs::write(&token, "synthetic-token").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let mut held = Vec::new();
        // whoami and health arrive on separate connections; answer whoami, hold health open.
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 8192];
            let read = stream.read(&mut request).unwrap();
            if String::from_utf8_lossy(&request[..read]).starts_with("GET /v1/hub/health ") {
                held.push(stream);
            } else {
                let body = "{}";
                write!(stream, "HTTP/1.1 401 Synthetic\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        }
        // Hold health open until the check returns: without its own bound the check would
        // hit the 5 s connection cap and report unreachable.
        let _ = released.recv();
    });
    save(
        temp.path(),
        serde_json::json!([{
            "root":root,"origin_host":"github.com","hub":format!("http://{address}"),
            "repo":"acme/nohealth","token_file":token
        }]),
    );
    let output = run(temp.path(), Some(&root), true);
    release.send(()).unwrap();
    server.join().unwrap();
    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["connections"][0]["health"]["state"], "revoked");
    assert!(value["connections"][0]["hub_check"]["hub_build"].is_null());
}

/// A fake Hub that answers `/v1/hub/whoami` with `whoami_status` and `/v1/hub/health` with a
/// version and commit, until `stop` is set.
fn fake_hub(
    repo: &str,
    whoami_status: u16,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
    use std::io::{Read, Write};
    use std::sync::atomic::Ordering;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let repo = repo.to_owned();
    let handle = std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            };
            stream.set_nonblocking(false).unwrap();
            let mut request = [0_u8; 8192];
            let read = stream.read(&mut request).unwrap();
            let request = String::from_utf8_lossy(&request[..read]);
            let expiry = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64
                + 300;
            let (status, body) = if request.starts_with("GET /v1/hub/health ") {
                (
                    200,
                    serde_json::json!({"version":"1.2.3","commit":"0123456789abcdef0123456789abcdef01234567"}),
                )
            } else if whoami_status == 200 {
                (
                    200,
                    serde_json::json!({
                        "token":{"repository":repo,"read_only":false,"expires_at":expiry},
                        "owner":{"provider":"github","host":"github.com","login":"synthetic-user"}
                    }),
                )
            } else {
                (whoami_status, serde_json::json!({}))
            };
            let body = body.to_string();
            write!(stream, "HTTP/1.1 {status} Synthetic\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    (address, handle)
}

#[test]
fn eight_saved_connections_with_mixed_validity_each_report_their_own_health() {
    use std::sync::{Arc, atomic::AtomicBool, atomic::Ordering};
    let temp = tempfile::tempdir().unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let stop = Arc::new(AtomicBool::new(false));
    // (name, whoami status or None for a closed port, owned token expiry, token file present,
    //  expected health, whether the Hub build is expected)
    #[allow(clippy::type_complexity)]
    let cases: [(&str, Option<u16>, Option<i64>, bool, &str, bool); 8] = [
        ("valid", Some(200), None, true, "authenticated", true),
        (
            "due",
            Some(200),
            Some(now + 60),
            true,
            "renewal_pending",
            true,
        ),
        ("expired", Some(401), Some(1), true, "expired", true),
        ("unauthorized", Some(401), None, true, "revoked", true),
        ("forbidden", Some(403), None, true, "revoked", true),
        ("broken", Some(500), None, true, "unreachable", true),
        ("down", None, None, true, "unreachable", false),
        ("notoken", None, None, false, "no_usable_token", false),
    ];
    let mut servers = Vec::new();
    let mut addresses = Vec::new();
    for (name, status, ..) in &cases {
        if let Some(status) = status {
            let (address, handle) = fake_hub(&format!("acme/{name}"), *status, Arc::clone(&stop));
            servers.push(handle);
            addresses.push(address);
        }
    }
    // Chosen after every fake Hub is bound, so no Hub can hold or later take this port.
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    };
    assert!(!addresses.contains(&closed));
    let mut addresses = addresses.into_iter();
    let mut tokens = Vec::new();
    let mut saved = Vec::new();
    for (index, (name, status, owned, has_token, _, _)) in cases.iter().enumerate() {
        let root = repo(temp.path(), name);
        let secret = format!("synthetic-secret-{index}-{name}");
        tokens.push(secret.clone());
        let address = match status {
            Some(_) => addresses.next().unwrap(),
            None => closed,
        };
        let hub = format!("http://{address}");
        let repository = format!("acme/{name}");
        let mut token = temp.path().join(format!("token-{name}"));
        let mut connection = serde_json::json!({
            "root":root,"origin_host":"github.com","hub":hub,"repo":repository
        });
        if let Some(expiry) = owned {
            // A managed token must sit at the path derived from its connection.
            let id = format!("tok_synthetic_{name}");
            use sha2::Digest;
            let mut digest = sha2::Sha256::new();
            for part in [&hub, root.to_str().unwrap(), "github.com", &repository, &id] {
                digest.update(part.as_bytes());
                if part != id {
                    digest.update([0]);
                }
            }
            let suffix: String = digest.finalize()[..16]
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            token = temp
                .path()
                .join(format!("agentscm/tokens/client-{suffix}.token"));
            std::fs::create_dir_all(token.parent().unwrap()).unwrap();
            connection["owned_token_id"] = serde_json::json!(id);
            connection["owned_token_expires_at"] = serde_json::json!(expiry);
        }
        if *has_token {
            std::fs::write(&token, &secret).unwrap();
            std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        connection["token_file"] = serde_json::json!(token);
        saved.push(connection);
    }
    save(temp.path(), serde_json::Value::Array(saved));

    let output = run(temp.path(), None, true);
    stop.store(true, Ordering::Relaxed);
    for server in servers {
        server.join().unwrap();
    }
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    for token in &tokens {
        assert!(!text.contains(token.as_str()));
    }
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let connections = value["connections"].as_array().unwrap();
    assert_eq!(connections.len(), 8);
    for (name, _, _, _, health, build) in cases {
        let connection = connections
            .iter()
            .find(|c| c["repository"] == format!("acme/{name}"))
            .unwrap();
        assert_eq!(connection["health"]["state"], health, "{name}");
        let reported = &connection["hub_check"]["hub_build"];
        if build {
            assert_eq!(reported["version"], "1.2.3", "{name}");
            assert_eq!(
                reported["commit"], "0123456789abcdef0123456789abcdef01234567",
                "{name}"
            );
        } else {
            assert!(reported.is_null(), "{name}");
        }
    }
}

#[test]
fn service_status_reports_live_stale_mcp_proxies_hermetically() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::symlink;
    use std::process::{Child, Stdio};

    struct ChildGuard(Option<Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let exe = env!("CARGO_BIN_EXE_agentscm");
    let service_status = || -> serde_json::Value {
        let output = Command::new(exe)
            .args(["client", "service", "status"])
            .current_dir(temp.path())
            .env_clear()
            .env("XDG_CONFIG_HOME", temp.path())
            .env("HOME", temp.path())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };

    let uninstalled = service_status();
    assert!(uninstalled["installed_version"].is_null(), "{uninstalled}");
    assert!(uninstalled["stale_mcp_proxies"].is_null(), "{uninstalled}");

    let bin_dir = temp.path().join(".agentscm/bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::set_permissions(&bin_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    let old_bin = bin_dir.join("agentscm-0.0.1");
    std::fs::copy(exe, &old_bin).unwrap();
    std::fs::set_permissions(&old_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let link = bin_dir.join("agentscm");
    symlink("agentscm-0.0.1", &link).unwrap();

    // A proxy from before the shim (it serves in-process, as `--direct` does) never reloads, so
    // it stays stale; the shim (#951) reloads its server from the new install between calls.
    let proxy = |extra: &[&str]| {
        let mut child = Command::new(&link)
            .args(["--no-telemetry", "client", "mcp"])
            .args(extra)
            .current_dir(temp.path())
            .env_clear()
            .env("XDG_CONFIG_HOME", temp.path())
            .env("HOME", temp.path())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        // Confirm the MCP child has entered its request loop before checking ps/proc_pidpath.
        stdin
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
            .unwrap();
        stdin.flush().unwrap();
        let mut reply = String::new();
        stdout.read_line(&mut reply).unwrap();
        assert!(reply.contains("\"id\":1"), "{reply}");
        (pid, stdin, ChildGuard(Some(child)))
    };
    let (legacy_pid, legacy_stdin, mut legacy) = proxy(&["--direct"]);
    let (_, shim_stdin, mut shim) = proxy(&[]);

    let current = service_status();
    assert_eq!(current["installed_version"], "0.0.1");
    assert_eq!(current["stale_mcp_proxies"], serde_json::json!([]));

    let new_bin = bin_dir.join("agentscm-99.0.0");
    std::fs::copy(exe, &new_bin).unwrap();
    std::fs::set_permissions(&new_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let tmp_link = bin_dir.join("agentscm.next");
    symlink("agentscm-99.0.0", &tmp_link).unwrap();
    std::fs::rename(&tmp_link, &link).unwrap();

    let only_legacy = serde_json::json!([{
        "pid": legacy_pid,
        "session": null,
        "running_version": "0.0.1",
    }]);
    let started = std::time::Instant::now();
    let stale = loop {
        let status = service_status();
        assert_eq!(status["installed_version"], "99.0.0");
        if status["stale_mcp_proxies"] == only_legacy {
            break status;
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "only the proxy from before the shim stays stale: {status}"
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    };

    let full = run(temp.path(), None, false);
    assert!(full.status.success());
    let full_json: serde_json::Value = serde_json::from_slice(&full.stdout).unwrap();
    assert_eq!(
        full_json["resident"]["stale_mcp_proxies"],
        stale["stale_mcp_proxies"]
    );

    drop((legacy_stdin, shim_stdin));
    for guard in [&mut legacy, &mut shim] {
        if let Some(mut child) = guard.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    let cleared = service_status();
    assert_eq!(cleared["stale_mcp_proxies"], serde_json::json!([]));
}

#[test]
fn default_status_runs_online_hub_check_unless_offline_is_passed() {
    let temp = tempfile::tempdir().unwrap();
    let root = repo(temp.path(), "default-online");
    let token = temp.path().join("token-file");
    std::fs::write(&token, "synthetic-token\n").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    save(
        temp.path(),
        serde_json::json!([{
            "root": root,
            "origin_host": "github.com",
            "hub": format!("http://{addr}"),
            "repo": "acme/default-online",
            "token_file": token,
            "agents": ["codex"]
        }]),
    );

    // Default (no --check, no --offline) performs the online Hub check and reports unreachable.
    let default_out = Command::new(env!("CARGO_BIN_EXE_agentscm"))
        .args(["client", "status", "--json", "--root"])
        .arg(&root)
        .env_clear()
        .env("XDG_CONFIG_HOME", temp.path())
        .env("HOME", temp.path())
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .output()
        .unwrap();
    assert!(
        default_out.status.success(),
        "{}",
        String::from_utf8_lossy(&default_out.stderr)
    );
    let default_json: serde_json::Value = serde_json::from_slice(&default_out.stdout).unwrap();
    assert_eq!(
        default_json["connections"][0]["hub_check"]["state"], "unavailable",
        "default client status must run online Hub check: {default_json}"
    );
    assert_eq!(
        default_json["connections"][0]["health"]["state"],
        "unreachable"
    );

    // Explicit --offline skips the Hub check.
    let offline_out = run(temp.path(), Some(&root), false);
    assert!(offline_out.status.success());
    let offline_json: serde_json::Value = serde_json::from_slice(&offline_out.stdout).unwrap();
    assert_eq!(
        offline_json["connections"][0]["hub_check"]["state"],
        "skipped"
    );
    assert_eq!(
        offline_json["connections"][0]["health"]["state"],
        "configured"
    );
}

#[test]
fn client_status_json_and_human_output_surface_runtime_savings() {
    use agentscm_client::savings_ledger::{SavingsKind, record_event};

    let config = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_agentscm");

    // Empty ledger: human output says none recorded yet.
    let empty_human = Command::new(bin)
        .args(["--no-telemetry", "client", "status", "--offline"])
        .env("XDG_CONFIG_HOME", config.path())
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(
        empty_human.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&empty_human.stderr)
    );
    let empty_stdout = String::from_utf8(empty_human.stdout).unwrap();
    assert!(
        empty_stdout.contains("Local runtime savings: none recorded yet"),
        "stdout={empty_stdout}"
    );

    // Record real events into <XDG_CONFIG_HOME>/savings.jsonl.
    record_event(config.path(), "sess-a", SavingsKind::DiscoverySlice);
    record_event(config.path(), "sess-a", SavingsKind::AstAutoMerge);
    record_event(config.path(), "sess-b", SavingsKind::McpCompact);

    let json_out = Command::new(bin)
        .args(["--no-telemetry", "client", "status", "--offline", "--json"])
        .env("XDG_CONFIG_HOME", config.path())
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(
        json_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(parsed["runtime_savings"]["sessions_7d"], 2);
    assert_eq!(parsed["runtime_savings"]["sessions_all_time"], 2);
    assert_eq!(parsed["runtime_savings"]["last_7d"]["discovery_slices"], 1);
    assert_eq!(parsed["runtime_savings"]["last_7d"]["ast_auto_merges"], 1);
    assert_eq!(parsed["runtime_savings"]["last_7d"]["mcp_compacts"], 1);
    assert_eq!(
        parsed["runtime_savings"]["all_time"]["est_tokens_saved"],
        1_800 + 12_000 + 2_400
    );

    let human_out = Command::new(bin)
        .args(["--no-telemetry", "client", "status", "--offline"])
        .env("XDG_CONFIG_HOME", config.path())
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(
        human_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&human_out.stderr)
    );
    let stdout = String::from_utf8(human_out.stdout).unwrap();
    assert!(stdout.contains("Local runtime savings:"), "stdout={stdout}");
    assert!(
        stdout.contains("Measured: 1 discovery slice, 1 AST auto-merge, 1 0-tool MCP session (2 sessions) | Estimated: ~16,200 tokens avoided"),
        "stdout={stdout}"
    );
    assert_eq!(parsed["runtime_savings"]["status"], "ok");
    assert_eq!(parsed["runtime_savings"]["skipped_lines"], 0);
}

#[test]
fn client_status_reports_unreadable_partial_and_rotated_savings_ledgers_honestly() {
    use std::io::Write as _;
    use std::os::unix::fs::symlink;

    use agentscm_client::savings_ledger::{SavingsKind, record_event};

    let bin = env!("CARGO_BIN_EXE_agentscm");
    let home = tempfile::tempdir().unwrap();

    // 1. Symlink ledger -> status "unreadable", human output says "unknown (...)", never "none recorded yet".
    let sym_cfg = tempfile::tempdir().unwrap();
    let outside = sym_cfg.path().join("outside.jsonl");
    std::fs::write(&outside, "").unwrap();
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&outside, sym_cfg.path().join("savings.jsonl")).unwrap();

    let sym_json_out = Command::new(bin)
        .args(["--no-telemetry", "client", "status", "--offline", "--json"])
        .env("XDG_CONFIG_HOME", sym_cfg.path())
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(sym_json_out.status.success());
    let sym_json: serde_json::Value = serde_json::from_slice(&sym_json_out.stdout).unwrap();
    assert_eq!(sym_json["runtime_savings"]["status"], "unreadable");
    assert!(sym_json["runtime_savings"]["note"].as_str().is_some());

    let sym_human_out = Command::new(bin)
        .args(["--no-telemetry", "client", "status", "--offline"])
        .env("XDG_CONFIG_HOME", sym_cfg.path())
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(sym_human_out.status.success());
    let sym_human = String::from_utf8(sym_human_out.stdout).unwrap();
    assert!(
        sym_human.contains("Local runtime savings: unknown ("),
        "stdout={sym_human}"
    );
    assert!(
        !sym_human.contains("none recorded yet"),
        "unreadable ledger must never print 'none recorded yet': {sym_human}"
    );

    // 2. Rotated savings.jsonl.1 + corrupt line in savings.jsonl -> includes rotated history and reports "partial".
    let part_cfg = tempfile::tempdir().unwrap();
    record_event(part_cfg.path(), "sess-old", SavingsKind::ThrashHalt);
    std::fs::rename(
        part_cfg.path().join("savings.jsonl"),
        part_cfg.path().join("savings.jsonl.1"),
    )
    .unwrap();
    record_event(part_cfg.path(), "sess-new", SavingsKind::DiscoverySlice);
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(part_cfg.path().join("savings.jsonl"))
        .unwrap();
    writeln!(f, "{{corrupt-line").unwrap();
    drop(f);

    let part_json_out = Command::new(bin)
        .args(["--no-telemetry", "client", "status", "--offline", "--json"])
        .env("XDG_CONFIG_HOME", part_cfg.path())
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(part_json_out.status.success());
    let part_json: serde_json::Value = serde_json::from_slice(&part_json_out.stdout).unwrap();
    assert_eq!(part_json["runtime_savings"]["status"], "partial");
    assert_eq!(part_json["runtime_savings"]["skipped_lines"], 1);
    assert_eq!(part_json["runtime_savings"]["all_time"]["thrash_halts"], 1);
    assert_eq!(
        part_json["runtime_savings"]["all_time"]["discovery_slices"],
        1
    );
    assert_eq!(part_json["runtime_savings"]["sessions_all_time"], 2);

    let part_human_out = Command::new(bin)
        .args(["--no-telemetry", "client", "status", "--offline"])
        .env("XDG_CONFIG_HOME", part_cfg.path())
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(part_human_out.status.success());
    let part_human = String::from_utf8(part_human_out.stdout).unwrap();
    assert!(
        part_human.contains("(partial: 1 corrupt line skipped)"),
        "stdout={part_human}"
    );
}
