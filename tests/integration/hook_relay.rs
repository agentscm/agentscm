//! Real hook and MCP processes, including fallback and non-idempotent failure boundaries.
use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use agentscm::backend::LocalBackend;
use agentscm::hub::session_lifecycle::{EndReason, LifecycleEnd, LifecycleRegister};
use agentscm::hub::store::{self, ForgeIdentity, Store, mint_agent_token, unix_now};
use agentscm::hub::{HubState as Hub, router};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, Uri};
use axum::{Json, Router, body::Bytes};
use serde_json::{Value, json};
use tempfile::TempDir;

const TOKEN: &str = "synthetic-relay-token";
const WAIT: Duration = Duration::from_secs(8);

struct Seen {
    peer: SocketAddr,
    uri: String,
    headers: HeaderMap,
    body: Vec<u8>,
}

#[derive(Clone)]
struct HubState {
    send: mpsc::Sender<Seen>,
    stalled: Arc<AtomicBool>,
}

async fn answer(
    State(state): State<HubState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Json<Value> {
    let payload: Value = serde_json::from_slice(&body).unwrap();
    let hook = uri.path().starts_with("/v1/hub/hook/");
    let _ = state.send.send(Seen {
        peer,
        uri: uri.to_string(),
        headers,
        body: body.to_vec(),
    });
    if hook && state.stalled.load(Ordering::SeqCst) {
        std::future::pending::<()>().await;
    }
    Json(if hook {
        json!({"hookSpecificOutput": {
            "hookEventName": payload["hook_event_name"],
            "additionalContext": "synthetic Hub reply"
        }})
    } else {
        json!({"jsonrpc":"2.0", "id":payload["id"], "result":{}})
    })
}

struct Fixture {
    temp: TempDir,
    root: PathBuf,
    config: PathBuf,
    token: PathBuf,
    hub: String,
    seen: Receiver<Seen>,
    stalled: Arc<AtomicBool>,
    server: tokio::task::JoinHandle<()>,
}

fn private_file(file: &Path, bytes: &[u8]) {
    std::fs::write(file, bytes).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

impl Fixture {
    async fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("checkout");
        std::fs::create_dir(&root).unwrap();
        for args in [
            vec!["init", "--quiet"],
            vec![
                "remote",
                "add",
                "origin",
                "https://github.com/acme/widgets.git",
            ],
        ] {
            assert!(
                Command::new("git")
                    .current_dir(&root)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let root = root.canonicalize().unwrap();
        let config = temp.path().join("config");
        let directory = config.join("agentscm");
        std::fs::create_dir_all(&directory).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for directory in [&config, &directory] {
                std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
                    .unwrap();
            }
        }
        let token = directory.join("token");
        private_file(&token, TOKEN.as_bytes());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hub = format!("http://{}", listener.local_addr().unwrap());
        let (send, seen) = mpsc::channel();
        let stalled = Arc::new(AtomicBool::new(false));
        let app = Router::new().fallback(answer).with_state(HubState {
            send,
            stalled: stalled.clone(),
        });
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        private_file(
            &directory.join("connections.json"),
            &serde_json::to_vec(&json!({
                "version":1, "connections":[{
                    "root":root, "origin_host":"github.com", "hub":hub,
                    "repo":"acme/widgets", "token_file":token, "report_completion":true
                }]
            }))
            .unwrap(),
        );
        Self {
            temp,
            root,
            config,
            token,
            hub,
            seen,
            stalled,
            server,
        }
    }

    /// A real Hub over SQLite: its store, the agent token's id and the router to serve.
    fn real_hub(&self) -> (Arc<dyn Store>, String, Router) {
        let database = self.temp.path().join("hub.sqlite");
        let store = store::open(&format!("sqlite://{}", database.display())).unwrap();
        let identity = ForgeIdentity {
            provider: "github".into(),
            host: "github.com".into(),
            user_id: 1,
        };
        let user = store.upsert_user(&identity, "synthetic-user").unwrap();
        let (token, secret) =
            mint_agent_token(&*store, &user.id, "synthetic-agent", "acme/widgets", 3600).unwrap();
        private_file(&self.token, secret.expose().as_bytes());
        let objects = LocalBackend::open(self.temp.path().join("objects")).unwrap();
        let app = router(Hub::new(store.clone(), Arc::new(objects)));
        (store, token, app)
    }

    /// Replaces the synthetic Hub with `app` and points the connection at it.
    async fn serve(&mut self, app: Router) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        self.hub = format!("http://{}", listener.local_addr().unwrap());
        self.server.abort();
        self.server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        private_file(
            &self.config.join("agentscm/connections.json"),
            &serde_json::to_vec(&json!({
                "version":1, "connections":[{
                    "root":self.root, "origin_host":"github.com", "hub":self.hub,
                    "repo":"acme/widgets", "token_file":self.token
                }]
            }))
            .unwrap(),
        );
    }

    fn command(&self, binary: &Path) -> Command {
        let mut command = Command::new(binary);
        command
            .env_clear()
            .envs(std::env::var_os("SystemRoot").map(|value| ("SystemRoot", value)))
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.temp.path())
            .env("USERPROFILE", self.temp.path())
            .env("XDG_CONFIG_HOME", &self.config)
            .current_dir(&self.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn host(&self) -> Host {
        let mut child = self
            .command(Path::new(env!("CARGO_BIN_EXE_agentscm")))
            .args(["client", "mcp"])
            .spawn()
            .unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut host = Host { child, output };
        writeln!(
            host.child.stdin.as_mut().unwrap(),
            "{}",
            json!({"jsonrpc":"2.0", "id":1, "method":"ping"})
        )
        .unwrap();
        let mut reply = String::new();
        host.output.read_line(&mut reply).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&reply).unwrap()["result"],
            json!({})
        );
        host
    }

    fn hook(&self, event: &str, plugin: bool, extra: impl FnOnce(&mut Command)) -> Hook {
        let mut command = self.command(Path::new(env!("CARGO_BIN_EXE_agentscm")));
        command.args(["hook", "claude"]);
        if plugin {
            command.arg("--client-connection");
        } else {
            command
                .args(["--hub-url", &self.hub, "--repo", "acme/widgets"])
                .env("AGENTSCM_HUB_TOKEN", TOKEN);
        }
        extra(&mut command);
        let body = format!(
            "  {{ \"hook_event_name\":\"{event}\", \"session_id\":\"synthetic-session\", \"cwd\":{}, \"tool_name\":\"Edit\", \"tool_input\":{{\"file_path\":\"src/synthetic.rs\"}} }}\n",
            serde_json::to_string(&self.root).unwrap()
        );
        let started = Instant::now();
        let mut child = command.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(body.as_bytes())
            .unwrap();
        Hook {
            child,
            started,
            body,
        }
    }

    fn received(&self) -> Seen {
        self.seen.recv_timeout(WAIT).unwrap()
    }

    fn only_hook(&self) -> Seen {
        let seen = self.received();
        assert_eq!(seen.uri, "/v1/hub/hook/claude?repo=acme%2Fwidgets");
        assert!(self.seen.recv_timeout(Duration::from_millis(50)).is_err());
        seen
    }

    /// The relay's pooled Hub connection. The host answers MCP before its relay has bound, and a
    /// hook that finds no relay sends directly, so wait for two hooks in a row on one connection.
    async fn relay_owner(&self) -> SocketAddr {
        let started = Instant::now();
        let mut previous = None;
        loop {
            self.hook("PreToolUse", true, |_| {}).finish(true);
            let peer = self.only_hook().peer;
            if previous == Some(peer) {
                return peer;
            }
            assert!(
                started.elapsed() < WAIT,
                "the relay must start pooling hooks"
            );
            previous = Some(peer);
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// The next hook that reaches the Hub on the relay's pooled connection, with the stdin it was
    /// sent. A hook whose 10 ms relay probe misses on a loaded runner falls back to its own direct
    /// connection, which is correct, so send again until a hook is seen on `owner`.
    fn via_relay(
        &self,
        owner: SocketAddr,
        plugin: bool,
        extra: impl Fn(&mut Command),
    ) -> (Seen, String) {
        let started = Instant::now();
        loop {
            let hook = self.hook("PreToolUse", plugin, &extra);
            let raw = hook.body.clone();
            hook.finish(true);
            let seen = self.only_hook();
            if seen.peer == owner {
                return (seen, raw);
            }
            assert!(
                started.elapsed() < WAIT,
                "separate hook processes must reuse the relay connection"
            );
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

struct Host {
    child: Child,
    output: BufReader<ChildStdout>,
}

impl Host {
    fn stop(&mut self) {
        drop(self.child.stdin.take());
        assert!(self.child.wait().unwrap().success());
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Hook {
    child: Child,
    started: Instant,
    body: String,
}

/// How a hook that could not coordinate reports it.
#[derive(Clone, Copy)]
enum Failure {
    /// The relay died after accepting the request: a failed request, not a slow Hub.
    Unreachable,
    /// The Hub accepted the request and stayed silent until the hook's budget ran out.
    NoAnswer,
}

impl Hook {
    fn finish(self, success: bool) -> Duration {
        self.finish_as((!success).then_some(Failure::Unreachable))
    }

    fn finish_as(self, failure: Option<Failure>) -> Duration {
        let success = failure.is_none();
        let output = self.child.wait_with_output().unwrap();
        let elapsed = self.started.elapsed();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        let context = reply["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        if success {
            assert!(context.contains("synthetic Hub reply"), "{reply}");
        } else {
            assert!(
                context.contains("coordination unknown (hub http://127.0.0.1:"),
                "{reply}"
            );
            match failure {
                Some(Failure::Unreachable) => {
                    assert!(
                        context.contains(" unreachable (hub request failed);"),
                        "{reply}"
                    );
                }
                _ => {
                    // The Hub was asked, so the notice says how long it waited and how much
                    // of the budget local checks had used first, and does not blame the network.
                    assert!(
                        context.contains(" did not answer within ")
                            && context.contains(" ms went to local checks first)"),
                        "{reply}"
                    );
                    assert!(!context.contains("unreachable"), "{reply}");
                }
            }
            assert!(
                reply["hookSpecificOutput"]
                    .get("permissionDecision")
                    .is_none()
            );
            assert!(reply.get("decision").is_none());
        }
        elapsed
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_hooks_share_the_relays_own_pool_and_keep_legacy_bytes_and_rotated_tokens() {
    let fixture = Fixture::new().await;
    let mut host = fixture.host();
    let warm = fixture.received();
    assert!(warm.uri.starts_with("/mcp?"));
    let owner = fixture.relay_owner().await;
    assert_ne!(
        owner, warm.peer,
        "relay and MCP must have independent pools"
    );
    for plugin in [true, false] {
        let (seen, raw) = fixture.via_relay(owner, plugin, |_| {});
        assert_eq!(seen.headers["authorization"], format!("Bearer {TOKEN}"));
        if plugin {
            assert!(seen.headers.contains_key("x-agentscm-client"));
            assert!(
                seen.headers
                    .contains_key(agentscm::hub::insights::COMPLETION_HEADER)
            );
            assert!(!seen.headers.contains_key("x-agentscm-root"));
        } else {
            assert_eq!(seen.body, raw.as_bytes());
            assert!(seen.headers.contains_key("x-agentscm-root"));
        }
    }
    private_file(&fixture.token, b"synthetic-rotated-token");
    let (rotated, _) = fixture.via_relay(owner, true, |_| {});
    assert_eq!(
        rotated.headers["authorization"],
        "Bearer synthetic-rotated-token"
    );
    host.stop();
    fixture.hook("PreToolUse", true, |_| {}).finish(true);
    assert_ne!(
        fixture.only_hook().peer,
        owner,
        "stdio EOF must release the relay"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_or_proxy_or_binary_mismatched_relays_fall_back_without_loss() {
    let fixture = Fixture::new().await;
    fixture.hook("PreToolUse", true, |_| {}).finish(true);
    fixture.only_hook();
    let _host = fixture.host();
    fixture.received();
    let owner = fixture.relay_owner().await;
    fixture
        .hook("PreToolUse", true, |command| {
            command.env("NO_PROXY", "127.0.0.1");
        })
        .finish(true);
    assert_ne!(fixture.only_hook().peer, owner);
    let binary = fixture
        .temp
        .path()
        .join(if cfg!(windows) { "other.exe" } else { "other" });
    std::fs::copy(env!("CARGO_BIN_EXE_agentscm"), &binary).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&binary)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1000))
        .unwrap();
    fixture
        .hook("PreToolUse", true, |command| {
            *command = fixture.command(&binary);
            command.args(["hook", "claude", "--client-connection"]);
        })
        .finish(true);
    assert_ne!(fixture.only_hook().peer, owner);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_host_takes_over_when_the_owners_stdio_ends() {
    let fixture = Fixture::new().await;
    let mut first = fixture.host();
    fixture.received();
    let owner = fixture.relay_owner().await;
    let _second = fixture.host();
    let standby = fixture.received().peer;
    fixture.via_relay(owner, true, |_| {});
    first.stop();
    let started = Instant::now();
    let mut previous = None;
    loop {
        fixture.hook("PreToolUse", true, |_| {}).finish(true);
        let successor = fixture.only_hook().peer;
        assert_ne!(successor, owner);
        assert_ne!(successor, standby, "standby's MCP pool stays independent");
        if previous == Some(successor) {
            break;
        }
        assert!(
            started.elapsed() < WAIT,
            "standby must take over and pool hooks"
        );
        previous = Some(successor);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accepted_then_dead_is_not_resent_and_wedged_calls_keep_the_hook_deadlines() {
    for (event, kill, budget) in [
        ("PreToolUse", true, Duration::from_millis(2500)),
        ("PreToolUse", false, Duration::from_millis(2500)),
        ("SessionStart", false, Duration::from_millis(3500)),
    ] {
        let fixture = Fixture::new().await;
        let mut host = fixture.host();
        fixture.received();
        let owner = fixture.relay_owner().await;
        fixture.stalled.store(true, Ordering::SeqCst);
        let hook = fixture.hook(event, true, |_| {});
        assert_eq!(
            fixture.received().peer,
            owner,
            "must accept the hook before the failure"
        );
        if kill {
            host.child.kill().unwrap();
            host.child.wait().unwrap();
        }
        let failure = if kill {
            Failure::Unreachable
        } else {
            Failure::NoAnswer
        };
        let elapsed = hook.finish_as(Some(failure));
        assert!(
            elapsed <= budget + Duration::from_millis(500),
            "{elapsed:?} > {budget:?}"
        );
        if !kill {
            assert!(elapsed >= budget - Duration::from_millis(300));
        }
        assert!(
            fixture
                .seen
                .recv_timeout(Duration::from_millis(100))
                .is_err(),
            "accepted call must never be resent"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_real_hub_registers_and_ends_a_session_over_the_relay_pool() {
    let mut fixture = Fixture::new().await;
    let (_, _, app) = fixture.real_hub();
    let (send, seen) = mpsc::channel();
    fixture.seen = seen;
    let app = app.layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let _ = send.send(Seen {
                peer: request
                    .extensions()
                    .get::<ConnectInfo<SocketAddr>>()
                    .unwrap()
                    .0,
                uri: request.uri().to_string(),
                headers: request.headers().clone(),
                body: Vec::new(),
            });
            async move { next.run(request).await }
        },
    ));
    fixture.serve(app).await;
    let _host = fixture.host();
    let mcp = fixture.received().peer;
    // Sends one hook and returns the connection its Hub request came on. Capture also asks,
    // once, whether the repository shares agent conversations.
    let send = |event: &str| {
        let output = fixture
            .hook(event, true, |_| {})
            .child
            .wait_with_output()
            .unwrap();
        assert!(output.status.success());
        // Hooks fail open, so the hook may exit before its request lands: wait for that request
        // itself (up to WAIT), then take whatever else has already arrived.
        let hook_uri = "/v1/hub/hook/claude?repo=acme%2Fwidgets";
        let mut seen = Vec::new();
        loop {
            let next = fixture.received();
            let hook = next.uri == hook_uri;
            seen.push(next);
            if hook {
                break;
            }
        }
        seen.extend(std::iter::from_fn(|| fixture.seen.try_recv().ok()));
        let (hooks, rest): (Vec<_>, Vec<_>) = seen.into_iter().partition(|s| s.uri == hook_uri);
        assert_eq!(hooks.len(), 1);
        assert!(
            rest.iter().all(|s| matches!(
                s.uri.as_str(),
                "/v1/hub/repos/acme%2Fwidgets/conversation-sharing"
                    | "/v1/hub/whoami"
                    | "/v1/hub/cooperation/state"
                    | "/v1/hub/cooperation/register"
                    | "/v1/hub/cooperation/end"
            )),
            "{:?}",
            rest.iter().map(|s| &s.uri).collect::<Vec<_>>()
        );
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        (hooks[0].peer, reply)
    };
    // The host answers MCP before its relay has bound, and a hook that finds no relay sends
    // directly on a connection of its own: wait for two hooks in a row on one connection.
    let started = Instant::now();
    let mut previous = None;
    let owner = loop {
        let (peer, _) = send("PreToolUse");
        if previous == Some(peer) {
            break peer;
        }
        assert!(
            started.elapsed() < WAIT,
            "the relay must start pooling hooks"
        );
        previous = Some(peer);
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert_ne!(owner, mcp);
    let (peer, reply) = send("SessionStart");
    if cfg!(unix) {
        let ctx = reply["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or_default();
        assert!(!ctx.contains("native session ID"), "{reply}");
    } else {
        assert!(
            reply["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap()
                .contains("native session ID")
        );
    }
    assert_eq!(
        peer, owner,
        "SessionStart must reuse the relay's pooled connection"
    );
    let (peer, reply) = send("SessionEnd");
    assert_eq!(reply, json!({}));
    assert_eq!(
        peer, owner,
        "SessionEnd must reuse the relay's pooled connection"
    );
}

/// The one saved session record under `config`, as JSON, with the path it is saved at.
#[cfg(unix)]
fn session_route(config: &Path) -> (PathBuf, Value) {
    let mut files = std::fs::read_dir(config.join("agentscm/session-routes"))
        .unwrap()
        .map(|entry| entry.unwrap().path());
    let (file, none) = (files.next().unwrap(), files.next());
    assert!(none.is_none(), "one session was saved");
    let record = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    (file, record)
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_capability_check_nearing_its_end_is_renewed_after_the_hub_request() {
    let mut fixture = Fixture::new().await;
    let (_, _, app) = fixture.real_hub();
    let (send, seen) = mpsc::channel();
    fixture.seen = seen;
    let app = app.layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let _ = send.send(Seen {
                peer: request
                    .extensions()
                    .get::<ConnectInfo<SocketAddr>>()
                    .unwrap()
                    .0,
                uri: request.uri().path().to_owned(),
                headers: request.headers().clone(),
                body: Vec::new(),
            });
            async move { next.run(request).await }
        },
    ));
    fixture.serve(app).await;
    let _host = fixture.host();
    let output = fixture
        .hook("SessionStart", true, |_| {})
        .child
        .wait_with_output()
        .unwrap();
    assert!(output.status.success());
    let checked_at = |config: &Path| {
        let (_, record) = session_route(config);
        assert_eq!(record["lifecycle"]["registered"], true, "{record}");
        record["lifecycle"]["protocol_checked_at"].as_i64().unwrap()
    };
    // (seconds since the last check, whether the check precedes the Hub request): the 300 s
    // bound is the Hub's, so a hook renews a check that is older than it before asking.
    for (age, renewed_first) in [(270, false), (400, true)] {
        let (file, mut record) = session_route(&fixture.config);
        record["lifecycle"]["protocol_checked_at"] = json!(unix_now() - age);
        std::fs::write(&file, serde_json::to_vec(&record).unwrap()).unwrap();
        while fixture.seen.try_recv().is_ok() {}
        let output = fixture
            .hook("PreToolUse", true, |_| {})
            .child
            .wait_with_output()
            .unwrap();
        assert!(output.status.success());
        let paths: Vec<_> = fixture
            .seen
            .try_iter()
            .map(|seen| seen.uri)
            .filter(|uri| uri == "/v1/hub/whoami" || uri.starts_with("/v1/hub/hook/"))
            .collect();
        let order = if renewed_first {
            ["/v1/hub/whoami", "/v1/hub/hook/claude"]
        } else {
            ["/v1/hub/hook/claude", "/v1/hub/whoami"]
        };
        assert_eq!(paths, order, "check {age} s old");
        assert!(
            unix_now() - checked_at(&fixture.config) < 10,
            "the check is fresh again after the hook, as MCP and the next hook rely on it"
        );
    }
}

/// The Hub records an incarnation the client never hears of, as when a registration reply is
/// lost, so the client's saved incarnation is stale.
fn unseen_incarnation(store: &dyn Store, token: &str, key: &str) -> String {
    let now = unix_now();
    let current = store.lifecycle_get(token, "synthetic-session", now);
    let request = LifecycleRegister {
        session: "synthetic-session".into(),
        start_nonce: key.into(),
        operation_id: key.into(),
        observed_at: now,
        expected_incarnation: current.unwrap().map(|view| view.incarnation),
        qualified: false,
    };
    let view = store.lifecycle_register(token, &request, now).unwrap();
    view.incarnation
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_session_with_a_stale_incarnation_gets_its_work_back() {
    let mut fixture = Fixture::new().await;
    let (store, token, app) = fixture.real_hub();
    // While `racing`, the Hub moves on after every state read, so the retry is refused too.
    let racing = Arc::new(AtomicBool::new(false));
    let registrations = Arc::new(AtomicUsize::new(0));
    let layer = axum::middleware::from_fn({
        let (store, token) = (store.clone(), token.clone());
        let (racing, registrations) = (racing.clone(), registrations.clone());
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let (store, token) = (store.clone(), token.clone());
            let path = request.uri().path().to_owned();
            if path == "/v1/hub/cooperation/register" {
                registrations.fetch_add(1, Ordering::SeqCst);
            }
            let race = racing.load(Ordering::SeqCst) && path == "/v1/hub/cooperation/state";
            async move {
                let response = next.run(request).await;
                if race {
                    unseen_incarnation(&*store, &token, "raced");
                }
                response
            }
        }
    });
    fixture.serve(app.layer(layer)).await;

    let hook = |event| fixture.hook(event, true, |_| {}).child.wait_with_output();
    let start = |arguments: &Value| {
        let mut host = fixture.host();
        let call = json!({"jsonrpc":"2.0", "id":2, "method":"tools/call",
            "params":{"name":"agentscm_start", "arguments":arguments}});
        writeln!(host.child.stdin.as_mut().unwrap(), "{call}").unwrap();
        let mut reply = String::new();
        host.output.read_line(&mut reply).unwrap();
        host.stop();
        serde_json::from_str::<Value>(&reply).unwrap()["result"].take()
    };

    assert!(hook("SessionStart").unwrap().status.success());
    let mut arguments = json!({"task":"tune parser", "session":"synthetic-session",
        "branch":"fix/parser", "paths":["src/parser.rs"]});
    let started = start(&arguments);
    let claimed = &started["structuredContent"]["claim_acquired"];
    assert_eq!(*claimed, true, "{started}");
    arguments["work_id"] = started["structuredContent"]["work"]["item"]["id"].clone();

    assert!(hook("SessionEnd").unwrap().status.success());
    let end = LifecycleEnd {
        session: "synthetic-session".into(),
        incarnation: unseen_incarnation(&*store, &token, "lost-reply"),
        operation_id: "lost-end".into(),
        observed_at: unix_now(),
        reason: EndReason::ExplicitEnd,
        work: store
            .lifecycle_fences(&token, "synthetic-session", unix_now())
            .unwrap(),
    };
    store.lifecycle_end(&token, &end, unix_now()).unwrap();

    assert!(hook("SessionStart").unwrap().status.success());
    let resumed = start(&arguments);
    let claimed = &resumed["structuredContent"]["claim_acquired"];
    assert_eq!(*claimed, true, "{resumed}");

    // Stale again, and the Hub keeps moving: one retry, then the client gives up.
    unseen_incarnation(&*store, &token, "stale-again");
    // ponytail: Windows has no process table (`client_session::read_table`), so its MCP host
    // never ties itself to the native session and sends no incarnation for the Hub to refuse.
    if cfg!(unix) {
        let refused = start(&arguments);
        assert_eq!(refused["isError"], true, "{refused}");
        let code = &refused["structuredContent"]["error"]["code"];
        assert_eq!(*code, "invalid_session", "{refused}");
        let text = refused["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("agentscm_start"), "{refused}");
    }

    racing.store(true, Ordering::SeqCst);
    registrations.store(0, Ordering::SeqCst);
    assert!(hook("SessionStart").unwrap().status.success());
    assert_eq!(registrations.load(Ordering::SeqCst), 2);
}

/// What an update does: point `~/.agentscm/bin/agentscm` at another version (a symlink on Unix,
/// a byte-identical versioned copy on Windows). A running daemon's own image is only moved aside,
/// never written: Windows refuses writes to a running executable.
fn install_other_version(home: &Path) {
    let bin = home.join(".agentscm").join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let suffix = std::env::consts::EXE_SUFFIX;
    let link = bin.join(format!("agentscm{suffix}"));
    if link.exists() {
        std::fs::rename(&link, bin.join(format!("running{suffix}"))).unwrap();
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(format!("agentscm-0.0.1{suffix}"), &link).unwrap();
    #[cfg(not(unix))]
    for copy in [link, bin.join(format!("agentscm-0.0.1{suffix}"))] {
        std::fs::copy(env!("CARGO_BIN_EXE_agentscm"), copy).unwrap();
    }
}

/// #951: `client run --on-demand` hosts the relay without any MCP host, reports itself in
/// `client service status`, and drains then exits once an update installs another version.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_demand_daemon_hosts_the_relay_reports_status_and_exits_when_superseded() {
    let fixture = Fixture::new().await;
    let binary = fixture.temp.path().join(if cfg!(windows) {
        "daemon.exe"
    } else {
        "daemon"
    });
    std::fs::copy(env!("CARGO_BIN_EXE_agentscm"), &binary).unwrap();
    let mut daemon = fixture
        .command(&binary)
        .args([
            "--no-telemetry",
            "client",
            "run",
            "--on-demand",
            &fixture.hub,
        ])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let hook = || {
        fixture.hook("PreToolUse", true, |command| {
            *command = fixture.command(&binary);
            command.args(["hook", "claude", "--client-connection"]);
        })
    };
    let started = Instant::now();
    let mut previous = None;
    let owner = loop {
        hook().finish(true);
        let peer = fixture.only_hook().peer;
        if previous == Some(peer) {
            break peer;
        }
        assert!(
            started.elapsed() < WAIT,
            "the daemon must start pooling hooks"
        );
        previous = Some(peer);
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    fixture.via_relay(owner, true, |command| {
        *command = fixture.command(&binary);
        command.args(["hook", "claude", "--client-connection"]);
    });
    let status = loop {
        let output = fixture
            .command(&binary)
            .args(["--no-telemetry", "client", "service", "status"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let status: Value = serde_json::from_slice(&output.stdout).unwrap();
        // The owning daemon takes the journal on its first owned tick (Windows keeps none).
        if status["daemons"][0]["owns_journal"] == cfg!(unix) {
            break status;
        }
        assert!(started.elapsed() < WAIT, "{status}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(status["daemons"][0]["pid"], daemon.id());
    assert!(status["daemons"][0]["uptime_secs"].is_u64());
    install_other_version(fixture.temp.path());
    let stopping = Instant::now();
    let exited = loop {
        if let Some(exit) = daemon.try_wait().unwrap() {
            break exit;
        }
        assert!(stopping.elapsed() < WAIT, "a superseded daemon must exit");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(exited.success());
    let output = fixture
        .command(&binary)
        .args(["--no-telemetry", "client", "service", "status"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        status["daemons"],
        json!([]),
        "a clean exit removes its record"
    );
    std::fs::remove_dir_all(fixture.temp.path().join(".agentscm")).unwrap();
    hook().finish(true);
    assert_ne!(
        fixture.only_hook().peer,
        owner,
        "with the daemon gone the next hook goes direct"
    );

    // A killed daemon (no drain) also leaves the next hook working.
    let mut daemon = fixture
        .command(&binary)
        .args([
            "--no-telemetry",
            "client",
            "run",
            "--on-demand",
            &fixture.hub,
        ])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let started = Instant::now();
    let mut previous = None;
    let owner = loop {
        hook().finish(true);
        let peer = fixture.only_hook().peer;
        if previous == Some(peer) {
            break peer;
        }
        assert!(
            started.elapsed() < WAIT,
            "the daemon must start pooling hooks"
        );
        previous = Some(peer);
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    hook().finish(true);
    assert_ne!(fixture.only_hook().peer, owner);
}

/// #951: a hook from the managed install (`~/.agentscm/bin`) that finds no relay sends directly
/// and spawns the detached daemon, which later hooks then reach.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_managed_install_hook_spawns_the_daemon_that_later_hooks_reach() {
    let fixture = Fixture::new().await;
    let bin = fixture.temp.path().join(".agentscm").join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let binary = bin.join(if cfg!(windows) {
        "agentscm.exe"
    } else {
        "agentscm"
    });
    std::fs::copy(env!("CARGO_BIN_EXE_agentscm"), &binary).unwrap();
    let hook = || {
        fixture.hook("PreToolUse", true, |command| {
            *command = fixture.command(&binary);
            command.env("AGENTSCM_NO_AUTO_UPDATE", "1").args([
                "hook",
                "claude",
                "--client-connection",
            ]);
        })
    };
    // Status only reads files; run it from the build binary, since the update below moves the
    // managed copy aside.
    let status = |phase: &str| -> Value {
        let output = fixture
            .command(Path::new(env!("CARGO_BIN_EXE_agentscm")))
            .env("AGENTSCM_NO_AUTO_UPDATE", "1")
            .args(["--no-telemetry", "client", "service", "status"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{phase} {:?} {}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };
    // This hook spawns the daemon. Bound its wait: a daemon that inherited the hook's pipes
    // would hold them open until its 10-minute idle exit.
    let first = hook();
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(first.finish(true));
    });
    finished
        .recv_timeout(Duration::from_secs(60))
        .expect("the spawning hook must exit without waiting on the daemon");
    let direct = fixture.only_hook().peer;
    let started = Instant::now();
    let mut previous = None;
    let owner = loop {
        hook().finish(true);
        let peer = fixture.only_hook().peer;
        if previous == Some(peer) {
            break peer;
        }
        assert!(
            started.elapsed() < WAIT,
            "the spawned daemon must pool hooks"
        );
        previous = Some(peer);
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_ne!(owner, direct, "the first hook went direct");
    let daemons = loop {
        let daemons = status("running")["daemons"].clone();
        if daemons.as_array().is_some_and(|daemons| daemons.len() == 1) {
            break daemons;
        }
        assert!(started.elapsed() < WAIT, "{daemons}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    // Fixture hooks carry no native session header, so only the field's presence is checked here;
    // `hook_relay_daemon_test` covers the count.
    assert!(daemons[0]["connected_sessions"].is_u64());
    // Supersede it (an update) so it drains, exits and frees the temporary directory.
    install_other_version(fixture.temp.path());
    let stopping = Instant::now();
    while status("superseded")["daemons"] != json!([]) {
        assert!(stopping.elapsed() < WAIT, "a superseded daemon must exit");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Install the build as the managed binary: a versioned file and its link on Unix; on Windows,
/// as an update does, copy the new one beside it, move the running copy aside and rename the new
/// one in, so a shim never reads a half-copied file.
fn install_managed(bin: &Path, version: &str) {
    std::fs::create_dir_all(bin).unwrap();
    let suffix = std::env::consts::EXE_SUFFIX;
    let link = bin.join(format!("agentscm{suffix}"));
    #[cfg(unix)]
    {
        let versioned = format!("agentscm-{version}");
        std::fs::copy(env!("CARGO_BIN_EXE_agentscm"), bin.join(&versioned)).unwrap();
        let next = bin.join("agentscm.next");
        std::os::unix::fs::symlink(&versioned, &next).unwrap();
        std::fs::rename(next, link).unwrap();
    }
    #[cfg(not(unix))]
    {
        let next = bin.join(format!("agentscm.next{suffix}"));
        // Written fresh, as a download is: `fs::copy` keeps the source's times, and NTFS hands
        // the old creation time back on the rename in, so the link's stamp would not change.
        let mut source = std::fs::File::open(env!("CARGO_BIN_EXE_agentscm")).unwrap();
        std::io::copy(&mut source, &mut std::fs::File::create(&next).unwrap()).unwrap();
        if link.exists() {
            std::fs::rename(&link, bin.join(format!("agentscm-previous-{version}.old"))).unwrap();
        }
        std::fs::rename(next, link).unwrap();
    }
}

/// #951: five agent sessions on the managed install's thin `client mcp` shim keep answering
/// every call while an update lands, and each reloads its server and replays `initialize`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shim_sessions_keep_every_call_across_an_update() {
    let fixture = Fixture::new().await;
    let bin = fixture.temp.path().join(".agentscm").join("bin");
    install_managed(&bin, "1.0.0");
    let link = bin.join(format!("agentscm{}", std::env::consts::EXE_SUFFIX));
    // Driven by what the Hub sees, under one deadline: all five sessions initialize, the update
    // lands, all five initialize again on their new servers, and then each keeps calling.
    let deadline = Instant::now() + Duration::from_secs(60);
    let reloaded = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let (finished, results) = mpsc::channel();
    for _ in 0..5 {
        let mut child = fixture
            .command(&link)
            .env("AGENTSCM_NO_AUTO_UPDATE", "1")
            .args(["--no-telemetry", "client", "mcp"])
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let mut input = child.stdin.take().unwrap();
        let (reloaded, done, finished) = (reloaded.clone(), done.clone(), finished.clone());
        std::thread::spawn(move || {
            let call = |input: &mut std::process::ChildStdin,
                        output: &mut BufReader<ChildStdout>,
                        message: Value| {
                writeln!(input, "{message}").unwrap();
                let mut reply = String::new();
                output.read_line(&mut reply).unwrap();
                let reply: Value = serde_json::from_str(&reply).unwrap();
                assert_eq!(reply["id"], message["id"], "{reply}");
                assert!(reply["error"].is_null(), "no call drops: {reply}");
            };
            call(
                &mut input,
                &mut output,
                json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
                    "protocolVersion":"2025-06-18","capabilities":{},
                    "clientInfo":{"name":"synthetic-agent","version":"1"}}}),
            );
            writeln!(
                input,
                "{}",
                json!({"jsonrpc":"2.0","method":"notifications/initialized"})
            )
            .unwrap();
            let (mut id, mut after_reload) = (0, 0);
            // Until told to stop, and at least one call on the new server, however slow.
            while !done.load(Ordering::SeqCst) || after_reload == 0 {
                let counts = reloaded.load(Ordering::SeqCst);
                id += 1;
                call(
                    &mut input,
                    &mut output,
                    json!({"jsonrpc":"2.0","id":id,"method":"ping"}),
                );
                after_reload += usize::from(counts);
                std::thread::sleep(Duration::from_millis(20));
            }
            drop(input);
            assert!(child.wait().unwrap().success());
            let _ = finished.send(after_reload);
        });
    }
    let initialize = |seen: &Seen| {
        serde_json::from_slice::<Value>(&seen.body).is_ok_and(|body| body["method"] == "initialize")
    };
    let await_initializes = |count: usize, what: &str| {
        let mut seen_count = 0;
        while seen_count < count {
            let left = deadline.saturating_duration_since(Instant::now());
            let seen = fixture.seen.recv_timeout(left).expect(what);
            seen_count += usize::from(initialize(&seen));
        }
    };
    await_initializes(5, "every session initializes");
    install_managed(&bin, "1.0.1");
    await_initializes(5, "each session initializes again on its new server");
    reloaded.store(true, Ordering::SeqCst);
    // Watch for more than two of the shim's 2 s update checks, so a session that reloads again
    // shows it. This window only limits detection: no assertion waits on it.
    tokio::time::sleep(Duration::from_millis(4500)).await;
    done.store(true, Ordering::SeqCst);
    for _ in 0..5 {
        let left = deadline.saturating_duration_since(Instant::now());
        // A session only finishes after calling its new server.
        results
            .recv_timeout(left)
            .expect("every session finishes without a dropped call");
    }
    assert!(
        !std::iter::from_fn(|| fixture.seen.try_recv().ok()).any(|seen| initialize(&seen)),
        "each session reloads once"
    );
}

/// #951: an agent that writes its calls and closes its input at once (a piped one-shot use)
/// still gets every reply through the shim.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shim_answers_calls_sent_just_before_the_agent_closes_its_input() {
    let fixture = Fixture::new().await;
    let bin = fixture.temp.path().join(".agentscm").join("bin");
    install_managed(&bin, "1.0.0");
    let mut child = fixture
        .command(&bin.join(format!("agentscm{}", std::env::consts::EXE_SUFFIX)))
        .env("AGENTSCM_NO_AUTO_UPDATE", "1")
        .args(["--no-telemetry", "client", "mcp"])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    for id in 1..=3 {
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":"ping"})
        )
        .unwrap();
    }
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let ids: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["id"].clone())
        .collect();
    assert_eq!(ids, [json!(1), json!(2), json!(3)]);
}
