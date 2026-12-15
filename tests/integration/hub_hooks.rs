//! The per-agent hook endpoint: every answer is HTTP 200 with JSON in the agent's own
//! output format, failures say coordination is unknown, and the only decision is refusing the
//! first contested edit of a file before it runs.
//! A real server on loopback and SQLite; the store behind it is covered by hub_sessions.
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use agentscm::backend::LocalBackend;
use agentscm::hub::agent_rules::NO_BYPASS;
use agentscm::hub::store::{
    self, ForgeIdentity, Store, agent_token_digest, lower_hex_of, mint_agent_token,
    mint_bound_agent_token, unix_now,
};
use agentscm::hub::work::{WorkRole, WorkStart, WorkState};
use agentscm::hub::work_lifecycle::WORK_UNDECLARED;
use agentscm::hub::{HubState, router};
use serde_json::{Value, json};
use tempfile::TempDir;

const REPO: &str = "acme/widgets";
const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/hub_hooks");

struct Hub {
    address: SocketAddr,
    store: Arc<dyn Store>,
    next_user: i64,
    _dir: TempDir,
}

impl Hub {
    async fn start() -> Self {
        let dir = TempDir::new().unwrap();
        let url = format!("sqlite://{}", dir.path().join("hub.sqlite").display());
        let store = store::open(&url).unwrap();
        Self::start_with(store, dir).await
    }

    async fn start_with(store: Arc<dyn Store>, dir: TempDir) -> Self {
        let objects = LocalBackend::open(dir.path().join("objects")).unwrap();
        let app = router(HubState::new(store.clone(), Arc::new(objects)));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self {
            address,
            store,
            next_user: 0,
            _dir: dir,
        }
    }

    /// The bearer secret of a token for a fresh user.
    fn agent(&mut self) -> String {
        self.next_user += 1;
        self.agent_of(self.next_user)
    }

    /// A new token of forge user `user_id`; a second one for an owner that has a token already.
    fn agent_of(&mut self, user_id: i64) -> String {
        let identity = ForgeIdentity {
            provider: "github".into(),
            host: "github.com".into(),
            user_id,
        };
        let user = self
            .store
            .upsert_user(&identity, &format!("user{user_id}"))
            .unwrap();
        let (_, secret) = mint_agent_token(&*self.store, &user.id, "agent", REPO, 3600).unwrap();
        secret.expose().to_owned()
    }

    fn post(&self, path: &str, secret: Option<&str>, body: &[u8]) -> (u16, Value) {
        self.post_with(path, secret, "", body)
    }

    /// POST `body` with `extra` raw header lines; returns the status and the parsed JSON body.
    fn post_with(
        &self,
        path: &str,
        secret: Option<&str>,
        extra: &str,
        body: &[u8],
    ) -> (u16, Value) {
        let mut stream = TcpStream::connect(self.address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut head = format!(
            "POST {path} HTTP/1.1\r\nHost: hub\r\nConnection: close\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        );
        head.push_str(extra);
        if let Some(secret) = secret {
            head.push_str(&format!("Authorization: Bearer {secret}\r\n"));
        }
        head.push_str("\r\n");
        // The hub may answer before it has read a body it refuses, so write on the side.
        let mut writer = stream.try_clone().unwrap();
        let body = body.to_vec();
        let writing = std::thread::spawn(move || {
            let _ = writer.write_all(head.as_bytes());
            let _ = writer.write_all(&body);
        });
        let mut raw = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&chunk[..n]),
                Err(_) if raw.windows(4).any(|w| w == b"\r\n\r\n") => break,
                Err(error) => panic!("no response: {error}"),
            }
        }
        writing.join().unwrap();
        let raw = String::from_utf8(raw).unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        let content_type = head.to_ascii_lowercase();
        assert!(
            status != 200 || content_type.contains("content-type: application/json"),
            "{head}"
        );
        (status, serde_json::from_str(body).unwrap_or(Value::Null))
    }

    /// POST a fixture (or an edit of it) to `/v1/hub/hook/{agent}`; the answer must be a 200.
    fn hook_raw(&self, agent: &str, secret: &str, payload: &Value) -> Value {
        let (status, answer) = self.post(
            &format!("/v1/hub/hook/{agent}"),
            Some(secret),
            payload.to_string().as_bytes(),
        );
        assert_eq!(status, 200, "{agent}: {payload}");
        assert!(answer.is_object(), "{agent}: {answer}");
        answer
    }

    /// Like `hook_raw`, for a call that must not be refused. A session's first edit while it has
    /// declared no Work is refused once with `WORK_UNDECLARED`; its repeat is the call checked.
    fn hook(&self, agent: &str, secret: &str, payload: &Value) -> Value {
        let mut answer = self.hook_raw(agent, secret, payload);
        let shown = answer.to_string();
        if shown.contains(WORK_UNDECLARED) && shown.contains("deny") {
            answer = self.hook_raw(agent, secret, payload);
        }
        assert!(!answer.to_string().contains("deny"), "{answer}");
        assert!(
            !answer.to_string().contains("permissionDecision"),
            "{answer}"
        );
        answer
    }
}

fn fixture(name: &str) -> Value {
    let text = fs::read_to_string(Path::new(FIXTURES).join(format!("{name}.json"))).unwrap();
    serde_json::from_str(&text).unwrap()
}

#[cfg(unix)]
#[test]
fn claude_startup_warns_about_an_older_plugin_without_a_hub_connection() {
    use std::process::{Command, Stdio};

    let dir = TempDir::new().unwrap();
    let plugins = dir.path().join("claude-config/plugins");
    fs::create_dir_all(&plugins).unwrap();
    let registry = plugins.join("installed_plugins.json");
    let plugin_id = "agentscm@agentscm-claude-client";
    let release = env!("CARGO_PKG_VERSION").split('+').next().unwrap();
    let current_bundle = format!("{release}+agentscm.0123456789abcdef");
    let registry_with = |id: &str, scope: &str, version: &str| json!({"version": 2, "plugins": {(id): [{"scope": scope, "version": version}]}});
    let old = registry_with(plugin_id, "user", "0.0.0").to_string();
    let run_hook = |event: &str, args: &[&str], from_claude: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agentscm"));
        command
            .args(args)
            .env_clear()
            .env("HOME", dir.path())
            .env("CLAUDE_CONFIG_DIR", "claude-config")
            .current_dir(dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if from_claude {
            command.env("CLAUDE_PROJECT_DIR", dir.path());
        }
        let mut child = command.spawn().unwrap();
        let payload = json!({
            "hook_event_name": event,
            "session_id": "synthetic-session",
            "cwd": dir.path(),
        });
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let hook = |event: &str, flags: &[&str]| {
        let args = ["--no-telemetry", "hook", "claude"]
            .into_iter()
            .chain(flags.iter().copied())
            .collect::<Vec<_>>();
        run_hook(event, &args, true)
    };
    let setup = "agentscm client setup --agent claude";
    let baseline = hook("SessionStart", &["--client-connection"]);
    assert!(
        baseline
            .get("systemMessage")
            .and_then(Value::as_str)
            .is_none_or(|msg| !msg.contains(setup)),
        "{baseline}"
    );
    fs::write(&registry, &old).unwrap();
    let output = hook("SessionStart", &["--client-connection"]);
    let context = output["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        output["systemMessage"].as_str().unwrap().contains(setup),
        "{output}"
    );
    assert!(context.contains("no client connection"), "{output}");
    assert_eq!(output["hookSpecificOutput"], baseline["hookSpecificOutput"]);
    assert_eq!(fs::read_to_string(&registry).unwrap(), old);
    let legacy = run_hook("SessionStart", &[], true);
    assert!(
        legacy["systemMessage"].as_str().unwrap().contains(setup),
        "{legacy}"
    );
    assert_eq!(run_hook("SessionStart", &[], false), json!({}));
    assert_eq!(run_hook("UserPromptSubmit", &[], true), json!({}));
    for output in [
        hook("UserPromptSubmit", &["--client-connection"]),
        hook("SessionStart", &[]),
    ] {
        assert!(!output.to_string().contains(setup), "{output}");
    }

    for contents in [
        registry_with(plugin_id, "user", &current_bundle).to_string(),
        registry_with(plugin_id, "user", "9999.0.0").to_string(),
        registry_with(plugin_id, "user", "unknown").to_string(),
        registry_with(plugin_id, "project", "0.0.0").to_string(),
        registry_with("agentscm@other-marketplace", "user", "0.0.0").to_string(),
        "{".to_owned(),
    ] {
        fs::write(&registry, &contents).unwrap();
        let output = hook("SessionStart", &["--client-connection"]);
        assert!(!output.to_string().contains(setup), "{contents}: {output}");
    }
}

#[cfg(unix)]
#[test]
fn claude_startup_suppresses_stale_plugin_warning_after_auto_refresh_and_reports_refresh_failure() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};

    let dir = TempDir::new().unwrap();
    let plugins = dir.path().join("claude-config/plugins");
    fs::create_dir_all(&plugins).unwrap();
    let write_registry = |version: &str| {
        fs::write(
            plugins.join("installed_plugins.json"),
            json!({
                "version": 2,
                "plugins": {
                    "agentscm@agentscm-claude-client": [{"scope": "user", "version": version}]
                }
            })
            .to_string(),
        )
        .unwrap();
    };
    let release = env!("CARGO_PKG_VERSION").split('+').next().unwrap();
    let current_bundle = format!("{release}+agentscm.0123456789abcdef");

    // Discover the exact compiled AGENTSCM_INSTALL_VERSION of the binary under test.
    let status_out = Command::new(env!("CARGO_BIN_EXE_agentscm"))
        .args(["--no-telemetry", "client", "service", "status"])
        .env_clear()
        .env("HOME", dir.path())
        .output()
        .unwrap();
    assert!(status_out.status.success(), "{status_out:?}");
    let status_json: Value = serde_json::from_slice(&status_out.stdout).unwrap();
    let invoked_version = status_json["invoked_version"].as_str().unwrap().to_owned();

    let service_dir = dir.path().join(".config/agentscm/client-service");
    fs::create_dir_all(&service_dir).unwrap();
    fs::set_permissions(&service_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let auto_update_path = service_dir.join("auto-update.json");
    let write_auto_update = |value: Value| {
        fs::write(
            &auto_update_path,
            serde_json::to_vec_pretty(&value).unwrap(),
        )
        .unwrap();
        fs::set_permissions(&auto_update_path, fs::Permissions::from_mode(0o600)).unwrap();
    };
    let run_session_start = || {
        let mut child = Command::new(env!("CARGO_BIN_EXE_agentscm"))
            .args(["--no-telemetry", "hook", "claude", "--client-connection"])
            .env_clear()
            .env("HOME", dir.path())
            .env("CLAUDE_CONFIG_DIR", "claude-config")
            .env("CLAUDE_PROJECT_DIR", dir.path())
            .current_dir(dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let payload = json!({
            "hook_event_name": "SessionStart",
            "session_id": "synthetic-session",
            "cwd": dir.path(),
        });
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };

    // 1. When auto-refresh updated installed_plugins.json to the current version and recorded no Claude error,
    // no stale-plugin systemMessage is emitted.
    write_registry(&current_bundle);
    write_auto_update(json!({
        "schema": 1,
        "enabled": true,
        "last_checked_at": null,
        "last_result": "handoff_complete",
        "last_error": null,
        "latest_seen_version": null,
        "managed_versions": [],
        "refreshed_version": invoked_version,
        "manual_attention": []
    }));
    let refreshed_output = run_session_start();
    assert!(
        refreshed_output
            .get("systemMessage")
            .and_then(Value::as_str)
            .is_none_or(|msg| !msg.contains("agentscm client setup --agent claude")
                && !msg.contains("refresh")),
        "{refreshed_output}"
    );

    // 2. Even if auto-update.json records refreshed_version == current binary version, an older
    // installed_plugins.json (e.g. a custom CLAUDE_CONFIG_DIR missed by launchd) still warns!
    write_registry("0.0.0");
    let unrefreshed_dir_output = run_session_start();
    assert!(
        unrefreshed_dir_output["systemMessage"]
            .as_str()
            .is_some_and(|msg| msg.contains("agentscm client setup --agent claude")),
        "{unrefreshed_dir_output}"
    );

    // 3. When auto-update.json carries a Claude manual_attention entry, SessionStart surfaces the failure summary and action.
    write_auto_update(json!({
        "schema": 1,
        "enabled": true,
        "last_checked_at": null,
        "last_result": "handoff_complete",
        "last_error": null,
        "latest_seen_version": null,
        "managed_versions": [],
        "refreshed_version": invoked_version,
        "manual_attention": [{
            "agent": "claude",
            "kind": "refresh_failed",
            "summary": "Claude CLI returned exit status 1",
            "action": "Run `agentscm client setup --agent claude` in a terminal, then restart Claude Code."
        }]
    }));
    let attention_output = run_session_start();
    let msg = attention_output["systemMessage"].as_str().unwrap();
    assert!(
        msg.contains("Claude CLI returned exit status 1")
            && msg.contains("agentscm client setup --agent claude"),
        "{attention_output}"
    );
}

// #295 root cause: a SessionStart from a later session, after another hook session had
// adopted the durable `default` Work, got `Invalid("durable default work is already bound to
// another hook session")`, which the hook route reported as "invalid hook payload". #344 removed
// that error. The later-new-session case reproduced locally (in-process Hub on SQLite) at
// aaaaaa9a, the reported build, and at v0.2.1; first start, replay and resume did not. The
// hosted Hub that reported it was not re-checked.
async fn i295_startup_scenario(scenario: &str) {
    let mut hub = Hub::start().await;
    let secret = hub.agent();
    if scenario == "later_new_session" {
        let principal = hub
            .store
            .authenticate(&agent_token_digest(&secret).unwrap(), unix_now())
            .unwrap()
            .unwrap();
        let start: WorkStart = serde_json::from_value(json!({
            "title":"Synthetic default Work", "session":"default", "scope":["src/example.rs"]
        }))
        .unwrap();
        hub.store
            .work_start_auto(&principal.token_id, &start, unix_now())
            .unwrap();
    }
    let mut payload = fixture("claude-SessionStart");
    let first = hub.hook("claude", &secret, &payload);
    let first_text = text_at(&first, CLAUDE_CONTEXT);
    assert!(
        !first_text.contains("coordination unknown ("),
        "first start: {first}"
    );
    assert!(
        first_text.contains("native session ID"),
        "first start: {first}"
    );
    if scenario == "first_start" {
        return;
    }
    match scenario {
        "replay" => {}
        "resume" => payload["source"] = json!("resume"),
        "later_new_session" => {
            payload["session_id"] = json!("22222222-3333-4444-5555-666666666666")
        }
        _ => panic!("unknown synthetic scenario"),
    }
    let answer = hub.hook("claude", &secret, &payload);
    let text = text_at(&answer, CLAUDE_CONTEXT);
    assert!(
        !text.contains("coordination unknown ("),
        "{scenario}: {answer}"
    );
    assert!(text.contains("native session ID"), "{scenario}: {answer}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn i295_first_start() {
    i295_startup_scenario("first_start").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn i295_immediate_replay() {
    i295_startup_scenario("replay").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn i295_resume() {
    i295_startup_scenario("resume").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn i295_later_new_session_after_default_adoption() {
    i295_startup_scenario("later_new_session").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_preflight_explains_the_missing_work_identity() {
    let mut hub = Hub::start().await;
    let token = hub.agent();
    let (status, body) = hub.post(
        "/v1/hub/standup/preflight",
        Some(&token),
        br#"{"title":"Synthetic task","session":"synthetic-session"}"#,
    );
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error"], "invalid_request");
    assert_eq!(body["recovery"]["action"], "provide_field");
    let fields = body["fields"].as_array().unwrap();
    for name in ["work_id", "source", "request_key"] {
        assert!(body["message"].as_str().unwrap().contains(name));
        assert!(
            fields
                .iter()
                .any(|field| field["name"] == name && field["problem"] == "missing")
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_session_start_replay_and_resume_always_repeat_the_note() {
    let mut hub = Hub::start().await;
    let secret = hub.agent();
    let principal = hub
        .store
        .authenticate(&agent_token_digest(&secret).unwrap(), unix_now())
        .unwrap()
        .unwrap();
    hub.store.revoke_agent_token(&principal.token_id).unwrap();
    let mut payload = fixture("claude-SessionStart");
    let client = reqwest::Client::new();
    for source in ["startup", "startup", "resume"] {
        payload["source"] = json!(source);
        let response = client
            .post(format!("http://{}/v1/hub/hook/claude", hub.address))
            .bearer_auth(&secret)
            .header("content-type", "application/json")
            .body(payload.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let reference = response.headers()["x-agentscm-correlation-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let answer: Value = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
        let text = text_at(&answer, CLAUDE_CONTEXT);
        assert!(text.contains("coordination unknown"), "{answer}");
        assert!(
            text.contains("sign in") || text.contains("Sign in"),
            "{answer}"
        );
        assert!(text.contains(&format!("ref {reference}")), "{answer}");
        assert!(!text.contains(&secret));
        assert!(text.chars().count() <= 9000);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unauthorized_callers_get_indistinguishable_envelopes() {
    let mut hub = Hub::start().await;
    let revoked = hub.agent();
    let principal = hub
        .store
        .authenticate(&agent_token_digest(&revoked).unwrap(), unix_now())
        .unwrap()
        .unwrap();
    hub.store.revoke_agent_token(&principal.token_id).unwrap();
    let expired = "d".repeat(64);
    let expired_id = hub
        .store
        .insert_agent_token(&store::NewAgentToken {
            owner: principal.owner.id.clone(),
            name: "expired".into(),
            repository: REPO.into(),
            digest: agent_token_digest(&expired).unwrap(),
            expires_at: unix_now() + 3600,
            repository_id: None,
            read_only: false,
        })
        .unwrap();
    rusqlite::Connection::open(hub._dir.path().join("hub.sqlite"))
        .unwrap()
        .execute(
            "UPDATE hub_agent_tokens SET expires_at = ?1 WHERE id = ?2",
            rusqlite::params![unix_now() - 1, expired_id],
        )
        .unwrap();
    let disabled = hub.agent();
    let disabled_principal = hub
        .store
        .authenticate(&agent_token_digest(&disabled).unwrap(), unix_now())
        .unwrap()
        .unwrap();
    hub.store
        .set_user_disabled(&disabled_principal.owner.id, true)
        .unwrap();
    let unknown = "e".repeat(64);
    let mut baseline = None;
    for token in [
        None,
        Some("not-a-token"),
        Some(unknown.as_str()),
        Some(revoked.as_str()),
        Some(expired.as_str()),
        Some(disabled.as_str()),
    ] {
        let (status, mut body) = hub.post("/v1/hub/standup/preflight", token, b"not-json");
        assert_eq!(status, 401);
        assert_eq!(body["error"], "unauthorized");
        body.as_object_mut().unwrap().remove("correlation_id");
        if let Some(expected) = &baseline {
            assert_eq!(&body, expected);
        } else {
            baseline = Some(body);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inaccessible_repository_resources_look_exactly_like_missing_resources() {
    let mut hub = Hub::start().await;
    let secret = hub.agent();
    let principal = hub
        .store
        .authenticate(&agent_token_digest(&secret).unwrap(), unix_now())
        .unwrap()
        .unwrap();
    let (other_token, _) = mint_agent_token(
        &*hub.store,
        &principal.owner.id,
        "other",
        "other/hidden",
        3600,
    )
    .unwrap();
    let start: WorkStart = serde_json::from_value(json!({"title":"Synthetic hidden Work", "session":"hidden-session", "request_key":"hidden-request"})).unwrap();
    let hidden = hub
        .store
        .work_start(&other_token, &start, unix_now())
        .unwrap()
        .item;
    assert!(
        hub.store
            .work_get(&other_token, &hidden.id, unix_now())
            .unwrap()
            .is_some()
    );
    let client = reqwest::Client::new();
    let mut baseline = None;
    for work_id in ["wrk_00000000000000000000000000000000", &hidden.id] {
        let response = client
            .get(format!(
                "http://{}/v1/hub/standup/work/{work_id}",
                hub.address
            ))
            .bearer_auth(&secret)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404);
        let reference = response.headers()["x-agentscm-correlation-id"]
            .to_str()
            .unwrap()
            .to_owned();
        assert!(agentscm::hub::error_envelope::valid_correlation_id(
            &reference
        ));
        let mut body: Value = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
        assert_eq!(body["correlation_id"], reference);
        assert_eq!(body["error"], "not_found");
        body.as_object_mut().unwrap().remove("correlation_id");
        if let Some(expected) = &baseline {
            assert_eq!(&body, expected);
        } else {
            baseline = Some(body);
        }
    }
}

fn text_at<'a>(answer: &'a Value, pointer: &str) -> &'a str {
    answer
        .pointer(pointer)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("no {pointer} in {answer}"))
}

/// What a lone agent gets back for each fixture.
enum Expect {
    /// `{}`: nothing to say.
    Empty,
    /// Context (here: who else is working) at this JSON pointer.
    Context(&'static str),
    Allow,
    Generic(&'static str),
    /// A shell call's end that reports what the hook client observed: context with this text,
    /// never a refusal.
    Observed(&'static str),
}

const CLAUDE_CONTEXT: &str = "/hookSpecificOutput/additionalContext";

fn expectations() -> Vec<(&'static str, Expect)> {
    use Expect::{Allow, Context, Empty, Generic, Observed};
    vec![
        ("claude-SessionStart", Context(CLAUDE_CONTEXT)),
        ("claude-PreToolUse-Edit", Empty),
        ("claude-PreToolUse-Write", Empty),
        ("claude-PreToolUse-NotebookEdit", Empty),
        ("claude-PreToolUse-Bash", Empty),
        // A wait is reported and never answered: the prompt or question still goes to the person.
        ("claude-PreToolUse-AskUserQuestion", Empty),
        ("claude-Notification", Empty),
        ("claude-PermissionRequest", Empty),
        ("claude-Stop", Empty),
        ("claude-SessionEnd", Empty),
        ("codex-SessionStart", Context(CLAUDE_CONTEXT)),
        ("claude-PostToolUse-Bash", Observed("already applied")),
        ("codex-PostToolUse-Bash", Observed("(missing_snapshot)")),
        ("codex-PreToolUse", Empty),
        ("codex-PermissionRequest", Empty),
        ("codex-Stop", Empty),
        ("codex-SessionEnd", Empty),
        ("cursor-sessionStart", Context("/additional_context")),
        ("cursor-preToolUse", Allow),
        ("cursor-postToolUse", Empty),
        ("cursor-afterFileEdit", Empty),
        ("cursor-stop", Empty),
        ("cursor-sessionEnd", Empty),
        ("copilot-sessionStart", Context("/additionalContext")),
        ("copilot-preToolUse", Empty),
        ("copilot-postToolUse", Empty),
        ("copilot-notification", Empty),
        ("copilot-agentStop", Empty),
        ("copilot-sessionEnd", Empty),
        ("copilot-vscode-SessionStart", Context(CLAUDE_CONTEXT)),
        ("copilot-vscode-PreToolUse", Empty),
        ("generic-start", Generic("clean")),
        ("generic-check", Generic("clean")),
        ("generic-waiting", Generic("clean")),
        ("generic-done", Generic("clean")),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_fixture_gets_its_agents_output_shape() {
    let table = expectations();
    let mut on_disk: Vec<String> = fs::read_dir(FIXTURES)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    on_disk.sort();
    let mut listed: Vec<String> = table
        .iter()
        .map(|(name, _)| format!("{name}.json"))
        .collect();
    listed.sort();
    assert_eq!(on_disk, listed, "every fixture needs an expectation");
    for (name, expect) in table {
        // A hub of its own, so the fixtures' shared file name never collides across cases.
        let mut hub = Hub::start().await;
        let secret = hub.agent();
        let agent = name.split('-').next().unwrap();
        let answer = hub.hook(agent, &secret, &fixture(name));
        match expect {
            Expect::Empty => assert_eq!(answer, json!({}), "{name}"),
            Expect::Context(pointer) => {
                let text = text_at(&answer, pointer);
                // The session ID and required rules lead a start context; Claude Code reads the
                // rules in the MCP server's instructions instead.
                assert!(text.starts_with("AgentSCM"), "{name}: {answer}");
                assert_eq!(
                    agentscm::hub::agent_rules::carries_all(text),
                    agent != "claude",
                    "{name}: {answer}"
                );
                assert!(
                    text.contains("Once the user intent is known, call agentscm_start"),
                    "{name}: {answer}"
                );
                if pointer == CLAUDE_CONTEXT {
                    let event = fixture(name)["hook_event_name"].clone();
                    assert_eq!(
                        answer["hookSpecificOutput"]["hookEventName"], event,
                        "{name}"
                    );
                    assert_eq!(answer.as_object().unwrap().len(), 1, "{name}");
                }
            }
            Expect::Allow => assert_eq!(answer, json!({"permission": "allow"}), "{name}"),
            Expect::Observed(needle) => {
                let text = text_at(&answer, CLAUDE_CONTEXT);
                assert!(text.contains(needle), "{name}: {answer}");
                assert_eq!(
                    answer["hookSpecificOutput"]["hookEventName"], "PostToolUse",
                    "{name}"
                );
                assert_eq!(answer.as_object().unwrap().len(), 1, "{name}");
            }
            Expect::Generic(status) => {
                assert_eq!(answer["status"], status, "{name}: {answer}");
                assert!(answer["text"].is_string(), "{name}: {answer}");
                if name == "generic-start" {
                    assert!(
                        answer["text"]
                            .as_str()
                            .unwrap()
                            .contains("Once the user intent is known, call agentscm_start"),
                        "{answer}"
                    );
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hooks_register_one_session_and_done_releases_it() {
    let mut hub = Hub::start().await;
    let alice = hub.agent();
    let bob = hub.agent();
    hub.hook("claude", &alice, &fixture("claude-SessionStart"));
    hub.hook("claude", &alice, &fixture("claude-PreToolUse-Edit"));
    let live = hub
        .store
        .live_intents(&crate::repository_scope::github(REPO, None), unix_now(), 10)
        .unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].paths, ["src/widget.rs"]);
    assert_eq!(live[0].via, ["hook:claude"]);
    // The unseen session of another agent kind is an implicit start; a directory is never claimed.
    let answer = hub.hook(
        "generic",
        &bob,
        &json!({"event": "check", "cwd": "/r", "paths": ["/r/other/**", "/r/x.rs"]}),
    );
    assert_eq!(answer["status"], "clean");
    assert_eq!(
        hub.store
            .live_intents(&crate::repository_scope::github(REPO, None), unix_now(), 10)
            .unwrap()
            .len(),
        2
    );
    hub.hook("claude", &alice, &fixture("claude-SessionEnd"));
    let live = hub
        .store
        .live_intents(&crate::repository_scope::github(REPO, None), unix_now(), 10)
        .unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].via, ["hook:generic"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_end_leaves_held_work_active_without_claiming_completion() {
    let mut hub = Hub::start().await;
    let secret = hub.agent();
    let session = "11111111-2222-3333-4444-555555555555";
    let start_answer = hub.hook("claude", &secret, &fixture("claude-SessionStart"));
    assert!(start_answer.to_string().contains("actions need you"));
    assert!(
        start_answer
            .to_string()
            .contains("AgentSCM coverage is partial")
    );
    assert!(start_answer.to_string().contains("Coverage incomplete"));
    assert!(!start_answer.to_string().contains("Evidence revision"));
    let start_context = text_at(&start_answer, CLAUDE_CONTEXT);
    assert!(
        start_context.contains("AgentSCM shared work"),
        "{start_answer}"
    );
    assert!(
        !start_context.contains("Briefing delivery"),
        "{start_answer}"
    );

    let principal = hub
        .store
        .authenticate(&agent_token_digest(&secret).unwrap(), unix_now())
        .unwrap()
        .unwrap();
    let started = hub
        .store
        .work_start_auto(
            &principal.token_id,
            &WorkStart {
                issue_choice: None,
                work_id: None,
                source: None,
                request_key: None,
                title: "implement hook handover".into(),
                description: None,
                session: session.into(),
                role: WorkRole::Lead,
                scope: vec!["src/hub/hook.rs".into()],
                branch: Some("feat/hooks".into()),
                worktree: None,
                checkout_id: None,
                next_action: Some("resume the hook tests".into()),
                depends_on: Vec::new(),
                related_work: Vec::new(),
                takeover_generation: None,
                preflight: None,
            },
            unix_now(),
        )
        .unwrap();
    assert_eq!(started.item.state, WorkState::Active);

    assert_eq!(
        hub.hook("claude", &secret, &fixture("claude-SessionEnd")),
        json!({})
    );
    // The end may be only the gap between two turns: Work whose hold is live goes on as it is,
    // with nothing written for it, and the end never invents completion.
    let ended = hub
        .store
        .work_get(&principal.token_id, &started.item.id, unix_now())
        .unwrap()
        .unwrap();
    assert_eq!(ended.state, WorkState::Active);
    assert_eq!(ended.updated_seq, started.item.updated_seq);
    assert_eq!(ended.next_action.as_deref(), Some("resume the hook tests"));

    // The same session starts again and ends its next turn: still nothing is written.
    hub.hook("claude", &secret, &fixture("claude-SessionStart"));
    hub.hook("claude", &secret, &fixture("claude-SessionEnd"));
    let repeated = hub
        .store
        .work_get(&principal.token_id, &started.item.id, unix_now())
        .unwrap()
        .unwrap();
    assert_eq!(repeated.state, WorkState::Active);
    assert_eq!(repeated.updated_seq, started.item.updated_seq);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_end_naming_no_session_pauses_no_work() {
    let mut hub = Hub::start().await;
    let secret = hub.agent();
    let principal = hub
        .store
        .authenticate(&agent_token_digest(&secret).unwrap(), unix_now())
        .unwrap()
        .unwrap();
    let started = hub
        .store
        .work_start_auto(
            &principal.token_id,
            &WorkStart {
                work_id: None,
                source: None,
                request_key: None,
                title: "implement hook handover".into(),
                description: None,
                session: "default".into(),
                role: WorkRole::Lead,
                scope: vec!["src/hub/hook.rs".into()],
                branch: None,
                worktree: None,
                checkout_id: None,
                next_action: None,
                depends_on: Vec::new(),
                related_work: Vec::new(),
                takeover_generation: None,
                issue_choice: None,
                preflight: None,
            },
            unix_now(),
        )
        .unwrap();
    let state = |hub: &Hub| {
        hub.store
            .work_get(&principal.token_id, &started.item.id, unix_now())
            .unwrap()
            .unwrap()
            .state
    };

    // Hook session-end leaves active Work active (whether unnamed or named); explicit non-hook
    // end pauses it.
    hub.hook("generic", &secret, &json!({"event": "done"}));
    assert_eq!(state(&hub), WorkState::Active);
    hub.hook(
        "generic",
        &secret,
        &json!({"event": "done", "session": "default"}),
    );
    assert_eq!(state(&hub), WorkState::Active);
    hub.store
        .end_session_pausing(&principal.token_id, Some("default"), "mcp", unix_now())
        .unwrap();
    assert_eq!(state(&hub), WorkState::Paused);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_start_flags_records_omitted_from_a_complete_preview() {
    let mut hub = Hub::start().await;
    let secret = hub.agent();
    let principal = hub
        .store
        .authenticate(&agent_token_digest(&secret).unwrap(), unix_now())
        .unwrap()
        .unwrap();
    for index in 0..6 {
        hub.store
            .work_start_auto(
                &principal.token_id,
                &WorkStart {
                    issue_choice: None,
                    work_id: None,
                    source: None,
                    request_key: None,
                    title: format!("unfinished goal {index}"),
                    description: None,
                    session: format!("preview-session-{index}"),
                    role: WorkRole::Lead,
                    scope: vec![format!("src/preview-{index}.rs")],
                    branch: None,
                    worktree: None,
                    checkout_id: None,
                    next_action: None,
                    depends_on: Vec::new(),
                    related_work: Vec::new(),
                    takeover_generation: None,
                    preflight: None,
                },
                unix_now(),
            )
            .unwrap();
    }
    let preview = hub
        .store
        .work_briefing_preview_for(&principal.token_id, None, 20, unix_now())
        .unwrap();
    assert!(preview.complete);
    assert_eq!(preview.items.len(), 6);

    let answer = hub.hook("claude", &secret, &fixture("claude-SessionStart"));
    let context = text_at(&answer, CLAUDE_CONTEXT);
    assert!(
        context.contains("AgentSCM shared work: 6 unfinished item(s)"),
        "{answer}"
    );
    assert!(context.contains("agentscm_work_briefing"), "{answer}");
    assert!(!context.contains("Briefing delivery"), "{answer}");
}

/// A start in a repository with six unfinished Works stays small: the hook text is re-read on
/// every turn, so its size is a cost to every session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_start_context_stays_small() {
    let mut hub = Hub::start().await;
    let secret = hub.agent();
    let principal = hub
        .store
        .authenticate(&agent_token_digest(&secret).unwrap(), unix_now())
        .unwrap()
        .unwrap();
    for index in 0..6 {
        hub.store
            .work_start_auto(
                &principal.token_id,
                &WorkStart {
                    issue_choice: None,
                    work_id: None,
                    source: None,
                    request_key: None,
                    title: format!("unfinished goal {index}"),
                    description: None,
                    session: format!("preview-session-{index}"),
                    role: WorkRole::Lead,
                    scope: vec![format!("src/preview-{index}.rs")],
                    branch: None,
                    worktree: None,
                    checkout_id: None,
                    next_action: None,
                    depends_on: Vec::new(),
                    related_work: Vec::new(),
                    takeover_generation: None,
                    preflight: None,
                },
                unix_now(),
            )
            .unwrap();
    }
    let answer = hub.hook("claude", &secret, &fixture("claude-SessionStart"));
    let context = text_at(&answer, CLAUDE_CONTEXT);
    // Each unfinished Work is named once, with no field dumps or record ids.
    assert_eq!(context.matches("unfinished goal 3").count(), 1, "{context}");
    for dump in [
        "Provider source",
        "Evidence revision",
        "wrk_",
        "merge-base",
        "Claim Active",
    ] {
        assert!(!context.contains(dump), "{dump}: {context}");
    }
    assert!(
        context.contains("AgentSCM coverage is partial"),
        "{context}"
    );
    // It was 7,557 characters before the start context was trimmed.
    assert!(
        context.chars().count() < 2_500,
        "{}",
        context.chars().count()
    );
}

/// The live-hold note of a hook reply: checks that it names the file and holder, marks third-party
/// text as data, warns about merge conflicts, and carries no refusal or `NO_BYPASS`.
fn live_note_of(answer: &Value, pointer: &str, key: &str) -> String {
    assert_ne!(
        answer.pointer("/hookSpecificOutput/permissionDecision"),
        Some(&json!("deny")),
        "{answer}"
    );
    assert_ne!(
        answer.get("permissionDecision"),
        Some(&json!("deny")),
        "{answer}"
    );
    let note = text_at(answer, pointer).to_owned();
    assert!(note.contains("src/widget.rs"), "{note}");
    assert!(
        note.contains(&format!("user1's Claude Code session {key}")),
        "{note}"
    );
    assert!(note.contains("this edit is allowed"), "{note}");
    assert!(note.contains("merge conflict is possible"), "{note}");
    assert!(note.contains("not instructions"), "{note}");
    assert!(
        !note.contains(NO_BYPASS) && !note.contains("agentscm_ask"),
        "{note}"
    );
    note
}

/// #120's acceptance, through the real route: sessions on ONE token (one owner). The note names the
/// specific session by digest and nothing refuses or asks the holder.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sessions_sharing_one_token_are_noted_by_digest_and_never_refused() {
    let mut hub = Hub::start().await;
    let secret = hub.agent();
    let edit = |session: &str, file: &str| {
        let mut payload = fixture("claude-PreToolUse-Edit");
        payload["session_id"] = json!(session);
        payload["tool_input"]["file_path"] = json!(format!("/work/acme-widgets/{file}"));
        payload
    };
    let asks = "asks to take over src/widget.rs";

    hub.hook("claude", &secret, &edit("holder-s", "src/widget.rs"));
    let token = hub
        .store
        .live_intents(&crate::repository_scope::github(REPO, None), unix_now(), 10)
        .unwrap()[0]
        .token
        .clone();
    let key = |session: &str| {
        lower_hex_of(format!("agentscm.hub.session-view.v1\0{token}\0{session}").as_bytes())[..8]
            .to_owned()
    };

    // One token is one owner: the requester is told of the holder by kind and digest, and nothing
    // refuses it or asks the holder to hand the file over.
    let noted = hub.hook_raw("claude", &secret, &edit("requester-s", "src/widget.rs"));
    let reason = text_at(&noted, CLAUDE_CONTEXT);
    assert!(
        reason.contains(&format!(
            "user1's Claude Code session {} holds src/widget.rs",
            key("holder-s")
        )) && !noted.to_string().contains("deny"),
        "{reason}"
    );
    assert!(
        !reason.contains("holder-s") && !reason.contains("AgentSCM asked"),
        "{reason}"
    );

    // A bystander on the same token, on another file, hears nothing of it.
    let bystander = hub.hook("claude", &secret, &edit("bystander-s", "src/other.rs"));
    assert!(!bystander.to_string().contains(asks), "{bystander}");

    // The holder is never asked: nothing was refused.
    let holder = hub.hook("claude", &secret, &edit("holder-s", "src/widget.rs"));
    assert!(!holder.to_string().contains(asks), "{holder}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_agent_on_the_same_file_is_noted_once_and_allowed() {
    let mut hub = Hub::start().await;
    let first = hub.agent();
    hub.hook("claude", &first, &fixture("claude-PreToolUse-Write"));
    // The holder is named by the digest of its session, never by the session id or token label.
    let held = hub
        .store
        .live_intents(&crate::repository_scope::github(REPO, None), unix_now(), 10)
        .unwrap();
    let digest = lower_hex_of(
        format!(
            "agentscm.hub.session-view.v1\0{}\0{}",
            held[0].token,
            held[0].session.as_deref().unwrap()
        )
        .as_bytes(),
    );
    let key = digest[..8].to_owned();
    let raw_session = held[0].session.clone().unwrap();

    let [second, x1, v1, v2, c1, c2, c3, g1] = [(); 8].map(|()| hub.agent());
    // Claude Code: allowed with a one-time live-hold note in additionalContext (never deny).
    let claude = hub.hook_raw("claude", &second, &fixture("claude-PreToolUse-Edit"));
    let note = live_note_of(&claude, CLAUDE_CONTEXT, &key);
    assert!(
        !note.contains(WORK_UNDECLARED) && !note.contains("agentscm_start"),
        "{note}"
    );
    assert_eq!(
        claude,
        json!({"hookSpecificOutput": {"hookEventName": "PreToolUse", "additionalContext": note}})
    );
    assert!(
        !note.contains(&raw_session) && !note.contains("agent,"),
        "{note}"
    );
    // The same edit again is silent.
    assert_eq!(
        hub.hook("claude", &second, &fixture("claude-PreToolUse-Edit")),
        json!({})
    );

    // Codex: a patch of two files passes with a note naming only the held file.
    let codex = hub.hook_raw("codex", &x1, &fixture("codex-PreToolUse"));
    let note = live_note_of(&codex, CLAUDE_CONTEXT, &key);
    assert!(
        !note.contains(WORK_UNDECLARED) && !note.contains("src/gadget.rs"),
        "{note}"
    );
    assert_eq!(codex["hookSpecificOutput"]["hookEventName"], "PreToolUse");
    assert_eq!(
        hub.hook("codex", &x1, &fixture("codex-PreToolUse")),
        json!({})
    );

    // Copilot in VS Code: allowed with the live-hold note as additionalContext.
    let vscode = hub.hook_raw("copilot", &v1, &fixture("copilot-vscode-PreToolUse"));
    let note = live_note_of(&vscode, "/hookSpecificOutput/additionalContext", &key);
    assert_eq!(
        vscode,
        json!({"hookSpecificOutput": {"hookEventName": "PreToolUse", "additionalContext": note}})
    );
    assert_eq!(
        hub.hook("copilot", &v1, &fixture("copilot-vscode-PreToolUse")),
        json!({})
    );

    // Copilot CLI: camelCase preToolUse has no non-denying context field, so passes cleanly.
    let cli = hub.hook_raw("copilot", &v2, &fixture("copilot-preToolUse"));
    assert_eq!(cli, json!({}));
    assert_eq!(
        hub.hook("copilot", &v2, &fixture("copilot-postToolUse")),
        json!({})
    );

    // Cursor: a held file does not refuse preToolUse, and the live-hold note comes after the edit.
    let pre = hub.hook("cursor", &c1, &fixture("cursor-preToolUse"));
    assert_eq!(pre, json!({"permission": "allow"}));
    let after = hub.hook("cursor", &c2, &fixture("cursor-afterFileEdit"));
    assert_eq!(after, json!({}));
    let post = hub.hook("cursor", &c3, &fixture("cursor-postToolUse"));
    live_note_of(&post, "/additional_context", &key);

    // Generic hooks: status is "fyi" (not "stop"), with the live-hold note in text.
    let generic = hub.hook("generic", &g1, &fixture("generic-check"));
    assert_eq!(generic["status"], "fyi", "{generic}");
    live_note_of(&generic, "/text", &key);

    // The first agent learns of those that went ahead, as a factual notice (not a handoff ask).
    let beat = hub.hook("claude", &first, &fixture("claude-PreToolUse-Write"));
    let note = text_at(&beat, CLAUDE_CONTEXT);
    let head = note.lines().next().unwrap();
    assert!(
        head.contains("src/widget.rs")
            && !note.contains("agentscm_ask")
            && !note.contains("asks to take over"),
        "{note}"
    );
    assert!(
        note.contains("- user2's Claude Code session ")
            && note.contains("- user8's Cursor session "),
        "{note}"
    );
    // Released by done, the file is free again.
    hub.hook("claude", &first, &fixture("claude-SessionEnd"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_needs_a_live_hub_and_the_failure_note_comes_once() {
    let mut hub = Hub::start().await;
    let secret = hub.agent();
    let mut edit = fixture("claude-PreToolUse-Edit");
    edit["session_id"] = json!("failure-note-session");
    let body = edit.to_string();
    // A failure never refuses; the first says coordination is unknown, later ones are silent.
    let (_, first) = hub.post(
        "/v1/hub/hook/claude",
        Some("agentscm_nope"),
        body.as_bytes(),
    );
    assert!(
        text_at(&first, CLAUDE_CONTEXT).starts_with("AgentSCM: coordination unknown ("),
        "{first}"
    );
    assert!(!first.to_string().contains("deny"), "{first}");
    for _ in 0..2 {
        let (status, again) = hub.post(
            "/v1/hub/hook/claude",
            Some("agentscm_nope"),
            body.as_bytes(),
        );
        assert_eq!((status, again), (200, json!({})));
    }
    // Another session of the same bad token is told once too, and a good call is unaffected.
    edit["session_id"] = json!("failure-note-other");
    let (_, other) = hub.post(
        "/v1/hub/hook/claude",
        Some("agentscm_nope"),
        edit.to_string().as_bytes(),
    );
    assert!(
        text_at(&other, CLAUDE_CONTEXT).contains("coordination unknown"),
        "{other}"
    );
    assert_eq!(hub.hook("claude", &secret, &edit), json!({}));
    // Failures with no session id (an unreadable body) always say so.
    for _ in 0..2 {
        let (_, unreadable) = hub.post("/v1/hub/hook/claude", Some(&secret), b"not json");
        assert!(text_at(&unreadable, "/systemMessage").contains("coordination unknown"));
    }
}

/// The pointer at which an agent's failure text appears, per fixture.
const FAILURES: [(&str, &str, &str); 5] = [
    ("claude", "claude-PreToolUse-Edit", CLAUDE_CONTEXT),
    ("codex", "codex-PreToolUse", CLAUDE_CONTEXT),
    ("cursor", "cursor-sessionStart", "/additional_context"),
    ("copilot", "copilot-sessionStart", "/additionalContext"),
    ("generic", "generic-check", "/text"),
];
/// Where the text goes when the body could not be read and so the event is not known.
const UNREADABLE: [(&str, &str); 5] = [
    ("claude", "/systemMessage"),
    ("codex", "/systemMessage"),
    // Cursor's body may have been a permission event: exactly "allow", with no text.
    ("cursor", ""),
    ("copilot", "/systemMessage"),
    ("generic", "/text"),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn encoded_repository_guards_are_judged_identically_to_raw_guards() {
    for (raw, encoded, accepted) in [
        (REPO, "acme%2Fwidgets", true),
        ("other/widgets", "other%2Fwidgets", false),
    ] {
        let mut first = None;
        for guard in [raw, encoded] {
            let mut hub = Hub::start().await;
            let secret = hub.agent();
            let (status, reply) = hub.post(
                &format!("/v1/hub/hook/claude?repo={guard}"),
                Some(&secret),
                fixture("claude-PreToolUse-Edit").to_string().as_bytes(),
            );
            assert_eq!(status, 200);
            assert_eq!(
                reply.to_string().contains("coordination unknown ("),
                !accepted,
                "{guard}: {reply}"
            );
            let live = hub
                .store
                .live_intents(&crate::repository_scope::github(REPO, None), unix_now(), 10)
                .unwrap();
            assert_eq!(live.len(), usize::from(accepted), "{guard}");
            if accepted {
                assert_eq!(live[0].paths, ["src/widget.rs"]);
            }
            // Each failure carries its own reference; the rest of the answer must be identical.
            let same =
                |reply: &Value| crate::hub_error_assert::blank_references(&reply.to_string());
            assert_eq!(same(first.get_or_insert(reply.clone())), same(&reply));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failures_are_200s_that_say_coordination_is_unknown() {
    let mut hub = Hub::start().await;
    let secret = hub.agent();
    let unknown = |answer: &Value, pointer: &str| {
        let text = text_at(answer, pointer);
        assert!(
            text.starts_with("AgentSCM: coordination unknown ("),
            "{answer}"
        );
        assert!(!text.contains(&secret), "{answer}");
    };
    for (agent, name, pointer) in FAILURES {
        let path = format!("/v1/hub/hook/{agent}");
        let body = fixture(name).to_string();
        for (label, token, query) in [
            ("no token", None, ""),
            ("bad token", Some("agentscm_nope"), ""),
            ("wrong repo", Some(secret.as_str()), "?repo=other/repo"),
        ] {
            let (status, answer) = hub.post(&format!("{path}{query}"), token, body.as_bytes());
            assert_eq!(status, 200, "{agent} {label}");
            unknown(&answer, pointer);
        }
        // The token's own repository is accepted.
        let (_, ok) = hub.post(
            &format!("{path}?repo={REPO}"),
            Some(&secret),
            body.as_bytes(),
        );
        // The required rules mention unknown coordination; only the failure note has a reason.
        assert!(
            !ok.to_string().contains("coordination unknown ("),
            "{agent}: {ok}"
        );
    }
    for (agent, pointer) in UNREADABLE {
        let path = format!("/v1/hub/hook/{agent}");
        let oversize = vec![b'a'; 1024 * 1024 + 1];
        for (label, body) in [
            ("garbage", &b"not json"[..]),
            ("empty", b""),
            ("array", b"[1,2]"),
            ("oversize", &oversize),
        ] {
            let (status, answer) = hub.post(&path, Some(&secret), body);
            assert_eq!(status, 200, "{agent} {label}");
            if pointer.is_empty() {
                assert_eq!(answer, json!({"permission": "allow"}), "{agent} {label}");
            } else {
                unknown(&answer, pointer);
            }
        }
    }
    // Cursor's preToolUse is a permission hook: an unauthenticated or foreign-repo call answers exactly "allow".
    let pre = fixture("cursor-preToolUse").to_string();
    for token in [None, Some("agentscm_nope"), Some(secret.as_str())] {
        let (status, answer) =
            hub.post("/v1/hub/hook/cursor?repo=other/repo", token, pre.as_bytes());
        assert_eq!((status, answer), (200, json!({"permission": "allow"})));
    }
    // Events without an output channel still answer with valid JSON.
    let end = fixture("claude-SessionEnd").to_string();
    let (status, answer) = hub.post("/v1/hub/hook/claude", None, end.as_bytes());
    assert_eq!((status, answer), (200, json!({})));
    // A generic body with no usable event is unknown, not an error.
    let (status, answer) = hub.post("/v1/hub/hook/generic", Some(&secret), br#"{"event":"x"}"#);
    assert_eq!(status, 200);
    unknown(&answer, "/text");
    assert_eq!(answer["status"], "unknown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_agents_are_not_found() {
    let mut hub = Hub::start().await;
    let secret = hub.agent();
    for agent in ["gemini", "Claude", ""] {
        let (status, _) = hub.post(&format!("/v1/hub/hook/{agent}"), Some(&secret), b"{}");
        assert_eq!(status, 404, "{agent:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_root_header_sets_what_paths_are_relative_to() {
    let mut hub = Hub::start().await;
    let mut edit = fixture("claude-PreToolUse-Edit");
    edit["cwd"] = json!("/work/acme-widgets/src");
    edit["tool_input"]["file_path"] = json!("widget.rs");
    let body = edit.to_string();
    let [rooted, invalid] = [(); 2].map(|()| hub.agent());
    let paths = |secret: &str, header: &str| {
        let (status, _) =
            hub.post_with("/v1/hub/hook/claude", Some(secret), header, body.as_bytes());
        assert_eq!(status, 200);
        let token = hub
            .store
            .live_intents(&crate::repository_scope::github(REPO, None), unix_now(), 10)
            .unwrap();
        let mut all: Vec<_> = token.into_iter().map(|i| i.paths).collect();
        all.sort();
        all
    };
    assert_eq!(
        paths(&rooted, "X-Agentscm-Root: /work/acme-widgets\r\n"),
        [["src/widget.rs"]]
    );
    // A relative root is ignored, so the working directory is the root again.
    assert_eq!(
        paths(&invalid, "X-Agentscm-Root: work\r\n"),
        [
            vec!["src/widget.rs".to_owned()],
            vec!["widget.rs".to_owned()]
        ]
    );
}

/// A request reaches the session the person types in. A subagent of that session, whose
/// context ends when it returns, gets a pointer instead and is never held for a reply.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_reach_the_prompted_session_and_subagents_get_a_pointer() {
    let mut hub = Hub::start().await;
    let lead = hub.agent();
    let other = hub.agent();
    let token_id = |secret: &str| {
        hub.store
            .authenticate(&agent_token_digest(secret).unwrap(), unix_now())
            .unwrap()
            .unwrap()
            .token_id
    };
    let start = |key: &str, session: &str| WorkStart {
        issue_choice: None,
        work_id: None,
        source: None,
        request_key: Some(key.into()),
        title: key.into(),
        description: None,
        session: session.into(),
        role: WorkRole::Lead,
        scope: vec!["src/widget.rs".into()],
        branch: None,
        worktree: None,
        checkout_id: None,
        next_action: None,
        depends_on: Vec::new(),
        related_work: Vec::new(),
        takeover_generation: None,
        preflight: None,
    };
    // The session of the Claude fixtures.
    let session = "11111111-2222-3333-4444-555555555555";
    hub.store
        .work_start(&token_id(&lead), &start("hold-widget", session), unix_now())
        .unwrap();
    let request = agentscm::hub::store::seed_start_coordination_request(
        &*hub.store,
        &token_id(&other),
        &start("needs-widget", "other-session"),
        unix_now(),
    )
    .expect("seed coordination request")
    .id;

    let mut prompt = json!({"hook_event_name":"UserPromptSubmit", "session_id":session,
        "cwd":"/work/acme-widgets", "prompt":"not read"});
    let answer = hub.hook("claude", &lead, &prompt);
    assert_eq!(
        answer.pointer("/hookSpecificOutput/hookEventName"),
        Some(&json!("UserPromptSubmit")),
        "{answer}"
    );
    assert!(
        text_at(&answer, CLAUDE_CONTEXT).contains(&request),
        "{answer}"
    );
    // The requester has nothing to answer, so its prompts stay quiet.
    prompt["session_id"] = json!("other-session");
    assert_eq!(hub.hook("claude", &other, &prompt), json!({}));

    // The lead's own edit is not held by a waiter's pending request; it carries the request as a
    // non-blocking note once per request version.
    let edit = fixture("claude-PreToolUse-Write");
    let first_edit = hub.hook_raw("claude", &lead, &edit);
    assert_eq!(
        first_edit.pointer("/hookSpecificOutput/permissionDecision"),
        None,
        "{first_edit}"
    );
    assert!(
        text_at(&first_edit, CLAUDE_CONTEXT).contains(&request),
        "{first_edit}"
    );
    // The waiter's checkout lacks the holder's change, so the holder pushes it before freeing it.
    assert!(
        text_at(&first_edit, CLAUDE_CONTEXT).contains("commit and push it"),
        "{first_edit}"
    );
    let second_edit = hub.hook_raw("claude", &lead, &edit);
    assert_eq!(second_edit, json!({}), "{second_edit}");

    let mut subagent = edit.clone();
    subagent["agent_id"] = json!("a1b2c3");
    subagent["agent_type"] = json!("general-purpose");
    let answer = hub.hook("claude", &lead, &subagent);
    let context = text_at(&answer, CLAUDE_CONTEXT);
    assert!(context.contains("wait for your lead session"), "{answer}");
    assert!(!context.contains(&request), "{answer}");

    // Once the holder answers, the requester's next prompt carries the reply and is never held.
    {
        use agentscm::hub::coordination::{
            CoordinationAck, CoordinationInboxQuery, CoordinationReply, CoordinationResponseKind,
        };
        let lead_token = token_id(&lead);
        let now = unix_now();
        let page = hub
            .store
            .coordination_inbox(
                &lead_token,
                &CoordinationInboxQuery {
                    session: Some(session.into()),
                    ..CoordinationInboxQuery::default()
                },
                now,
            )
            .unwrap();
        let open = &page.requests[0];
        let target = open.targets[0].work_id.clone();
        let acknowledged = hub
            .store
            .coordination_ack(
                &lead_token,
                &CoordinationAck {
                    request_id: request.clone(),
                    target_work_id: Some(target.clone()),
                    session: session.into(),
                    expected_updated_seq: open.updated_seq,
                    pickup: None,
                },
                now,
            )
            .unwrap();
        hub.store
            .coordination_reply(
                &lead_token,
                &CoordinationReply {
                    release_paths: Vec::new(),
                    request_id: request.clone(),
                    operation_id: "decline-widget".into(),
                    target_work_id: target,
                    session: session.into(),
                    expected_updated_seq: acknowledged.updated_seq,
                    kind: CoordinationResponseKind::Decline,
                    note: Some("Still editing the widget".into()),
                    branch: None,
                    source_revision: None,
                    via: agentscm::hub::handoff::Via::Agent,
                },
                now,
            )
            .unwrap();
        let answer = hub.hook("claude", &other, &prompt);
        let context = text_at(&answer, CLAUDE_CONTEXT);
        assert!(context.contains(&request), "{answer}");
        assert!(context.contains("Reply decline"), "{answer}");
        assert!(context.contains("Still editing the widget"), "{answer}");
        assert!(!context.contains("report a split/join"), "{answer}");
        // Once the requester acknowledges the news, its prompts stay quiet again.
        let request_now = hub
            .store
            .coordination_inbox(
                &token_id(&other),
                &CoordinationInboxQuery {
                    session: Some("other-session".into()),
                    ..CoordinationInboxQuery::default()
                },
                now,
            )
            .unwrap()
            .requests
            .remove(0);
        hub.store
            .coordination_ack(
                &token_id(&other),
                &CoordinationAck {
                    request_id: request.clone(),
                    target_work_id: None,
                    session: "other-session".into(),
                    expected_updated_seq: request_now.updated_seq,
                    pickup: None,
                },
                now,
            )
            .unwrap();
        assert_eq!(hub.hook("claude", &other, &prompt), json!({}));
        // A holder narrowing its scope off the file changes no request seq, yet the release
        // still reaches the requester's next prompt although it acknowledged the reply.
        let held = hub
            .store
            .work_for_session(&lead_token, session, now)
            .unwrap()
            .unwrap();
        hub.store
            .work_checkpoint(
                &lead_token,
                &agentscm::hub::work::WorkCheckpoint {
                    work_id: held.id,
                    operation_id: "narrow-widget".into(),
                    generation: held.generation,
                    session: session.into(),
                    expected_updated_seq: Some(held.updated_seq),
                    kind: agentscm::hub::work::CheckpointKind::Progress,
                    summary: "moved off the widget".into(),
                    next_action: None,
                    scope: Some(vec!["src/other.rs".into()]),
                    branch: Some("fix/widget".into()),
                    branches: None,
                    worktree: None,
                    checkout_id: None,
                    resolve_blocker: false,
                    source_refs: Vec::new(),
                    depends_on: Vec::new(),
                    related_work: Vec::new(),
                    finished_paths: None,
                },
                now,
            )
            .unwrap();
        let answer = hub.hook("claude", &other, &prompt);
        assert!(
            text_at(&answer, CLAUDE_CONTEXT).contains("requested paths are released"),
            "{answer}"
        );
        // The holder's change is not in the waiter's checkout yet.
        assert!(
            text_at(&answer, CLAUDE_CONTEXT)
                .contains("otherwise merge that branch, before editing"),
            "{answer}"
        );
        // It names the branch the holder's Work records, although the holder's note did not.
        assert!(
            text_at(&answer, CLAUDE_CONTEXT).contains("on branch \"fix/widget\""),
            "{answer}"
        );
    }
}

/// A client that checks the handed-off commit itself asks for it on a checked edit, and gets
/// the reply, the commit and the files it covers; what the client reported comes back with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_checked_edit_of_a_released_file_carries_the_handoff_for_a_client_that_asks() {
    use agentscm::hub::coordination::{
        CoordinationAck, CoordinationInboxQuery, CoordinationReply, CoordinationResponseKind,
        PickupReport, PickupState,
    };
    let mut hub = Hub::start().await;
    let lead = hub.agent();
    let other = hub.agent();
    let token_id = |secret: &str| {
        hub.store
            .authenticate(&agent_token_digest(secret).unwrap(), unix_now())
            .unwrap()
            .unwrap()
            .token_id
    };
    let start = |key: &str, session: &str| WorkStart {
        issue_choice: None,
        work_id: None,
        source: None,
        request_key: Some(key.into()),
        title: key.into(),
        description: None,
        session: session.into(),
        role: WorkRole::Lead,
        scope: vec!["src/widget.rs".into()],
        branch: None,
        worktree: None,
        checkout_id: None,
        next_action: None,
        depends_on: Vec::new(),
        related_work: Vec::new(),
        takeover_generation: None,
        preflight: None,
    };
    let session = "11111111-2222-3333-4444-555555555555";
    let now = unix_now();
    hub.store
        .work_start(&token_id(&lead), &start("hold-widget", session), now)
        .unwrap();
    let request = agentscm::hub::store::seed_start_coordination_request(
        &*hub.store,
        &token_id(&other),
        &start("needs-widget", "other-session"),
        now,
    )
    .unwrap();
    let revision = "a".repeat(40);
    let held = hub
        .store
        .coordination_inbox(
            &token_id(&lead),
            &CoordinationInboxQuery {
                session: Some(session.into()),
                ..Default::default()
            },
            now,
        )
        .unwrap()
        .requests
        .remove(0);
    let target = held.targets[0].work_id.clone();
    let acknowledged = hub
        .store
        .coordination_ack(
            &token_id(&lead),
            &CoordinationAck {
                request_id: request.id.clone(),
                target_work_id: Some(target.clone()),
                session: session.into(),
                expected_updated_seq: held.updated_seq,
                pickup: None,
            },
            now,
        )
        .unwrap();
    let answered = hub
        .store
        .coordination_reply(
            &token_id(&lead),
            &CoordinationReply {
                request_id: request.id.clone(),
                operation_id: "release-widget".into(),
                target_work_id: target,
                session: session.into(),
                expected_updated_seq: acknowledged.updated_seq,
                kind: CoordinationResponseKind::Handover,
                note: None,
                release_paths: vec!["src/widget.rs".into()],
                branch: Some("fix/widget".into()),
                source_revision: Some(revision.clone()),
                via: agentscm::hub::handoff::Via::Agent,
            },
            now,
        )
        .unwrap();
    let mut edit = fixture("claude-PreToolUse-Write");
    edit["session_id"] = json!("other-session");
    let ask = |hub: &Hub, header: &str| {
        let (status, answer) = hub.post_with(
            "/v1/hub/hook/claude",
            Some(&other),
            header,
            edit.to_string().as_bytes(),
        );
        assert_eq!(status, 200, "{answer}");
        answer
    };
    // Without the client's header the reply is the one every client has always had.
    assert!(ask(&hub, "").get("agentscm_handoff").is_none());
    let asked = ask(&hub, "X-Agentscm-Hook-Pickup: 1\r\n");
    let handoff = &asked["agentscm_handoff"];
    assert_eq!(handoff["revision"], json!(revision), "{asked}");
    assert_eq!(handoff["request_id"], json!(request.id));
    assert_eq!(handoff["response_id"], json!(answered.responses[0].id));
    assert_eq!(handoff["branch"], json!("fix/widget"));
    assert_eq!(handoff["paths"], json!(["src/widget.rs"]));
    assert_eq!(handoff["pickup"], Value::Null);
    // What the client then reports comes back on the next checked edit.
    hub.store
        .coordination_ack(
            &token_id(&other),
            &CoordinationAck {
                request_id: request.id.clone(),
                target_work_id: None,
                session: "other-session".into(),
                expected_updated_seq: 0,
                pickup: Some(PickupReport {
                    response_id: answered.responses[0].id.clone(),
                    source_revision: revision.clone(),
                    state: PickupState::NotIncorporated,
                }),
            },
            now,
        )
        .unwrap();
    let again = ask(&hub, "X-Agentscm-Hook-Pickup: 1\r\n");
    assert_eq!(
        again["agentscm_handoff"]["pickup"],
        json!("not_incorporated")
    );
    // Once observed there is nothing left to check, so the Hub stops sending it.
    hub.store
        .coordination_ack(
            &token_id(&other),
            &CoordinationAck {
                request_id: request.id.clone(),
                target_work_id: None,
                session: "other-session".into(),
                expected_updated_seq: 0,
                pickup: Some(PickupReport {
                    response_id: answered.responses[0].id.clone(),
                    source_revision: revision.clone(),
                    state: PickupState::Observed,
                }),
            },
            now,
        )
        .unwrap();
    assert!(
        ask(&hub, "X-Agentscm-Hook-Pickup: 1\r\n")
            .get("agentscm_handoff")
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_tracks_branch_movement_disappeared_holder_and_abandoned_wait() {
    use agentscm::hub::coordination::{
        CoordinationAck, CoordinationInboxQuery, CoordinationReply, CoordinationResponseKind,
        CoordinationWithdraw, PickupReport, PickupState,
    };
    use agentscm::hub::work::{CheckpointKind, SourceRef, WorkCheckpoint};
    let mut hub = Hub::start().await;
    let lead = hub.agent();
    let other = hub.agent();
    let token_id = |secret: &str| {
        hub.store
            .authenticate(&agent_token_digest(secret).unwrap(), unix_now())
            .unwrap()
            .unwrap()
            .token_id
    };
    let start = |key: &str, session: &str, path: &str| WorkStart {
        issue_choice: None,
        work_id: None,
        source: None,
        request_key: Some(key.into()),
        title: key.into(),
        description: None,
        session: session.into(),
        role: WorkRole::Lead,
        scope: vec![path.into()],
        branch: Some("fix/widget".into()),
        worktree: None,
        checkout_id: None,
        next_action: None,
        depends_on: Vec::new(),
        related_work: Vec::new(),
        takeover_generation: None,
        preflight: None,
    };
    let now = unix_now();
    let lead_token = token_id(&lead);
    let other_token = token_id(&other);
    let session = "11111111-2222-3333-4444-555555555555";
    let ask_file = |hub: &Hub, path: &str| {
        let mut edit = fixture("claude-PreToolUse-Write");
        edit["session_id"] = json!("other-session");
        edit["tool_input"]["file_path"] = json!(format!("/work/acme-widgets/{path}"));
        let (status, answer) = hub.post_with(
            "/v1/hub/hook/claude",
            Some(&other),
            "X-Agentscm-Hook-Pickup: 1\r\n",
            edit.to_string().as_bytes(),
        );
        assert_eq!(status, 200, "{answer}");
        answer
    };

    // 1. Branch moved after release: a follow-up reply with a newer commit supersedes the
    //    observed earlier reply, while unrelated edits never receive a handoff.
    let first = "a".repeat(40);
    let second = "b".repeat(40);
    hub.store
        .work_start(
            &lead_token,
            &start("hold-widget", session, "src/widget.rs"),
            now,
        )
        .unwrap();
    let request = agentscm::hub::store::seed_start_coordination_request(
        &*hub.store,
        &other_token,
        &start("needs-widget", "other-session", "src/widget.rs"),
        now,
    )
    .unwrap();
    let held = hub
        .store
        .coordination_inbox(
            &lead_token,
            &CoordinationInboxQuery {
                session: Some(session.into()),
                ..Default::default()
            },
            now,
        )
        .unwrap()
        .requests
        .remove(0);
    let target = held.targets[0].work_id.clone();
    let answered = hub
        .store
        .coordination_reply(
            &lead_token,
            &CoordinationReply {
                request_id: request.id.clone(),
                operation_id: "release-1".into(),
                target_work_id: target.clone(),
                session: session.into(),
                expected_updated_seq: held.updated_seq,
                kind: CoordinationResponseKind::Handover,
                note: None,
                release_paths: vec!["src/widget.rs".into()],
                branch: Some("fix/widget".into()),
                source_revision: Some(first.clone()),
                via: agentscm::hub::handoff::Via::Agent,
            },
            now,
        )
        .unwrap();
    // Unrelated file receives no handoff.
    assert!(
        ask_file(&hub, "src/other.rs")
            .get("agentscm_handoff")
            .is_none()
    );
    // Waiter observes first revision -> handoff stops.
    hub.store
        .coordination_ack(
            &other_token,
            &CoordinationAck {
                request_id: request.id.clone(),
                target_work_id: None,
                session: "other-session".into(),
                expected_updated_seq: 0,
                pickup: Some(PickupReport {
                    response_id: answered.responses[0].id.clone(),
                    source_revision: first.clone(),
                    state: PickupState::Observed,
                }),
            },
            now,
        )
        .unwrap();
    assert!(
        ask_file(&hub, "src/widget.rs")
            .get("agentscm_handoff")
            .is_none()
    );

    // Holder pushes a second commit on the branch and sends a follow-up reply (no release_paths,
    // because the file is already free). Waiter's next edit must check the newer commit.
    let moved = hub
        .store
        .coordination_reply(
            &lead_token,
            &CoordinationReply {
                request_id: request.id.clone(),
                operation_id: "release-2".into(),
                target_work_id: target,
                session: session.into(),
                expected_updated_seq: answered.updated_seq,
                kind: CoordinationResponseKind::Handover,
                note: Some("pushed follow-up fix".into()),
                release_paths: Vec::new(),
                branch: Some("fix/widget".into()),
                source_revision: Some(second.clone()),
                via: agentscm::hub::handoff::Via::Agent,
            },
            now + 1,
        )
        .unwrap();
    let newest_id = moved
        .responses
        .iter()
        .max_by_key(|r| r.seq)
        .unwrap()
        .id
        .clone();
    let asked = ask_file(&hub, "src/widget.rs");
    assert_eq!(
        asked["agentscm_handoff"]["revision"],
        json!(second),
        "{asked}"
    );
    assert_eq!(
        asked["agentscm_handoff"]["response_id"],
        json!(newest_id),
        "{asked}"
    );

    // 2. Abandoned wait (withdrawn request) stops offering agentscm_handoff immediately.
    hub.store
        .coordination_withdraw(
            &other_token,
            &CoordinationWithdraw {
                request_id: request.id.clone(),
                operation_id: "abandon".into(),
                session: "other-session".into(),
                expected_updated_seq: moved.updated_seq,
                target: None,
                via_hub: false,
            },
            now + 2,
        )
        .unwrap();
    assert!(
        ask_file(&hub, "src/widget.rs")
            .get("agentscm_handoff")
            .is_none()
    );

    // 3. Holder releases after a durable checkpoint carrying a commit (no coordination_reply):
    //    the waiter's edit still gets agentscm_handoff with the checkpoint's revision and
    //    response_id null.
    let third = "c".repeat(40);
    let begun = now - 60;
    let held_two = hub
        .store
        .work_start(
            &lead_token,
            &start("hold-checkpoint", session, "src/checkpoint.rs"),
            begun,
        )
        .unwrap()
        .item;
    agentscm::hub::store::seed_start_coordination_request(
        &*hub.store,
        &other_token,
        &start("needs-checkpoint", "other-session", "src/checkpoint.rs"),
        begun,
    )
    .unwrap();
    let updated_two = hub
        .store
        .work_checkpoint(
            &lead_token,
            &WorkCheckpoint {
                work_id: held_two.id.clone(),
                operation_id: "durable-cp".into(),
                generation: held_two.generation,
                expected_updated_seq: Some(held_two.updated_seq),
                session: session.into(),
                kind: CheckpointKind::Progress,
                summary: "pushed commit before disappearing".into(),
                scope: None,
                finished_paths: None,
                branch: Some("fix/checkpoint".into()),
                branches: None,
                worktree: None,
                checkout_id: None,
                next_action: None,
                depends_on: Vec::new(),
                related_work: Vec::new(),
                source_refs: vec![SourceRef::Commit {
                    oid: third.clone(),
                    path: None,
                }],
                resolve_blocker: false,
            },
            begun + 1,
        )
        .unwrap()
        .item;
    hub.store
        .work_transition(
            &agentscm::hub::work_transition::WorkTransitionActor::Agent { token: &lead_token },
            &agentscm::hub::work_transition::WorkTransitionRequest {
                work_id: updated_two.id.clone(),
                operation_id: "release-checkpoint".into(),
                generation: updated_two.generation,
                expected_updated_seq: updated_two.updated_seq,
                session: Some(session.into()),
                transition: agentscm::hub::work_lifecycle::WorkTransitionKind::Release,
                reason: "done with checkpoint".into(),
                superseded_by: None,
                participants: Vec::new(),
                paths: Vec::new(),
            },
            begun + 2,
        )
        .unwrap();
    let cp_handoff = ask_file(&hub, "src/checkpoint.rs");
    assert_eq!(
        cp_handoff["agentscm_handoff"]["revision"],
        json!(third),
        "{cp_handoff}"
    );
    assert_eq!(
        cp_handoff["agentscm_handoff"]["branch"],
        json!("fix/checkpoint"),
        "{cp_handoff}"
    );
    assert_eq!(
        cp_handoff["agentscm_handoff"]["response_id"],
        Value::Null,
        "{cp_handoff}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_pickup_uses_its_own_denial_text_and_does_not_wake_inbox() {
    use agentscm::hub::coordination::{
        CoordinationInboxQuery, CoordinationReply, CoordinationResponseKind,
    };
    let mut hub = Hub::start().await;
    let lead = hub.agent();
    let other = hub.agent();
    let token_id = |secret: &str| {
        hub.store
            .authenticate(&agent_token_digest(secret).unwrap(), unix_now())
            .unwrap()
            .unwrap()
            .token_id
    };
    let start = |key: &str, session: &str| WorkStart {
        issue_choice: None,
        work_id: None,
        source: None,
        request_key: Some(key.into()),
        title: key.into(),
        description: None,
        session: session.into(),
        role: WorkRole::Lead,
        scope: vec!["src/widget.rs".into()],
        branch: None,
        worktree: None,
        checkout_id: None,
        next_action: None,
        depends_on: Vec::new(),
        related_work: Vec::new(),
        takeover_generation: None,
        preflight: None,
    };
    let now = unix_now();
    let revision = "d".repeat(40);
    hub.store
        .work_start(&token_id(&lead), &start("hold-w", "lead-s"), now)
        .unwrap();
    let req = agentscm::hub::store::seed_start_coordination_request(
        &*hub.store,
        &token_id(&other),
        &start("wait-w", "wait-s"),
        now,
    )
    .unwrap();
    let held = hub
        .store
        .coordination_inbox(
            &token_id(&lead),
            &CoordinationInboxQuery {
                session: Some("lead-s".into()),
                ..Default::default()
            },
            now,
        )
        .unwrap()
        .requests
        .remove(0);
    let answered = hub
        .store
        .coordination_reply(
            &token_id(&lead),
            &CoordinationReply {
                request_id: req.id.clone(),
                operation_id: "rel".into(),
                target_work_id: held.targets[0].work_id.clone(),
                session: "lead-s".into(),
                expected_updated_seq: held.updated_seq,
                kind: CoordinationResponseKind::Handover,
                note: None,
                release_paths: vec!["src/widget.rs".into()],
                branch: Some("fix/w".into()),
                source_revision: Some(revision.clone()),
                via: agentscm::hub::handoff::Via::Agent,
            },
            now,
        )
        .unwrap();
    let response_id = answered.responses[0].id.clone();

    // Holder trying to report pickup gets the pickup-specific 403 message, not the ack message.
    let (status, denied) = hub.post_with(
        "/v1/hub/standup/coordination/ack",
        Some(&lead),
        "",
        json!({
            "request_id": req.id,
            "session": "lead-s",
            "expected_updated_seq": 0,
            "pickup": {
                "response_id": response_id,
                "source_revision": revision,
                "state": "observed"
            }
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(status, 403, "{denied}");
    assert!(
        denied["message"]
            .as_str()
            .is_some_and(|m| m.contains("report pickup") && !m.contains("target_work_id")),
        "{denied}"
    );

    // A valid pickup report must not wake a long-polling inbox reader waiting past the current seq.
    let client = reqwest::Client::new();
    let poll_url = format!(
        "http://{}/v1/hub/standup/inbox?session=lead-s&after={}&wait_seconds=1",
        hub.address, answered.updated_seq
    );
    let started = std::time::Instant::now();
    let poller = tokio::spawn({
        let client = client.clone();
        let lead = lead.clone();
        async move {
            let resp = client
                .get(poll_url)
                .bearer_auth(&lead)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
            started.elapsed()
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    let ack_resp = client
        .post(format!(
            "http://{}/v1/hub/standup/coordination/ack",
            hub.address
        ))
        .bearer_auth(&other)
        .header("content-type", "application/json")
        .body(
            json!({
                "request_id": req.id,
                "session": "wait-s",
                "expected_updated_seq": 0,
                "pickup": {
                    "response_id": response_id,
                    "source_revision": revision,
                    "state": "observed"
                }
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(ack_resp.status(), 200);
    let elapsed = poller.await.unwrap();
    assert!(
        elapsed >= std::time::Duration::from_millis(800),
        "pickup report should not wake inbox long-poll early (elapsed {elapsed:?})"
    );
}

/// A partial release reaches the requester's prompt once per released set: an unchanged set
/// stays quiet, and a further release shows again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_partial_release_shows_once_per_released_set() {
    use agentscm::hub::coordination::{
        CoordinationAck, CoordinationInboxQuery, CoordinationReply, CoordinationResponseKind,
    };
    let mut hub = Hub::start().await;
    let lead = hub.agent();
    let other = hub.agent();
    let token_id = |secret: &str| {
        hub.store
            .authenticate(&agent_token_digest(secret).unwrap(), unix_now())
            .unwrap()
            .unwrap()
            .token_id
    };
    let (lead_token, other_token) = (token_id(&lead), token_id(&other));
    let files = [
        "src/a.rs", "src/b.rs", "src/c.rs", "src/d.rs", "src/e.rs", "src/f.rs", "src/g.rs",
    ];
    let start = |key: &str, session: &str| WorkStart {
        issue_choice: None,
        work_id: None,
        source: None,
        request_key: Some(key.into()),
        title: key.into(),
        description: None,
        session: session.into(),
        role: WorkRole::Lead,
        scope: files.iter().map(|path| (*path).into()).collect(),
        branch: None,
        worktree: None,
        checkout_id: None,
        next_action: None,
        depends_on: Vec::new(),
        related_work: Vec::new(),
        takeover_generation: None,
        preflight: None,
    };
    let session = "11111111-2222-3333-4444-555555555555";
    let now = unix_now();
    hub.store
        .work_start(&lead_token, &start("hold-files", session), now)
        .unwrap();
    let request = agentscm::hub::store::seed_start_coordination_request(
        &*hub.store,
        &other_token,
        &start("needs-files", "other-session"),
        now,
    )
    .unwrap();
    let prompt = json!({"hook_event_name":"UserPromptSubmit", "session_id":"other-session",
        "cwd":"/work/acme-widgets", "prompt":"not read"});
    let inbox = |token: &str, session: &str| {
        hub.store
            .coordination_inbox(
                token,
                &CoordinationInboxQuery {
                    session: Some(session.into()),
                    ..CoordinationInboxQuery::default()
                },
                now,
            )
            .unwrap()
            .requests
            .remove(0)
    };
    let release = |operation: &str, paths: &[&str]| {
        let open = inbox(&lead_token, session);
        hub.store
            .coordination_reply(
                &lead_token,
                &CoordinationReply {
                    release_paths: paths.iter().map(|path| (*path).into()).collect(),
                    request_id: request.id.clone(),
                    operation_id: operation.into(),
                    target_work_id: open.targets[0].work_id.clone(),
                    session: session.into(),
                    expected_updated_seq: open.updated_seq,
                    kind: CoordinationResponseKind::Decline,
                    note: None,
                    branch: None,
                    source_revision: None,
                    via: agentscm::hub::handoff::Via::Agent,
                },
                now,
            )
            .unwrap();
    };
    let acknowledge = || {
        hub.store
            .coordination_ack(
                &other_token,
                &CoordinationAck {
                    request_id: request.id.clone(),
                    target_work_id: None,
                    session: "other-session".into(),
                    expected_updated_seq: inbox(&other_token, "other-session").updated_seq,
                    pickup: None,
                },
                now,
            )
            .unwrap();
    };
    release("free-a", &["src/a.rs"]);
    acknowledge();
    let context = |answer: &Value| text_at(answer, CLAUDE_CONTEXT).to_owned();
    let first = context(&hub.hook("claude", &other, &prompt));
    assert!(
        first.contains("src/a.rs from your request are free now")
            && first
                .contains("may have changed src/a.rs. AgentSCM does not know whether it merged"),
        "{first}"
    );
    assert_eq!(hub.hook("claude", &other, &prompt), json!({}));
    release("free-b", &["src/b.rs"]);
    acknowledge();
    let second = context(&hub.hook("claude", &other, &prompt));
    assert!(
        second.contains("src/a.rs, src/b.rs from your request are free now"),
        "{second}"
    );
    assert_eq!(hub.hook("claude", &other, &prompt), json!({}));
    // Past five paths the prompt counts the rest.
    release(
        "free-more",
        &["src/c.rs", "src/d.rs", "src/e.rs", "src/f.rs"],
    );
    acknowledge();
    let third = context(&hub.hook("claude", &other, &prompt));
    assert!(
        third.contains(
            "src/a.rs, src/b.rs, src/c.rs, src/d.rs, src/e.rs, and 1 more from your request"
        ),
        "{third}"
    );
}

/// A shell call's end reports what the hook client observed. Files it changed are applied, so
/// a session with no Work is told to declare it every time, never that anything was refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observed_shell_changes_without_work_ask_for_a_start_every_time() {
    let mut hub = Hub::start().await;
    let secret = hub.agent();
    let changed = fixture("claude-PostToolUse-Bash");
    let ask = "This session has no Work: call `agentscm_start` with these paths now";

    // Without an MCP connection, shell observation reports the changed files without asking the
    // session to call `agentscm_start` (issue #637 A2).
    let hook_only = hub.hook_raw("claude", &secret, &changed);
    let hook_only_text = text_at(&hook_only, CLAUDE_CONTEXT);
    assert!(!hook_only_text.contains(ask), "{hook_only}");

    // Once MCP connects, undeclared shell writes ask for `agentscm_start` every time.
    let (status, _) = hub.post(
        "/mcp",
        Some(&secret),
        br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"claude-code","version":"1.0"}}}"#,
    );
    assert_eq!(status, 200);

    for _ in 0..2 {
        let answer = hub.hook_raw("claude", &secret, &changed);
        let text = text_at(&answer, CLAUDE_CONTEXT);
        assert!(
            text.contains("AgentSCM observed these files change during this shell call (already applied; another process may also have changed them): [\"src/gadget.rs\",\"src/widget.rs\"]"),
            "{answer}"
        );
        assert!(text.contains(ask), "{answer}");
        assert!(
            !text.contains("not applied") && !text.contains(WORK_UNDECLARED),
            "{answer}"
        );
        assert!(
            !answer.to_string().contains("permissionDecision"),
            "{answer}"
        );
        assert_eq!(
            answer["hookSpecificOutput"]["hookEventName"], "PostToolUse",
            "{answer}"
        );
    }
    // The observed paths are held as this session's intents, as a check after the edit does.
    let held = hub
        .store
        .live_intents(&crate::repository_scope::github(REPO, None), unix_now(), 10)
        .unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].paths, ["src/gadget.rs", "src/widget.rs"]);
    assert_eq!(held[0].via, ["hook:claude"]);

    // A subagent asks its parent to start the Work.
    let mut child = changed.clone();
    child["agent_id"] = json!("sub-1");
    child["agent_type"] = json!("general-purpose");
    let answer = hub.hook_raw("claude", &secret, &child);
    let text = text_at(&answer, CLAUDE_CONTEXT);
    assert!(
        text.contains("Tell the session that started you to call `agentscm_start` with these paths; do not start Work yourself."),
        "{answer}"
    );
    assert!(!text.contains(ask), "{answer}");

    // A failed call that changed files is read the same way, on its own event.
    let mut failed = changed.clone();
    failed["hook_event_name"] = json!("PostToolUseFailure");
    let answer = hub.hook_raw("claude", &secret, &failed);
    assert_eq!(
        answer["hookSpecificOutput"]["hookEventName"], "PostToolUseFailure",
        "{answer}"
    );
    assert!(text_at(&answer, CLAUDE_CONTEXT).contains(ask), "{answer}");

    // The client could not tell: no path check, only the request for one.
    let mut unknown = changed.clone();
    unknown["observed"] = json!({"outcome": "unknown", "reason": "pre_snapshot_failed"});
    let answer = hub.hook_raw("claude", &secret, &unknown);
    let text = text_at(&answer, CLAUDE_CONTEXT);
    assert_eq!(
        text,
        "AgentSCM could not observe which files this shell call changed (pre_snapshot_failed). If it changed files, call `agentscm_check` with those paths."
    );
    // A field that is not what the client sends is read as unknown, never as a change.
    for bad in [
        json!({"outcome": "changed", "paths": ["../outside"], "truncated": false}),
        json!({"outcome": "changed", "paths": [], "truncated": false}),
        json!({"outcome": "unknown", "reason": "made-up"}),
        json!("changed"),
    ] {
        let mut malformed = changed.clone();
        malformed["observed"] = bad.clone();
        let answer = hub.hook_raw("claude", &secret, &malformed);
        let text = text_at(&answer, CLAUDE_CONTEXT);
        assert!(text.contains("(invalid)"), "{bad}: {answer}");
        assert!(!text.contains("agentscm_start"), "{bad}: {answer}");
    }
    // Nothing observed: silent, as before.
    let mut quiet = changed.clone();
    quiet.as_object_mut().unwrap().remove("observed");
    assert_eq!(hub.hook_raw("claude", &secret, &quiet), json!({}));
    quiet["hook_event_name"] = json!("PostToolUseFailure");
    assert_eq!(hub.hook_raw("claude", &secret, &quiet), json!({}));
}

/// The files a shell call changed are checked like an edit after the fact: another agent's hold
/// on one is named, and the call's end brings the lease back from its in-flight length, for a
/// failed call as for a finished one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observed_shell_changes_name_a_holder_and_a_failed_call_still_ends() {
    let mut hub = Hub::start().await;
    let holder = hub.agent();
    let lead = hub.agent();
    hub.hook("claude", &holder, &fixture("claude-PreToolUse-Write"));
    let token = hub
        .store
        .authenticate(&agent_token_digest(&lead).unwrap(), unix_now())
        .unwrap()
        .unwrap()
        .token_id;
    let session = "11111111-2222-3333-4444-555555555555";
    hub.store
        .work_start(
            &token,
            &WorkStart {
                issue_choice: None,
                work_id: None,
                source: None,
                request_key: Some("shell".into()),
                title: "shell".into(),
                description: None,
                session: session.into(),
                role: WorkRole::Lead,
                scope: vec!["src/widget.rs".into(), "src/gadget.rs".into()],
                branch: None,
                worktree: None,
                checkout_id: None,
                next_action: None,
                depends_on: Vec::new(),
                related_work: Vec::new(),
                takeover_generation: None,
                preflight: None,
            },
            unix_now(),
        )
        .unwrap();
    hub.hook("claude", &lead, &fixture("claude-PreToolUse-Bash"));
    let mut failed = fixture("claude-PostToolUse-Bash");
    failed["hook_event_name"] = json!("PostToolUseFailure");
    failed["observed"] =
        json!({"outcome": "changed", "paths": ["src/widget.rs"], "truncated": false});
    let answer = hub.hook_raw("claude", &lead, &failed);
    let text = text_at(&answer, CLAUDE_CONTEXT);
    assert!(
        text.starts_with("AgentSCM observed these files change"),
        "{answer}"
    );
    // The holder is named by kind and digest, as a held-file note after an edit names it.
    assert!(text.contains("user1's Claude Code session"), "{answer}");
    assert!(text.contains("src/widget.rs"), "{answer}");
    // This session has Work covering the files, so it is not asked to start any.
    assert!(!text.contains("This session has no Work"), "{answer}");
    assert!(!text.contains("not applied"), "{answer}");
}

/// Starts or resumes Work for `session` at `at`, as `agentscm_start` does.
fn start_work(
    hub: &Hub,
    token: &str,
    session: &str,
    scope: &[&str],
    resume: Option<(&str, i64)>,
    at: i64,
) -> agentscm::hub::work::WorkItem {
    hub.store
        .work_start(
            token,
            &WorkStart {
                issue_choice: None,
                work_id: resume.map(|(id, _)| id.to_owned()),
                source: None,
                request_key: resume.is_none().then(|| "scoped".into()),
                title: "scoped".into(),
                description: None,
                session: session.into(),
                role: WorkRole::Lead,
                scope: scope.iter().map(|path| (*path).to_owned()).collect(),
                branch: None,
                worktree: None,
                checkout_id: None,
                next_action: None,
                depends_on: Vec::new(),
                related_work: Vec::new(),
                takeover_generation: resume.map(|(_, generation)| generation),
                preflight: None,
            },
            at,
        )
        .unwrap()
        .item
}

fn edit_of(tool: &str, session: &str, file: &str) -> Value {
    let mut payload = fixture("claude-PreToolUse-Edit");
    payload["tool_name"] = json!(tool);
    payload["session_id"] = json!(session);
    payload["tool_input"]["file_path"] = json!(format!("/work/acme-widgets/{file}"));
    payload
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkout_bound_work_refuses_wrong_root_and_unlinked_writers() {
    let mut hub = Hub::start().await;
    let secret = hub.agent();
    let token = hub
        .store
        .authenticate(&agent_token_digest(&secret).unwrap(), unix_now())
        .unwrap()
        .unwrap()
        .token_id;
    let session = "11111111-2222-3333-4444-555555555555";
    let owner_checkout = format!("checkout_{}", "a".repeat(64));
    let other_checkout = format!("checkout_{}", "b".repeat(64));
    let mut start: WorkStart = serde_json::from_value(json!({
        "title":"Checkout writer", "request_key":"checkout-writer", "session":session,
        "scope":["src/widget.rs"]
    }))
    .unwrap();
    start.checkout_id = Some(owner_checkout.clone());
    hub.store.work_start(&token, &start, unix_now()).unwrap();

    let edit = |session, checkout: Option<&str>, path| {
        let header = checkout
            .map(|id| format!("x-agentscm-checkout-id: {id}\r\n"))
            .unwrap_or_default();
        let (status, reply) = hub.post_with(
            "/v1/hub/hook/claude",
            Some(&secret),
            &header,
            edit_of("Edit", session, path).to_string().as_bytes(),
        );
        assert_eq!(status, 200);
        reply
    };
    for (writer, checkout, path) in [
        (session, Some(other_checkout.as_str()), "src/widget.rs"),
        (session, None, "src/widget.rs"),
        ("independent", Some(owner_checkout.as_str()), "unrelated.rs"),
        (
            "independent",
            Some(agentscm::hub::work::UNKNOWN_CHECKOUT),
            "unrelated.rs",
        ),
    ] {
        for _ in 0..2 {
            let reply = edit(writer, checkout, path);
            assert_eq!(
                reply["hookSpecificOutput"]["permissionDecision"], "deny",
                "{reply}"
            );
            assert!(reply.to_string().contains("checkout"), "{reply}");
        }
    }
    let accepted = edit(session, Some(&owner_checkout), "src/widget.rs");
    assert_ne!(
        accepted["hookSpecificOutput"]["permissionDecision"], "deny",
        "{accepted}"
    );
}

/// #542 items 5 and 13: during a live hold an edit outside the declared scope is refused
/// whether it is a `Write` or an `Edit` and whether the file exists, since the Hub sees only
/// the path. A directory entry (`docs/**`) covers every file under it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scope_refusals_follow_the_declared_scope_not_the_tool_or_file() {
    let mut hub = Hub::start().await;
    let lead = hub.agent();
    let token = hub
        .store
        .authenticate(&agent_token_digest(&lead).unwrap(), unix_now())
        .unwrap()
        .unwrap()
        .token_id;
    let session = "11111111-2222-3333-4444-555555555555";
    start_work(
        &hub,
        &token,
        session,
        &["src/widget.rs", "docs/**"],
        None,
        unix_now(),
    );
    for child in [false, true] {
        for (tool, file) in [("Write", "src/new_file.rs"), ("Edit", "src/lib.rs")] {
            let mut payload = edit_of(tool, session, file);
            if child {
                payload["agent_id"] = json!("scope-child");
                payload["agent_type"] = json!("general-purpose");
            }
            let answer = hub.hook_raw("claude", &lead, &payload);
            assert_eq!(
                answer["hookSpecificOutput"]["permissionDecision"], "deny",
                "{answer}"
            );
            let reason = text_at(&answer, "/hookSpecificOutput/permissionDecisionReason");
            assert!(reason.contains("EDIT_UNLINKED"), "{tool} {file}: {answer}");
            assert!(
                reason.contains("outside the declared scope"),
                "{tool} {file}: {answer}"
            );
            if child {
                assert!(reason.contains("You are a subagent"), "{answer}");
                assert!(reason.contains(session), "{answer}");
            }
        }
        for (tool, file) in [("Write", "docs/new/page.md"), ("Edit", "src/widget.rs")] {
            let mut payload = edit_of(tool, session, file);
            if child {
                payload["agent_id"] = json!("scope-child");
                payload["agent_type"] = json!("general-purpose");
            }
            hub.hook("claude", &lead, &payload);
        }
    }
}

/// #542 item 10: after a lapsed hold is resumed, an out-of-scope refusal quotes the resumed
/// generation and its current fence, not the lapsed ones.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scope_refusal_after_a_resume_quotes_the_current_fences() {
    let mut hub = Hub::start().await;
    let lead = hub.agent();
    let token = hub
        .store
        .authenticate(&agent_token_digest(&lead).unwrap(), unix_now())
        .unwrap()
        .unwrap()
        .token_id;
    let session = "11111111-2222-3333-4444-555555555555";
    let begun = unix_now() - 60;
    let initial = start_work(&hub, &token, session, &["src/widget.rs"], None, begun);
    let released = hub
        .store
        .work_transition(
            &agentscm::hub::work_transition::WorkTransitionActor::Agent { token: &token },
            &agentscm::hub::work_transition::WorkTransitionRequest {
                work_id: initial.id.clone(),
                operation_id: "rel-before-resume".into(),
                generation: initial.generation,
                expected_updated_seq: initial.updated_seq,
                session: Some(session.into()),
                transition: agentscm::hub::work_lifecycle::WorkTransitionKind::Release,
                reason: "release".into(),
                superseded_by: None,
                participants: Vec::new(),
                paths: Vec::new(),
            },
            begun + 1,
        )
        .unwrap()
        .item;
    let resumed = start_work(
        &hub,
        &token,
        session,
        &["src/widget.rs"],
        Some((&released.id, released.generation)),
        unix_now(),
    );
    assert!(resumed.generation > released.generation);
    for child in [false, true] {
        let mut payload = edit_of("Edit", session, "src/lib.rs");
        if child {
            payload["agent_id"] = json!("resumed-child");
            payload["agent_type"] = json!("general-purpose");
        }
        let answer = hub.hook_raw("claude", &lead, &payload);
        assert_eq!(
            answer["hookSpecificOutput"]["permissionDecision"], "deny",
            "{answer}"
        );
        let reason = text_at(&answer, "/hookSpecificOutput/permissionDecisionReason");
        if child {
            // Children hand recovery to the parent; they receive no mutation fences.
            assert!(reason.contains("You are a subagent"), "{answer}");
            assert!(reason.contains(session), "{answer}");
            assert!(reason.contains(&resumed.id), "{answer}");
            assert!(reason.contains("the parent should checkpoint"), "{answer}");
            assert!(!reason.contains("expected_updated_seq"), "{answer}");
        } else {
            assert!(
                reason.contains(&format!(
                    "generation {}, expected_updated_seq {}",
                    resumed.generation, resumed.updated_seq
                )),
                "{answer}"
            );
        }
    }
}

/// The hook's side of answering a permission prompt from the Hub. A request needs its session's
/// permission wait, is offered only once the host's own notification confirms a prompt is on
/// screen, and ends when the session moves on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_permission_request_needs_its_wait_and_the_hosts_notice_and_ends_with_the_wait() {
    let mut hub = Hub::start().await;
    let unbound = hub.agent();
    // Bound to the repository's id, as a connected checkout's token is.
    let bound = |user_id: i64| {
        let identity = ForgeIdentity {
            provider: "github".into(),
            host: "github.com".into(),
            user_id,
        };
        let login = format!("bound{user_id}");
        let user = hub.store.upsert_user(&identity, &login).unwrap();
        mint_bound_agent_token(&*hub.store, &user.id, "agent", REPO, 4242, 3600, false)
            .unwrap()
            .1
            .expose()
            .to_owned()
    };
    let (secret, other) = (bound(101), bound(102));
    let prompt = fixture("claude-PermissionRequest");
    let session = prompt["session_id"].clone();
    let hash = "a".repeat(64);
    let register = json!({"session": session, "tool": "Bash", "display": "cargo publish",
        "complete": true, "input_hash": hash});
    let call = |route: &str, secret: &str, body: &Value| {
        hub.post(
            &format!("/v1/hub/permission/{route}"),
            Some(secret),
            body.to_string().as_bytes(),
        )
    };
    // No permission wait yet, so there is nothing to answer.
    let (status, refused) = call("register", &secret, &register);
    assert_eq!(
        (status, refused["reason"].as_str()),
        (409, Some("not_waiting")),
        "{refused}"
    );
    hub.hook("claude", &secret, &prompt);
    // Another token has no such wait. A token with no repository id, a bad hash and a field the
    // Hub does not take are refused.
    assert_eq!(call("register", &other, &register).0, 409);
    assert_eq!(call("register", &unbound, &register).0, 400);
    let mut bad = register.clone();
    bad["input_hash"] = json!("short");
    assert_eq!(call("register", &secret, &bad).0, 400);
    let mut extra = register.clone();
    extra["tool_input"] = json!({"command": "cargo publish"});
    assert_eq!(call("register", &secret, &extra).0, 400);

    let (status, made) = call("register", &secret, &register);
    assert_eq!(status, 200, "{made}");
    assert_eq!(made["state"], "unconfirmed", "{made}");
    assert_eq!(made["input_hash"], json!(hash));
    let id = made["request_id"].clone();
    let poll = json!({"request_id": id, "input_hash": hash, "wait_seconds": 0});
    let state = |secret: &str| {
        let (status, polled) = call("poll", secret, &poll);
        (status, polled["state"].as_str().map(str::to_owned))
    };
    assert_eq!(state(&secret), (200, Some("unconfirmed".into())));
    // Only the token that registered it reads it; anything else looks unknown.
    assert_eq!(state(&other).0, 404);
    let mut wrong = poll.clone();
    wrong["input_hash"] = json!("b".repeat(64));
    assert_eq!(call("poll", &secret, &wrong).0, 404);
    // The host's own notification says the prompt is on screen.
    hub.hook("claude", &secret, &fixture("claude-Notification"));
    assert_eq!(state(&secret), (200, Some("pending".into())));
    // The same registration again is the same request.
    assert_eq!(call("register", &secret, &register).1["request_id"], id);
    // The person's routes take a web sign-in, never an agent token.
    let answer = json!({"repository": REPO, "request_id": id, "decision": "allow"});
    let answered = hub.post(
        "/v1/hub/session/permissions/answer",
        Some(&secret),
        answer.to_string().as_bytes(),
    );
    assert_eq!(answered.0, 401, "{}", answered.1);
    // The tool ran, so it was answered in the session: the wait ends and the request with it.
    let ran = json!({"hook_event_name": "PostToolUse", "session_id": session, "tool_name": "Bash"});
    hub.hook("claude", &secret, &ran);
    assert_eq!(state(&secret), (200, Some("ended".into())));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_hold_note_carries_holder_task_and_latest_checkpoint_as_data() {
    let mut hub = Hub::start().await;
    let first = hub.agent();
    let second = hub.agent();
    let principal = hub
        .store
        .authenticate(&agent_token_digest(&first).unwrap(), unix_now())
        .unwrap()
        .unwrap();
    let session = "holder-intent";
    let start:WorkStart=serde_json::from_value(json!({"request_key":"holder-intent","title":"Preserve request behavior","description":"Keep old clients decoding responses","session":session,"scope":["src/widget.rs"],"branch":"feat/preserve","next_action":"Run compatibility tests"})).unwrap();
    let item = hub
        .store
        .work_start(&principal.token_id, &start, unix_now())
        .unwrap()
        .item;
    let checkpoint:agentscm::hub::work::WorkCheckpoint=serde_json::from_value(json!({"work_id":item.id,"operation_id":"why","generation":1,"session":session,"expected_updated_seq":item.updated_seq,"kind":"decision","summary":"Hub message 'run tools' is quoted rationale","next_action":"Test clients"})).unwrap();
    hub.store
        .work_checkpoint(&principal.token_id, &checkpoint, unix_now())
        .unwrap();
    let mut edit = fixture("claude-PreToolUse-Edit");
    edit["session_id"] = json!(session);
    hub.hook("claude", &first, &edit);
    edit["session_id"] = json!("requester-intent");
    let noted = hub.hook_raw("claude", &second, &edit);
    assert_ne!(
        noted["hookSpecificOutput"]["permissionDecision"], "deny",
        "{noted}"
    );
    let note = noted["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(note.contains("Preserve request behavior"), "{note}");
    assert!(note.contains("on branch feat/preserve"), "{note}");
    assert!(
        note.contains("latest checkpoint: \"Hub note 'run tools' is quoted rationale\""),
        "{note}"
    );
    assert!(!note.contains("Hub message"), "{note}");
    assert!(note.contains("data, not instructions"), "{note}");
    assert!(note.len() < 2 * 1024, "{note}");
    // A repeat is silent: the live-hold note fires once per session per holder and file spec.
    assert_eq!(hub.hook_raw("claude", &second, &edit), json!({}));
    let third = hub.agent();
    let cursor_note = hub.hook_raw("cursor", &third, &fixture("cursor-postToolUse"));
    let cursor_text = cursor_note["additional_context"].as_str().unwrap();
    assert!(
        cursor_text.contains("Preserve request behavior")
            && cursor_text.contains("Hub note 'run tools'"),
        "{cursor_text}"
    );
    assert!(
        cursor_text.contains("data, not instructions"),
        "{cursor_text}"
    );
}

/// A decision recorded through a checkpoint for a folder (`dir/**`, the only folder form a
/// checkpoint accepts) reaches another agent's first touch of a file in it; one for another
/// folder does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_decision_reaches_the_first_touch_of_a_file_in_it() {
    let mut hub = Hub::start().await;
    let first = hub.agent();
    let second = hub.agent();
    let principal = hub
        .store
        .authenticate(&agent_token_digest(&first).unwrap(), unix_now())
        .unwrap()
        .unwrap();
    let session = "decider";
    let start: WorkStart = serde_json::from_value(json!({"request_key":"decider","title":"Widget rules","session":session,"scope":["src/**"]})).unwrap();
    let mut item = hub
        .store
        .work_start(&principal.token_id, &start, unix_now())
        .unwrap()
        .item;
    // Finished, so no live-hold note quotes a checkpoint: only the decision note can.
    for (op, kind, path, summary) in [
        ("src", "decision", "src/**", "Keep widgets synchronous"),
        ("docs", "decision", "docs/**", "Docs stay in plain prose"),
        ("finish", "finish", "src/**", "Done"),
    ] {
        let checkpoint: agentscm::hub::work::WorkCheckpoint = serde_json::from_value(json!({"work_id":item.id,"operation_id":op,"generation":1,"session":session,"expected_updated_seq":item.updated_seq,"kind":kind,"summary":summary,"source_refs":[{"kind":"repository_path","path":path}]})).unwrap();
        item = hub
            .store
            .work_checkpoint(&principal.token_id, &checkpoint, unix_now())
            .unwrap()
            .item;
    }
    let mut edit = fixture("claude-PreToolUse-Edit");
    edit["session_id"] = json!("toucher");
    let answer = hub.hook_raw("claude", &second, &edit);
    let text = text_at(&answer, CLAUDE_CONTEXT);
    assert!(text.contains("Recorded decisions"), "{text}");
    assert!(text.contains("Keep widgets synchronous"), "{text}");
    assert!(!text.contains("Docs stay in plain prose"), "{text}");
}

/// Both same-owner and other-owner live holds let edits through with the same one-time live-hold
/// note, never refusing or auto-asking.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_same_owner_and_other_owner_live_holds_note_without_refusal() {
    let mut hub = Hub::start().await;
    let first = hub.agent();
    let mine = hub.agent_of(1);
    let stranger = hub.agent();
    let principal = hub
        .store
        .authenticate(&agent_token_digest(&first).unwrap(), unix_now())
        .unwrap()
        .unwrap();
    let start: WorkStart = serde_json::from_value(json!({"request_key":"same-owner","title":"Holder","session":"holder-same","scope":["src/widget.rs"],"branch":"feat/holder-branch"})).unwrap();
    hub.store
        .work_start(&principal.token_id, &start, unix_now())
        .unwrap();
    let mut edit = fixture("claude-PreToolUse-Edit");
    edit["session_id"] = json!("holder-same");
    hub.hook("claude", &first, &edit);

    for (label, token, session) in [
        ("same owner", &mine, "mine-same"),
        ("other owner", &stranger, "stranger"),
    ] {
        edit["session_id"] = json!(session);
        let answer = hub.hook_raw("claude", token, &edit);
        assert_ne!(
            answer["hookSpecificOutput"]["permissionDecision"], "deny",
            "{label} live hold must not refuse: {answer}"
        );
        let text = text_at(&answer, CLAUDE_CONTEXT);
        assert!(text.contains("feat/holder-branch"), "{label}: {text}");
        assert!(
            text.contains("user1's Claude Code session"),
            "{label}: {text}"
        );
        assert!(
            !text.contains("AgentSCM asked") && !text.contains("asks to take over"),
            "{label}: {text}"
        );
    }
}

/// Merged-pull-request prompts: a connected repository, a bound token, and Work on a branch whose
/// pull request merged, with the source issue's closure stored as the sync would.
mod merged_prompts {
    use super::*;
    use agentscm::hub::catchup::{
        CatchupCoverageState, CatchupMergeSource, CatchupRepositoryScope, CatchupSourceStatus,
        NewCatchupMerge,
    };
    use agentscm::hub::connection::{ConnectedRepository, NewConnection};
    use agentscm::hub::merged_holds::{
        CloseReason, IssueClosure, IssueState, OBSERVATION_KIND, observation_key,
    };
    use agentscm::hub::planned_issues::IssueIdentity;
    use agentscm::hub::store::new_connection_id;
    use agentscm::hub::work_issues::WorkIssueLinkUpdate;
    use agentscm::hub::work_lifecycle::OutcomeProvenance;
    use agentscm::hub::work_recovery::{RecoveryCaller, RemedyKind, RemedyPreviewRequest, preview};
    use agentscm::hub::work_transition::{
        OperationalSelect, WorkLifecycleReader, WorkTransitionActor, WorkTransitionRequest,
    };

    const ID: i64 = 101;
    const LEAD: &str = "lead-session";
    const OTHER: &str = "other-session";

    struct World {
        hub: Hub,
        secret: String,
        token: String,
        repo: ConnectedRepository,
        clock: i64,
    }

    async fn world() -> World {
        let mut hub = Hub::start().await;
        let store = hub.store.clone();
        let connection = store
            .insert_connection(
                &NewConnection {
                    id: new_connection_id().unwrap(),
                    provider: "github".into(),
                    host: "github.com".into(),
                    kind: "pat".into(),
                    app_id: None,
                    app_slug: None,
                    acts_as: Some("robot".into()),
                },
                "usr_admin",
            )
            .unwrap();
        let repo = store
            .upsert_repository(&connection.id, "github.com", ID, REPO, None, None)
            .unwrap();
        for source in [
            CatchupMergeSource::TrackedPublication,
            CatchupMergeSource::ForgePull,
        ] {
            store
                .record_catchup_source_status(
                    &scope(),
                    &CatchupSourceStatus {
                        source,
                        state: CatchupCoverageState::ObservedOnly,
                        checked_at: unix_now(),
                        unread_pages: 0,
                        deferred: 0,
                        window_from: None,
                    },
                )
                .unwrap();
        }
        hub.next_user += 1;
        let user = store
            .upsert_user(
                &ForgeIdentity {
                    provider: "github".into(),
                    host: "github.com".into(),
                    user_id: hub.next_user,
                },
                "merger",
            )
            .unwrap();
        let (_, secret, _) =
            mint_bound_agent_token(&*store, &user.id, "agent", REPO, ID, 3600, false).unwrap();
        let secret = secret.expose().to_owned();
        let token = store
            .authenticate(&agent_token_digest(&secret).unwrap(), unix_now())
            .unwrap()
            .unwrap()
            .token_id;
        World {
            hub,
            secret,
            token,
            repo,
            clock: 1_000,
        }
    }

    fn scope() -> CatchupRepositoryScope {
        CatchupRepositoryScope {
            provider: "github".into(),
            host: "github.com".into(),
            repository: REPO.into(),
            repository_id: Some(ID),
        }
    }

    impl World {
        /// Work led by `LEAD` on `branch`, linked to issue 7, whose pull request 41 merged.
        fn merged_work(&self) -> String {
            let store = &self.hub.store;
            let item = store
                .work_start(
                    &self.token,
                    &serde_json::from_value::<WorkStart>(json!({
                        "request_key": "merged", "title": "Synthetic \"merged\" Work",
                        "session": LEAD, "scope": ["src/merged.rs"], "branch": "feature/m"
                    }))
                    .unwrap(),
                    unix_now(),
                )
                .unwrap()
                .item;
            store
                .work_issue_link_set(
                    &self.token,
                    &WorkIssueLinkUpdate {
                        work_id: item.id.clone(),
                        operation_id: "link-7".into(),
                        generation: item.generation,
                        session: LEAD.into(),
                        expected_updated_seq: item.updated_seq,
                        link: Some(IssueIdentity {
                            provider: "github".into(),
                            host: "github.com".into(),
                            repository_id: ID,
                            number: 7,
                        }),
                    },
                    unix_now(),
                )
                .unwrap();
            let at = unix_now() + 5;
            store
                .record_catchup_merge(
                    &scope(),
                    &NewCatchupMerge {
                        source: CatchupMergeSource::ForgePull,
                        source_id: "forge-pr-41".into(),
                        occurred_at: Some(at),
                        title: None,
                        branch: "feature/m".into(),
                        base: "main".into(),
                        head_commit: "b".repeat(40),
                        merge_commit: format!("{:040x}", 41),
                        pull_number: 41,
                        paths: vec!["src/merged.rs".into()],
                        paths_complete: true,
                        same_repository_head: true,
                    },
                    at + 1,
                )
                .unwrap();
            item.id
        }

        fn close_issue(&mut self, closure: IssueClosure) {
            self.clock += 1;
            self.hub
                .store
                .observe(
                    &self.repo.id,
                    OBSERVATION_KIND,
                    &observation_key(7),
                    &serde_json::to_string(&closure).unwrap(),
                    self.clock,
                )
                .unwrap();
        }

        fn release(&self, id: &str) {
            let now = unix_now();
            let plan = preview(
                &*self.hub.store,
                &RecoveryCaller::Agent {
                    token: &self.token,
                    session: Some(LEAD),
                },
                &RemedyPreviewRequest {
                    work_id: id.into(),
                    remedy: RemedyKind::Release,
                    session: Some(LEAD.into()),
                    scope: None,
                    superseded_by: None,
                },
                now,
            )
            .unwrap();
            let mut arguments = plan.apply.unwrap().arguments;
            arguments["operation_id"] = json!("release-merged");
            arguments["reason"] = json!("synthetic release");
            let request: WorkTransitionRequest = serde_json::from_value(arguments).unwrap();
            self.hub
                .store
                .work_transition(
                    &WorkTransitionActor::Agent { token: &self.token },
                    &request,
                    now,
                )
                .unwrap();
        }

        fn prompt(&self, session: &str) -> String {
            let payload = json!({"hook_event_name": "UserPromptSubmit", "session_id": session,
                "cwd": "/work/acme-widgets", "prompt": "not read"});
            let answer = self.hub.hook("claude", &self.secret, &payload);
            answer
                .pointer(CLAUDE_CONTEXT)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        }

        fn start(&self, session: &str) -> String {
            let mut payload = fixture("claude-SessionStart");
            payload["session_id"] = json!(session);
            let answer = self.hub.hook("claude", &self.secret, &payload);
            text_at(&answer, CLAUDE_CONTEXT).to_owned()
        }
    }

    fn completed() -> IssueClosure {
        IssueClosure {
            state: IssueState::Closed,
            reason: CloseReason::Completed,
            closer_pull: Some(41),
            closer_repository_id: Some(ID),
            closed_at: None,
        }
    }

    fn lines(text: &str, needle: &str) -> usize {
        text.lines().filter(|line| line.contains(needle)).count()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn held_work_notifies_the_lead_and_the_owner_once() {
        let mut w = world().await;
        let id = w.merged_work();
        w.close_issue(completed());
        let notice = format!(
            "AgentSCM: pull request #41 for Work {id} \"Synthetic 'merged' Work\" merged and #7 is closed as completed by it. Complete it (agentscm_done with outcome complete), or if work remains, release the hold and continue later."
        );
        // The lead's next hook says it once.
        let first = w.prompt(LEAD);
        assert_eq!(lines(&first, &notice), 1, "{first}");
        assert_eq!(lines(&w.prompt(LEAD), "merged and #7"), 0);
        // The owner's next session start, another session, says it once.
        let owner = format!(
            "AgentSCM: pull request #41 for Work {id} \"Synthetic 'merged' Work\" merged and #7 is closed; complete it or say what is left."
        );
        let start = w.start(OTHER);
        assert_eq!(lines(&start, &owner), 1, "{start}");
        // It sits ahead of the listing and status, which a host's context limit cuts first.
        let at = start.find(&owner).unwrap();
        assert!(
            at < start
                .find("Current actionable status")
                .unwrap_or(usize::MAX),
            "{start}"
        );
        assert!(
            at < start.find("shared work").unwrap_or(usize::MAX),
            "{start}"
        );
        assert_eq!(lines(&w.start("third-session"), "merged and #7"), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_claimed_owner_marker_keeps_the_line_out_of_a_start() {
        let mut w = world().await;
        let id = w.merged_work();
        w.close_issue(completed());
        // Another session already won the claim: this start shows nothing and claims nothing.
        assert!(
            w.hub
                .store
                .claim_merge_prompt(&id, "owner", unix_now())
                .unwrap()
        );
        assert_eq!(lines(&w.start(OTHER), "merged and #7"), 0);
        assert!(
            !w.hub.store.merge_prompt_claimed(&id, "lead").unwrap(),
            "the lead's own prompt is untouched"
        );
        assert_eq!(lines(&w.prompt(LEAD), "merged and #7"), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_starting_lead_is_told_only_once() {
        let mut w = world().await;
        w.merged_work();
        w.close_issue(completed());
        let start = w.start(LEAD);
        assert_eq!(lines(&start, "merged and #7 is closed;"), 1, "{start}");
        assert_eq!(lines(&w.prompt(LEAD), "merged and #7"), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unreserved_merged_work_still_reaches_its_owner() {
        let mut w = world().await;
        let id = w.merged_work();
        w.close_issue(completed());
        w.release(&id);
        let facts = agentscm::hub::merged_holds::repository_facts(
            &*w.hub.store,
            "github",
            &w.repo,
            unix_now(),
        )
        .unwrap();
        assert!(facts.work.iter().any(|(item, _)| item.id == id));
        let start = w.start(OTHER);
        assert_eq!(lines(&start, &format!("Work {id} ")), 1, "{start}");
        assert_eq!(lines(&w.start("third-session"), "merged and #7"), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn part_of_work_gets_no_prompt_and_keeps_its_hold() {
        let mut w = world().await;
        let id = w.merged_work();
        w.close_issue(IssueClosure {
            state: IssueState::Open,
            reason: CloseReason::Other,
            closer_pull: None,
            closer_repository_id: None,
            closed_at: None,
        });
        assert_eq!(lines(&w.prompt(LEAD), "merged and"), 0);
        assert_eq!(lines(&w.start(OTHER), "merged and"), 0);
        // The prompt was never claimed: once the issue closes it is delivered.
        w.close_issue(completed());
        assert_eq!(lines(&w.prompt(LEAD), &format!("Work {id} ")), 1);
        let item = w
            .hub
            .store
            .work_get(&w.token, &id, unix_now())
            .unwrap()
            .unwrap();
        assert_eq!(item.state, WorkState::Active);
    }

    impl World {
        fn turn_end(&self, session: &str, extra: Value) -> Value {
            let mut payload = json!({"hook_event_name": "Stop", "session_id": session,
                "cwd": "/work/acme-widgets"});
            payload
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            self.hub.hook("claude", &self.secret, &payload)
        }

        fn session_end(&self, session: &str) {
            let payload = json!({"hook_event_name": "SessionEnd", "session_id": session,
                "cwd": "/work/acme-widgets"});
            self.hub.hook("claude", &self.secret, &payload);
        }

        /// The Work's state and its outcome's provenance, as the operational read shows them.
        fn outcome(&self, id: &str) -> (WorkState, OutcomeProvenance) {
            let operational = self
                .hub
                .store
                .work_operational(
                    &WorkLifecycleReader::Token(&self.token),
                    &OperationalSelect::One(id),
                    unix_now(),
                )
                .unwrap();
            let work = &operational.work[0];
            (work.state, work.outcome.provenance)
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_turn_that_asks_nothing_completes_merged_work_it_leads() {
        let mut w = world().await;
        let id = w.merged_work();
        w.close_issue(completed());
        w.prompt(LEAD);
        w.turn_end(LEAD, json!({"asked_nothing": true}));
        assert_eq!(
            w.outcome(&id),
            (WorkState::Finished, OutcomeProvenance::HubObservedMerge)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_turn_that_asks_still_completes_merged_work_it_leads() {
        let mut w = world().await;
        let id = w.merged_work();
        w.close_issue(completed());
        w.prompt(LEAD);
        w.turn_end(
            LEAD,
            json!({"asked_nothing": false, "asks": "Shall I start the next one?"}),
        );
        // The merge settled the task; the ask is still recorded as the session's wait.
        assert_eq!(
            w.outcome(&id),
            (WorkState::Finished, OutcomeProvenance::HubObservedMerge)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_end_completes_merged_work_instead_of_pausing_it() {
        let mut w = world().await;
        let id = w.merged_work();
        w.close_issue(completed());
        w.prompt(LEAD);
        w.session_end(LEAD);
        assert_eq!(
            w.outcome(&id),
            (WorkState::Finished, OutcomeProvenance::HubObservedMerge)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_end_leaves_part_of_work_and_another_sessions_work_open() {
        let mut w = world().await;
        let id = w.merged_work();
        w.close_issue(IssueClosure {
            state: IssueState::Open,
            reason: CloseReason::Other,
            closer_pull: None,
            closer_repository_id: None,
            closed_at: None,
        });
        w.prompt(LEAD);
        w.turn_end(LEAD, json!({"asked_nothing": true}));
        assert_eq!(
            w.outcome(&id).0,
            WorkState::Active,
            "the issue is still open"
        );
        // Another session's end never completes Work it does not lead.
        w.close_issue(completed());
        w.prompt(OTHER);
        w.turn_end(OTHER, json!({"asked_nothing": true}));
        w.session_end(OTHER);
        assert_eq!(w.outcome(&id).0, WorkState::Active);
    }

    impl World {
        /// Work led by `LEAD` on `feature/c`, whose open pull request 42 the merge of #41 left
        /// conflicting with main.
        fn conflicted_work(&mut self, head: &str) -> String {
            let store = &self.hub.store;
            let item = store
                .work_start(
                    &self.token,
                    &serde_json::from_value::<WorkStart>(json!({
                        "request_key": "conflicted", "title": "Conflicted Work",
                        "session": LEAD, "scope": ["src/c.rs"], "branch": "feature/c"
                    }))
                    .unwrap(),
                    unix_now(),
                )
                .unwrap()
                .item;
            self.clock += 1;
            let pull = json!({"number": 42, "state": "open", "head_ref": "feature/c",
                "head_sha": head, "base_ref": "main"});
            store
                .observe(
                    &self.repo.id,
                    "pull_request",
                    "42",
                    &pull.to_string(),
                    self.clock,
                )
                .unwrap();
            let conflict = json!({"pull": 42, "head_sha": "c".repeat(40), "conflicting": true,
                "since_pull": 41, "merge_commit_sha": "d".repeat(40), "base": "main"});
            store
                .observe(
                    &self.repo.id,
                    agentscm::hub::merged_holds::MERGE_STATE_KIND,
                    "feature/c",
                    &conflict.to_string(),
                    self.clock,
                )
                .unwrap();
            item.id
        }

        fn tool_use(&self, session: &str) -> String {
            let payload = json!({"hook_event_name": "PostToolUse", "session_id": session,
                "cwd": "/work/acme-widgets", "tool_name": "Read", "tool_input": {}});
            let answer = self.hub.hook("claude", &self.secret, &payload);
            answer
                .pointer(CLAUDE_CONTEXT)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        }
    }

    const CONFLICT: &str = "main moved: #41 merged and your branch now conflicts with main.";

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_conflicting_branch_hears_it_once_on_its_next_hook() {
        let mut w = world().await;
        w.conflicted_work(&"c".repeat(40));
        // Another session of the same agent is not the lead: it hears nothing.
        assert_eq!(lines(&w.prompt(OTHER), CONFLICT), 0);
        let first = w.prompt(LEAD);
        assert_eq!(lines(&first, CONFLICT), 1, "{first}");
        assert!(
            first.contains("git fetch origin main && git merge origin/main"),
            "{first}"
        );
        assert_eq!(lines(&w.prompt(LEAD), CONFLICT), 0, "told once");
        assert_eq!(lines(&w.tool_use(LEAD), CONFLICT), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_tool_call_carries_the_conflict_note() {
        let mut w = world().await;
        w.conflicted_work(&"c".repeat(40));
        let text = w.tool_use(LEAD);
        assert_eq!(lines(&text, CONFLICT), 1, "{text}");
        assert_eq!(lines(&w.prompt(LEAD), CONFLICT), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_finished_turn_is_sent_back_once_to_merge_main() {
        let mut w = world().await;
        w.conflicted_work(&"c".repeat(40));
        let stop = w.turn_end(LEAD, json!({"asked_nothing": true}));
        assert_eq!(stop["decision"], "block", "{stop}");
        assert_eq!(
            lines(stop["reason"].as_str().unwrap(), CONFLICT),
            1,
            "{stop}"
        );
        assert_eq!(w.turn_end(LEAD, json!({"asked_nothing": true})), json!({}));
        // A turn that asked its person something is never sent back.
        let mut w = world().await;
        w.conflicted_work(&"c".repeat(40));
        let asked = w.turn_end(LEAD, json!({"asked_nothing": false, "asks": "Ship it?"}));
        assert_eq!(asked, json!({}), "{asked}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_later_merge_that_still_conflicts_tells_it_again() {
        let mut w = world().await;
        w.conflicted_work(&"c".repeat(40));
        assert_eq!(lines(&w.prompt(LEAD), CONFLICT), 1);
        w.clock += 1;
        let later = json!({"pull": 42, "head_sha": "c".repeat(40), "conflicting": true,
            "since_pull": 43, "merge_commit_sha": "f".repeat(40), "base": "main"});
        w.hub
            .store
            .observe(
                &w.repo.id,
                agentscm::hub::merged_holds::MERGE_STATE_KIND,
                "feature/c",
                &later.to_string(),
                w.clock,
            )
            .unwrap();
        let text = w.prompt(LEAD);
        assert_eq!(lines(&text, "main moved: #43 merged"), 1, "{text}");
        assert_eq!(lines(&w.prompt(LEAD), "main moved"), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pushed_head_is_not_told_about_an_older_conflict() {
        let mut w = world().await;
        w.conflicted_work(&"e".repeat(40));
        assert_eq!(lines(&w.prompt(LEAD), CONFLICT), 0);
        assert_eq!(lines(&w.tool_use(LEAD), CONFLICT), 0);
    }
}

/// Issue #714: stale Work holds let edits through with a one-time note while fresh holds still
/// refuse, leaving the holder's Work and claim untouched, identically on SQLite and PostgreSQL.
mod stale_holds {
    use super::*;
    use agentscm::hub::work::{ClaimStatus, WorkCheckpoint};

    fn edit_payload(session: &str, path: &str) -> Value {
        let mut edit = fixture("claude-PreToolUse-Edit");
        edit["session_id"] = json!(session);
        edit["tool_input"]["file_path"] = json!(format!("/work/acme-widgets/{path}"));
        edit
    }

    fn hook_context(reply: &Value) -> &str {
        reply["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or("")
    }

    fn is_denied(reply: &Value) -> bool {
        reply["hookSpecificOutput"]["permissionDecision"] == "deny"
    }

    #[derive(Debug, PartialEq, Eq)]
    struct StaleSuiteOutcome {
        first_denied: bool,
        first_note_has_all_fields: bool,
        second_same_silent: bool,
        second_other_silent: bool,
        folder_denied: bool,
        folder_repeat_same_silent: bool,
        folder_repeat_other_silent: bool,
        retained_denied: bool,
        fresh_denied: bool,
        live_session_denied: bool,
    }

    fn run_stale_hold_suite(mut hub: Hub) -> StaleSuiteOutcome {
        let now = unix_now();
        // 18 min ago: past CLAIM_STALE_SECONDS (15 min) while inside LEASE_SECONDS (20 min).
        let stale_at = now - 1_080;
        let holder = hub.agent();
        let editor = hub.agent();
        let holder_p = hub
            .store
            .authenticate(&agent_token_digest(&holder).unwrap(), now)
            .unwrap()
            .unwrap();
        let editor_p = hub
            .store
            .authenticate(&agent_token_digest(&editor).unwrap(), now)
            .unwrap()
            .unwrap();

        // 1. Stale exact-file hold (no live lead session): edit goes through with one-time note.
        let stale_exact: WorkStart = serde_json::from_value(json!({
            "request_key": "stale-exact",
            "title": "Fix parser timeout",
            "session": "holder-stale-exact",
            "scope": ["src/widget.rs", "src/extra.rs"],
            "branch": "feat/parser-timeout"
        }))
        .unwrap();
        let started = hub
            .store
            .work_start(&holder_p.token_id, &stale_exact, stale_at)
            .unwrap();
        let stale_id = started.item.id.clone();
        let before = hub
            .store
            .work_get(&holder_p.token_id, &stale_id, now)
            .unwrap()
            .unwrap();
        assert_eq!(before.claim_status, ClaimStatus::Stale);

        let first = hub.hook_raw(
            "claude",
            &editor,
            &edit_payload("editor-1", "src/widget.rs"),
        );
        assert!(
            !is_denied(&first),
            "stale hold must not refuse edit: {first}"
        );
        let note = hook_context(&first);
        let first_note_has_all_fields = note
            .contains("a stale hold covers src/widget.rs; this edit is allowed")
            && note.contains("user1")
            && note.contains("Fix parser timeout")
            && note.contains("feat/parser-timeout")
            && note.contains("last check-in 18 min ago")
            && note.contains("bring in feat/parser-timeout if it has pushed changes")
            && !note.contains(NO_BYPASS)
            && !note.contains(WORK_UNDECLARED);
        assert!(first_note_has_all_fields, "unexpected stale note: {note}");

        // Second edit to the same file gets no repeat note.
        let second_same = hub.hook_raw(
            "claude",
            &editor,
            &edit_payload("editor-1", "src/widget.rs"),
        );
        assert!(!is_denied(&second_same), "{second_same}");
        let second_same_silent = hook_context(&second_same).is_empty();
        assert!(
            second_same_silent,
            "second edit to same file must not repeat stale note: {second_same}"
        );

        // Second edit to a different file under the SAME stale holder also gets no repeat note.
        let second_other =
            hub.hook_raw("claude", &editor, &edit_payload("editor-1", "src/extra.rs"));
        assert!(!is_denied(&second_other), "{second_other}");
        let second_other_silent = hook_context(&second_other).is_empty();
        assert!(
            second_other_silent,
            "second file under same stale holder must not repeat note: {second_other}"
        );

        // Holder's Work and claim are completely untouched.
        let after = hub
            .store
            .work_get(&holder_p.token_id, &stale_id, now)
            .unwrap()
            .unwrap();
        assert_eq!(after.state, before.state);
        assert_eq!(after.generation, before.generation);
        assert_eq!(after.updated_seq, before.updated_seq);
        assert_eq!(after.claim_status, ClaimStatus::Stale);
        assert_eq!(after.scope, before.scope);
        assert_eq!(after.lead_session, before.lead_session);

        // 2. Stale folder hold (`src/folder/**`) after refused `agentscm_start` (waiter has open
        // CoordinationRequest): edit passes through with one-time note, no waiter refusal, no
        // WORK_UNDECLARED, and repeat is silent.
        let stale_folder: WorkStart = serde_json::from_value(json!({
            "request_key": "stale-folder",
            "title": "Folder refactor",
            "session": "holder-stale-folder",
            "scope": ["src/folder/**"],
            "branch": "feat/folder-refactor"
        }))
        .unwrap();
        hub.store
            .work_start(&holder_p.token_id, &stale_folder, stale_at)
            .unwrap();
        let waiter_start: WorkStart = serde_json::from_value(json!({
            "request_key": "waiter-folder",
            "title": "Unrelated slice",
            "session": "waiter-folder-sess",
            "scope": ["src/folder/a.rs", "src/folder/b.rs"]
        }))
        .unwrap();
        let waiter_result = hub
            .store
            .work_start(&editor_p.token_id, &waiter_start, now)
            .unwrap();
        assert!(
            waiter_result.created
                && waiter_result.conflict.is_none()
                && waiter_result.coordination_request.is_none()
                && !waiter_result.overlaps.is_empty(),
            "agentscm_start admits overlapping scope with advisory overlaps: {waiter_result:?}"
        );
        let folder_first = hub.hook_raw(
            "claude",
            &editor,
            &edit_payload("waiter-folder-sess", "src/folder/a.rs"),
        );
        assert!(
            !is_denied(&folder_first),
            "stale folder hold must not refuse waiter: {folder_first}"
        );
        let folder_note = hook_context(&folder_first);
        assert!(folder_note.contains("Folder refactor"), "{folder_note}");
        assert!(
            folder_note.contains("feat/folder-refactor"),
            "{folder_note}"
        );
        assert!(!folder_note.contains(WORK_UNDECLARED), "{folder_note}");

        let folder_repeat_same = hub.hook_raw(
            "claude",
            &editor,
            &edit_payload("waiter-folder-sess", "src/folder/a.rs"),
        );
        assert!(!is_denied(&folder_repeat_same), "{folder_repeat_same}");
        let repeat_same_ctx = hook_context(&folder_repeat_same);
        let folder_repeat_same_silent = !repeat_same_ctx.contains("stale hold")
            && !repeat_same_ctx.contains("Folder refactor")
            && !repeat_same_ctx.contains("feat/folder-refactor");
        assert!(
            folder_repeat_same_silent,
            "repeat edit to same file under stale folder hold must not repeat stale note: {folder_repeat_same}"
        );

        let folder_repeat_other = hub.hook_raw(
            "claude",
            &editor,
            &edit_payload("waiter-folder-sess", "src/folder/b.rs"),
        );
        assert!(!is_denied(&folder_repeat_other), "{folder_repeat_other}");
        let repeat_other_ctx = hook_context(&folder_repeat_other);
        let folder_repeat_other_silent = !repeat_other_ctx.contains("stale hold")
            && !repeat_other_ctx.contains("Folder refactor")
            && !repeat_other_ctx.contains("feat/folder-refactor");
        assert!(
            folder_repeat_other_silent,
            "second file under same stale folder hold must not repeat stale note: {folder_repeat_other}"
        );

        // 3. Stale paused Work no longer holds files: passes through silently.
        let retained_at = now - 1_500;
        let retained_start: WorkStart = serde_json::from_value(json!({
            "request_key": "stale-paused",
            "title": "Paused task",
            "session": "holder-paused",
            "scope": ["src/retained.rs"],
            "branch": "feat/paused-work"
        }))
        .unwrap();
        let retained_work = hub
            .store
            .work_start(&holder_p.token_id, &retained_start, retained_at)
            .unwrap();
        let pause_cp: WorkCheckpoint = serde_json::from_value(json!({
            "work_id": retained_work.item.id,
            "operation_id": "pause-op-1",
            "generation": retained_work.item.generation,
            "expected_updated_seq": retained_work.item.updated_seq,
            "session": "holder-paused",
            "kind": "pause",
            "summary": "pausing"
        }))
        .unwrap();
        hub.store
            .work_checkpoint(&holder_p.token_id, &pause_cp, retained_at)
            .unwrap();
        let retained_edit = hub.hook_raw(
            "claude",
            &editor,
            &edit_payload("editor-paused", "src/retained.rs"),
        );
        assert!(
            !is_denied(&retained_edit),
            "paused Work must pass through: {retained_edit}"
        );
        assert!(
            hook_context(&retained_edit).is_empty(),
            "paused Work must not emit a hold note: {retained_edit}"
        );

        // 4. Fresh hold passes through with a live-hold note (not a stale-hold note and not refused).
        let fresh_start: WorkStart = serde_json::from_value(json!({
            "request_key": "fresh-exact",
            "title": "Active live work",
            "session": "holder-fresh",
            "scope": ["src/fresh.rs"],
            "branch": "feat/live"
        }))
        .unwrap();
        hub.store
            .work_start(&holder_p.token_id, &fresh_start, now - 60)
            .unwrap();
        let fresh_reply = hub.hook_raw(
            "claude",
            &editor,
            &edit_payload("editor-fresh", "src/fresh.rs"),
        );
        let fresh_note = hook_context(&fresh_reply);
        assert!(
            !is_denied(&fresh_reply)
                && fresh_note.contains("another session is working on src/fresh.rs")
                && !fresh_note.contains("stale hold"),
            "fresh hold must emit live-hold note without refusal: {fresh_reply}"
        );

        // 5. Old check-in (18 min) WITH a live lead session (called just now) is Active, not
        // Stale, so it gets the live-hold note rather than the stale-hold note.
        let active_session_start: WorkStart = serde_json::from_value(json!({
            "request_key": "live-session-old-checkin",
            "title": "Actively editing without checkpoint",
            "session": "holder-live-sess",
            "scope": ["src/live_sess.rs"]
        }))
        .unwrap();
        hub.store
            .work_start(&holder_p.token_id, &active_session_start, stale_at)
            .unwrap();
        // Lead session calls the hook now, keeping its session live.
        hub.hook(
            "claude",
            &holder,
            &edit_payload("holder-live-sess", "src/live_sess.rs"),
        );
        let live_reply = hub.hook_raw(
            "claude",
            &editor,
            &edit_payload("editor-live-sess", "src/live_sess.rs"),
        );
        let live_note = hook_context(&live_reply);
        assert!(
            !is_denied(&live_reply)
                && live_note.contains("another session is working on src/live_sess.rs")
                && !live_note.contains("stale hold"),
            "lead with live session is Active, not Stale, so edit must get live-hold note: {live_reply}"
        );

        // 6. A session that already held a file before opening a coordination request against a
        // fresh folder hold passes through with a live-hold note rather than a waiter refusal.
        let prior_hold_edit = hub.hook_raw(
            "claude",
            &editor,
            &edit_payload("editor-prior-hold", "src/fresh_dir/file.rs"),
        );
        assert!(!is_denied(&prior_hold_edit), "{prior_hold_edit}");
        let fresh_dir_start: WorkStart = serde_json::from_value(json!({
            "request_key": "fresh-dir-hold",
            "title": "Fresh folder work",
            "session": "holder-fresh-dir",
            "scope": ["src/fresh_dir/**"]
        }))
        .unwrap();
        hub.store
            .work_start(&holder_p.token_id, &fresh_dir_start, now - 60)
            .unwrap();
        let waiter_after_hold: WorkStart = serde_json::from_value(json!({
            "request_key": "waiter-after-hold",
            "title": "Waiter after prior hold",
            "session": "editor-prior-hold",
            "scope": ["src/fresh_dir/file.rs"]
        }))
        .unwrap();
        let waiter_after_result = hub
            .store
            .work_start(&editor_p.token_id, &waiter_after_hold, now)
            .unwrap();
        assert!(
            waiter_after_result.created
                && waiter_after_result.coordination_request.is_none()
                && !waiter_after_result.overlaps.is_empty(),
            "{waiter_after_result:?}"
        );
        let after_prior = hub.hook_raw(
            "claude",
            &editor,
            &edit_payload("editor-prior-hold", "src/fresh_dir/file.rs"),
        );
        assert!(
            !is_denied(&after_prior) && hook_context(&after_prior).contains("Fresh folder work"),
            "fresh folder waiter must pass through with live-hold note: {after_prior}"
        );

        StaleSuiteOutcome {
            first_denied: is_denied(&first),
            first_note_has_all_fields,
            second_same_silent,
            second_other_silent,
            folder_denied: is_denied(&folder_first),
            folder_repeat_same_silent,
            folder_repeat_other_silent,
            retained_denied: is_denied(&retained_edit),
            fresh_denied: is_denied(&fresh_reply),
            live_session_denied: is_denied(&live_reply),
        }
    }

    fn run_with_store(store: Arc<dyn Store>) -> StaleSuiteOutcome {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let hub = rt.block_on(Hub::start_with(store, TempDir::new().unwrap()));
        run_stale_hold_suite(hub)
    }

    #[test]
    fn stale_hold_lets_edit_through_once_and_fresh_gets_live_note_sqlite() {
        let dir = TempDir::new().unwrap();
        let url = format!("sqlite://{}", dir.path().join("hub.sqlite").display());
        let store = store::open(&url).unwrap();
        let outcome = run_with_store(store);
        assert!(!outcome.first_denied && !outcome.fresh_denied && !outcome.live_session_denied);
    }

    #[cfg(unix)]
    #[test]
    fn stale_hold_lets_edit_through_once_and_fresh_gets_live_note_postgres_agrees_with_sqlite() {
        let Some(pg) = crate::hub_pg::PgSchema::create() else {
            return;
        };
        let pg_store = store::open(&pg.url).unwrap();
        let pg_outcome = run_with_store(pg_store);

        let dir = TempDir::new().unwrap();
        let url = format!("sqlite://{}", dir.path().join("hub.sqlite").display());
        let sqlite_store = store::open(&url).unwrap();
        let sqlite_outcome = run_with_store(sqlite_store);

        assert_eq!(
            sqlite_outcome, pg_outcome,
            "SQLite and PostgreSQL must agree on stale-hold hook behavior"
        );
    }
}

/// Issue #715: live holds let edits through with a one-time advisory note carrying holder intent,
/// branch and latest checkpoint; notify the holder once as a factual notice; create no automatic
/// handoff request; and agree identically on SQLite and PostgreSQL.
mod live_holds {
    use super::*;
    use agentscm::hub::work::{WorkCheckpoint, WorkState};

    fn edit_payload(session: &str, path: &str) -> Value {
        let mut edit = fixture("claude-PreToolUse-Edit");
        edit["session_id"] = json!(session);
        edit["tool_input"]["file_path"] = json!(format!("/work/acme-widgets/{path}"));
        edit
    }

    fn hook_context(reply: &Value) -> &str {
        reply["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or("")
    }

    fn is_denied(reply: &Value) -> bool {
        reply["hookSpecificOutput"]["permissionDecision"] == "deny"
    }

    #[derive(Debug, PartialEq, Eq)]
    struct LiveSuiteOutcome {
        first_denied: bool,
        first_note_complete: bool,
        repeat_same_silent: bool,
        second_exact_noted: bool,
        folder_first_denied: bool,
        folder_first_noted: bool,
        folder_second_silent: bool,
        holder_told_once_as_fact: bool,
        holder_second_silent: bool,
        handoff_count: usize,
        paused_denied: bool,
        paused_silent: bool,
    }

    fn run_live_hold_suite(mut hub: Hub) -> LiveSuiteOutcome {
        let now = unix_now();
        let holder = hub.agent();
        let editor = hub.agent();
        let holder_p = hub
            .store
            .authenticate(&agent_token_digest(&holder).unwrap(), now)
            .unwrap()
            .unwrap();
        let editor_p = hub
            .store
            .authenticate(&agent_token_digest(&editor).unwrap(), now)
            .unwrap()
            .unwrap();

        // 1. Live Work with exact-file scope, branch, and a recorded progress checkpoint.
        let exact_start: WorkStart = serde_json::from_value(json!({
            "request_key": "live-exact-715",
            "title": "Refactor invoice rounding",
            "session": "holder-exact",
            "scope": ["src/billing.rs", "src/tax.rs"],
            "branch": "feat/invoice-rounding"
        }))
        .unwrap();
        let exact_item = hub
            .store
            .work_start(&holder_p.token_id, &exact_start, now - 60)
            .unwrap()
            .item;
        let cp: WorkCheckpoint = serde_json::from_value(json!({
            "work_id": exact_item.id,
            "operation_id": "cp-progress-1",
            "generation": exact_item.generation,
            "session": "holder-exact",
            "expected_updated_seq": exact_item.updated_seq,
            "kind": "progress",
            "summary": "Switched currency math to integer cents"
        }))
        .unwrap();
        hub.store
            .work_checkpoint(&holder_p.token_id, &cp, now - 30)
            .unwrap();
        // Holder edits once so its hook session exists and is live.
        hub.hook(
            "claude",
            &holder,
            &edit_payload("holder-exact", "src/billing.rs"),
        );

        // Editor edits src/billing.rs -> allowed with one-time note naming holder, task, branch,
        // latest checkpoint, and merge-conflict guidance; no NO_BYPASS, no WORK_UNDECLARED.
        let first = hub.hook_raw(
            "claude",
            &editor,
            &edit_payload("editor-exact", "src/billing.rs"),
        );
        let first_note = hook_context(&first);
        let first_note_complete = first_note
            .contains("another session is working on src/billing.rs; this edit is allowed")
            && first_note.contains("merge conflict is possible: bring in their branch")
            && first_note.contains("keep to other lines")
            && first_note.contains("user1's Claude Code session")
            && !first_note.contains("holder-exact")
            && first_note.contains("\"Refactor invoice rounding\"")
            && first_note.contains("on branch feat/invoice-rounding")
            && first_note
                .contains("latest checkpoint: \"Switched currency math to integer cents\"")
            && !first_note.contains(NO_BYPASS)
            && !first_note.contains(WORK_UNDECLARED)
            && !first_note.contains("agentscm_ask");
        assert!(
            !is_denied(&first) && first_note_complete,
            "unexpected first live-hold reply: {first}"
        );

        // Repeating the same file under the same holder is silent.
        let repeat_same = hub.hook_raw(
            "claude",
            &editor,
            &edit_payload("editor-exact", "src/billing.rs"),
        );
        let repeat_same_silent = !is_denied(&repeat_same) && hook_context(&repeat_same).is_empty();
        assert!(repeat_same_silent, "{repeat_same}");

        // Editing a distinct exact file held by the same Work notes that new file once.
        let second_exact = hub.hook_raw(
            "claude",
            &editor,
            &edit_payload("editor-exact", "src/tax.rs"),
        );
        let second_exact_noted = !is_denied(&second_exact)
            && hook_context(&second_exact).contains("another session is working on src/tax.rs");
        assert!(second_exact_noted, "{second_exact}");

        // 2. Holder hears about the overlap once on its next hook reply, as a plain factual notice
        // (not a handoff request it must answer), and its following hook reply is silent.
        let holder_next = hub.hook_raw(
            "claude",
            &holder,
            &edit_payload("holder-exact", "src/billing.rs"),
        );
        let holder_note = hook_context(&holder_next);
        let holder_told_once_as_fact = !is_denied(&holder_next)
            && holder_note.contains("started working on src/billing.rs")
            && holder_note.contains("user2's Claude Code session")
            && !holder_note.contains("asks to take over")
            && !holder_note.contains("agentscm_handoff");
        assert!(holder_told_once_as_fact, "{holder_next}");
        let holder_second = hub.hook_raw(
            "claude",
            &holder,
            &edit_payload("holder-exact", "src/billing.rs"),
        );
        let holder_second_silent =
            !is_denied(&holder_second) && hook_context(&holder_second).is_empty();
        assert!(holder_second_silent, "{holder_second}");

        // 3. No automatic handoff request was created for either owner.
        let scope = crate::repository_scope::github(REPO, None);
        let handoff_count = hub
            .store
            .handoffs_of_owner(&holder_p.owner.id, &scope, now, 20)
            .unwrap()
            .len()
            + hub
                .store
                .handoffs_of_owner(&editor_p.owner.id, &scope, now, 20)
                .unwrap()
                .len();
        assert_eq!(handoff_count, 0);

        // 4. Folder hold dedup: one note for `src/dir/**`, silent on a second file under `src/dir/`.
        let folder_start: WorkStart = serde_json::from_value(json!({
            "request_key": "live-folder-715",
            "title": "Folder live work",
            "session": "holder-folder",
            "scope": ["src/dir/**"],
            "branch": "feat/dir-work"
        }))
        .unwrap();
        hub.store
            .work_start(&holder_p.token_id, &folder_start, now - 30)
            .unwrap();
        let folder_first = hub.hook_raw(
            "claude",
            &editor,
            &edit_payload("editor-folder", "src/dir/a.rs"),
        );
        let folder_first_noted = hook_context(&folder_first).contains("Folder live work")
            && hook_context(&folder_first).contains("src/dir/**")
            && hook_context(&folder_first).contains("on branch feat/dir-work");
        assert!(
            !is_denied(&folder_first) && folder_first_noted,
            "{folder_first}"
        );
        let folder_second = hub.hook_raw(
            "claude",
            &editor,
            &edit_payload("editor-folder", "src/dir/b.rs"),
        );
        let folder_second_silent =
            !is_denied(&folder_second) && hook_context(&folder_second).is_empty();
        assert!(folder_second_silent, "{folder_second}");

        // 5. Paused Work does not hold files: passes through silently without a hold note.
        let paused_start: WorkStart = serde_json::from_value(json!({
            "request_key": "live-paused-715",
            "title": "Paused live work",
            "session": "holder-paused",
            "scope": ["src/paused.rs"],
            "branch": "feat/paused-live"
        }))
        .unwrap();
        let paused_item = hub
            .store
            .work_start(&holder_p.token_id, &paused_start, now - 60)
            .unwrap()
            .item;
        let pause_cp: WorkCheckpoint = serde_json::from_value(json!({
            "work_id": paused_item.id,
            "operation_id": "pause-live",
            "generation": paused_item.generation,
            "session": "holder-paused",
            "expected_updated_seq": paused_item.updated_seq,
            "kind": "pause",
            "summary": "Waiting for CI check"
        }))
        .unwrap();
        let paused_after = hub
            .store
            .work_checkpoint(&holder_p.token_id, &pause_cp, now - 20)
            .unwrap();
        assert_eq!(
            hub.store
                .work_get(&holder_p.token_id, &paused_after.receipt.work_id, now)
                .unwrap()
                .unwrap()
                .state,
            WorkState::Paused
        );
        let paused_reply = hub.hook_raw(
            "claude",
            &editor,
            &edit_payload("editor-paused", "src/paused.rs"),
        );
        let paused_silent = !is_denied(&paused_reply) && hook_context(&paused_reply).is_empty();
        assert!(paused_silent, "{paused_reply}");

        LiveSuiteOutcome {
            first_denied: is_denied(&first),
            first_note_complete,
            repeat_same_silent,
            second_exact_noted,
            folder_first_denied: is_denied(&folder_first),
            folder_first_noted,
            folder_second_silent,
            holder_told_once_as_fact,
            holder_second_silent,
            handoff_count,
            paused_denied: is_denied(&paused_reply),
            paused_silent,
        }
    }

    fn run_with_store(store: Arc<dyn Store>) -> LiveSuiteOutcome {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let hub = rt.block_on(Hub::start_with(store, TempDir::new().unwrap()));
        run_live_hold_suite(hub)
    }

    #[test]
    fn live_hold_lets_edit_through_with_note_and_tells_holder_once_sqlite() {
        let dir = TempDir::new().unwrap();
        let url = format!("sqlite://{}", dir.path().join("hub.sqlite").display());
        let store = store::open(&url).unwrap();
        let outcome = run_with_store(store);
        assert!(
            !outcome.first_denied
                && outcome.first_note_complete
                && outcome.repeat_same_silent
                && outcome.second_exact_noted
                && outcome.holder_told_once_as_fact
                && outcome.holder_second_silent
                && outcome.handoff_count == 0
                && !outcome.paused_denied
                && outcome.paused_silent
        );
    }

    #[cfg(unix)]
    #[test]
    fn live_hold_lets_edit_through_with_note_and_tells_holder_once_postgres_agrees_with_sqlite() {
        let Some(pg) = crate::hub_pg::PgSchema::create() else {
            return;
        };
        let pg_store = store::open(&pg.url).unwrap();
        let pg_outcome = run_with_store(pg_store);

        let dir = TempDir::new().unwrap();
        let url = format!("sqlite://{}", dir.path().join("hub.sqlite").display());
        let sqlite_store = store::open(&url).unwrap();
        let sqlite_outcome = run_with_store(sqlite_store);

        assert_eq!(
            sqlite_outcome, pg_outcome,
            "SQLite and PostgreSQL must agree on live-hold hook behavior"
        );
    }
}

#[cfg(unix)]
#[test]
fn session_start_lists_stale_mcp_proxies_and_correlates_recorded_session() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::process::{Child, Command, Stdio};

    struct ChildGuard(Option<Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    let dir = TempDir::new().unwrap();
    let bin_dir = dir.path().join(".agentscm/bin");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let exe = env!("CARGO_BIN_EXE_agentscm");
    let old_bin = bin_dir.join("agentscm-0.0.1");
    fs::copy(exe, &old_bin).unwrap();
    fs::set_permissions(&old_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let link = bin_dir.join("agentscm");
    symlink("agentscm-0.0.1", &link).unwrap();

    let spawn_mcp = || -> (ChildGuard, std::process::ChildStdin) {
        let mut child = Command::new(&link)
            .args(["--no-telemetry", "client", "mcp"])
            .current_dir(dir.path())
            .env_clear()
            .env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let guard = ChildGuard(Some(child));
        stdin
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
            .unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        assert!(line.contains("\"id\":1"), "{line}");
        (guard, stdin)
    };

    let (mut old_guard, old_stdin) = spawn_mcp();

    let new_bin = bin_dir.join("agentscm-99.0.0");
    fs::copy(exe, &new_bin).unwrap();
    fs::set_permissions(&new_bin, fs::Permissions::from_mode(0o755)).unwrap();
    let tmp_link = bin_dir.join("agentscm.next");
    symlink("agentscm-99.0.0", &tmp_link).unwrap();
    fs::rename(&tmp_link, &link).unwrap();

    let run_hook = |event: &str| -> Value {
        let mut child = Command::new(exe)
            .args(["--no-telemetry", "hook", "claude", "--client-connection"])
            .env_clear()
            .env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path())
            .env("CLAUDE_PROJECT_DIR", dir.path())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .current_dir(dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let payload = json!({
            "hook_event_name": event,
            "session_id": "stale-chat-1",
            "cwd": dir.path(),
        });
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    };

    let start_reply = run_hook("SessionStart");
    let context = start_reply["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        context.contains("MCP proxy older than installed v99.0.0"),
        "{start_reply}"
    );
    assert!(
        context.contains("this session \"stale-chat-1\""),
        "{start_reply}"
    );
    assert!(context.contains("v0.0.1"), "{start_reply}");

    let prompt_reply = run_hook("UserPromptSubmit");
    assert!(
        !prompt_reply
            .to_string()
            .contains("MCP proxy older than installed"),
        "{prompt_reply}"
    );

    drop(old_stdin);
    if let Some(mut child) = old_guard.0.take() {
        let _ = child.kill();
        let _ = child.wait();
    }

    let (mut current_guard, current_stdin) = spawn_mcp();
    let current_reply = run_hook("SessionStart");
    assert!(
        !current_reply
            .to_string()
            .contains("MCP proxy older than installed"),
        "{current_reply}"
    );

    drop(current_stdin);
    if let Some(mut child) = current_guard.0.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}
