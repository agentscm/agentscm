use crate::hub_pg;

#[cfg(unix)]
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use agentscm::backend::LocalBackend;
use agentscm::hub::store::{self, ForgeIdentity, Store, mint_agent_token, unix_now};
use agentscm::hub::{HubState, router};
use serde_json::{Value, json};
use tempfile::TempDir;

fn http_get(
    address: SocketAddr,
    path: &str,
    authorization: Option<&str>,
) -> (u16, Vec<(String, String)>, String) {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: hub\r\nConnection: close\r\n"
    )
    .unwrap();
    if let Some(value) = authorization {
        write!(stream, "Authorization: {value}\r\n").unwrap();
    }
    stream.write_all(b"\r\n").unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .map(|line| {
            let (name, value) = line.split_once(':').unwrap();
            (name.to_ascii_lowercase(), value.trim().to_owned())
        })
        .collect();
    (status, headers, body.to_owned())
}

struct Hub {
    address: SocketAddr,
    store: std::sync::Arc<dyn Store>,
    _dir: TempDir,
}

impl Hub {
    async fn start() -> Self {
        let dir = TempDir::new().unwrap();
        let url = format!("sqlite://{}", dir.path().join("hub.sqlite").display());
        let store = store::open(&url).unwrap();
        let objects = LocalBackend::open(dir.path().join("objects")).unwrap();
        let app = router(HubState::new(store.clone(), std::sync::Arc::new(objects)));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self {
            address,
            store,
            _dir: dir,
        }
    }

    fn get(&self, path: &str, authorization: Option<&str>) -> (u16, Vec<(String, String)>, String) {
        http_get(self.address, path, authorization)
    }

    /// Mint a token for a fresh user; returns (token id, bearer secret, user id).
    fn token(&self, user_id: i64, login: &str, ttl: i64) -> (String, String, String) {
        let identity = ForgeIdentity {
            provider: "github".into(),
            host: "github.com".into(),
            user_id,
        };
        let user = self.store.upsert_user(&identity, login).unwrap();
        let (id, secret) =
            mint_agent_token(&*self.store, &user.id, "builder", "acme/widgets", ttl).unwrap();
        (id, secret.expose().to_owned(), user.id)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_reports_storage() {
    let hub = Hub::start().await;
    let (status, _, body) = hub.get("/v1/hub/health", None);
    assert_eq!(status, 200);
    let (alias, _, alias_body) = hub.get("/health", None);
    assert_eq!(alias, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&alias_body).unwrap()["status"],
        "ok"
    );
    let health = serde_json::from_str::<Value>(&body).unwrap();
    assert_eq!(
        (&health["status"], &health["storage"]),
        (&json!("ok"), &json!("sqlite"))
    );
    // Which build answers, so a client can tell it is older than the Hub.
    assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        health["commit"].as_str().unwrap_or(""),
        env!("AGENTSCM_BUILD_COMMIT")
    );
    // Counters of this process: numbers only.
    let counters = health["coordination"].as_object().unwrap();
    let mut names: Vec<_> = counters.keys().map(String::as_str).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "denied",
            "fail_open",
            "hook_p95_ms",
            "rate_limited",
            "repeated",
            "undeclared"
        ]
    );
    assert!(counters.values().all(Value::is_u64), "{health}");
    // Request latency and pool saturation: numbers only, at most ten route templates.
    let requests = &health["requests"];
    assert!(
        requests["pool"]
            .as_object()
            .unwrap()
            .values()
            .all(Value::is_u64),
        "{health}"
    );
    assert!(requests["pool"]["limit"].as_u64().unwrap() >= 1, "{health}");
    assert!(
        requests["routes"].as_object().unwrap().len() <= 10,
        "{health}"
    );
    assert_eq!(hub.get("/v1/hub/missing", None).0, 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn whoami_attributes_the_owner() {
    let hub = Hub::start().await;
    let (id, secret, owner) = hub.token(42, "alice", 3600);
    // The scheme name is case-insensitive.
    for scheme in ["Bearer", "bearer", "BEARER"] {
        let (status, _, body) = hub.get("/v1/hub/whoami", Some(&format!("{scheme} {secret}")));
        assert_eq!(status, 200);
        assert!(!body.contains(&secret));
        let body: Value = serde_json::from_str(&body).unwrap();
        let expires = body["token"]["expires_at"].as_i64().unwrap();
        assert!((unix_now() + 3595..=unix_now() + 3605).contains(&expires));
        assert_eq!(body["token"]["id"], json!(id));
        assert_eq!(body["token"]["name"], "builder");
        assert_eq!(body["token"]["repository"], "acme/widgets");
        assert!(body["token"]["repository_id"].is_null());
        assert!(body["token"]["connected_repository"].is_null());
        assert_eq!(
            body["owner"],
            json!({"provider": "github", "host": "github.com", "user_id": 42, "login": "alice"})
        );
        assert_eq!(body["shared_conversation_retention_days"], 30);
        assert_eq!(body["cooperation_protocol"], 1);
        assert_eq!(body.as_object().unwrap().len(), 4);
    }
    assert!(owner.starts_with("usr_"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn whoami_names_the_connected_repository_row() {
    use agentscm::hub::{connection::NewConnection, store::mint_bound_agent_token};
    let hub = Hub::start().await;
    let identity = ForgeIdentity {
        provider: "github".into(),
        host: "github.com".into(),
        user_id: 7,
    };
    let owner = hub.store.upsert_user(&identity, "alice").unwrap().id;
    let (_, unconnected, _) = mint_bound_agent_token(
        &*hub.store,
        &owner,
        "builder",
        "acme/widgets",
        100,
        3600,
        false,
    )
    .unwrap();
    let whoami = |secret: &str| -> Value {
        let (status, _, body) = hub.get("/v1/hub/whoami", Some(&format!("Bearer {secret}")));
        assert_eq!(status, 200);
        serde_json::from_str(&body).unwrap()
    };
    assert!(whoami(unconnected.expose())["token"]["connected_repository"].is_null());
    let connection = hub
        .store
        .insert_connection(
            &NewConnection {
                id: "con_11111111111111111111111111111111".into(),
                provider: "github".into(),
                host: "github.com".into(),
                kind: "pat".into(),
                app_id: None,
                app_slug: None,
                acts_as: Some("synthetic".into()),
            },
            "test",
        )
        .unwrap()
        .id;
    let row = hub
        .store
        .upsert_repository(&connection, "github.com", 100, "acme/widgets", None, None)
        .unwrap();
    let body = whoami(unconnected.expose());
    assert_eq!(body["token"]["repository_id"], 100);
    assert_eq!(body["token"]["connected_repository"], json!(row.id));
    assert!(row.id.starts_with("rep_"));
    // After a rename the evidence routes refuse the token, so whoami names no row.
    hub.store
        .upsert_repository(&connection, "github.com", 100, "acme/gadgets", None, None)
        .unwrap();
    assert!(whoami(unconnected.expose())["token"]["connected_repository"].is_null());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn whoami_rejects_every_failure_identically() {
    let hub = Hub::start().await;
    let (_, expired, _) = hub.token(1, "expired", 1);
    let (revoked_id, revoked, _) = hub.token(2, "revoked", 3600);
    let (_, disabled, owner) = hub.token(3, "disabled", 3600);
    hub.store.revoke_agent_token(&revoked_id).unwrap();
    hub.store.set_user_disabled(&owner, true).unwrap();
    let (_, valid, _) = hub.token(4, "valid", 3600);
    tokio::time::sleep(Duration::from_millis(2100)).await;
    let unknown = "0".repeat(64);
    let attempts = [
        None,
        Some("Basic abc".to_owned()),
        Some("Bearer".to_owned()),
        Some("Bearer short".to_owned()),
        Some(format!("Bearer {}", valid.to_uppercase())),
        Some(format!("Bearer {valid} extra")),
        Some(format!("Bearer  {valid}")),
        Some(format!("Bearer\t{valid}")),
        Some(format!("Bearer {unknown}")),
        Some(format!("Bearer {expired}")),
        Some(format!("Bearer {revoked}")),
        Some(format!("Bearer {disabled}")),
    ];
    assert_eq!(
        hub.get("/v1/hub/whoami", Some(&format!("Bearer {valid}")))
            .0,
        200
    );
    let mut first = None;
    for attempt in attempts {
        let (status, headers, body) = hub.get("/v1/hub/whoami", attempt.as_deref());
        assert_eq!(status, 401, "{attempt:?}");
        // Every failure is the same body apart from its error reference.
        let body = crate::hub_error_assert::blank_references(&body);
        assert!(body.starts_with(r#"{"error":"unauthorized","#), "{body}");
        assert_eq!(
            first.get_or_insert_with(|| body.clone()),
            &body,
            "{attempt:?}"
        );
        assert!(headers.contains(&("www-authenticate".into(), "Bearer".into())));
    }
}

fn hub_serve(url: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_agentscm"))
        .args(["hub", "serve"])
        .args(args)
        .env("AGENTSCM_DATABASE_URL", url)
        .output()
        .unwrap()
}

#[test]
fn serve_requires_public_for_non_loopback_bind() {
    let output = hub_serve("sqlite:///unused", &["--bind", "0.0.0.0:0"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("requires --public"));
}

#[test]
fn serve_rejects_unknown_scheme_without_echoing_the_url() {
    let output = hub_serve("mysql://u:s3cret@h/db", &["--bind", "127.0.0.1:0"]);
    assert!(!output.status.success());
    let text = [output.stdout, output.stderr].concat();
    let text = String::from_utf8_lossy(&text);
    assert!(
        text.contains("must start with sqlite:// or postgres://"),
        "{text}"
    );
    assert!(!text.contains("s3cret"), "{text}");
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for(deadline: Duration, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
fn slack_hub_command(dir: &TempDir, slack_file: Option<&OsStr>) -> Command {
    use std::os::unix::process::CommandExt;

    let mut command = Command::new(env!("CARGO_BIN_EXE_agentscm"));
    command
        .process_group(0)
        .env_clear()
        .env(
            "AGENTSCM_DATABASE_URL",
            format!("sqlite://{}", dir.path().join("hub.sqlite").display()),
        )
        .args(["hub", "serve", "--bind", "127.0.0.1:0", "--objects"])
        .arg(dir.path().join("objects"))
        .arg("--secrets")
        .arg(dir.path().join("secrets"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(value) = slack_file {
        command.env("AGENTSCM_SLACK_FILE", value);
    }
    command
}

#[cfg(unix)]
fn child_exited_without_reaping(child: &Child) -> std::io::Result<bool> {
    loop {
        // SAFETY: waitid initializes this writable siginfo_t. WNOWAIT retains
        // the child's PID reservation until all group signals are complete.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                child.id() as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result == 0 {
            return Ok(info.si_signo == libc::SIGCHLD);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(unix)]
fn kill_owned_process_group(child: &mut Child) -> std::io::Result<()> {
    // Refuse ECHILD before signalling: a reaped PID may have been reused.
    child_exited_without_reaping(child)?;
    loop {
        // SAFETY: this unreaped child leads the fresh group created at spawn.
        if unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) } == 0 {
            break;
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            break;
        }
        #[cfg(target_os = "macos")]
        if error.raw_os_error() == Some(libc::EPERM) && child_exited_without_reaping(child)? {
            // Darwin reports EPERM for a group containing only its zombie leader.
            let mut members = [0 as libc::pid_t; 2];
            // SAFETY: two writable slots distinguish the sole owned leader from
            // a group with descendants; no unrelated PIDs are scanned.
            let count = unsafe {
                libc::proc_listpgrppids(
                    child.id() as libc::pid_t,
                    members.as_mut_ptr().cast(),
                    std::mem::size_of_val(&members) as libc::c_int,
                )
            };
            if count == 1 && members[0] == child.id() as libc::pid_t {
                break;
            }
        }
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    child.wait()?;
    Ok(())
}

#[cfg(unix)]
fn bound_address(
    server: &mut Server,
    stderr: std::process::ChildStderr,
    timeout: Duration,
) -> Result<
    (
        SocketAddr,
        BufReader<std::io::Take<std::process::ChildStderr>>,
        String,
    ),
    String,
> {
    const OUTPUT_LIMIT: usize = 64 * 1024;

    let (send, receive) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut stderr = BufReader::new(stderr.take((OUTPUT_LIMIT + 1) as u64));
        let mut seen = String::new();
        let result = loop {
            let mut line = String::new();
            match stderr.read_line(&mut line) {
                Ok(0) => break Err(format!("hub exited before binding: {seen}")),
                Ok(_) if seen.len() + line.len() > OUTPUT_LIMIT => {
                    break Err(format!(
                        "hub startup output exceeded {OUTPUT_LIMIT} bytes: {seen}"
                    ));
                }
                Ok(_) => {
                    seen.push_str(&line);
                    if let Some(rest) = line.strip_prefix("hub listening on ") {
                        break rest
                            .split(' ')
                            .next()
                            .ok_or_else(|| format!("hub printed an empty address: {seen}"))
                            .and_then(|address| {
                                address.parse().map_err(|error| {
                                    format!("invalid hub address: {error}: {seen}")
                                })
                            })
                            .map(|address| (address, stderr, seen));
                    }
                }
                Err(error) => break Err(format!("reading hub startup output failed: {error}")),
            }
        };
        let _ = send.send(result);
    });

    let result = match receive.recv_timeout(timeout) {
        Ok(result) => result,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            kill_owned_process_group(&mut server.0).map_err(|error| error.to_string())?;
            let _ = reader.join();
            return Err(format!(
                "hub did not print its bound address within {timeout:?}"
            ));
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            kill_owned_process_group(&mut server.0).map_err(|error| error.to_string())?;
            let _ = reader.join();
            return Err("hub startup output reader stopped unexpectedly".into());
        }
    };
    reader
        .join()
        .map_err(|_| "hub startup output reader panicked".to_owned())?;
    if result.is_err() {
        kill_owned_process_group(&mut server.0).map_err(|error| error.to_string())?;
    }
    result
}

#[cfg(unix)]
fn try_http_status(address: SocketAddr, path: &str) -> Option<u16> {
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_millis(100)).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .ok()?;
    stream
        .set_write_timeout(Some(Duration::from_millis(500)))
        .ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: hub\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw).ok()?;
    raw.split_once("\r\n")?.0.split(' ').nth(1)?.parse().ok()
}

#[cfg(unix)]
fn assert_slack_setting_reaches_health(slack_file: Option<&OsStr>) {
    let dir = TempDir::new().unwrap();
    let mut server = Server(slack_hub_command(&dir, slack_file).spawn().unwrap());
    let stderr = server.0.stderr.take().unwrap();
    let (address, _stderr, seen) = bound_address(&mut server, stderr, Duration::from_secs(10))
        .unwrap_or_else(|error| {
            panic!("{error}");
        });
    wait_for(Duration::from_secs(10), || {
        assert!(
            !child_exited_without_reaping(&server.0).unwrap(),
            "hub exited before health: {seen}"
        );
        try_http_status(address, "/v1/hub/health") == Some(200)
    });
}

#[cfg(unix)]
#[test]
fn bound_address_deadline_kills_and_reaps_a_silent_child() {
    use std::os::unix::process::CommandExt;

    let mut command = Command::new("/bin/sh");
    command
        .process_group(0)
        .args(["-c", "exec /bin/sleep 120"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut server = Server(command.spawn().unwrap());
    let stderr = server.0.stderr.take().unwrap();
    let error = bound_address(&mut server, stderr, Duration::from_millis(100)).unwrap_err();
    assert!(error.contains("within 100ms"), "{error}");
    assert!(server.0.try_wait().unwrap().is_some());
}

#[cfg(unix)]
#[test]
fn bound_address_exited_leader_cleans_up_inherited_pipe() {
    use std::os::unix::process::CommandExt;

    let dir = TempDir::new().unwrap();
    let marker = dir.path().join("late-marker");
    let mut child = Command::new("/bin/sh");
    child
        .process_group(0)
        .env("MARKER", &marker)
        .args([
            "-c",
            "(/bin/sleep 0.3; printf survived > \"$MARKER\") & exit 0",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut server = Server(child.spawn().unwrap());
    let stderr = server.0.stderr.take().unwrap();
    let error = bound_address(&mut server, stderr, Duration::from_millis(100)).unwrap_err();
    assert!(error.contains("within 100ms"), "{error}");
    assert!(server.0.wait().unwrap().success());
    std::thread::sleep(Duration::from_millis(400));
    assert!(!marker.exists());
}

#[cfg(unix)]
#[test]
fn hub_reaped_leader_refuses_group_signal() {
    use std::os::unix::process::CommandExt;

    let mut child = Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .process_group(0)
        .spawn()
        .unwrap();
    child.wait().unwrap();
    assert_eq!(
        kill_owned_process_group(&mut child)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[cfg(unix)]
fn assert_slack_setting_fails(slack_file: &OsStr) {
    let dir = TempDir::new().unwrap();
    let mut server = Server(slack_hub_command(&dir, Some(slack_file)).spawn().unwrap());
    wait_for(Duration::from_secs(10), || {
        child_exited_without_reaping(&server.0).unwrap()
    });
    kill_owned_process_group(&mut server.0).unwrap();
    let status = server.0.wait().unwrap();
    let mut stderr = String::new();
    server
        .0
        .stderr
        .take()
        .unwrap()
        .take(64 * 1024)
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(!status.success(), "{stderr}");
}

#[cfg(unix)]
#[test]
fn absent_and_empty_slack_settings_start_the_hub() {
    assert_slack_setting_reaches_health(None);
    assert_slack_setting_reaches_health(Some(OsStr::new("")));
}

#[cfg(unix)]
#[test]
fn nonempty_invalid_slack_settings_still_fail_startup() {
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::{PermissionsExt, symlink};

    let files = TempDir::new().unwrap();
    let missing = files.path().join("missing.json");
    assert_slack_setting_fails(missing.as_os_str());

    let malformed = files.path().join("malformed.json");
    std::fs::write(&malformed, b"not json").unwrap();
    std::fs::set_permissions(&malformed, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_slack_setting_fails(malformed.as_os_str());

    for value in [OsStr::new("relative.json"), OsStr::new(" ")] {
        assert_slack_setting_fails(value);
    }

    let unsafe_permissions = files.path().join("unsafe.json");
    std::fs::write(&unsafe_permissions, b"{}").unwrap();
    std::fs::set_permissions(&unsafe_permissions, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_slack_setting_fails(unsafe_permissions.as_os_str());

    let symlink_path = files.path().join("symlink.json");
    symlink(&malformed, &symlink_path).unwrap();
    assert_slack_setting_fails(symlink_path.as_os_str());

    // SAFETY: geteuid has no arguments, pointers, or mutable state requirements.
    if unsafe { libc::geteuid() } != 0 {
        let unreadable = files.path().join("unreadable.json");
        std::fs::write(&unreadable, b"{}").unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o200)).unwrap();
        assert_slack_setting_fails(unreadable.as_os_str());
    }

    let mut non_unicode = files.path().as_os_str().as_encoded_bytes().to_vec();
    non_unicode.extend_from_slice(b"/non-unicode-");
    non_unicode.push(0xff);
    assert_slack_setting_fails(&OsString::from_vec(non_unicode));
}

/// Serve `url` in a child process, check health and whoami, SIGTERM it and expect a clean exit.
#[cfg(unix)]
fn serve_and_terminate(url: &str) {
    let dir = TempDir::new().unwrap();
    let store = store::open(url).unwrap();
    let user = store
        .upsert_user(
            &ForgeIdentity {
                provider: "gitlab".into(),
                host: "gitlab.example".into(),
                user_id: 9,
            },
            "carol",
        )
        .unwrap();
    let (_, secret) = mint_agent_token(&*store, &user.id, "builder", "grp/sub/repo", 600).unwrap();
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_agentscm"))
            .args(["hub", "serve", "--bind", "127.0.0.1:0", "--objects"])
            .arg(dir.path().join("objects"))
            .arg("--secrets")
            .arg(dir.path().join("secrets"))
            .env("AGENTSCM_DATABASE_URL", url)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    // The hub prints its bound address; reading it avoids a free-port race.
    let mut stderr = BufReader::new(server.0.stderr.take().unwrap());
    let mut seen = String::new();
    let address: SocketAddr = loop {
        let mut line = String::new();
        assert!(
            stderr.read_line(&mut line).unwrap() > 0,
            "hub exited early: {seen}"
        );
        seen.push_str(&line);
        if let Some(rest) = line.strip_prefix("hub listening on ") {
            break rest.split(' ').next().unwrap().parse().unwrap();
        }
    };
    wait_for(Duration::from_secs(10), || {
        http_get(address, "/v1/hub/health", None).0 == 200
    });
    let (status, _, body) = http_get(
        address,
        "/v1/hub/whoami",
        Some(&format!("Bearer {}", secret.expose())),
    );
    assert_eq!(status, 200);
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["owner"]["login"], "carol");
    assert_eq!(body["token"]["repository"], "grp/sub/repo");

    // SAFETY: kill(2) takes a pid of our own child and a valid signal number.
    assert_eq!(
        unsafe { libc::kill(server.0.id() as i32, libc::SIGTERM) },
        0
    );
    let mut status = None;
    wait_for(Duration::from_secs(10), || {
        status = server.0.try_wait().unwrap();
        status.is_some()
    });
    stderr.read_to_string(&mut seen).unwrap();
    assert!(status.unwrap().success(), "{seen}");
    assert!(!seen.contains("panicked"), "{seen}");
}

#[cfg(unix)]
#[test]
fn serve_runs_and_shuts_down_cleanly_on_sqlite() {
    let dir = TempDir::new().unwrap();
    serve_and_terminate(&format!(
        "sqlite://{}",
        dir.path().join("hub.sqlite").display()
    ));
}

#[cfg(unix)]
#[test]
fn serve_runs_and_shuts_down_cleanly_on_postgres() {
    if let Some(pg) = hub_pg::PgSchema::create() {
        serve_and_terminate(&pg.url);
    }
}

/// Start the real `hub serve` with only `env` set and return its stderr up to the first-run line.
#[cfg(unix)]
fn first_run_stderr(dir: &TempDir, env: &[(&str, &str)]) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_agentscm"));
    command
        .env_clear()
        .env(
            "AGENTSCM_DATABASE_URL",
            format!("sqlite://{}", dir.path().join("hub.sqlite").display()),
        )
        .args(["hub", "serve", "--bind", "127.0.0.1:0"])
        .args(["--public-url", "http://127.0.0.1:7342", "--objects"])
        .arg(dir.path().join("objects"))
        .arg("--secrets")
        .arg(dir.path().join("secrets"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    for (name, value) in env {
        command.env(name, value);
    }
    let mut server = Server(command.spawn().unwrap());
    let mut stderr = BufReader::new(server.0.stderr.take().unwrap());
    let mut seen = String::new();
    loop {
        let mut line = String::new();
        assert!(
            stderr.read_line(&mut line).unwrap() > 0,
            "hub exited: {seen}"
        );
        seen.push_str(&line);
        if line.contains("first-run setup link") || line.contains("first run:") {
            return seen;
        }
    }
}

#[cfg(unix)]
#[test]
fn serve_writes_the_first_run_link_on_an_empty_hub() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let stderr = first_run_stderr(&dir, &[]);
    assert!(stderr.contains("login providers: none"), "{stderr}");
    assert!(stderr.contains("hub: first run:"), "{stderr}");
    let path = dir.path().join("secrets/bootstrap-setup-url");
    assert!(path.exists(), "no link file: {stderr}");
    let link = std::fs::read_to_string(&path).unwrap();
    let token = link
        .strip_prefix("http://127.0.0.1:7342/v1/hub/github/setup/")
        .unwrap_or_else(|| panic!("unexpected link {link}"));
    assert_eq!(token.len(), 64, "{link}");
    assert!(!stderr.contains(token), "the log must not hold the token");
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    // With sign-in configured there is no link, and the log says why.
    let configured = TempDir::new().unwrap();
    let stderr = first_run_stderr(
        &configured,
        &[
            ("AGENTSCM_GITHUB_CLIENT_ID", "Iv1.synthetic"),
            ("AGENTSCM_GITHUB_CLIENT_SECRET", "synthetic-client-secret"),
        ],
    );
    assert!(
        stderr.contains("hub: no first-run setup link: a sign-in provider is configured"),
        "{stderr}"
    );
    assert!(
        !configured
            .path()
            .join("secrets/bootstrap-setup-url")
            .exists()
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_hub_without_provider_lists_memory_with_agent_token_and_avoids_hub_login() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("hub.sqlite");
    let store = agentscm::hub::store::open(&format!("sqlite://{}", db_path.display())).unwrap();
    let objects = std::sync::Arc::new(
        agentscm::backend::LocalBackend::open(dir.path().join("objects")).unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let login = agentscm::hub::login::Login::new(
        agentscm::hub::login::LoginConfig::from_lookup(&base, |_| None).unwrap(),
    )
    .unwrap();
    let state = agentscm::hub::HubState::new(store.clone(), objects).with_login(login);
    let server = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            agentscm::hub::router(state)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });

    let local_id = agentscm::hub::store::ForgeIdentity {
        provider: "github".into(),
        host: "localhost".into(),
        user_id: 1,
    };
    let user = store.upsert_user(&local_id, "maya").unwrap();
    let (_, secret) =
        agentscm::hub::store::mint_agent_token(&*store, &user.id, "claude-a", "local/notes", 3600)
            .unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let write_text = client
        .post(format!("{base}/v1/hub/memory"))
        .bearer_auth(secret.expose())
        .header("content-type", "application/json")
        .body(serde_json::json!({"body": "Keep SQLite migrations idempotent"}).to_string())
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let write_reply: serde_json::Value = serde_json::from_str(&write_text).unwrap();
    let note_id = write_reply["id"].as_str().unwrap().to_owned();

    let home = TempDir::new().unwrap();
    let config = home.path().join("config");
    let repo = TempDir::new().unwrap();
    assert!(
        Command::new("git")
            .args(["init"])
            .current_dir(repo.path())
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "https://localhost/local/notes.git"
            ])
            .current_dir(repo.path())
            .status()
            .unwrap()
            .success()
    );
    let token_file = home.path().join("a.token");
    std::fs::write(&token_file, secret.expose()).unwrap();
    std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).unwrap();

    let run = |cwd: &std::path::Path, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_agentscm"))
            .current_dir(cwd)
            .env_clear()
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", &config)
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .args(["--no-telemetry"])
            .args(args)
            .output()
            .unwrap()
    };

    // 1. Before connecting the checkout, `hub memory list` points to `hub local-token`, not `hub login`.
    let unconnected = run(
        home.path(),
        &[
            "hub",
            "memory",
            "list",
            "--repo",
            "local/notes",
            "--hub",
            &base,
        ],
    );
    assert!(!unconnected.status.success());
    let stderr = String::from_utf8_lossy(&unconnected.stderr);
    assert!(
        stderr.contains("no sign-in provider") && stderr.contains("hub local-token"),
        "{stderr}"
    );
    assert!(!stderr.contains("agentscm hub login"), "{stderr}");

    // 2. Connect the checkout with the agent token; `hub memory list` succeeds via GET /v1/hub/memory.
    let connect = run(
        repo.path(),
        &[
            "client",
            "connect",
            "--hub",
            &base,
            "--repo",
            "local/notes",
            "--token-file",
            token_file.to_str().unwrap(),
        ],
    );
    assert!(
        connect.status.success(),
        "connect failed: {}",
        String::from_utf8_lossy(&connect.stderr)
    );
    let listed = run(
        repo.path(),
        &[
            "hub",
            "memory",
            "list",
            "--repo",
            "local/notes",
            "--hub",
            &base,
        ],
    );
    assert!(
        listed.status.success(),
        "list failed: {}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let stdout = String::from_utf8_lossy(&listed.stdout);
    assert!(
        stdout.contains(&note_id) && stdout.contains("Keep SQLite migrations idempotent"),
        "{stdout}"
    );

    // 3. `hub memory promote` without a session says forge sign-in is required, never `hub login`.
    let promote_no_session = run(
        repo.path(),
        &[
            "hub",
            "memory",
            "promote",
            &note_id,
            "--repo",
            "local/notes",
            "--hub",
            &base,
        ],
    );
    assert!(!promote_no_session.status.success());
    let stderr = String::from_utf8_lossy(&promote_no_session.stderr);
    assert!(
        stderr.contains("no sign-in provider") && stderr.contains("forge sign-in"),
        "{stderr}"
    );
    assert!(!stderr.contains("agentscm hub login"), "{stderr}");

    // 4. With an invalid saved session (HTTP 401), promote still says forge sign-in is required.
    let session_dir = config.join("agentscm");
    std::fs::create_dir_all(&session_dir).unwrap();
    let session_file = session_dir.join("hub-session.json");
    std::fs::write(
        &session_file,
        serde_json::json!({
            "hub": base,
            "session": "stale-session-token",
            "expires_at": agentscm::hub::store::unix_now() + 3600
        })
        .to_string(),
    )
    .unwrap();
    std::fs::set_permissions(&session_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let promote_401 = run(
        repo.path(),
        &[
            "hub",
            "memory",
            "promote",
            &note_id,
            "--repo",
            "local/notes",
            "--hub",
            &base,
        ],
    );
    assert!(!promote_401.status.success());
    let stderr = String::from_utf8_lossy(&promote_401.stderr);
    assert!(
        stderr.contains("no sign-in provider") && stderr.contains("forge sign-in"),
        "{stderr}"
    );
    assert!(!stderr.contains("agentscm hub login"), "{stderr}");

    // 5. With that same stale saved session, `hub memory list` falls back to the checkout agent token.
    let listed_with_stale = run(
        repo.path(),
        &[
            "hub",
            "memory",
            "list",
            "--repo",
            "local/notes",
            "--hub",
            &base,
        ],
    );
    assert!(
        listed_with_stale.status.success(),
        "list with stale session failed: {}",
        String::from_utf8_lossy(&listed_with_stale.stderr)
    );
    let stdout = String::from_utf8_lossy(&listed_with_stale.stdout);
    assert!(
        stdout.contains(&note_id) && stdout.contains("Keep SQLite migrations idempotent"),
        "{stdout}"
    );

    // 6. `hub token list` with a stale saved session on a local Hub points to `hub local-token`, not `hub login`.
    let token_401 = run(repo.path(), &["hub", "token", "list", "--hub", &base]);
    assert!(!token_401.status.success());
    let stderr = String::from_utf8_lossy(&token_401.stderr);
    assert!(
        stderr.contains("no sign-in provider") && stderr.contains("hub local-token"),
        "{stderr}"
    );
    assert!(!stderr.contains("agentscm hub login"), "{stderr}");

    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn serve_without_forge_skips_first_run_link() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let secrets = dir.path().join("secrets");
    std::fs::create_dir_all(&secrets).unwrap();
    std::fs::set_permissions(&secrets, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(secrets.join("bootstrap-setup-url"), "http://stale.invalid").unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_agentscm"));
    command
        .env_clear()
        .env(
            "AGENTSCM_DATABASE_URL",
            format!("sqlite://{}", dir.path().join("hub.sqlite").display()),
        )
        .args(["hub", "serve", "--bind", "127.0.0.1:0", "--objects"])
        .arg(dir.path().join("objects"))
        .arg("--secrets")
        .arg(&secrets)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut server = Server(command.spawn().unwrap());
    let mut stderr = BufReader::new(server.0.stderr.take().unwrap());
    let mut seen = String::new();
    let mut addr = None;
    loop {
        let mut line = String::new();
        assert!(
            stderr.read_line(&mut line).unwrap() > 0,
            "hub exited: {seen}"
        );
        if let Some(rest) = line.strip_prefix("hub listening on ") {
            addr = rest.split_whitespace().next().map(str::to_owned);
        }
        seen.push_str(&line);
        if line.contains("memory delivery:") {
            break;
        }
    }
    let addr = addr.expect("hub should print listen address");
    // Wait until the listener serves /v1/hub/health, which runs after startup bootstrap.
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .unwrap();
    let mut healthy = false;
    for _ in 0..40 {
        if client
            .get(format!("http://{addr}/v1/hub/health"))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
        {
            healthy = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(healthy, "hub did not answer /v1/hub/health: {seen}");
    drop(server);
    let mut tail = String::new();
    let _ = std::io::Read::read_to_string(&mut stderr, &mut tail);
    seen.push_str(&tail);
    assert!(
        !seen.contains("hub: first run:") && !seen.contains("bootstrap-setup-url"),
        "unexpected first-run link output: {seen}"
    );
    assert!(!dir.path().join("secrets/bootstrap-setup-url").exists());
}
