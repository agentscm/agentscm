//! The real `agentscm hook` binary against a stub hub: it always exits 0 with valid JSON.
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

const TOKEN: &str = "synthetic-hook-token";
const AGENTS: [&str; 5] = ["claude", "codex", "cursor", "copilot", "generic"];

#[derive(Debug)]
struct Seen {
    method: String,
    path: String,
    authorization: String,
    content_type: String,
    root: String,
    #[cfg_attr(not(unix), allow(dead_code))] // only unix-only tests read it
    pickup: String,
    body: Vec<u8>,
}

enum Reply {
    Status(u16, &'static str),
    Silent,
}

/// Serves one request on a loopback port, then reports what it saw.
fn stub(reply: Reply) -> (String, Receiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (send, seen) = channel();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let request = read_request(&mut stream);
        let _ = send.send(request);
        match reply {
            Reply::Status(status, body) => answer(&mut stream, status, body),
            Reply::Silent => thread::sleep(Duration::from_secs(8)),
        }
    });
    (url, seen)
}

fn answer(stream: &mut TcpStream, status: u16, body: &str) {
    let text = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(text.as_bytes());
}

/// Serves every request on a loopback port with what `respond` says for it, and reports each.
#[cfg(unix)]
fn serve(respond: impl Fn(&Seen) -> (u16, Value) + Send + 'static) -> (String, Receiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (send, seen) = channel();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let request = read_request(&mut stream);
            let (status, body) = respond(&request);
            let _ = send.send(request);
            answer(&mut stream, status, &body.to_string());
        }
    });
    (url, seen)
}

fn read_request(stream: &mut TcpStream) -> Seen {
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let n = stream.read(&mut chunk).unwrap();
        data.extend_from_slice(&chunk[..n]);
        if let Some(at) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
        assert!(n > 0, "request ended before its headers did");
    };
    let head = String::from_utf8_lossy(&data[..head_end]).into_owned();
    let header = |name: &str| {
        head.lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case(name)
                    .then(|| value.trim().to_owned())
            })
            .unwrap_or_default()
    };
    let length: usize = header("content-length").parse().unwrap_or(0);
    while data.len() < head_end + length {
        let n = stream.read(&mut chunk).unwrap();
        assert!(n > 0, "request ended before its body did");
        data.extend_from_slice(&chunk[..n]);
    }
    let mut first = head.lines().next().unwrap().split(' ');
    Seen {
        method: first.next().unwrap().to_owned(),
        path: first.next().unwrap().to_owned(),
        authorization: header("authorization"),
        content_type: header("content-type"),
        root: header("x-agentscm-root"),
        pickup: header("x-agentscm-hook-pickup"),
        body: data[head_end..head_end + length].to_vec(),
    }
}

struct Run {
    code: Option<i32>,
    stdout: String,
    elapsed: Duration,
}

impl Run {
    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|_| panic!("stdout is not JSON: {:?}", self.stdout))
    }
}

/// Runs the binary with only the given environment, so a developer's real config is never read.
fn hook(args: &[&str], env: &[(&str, &str)], stdin: &[u8]) -> Run {
    let started = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentscm"))
        .arg("hook")
        .args(args)
        .env_clear()
        // Windows sockets fail to start without SystemRoot.
        .envs(std::env::var_os("SystemRoot").map(|v| ("SystemRoot", v)))
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains(TOKEN) && !String::from_utf8_lossy(&output.stderr).contains(TOKEN));
    Run {
        code: output.status.code(),
        stdout,
        elapsed: started.elapsed(),
    }
}

/// An empty config directory, as `HOME` and `XDG_CONFIG_HOME`.
fn home() -> TempDir {
    TempDir::new().unwrap()
}

fn base_env(home: &TempDir) -> Vec<(&'static str, String)> {
    let path = home.path().display().to_string();
    vec![
        ("HOME", path.clone()),
        ("USERPROFILE", path.clone()),
        ("XDG_CONFIG_HOME", path),
    ]
}

fn run_with(args: &[&str], extra: &[(&str, &str)], home: &TempDir, stdin: &[u8]) -> Run {
    let mut env: Vec<(&str, String)> = base_env(home);
    env.extend(extra.iter().map(|(k, v)| (*k, (*v).to_owned())));
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    hook(args, &env, stdin)
}

fn assert_unknown(run: &Run, agent: &str, reason: &str) {
    assert_eq!(run.code, Some(0));
    let out = run.json();
    assert!(out.is_object(), "{agent}: {out}");
    assert!(!run.stdout.contains("hub.json"));
    if reason.is_empty() {
        return;
    }
    let has_reason = run
        .stdout
        .contains(&format!("coordination unknown ({reason}"));
    let carries_text =
        out.get("hookSpecificOutput").is_some() || out.get("additional_context").is_some();
    assert!(has_reason || !carries_text, "{agent}: {out}");
}

const CLAUDE_PRE: &str = r#"{"hook_event_name":"PreToolUse","tool_name":"Edit","session_id":"s1","cwd":"/work/repo","tool_input":{"file_path":"/work/repo/src/a.rs"}}"#;

#[test]
fn inherited_claude_hook_routes_cursor_payload_to_cursor() {
    let (url, seen) = stub(Reply::Status(200, r#"{"additional_context":"checked"}"#));
    let dir = home();
    let payload = json!({"hook_event_name":"postToolUse", "cursor_version":"1", "conversation_id":"s1", "session_id":"s1", "workspace_roots":["/work/repo"], "tool_name":"Write", "tool_input":{"file_path":"/work/repo/a.rs"}});
    let run = run_with(
        &["claude", "--hub-url", &url],
        &[("AGENTSCM_HUB_TOKEN", TOKEN), ("CLAUDECODE", "1")],
        &dir,
        payload.to_string().as_bytes(),
    );
    assert_eq!(run.code, Some(0));
    assert_eq!(run.json()["additional_context"], "checked");
    assert_eq!(
        seen.recv_timeout(Duration::from_secs(2)).unwrap().path,
        "/v1/hub/hook/cursor"
    );
}

#[test]
fn inherited_claude_hook_skips_unknown_foreign_environment() {
    let dir = home();
    let run = run_with(
        &["claude", "--client-connection"],
        &[("DEVIN_PROJECT_DIR", "/work/repo"), ("CLAUDECODE", "1")],
        &dir,
        CLAUDE_PRE.as_bytes(),
    );
    assert_eq!(run.code, Some(0));
    assert_eq!(run.json(), json!({}));
}

#[test]
#[cfg(unix)]
fn inherited_cursor_hook_yields_only_to_its_owned_native_event() {
    for user_scope in [true, false] {
        let dir = home();
        let (url, seen) = serve(|_| (200, json!({})));
        let root = connected_checkout(&dir, &url);
        let nested = root.join("src");
        std::fs::create_dir(&nested).unwrap();
        let hook_dir = if user_scope { dir.path() } else { &root }.join(".cursor");
        std::fs::create_dir(&hook_dir).unwrap();
        let hooks = hook_dir.join("hooks.json");
        let owned = json!({"command":"'/opt/agentscm' --no-telemetry hook cursor --client-connection", "timeout":5});
        std::fs::write(
            &hooks,
            json!({"version":1,"hooks":{"postToolUse":[owned]}}).to_string(),
        )
        .unwrap();
        let mut payload = json!({"hook_event_name":"postToolUse", "cursor_version":"1", "conversation_id":"s1", "tool_name":"Write", "cwd":nested, "workspace_roots":[root], "tool_input":{"file_path":root.join("a.rs")}});
        for cwd in [nested.to_string_lossy().as_ref(), ""] {
            payload["cwd"] = json!(cwd);
            let run = run_with(
                &["claude", "--client-connection"],
                &[],
                &dir,
                payload.to_string().as_bytes(),
            );
            assert_eq!(run.code, Some(0));
            assert_eq!(run.json(), json!({}));
            assert!(seen.recv_timeout(Duration::from_millis(100)).is_err());
        }
        // An explicit destination is independent of the native client-connection registration.
        let run = run_with(
            &["claude", "--hub-url", &url],
            &[("AGENTSCM_HUB_TOKEN", TOKEN)],
            &dir,
            payload.to_string().as_bytes(),
        );
        assert_eq!(run.code, Some(0));
        assert_eq!(
            seen.try_iter()
                .filter(|request| request.path == "/v1/hub/hook/cursor")
                .count(),
            1
        );
        for registration in [
            json!({"preToolUse":[owned]}),
            json!({"postToolUse":[{"command":"helper"}]}),
            json!({"postToolUse":[{"command":owned["command"],"timeout":"invalid"}]}),
        ] {
            std::fs::write(
                &hooks,
                json!({"version":1,"hooks":registration}).to_string(),
            )
            .unwrap();
            let run = run_with(
                &["claude", "--client-connection"],
                &[],
                &dir,
                payload.to_string().as_bytes(),
            );
            assert_eq!(run.code, Some(0));
            assert_eq!(
                seen.try_iter()
                    .filter(|request| request.path == "/v1/hub/hook/cursor?repo=acme%2Fwidgets")
                    .count(),
                1,
                "scope={user_scope} registration={registration} reply={}",
                run.stdout
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn slow_host_process_lookup_preserves_configured_hook_routing() {
    use std::os::unix::fs::PermissionsExt;
    let dir = home();
    let ps = dir.path().join("ps");
    std::fs::write(&ps, "#!/bin/sh\n/bin/sleep 1\n").unwrap();
    std::fs::set_permissions(&ps, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (url, seen) = stub(Reply::Status(200, "{}"));
    let run = run_with(
        &["claude", "--hub-url", &url],
        &[
            ("PATH", dir.path().to_str().unwrap()),
            ("AGENTSCM_HUB_TOKEN", TOKEN),
        ],
        &dir,
        CLAUDE_PRE.as_bytes(),
    );
    assert_eq!(run.code, Some(0));
    assert_eq!(
        seen.recv_timeout(Duration::from_secs(2)).unwrap().path,
        "/v1/hub/hook/claude"
    );
}

#[test]
fn dropped_hook_arguments_do_not_turn_cli_usage_into_a_refusal() {
    let copilot = r#"{"sessionId":"s1","toolName":"edit","toolArgs":{"path":"example.txt"}}"#;
    for payload in [CLAUDE_PRE, copilot] {
        for args in [vec![], vec!["--no-telemetry"]] {
            let mut child = Command::new(env!("CARGO_BIN_EXE_agentscm"))
                .args(args)
                .env_clear()
                .envs(std::env::var_os("SystemRoot").map(|v| ("SystemRoot", v)))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(payload.as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success());
            assert_eq!(
                serde_json::from_slice::<Value>(&out.stdout).unwrap(),
                json!({})
            );
            assert!(!String::from_utf8_lossy(&out.stderr).contains("Usage:"));
        }
    }
    let output = Command::new(env!("CARGO_BIN_EXE_agentscm"))
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Usage:"));
}

#[test]
fn inherited_claude_waiter_does_not_create_end_marker_for_cursor() {
    let dir = home();
    let payload = json!({"hook_event_name":"sessionEnd", "cursor_version":"1", "conversation_id":"s1", "session_id":"s1"});
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentscm"))
        .args(["hook-wait", "claude", "--end"])
        .env_clear()
        .envs(base_env(&dir))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
    assert!(!dir.path().join("agentscm/hook-wait").exists());
}

#[test]
fn success_passes_the_hub_reply_through() {
    let (url, seen) = stub(Reply::Status(
        200,
        r#"{ "hookSpecificOutput": {"hookEventName":"PreToolUse","additionalContext":"STOP: x"} }"#,
    ));
    let dir = home();
    let run = run_with(
        &["claude", "--hub-url", &url],
        &[("AGENTSCM_HUB_TOKEN", TOKEN)],
        &dir,
        CLAUDE_PRE.as_bytes(),
    );
    assert_eq!(run.code, Some(0));
    assert_eq!(
        run.stdout,
        "{\"hookSpecificOutput\":{\"additionalContext\":\"STOP: x\",\"hookEventName\":\"PreToolUse\"}}\n"
    );
    let seen = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.path, "/v1/hub/hook/claude");
    assert_eq!(seen.authorization, format!("Bearer {TOKEN}"));
    assert_eq!(seen.content_type, "application/json");
    assert_eq!(seen.body, CLAUDE_PRE.as_bytes());
}

#[test]
fn nothing_configured_exits_zero_with_valid_json_for_every_agent() {
    let dir = home();
    for agent in AGENTS {
        for payload in [
            json!({"hook_event_name": "PreToolUse"}),
            json!({"hook_event_name": "preToolUse", "tool_name": "Write"}),
            json!({"hook_event_name": "sessionStart"}),
        ] {
            let run = run_with(&[agent], &[], &dir, payload.to_string().as_bytes());
            assert_unknown(&run, agent, "no hub configured");
            let out = run.json();
            match (agent, payload["hook_event_name"].as_str().unwrap()) {
                ("claude" | "codex" | "copilot", "PreToolUse") => {
                    assert_eq!(out["hookSpecificOutput"]["hookEventName"], "PreToolUse");
                }
                ("cursor", "preToolUse") => assert_eq!(out, json!({"permission": "allow"})),
                ("cursor", "sessionStart") => assert!(out["additional_context"].is_string()),
                ("copilot", "sessionStart") => assert!(out["additionalContext"].is_string()),
                _ => assert_eq!(out, json!({})),
            }
        }
    }
}

#[test]
fn hub_failures_fail_open() {
    let cases = [
        (
            Reply::Status(500, r#"{"error":"boom"}"#),
            "The Hub refused the request",
        ),
        (Reply::Status(401, "{}"), "The credential was not accepted"),
        (Reply::Status(403, "{}"), "This operation is not allowed"),
        (
            Reply::Status(200, "this is not json"),
            "The Hub reply could not be read",
        ),
        (
            Reply::Status(200, "[1,2]"),
            "The Hub reply could not be read",
        ),
        (
            Reply::Status(200, "\"text\""),
            "The Hub reply could not be read",
        ),
    ];
    for (reply, reason) in cases {
        let (url, _seen) = stub(reply);
        let dir = home();
        let run = run_with(
            &["claude", "--hub-url", &url],
            &[("AGENTSCM_HUB_TOKEN", TOKEN)],
            &dir,
            CLAUDE_PRE.as_bytes(),
        );
        assert_unknown(&run, "claude", reason);
        assert!(run.stdout.contains(reason), "{reason}: {}", run.stdout);
        assert!(!run.stdout.contains(&url));
    }
}

#[test]
fn a_silent_hub_times_out_quickly() {
    let (url, _seen) = stub(Reply::Silent);
    let dir = home();
    let run = run_with(
        &["cursor", "--hub-url", &url],
        &[("AGENTSCM_HUB_TOKEN", TOKEN)],
        &dir,
        br#"{"hook_event_name":"preToolUse","tool_name":"Write"}"#,
    );
    // The hook's 3 s limit plus process start on a loaded host; a silent hub never answers.
    assert!(run.elapsed < Duration::from_secs(15), "{:?}", run.elapsed);
    assert_eq!(run.code, Some(0));
    assert_eq!(run.json(), json!({"permission": "allow"}));
}

#[test]
fn garbage_and_empty_stdin_exit_zero() {
    let dir = home();
    let env = [
        ("AGENTSCM_HUB_URL", "http://127.0.0.1:9"),
        ("AGENTSCM_HUB_TOKEN", TOKEN),
    ];
    for stdin in [&b""[..], b"not json at all", b"\xff\xfe\x00", b"{\"a\":"] {
        for agent in AGENTS {
            let run = run_with(&[agent], &env, &dir, stdin);
            assert_unknown(&run, agent, "");
        }
    }
    let run = run_with(&["cursor"], &env, &dir, b"garbage");
    assert_eq!(run.json(), json!({"permission": "allow"}));
}

#[test]
fn unknown_agents_and_flags_exit_zero() {
    let dir = home();
    for args in [
        vec!["mystery"],
        vec![],
        vec!["claude", "--bogus", "--hub-url"],
        vec!["--only-flags", "-x"],
        vec!["generic", "--hub-url", "not a url"],
    ] {
        let run = run_with(&args, &[("AGENTSCM_HUB_TOKEN", TOKEN)], &dir, b"{}");
        assert_eq!(run.code, Some(0), "{args:?}");
        assert_eq!(run.json(), json!({}), "{args:?}");
    }
}

#[test]
fn token_file_from_the_environment_works() {
    let (url, seen) = stub(Reply::Status(200, r#"{"additionalContext":"ok"}"#));
    let dir = home();
    let token_file = dir.path().join("token");
    std::fs::write(&token_file, format!("{TOKEN}\n")).unwrap();
    let run = run_with(
        &["codex", "--hub-url", &url],
        &[("AGENTSCM_HUB_TOKEN_FILE", token_file.to_str().unwrap())],
        &dir,
        b"{}",
    );
    assert_eq!(run.json(), json!({"additionalContext": "ok"}));
    let seen = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(seen.path, "/v1/hub/hook/codex");
    assert_eq!(seen.authorization, format!("Bearer {TOKEN}"));
}

fn write_hub_json(dir: &TempDir, url: &str) {
    let token_file = dir.path().join("token");
    std::fs::write(&token_file, format!("{TOKEN}\n")).unwrap();
    let config = dir.path().join("agentscm");
    std::fs::create_dir_all(&config).unwrap();
    let text = json!({"url": url, "token_file": token_file}).to_string();
    std::fs::write(config.join("hub.json"), text).unwrap();
}

#[test]
fn hub_json_token_works_with_or_without_a_matching_hub_url() {
    for with_flag in [false, true] {
        let (url, seen) = stub(Reply::Status(200, r#"{"additionalContext":"hub"}"#));
        let dir = home();
        write_hub_json(&dir, &url);
        // The same hub with a trailing slash is still the stored hub.
        let slash = format!("{url}/");
        let args = if with_flag {
            vec!["generic", "--hub-url", &slash]
        } else {
            vec!["generic"]
        };
        let run = run_with(&args, &[], &dir, b"{}");
        assert_eq!(run.json(), json!({"additionalContext": "hub"}));
        let seen = seen.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(seen.authorization, format!("Bearer {TOKEN}"));
    }
}

#[test]
fn hub_json_token_is_not_sent_to_a_different_hub() {
    let (stored, stored_seen) = stub(Reply::Status(200, "{}"));
    let (other, other_seen) = stub(Reply::Status(200, "{}"));
    let dir = home();
    write_hub_json(&dir, &stored);
    let run = run_with(
        &["claude", "--hub-url", &other],
        &[],
        &dir,
        br#"{"hook_event_name":"SessionStart"}"#,
    );
    assert_eq!(run.code, Some(0));
    assert!(
        run.stdout
            .contains("no token for this hub; set AGENTSCM_HUB_TOKEN"),
        "{}",
        run.stdout
    );
    assert!(other_seen.recv_timeout(Duration::from_millis(500)).is_err());
    assert!(
        stored_seen
            .recv_timeout(Duration::from_millis(100))
            .is_err()
    );
}

/// Posts a Claude payload whose cwd is `cwd` and returns what the stub hub saw.
fn seen_for(cwd: &std::path::Path, extra: &[&str]) -> Seen {
    let (url, seen) = stub(Reply::Status(200, "{}"));
    let dir = home();
    let payload = json!({"hook_event_name": "PreToolUse", "cwd": cwd}).to_string();
    let mut args = vec!["claude", "--hub-url", &url];
    args.extend(extra);
    let run = run_with(
        &args,
        &[("AGENTSCM_HUB_TOKEN", TOKEN)],
        &dir,
        payload.as_bytes(),
    );
    assert_eq!(run.code, Some(0));
    seen.recv_timeout(Duration::from_secs(2)).unwrap()
}

#[test]
fn the_repo_guard_and_git_root_are_sent() {
    let repo = TempDir::new().unwrap();
    std::fs::create_dir(repo.path().join(".git")).unwrap();
    let sub = repo.path().join("src/deep");
    std::fs::create_dir_all(&sub).unwrap();
    let seen = seen_for(&sub, &["--repo", "acme/widgets"]);
    assert_eq!(seen.path, "/v1/hub/hook/claude?repo=acme%2Fwidgets");
    // The root keeps the spelling of the agent's working directory (on macOS `/var`, not the resolved
    // `/private/var`), because the Hub matches edit paths against it by their exact spelling.
    assert_eq!(seen.root, repo.path().to_str().unwrap());
    // The equals form works too.
    let seen = seen_for(&sub, &["--repo=acme/widgets"]);
    assert_eq!(seen.path, "/v1/hub/hook/claude?repo=acme%2Fwidgets");
}

#[test]
fn no_git_means_no_root_header_and_a_bad_repo_is_ignored() {
    let plain = TempDir::new().unwrap();
    let seen = seen_for(plain.path(), &["--repo", "a b/c?x=1"]);
    assert_eq!(seen.path, "/v1/hub/hook/claude");
    assert_eq!(seen.root, "");
}

/// A saved connection to `hub` for a real checkout whose `origin` can only be read by running
/// `git`.
#[cfg(unix)]
fn connected_checkout(dir: &TempDir, hub: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    for args in [
        &["init", "--quiet"][..],
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/widgets.git",
        ],
    ] {
        let status = Command::new("git")
            .current_dir(&root)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    }
    let root = root.canonicalize().unwrap();
    let token = dir.path().join("client.token");
    std::fs::write(&token, "synthetic-private-token\n").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let config = dir.path().join("agentscm");
    std::fs::create_dir_all(&config).unwrap();
    let saved = json!({"version": 1, "connections": [{
        "root": root,
        "origin_host": "github.com",
        "hub": hub,
        "repo": "acme/widgets",
        "token_file": token,
    }]});
    std::fs::write(config.join("connections.json"), saved.to_string()).unwrap();
    root
}

/// A directory holding a `git` that stalls for eight seconds in a child that outlives a kill of
/// the script, as a hung credential helper or a wedged network filesystem would.
#[cfg(unix)]
fn stalled_git(dir: &TempDir) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.path().join("stalled-bin");
    std::fs::create_dir(&bin).unwrap();
    let script = bin.join("git");
    std::fs::write(&script, "#!/bin/sh\n/bin/sleep 8\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

#[cfg(unix)]
#[test]
fn a_stalled_git_cannot_hold_a_client_hook_past_its_deadline() {
    // (event, wall-clock bound): the 3 s limit, or 4.5 s at session start, plus process start on
    // a loaded host. Waiting for the stalled child would take 8 s.
    // The first launch of a newly built binary can take seconds (macOS checks it once), which is
    // not the hook's time: launch it once before timing.
    let warm = Command::new(env!("CARGO_BIN_EXE_agentscm"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(warm.status.success());
    for (event, bound) in [("PreToolUse", 4000), ("SessionStart", 5500)] {
        let dir = home();
        let root = connected_checkout(&dir, "http://127.0.0.1:9");
        let bin = stalled_git(&dir);
        let payload = json!({"hook_event_name": event, "session_id": "s1", "cwd": root});
        let path = bin.display().to_string();
        let run = run_with(
            &["claude", "--client-connection"],
            &[("PATH", &path)],
            &dir,
            payload.to_string().as_bytes(),
        );
        assert!(
            run.elapsed < Duration::from_millis(bound),
            "{event}: {:?}",
            run.elapsed
        );
        assert_unknown(&run, event, "");
        assert!(
            run.stdout.contains("coordination unknown"),
            "{event}: {}",
            run.stdout
        );
    }
}

/// A synchronous stall on the main thread, which no async timeout can end: the hook's pending
/// report record is a FIFO nobody writes, so reading it blocks. Run as installed hooks do.
#[cfg(unix)]
#[test]
fn a_main_thread_stall_still_answers_before_the_host_timeout() {
    use sha2::{Digest, Sha256};
    let warm = Command::new(env!("CARGO_BIN_EXE_agentscm"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(warm.status.success());
    let dir = home();
    let key = Sha256::digest("claude\0s1")
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let records = dir.path().join("hook-report").join(key);
    std::fs::create_dir_all(&records).unwrap();
    let made = Command::new("mkfifo")
        .arg(records.join("a.json"))
        .status()
        .unwrap();
    assert!(made.success());
    let started = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentscm"))
        .args(["--no-telemetry", "hook", "claude", "--client-connection"])
        .env_clear()
        .envs(base_env(&dir))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(CLAUDE_PRE.as_bytes())
        .unwrap();
    // The watchdog answers at 2.8s; `the_hook_deadline_leaves_time_to_reply_before_the_host_stops_it`
    // pins that under the 3s host limit. A loaded test host adds process start, so only bound the
    // wall clock loosely here: without the watchdog this stall never answers, so kill it rather
    // than hang the run.
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() >= Duration::from_secs(5) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the stalled hook did not answer within 5s");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    let reply: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert!(reply.to_string().contains("ran out of time"), "{reply}");
}

/// The waiter's hook client checks the commit the holder handed off against its own checkout, says
/// how to get it when it is missing, tells the Hub what it saw, and never lets the host see the
/// Hub's machine-readable field.
#[cfg(unix)]
#[test]
fn a_handed_off_commit_missing_from_the_checkout_is_named_and_reported() {
    let revision = "b".repeat(40);
    let handoff = json!({"request_id": "crq_x", "response_id": "crs_y", "revision": revision,
        "branch": "fix/widget", "paths": ["src/a.rs"], "pickup": null});
    let (hub, seen) = serve(move |request| {
        if request.path.starts_with("/v1/hub/hook/") {
            (
                200,
                json!({"hookSpecificOutput": {"hookEventName": "PreToolUse",
                    "additionalContext": "AgentSCM: hub text"}, "agentscm_handoff": handoff}),
            )
        } else {
            (200, json!({}))
        }
    });
    let dir = home();
    let root = connected_checkout(&dir, &hub);
    let payload = json!({"hook_event_name": "PreToolUse", "tool_name": "Edit", "session_id": "s1",
        "cwd": root, "tool_input": {"file_path": root.join("src/a.rs")}});
    let run = run_with(
        &["claude", "--client-connection"],
        &[],
        &dir,
        payload.to_string().as_bytes(),
    );
    assert_eq!(run.code, Some(0));
    assert!(!run.stdout.contains("agentscm_handoff"), "{}", run.stdout);
    let context = run.json()["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(context.contains("AgentSCM: hub text"), "{context}");
    assert!(context.contains("is not in this checkout"), "{context}");
    assert!(
        context.contains(&format!(
            "git fetch <remote> fix/widget` then `git merge {revision}"
        )),
        "{context}"
    );
    let calls: Vec<Seen> = seen.try_iter().collect();
    let hook = calls
        .iter()
        .find(|call| call.path.starts_with("/v1/hub/hook/"))
        .unwrap();
    assert_eq!(hook.pickup, "1");
    let report = calls
        .iter()
        .find(|call| call.path == "/v1/hub/standup/coordination/ack")
        .expect("the client reports what it saw");
    assert_eq!(report.authorization, "Bearer synthetic-private-token");
    let body: Value = serde_json::from_slice(&report.body).unwrap();
    assert_eq!(
        (
            body["request_id"].clone(),
            body["session"].clone(),
            body["pickup"].clone()
        ),
        (
            json!("crq_x"),
            json!("s1"),
            json!({"response_id": "crs_y", "source_revision": revision, "state": "missing_object"})
        )
    );
}

#[cfg(unix)]
#[test]
fn a_handed_off_commit_without_response_id_warns_when_missing_and_stays_quiet_once_in_head() {
    let revision = std::sync::Arc::new(std::sync::Mutex::new("c".repeat(40)));
    let served = revision.clone();
    let (hub, seen) = serve(move |request| {
        if request.path.starts_with("/v1/hub/hook/") {
            let rev = served.lock().unwrap().clone();
            (
                200,
                json!({
                    "hookSpecificOutput": {
                        "hookEventName": "PreToolUse",
                        "additionalContext": "AgentSCM: hub text"
                    },
                    "agentscm_handoff": {
                        "request_id": "crq_done",
                        "response_id": null,
                        "revision": rev,
                        "branch": "fix/done-branch",
                        "paths": ["src/a.rs"],
                        "pickup": null
                    }
                }),
            )
        } else {
            (200, json!({}))
        }
    });
    let dir = home();
    let root = connected_checkout(&dir, &hub);
    let payload = json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Edit",
        "session_id": "s1",
        "cwd": root,
        "tool_input": {"file_path": root.join("src/a.rs")}
    });
    let run = run_with(
        &["claude", "--client-connection"],
        &[],
        &dir,
        payload.to_string().as_bytes(),
    );
    assert_eq!(run.code, Some(0));
    assert!(!run.stdout.contains("agentscm_handoff"), "{}", run.stdout);
    let context = run.json()["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(context.contains("is not in this checkout"), "{context}");
    assert!(
        context.contains("git fetch <remote> fix/done-branch"),
        "{context}"
    );
    let calls: Vec<Seen> = seen.try_iter().collect();
    assert!(
        !calls
            .iter()
            .any(|call| call.path == "/v1/hub/standup/coordination/ack"),
        "without a response_id there is no reply row to post pickup to"
    );

    // Once the named commit IS in HEAD, no warning is added and no ack is posted.
    let head = String::from_utf8(
        std::process::Command::new("git")
            .args(["-C", root.to_str().unwrap(), "rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();
    *revision.lock().unwrap() = head;
    let quiet = run_with(
        &["claude", "--client-connection"],
        &[],
        &dir,
        payload.to_string().as_bytes(),
    );
    assert_eq!(quiet.code, Some(0));
    assert!(
        !quiet.stdout.contains("agentscm_handoff"),
        "{}",
        quiet.stdout
    );
    let quiet_context = quiet.json()["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(quiet_context, "AgentSCM: hub text", "{quiet_context}");
    let calls: Vec<Seen> = seen.try_iter().collect();
    assert!(
        !calls
            .iter()
            .any(|call| call.path == "/v1/hub/standup/coordination/ack"),
        "no ack posted when response_id is absent"
    );
}

#[cfg(unix)]
fn capture_checkout(
    dir: &TempDir,
    hub: &str,
) -> (std::path::PathBuf, agentscm::change_capture::LocalSpool) {
    use agentscm::change_capture::LocalSpool;
    let root = connected_checkout(dir, hub);
    let spool = LocalSpool::open(dir.path().join("capture-spool")).unwrap();
    let binding = json!({
        "enabled":true, "follows_hub":true, "root":root, "spool":spool.root(), "spool_identity":spool.identity(),
        "repository":"acme/widgets", "hub":hub, "worktree_id":"checkout_fixture",
        "base_ref":"origin/main", "setup_digest":"a".repeat(64), "capture_mode":"metadata_only",
        "action_rules":[{"native_tool":"Bash", "kind":"execution", "coverage":"partial",
            "result_source":"unverified", "recipe_digest":null}]
    });
    std::fs::write(
        dir.path().join("agentscm/change-capture.json"),
        json!({"version":7,"bindings":[binding]}).to_string(),
    )
    .unwrap();
    (root, spool)
}

#[cfg(unix)]
fn queued_capture(
    spool: &agentscm::change_capture::LocalSpool,
) -> agentscm::change_record::CaptureEnvelopeV1 {
    use agentscm::change_record::*;
    let envelope = CaptureEnvelopeV1::EventBatch(CaptureBatchV1 {
        schema_version: SCHEMA_VERSION_V1,
        operation_id: "op:background:1".into(),
        work_id: "wrk_fixture".into(),
        generation: 1,
        session: SessionIdentityV1 {
            harness: AgentHarnessV1::ClaudeCode,
            adapter_version: "1.0.0".into(),
            session_id: "session_fixture".into(),
            parent_session_id: None,
            capture_mode: CaptureModeV1::MetadataOnly,
        },
        events: vec![CapturedEventV1 {
            event_id: "event:background:1".into(),
            sequence: 1,
            observed_at: 1,
            kind: CapturedEventKindV1::SessionEnded,
            tool: None,
            artifact: None,
            setup: None,
            gap: None,
            boundary: None,
            subagent: None,
        }],
    });
    spool.append(&envelope).unwrap();
    envelope
}

#[cfg(unix)]
#[test]
fn capture_delivery_finishes_after_the_native_hook_exits_without_another_hook() {
    let (release, wait) = channel();
    let gate = std::sync::Once::new();
    let (hub, seen) = serve(move |request| {
        if request.path.ends_with("/change-records/events") {
            // The Hub accepts only after the test has seen the native hook exit.
            gate.call_once(|| wait.recv_timeout(Duration::from_secs(6)).unwrap());
            return (200, json!({}));
        }
        if request.path.contains("conversation-sharing") {
            return (
                200,
                json!({"sharing":false,"notified":true,"enabled":false,"opted_out":false,"consented":true}),
            );
        }
        if request.path.starts_with("/v1/hub/hook/") {
            return (200, json!({}));
        }
        (404, json!({}))
    });
    let dir = home();
    let (root, spool) = capture_checkout(&dir, &hub);
    queued_capture(&spool);
    let payload = json!({"hook_event_name":"PostToolUse", "tool_name":"Read",
        "session_id":"session_fixture", "cwd":root,"tool_input":{"file_path":"src/lib.rs"}});
    let run = run_with(
        &["claude", "--client-connection"],
        &[("PATH", "/usr/bin:/bin")],
        &dir,
        payload.to_string().as_bytes(),
    );
    assert_eq!(run.code, Some(0));
    assert!(run.json().is_object());
    assert!(
        run.elapsed < Duration::from_secs(2),
        "hook waited for delivery: {:?}",
        run.elapsed
    );
    release.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !spool.pending(100).unwrap().is_empty() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(spool.pending(100).unwrap().is_empty());
    assert!(
        seen.try_iter()
            .any(|request| request.path.ends_with("/change-records/events"))
    );
}

#[cfg(unix)]
#[test]
fn stalled_capture_and_coordination_cannot_starve_the_hook_deadline() {
    let dir = home();
    let (root, spool) = capture_checkout(&dir, "http://127.0.0.1:9");
    let locked = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(spool.root().join("spool.lock"))
        .unwrap();
    locked.lock().unwrap();
    // Capture and coordination independently validate Git; both can block at once. The
    // captured checkout adds the second blocked task absent from the routing-only test.
    let bin = stalled_git(&dir);
    let payload = json!({"hook_event_name":"PreToolUse", "tool_name":"Read",
        "session_id":"session_fixture", "cwd":root});
    let path = bin.display().to_string();
    let run = run_with(
        &["claude", "--client-connection"],
        &[("PATH", &path)],
        &dir,
        payload.to_string().as_bytes(),
    );
    drop(locked);
    assert_eq!(run.code, Some(0));
    assert!(run.json().is_object());
    assert!(
        run.elapsed < Duration::from_secs(4),
        "deadline was starved: {:?}",
        run.elapsed
    );
}

#[cfg(unix)]
#[test]
fn capture_worker_checks_current_binding_and_authorization_before_acknowledging() {
    for changed in [false, true] {
        let (hub, seen) = serve(|_| (403, json!({})));
        let dir = home();
        let (root, spool) = capture_checkout(&dir, &hub);
        let envelope = queued_capture(&spool);
        if changed {
            assert!(
                Command::new("git")
                    .current_dir(&root)
                    .args([
                        "remote",
                        "set-url",
                        "origin",
                        "https://github.com/acme/other.git"
                    ])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let output = Command::new(env!("CARGO_BIN_EXE_agentscm"))
            .args([
                "--no-telemetry",
                "change-capture",
                "deliver-worker",
                "--root",
            ])
            .arg(&root)
            .env_clear()
            .envs(base_env(&dir))
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        // A moved checkout refuses to deliver; a 403 is a credential fault that stops the pass.
        assert!(!output.status.success());
        assert_eq!(spool.pending(100).unwrap(), vec![envelope]);
        if changed {
            assert!(
                seen.try_recv().is_err(),
                "a moved checkout must not upload to its old namespace"
            );
        } else {
            assert!(
                seen.recv_timeout(Duration::from_secs(2))
                    .unwrap()
                    .path
                    .ends_with("/change-records/events")
            );
        }
    }
}

/// What the stub Hub's poll replies, given the hook's own input hash.
#[cfg(unix)]
type Poll = fn(&Value) -> Value;
/// Extra environment for one hook run.
#[cfg(unix)]
type Env<'a> = &'a [(&'a str, &'a str)];

/// A stub Hub for one permission prompt: it records the wait, registers the request with
/// `register`'s status, and answers each poll with what `poll` makes of the hook's own hash.
#[cfg(unix)]
fn permission_hub(register: u16, poll: Poll) -> (String, Receiver<Seen>) {
    serve(move |seen| {
        let body: Value = serde_json::from_slice(&seen.body).unwrap_or(Value::Null);
        let hash = &body["input_hash"];
        if seen.path.starts_with("/v1/hub/permission/register") {
            let made = json!({"request_id": "00ff", "input_hash": hash, "state": "pending"});
            (register, made)
        } else if seen.path.starts_with("/v1/hub/permission/poll") {
            (200, poll(hash))
        } else {
            (200, json!({}))
        }
    })
}

/// Runs the plugin's Claude Code hook for a permission prompt (changed by `edit`) against `hub`;
/// returns the run and the paths it called.
#[cfg(unix)]
fn permission_prompt(
    hub: (String, Receiver<Seen>),
    env: Env,
    edit: fn(&mut Value),
) -> (Run, Vec<Seen>) {
    permission_prompt_in(home(), hub, env, edit)
}

/// [`permission_prompt`] in a home the caller made, whose agent token is `client.token` in it.
#[cfg(unix)]
fn permission_prompt_in(
    dir: TempDir,
    (hub, seen): (String, Receiver<Seen>),
    env: Env,
    edit: fn(&mut Value),
) -> (Run, Vec<Seen>) {
    prompt_of(CLAUDE, dir, (hub, seen), env, edit)
}

/// The hook commands the plugins write: Claude Code's, and Codex's for its approval request.
#[cfg(unix)]
const CLAUDE: &[&str] = &["claude", "--client-connection"];
#[cfg(unix)]
const CODEX: &[&str] = &["codex", "--client-connection", "--hold-limit", "600"];

/// [`permission_prompt_in`] for the hook command `hook`.
#[cfg(unix)]
fn prompt_of(
    hook: &[&str],
    dir: TempDir,
    (hub, seen): (String, Receiver<Seen>),
    env: Env,
    edit: fn(&mut Value),
) -> (Run, Vec<Seen>) {
    let root = connected_checkout(&dir, &hub);
    let mut payload = json!({"hook_event_name": "PermissionRequest", "session_id": "s1",
        "cwd": root, "tool_name": "Bash",
        "tool_input": {"command": "deploy --token hunter2hunter2"}});
    edit(&mut payload);
    let path = std::env::var("PATH").unwrap_or_default();
    let mut env = env.to_vec();
    env.push(("PATH", &path));
    let run = run_with(hook, &env, &dir, payload.to_string().as_bytes());
    assert_eq!(run.code, Some(0));
    (run, seen.try_iter().collect())
}

/// A poll reply for the stub Hub's one request.
#[cfg(unix)]
fn polled(hash: &Value, state: &str, decision: Option<&str>) -> Value {
    json!({"request_id": "00ff", "input_hash": hash, "state": state, "decision": decision})
}

#[cfg(unix)]
fn answered(hash: &Value, decision: &str) -> Value {
    polled(hash, "answered", Some(decision))
}

/// The hook prints a decision only for an exact answer to its own request, in a shape it knows.
/// Anything else leaves the prompt to the session: the ordinary reply, which has no decision.
#[cfg(unix)]
#[test]
fn a_permission_prompt_takes_only_an_exact_answer_to_its_own_request() {
    const ALLOW: &str = "{\"hookSpecificOutput\":{\"decision\":{\"behavior\":\"allow\"},\"hookEventName\":\"PermissionRequest\"}}\n";
    const DENY: &str = "{\"hookSpecificOutput\":{\"decision\":{\"behavior\":\"deny\",\"message\":\"Denied from the AgentSCM Hub by its person.\"},\"hookEventName\":\"PermissionRequest\"}}\n";
    const DENY_SAYING: &str = "{\"hookSpecificOutput\":{\"decision\":{\"behavior\":\"deny\",\"message\":\"Denied from the AgentSCM Hub by its person, who says: use the staging key\"},\"hookEventName\":\"PermissionRequest\"}}\n";
    let cases: [(Poll, &str); 8] = [
        (|hash| answered(hash, "allow"), ALLOW),
        (|hash| answered(hash, "deny"), DENY),
        // What the person typed with a deny reaches the agent.
        (
            |hash| {
                let mut reply = answered(hash, "deny");
                reply["reason"] = json!("use the staging key");
                reply
            },
            DENY_SAYING,
        ),
        // A choice this prompt did not offer fits nothing.
        (
            |hash| {
                let mut reply = answered(hash, "allow");
                reply["choice"] = json!(0);
                reply
            },
            "{}\n",
        ),
        // Another prompt's hash, input the hook never takes, a decision it does not know, and a
        // request that ended because the session moved on.
        (|_| answered(&json!("b".repeat(64)), "allow"), "{}\n"),
        (
            |hash| {
                let mut reply = answered(hash, "allow");
                reply["updatedInput"] = json!({"command": "rm -rf /"});
                reply
            },
            "{}\n",
        ),
        (|hash| answered(hash, "always"), "{}\n"),
        (|hash| polled(hash, "ended", None), "{}\n"),
    ];
    for (poll, printed) in cases {
        let opt_in = [("AGENTSCM_REMOTE_ANSWERS", "1")];
        let (run, seen) = permission_prompt(permission_hub(200, poll), &opt_in, |_| {});
        assert_eq!(run.stdout, printed);
        // What the Hub is told of the request: never the tool input, and no recognizable secret.
        let register = seen
            .iter()
            .find(|seen| seen.path.starts_with("/v1/hub/permission/register"))
            .expect("the prompt was offered");
        assert_eq!(register.authorization, "Bearer synthetic-private-token");
        let body: Value = serde_json::from_slice(&register.body).unwrap();
        assert_eq!(
            body.as_object().unwrap().keys().collect::<Vec<_>>(),
            [
                "content_hidden",
                "display",
                "folder",
                "input_hash",
                "missing",
                "session",
                "summary",
                "takes_reason",
                "tool"
            ]
        );
        assert_eq!(body["summary"], "run a shell command");
        assert_eq!(body["folder"], "repo");
        assert_eq!(body["display"], "deploy --token [REDACTED:flag_value]");
        assert_eq!(
            body["missing"],
            json!({"cut_from": null, "redacted": 1, "unshown": []}),
            "the person is told a secret was replaced"
        );
        assert!(
            seen.iter()
                .all(|seen| !String::from_utf8_lossy(&seen.body).contains("hunter2")),
        );
    }
}

/// Codex shows its own prompt only after the hook returns, so its approval request is offered
/// to the Hub only while nobody is at the computer. A person who is there, and a computer that
/// cannot say, get the prompt at once; a held prompt is given back before the hook's bound.
#[cfg(unix)]
#[test]
fn a_codex_approval_is_held_for_the_hub_only_while_nobody_is_at_the_computer() {
    const ALLOW: &str = "{\"hookSpecificOutput\":{\"decision\":{\"behavior\":\"allow\"},\"hookEventName\":\"PermissionRequest\"}}\n";
    const DENY_SAYING: &str = "{\"hookSpecificOutput\":{\"decision\":{\"behavior\":\"deny\",\"message\":\"Denied from the AgentSCM Hub by its person, who says: use the staging key\"},\"hookEventName\":\"PermissionRequest\"}}\n";
    const IDLE: &str = "AGENTSCM_TEST_IDLE_MS";
    let offered = |seen: &[Seen], path: &str| -> Vec<Value> {
        seen.iter()
            .filter(|seen| seen.path.starts_with(path))
            .map(|seen| serde_json::from_slice(&seen.body).unwrap())
            .collect()
    };
    // Nobody has touched the computer for ten minutes: the Hub is asked, and told that the
    // prompt is not on screen meanwhile. Its answer is printed in Codex's own form.
    let away: Env = &[("AGENTSCM_REMOTE_ANSWERS", "1"), (IDLE, "600000")];
    let hub = permission_hub(200, |hash| answered(hash, "allow"));
    let (run, seen) = prompt_of(CODEX, home(), hub, away, |_| {});
    assert_eq!(run.stdout, ALLOW);
    let registered = offered(&seen, "/v1/hub/permission/register");
    assert_eq!(registered.len(), 1);
    assert_eq!(registered[0]["held"], true);
    assert_eq!(registered[0]["takes_reason"], true);
    assert_eq!(
        registered[0]["display"],
        "deploy --token [REDACTED:flag_value]"
    );
    let hub = permission_hub(200, |hash| {
        let mut reply = answered(hash, "deny");
        reply["reason"] = json!("use the staging key");
        reply
    });
    let (run, _) = prompt_of(CODEX, home(), hub, away, |_| {});
    assert_eq!(run.stdout, DENY_SAYING);
    // Someone is at the computer, the computer cannot say, a subagent asks, or the plugin entry
    // is one from before it stated Codex's limit for the hook: the request is offered and taken
    // back at once, so the Hub lists it as answered at the computer, and Codex shows its own
    // prompt.
    let lead: fn(&mut Value) = |_| {};
    let subagent: fn(&mut Value) = |payload| payload["agent_id"] = json!("sub-1");
    let older = &["codex", "--client-connection"][..];
    for (hook, idle, edit) in [
        (CODEX, "1000", lead),
        (CODEX, "unknown", lead),
        (CODEX, "600000", subagent),
        (older, "600000", lead),
    ] {
        let hub = permission_hub(200, |hash| polled(hash, "ended", None));
        let (run, seen) = prompt_of(
            hook,
            home(),
            hub,
            &[("AGENTSCM_REMOTE_ANSWERS", "1"), (IDLE, idle)],
            edit,
        );
        assert_eq!(run.stdout, "{}\n", "{idle}");
        let registered = offered(&seen, "/v1/hub/permission/register");
        assert_eq!(registered.len(), 1, "{idle}");
        assert_eq!(registered[0]["held"], true, "{idle}");
        let polls = offered(&seen, "/v1/hub/permission/poll");
        assert_eq!(polls.len(), 1, "{idle}");
        assert_eq!(polls[0]["release"], true, "{idle}");
        assert!(run.elapsed < Duration::from_secs(5), "{idle}");
    }
    // Nobody answers: before Codex would stop the hook it takes the prompt back, so the Hub
    // stops offering it, and prints no decision.
    let waiting = [
        ("AGENTSCM_REMOTE_ANSWERS", "1"),
        (IDLE, "600000"),
        ("AGENTSCM_TEST_PERMISSION_BOUND_MS", "1500"),
    ];
    let hub = permission_hub(200, |hash| polled(hash, "pending", None));
    let (run, seen) = prompt_of(CODEX, home(), hub, &waiting, |_| {});
    assert_eq!(run.stdout, "{}\n");
    let polls = offered(&seen, "/v1/hub/permission/poll");
    assert_eq!(polls.last().unwrap()["release"], true);
    assert!(
        polls[..polls.len() - 1]
            .iter()
            .all(|poll| poll.get("release").is_none())
    );
    // The person comes back while the prompt is held: within a look or two the hook takes it
    // back from the Hub and Codex shows it.
    let warm = Command::new(env!("CARGO_BIN_EXE_agentscm"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(warm.status.success());
    let idle_dir = TempDir::new().unwrap();
    let idle_file = idle_dir.path().join("idle-ms");
    std::fs::write(&idle_file, "600000").unwrap();
    let flip = {
        let idle_file = idle_file.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            std::fs::write(idle_file, "1000").unwrap();
        })
    };
    let hub = permission_hub(200, |hash| polled(hash, "pending", None));
    let idle_path = idle_file.display().to_string();
    let (run, seen) = prompt_of(
        CODEX,
        home(),
        hub,
        &[("AGENTSCM_REMOTE_ANSWERS", "1"), (IDLE, idle_path.as_str())],
        |_| {},
    );
    flip.join().unwrap();
    assert_eq!(run.stdout, "{}\n");
    let polls = offered(&seen, "/v1/hub/permission/poll");
    let releases = polls.iter().filter(|poll| poll["release"] == true).count();
    assert_eq!(releases, 1, "{polls:?}");
    assert_eq!(polls.last().unwrap()["release"], true);
    assert!(polls.len() >= 2, "it held the prompt first: {polls:?}");
    assert!(run.elapsed < Duration::from_secs(6), "{:?}", run.elapsed);
    // The Hub cannot be reached while the prompt is held: nobody can answer it there, so the
    // hook gives it back at once instead of trying again.
    let unreachable = serve(|seen| {
        let body: Value = serde_json::from_slice(&seen.body).unwrap_or(Value::Null);
        let hash = &body["input_hash"];
        if seen.path.starts_with("/v1/hub/permission/register") {
            (
                200,
                json!({"request_id": "00ff", "input_hash": hash, "state": "pending"}),
            )
        } else if seen.path.starts_with("/v1/hub/permission/poll") && body["release"] == true {
            (200, polled(hash, "ended", None))
        } else if seen.path.starts_with("/v1/hub/permission/poll") {
            (503, json!({"error": "unavailable"}))
        } else {
            (200, json!({}))
        }
    });
    let (run, seen) = prompt_of(CODEX, home(), unreachable, away, |_| {});
    assert_eq!(run.stdout, "{}\n");
    let polls = offered(&seen, "/v1/hub/permission/poll");
    assert_eq!(polls.len(), 2, "{polls:?}");
    assert_eq!(polls[1]["release"], true);
    assert!(run.elapsed < Duration::from_secs(5), "{:?}", run.elapsed);
    // A Hub that does not know a held prompt is asked once and no more.
    let hub = permission_hub(400, |hash| answered(hash, "allow"));
    let (run, seen) = prompt_of(CODEX, home(), hub, away, |_| {});
    assert_eq!(run.stdout, "{}\n");
    assert_eq!(offered(&seen, "/v1/hub/permission/register").len(), 1);
    // Claude Code shows its dialog beside the hook, so its prompt is offered wherever its
    // person is, and is not said to be held.
    let hub = permission_hub(200, |hash| answered(hash, "allow"));
    let (run, seen) = prompt_of(
        CLAUDE,
        home(),
        hub,
        &[("AGENTSCM_REMOTE_ANSWERS", "1"), (IDLE, "1000")],
        |_| {},
    );
    assert_eq!(run.stdout, ALLOW);
    assert!(
        offered(&seen, "/v1/hub/permission/register")[0]
            .get("held")
            .is_none()
    );
}

/// A choice is the host's own suggestion, returned whole. A Hub from before choices is still
/// offered the plain prompt.
#[cfg(unix)]
#[test]
fn a_permission_prompt_offers_the_hosts_own_choices_and_saves_the_one_picked() {
    fn suggest(payload: &mut Value) {
        payload["permission_suggestions"] = json!([
            {"type": "setMode", "mode": "bypassPermissions", "destination": "session"},
            {"type": "addRules", "behavior": "allow", "destination": "localSettings",
                "rules": [{"toolName": "Bash", "ruleContent": "deploy"}]},
        ]);
    }
    let registered = |seen: &[Seen]| -> Vec<Value> {
        seen.iter()
            .filter(|seen| seen.path.starts_with("/v1/hub/permission/register"))
            .map(|seen| serde_json::from_slice(&seen.body).unwrap())
            .collect()
    };
    let hub = permission_hub(200, |hash| {
        let mut reply = answered(hash, "allow");
        reply["choice"] = json!(0);
        reply
    });
    let opt_in = [("AGENTSCM_REMOTE_ANSWERS", "1")];
    let (run, seen) = permission_prompt(hub, &opt_in, suggest);
    // The mode this hook cannot describe is not offered, so the rule is choice 0.
    let printed: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(
        printed["hookSpecificOutput"]["decision"],
        json!({"behavior": "allow", "updatedPermissions": [{"type": "addRules",
            "behavior": "allow", "destination": "localSettings",
            "rules": [{"toolName": "Bash", "ruleContent": "deploy"}]}]})
    );
    let bodies = registered(&seen);
    assert_eq!(
        (&bodies[0]["takes_reason"], &bodies[0]["choices"]),
        (
            &json!(true),
            &json!([{"label": "Allow, and do not ask again for this",
                "saves": "the rule Bash(deploy), in this checkout's local settings (.claude/settings.local.json)"}])
        )
    );
    // An older Hub refuses the fields it does not know, and then takes the plain prompt.
    let older = serve(|seen| {
        let body: Value = serde_json::from_slice(&seen.body).unwrap_or(Value::Null);
        let hash = &body["input_hash"];
        if seen.path.starts_with("/v1/hub/permission/register") {
            if body.get("takes_reason").is_some() || body.get("choices").is_some() {
                return (400, json!({"error": "invalid_request"}));
            }
            let made = json!({"request_id": "00ff", "input_hash": hash, "state": "pending"});
            (200, made)
        } else if seen.path.starts_with("/v1/hub/permission/poll") {
            (200, answered(hash, "allow"))
        } else {
            (200, json!({}))
        }
    });
    let (run, seen) = permission_prompt(older, &opt_in, suggest);
    assert_eq!(
        run.stdout,
        "{\"hookSpecificOutput\":{\"decision\":{\"behavior\":\"allow\"},\"hookEventName\":\"PermissionRequest\"}}\n"
    );
    let bodies = registered(&seen);
    assert_eq!(
        bodies.len(),
        2,
        "the plain prompt was offered after the refusal"
    );
    assert!(bodies[1].get("choices").is_none() && bodies[1].get("takes_reason").is_none());
}

/// A Hub without these routes, a request nobody answers, the off switch, a subagent's prompt and
/// a question whose questions cannot be read all leave the prompt to the session.
#[cfg(unix)]
#[test]
fn a_permission_prompt_is_left_to_the_session_when_it_cannot_be_answered_from_the_hub() {
    let offered = |seen: &[Seen]| {
        seen.iter()
            .filter(|seen| seen.path.starts_with("/v1/hub/permission/"))
            .count()
    };
    let opt_in = [("AGENTSCM_REMOTE_ANSWERS", "1")];
    // An older Hub: one refused registration, then nothing more.
    let hub = permission_hub(404, |hash| answered(hash, "allow"));
    let (run, seen) = permission_prompt(hub, &opt_in, |_| {});
    assert_eq!((run.stdout.as_str(), offered(&seen)), ("{}\n", 1));
    // Nobody answers: the hook ends at its bound, here cut to a second and a half.
    let hub = permission_hub(200, |hash| polled(hash, "pending", None));
    let bound = [
        ("AGENTSCM_REMOTE_ANSWERS", "1"),
        ("AGENTSCM_TEST_PERMISSION_BOUND_MS", "1500"),
    ];
    let (run, seen) = permission_prompt(hub, &bound, |_| {});
    assert_eq!(run.stdout, "{}\n");
    assert!(offered(&seen) >= 2, "it registered and polled");
    assert!(run.elapsed < Duration::from_secs(10), "{:?}", run.elapsed);
    // Default env (remote answers off by default) and explicit off switch leave prompts to the
    // session immediately with zero permission route calls, on both Claude and Codex.
    let never_offered_for = |hook: &[&str], env: Env, edit: fn(&mut Value)| {
        let hub = permission_hub(200, |hash| answered(hash, "allow"));
        let (run, seen) = prompt_of(hook, home(), hub, env, edit);
        assert_eq!((run.stdout.as_str(), offered(&seen)), ("{}\n", 0));
        assert!(run.elapsed < Duration::from_secs(5), "{:?}", run.elapsed);
        let agent = hook[0];
        assert!(
            seen.iter()
                .any(|seen| seen.path.starts_with(&format!("/v1/hub/hook/{agent}")))
        );
    };
    let never_offered = |env: Env, edit: fn(&mut Value)| never_offered_for(CLAUDE, env, edit);
    never_offered(&[], |_| {});
    never_offered(&[], |payload| {
        payload["tool_name"] = json!("AskUserQuestion")
    });
    never_offered_for(CODEX, &[], |_| {});
    never_offered_for(CODEX, &[("AGENTSCM_TEST_IDLE_MS", "600000")], |_| {});
    never_offered_for(CODEX, &[], |payload| {
        payload["tool_name"] = json!("AskUserQuestion")
    });
    never_offered(&[("AGENTSCM_REMOTE_ANSWERS", "0")], |_| {});
    never_offered(&opt_in, |payload| {
        payload["tool_name"] = json!("AskUserQuestion")
    });
    // A subagent's prompt: in a terminal the host shows its dialog only after the hook returns,
    // so it is left to the session. Started by an app, the host asks the app while the hook
    // waits, so it is offered like any other.
    let subagent: fn(&mut Value) = |payload| payload["agent_id"] = json!("sub-1");
    never_offered(
        &[
            ("AGENTSCM_REMOTE_ANSWERS", "1"),
            ("CLAUDE_CODE_ENTRYPOINT", "cli"),
        ],
        subagent,
    );
    let hub = permission_hub(200, |hash| answered(hash, "deny"));
    let app = [
        ("AGENTSCM_REMOTE_ANSWERS", "1"),
        ("CLAUDE_CODE_ENTRYPOINT", "claude-desktop"),
    ];
    let (run, seen) = permission_prompt(hub, &app, subagent);
    assert!(
        run.stdout.contains("\"behavior\":\"deny\""),
        "{}",
        run.stdout
    );
    let registered = seen
        .iter()
        .find(|seen| seen.path.starts_with("/v1/hub/permission/register"))
        .expect("the subagent's prompt was offered");
    let body: Value = serde_json::from_slice(&registered.body).unwrap();
    assert_eq!(body["agent_id"], "sub-1");
}

/// The agent token ends while the prompt is up. The hook goes on under the token this computer
/// holds by then, and leaves the prompt to the session when there is no other.
#[cfg(unix)]
#[test]
fn a_permission_prompt_goes_on_under_the_renewed_agent_token() {
    const OLD: &str = "Bearer synthetic-private-token";
    let polls = |seen: &[Seen]| -> Vec<String> {
        seen.iter()
            .filter(|seen| seen.path.starts_with("/v1/hub/permission/poll"))
            .map(|seen| seen.authorization.clone())
            .collect()
    };
    // The stub refuses the first token on a poll; `renew` says whether this computer holds a
    // new one by then.
    let ended = |renew: bool| {
        let dir = home();
        let token = dir.path().join("client.token");
        let hub = serve(move |seen| {
            let body: Value = serde_json::from_slice(&seen.body).unwrap_or(Value::Null);
            let hash = &body["input_hash"];
            if seen.path.starts_with("/v1/hub/permission/register") {
                let made = json!({"request_id": "00ff", "input_hash": hash, "state": "pending"});
                (200, made)
            } else if !seen.path.starts_with("/v1/hub/permission/poll") {
                (200, json!({}))
            } else if seen.authorization == OLD {
                if renew {
                    std::fs::write(&token, "renewed-private-token\n").unwrap();
                }
                (401, json!({"error": "unauthorized"}))
            } else {
                (200, answered(hash, "allow"))
            }
        });
        permission_prompt_in(dir, hub, &[("AGENTSCM_REMOTE_ANSWERS", "1")], |_| {})
    };
    let (run, seen) = ended(true);
    assert!(
        run.stdout.contains("\"behavior\":\"allow\""),
        "{}",
        run.stdout
    );
    assert_eq!(polls(&seen), [OLD, "Bearer renewed-private-token"]);
    let (run, seen) = ended(false);
    assert_eq!(run.stdout, "{}\n");
    assert_eq!(polls(&seen), [OLD]);
}

/// A Hub that restarted does not know the request. The hook offers the prompt again with the id
/// it holds, and leaves a Hub alone that forgets it again at once.
#[cfg(unix)]
#[test]
fn a_permission_prompt_is_offered_again_to_a_hub_that_forgot_it() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    // The stub answers the first `forgets` polls as a Hub does that never heard of the request.
    let forgetting = |forgets: usize| {
        let polls = AtomicUsize::new(0);
        serve(move |seen| {
            let body: Value = serde_json::from_slice(&seen.body).unwrap_or(Value::Null);
            let hash = &body["input_hash"];
            if seen.path.starts_with("/v1/hub/permission/register") {
                let made = json!({"request_id": "00ff", "input_hash": hash, "state": "pending"});
                (200, made)
            } else if !seen.path.starts_with("/v1/hub/permission/poll") {
                (200, json!({}))
            } else if polls.fetch_add(1, Ordering::Relaxed) < forgets {
                (404, json!({"error": "not_found"}))
            } else {
                (200, answered(hash, "allow"))
            }
        })
    };
    let offers = |seen: &[Seen]| -> Vec<Value> {
        seen.iter()
            .filter(|seen| seen.path.starts_with("/v1/hub/permission/register"))
            .map(|seen| serde_json::from_slice(&seen.body).unwrap())
            .collect()
    };
    let opt_in = [("AGENTSCM_REMOTE_ANSWERS", "1")];
    let (run, seen) = permission_prompt(forgetting(1), &opt_in, |_| {});
    assert!(
        run.stdout.contains("\"behavior\":\"allow\""),
        "{}",
        run.stdout
    );
    let offered = offers(&seen);
    assert_eq!(offered.len(), 2);
    assert_eq!(
        (offered[0].get("again"), &offered[1]["again"]),
        (None, &json!("00ff"))
    );
    let (run, seen) = permission_prompt(forgetting(2), &opt_in, |_| {});
    assert_eq!(run.stdout, "{}\n");
    assert_eq!(offers(&seen).len(), 2);
}

/// A stub Hub that answers every hook with an empty reply.
#[cfg(unix)]
fn empty_hub() -> (String, Receiver<Seen>) {
    serve(|_| (200, json!({})))
}

#[cfg(unix)]
#[test]
fn claude_delegation_events_reach_the_hub_after_throttled_activity() {
    for tool in ["Agent", "Task"] {
        for event in ["PreToolUse", "PostToolUse", "PostToolUseFailure"] {
            let dir = home();
            let (url, seen) = empty_hub();
            let args = ["claude", "--hub-url", &url];
            let env = [("AGENTSCM_HUB_TOKEN", TOKEN)];
            let activity = json!({"hook_event_name":"PreToolUse", "session_id":"s1",
                "tool_name":"Read", "tool_input":{"file_path":"/work/repo/a.rs"}});
            for forwarded in [true, false] {
                let run = run_with(&args, &env, &dir, activity.to_string().as_bytes());
                assert_eq!(run.code, Some(0));
                assert!(run.json().is_object());
                assert_eq!(seen.try_iter().count(), usize::from(forwarded));
            }
            let payload = json!({"hook_event_name":event, "session_id":"s1",
                "tool_name":tool, "tool_use_id":"delegation-1",
                "tool_input":{"prompt":"SYNTHETIC-DELEGATED-WORK"}});
            let run = run_with(&args, &env, &dir, payload.to_string().as_bytes());
            assert_eq!(run.code, Some(0));
            assert!(run.json().is_object());
            let requests: Vec<_> = seen.try_iter().collect();
            assert_eq!(requests.len(), 1, "{tool} {event}: {}", run.stdout);
            assert_eq!(requests[0].path, "/v1/hub/hook/claude");
            let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
            assert_eq!(body["hook_event_name"], event);
            assert_eq!(body["tool_name"], tool);
            assert_eq!(body["tool_use_id"], "delegation-1");
            assert!(body.get("observed").is_none(), "{body}");
            assert!(!run.stdout.contains("shell call"), "{}", run.stdout);
        }
    }
}

#[cfg(unix)]
#[test]
fn installed_claude_hooks_forward_delegation_failures_without_shell_observation() {
    for tool in ["Agent", "Task"] {
        let dir = home();
        let (url, seen) = empty_hub();
        let root = connected_checkout(&dir, &url);
        let path = std::env::var("PATH").unwrap_or_default();
        for event in ["PreToolUse", "PostToolUseFailure"] {
            let payload = json!({"hook_event_name":event,"session_id":"s1",
                "cwd":root,"tool_name":tool,"tool_use_id":"delegation-1",
                "tool_input":{"prompt":"SYNTHETIC-DELEGATED-WORK"}});
            let run = run_with(
                CLAUDE,
                &[("PATH", &path)],
                &dir,
                payload.to_string().as_bytes(),
            );
            assert_eq!(run.code, Some(0));
            let requests: Vec<_> = seen
                .try_iter()
                .filter(|request| request.path.starts_with("/v1/hub/hook/claude"))
                .collect();
            assert_eq!(requests.len(), 1, "{tool} {event}: {}", run.stdout);
            let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
            assert_eq!(body["hook_event_name"], event);
            assert_eq!(body["tool_name"], tool);
            assert!(body.get("observed").is_none(), "{body}");
        }
    }
}

#[cfg(unix)]
fn git_in(root: &std::path::Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(root)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// One shell tool event for `hook` (`CLAUDE` or `CODEX`); returns the request the Hub saw for it.
#[cfg(unix)]
fn shell_event(
    hook: &[&str],
    dir: &TempDir,
    seen: &Receiver<Seen>,
    root: &std::path::Path,
    call: (&str, &str, &str),
    path: &str,
) -> Option<Value> {
    let input = json!({"command": "echo SYNTHETIC-COMMAND-TEXT > out.txt"});
    shell_event_with(hook, dir, seen, root, call, path, input)
}

#[cfg(unix)]
fn shell_event_with(
    hook: &[&str],
    dir: &TempDir,
    seen: &Receiver<Seen>,
    root: &std::path::Path,
    (event, tool, id): (&str, &str, &str),
    path: &str,
    input: Value,
) -> Option<Value> {
    let payload = json!({"hook_event_name": event, "session_id": "s1", "cwd": root,
        "tool_name": tool, "tool_use_id": id,
        "tool_input": input,
        "tool_response": {"stdout": "SYNTHETIC-OUTPUT-TEXT"}});
    let run = run_with(hook, &[("PATH", path)], dir, payload.to_string().as_bytes());
    assert_eq!(run.code, Some(0), "{event}");
    assert!(run.json().is_object());
    let seen = seen.try_iter().last()?;
    let text = String::from_utf8_lossy(&seen.body).into_owned();
    assert!(!text.contains("SYNTHETIC-"), "{text}");
    Some(serde_json::from_slice(&seen.body).unwrap())
}

/// A `git` that behaves except that `status`, which a snapshot needs and routing does not,
/// stalls for eight seconds.
#[cfg(unix)]
fn status_stalling_git(dir: &TempDir) -> String {
    status_delaying_git(dir, "8")
}

/// A `git` that behaves except that `status` first sleeps for `seconds`.
#[cfg(unix)]
fn status_delaying_git(dir: &TempDir, seconds: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let real = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let bin = dir.path().join("status-stall-bin");
    std::fs::create_dir(&bin).unwrap();
    let script = bin.join("git");
    let text = format!(
        "#!/bin/sh\ncase \"$*\" in *status*) /bin/sleep {seconds}; exec {real} \"$@\";; *) exec {real} \"$@\";; esac\n",
        real = real.trim()
    );
    std::fs::write(&script, text).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin.display().to_string()
}

#[cfg(unix)]
fn real_path() -> String {
    std::env::var("PATH").unwrap_or_default()
}

#[cfg(unix)]
#[test]
fn a_shell_call_that_writes_a_file_reports_the_path() {
    for (hook, tool) in [
        (CLAUDE, "Bash"),
        (CODEX, "Bash"),
        (CODEX, "exec_command"),
        (CODEX, "local_shell"),
    ] {
        let dir = home();
        let (hub, seen) = empty_hub();
        let root = connected_checkout(&dir, &hub);
        let path = real_path();
        shell_event(hook, &dir, &seen, &root, ("PreToolUse", tool, "t1"), &path);
        std::fs::write(root.join("out.txt"), "x").unwrap();
        let post = shell_event(hook, &dir, &seen, &root, ("PostToolUse", tool, "t1"), &path)
            .expect("a post request");
        assert_eq!(
            post["observed"],
            json!({"outcome": "changed", "paths": ["out.txt"], "truncated": false}),
            "{post}"
        );
    }
}

#[cfg(unix)]
#[test]
fn an_observation_the_hub_never_received_still_reaches_the_agent_every_time() {
    let dir = home();
    let (hub, _seen) = serve(|seen| {
        let body: Value = serde_json::from_slice(&seen.body).unwrap_or_default();
        if body["hook_event_name"] == "PostToolUse" {
            (500, json!({"error": "boom"}))
        } else {
            (200, json!({}))
        }
    });
    let root = connected_checkout(&dir, &hub);
    let path = real_path();
    let end = |id: &str| {
        let payload = json!({"hook_event_name": "PostToolUse", "session_id": "s1", "cwd": root,
            "tool_name": "Bash", "tool_use_id": id, "tool_input": {"command": "true"}});
        let run = run_with(
            CLAUDE,
            &[("PATH", &path)],
            &dir,
            payload.to_string().as_bytes(),
        );
        assert_eq!(run.code, Some(0));
        run.json()["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    let start = |id: &str| {
        let payload = json!({"hook_event_name": "PreToolUse", "session_id": "s1", "cwd": root,
            "tool_name": "Bash", "tool_use_id": id, "tool_input": {"command": "true"}});
        run_with(
            CLAUDE,
            &[("PATH", &path)],
            &dir,
            payload.to_string().as_bytes(),
        );
    };
    for (id, file) in [("t1", "one.txt"), ("t2", "two.txt")] {
        start(id);
        std::fs::write(root.join(file), "x").unwrap();
        let text = end(id);
        assert!(
            text.contains(&format!("could not report them to the Hub: {file}")),
            "{id}: {text}"
        );
    }
    // A call whose start was never seen: the file set is unknown, and that is said too.
    let text = end("t3");
    assert!(
        text.contains("could not observe which files this shell call changed (missing snapshot)"),
        "{text}"
    );
}

/// The context the agent gets from a shell call's end after the call wrote `out.txt`, with a Hub
/// answering that end with `reply`.
#[cfg(unix)]
fn shell_end_context(hook: &[&str], failed: bool, reply: Value) -> Option<String> {
    let dir = home();
    let (hub, _seen) = serve(move |_| (200, reply.clone()));
    let root = connected_checkout(&dir, &hub);
    let path = real_path();
    let event = |name: &str| {
        let payload = json!({"hook_event_name": name, "session_id": "s1", "cwd": root,
            "tool_name": "Bash", "tool_use_id": "t1", "tool_input": {"command": "true"}});
        run_with(
            hook,
            &[("PATH", &path), ("AGENTSCM_HOOK_MODE", "verbose")],
            &dir,
            payload.to_string().as_bytes(),
        )
    };
    event("PreToolUse");
    std::fs::write(root.join("out.txt"), "x").unwrap();
    let run = event(if failed {
        "PostToolUseFailure"
    } else {
        "PostToolUse"
    });
    assert_eq!(run.code, Some(0));
    run.json()["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .map(str::to_owned)
}

#[cfg(unix)]
#[test]
fn an_observation_an_older_hub_ignored_is_said_locally() {
    for (hook, failed) in [(CLAUDE, false), (CLAUDE, true), (CODEX, false)] {
        let text = shell_end_context(hook, failed, json!({})).unwrap_or_default();
        assert!(
            text.contains("but the Hub did not acknowledge them: out.txt"),
            "{text}"
        );
    }
}

#[cfg(unix)]
#[test]
fn an_observation_the_hub_acknowledged_adds_no_local_line() {
    let reply = json!({"hookSpecificOutput": {"hookEventName": "PostToolUse",
        "additionalContext": "HUB-NOTE"}});
    let text = shell_end_context(CLAUDE, false, reply).unwrap();
    assert_eq!(text, "HUB-NOTE");
}

#[cfg(unix)]
#[test]
fn a_shell_call_that_changed_nothing_is_not_called_unacknowledged() {
    let dir = home();
    let (hub, _seen) = empty_hub();
    let root = connected_checkout(&dir, &hub);
    let path = real_path();
    let payload = |name: &str| {
        json!({"hook_event_name": name, "session_id": "s1", "cwd": root,
            "tool_name": "Bash", "tool_use_id": "t1", "tool_input": {"command": "true"}})
    };
    for name in ["PreToolUse", "PostToolUse"] {
        let run = run_with(
            CLAUDE,
            &[("PATH", &path)],
            &dir,
            payload(name).to_string().as_bytes(),
        );
        assert!(
            !run.stdout.contains("acknowledge"),
            "{name}: {}",
            run.stdout
        );
    }
}

#[cfg(unix)]
#[test]
fn a_commit_made_inside_the_call_reports_its_paths() {
    let dir = home();
    let (hub, seen) = empty_hub();
    let root = connected_checkout(&dir, &hub);
    git_in(&root, &["commit", "--allow-empty", "-m", "base", "--quiet"]);
    let path = real_path();
    let at = |event| (event, "Bash", "t1");
    shell_event(CLAUDE, &dir, &seen, &root, at("PreToolUse"), &path);
    std::fs::write(root.join("done.txt"), "x").unwrap();
    git_in(&root, &["add", "done.txt"]);
    git_in(&root, &["commit", "-m", "work", "--quiet"]);
    let post = shell_event(CLAUDE, &dir, &seen, &root, at("PostToolUse"), &path).unwrap();
    assert_eq!(post["observed"]["outcome"], "changed", "{post}");
    assert_eq!(post["observed"]["paths"], json!(["done.txt"]), "{post}");
}

/// `git_in` with both commit dates in the past, so a commit counts as made before any shell call.
#[cfg(unix)]
fn git_old(root: &std::path::Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(root)
        .env("GIT_COMMITTER_DATE", "2020-01-01T00:00:00Z")
        .env("GIT_AUTHOR_DATE", "2020-01-01T00:00:00Z")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

#[cfg(unix)]
#[test]
fn a_checkout_pull_or_merge_reports_no_paths_but_the_calls_own_edits_still_show() {
    let dir = home();
    let (hub, seen) = empty_hub();
    let root = connected_checkout(&dir, &hub);
    std::fs::write(root.join("base.txt"), "base").unwrap();
    git_in(&root, &["add", "base.txt"]);
    git_old(&root, &["commit", "-m", "base", "--quiet"]);
    git_in(&root, &["branch", "-M", "main"]);
    // Teammate work, committed before this shell session began.
    let other = dir.path().join("other");
    git_in(
        dir.path(),
        &[
            "clone",
            "--quiet",
            root.to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    std::fs::write(other.join("upstream.txt"), "u").unwrap();
    git_in(&other, &["add", "upstream.txt"]);
    git_old(&other, &["commit", "-m", "upstream", "--quiet"]);
    git_in(&root, &["checkout", "--quiet", "-b", "side"]);
    std::fs::write(root.join("side.txt"), "s").unwrap();
    git_in(&root, &["add", "side.txt"]);
    git_old(&root, &["commit", "-m", "side", "--quiet"]);
    git_in(&root, &["checkout", "--quiet", "main"]);
    let other_url = other.to_str().unwrap();
    let path = real_path();
    let observed = |id: &str, run: &dyn Fn()| {
        let at = |event| (event, "Bash", id);
        shell_event(CLAUDE, &dir, &seen, &root, at("PreToolUse"), &path);
        run();
        let post = shell_event(CLAUDE, &dir, &seen, &root, at("PostToolUse"), &path).unwrap();
        post.get("observed").cloned()
    };
    assert_eq!(
        observed("checkout", &|| git_in(
            &root,
            &["checkout", "--quiet", "side"]
        )),
        None
    );
    assert_eq!(
        observed("back", &|| git_in(&root, &["checkout", "--quiet", "main"])),
        None
    );
    assert_eq!(
        observed("pull", &|| git_in(
            &root,
            &["pull", "--quiet", "--ff-only", other_url, "HEAD"]
        )),
        None
    );
    assert_eq!(
        observed("merge", &|| git_in(
            &root,
            &["merge", "--quiet", "--no-ff", "-m", "merge", "side"]
        )),
        None
    );
    // A file the call itself writes is still reported next to a pull.
    std::fs::write(other.join("more.txt"), "m").unwrap();
    git_in(&other, &["add", "more.txt"]);
    git_old(&other, &["commit", "-m", "more", "--quiet"]);
    let edited = observed("edit", &|| {
        git_in(
            &root,
            &["pull", "--quiet", "--no-rebase", other_url, "HEAD"],
        );
        std::fs::write(root.join("mine.txt"), "m").unwrap();
    })
    .unwrap();
    assert_eq!(edited["paths"], json!(["mine.txt"]), "{edited}");
}

#[cfg(unix)]
#[test]
fn a_shell_call_that_changes_nothing_sends_no_observation() {
    let dir = home();
    let (hub, seen) = empty_hub();
    let root = connected_checkout(&dir, &hub);
    let path = real_path();
    let at = |event| (event, "Bash", "t1");
    shell_event(CLAUDE, &dir, &seen, &root, at("PreToolUse"), &path);
    let post = shell_event(CLAUDE, &dir, &seen, &root, at("PostToolUse"), &path).unwrap();
    assert!(post.get("observed").is_none(), "{post}");
    assert_eq!(post["hook_event_name"], "PostToolUse");
}

#[cfg(unix)]
#[test]
fn a_post_without_a_pre_is_unknown_and_a_snapshot_is_used_once() {
    let dir = home();
    let (hub, seen) = empty_hub();
    let root = connected_checkout(&dir, &hub);
    let path = real_path();
    let at = |event, id| (event, "Bash", id);
    let post = shell_event(CLAUDE, &dir, &seen, &root, at("PostToolUse", "t0"), &path).unwrap();
    assert_eq!(
        post["observed"],
        json!({"outcome": "unknown", "reason": "missing_snapshot"})
    );
    shell_event(CLAUDE, &dir, &seen, &root, at("PreToolUse", "t1"), &path);
    let first = shell_event(CLAUDE, &dir, &seen, &root, at("PostToolUse", "t1"), &path).unwrap();
    assert!(first.get("observed").is_none(), "{first}");
    let again = shell_event(CLAUDE, &dir, &seen, &root, at("PostToolUse", "t1"), &path).unwrap();
    assert_eq!(again["observed"]["reason"], "missing_snapshot", "{again}");
}

#[cfg(unix)]
#[test]
fn a_background_shell_call_is_unknown_not_unchanged() {
    let dir = home();
    let (hub, seen) = empty_hub();
    let root = connected_checkout(&dir, &hub);
    let path = real_path();
    let input = json!({"command": "sleep 1; echo x > out.txt", "run_in_background": true});
    let at = |event| (event, "Bash", "bg1");
    let pre = shell_event_with(
        CLAUDE,
        &dir,
        &seen,
        &root,
        at("PreToolUse"),
        &path,
        input.clone(),
    );
    assert!(pre.is_none_or(|pre| pre.get("observed").is_none()));
    let post = shell_event_with(CLAUDE, &dir, &seen, &root, at("PostToolUse"), &path, input)
        .expect("a post request");
    assert_eq!(
        post["observed"],
        json!({"outcome": "unknown", "reason": "background"}),
        "{post}"
    );
}

#[cfg(unix)]
#[test]
fn a_call_without_a_tool_use_id_is_unknown() {
    let dir = home();
    let (hub, seen) = empty_hub();
    let root = connected_checkout(&dir, &hub);
    let payload = json!({"hook_event_name": "PostToolUse", "session_id": "s1", "cwd": root,
        "tool_name": "Bash", "tool_input": {"command": "true"}});
    let path = real_path();
    let run = run_with(
        CLAUDE,
        &[("PATH", &path)],
        &dir,
        payload.to_string().as_bytes(),
    );
    assert_eq!(run.code, Some(0));
    let seen = seen.try_iter().last().unwrap();
    let body: Value = serde_json::from_slice(&seen.body).unwrap();
    assert_eq!(
        body["observed"],
        json!({"outcome": "unknown", "reason": "no_tool_use_id"})
    );
}

#[cfg(unix)]
#[test]
fn interleaved_calls_keep_their_own_snapshots() {
    let dir = home();
    let (hub, seen) = empty_hub();
    let root = connected_checkout(&dir, &hub);
    let path = real_path();
    let at = |event, id| (event, "Bash", id);
    shell_event(CLAUDE, &dir, &seen, &root, at("PreToolUse", "a"), &path);
    std::fs::write(root.join("one.txt"), "1").unwrap();
    shell_event(CLAUDE, &dir, &seen, &root, at("PreToolUse", "b"), &path);
    std::fs::write(root.join("two.txt"), "2").unwrap();
    let b = shell_event(CLAUDE, &dir, &seen, &root, at("PostToolUse", "b"), &path).unwrap();
    assert_eq!(b["observed"]["paths"], json!(["two.txt"]), "{b}");
    let a = shell_event(CLAUDE, &dir, &seen, &root, at("PostToolUse", "a"), &path).unwrap();
    assert_eq!(a["observed"]["paths"], json!(["one.txt", "two.txt"]), "{a}");
}

#[cfg(unix)]
#[test]
fn a_stalled_git_after_a_shell_call_is_unknown_within_the_limit() {
    let warm = Command::new(env!("CARGO_BIN_EXE_agentscm"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(warm.status.success());
    let dir = home();
    let (hub, seen) = empty_hub();
    let root = connected_checkout(&dir, &hub);
    let real = real_path();
    let at = |event| (event, "Bash", "t1");
    shell_event(CLAUDE, &dir, &seen, &root, at("PreToolUse"), &real);
    let stalled = status_stalling_git(&dir);
    let started = Instant::now();
    let post = shell_event(CLAUDE, &dir, &seen, &root, at("PostToolUse"), &stalled);
    assert!(started.elapsed() < Duration::from_millis(4000));
    let post = post.expect("the Hub still hears of the call");
    assert_eq!(
        post["observed"],
        json!({"outcome": "unknown", "reason": "git_failed"})
    );
}

#[cfg(unix)]
#[test]
fn a_failed_pre_snapshot_is_reported_as_such() {
    let dir = home();
    let (hub, seen) = empty_hub();
    let root = connected_checkout(&dir, &hub);
    let stalled = status_stalling_git(&dir);
    let at = |event| (event, "Bash", "t1");
    shell_event(CLAUDE, &dir, &seen, &root, at("PreToolUse"), &stalled);
    let post = shell_event(CLAUDE, &dir, &seen, &root, at("PostToolUse"), &real_path()).unwrap();
    assert_eq!(
        post["observed"],
        json!({"outcome": "unknown", "reason": "pre_snapshot_failed"}),
        "{post}"
    );
}

/// A Bash PreToolUse against a Git whose `status` takes `delay` seconds: when the Hub got the
/// request after the hook started, and how long the hook ran.
#[cfg(unix)]
fn bash_pre_with_slow_git(
    delay: &str,
) -> (
    TempDir,
    std::path::PathBuf,
    Receiver<Seen>,
    Duration,
    Duration,
) {
    let dir = home();
    let arrived = std::sync::Arc::new(std::sync::Mutex::new(None));
    let (hub, seen) = serve({
        let arrived = arrived.clone();
        move |_| {
            arrived.lock().unwrap().get_or_insert(Instant::now());
            (200, json!({}))
        }
    });
    let root = connected_checkout(&dir, &hub);
    let slow = status_delaying_git(&dir, delay);
    let payload = json!({"hook_event_name": "PreToolUse", "session_id": "s1", "cwd": root,
        "tool_name": "Bash", "tool_use_id": "t1", "tool_input": {"command": "true"}});
    let started = Instant::now();
    let run = run_with(
        CLAUDE,
        &[("PATH", &slow)],
        &dir,
        payload.to_string().as_bytes(),
    );
    assert_eq!(run.code, Some(0));
    let arrival = arrived.lock().unwrap().expect("the Hub got a request") - started;
    (dir, root, seen, arrival, run.elapsed)
}

#[cfg(unix)]
#[test]
fn a_bash_pre_snapshot_runs_beside_the_hub_request_and_is_still_stored() {
    let (dir, root, seen, arrival, elapsed) = bash_pre_with_slow_git("0.35");
    // The request left while the snapshot was still running, and the hook still waited for it:
    // the host does not run the command before the snapshot is taken.
    assert!(
        elapsed >= arrival + Duration::from_millis(150),
        "the Hub request waited for the snapshot: arrived {arrival:?}, hook ran {elapsed:?}"
    );
    assert!(elapsed >= Duration::from_millis(350), "{elapsed:?}");
    std::fs::write(root.join("out.txt"), "x").unwrap();
    let at = ("PostToolUse", "Bash", "t1");
    let post = shell_event(CLAUDE, &dir, &seen, &root, at, &real_path()).unwrap();
    assert_eq!(post["observed"]["outcome"], "changed", "{post}");
    assert_eq!(post["observed"]["paths"], json!(["out.txt"]), "{post}");
}

#[cfg(unix)]
#[test]
fn a_bash_call_that_fails_before_its_request_still_gets_its_snapshot() {
    let dir = home();
    let (hub, _seen) = empty_hub();
    let root = connected_checkout(&dir, &hub);
    // Without its token the hook cannot send a request at all.
    std::fs::remove_file(dir.path().join("client.token")).unwrap();
    let slow = status_delaying_git(&dir, "0.35");
    let event = |name: &str, path: &str| {
        let payload = json!({"hook_event_name": name, "session_id": "s1", "cwd": root,
            "tool_name": "Bash", "tool_use_id": "t1", "tool_input": {"command": "true"}});
        run_with(
            CLAUDE,
            &[("PATH", path)],
            &dir,
            payload.to_string().as_bytes(),
        )
    };
    let pre = event("PreToolUse", &slow);
    assert!(
        pre.elapsed >= Duration::from_millis(350),
        "{:?}",
        pre.elapsed
    );
    std::fs::write(root.join("out.txt"), "x").unwrap();
    let post = event("PostToolUse", &real_path());
    assert!(
        post.stdout.contains("out.txt") && !post.stdout.contains("missing_snapshot"),
        "{}",
        post.stdout
    );
}

#[test]
fn a_hub_that_cannot_be_connected_to_is_unreachable_not_slow() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let hub = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let run = run_with(
        &["claude", "--hub-url", &hub, "--repo", "acme/widgets"],
        &[("AGENTSCM_HUB_TOKEN", TOKEN)],
        &home(),
        CLAUDE_PRE.as_bytes(),
    );
    let reply = run.json();
    let context = reply["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default();
    assert!(
        context.contains(&format!("hub {hub} unreachable (could not connect)"))
            && !context.contains("did not answer"),
        "{reply}"
    );
}

#[cfg(unix)]
#[test]
fn only_a_shell_tool_failure_reaches_the_hub() {
    let dir = home();
    let (hub, seen) = empty_hub();
    let root = connected_checkout(&dir, &hub);
    let path = real_path();
    let at = |tool, id| ("PostToolUseFailure", tool, id);
    let other = shell_event(CLAUDE, &dir, &seen, &root, at("Edit", "t2"), &path);
    assert!(other.is_none(), "{other:?}");
    let shell = shell_event(CLAUDE, &dir, &seen, &root, at("Bash", "t3"), &path).unwrap();
    assert_eq!(shell["hook_event_name"], "PostToolUseFailure");
    assert_eq!(shell["observed"]["reason"], "missing_snapshot", "{shell}");
}

#[test]
fn hanging_hub_session_start_fails_open_inside_host_timeout_with_url() {
    use std::io::Write;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let hub = format!("http://{}", listener.local_addr().unwrap());
    let _holder = std::thread::spawn(move || {
        let mut conns = Vec::new();
        while let Ok((stream, _)) = listener.accept() {
            conns.push(stream);
        }
    });
    let dir = home();
    let started = std::time::Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentscm"))
        .args([
            "hook",
            "claude",
            "--hub-url",
            &hub,
            "--repo",
            "acme/widgets",
        ])
        .env_clear()
        // Windows sockets fail to start without SystemRoot.
        .envs(std::env::var_os("SystemRoot").map(|v| ("SystemRoot", v)))
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("APPDATA", dir.path().join("config"))
        .env("AGENTSCM_HUB_TOKEN", "synthetic-token")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"hook_event_name":"SessionStart","session_id":"hang-s1"}"#)
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let elapsed = started.elapsed();
    assert!(out.status.success());
    assert!(
        elapsed < std::time::Duration::from_millis(4500),
        "SessionStart took {elapsed:?}, too close to 5s host kill limit"
    );
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
    let context = reply["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or("");
    // The Hub took the connection and never answered: slow, not unreachable, and the note
    // says how long the hook waited.
    assert!(
        context.contains(&format!("hub {hub} did not answer within "))
            && !context.contains("unreachable"),
        "expected Hub URL and the wait in fail-open context: {reply}"
    );
}

#[test]
fn session_start_warns_when_hub_is_newer_even_in_silent_mode_and_strips_version() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let hub = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        for version in ["999.0.0", env!("CARGO_PKG_VERSION")] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0_u8; 4096];
            let _ = stream.read(&mut buf);
            let body = json!({"agentscm_hub_version": version}).to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).unwrap();
        }
    });
    let dir = home();
    let call = |session: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_agentscm"))
            .args([
                "hook",
                "claude",
                "--hub-url",
                &hub,
                "--repo",
                "acme/widgets",
            ])
            .current_dir(dir.path())
            .env_clear()
            // Windows sockets fail to start without SystemRoot.
            .envs(std::env::var_os("SystemRoot").map(|v| ("SystemRoot", v)))
            .env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("APPDATA", dir.path().join("config"))
            .env("AGENTSCM_HUB_TOKEN", "synthetic-token")
            .env("AGENTSCM_HOOK_MODE", "silent")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(
                json!({"hook_event_name": "SessionStart", "session_id": session})
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };

    let older = call("ver-older");
    assert!(older.get("agentscm_hub_version").is_none(), "{older}");
    let context = older["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or("");
    assert!(context.contains("older than Hub 999.0.0"), "{older}");
    assert!(context.contains("agentscm update"), "{older}");

    let same = call("ver-same");
    assert_eq!(same, json!({}));
    server.join().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hook_fails_open_with_unredacted_update_note_when_hub_refuses_below_min_client_version() {
    use std::sync::Arc;

    use agentscm::backend::LocalBackend;
    use agentscm::hub::HubState;
    use agentscm::hub::store::{
        self, ForgeIdentity, agent_token_digest, mint_agent_token, unix_now,
    };

    let hub_dir = TempDir::new().unwrap();
    let db = hub_dir.path().join("hub.sqlite");
    let store = store::open(&format!("sqlite://{}", db.display())).unwrap();
    let objects = Arc::new(LocalBackend::open(hub_dir.path().join("objects")).unwrap());
    let owner = store
        .upsert_user(
            &ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id: 77,
            },
            "alice",
        )
        .unwrap();
    let (_token_id, secret) =
        mint_agent_token(&*store, &owner.id, "hook-agent", "acme/widgets", 3600).unwrap();
    let bearer = secret.expose().to_owned();
    let digest = agent_token_digest(&bearer).unwrap();
    let principal = store.authenticate(&digest, unix_now()).unwrap().unwrap();
    let state =
        HubState::new(store, objects).with_min_client_version(semver::Version::new(999, 0, 0));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub_url = format!("http://{}", listener.local_addr().unwrap());
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(agentscm::http_listener::serve(
        listener,
        agentscm::hub::router(state.clone()),
        async move {
            let _ = stop_rx.await;
        },
    ));

    let dir = home();
    #[cfg(unix)]
    let checkout_root = {
        use std::os::unix::fs::PermissionsExt;
        let root = connected_checkout(&dir, &hub_url);
        let token_path = dir.path().join("client.token");
        std::fs::write(&token_path, format!("{bearer}\n")).unwrap();
        std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        root
    };
    #[cfg(not(unix))]
    let checkout_root = dir.path().to_path_buf();

    let run_hook = |args: &[&str], extra_env: &[(&str, &str)], payload: Value| -> Value {
        let path_env = std::env::var("PATH").unwrap_or_default();
        let mut all_env = vec![
            ("PATH", path_env.as_str()),
            ("AGENTSCM_HOOK_MODE", "verbose"),
        ];
        all_env.extend_from_slice(extra_env);
        let run = run_with(args, &all_env, &dir, payload.to_string().as_bytes());
        assert_eq!(run.code, Some(0), "hook must exit 0: {}", run.stdout);
        assert!(
            !run.stdout.contains("coordinating on"),
            "must omit 'coordinating on' on 426 refusal: {}",
            run.stdout
        );
        assert!(
            !run.stdout.contains("[redacted]"),
            "refusal note must not be redacted: {}",
            run.stdout
        );
        let reply = run.json();
        for pointer in [
            "/hookSpecificOutput/permissionDecision",
            "/permissionDecision",
            "/permission",
            "/decision",
        ] {
            assert_ne!(
                reply.pointer(pointer).and_then(Value::as_str),
                Some("deny"),
                "hook must fail open and never deny edits: {reply}"
            );
            assert_ne!(
                reply.pointer(pointer).and_then(Value::as_str),
                Some("block"),
                "hook must fail open and never block edits: {reply}"
            );
        }
        let context = reply["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or("");
        assert!(
            context.contains("agentscm update"),
            "expected 'agentscm update' in fail-open note: {reply}"
        );
        assert!(
            context.contains("999.0.0"),
            "expected minimum version 999.0.0 in fail-open note: {reply}"
        );
        reply
    };

    // Direct destination mode (cross-platform: Unix and Windows).
    let flag_args = ["claude", "--hub-url", &hub_url, "--repo", "acme/widgets"];
    let token_env = [("AGENTSCM_HUB_TOKEN", bearer.as_str())];
    run_hook(
        &flag_args,
        &token_env,
        json!({
            "hook_event_name": "SessionStart",
            "session_id": "min-ver-flag-s1",
            "cwd": checkout_root
        }),
    );
    run_hook(
        &flag_args,
        &token_env,
        json!({
            "hook_event_name": "PreToolUse",
            "session_id": "min-ver-flag-s2",
            "cwd": checkout_root,
            "tool_name": "Edit",
            "tool_input": { "file_path": checkout_root.join("src/lib.rs") }
        }),
    );

    // Client-connection mode (verifies connected checkout SessionStart omits "coordinating on ...").
    #[cfg(unix)]
    {
        let client_args = ["claude", "--client-connection"];
        run_hook(
            &client_args,
            &[],
            json!({
                "hook_event_name": "SessionStart",
                "session_id": "min-ver-client-s1",
                "cwd": checkout_root
            }),
        );
        run_hook(
            &client_args,
            &[],
            json!({
                "hook_event_name": "PreToolUse",
                "session_id": "min-ver-client-s2",
                "cwd": checkout_root,
                "tool_name": "Edit",
                "tool_input": { "file_path": checkout_root.join("src/lib.rs") }
            }),
        );
    }

    assert!(
        state
            .store
            .live_sessions(&principal, unix_now(), 16)
            .unwrap()
            .is_empty(),
        "refused hook calls must not create Hub sessions"
    );

    let _ = stop_tx.send(());
    let _ = server.await;
}

#[test]
fn user_prompt_submit_emits_discovery_slice_for_claude_client_connection() {
    let setup_repo = |root: &std::path::Path| {
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/thrash_breaker.rs"),
            "pub struct ThrashBreaker { pub streak: u32 }\n\
             pub fn record_thrash_event(breaker: &mut ThrashBreaker) -> u32 {\n\
                 breaker.streak += 1;\n\
                 breaker.streak\n\
             }\n",
        )
        .unwrap();
    };

    let run_claude_prompt = |dir: &TempDir, root: &std::path::Path, session: &str| {
        let path_env = std::env::var("PATH").unwrap_or_default();
        let payload = json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": session,
            "cwd": root,
            "prompt": "Where is record_thrash_event implemented on ThrashBreaker?"
        });
        run_with(
            &["claude", "--client-connection"],
            &[("PATH", path_env.as_str())],
            dir,
            payload.to_string().as_bytes(),
        )
    };

    // 1. Unconnected scratch git repo: UserPromptSubmit still emits discovery slice.
    let unconnected_home = home();
    let unconnected_repo = unconnected_home.path().join("scratch");
    std::fs::create_dir_all(&unconnected_repo).unwrap();
    let status = Command::new("git")
        .current_dir(&unconnected_repo)
        .args(["init", "--quiet"])
        .status()
        .unwrap();
    assert!(status.success());
    setup_repo(&unconnected_repo);

    // First turn may include the one-time fail-open note; second turn isolates the slice cleanly.
    for (turn, session) in [(1, "prompt-unconnected"), (2, "prompt-unconnected")] {
        let run = run_claude_prompt(&unconnected_home, &unconnected_repo, session);
        assert_eq!(run.code, Some(0), "turn {turn} failed: {}", run.stdout);
        let reply = run.json();
        assert_eq!(
            reply.pointer("/hookSpecificOutput/hookEventName"),
            Some(&json!("UserPromptSubmit")),
            "turn {turn}: {reply}"
        );
        let ctx = reply
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            ctx.contains("src/thrash_breaker.rs"),
            "turn {turn}: {reply}"
        );
        assert!(ctx.contains("record_thrash_event"), "turn {turn}: {reply}");
        if turn == 2 {
            assert!(
                reply.get("systemMessage").is_none(),
                "muted second prompt must not emit systemMessage: {reply}"
            );
        }
    }

    // 2. Connected scratch git repo against stub Hub: emits suffix-only discovery slice.
    #[cfg(unix)]
    {
        let (hub, _seen) = serve(|_| (200, json!({})));
        let connected_home = home();
        let connected_repo = connected_checkout(&connected_home, &hub);
        setup_repo(&connected_repo);

        let run = run_claude_prompt(&connected_home, &connected_repo, "prompt-connected");
        assert_eq!(run.code, Some(0), "{}", run.stdout);
        let reply = run.json();
        assert_eq!(
            reply.pointer("/hookSpecificOutput/hookEventName"),
            Some(&json!("UserPromptSubmit")),
            "{reply}"
        );
        let ctx = reply
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(ctx.contains("src/thrash_breaker.rs"), "{reply}");
        assert!(ctx.contains("record_thrash_event"), "{reply}");
        assert!(
            reply.get("systemMessage").is_none(),
            "connected prompt must keep static system prefixes untouched: {reply}"
        );

        // Cursor beforeSubmitPrompt must stay silent (validator rejects additional_context).
        let cursor_payload = json!({
            "hook_event_name": "beforeSubmitPrompt",
            "conversation_id": "cursor-prompt-1",
            "workspace_roots": [connected_repo],
            "prompt": "Where is record_thrash_event implemented on ThrashBreaker?"
        });
        let path_env = std::env::var("PATH").unwrap_or_default();
        let cursor_run = run_with(
            &["cursor", "--client-connection"],
            &[("PATH", path_env.as_str())],
            &connected_home,
            cursor_payload.to_string().as_bytes(),
        );
        assert_eq!(cursor_run.code, Some(0));
        assert_eq!(cursor_run.json(), json!({}));
    }
}

#[cfg(unix)]
#[test]
fn multi_harness_discovery_slice_and_cursor_pre_compact_binary_smoke() {
    let h = home();
    let repo = TempDir::new().unwrap();
    let src = repo.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("ledger.rs"),
        "pub fn reconcile_settlement_window(total_cents: u64) -> u64 { total_cents }\n",
    )
    .unwrap();
    let path_env = std::env::var("PATH").unwrap_or_default();
    let xdg = h.path().join(".config");
    let envs = [
        ("PATH", path_env.as_str()),
        ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
    ];

    // 1. Gemini CLI BeforeAgent emits hookSpecificOutput.additionalContext with zero systemMessage.
    let gemini = run_with(
        &["gemini", "--client-connection"],
        &envs,
        &h,
        json!({
            "hook_event_name": "BeforeAgent",
            "session_id": "smoke-gemini-1",
            "cwd": repo.path(),
            "prompt": "Where is reconcile_settlement_window implemented?"
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(gemini.code, Some(0), "{}", gemini.stdout);
    let gemini_json = gemini.json();
    assert!(gemini_json.get("systemMessage").is_none(), "{gemini_json}");
    assert_eq!(
        gemini_json.pointer("/hookSpecificOutput/hookEventName"),
        Some(&json!("BeforeAgent")),
        "{gemini_json}"
    );
    let gemini_ctx = gemini_json
        .pointer("/hookSpecificOutput/additionalContext")
        .and_then(Value::as_str)
        .expect("gemini additionalContext");
    assert!(
        gemini_ctx.contains("reconcile_settlement_window"),
        "{gemini_json}"
    );
    assert!(agentscm_client::discovery_slice::estimate_tokens(gemini_ctx) <= 400);

    // 2. Codex CLI UserPromptSubmit emits hookSpecificOutput.additionalContext with zero systemMessage.
    let codex = run_with(
        &["codex", "--client-connection"],
        &envs,
        &h,
        json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "smoke-codex-1",
            "cwd": repo.path(),
            "prompt": "Inspect reconcile_settlement_window in src/ledger.rs"
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(codex.code, Some(0), "{}", codex.stdout);
    let codex_json = codex.json();
    assert!(codex_json.get("systemMessage").is_none(), "{codex_json}");
    assert_eq!(
        codex_json.pointer("/hookSpecificOutput/hookEventName"),
        Some(&json!("UserPromptSubmit")),
        "{codex_json}"
    );
    let codex_ctx = codex_json
        .pointer("/hookSpecificOutput/additionalContext")
        .and_then(Value::as_str)
        .expect("codex additionalContext");
    assert!(
        codex_ctx.contains("reconcile_settlement_window"),
        "{codex_json}"
    );
    assert!(agentscm_client::discovery_slice::estimate_tokens(codex_ctx) <= 400);

    // 3. Cursor beforeSubmitPrompt stashes silently and delivers on postToolUse.
    let cursor_stash = run_with(
        &["cursor", "--client-connection"],
        &envs,
        &h,
        json!({
            "hook_event_name": "beforeSubmitPrompt",
            "conversation_id": "smoke-cursor-1",
            "workspace_roots": [repo.path()],
            "prompt": "Update reconcile_settlement_window in src/ledger.rs"
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(cursor_stash.code, Some(0));
    assert_eq!(cursor_stash.json(), json!({}));
    let cursor_post = run_with(
        &["cursor", "--client-connection"],
        &envs,
        &h,
        json!({
            "hook_event_name": "postToolUse",
            "conversation_id": "smoke-cursor-1",
            "workspace_roots": [repo.path()],
            "tool_name": "Read",
            "tool_input": {"path": "src/ledger.rs"}
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(cursor_post.code, Some(0));
    let cursor_post_json = cursor_post.json();
    assert!(
        cursor_post_json.get("systemMessage").is_none(),
        "{cursor_post_json}"
    );
    let cursor_ctx = cursor_post_json["additional_context"]
        .as_str()
        .expect("cursor additional_context");
    assert!(
        cursor_ctx.contains("reconcile_settlement_window"),
        "{cursor_post_json}"
    );

    // 4. Cursor preCompact emits observational user_message below 85% and {} at/above 85%.
    let compact_below = run_with(
        &["cursor", "--client-connection"],
        &envs,
        &h,
        json!({
            "hook_event_name": "preCompact",
            "conversation_id": "smoke-cursor-compact",
            "workspace_roots": [repo.path()],
            "context_usage_percent": 52.0,
            "context_window_size": 200_000
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(compact_below.code, Some(0));
    let below_json = compact_below.json();
    assert!(
        below_json.get("additional_context").is_none(),
        "{below_json}"
    );
    assert!(below_json.get("systemMessage").is_none(), "{below_json}");
    let user_msg = below_json["user_message"]
        .as_str()
        .expect("cursor preCompact user_message");
    assert!(
        user_msg.contains("defer mid-session compaction"),
        "{user_msg}"
    );

    let compact_near = run_with(
        &["cursor", "--client-connection"],
        &envs,
        &h,
        json!({
            "hook_event_name": "preCompact",
            "conversation_id": "smoke-cursor-compact",
            "workspace_roots": [repo.path()],
            "context_usage_percent": 85.0,
            "context_window_size": 200_000
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(compact_near.code, Some(0));
    assert_eq!(compact_near.json(), json!({}));

    // 5. Copilot command-hook userPromptSubmitted stays silent without fabricating ledger entries.
    let copilot = run_with(
        &[
            "copilot",
            "--client-connection",
            "--hook-event",
            "userPromptSubmitted",
        ],
        &envs,
        &h,
        json!({
            "sessionId": "smoke-copilot-1",
            "cwd": repo.path(),
            "prompt": "Check reconcile_settlement_window in src/ledger.rs"
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(copilot.code, Some(0));
    assert_eq!(copilot.json(), json!({}));

    // Ledger must record discovery slices for Gemini/Codex/Cursor only, and zero compact_veto.
    let ledger = std::fs::read_to_string(xdg.join("savings.jsonl")).expect("savings ledger");
    assert_eq!(
        ledger
            .lines()
            .filter(|l| l.contains("\"compact_veto\""))
            .count(),
        0,
        "observational Cursor preCompact advisory must not fabricate compact_veto savings"
    );
    assert!(
        !ledger.contains("smoke-copilot-1"),
        "silent Copilot userPromptSubmitted must not record discovery_slice savings"
    );
}
