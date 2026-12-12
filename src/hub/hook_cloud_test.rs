use std::sync::{Arc, Mutex};

use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::backend::LocalBackend;
use crate::hub::access::{Access, Grant, Level};
use crate::hub::connection::{ConnectedRepository, NewConnection};
use crate::hub::hook::{REPO_HEADER, routes};
use crate::hub::store::{self, ForgeIdentity, User, device_digest, unix_now};
use crate::hub::{HubState, Result};
use crate::team::auth::generate_secret;

struct FixedAccess(Mutex<Option<Vec<Grant>>>);

impl Access for FixedAccess {
    fn grants(&self, _: &User) -> Result<Option<Vec<Grant>>> {
        Ok(self.0.lock().unwrap().clone())
    }
}

async fn setup_hub_with_device(
    level: Option<Level>,
    app: Option<&str>,
) -> (
    tempfile::TempDir,
    HubState,
    String,
    String,
    User,
    ConnectedRepository,
    Arc<FixedAccess>,
) {
    let dir = tempfile::tempdir().unwrap();
    let store = store::open(&format!(
        "sqlite://{}",
        dir.path().join("hub.sqlite").display()
    ))
    .unwrap();
    let objects = Arc::new(LocalBackend::open(dir.path().join("objects")).unwrap());
    let user = store
        .upsert_user(
            &ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id: 42,
            },
            "maya",
        )
        .unwrap();
    let connection = store
        .insert_connection(
            &NewConnection {
                id: "con_0123456789abcdef0123456789abcdef".into(),
                provider: "github".into(),
                host: "github.com".into(),
                kind: "embedded".into(),
                app_id: None,
                app_slug: None,
                acts_as: Some("agentscm-bot".into()),
            },
            &user.id,
        )
        .unwrap();
    let repo = store
        .upsert_repository(
            &connection.id,
            "github.com",
            101,
            "acme/widgets",
            None,
            None,
        )
        .unwrap();
    let secret = generate_secret().unwrap();
    let digest = device_digest(secret.expose()).unwrap();
    store
        .insert_device(&user.id, "cloud-box", &digest, None, app, unix_now())
        .unwrap();
    let grants = level.map(|lvl| {
        vec![Grant {
            repository: repo.clone(),
            level: lvl,
        }]
    });
    let access = Arc::new(FixedAccess(Mutex::new(grants)));
    let state = HubState::new(store, objects).with_access(access.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let app_router = routes().with_state(state.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app_router).await;
    });
    (
        dir,
        state,
        base_url,
        secret.expose().to_owned(),
        user,
        repo,
        access,
    )
}

async fn post_hook(
    base_url: &str,
    path: &str,
    token: &str,
    repo_header: Option<&str>,
    body: Value,
) -> (StatusCode, Value) {
    let client = reqwest::Client::new();
    let mut req = client
        .post(format!("{base_url}{path}"))
        .bearer_auth(token)
        .header("content-type", "application/json");
    if let Some(repo) = repo_header {
        req = req.header(REPO_HEADER, repo);
    }
    let response = req.body(body.to_string()).send().await.unwrap();
    let status = response.status();
    let json: Value = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
    (status, json)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn device_token_with_repo_header_authenticates_and_reuses_bound_token() {
    let (_dir, state, base_url, secret, user, _repo, _access) =
        setup_hub_with_device(Some(Level::Contribute), None).await;

    let (status, start_reply) = post_hook(
        &base_url,
        "/v1/hub/hook/claude",
        &secret,
        Some("acme/widgets"),
        json!({
            "hook_event_name": "SessionStart",
            "session_id": "cloud-sess-1"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let context = start_reply["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default();
    assert!(
        !context.contains("coordination unknown"),
        "expected authenticated SessionStart, got: {start_reply}"
    );
    assert!(
        context.contains("cloud-sess-1"),
        "expected session context, got: {start_reply}"
    );

    let tokens_after_first = state.store.list_agent_tokens(&user.id).unwrap();
    assert_eq!(
        tokens_after_first.len(),
        1,
        "first hook should mint one device-bound token"
    );

    let (status, check_reply) = post_hook(
        &base_url,
        "/v1/hub/hook/claude",
        &secret,
        Some("acme/widgets"),
        json!({
            "hook_event_name": "PreToolUse",
            "session_id": "cloud-sess-1",
            "tool_name": "Edit",
            "tool_input": { "file_path": "src/lib.rs" }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !check_reply.to_string().contains("coordination unknown"),
        "expected clean PreToolUse, got: {check_reply}"
    );

    let tokens_after_second = state.store.list_agent_tokens(&user.id).unwrap();
    assert_eq!(
        tokens_after_second.len(),
        1,
        "subsequent hooks must reuse the existing device-bound token"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn device_token_requires_repo_header_and_enforces_contribute_access() {
    let (_dir, state, base_url, secret, user, _repo, access) =
        setup_hub_with_device(Some(Level::Contribute), None).await;

    // Missing X-AgentSCM-Repo fails open with coordination unknown.
    let (status, missing_repo) = post_hook(
        &base_url,
        "/v1/hub/hook/claude",
        &secret,
        None,
        json!({
            "hook_event_name": "SessionStart",
            "session_id": "cloud-missing-repo"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        missing_repo.to_string().contains("coordination unknown"),
        "missing repo header must fail open: {missing_repo}"
    );
    assert!(state.store.list_agent_tokens(&user.id).unwrap().is_empty());

    // Unconnected repository fails open.
    let (status, wrong_repo) = post_hook(
        &base_url,
        "/v1/hub/hook/claude",
        &secret,
        Some("acme/other"),
        json!({
            "hook_event_name": "SessionStart",
            "session_id": "cloud-wrong-repo"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        wrong_repo.to_string().contains("coordination unknown"),
        "unconnected repo must fail open: {wrong_repo}"
    );

    // Conflicting ?repo= query and X-AgentSCM-Repo header fails open.
    let (status, conflict) = post_hook(
        &base_url,
        "/v1/hub/hook/claude?repo=acme/other",
        &secret,
        Some("acme/widgets"),
        json!({
            "hook_event_name": "SessionStart",
            "session_id": "cloud-conflict-repo"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        conflict.to_string().contains("coordination unknown"),
        "conflicting repo query and header must fail open: {conflict}"
    );

    // Downgrading access to Read-only must refuse the device credential.
    {
        let mut guard = access.0.lock().unwrap();
        if let Some(grants) = guard.as_mut() {
            grants[0].level = Level::Read;
        }
    }
    let (status, readonly) = post_hook(
        &base_url,
        "/v1/hub/hook/claude",
        &secret,
        Some("acme/widgets"),
        json!({
            "hook_event_name": "SessionStart",
            "session_id": "cloud-readonly"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        readonly.to_string().contains("coordination unknown"),
        "read-only user must not authenticate hook: {readonly}"
    );
    assert!(state.store.list_agent_tokens(&user.id).unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connected_app_credential_is_refused_on_hook_route() {
    let (_dir, state, base_url, secret, user, _repo, _access) =
        setup_hub_with_device(Some(Level::Contribute), Some("slack")).await;

    let (status, reply) = post_hook(
        &base_url,
        "/v1/hub/hook/claude",
        &secret,
        Some("acme/widgets"),
        json!({
            "hook_event_name": "SessionStart",
            "session_id": "cloud-app-refused"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        reply.to_string().contains("coordination unknown"),
        "app credential must be refused on hook route: {reply}"
    );
    assert!(state.store.list_agent_tokens(&user.id).unwrap().is_empty());
}
