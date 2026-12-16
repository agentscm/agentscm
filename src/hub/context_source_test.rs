use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::super::hook::HOOK_MODE_HEADER;
use super::super::store::{self, ForgeIdentity, Principal, Store, User, mint_bound_agent_token};
use super::super::work_lifecycle::WORK_UNDECLARED;
use super::super::{HubState, router};
use super::*;
use crate::backend::LocalBackend;

const SECRET: &str = "synthetic-context-source-secret-0123456789";

fn write_private(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn load_for(url: &str) -> (TempDir, ContextSource) {
    let dir = tempfile::tempdir().unwrap();
    let secret_file = dir.path().join("secret");
    write_private(&secret_file, SECRET);
    let source_file = dir.path().join("source.json");
    write_private(
        &source_file,
        &json!({"url": url, "secret_file": secret_file}).to_string(),
    );
    let path = source_file.display().to_string();
    let lookup = |name: &str| (name == FILE_ENV).then(|| path.clone());
    (dir, load(&lookup).unwrap().unwrap())
}

fn principal(repository: &str) -> Principal {
    Principal {
        token_id: format!("tok_{repository}"),
        name: "agent".into(),
        repository: repository.into(),
        repository_id: Some(101),
        expires_at: 0,
        read_only: false,
        owner: User {
            id: "usr_synthetic".into(),
            identity: ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id: 1,
            },
            login: "ana".into(),
            name: None,
            disabled: false,
        },
    }
}

#[derive(Clone, Default)]
struct MockSource {
    calls: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<Value>>>,
    responses: Arc<Mutex<HashMap<String, Vec<String>>>>,
    default_lines: Arc<Mutex<Vec<String>>>,
}

impl MockSource {
    fn set_default(&self, lines: &[&str]) {
        *self.default_lines.lock().unwrap() = lines.iter().map(|s| (*s).to_owned()).collect();
    }

    fn set_moment(&self, moment: &str, lines: &[&str]) {
        self.responses.lock().unwrap().insert(
            moment.to_owned(),
            lines.iter().map(|s| (*s).to_owned()).collect(),
        );
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn last_moment(&self) -> Option<String> {
        self.requests
            .lock()
            .unwrap()
            .last()
            .and_then(|v| v["moment"].as_str())
            .map(str::to_owned)
    }

    async fn spawn() -> (String, Self) {
        let state = Self::default();
        let captured = state.clone();
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri, body: Bytes| {
            let captured = captured.clone();
            async move {
                if uri.path() != "/context" {
                    return StatusCode::NOT_FOUND.into_response();
                }
                captured.calls.fetch_add(1, Ordering::SeqCst);
                let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let moment = parsed["moment"].as_str().unwrap_or_default().to_owned();
                captured.requests.lock().unwrap().push(parsed);
                let lines = captured
                    .responses
                    .lock()
                    .unwrap()
                    .get(&moment)
                    .cloned()
                    .unwrap_or_else(|| captured.default_lines.lock().unwrap().clone());
                if lines.is_empty() {
                    StatusCode::NO_CONTENT.into_response()
                } else {
                    (StatusCode::OK, json!({"lines": lines}).to_string()).into_response()
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/context", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, state)
    }
}

struct TestHub {
    base: String,
    store: Arc<dyn Store>,
    client: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
    _dir: TempDir,
}

impl Drop for TestHub {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl TestHub {
    async fn start(source_url: Option<&str>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}", dir.path().join("hub.sqlite").display());
        let store = store::open(&url).unwrap();
        let objects = LocalBackend::open(dir.path().join("objects")).unwrap();
        let mut state = HubState::new(store.clone(), Arc::new(objects));
        if let Some(source_url) = source_url {
            let secret_file = dir.path().join("secret");
            write_private(&secret_file, SECRET);
            let source_file = dir.path().join("source.json");
            write_private(
                &source_file,
                &json!({"url": source_url, "secret_file": secret_file}).to_string(),
            );
            let path = source_file.display().to_string();
            let lookup = |name: &str| (name == FILE_ENV).then(|| path.clone());
            state.context_source = load(&lookup).unwrap().map(Arc::new);
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = router(state);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            base,
            store,
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            server,
            _dir: dir,
        }
    }

    fn token(&self, read_only: bool) -> String {
        let owner = self
            .store
            .upsert_user(
                &ForgeIdentity {
                    provider: "github".into(),
                    host: "github.com".into(),
                    user_id: 1,
                },
                "ana",
            )
            .unwrap();
        let (_, secret, _) = mint_bound_agent_token(
            &*self.store,
            &owner.id,
            if read_only { "reader" } else { "writer" },
            "acme/widgets",
            101,
            3600,
            read_only,
        )
        .unwrap();
        secret.expose().to_owned()
    }

    async fn post_silent_hook(&self, token: &str, body: Value) -> Value {
        let resp = self
            .client
            .post(format!(
                "{}/v1/hub/hook/claude?repo=acme/widgets",
                self.base
            ))
            .bearer_auth(token)
            .header("content-type", "application/json")
            .header(HOOK_MODE_HEADER, "silent")
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap()
    }

    async fn mcp(&self, token: &str, name: &str, arguments: Value) -> Value {
        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        });
        let resp = self
            .client
            .post(format!("{}/mcp", self.base))
            .bearer_auth(token)
            .header("content-type", "application/json")
            .body(call.to_string())
            .send()
            .await
            .unwrap();
        let parsed: Value = serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap();
        parsed["result"].clone()
    }
}

#[tokio::test]
async fn tool_check_throttles_for_30s_per_repository_and_session() {
    let (url, mock) = MockSource::spawn().await;
    mock.set_default(&["Notice 1"]);
    let (_dir, source) = load_for(&url);
    let repo_a = principal("acme/widgets");
    let repo_b = principal("acme/other");
    let t0 = Instant::now();

    let first = source.lines_at(Moment::ToolCheck, &repo_a, "s1", t0).await;
    assert_eq!(first.len(), 1);
    assert_eq!(mock.calls(), 1);
    assert_eq!(mock.last_moment().as_deref(), Some("tool_check"));

    // Within 30s on the same (repository, session): skipped before hitting HTTP source.
    mock.set_default(&["Notice 2"]);
    assert!(
        source
            .lines_at(
                Moment::ToolCheck,
                &repo_a,
                "s1",
                t0 + Duration::from_secs(10)
            )
            .await
            .is_empty()
    );
    assert!(
        source
            .lines_at(
                Moment::ToolCheck,
                &repo_a,
                "s1",
                t0 + Duration::from_secs(29)
            )
            .await
            .is_empty()
    );
    assert_eq!(mock.calls(), 1);

    // Different session in same repo is not throttled.
    let other_session = source
        .lines_at(
            Moment::ToolCheck,
            &repo_a,
            "s2",
            t0 + Duration::from_secs(10),
        )
        .await;
    assert_eq!(other_session.len(), 1);
    assert_eq!(mock.calls(), 2);

    // Same session name in different repo is not throttled.
    let other_repo = source
        .lines_at(
            Moment::ToolCheck,
            &repo_b,
            "s1",
            t0 + Duration::from_secs(10),
        )
        .await;
    assert_eq!(other_repo.len(), 1);
    assert_eq!(mock.calls(), 3);

    // At exactly 30s on repo_a/s1, the external source is queried again and changed lines deliver.
    let refreshed = source
        .lines_at(Moment::ToolCheck, &repo_a, "s1", t0 + TOOL_CHECK_THROTTLE)
        .await;
    assert_eq!(
        refreshed
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        vec!["Notice 2"]
    );
    assert_eq!(mock.calls(), 4);
}

#[tokio::test]
async fn tool_check_suppresses_unchanged_digest_while_other_moments_always_deliver() {
    let (url, mock) = MockSource::spawn().await;
    mock.set_default(&["Peer editing src/lib.rs"]);
    let (_dir, source) = load_for(&url);
    let who = principal("acme/widgets");
    let t0 = Instant::now();

    // SessionStart delivers and records the session's last digest without consuming ToolCheck's 30s window.
    let start_lines = source.lines_at(Moment::SessionStart, &who, "s1", t0).await;
    assert_eq!(start_lines.len(), 1);
    assert_eq!(mock.calls(), 1);

    // First ToolCheck executes HTTP call, sees identical digest, and suppresses re-emission.
    let check_same = source.lines_at(Moment::ToolCheck, &who, "s1", t0).await;
    assert!(check_same.is_empty());
    assert_eq!(mock.calls(), 2);

    // 30s later with unchanged lines: still suppressed.
    let t1 = t0 + TOOL_CHECK_THROTTLE;
    assert!(
        source
            .lines_at(Moment::ToolCheck, &who, "s1", t1)
            .await
            .is_empty()
    );
    assert_eq!(mock.calls(), 3);

    // Lines change -> immediate delivery on next unthrottled ToolCheck.
    mock.set_default(&["Peer merged PR #42"]);
    let t2 = t1 + TOOL_CHECK_THROTTLE;
    let check_changed = source.lines_at(Moment::ToolCheck, &who, "s1", t2).await;
    assert_eq!(
        check_changed
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        vec!["Peer merged PR #42"]
    );

    // WorkPreflight and WorkStart always deliver non-empty lines even with identical digest.
    let preflight = source.lines_at(Moment::WorkPreflight, &who, "s1", t2).await;
    assert_eq!(preflight.len(), 1);
    let work_start = source.lines_at(Moment::WorkStart, &who, "s1", t2).await;
    assert_eq!(work_start.len(), 1);

    // Empty 204 clears digest so re-appearance of the same line later delivers again.
    mock.set_default(&[]);
    let t3 = t2 + TOOL_CHECK_THROTTLE;
    assert!(
        source
            .lines_at(Moment::ToolCheck, &who, "s1", t3)
            .await
            .is_empty()
    );
    mock.set_default(&["Peer merged PR #42"]);
    let t4 = t3 + TOOL_CHECK_THROTTLE;
    let reappeared = source.lines_at(Moment::ToolCheck, &who, "s1", t4).await;
    assert_eq!(reappeared.len(), 1);

    // Length-prefixed digest distinguishes ["ab", "c"] from ["a", "bc"].
    mock.set_default(&["ab", "c"]);
    let t5 = t4 + TOOL_CHECK_THROTTLE;
    assert_eq!(
        source
            .lines_at(Moment::ToolCheck, &who, "s1", t5)
            .await
            .len(),
        2
    );
    mock.set_default(&["a", "bc"]);
    let t6 = t5 + TOOL_CHECK_THROTTLE;
    assert_eq!(
        source
            .lines_at(Moment::ToolCheck, &who, "s1", t6)
            .await
            .len(),
        2
    );
}

#[tokio::test]
async fn delivery_cache_is_bounded_to_1024_entries_and_evicts_oldest() {
    let (url, mock) = MockSource::spawn().await;
    mock.set_default(&["Cached line"]);
    let (_dir, source) = load_for(&url);
    let who = principal("acme/widgets");
    let t0 = Instant::now();

    for idx in 0..MAX_SESSION_CACHE {
        let session = format!("s-{idx}");
        let lines = source.lines_at(Moment::ToolCheck, &who, &session, t0).await;
        assert_eq!(lines.len(), 1);
    }
    assert_eq!(
        source.deliveries.lock().unwrap().entries.len(),
        MAX_SESSION_CACHE
    );

    // Touch s-0 so s-1 becomes the oldest entry.
    let t1 = t0 + TOOL_CHECK_THROTTLE;
    assert!(
        source
            .lines_at(Moment::ToolCheck, &who, "s-0", t1)
            .await
            .is_empty()
    );

    // Adding a 1,025th session keeps length <= 1,024 and evicts s-1 (not s-0).
    let added = source
        .lines_at(Moment::ToolCheck, &who, "s-overflow", t1)
        .await;
    assert_eq!(added.len(), 1);
    {
        let key = |s: &str| format!("{}\0{}\0{s}", who.token_id, who.repository);
        let cache = source.deliveries.lock().unwrap();
        assert_eq!(cache.entries.len(), MAX_SESSION_CACHE);
        assert!(cache.entries.contains_key(&key("s-0")));
        assert!(!cache.entries.contains_key(&key("s-1")));
        assert!(cache.entries.contains_key(&key("s-overflow")));
    }

    // Because s-1 was evicted, querying s-1 again delivers lines rather than suppressing.
    let re_delivered = source.lines_at(Moment::ToolCheck, &who, "s-1", t1).await;
    assert_eq!(re_delivered.len(), 1);
}

#[tokio::test]
async fn silent_mode_delivers_context_source_and_stays_empty_when_source_is_empty() {
    let (url, mock) = MockSource::spawn().await;
    mock.set_moment("session_start", &["Deploys are frozen."]);
    mock.set_moment("tool_check", &["Peer Bob touched src/a.rs."]);
    mock.set_moment("work_preflight", &["Preflight notice from source."]);
    let hub = TestHub::start(Some(&url)).await;
    let writer = hub.token(false);
    let reader = hub.token(true);

    // 1. Silent SessionStart surfaces operator context without routine boilerplate.
    let start_reply = hub
        .post_silent_hook(
            &writer,
            json!({"hook_event_name": "SessionStart", "session_id": "silent-ctx-1"}),
        )
        .await;
    let start_ctx = start_reply
        .pointer("/hookSpecificOutput/additionalContext")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(start_ctx.contains("Deploys are frozen."), "{start_reply}");
    assert!(!start_ctx.contains("AgentSCM shared work"), "{start_reply}");
    assert!(
        !start_ctx.contains("AgentSCM coverage is partial"),
        "{start_reply}"
    );

    // 2. Silent SessionStart stays byte-empty {} when source returns no lines.
    mock.set_moment("session_start", &[]);
    let empty_start = hub
        .post_silent_hook(
            &writer,
            json!({"hook_event_name": "SessionStart", "session_id": "silent-ctx-empty"}),
        )
        .await;
    assert_eq!(empty_start, json!({}));

    // 3. Silent PreToolUse (Edit) delivers ToolCheck lines without WORK_UNDECLARED, then throttles.
    let edit_reply = hub
        .post_silent_hook(
            &writer,
            json!({
                "hook_event_name": "PreToolUse",
                "session_id": "silent-ctx-1",
                "tool_name": "Edit",
                "tool_input": {"file_path": "src/a.rs"}
            }),
        )
        .await;
    let edit_ctx = edit_reply
        .pointer("/hookSpecificOutput/additionalContext")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        edit_ctx.contains("Peer Bob touched src/a.rs."),
        "{edit_reply}"
    );
    assert!(!edit_ctx.contains(WORK_UNDECLARED), "{edit_reply}");

    let calls_before_throttle = mock.calls();
    let throttled_edit = hub
        .post_silent_hook(
            &writer,
            json!({
                "hook_event_name": "PreToolUse",
                "session_id": "silent-ctx-1",
                "tool_name": "Edit",
                "tool_input": {"file_path": "src/b.rs"}
            }),
        )
        .await;
    assert_eq!(throttled_edit, json!({}));
    assert_eq!(mock.calls(), calls_before_throttle);

    // 4. Silent PreToolUse on non-edit tool (Bash) also delivers ToolCheck context on a fresh session.
    let bash_reply = hub
        .post_silent_hook(
            &writer,
            json!({
                "hook_event_name": "PreToolUse",
                "session_id": "silent-ctx-bash",
                "tool_name": "Bash",
                "tool_input": {"command": "git status"}
            }),
        )
        .await;
    let bash_ctx = bash_reply
        .pointer("/hookSpecificOutput/additionalContext")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        bash_ctx.contains("Peer Bob touched src/a.rs."),
        "{bash_reply}"
    );

    // 5. Subagents never query context_source in silent mode.
    let calls_before_subagent = mock.calls();
    let subagent_reply = hub
        .post_silent_hook(
            &writer,
            json!({
                "hook_event_name": "PreToolUse",
                "session_id": "silent-ctx-sub",
                "agent_id": "sub-1",
                "tool_name": "Edit",
                "tool_input": {"file_path": "src/c.rs"}
            }),
        )
        .await;
    assert_eq!(subagent_reply, json!({}));
    assert_eq!(mock.calls(), calls_before_subagent);

    // 6. agentscm_work_preflight delivers WorkPreflight lines for writable tokens, not read-only.
    let preflight = hub
        .mcp(
            &writer,
            "agentscm_work_preflight",
            json!({
                "task": "Check widget",
                "session": "silent-ctx-1",
                "request_key": "ctx-preflight",
                "paths": ["src/a.rs"]
            }),
        )
        .await;
    assert_eq!(preflight["isError"], false, "{preflight}");
    assert!(
        preflight["structuredContent"]["operator_context"]
            .as_str()
            .is_some_and(|s| s.contains("Preflight notice from source.")),
        "{preflight}"
    );
    assert_eq!(mock.last_moment().as_deref(), Some("work_preflight"));

    let calls_before_ro = mock.calls();
    let ro_preflight = hub
        .mcp(
            &reader,
            "agentscm_work_preflight",
            json!({
                "task": "Check widget",
                "session": "silent-ctx-1",
                "request_key": "ctx-preflight",
                "paths": ["src/a.rs"]
            }),
        )
        .await;
    assert!(
        ro_preflight["structuredContent"]["operator_context"].is_null(),
        "{ro_preflight}"
    );
    assert_eq!(mock.calls(), calls_before_ro);
}
