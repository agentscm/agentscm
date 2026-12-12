use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use serde_json::{Value, json};
use tower_service::Service;

use crate::backend::LocalBackend;
use crate::hub::access::{Access, Grant, Level};
use crate::hub::connection::{ConnectedRepository, NewConnection};
use crate::hub::login::{Login, LoginConfig};
use crate::hub::store::{
    self, ForgeIdentity, NewAgentToken, User, agent_token_digest, device_digest, unix_now,
};
use crate::hub::{HubState, Result, router};

const PUBLIC_URL: &str = "https://hub.example.com";

struct DynamicAccess(Mutex<Option<Vec<Grant>>>);

impl Access for DynamicAccess {
    fn grants(&self, _person: &User) -> Result<Option<Vec<Grant>>> {
        Ok(self.0.lock().unwrap().clone())
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    state: HubState,
    access: Arc<DynamicAccess>,
    user: User,
    repo_alpha: ConnectedRepository,
    _repo_beta: ConnectedRepository,
    device_id: String,
    device_secret: String,
    agent_token_secret: String,
}

impl Fixture {
    fn new(with_login: bool) -> Self {
        Self::new_with_apps(with_login, None)
    }

    fn new_with_apps(with_login: bool, apps_file: Option<&str>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("hub.sqlite");
        let objects_dir = dir.path().join("objects");
        let store = store::open(&format!("sqlite://{}", db.display())).unwrap();
        let objects = Arc::new(LocalBackend::open(&objects_dir).unwrap());

        let user = store
            .upsert_user(
                &ForgeIdentity {
                    provider: "github".into(),
                    host: "github.com".into(),
                    user_id: 42,
                },
                "alice",
            )
            .unwrap();

        let connection = store
            .insert_connection(
                &NewConnection {
                    id: format!("con_{}", "1".repeat(32)),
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

        let repo_alpha = store
            .upsert_repository(&connection.id, "github.com", 101, "acme/alpha", None, None)
            .unwrap();
        let repo_beta = store
            .upsert_repository(&connection.id, "github.com", 102, "acme/beta", None, None)
            .unwrap();

        let device_secret = "d".repeat(64);
        let device_id = store
            .insert_device(
                &user.id,
                "Alice's cloud host",
                &device_digest(&device_secret).unwrap(),
                None,
                None,
                unix_now(),
            )
            .unwrap();

        let agent_token_secret = "a".repeat(64);
        store
            .insert_agent_token(&NewAgentToken {
                owner: user.id.clone(),
                name: "single-repo-agent".into(),
                repository: repo_alpha.full_name.clone(),
                digest: agent_token_digest(&agent_token_secret).unwrap(),
                expires_at: unix_now() + 3600,
                repository_id: Some(repo_alpha.repository_id),
                read_only: false,
            })
            .unwrap();

        let access = Arc::new(DynamicAccess(Mutex::new(Some(vec![
            Grant {
                repository: repo_alpha.clone(),
                level: Level::Contribute,
            },
            Grant {
                repository: repo_beta.clone(),
                level: Level::Contribute,
            },
        ]))));

        let mut state = HubState::new(store, objects).with_access(access.clone());
        if with_login {
            let apps_path = apps_file.map(str::to_owned);
            let login_cfg = LoginConfig::from_lookup(PUBLIC_URL, move |name| match name {
                "AGENTSCM_GITHUB_CLIENT_ID" => Some("gh-client".into()),
                "AGENTSCM_GITHUB_CLIENT_SECRET" => Some("gh-secret".into()),
                "AGENTSCM_HUB_APPS_FILE" => apps_path.clone(),
                _ => None,
            })
            .unwrap();
            state = state.with_login(Login::new(login_cfg).unwrap());
        }

        Self {
            _dir: dir,
            state,
            access,
            user,
            repo_alpha,
            _repo_beta: repo_beta,
            device_id,
            device_secret,
            agent_token_secret,
        }
    }

    async fn send(&self, request: Request<Body>) -> (StatusCode, axum::http::HeaderMap, Value) {
        let mut app = router(self.state.clone());
        let response = app.call(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, headers, body)
    }

    async fn mcp_post(
        &self,
        bearer: Option<&str>,
        extra_headers: &[(&str, &str)],
        body: Value,
    ) -> (StatusCode, axum::http::HeaderMap, Value) {
        let mut builder = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = bearer {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        for (name, value) in extra_headers {
            builder = builder.header(*name, *value);
        }
        let request = builder.body(Body::from(body.to_string())).unwrap();
        self.send(request).await
    }
}

#[tokio::test]
async fn well_known_discovery_serves_rfc9728_and_rfc8414_metadata() {
    let fixture = Fixture::new(true);

    let (status, _, protected) = fixture
        .send(
            Request::builder()
                .uri("/.well-known/oauth-protected-resource")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(protected["resource"], format!("{PUBLIC_URL}/mcp"));
    assert_eq!(protected["authorization_servers"], json!([PUBLIC_URL]));
    assert_eq!(protected["bearer_methods_supported"], json!(["header"]));

    let (status, _, authz) = fixture
        .send(
            Request::builder()
                .uri("/.well-known/oauth-authorization-server")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(authz["issuer"], PUBLIC_URL);
    assert_eq!(
        authz["authorization_endpoint"],
        format!("{PUBLIC_URL}/v1/hub/apps/authorize")
    );
    assert_eq!(
        authz["token_endpoint"],
        format!("{PUBLIC_URL}/v1/hub/apps/token")
    );
    assert_eq!(authz["response_types_supported"], json!(["code"]));
    assert_eq!(
        authz["grant_types_supported"],
        json!(["authorization_code"])
    );
    assert_eq!(authz["code_challenge_methods_supported"], json!(["S256"]));

    // Unknown well-known document returns 404.
    let (status, _, _) = fixture
        .send(
            Request::builder()
                .uri("/.well-known/other")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Unconfigured Hub (no login/public_url) returns 404 for discovery.
    let unconfigured = Fixture::new(false);
    let (status, _, _) = unconfigured
        .send(
            Request::builder()
                .uri("/.well-known/oauth-protected-resource")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn unauthenticated_mcp_returns_401_with_resource_metadata_challenge() {
    let fixture = Fixture::new(true);
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});

    let (status, headers, _) = fixture.mcp_post(None, &[], body.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        headers[header::WWW_AUTHENTICATE].to_str().unwrap(),
        format!("Bearer resource_metadata=\"{PUBLIC_URL}/.well-known/oauth-protected-resource\"")
    );

    // Invalid bearer token also gets the RFC 9728 WWW-Authenticate challenge.
    let (status, headers, _) = fixture.mcp_post(Some("not-a-valid-token"), &[], body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        headers[header::WWW_AUTHENTICATE].to_str().unwrap(),
        format!("Bearer resource_metadata=\"{PUBLIC_URL}/.well-known/oauth-protected-resource\"")
    );
}

#[tokio::test]
async fn multi_repo_device_credential_routes_by_param_and_header_and_enforces_access() {
    let fixture = Fixture::new(true);

    // 1. Initialize returns Mcp-Session-Id header.
    let (status, headers, init) = fixture
        .mcp_post(
            Some(&fixture.device_secret),
            &[],
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25"}}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{init}");
    let session_id = headers["mcp-session-id"].to_str().unwrap().to_owned();
    assert!(session_id.starts_with("mcp_"), "{session_id}");

    // 2. tools/list advertises optional `repo` parameter for user-scoped credentials.
    let (status, _, list) = fixture
        .mcp_post(
            Some(&fixture.device_secret),
            &[("mcp-session-id", &session_id)],
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let start_tool = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "agentscm_start")
        .unwrap();
    assert!(
        start_tool["inputSchema"]["properties"]["repo"].is_object(),
        "expected repo property in schema: {start_tool}"
    );

    // 3. agentscm_work_repositories works without specifying a repo.
    let (status, _, repos) = fixture
        .mcp_post(
            Some(&fixture.device_secret),
            &[("mcp-session-id", &session_id)],
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "agentscm_work_repositories", "arguments": {}}
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{repos}");
    assert_ne!(repos["result"]["isError"], true, "{repos}");

    // 4. Omitting repo on a repo-scoped tool returns a clear tool error.
    let (status, _, missing) = fixture
        .mcp_post(
            Some(&fixture.device_secret),
            &[("mcp-session-id", &session_id)],
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {"name": "agentscm_start", "arguments": {"task": "work without repo"}}
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(missing["result"]["isError"], true, "{missing}");

    // 5. Passing `repo` parameter routes to acme/alpha and uses Mcp-Session-Id as default session.
    let (status, _, started_alpha) = fixture
        .mcp_post(
            Some(&fixture.device_secret),
            &[("mcp-session-id", &session_id)],
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "agentscm_start",
                    "arguments": {
                        "repo": "acme/alpha",
                        "task": "alpha task",
                        "paths": ["src/alpha.rs"]
                    }
                }
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{started_alpha}");
    assert_ne!(started_alpha["result"]["isError"], true, "{started_alpha}");
    let alpha_work_id = started_alpha["result"]["structuredContent"]["work"]["item"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        started_alpha["result"]["structuredContent"]["work"]["item"]["lead_session"],
        session_id
    );

    // 6. Passing X-AgentSCM-Repo routes to acme/beta without `repo` in arguments.
    let (status, _, started_beta) = fixture
        .mcp_post(
            Some(&fixture.device_secret),
            &[
                ("mcp-session-id", &session_id),
                ("x-agentscm-repo", "acme/beta"),
            ],
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "agentscm_start",
                    "arguments": {
                        "task": "beta task",
                        "paths": ["src/beta.rs"]
                    }
                }
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{started_beta}");
    assert_ne!(started_beta["result"]["isError"], true, "{started_beta}");
    let beta_work_id = started_beta["result"]["structuredContent"]["work"]["item"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(alpha_work_id, beta_work_id);

    // 7. agentscm_status, agentscm_check, agentscm_done work with X-AgentSCM-Repo and Mcp-Session-Id.
    let (status, _, check_res) = fixture
        .mcp_post(
            Some(&fixture.device_secret),
            &[
                ("mcp-session-id", &session_id),
                ("x-agentscm-repo", "acme/alpha"),
            ],
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {"name": "agentscm_check", "arguments": {"paths": ["src/alpha.rs"]}}
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{check_res}");
    assert_ne!(check_res["result"]["isError"], true, "{check_res}");

    let (status, _, done_res) = fixture
        .mcp_post(
            Some(&fixture.device_secret),
            &[
                ("mcp-session-id", &session_id),
                ("x-agentscm-repo", "acme/alpha"),
            ],
            json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": {
                    "name": "agentscm_done",
                    "arguments": {"outcome": "complete", "summary": "finished alpha"}
                }
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{done_res}");
    assert_ne!(done_res["result"]["isError"], true, "{done_res}");

    // 8. Downgrading user access on acme/alpha to Read allows reads and refuses writes.
    *fixture.access.0.lock().unwrap() = Some(vec![Grant {
        repository: fixture.repo_alpha.clone(),
        level: Level::Read,
    }]);

    let (status, _, overview) = fixture
        .mcp_post(
            Some(&fixture.device_secret),
            &[("x-agentscm-repo", "acme/alpha")],
            json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": {"name": "agentscm_work_overview", "arguments": {}}
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{overview}");
    assert_ne!(overview["result"]["isError"], true, "{overview}");

    let (status, _, refused_write) = fixture
        .mcp_post(
            Some(&fixture.device_secret),
            &[("x-agentscm-repo", "acme/alpha")],
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {"name": "agentscm_start", "arguments": {"task": "blocked"}}
            }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused_write}");
    assert_eq!(refused_write["error"], "read_only");

    // 9. Access removed on acme/beta is refused immediately.
    let (status, _, refused_beta) = fixture
        .mcp_post(
            Some(&fixture.device_secret),
            &[],
            json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": {"name": "agentscm_work_overview", "arguments": {"repo": "acme/beta"}}
            }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused_beta}");

    // 10. Revoking the device immediately rejects with 401 + resource_metadata.
    fixture
        .state
        .store
        .revoke_device(
            &fixture.device_id,
            Some(&fixture.user.id),
            &fixture.user.id,
            unix_now(),
        )
        .unwrap();
    let (status, headers, _) = fixture
        .mcp_post(
            Some(&fixture.device_secret),
            &[],
            json!({"jsonrpc": "2.0", "id": 12, "method": "ping"}),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        headers[header::WWW_AUTHENTICATE].to_str().unwrap(),
        format!("Bearer resource_metadata=\"{PUBLIC_URL}/.well-known/oauth-protected-resource\"")
    );
}

#[tokio::test]
async fn mcp_session_id_fallback_works_for_single_repo_agent_token_and_respects_explicit_session() {
    let fixture = Fixture::new(true);

    let (status, headers, _) = fixture
        .mcp_post(
            Some(&fixture.agent_token_secret),
            &[],
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25"}}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let session_id = headers["mcp-session-id"].to_str().unwrap().to_owned();
    assert!(session_id.starts_with("mcp_"));

    // Omitting `session` falls back to Mcp-Session-Id.
    let (status, _, started) = fixture
        .mcp_post(
            Some(&fixture.agent_token_secret),
            &[("mcp-session-id", &session_id)],
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "agentscm_start", "arguments": {"task": "defaulted session", "paths": ["a.rs"]}}
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    assert_eq!(
        started["result"]["structuredContent"]["work"]["item"]["lead_session"],
        session_id
    );

    // Explicit `session` takes precedence over Mcp-Session-Id.
    let (status, _, explicit) = fixture
        .mcp_post(
            Some(&fixture.agent_token_secret),
            &[("mcp-session-id", &session_id)],
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "agentscm_start", "arguments": {"task": "explicit session", "session": "explicit-1", "paths": ["b.rs"]}}
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{explicit}");
    assert_eq!(
        explicit["result"]["structuredContent"]["work"]["item"]["lead_session"],
        "explicit-1"
    );
}

#[tokio::test]
async fn single_repo_token_rejects_mismatched_arguments_repo_without_mutating() {
    let fixture = Fixture::new(true);

    // Calling agentscm_start with a single-repo acme/alpha token and arguments.repo = acme/beta
    // must be refused with wrong_repository rather than silently mutating acme/alpha.
    let (status, _, refused) = fixture
        .mcp_post(
            Some(&fixture.agent_token_secret),
            &[],
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "agentscm_start",
                    "arguments": {
                        "repo": "acme/beta",
                        "task": "should not start in alpha",
                        "paths": ["src/leak.rs"]
                    }
                }
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{refused}");
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert_eq!(
        refused["result"]["structuredContent"]["error"]["code"], "wrong_repository",
        "{refused}"
    );

    // Verify nothing was started in acme/alpha.
    let (status, _, overview) = fixture
        .mcp_post(
            Some(&fixture.agent_token_secret),
            &[],
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "agentscm_work_overview", "arguments": {}}
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{overview}");
    assert_eq!(
        overview["result"]["structuredContent"]["current"]
            .as_array()
            .unwrap()
            .len(),
        0,
        "{overview}"
    );
}

#[cfg(unix)]
fn write_private_file(path: &std::path::Path, content: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, content).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn connected_app_credential_is_read_only_and_cannot_ack_catchup() {
    let app_dir = tempfile::tempdir().unwrap();
    let secret_path = app_dir.path().join("app.secret");
    let apps_path = app_dir.path().join("apps.json");
    write_private_file(&secret_path, &"s".repeat(48));
    write_private_file(
        &apps_path,
        &json!({
            "apps": [{
                "id": "example-app",
                "name": "Example App",
                "redirect_uri": "https://app.example.com/callback",
                "secret_file": secret_path,
                "via": "slack"
            }]
        })
        .to_string(),
    );

    let fixture = Fixture::new_with_apps(true, Some(apps_path.to_str().unwrap()));
    let app_secret = "c".repeat(64);
    fixture
        .state
        .store
        .insert_device(
            &fixture.user.id,
            "Example App",
            &device_digest(&app_secret).unwrap(),
            None,
            Some("example-app"),
            unix_now(),
        )
        .unwrap();

    // Pure read succeeds for connected app credential.
    let (status, _, overview) = fixture
        .mcp_post(
            Some(&app_secret),
            &[("x-agentscm-repo", "acme/alpha")],
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": "agentscm_work_overview", "arguments": {}}
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{overview}");
    assert_ne!(overview["result"]["isError"], true, "{overview}");

    // Write tool is refused with 403 read_only even though user has Contribute and app has via.
    let (status, _, refused_write) = fixture
        .mcp_post(
            Some(&app_secret),
            &[("x-agentscm-repo", "acme/alpha")],
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "agentscm_start", "arguments": {"task": "blocked write"}}
            }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused_write}");
    assert_eq!(refused_write["error"], "read_only");

    // agentscm_work_catchup_ack is also refused for connected app credentials.
    let (status, _, refused_ack) = fixture
        .mcp_post(
            Some(&app_secret),
            &[("x-agentscm-repo", "acme/alpha")],
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "agentscm_work_catchup_ack",
                    "arguments": {
                        "delivery_id": "dlv_1",
                        "event_through": 1,
                        "merge_through": 0
                    }
                }
            }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused_ack}");
    assert_eq!(refused_ack["error"], "read_only");
}

#[cfg(unix)]
#[tokio::test]
async fn oauth_token_exchange_returns_standard_fields_and_validates_resource() {
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use sha2::{Digest, Sha256};

    let app_dir = tempfile::tempdir().unwrap();
    let secret_path = app_dir.path().join("app.secret");
    let apps_path = app_dir.path().join("apps.json");
    let client_secret = "s".repeat(48);
    let redirect_uri = "https://app.example.com/callback";
    write_private_file(&secret_path, &client_secret);
    write_private_file(
        &apps_path,
        &json!({
            "apps": [{
                "id": "example-app",
                "name": "Example App",
                "redirect_uri": redirect_uri,
                "secret_file": secret_path,
                "read_only": true
            }]
        })
        .to_string(),
    );

    let fixture = Fixture::new_with_apps(true, Some(apps_path.to_str().unwrap()));

    // Create a web browser session so Alice can approve the OAuth authorization request.
    let browser_secret = "b".repeat(64);
    let browser_digest = store::browser_session_digest(&browser_secret).unwrap();
    fixture
        .state
        .store
        .insert_browser_session(
            &fixture.user.id,
            &browser_digest,
            unix_now() + 3600,
            unix_now(),
        )
        .unwrap();
    let cookie = format!("__Host-agentscm_session={browser_secret}");

    let verifier = "v".repeat(43);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let query = format!(
        "client_id=example-app&redirect_uri={}&state=st-1&code_challenge={challenge}&code_challenge_method=S256",
        redirect_uri.replace(':', "%3A").replace('/', "%2F")
    );

    // Fetch approval page to get CSRF token.
    let app = router(fixture.state.clone());
    let response = app
        .oneshot_or_call(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/v1/hub/apps/authorize?{query}"))
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(
        to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let csrf = html
        .split("name=\"csrf\" value=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap()
        .to_owned();

    // Approve to obtain a single-use authorization code.
    let form = format!(
        "csrf={csrf}&client_id=example-app&redirect_uri={}&state=st-1&code_challenge={challenge}&code_challenge_method=S256&decision=allow",
        redirect_uri.replace(':', "%3A").replace('/', "%2F")
    );
    let (status, headers, _) = fixture
        .send(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/hub/apps/authorize")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let location = headers[header::LOCATION].to_str().unwrap();
    let code = reqwest::Url::parse(location)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.into_owned())
        .unwrap();

    // Mismatched `resource` is rejected with 400 invalid_target before spending the code.
    let (status, _, bad_resource) = fixture
        .send(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/hub/apps/token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "grant_type": "authorization_code",
                        "code": code,
                        "redirect_uri": redirect_uri,
                        "client_id": "example-app",
                        "client_secret": client_secret,
                        "code_verifier": verifier,
                        "resource": "https://other.example.com/mcp"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad_resource}");
    assert_eq!(bad_resource["error"], "invalid_target", "{bad_resource}");

    // Valid `resource` succeeds and returns standard OAuth 2.0 fields alongside legacy fields.
    let (status, _, issued) = fixture
        .send(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/hub/apps/token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "grant_type": "authorization_code",
                        "code": code,
                        "redirect_uri": redirect_uri,
                        "client_id": "example-app",
                        "client_secret": client_secret,
                        "code_verifier": verifier,
                        "resource": format!("{PUBLIC_URL}/mcp")
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{issued}");
    assert_eq!(issued["token_type"], "Bearer");
    assert_eq!(issued["access_token"], issued["credential"]);
    assert_eq!(
        issued["expires_in"],
        crate::hub::device::DEVICE_IDLE_SECONDS
    );
    assert_eq!(issued["owner"]["login"], "alice");
}

#[tokio::test]
async fn initialize_client_info_sets_session_agent_kind_without_hooks() {
    let fixture = Fixture::new(true);

    let (status, headers, init) = fixture
        .mcp_post(
            Some(&fixture.device_secret),
            &[],
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25",
                    "clientInfo": {"name": "antigravity", "version": "1.0"}
                }
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{init}");
    let session_id = headers["mcp-session-id"].to_str().unwrap().to_owned();

    let (status, _, started) = fixture
        .mcp_post(
            Some(&fixture.device_secret),
            &[("mcp-session-id", &session_id)],
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "agentscm_start",
                    "arguments": {
                        "repo": "acme/alpha",
                        "task": "antigravity cloud task",
                        "paths": ["src/cloud.rs"]
                    }
                }
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    assert_ne!(started["result"]["isError"], true, "{started}");

    let (status, _, activity) = fixture
        .send(
            Request::builder()
                .uri("/v1/hub/repos/acme%2Falpha/activity")
                .header(
                    header::AUTHORIZATION,
                    format!("Bearer {}", fixture.agent_token_secret),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{activity}");
    let sessions = activity["sessions"].as_array().unwrap();
    let row = sessions
        .iter()
        .find(|s| s["session"] == session_id)
        .expect("started session should appear in activity");
    assert_eq!(row["via"], json!(["mcp:antigravity"]), "{row}");

    let (status, _, work) = fixture
        .send(
            Request::builder()
                .uri("/v1/hub/repos/acme%2Falpha/work")
                .header(
                    header::AUTHORIZATION,
                    format!("Bearer {}", fixture.agent_token_secret),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{work}");
    let intents = work["intents"].as_array().unwrap();
    let intent = intents
        .iter()
        .find(|i| i["task"] == "antigravity cloud task")
        .expect("started intent should appear in work");
    assert_eq!(intent["session"]["kind"], json!("Antigravity"), "{intent}");
}

#[tokio::test]
async fn client_name_header_filters_invalid_values_and_falls_back_to_initialized() {
    let fixture = Fixture::new(true);

    let init_session = |id: u64| {
        fixture.mcp_post(
            Some(&fixture.device_secret),
            &[],
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25",
                    "clientInfo": {"name": "antigravity", "version": "1.0"}
                }
            }),
        )
    };

    let cases = [
        (" cursor ", "mcp:cursor", "src/valid_hdr.rs"),
        ("   ", "mcp:antigravity", "src/empty_hdr.rs"),
        ("bad\tname", "mcp:antigravity", "src/ctrl_hdr.rs"),
    ];

    let mut expected = Vec::new();
    for (idx, (hdr, via, path)) in cases.iter().enumerate() {
        let (status, headers, init) = init_session((idx as u64) * 2 + 1).await;
        assert_eq!(status, StatusCode::OK, "{init}");
        let session_id = headers["mcp-session-id"].to_str().unwrap().to_owned();
        let (status, _, started) = fixture
            .mcp_post(
                Some(&fixture.device_secret),
                &[
                    ("mcp-session-id", &session_id),
                    ("x-agentscm-client-name", hdr),
                ],
                json!({
                    "jsonrpc": "2.0",
                    "id": (idx as u64) * 2 + 2,
                    "method": "tools/call",
                    "params": {
                        "name": "agentscm_start",
                        "arguments": {
                            "repo": "acme/alpha",
                            "task": format!("header case {idx}"),
                            "paths": [path]
                        }
                    }
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{started}");
        assert_ne!(started["result"]["isError"], true, "{started}");
        expected.push((session_id, *via));
    }

    let (status, _, activity) = fixture
        .send(
            Request::builder()
                .uri("/v1/hub/repos/acme%2Falpha/activity")
                .header(
                    header::AUTHORIZATION,
                    format!("Bearer {}", fixture.agent_token_secret),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{activity}");
    let sessions = activity["sessions"].as_array().unwrap();
    for (session_id, via) in expected {
        let row = sessions
            .iter()
            .find(|s| s["session"] == session_id)
            .expect("started session should appear in activity");
        assert_eq!(row["via"], json!([via]), "{row}");
    }
}

#[cfg(unix)]
trait RouterCallExt {
    async fn oneshot_or_call(self, request: Request<Body>) -> axum::response::Response;
}

#[cfg(unix)]
impl RouterCallExt for axum::Router {
    async fn oneshot_or_call(mut self, request: Request<Body>) -> axum::response::Response {
        self.call(request).await.unwrap()
    }
}
