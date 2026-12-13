use std::ffi::OsString;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use semver::Version;
use serde_json::{Value, json};
use tower_service::Service;

use crate::backend::LocalBackend;
use crate::hub::access::{Access, Grant, Level};
use crate::hub::connection::NewConnection;
use crate::hub::error_envelope::{RecoveryAction, sanitize, valid_correlation_id};
use crate::hub::hook::{AUTH_STATUS_HEADER, REPO_HEADER};
use crate::hub::onboarding::{
    CLI_VERSION_HEADER, MAX_CLI_VERSION_BYTES, MIN_CLIENT_VERSION_ENV, check_client_version,
    min_client_version_from, min_client_version_from_os,
};
use crate::hub::store::{
    self, ForgeIdentity, Principal, User, agent_token_digest, device_digest, mint_agent_token,
    unix_now,
};
use crate::hub::{HubError, HubState, Result, router};
use crate::team::auth::generate_secret;

const REPO: &str = "acme/widgets";

struct Fixture {
    _dir: tempfile::TempDir,
    state: HubState,
    token_id: String,
    bearer: String,
    principal: Principal,
}

impl Fixture {
    fn new(min: Option<Version>) -> Self {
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
        let (token_id, secret) =
            mint_agent_token(&*store, &user.id, "agent-1", REPO, 3600).unwrap();
        let bearer = secret.expose().to_owned();
        let digest = agent_token_digest(&bearer).unwrap();
        let principal = store.authenticate(&digest, unix_now()).unwrap().unwrap();
        let mut state = HubState::new(store, objects);
        if let Some(version) = min {
            state = state.with_min_client_version(version);
        }
        Self {
            _dir: dir,
            state,
            token_id,
            bearer,
            principal,
        }
    }
}

async fn send(
    state: &HubState,
    uri: &str,
    bearer: Option<&str>,
    extra_headers: &[(&str, HeaderValue)],
    body: Value,
) -> (StatusCode, HeaderMap, Value) {
    let mut app = router(state.clone());
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    for (name, value) in extra_headers {
        builder = builder.header(*name, value.clone());
    }
    let request = builder
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let response = app.call(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    let parsed = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, parsed)
}

#[test]
fn min_client_version_from_parses_plain_semver_and_never_echoes_invalid_values() {
    assert_eq!(min_client_version_from(&|_| None).unwrap(), None);
    for blank in ["", "   ", "\t\n "] {
        assert_eq!(
            min_client_version_from(&|name| {
                (name == MIN_CLIENT_VERSION_ENV).then(|| blank.to_owned())
            })
            .unwrap(),
            None
        );
    }
    assert_eq!(
        min_client_version_from(&|name| {
            (name == MIN_CLIENT_VERSION_ENV).then(|| "0.15.0".to_owned())
        })
        .unwrap(),
        Some(Version::new(0, 15, 0))
    );
    assert_eq!(
        min_client_version_from(&|name| {
            (name == MIN_CLIENT_VERSION_ENV).then(|| "  1.2.3\n".to_owned())
        })
        .unwrap(),
        Some(Version::new(1, 2, 3))
    );

    for invalid in [
        "v0.15.0",
        "0.15",
        "0.15.0-rc.1",
        "0.15.0+dev",
        "01.2.3",
        "secret-env-garbage-98765",
    ] {
        let err = min_client_version_from(&|name| {
            (name == MIN_CLIENT_VERSION_ENV).then(|| invalid.to_owned())
        })
        .unwrap_err();
        assert!(matches!(err, HubError::Invalid(_)), "{err:?}");
        let text = err.to_string();
        assert!(
            text.contains("AGENTSCM_MIN_CLIENT_VERSION must be a plain MAJOR.MINOR.PATCH version"),
            "{text}"
        );
        assert!(
            !text.contains(invalid),
            "error echoed raw env value {invalid}: {text}"
        );
    }

    assert_eq!(min_client_version_from_os(&|_| None).unwrap(), None);
    assert_eq!(
        min_client_version_from_os(&|name| {
            (name == MIN_CLIENT_VERSION_ENV).then(|| OsString::from("0.15.0"))
        })
        .unwrap(),
        Some(Version::new(0, 15, 0))
    );
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let non_unicode = OsString::from_vec(vec![0x30, 0xff, 0x31]);
        let err = min_client_version_from_os(&|name| {
            (name == MIN_CLIENT_VERSION_ENV).then(|| non_unicode.clone())
        })
        .unwrap_err();
        assert!(matches!(err, HubError::Invalid(_)), "{err:?}");
        assert!(
            err.to_string()
                .contains("AGENTSCM_MIN_CLIENT_VERSION must be a plain MAJOR.MINOR.PATCH version")
        );
    }
}

#[test]
fn check_client_version_enforces_semver_rules_and_keeps_messages_slash_free() {
    let disabled = Fixture::new(None);
    let mut bad_headers = HeaderMap::new();
    bad_headers.insert(CLI_VERSION_HEADER, HeaderValue::from_static("0.1.0"));
    bad_headers.append(
        CLI_VERSION_HEADER,
        HeaderValue::from_static("not-a-version"),
    );
    assert!(check_client_version(&disabled.state, &bad_headers).is_ok());

    let enabled = Fixture::new(Some(Version::new(0, 15, 0)));
    assert!(check_client_version(&enabled.state, &HeaderMap::new()).is_ok());

    let long_build = format!("0.15.0+commit.{}.sha256.{}", "a".repeat(40), "b".repeat(64));
    assert!(long_build.len() > 64 && long_build.len() <= MAX_CLI_VERSION_BYTES);
    for allowed in [
        "0.15.0",
        " 0.15.0 ",
        "0.15.0+abc.1",
        long_build.as_str(),
        "0.15.1",
        "0.15.1+build.9",
        "0.16.0",
        "1.0.0",
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(CLI_VERSION_HEADER, HeaderValue::from_str(allowed).unwrap());
        assert!(
            check_client_version(&enabled.state, &headers).is_ok(),
            "expected {allowed} to pass"
        );
    }

    let assert_refused = |headers: &HeaderMap, forbidden_echo: Option<&str>, expect_min: bool| {
        let Err(err) = check_client_version(&enabled.state, headers) else {
            panic!("expected 426 refusal");
        };
        assert_eq!(err.status(), StatusCode::UPGRADE_REQUIRED);
        assert_eq!(err.code(), "client_upgrade_required");
        let envelope = err.envelope();
        assert_eq!(envelope.code, "client_upgrade_required");
        assert_eq!(envelope.status, 426);
        assert!(!envelope.retryable);
        assert_eq!(envelope.recovery.action, RecoveryAction::UpdateClient);
        assert_eq!(
            envelope.recovery.command.as_deref(),
            Some("agentscm update")
        );
        assert!(
            envelope.message.contains("agentscm update"),
            "{}",
            envelope.message
        );
        if expect_min {
            assert!(envelope.message.contains("0.15.0"), "{}", envelope.message);
        }
        for ch in ['/', '\\', '~'] {
            assert!(
                !envelope.message.contains(ch),
                "message contains path-redacted char {ch:?}: {}",
                envelope.message
            );
            assert!(
                !envelope.render().contains(ch),
                "rendered envelope contains path-redacted char {ch:?}: {}",
                envelope.render()
            );
        }
        let sanitized = sanitize(&envelope.render());
        assert!(
            !sanitized.contains("[redacted]"),
            "sanitize redacted refusal text: {sanitized}"
        );
        assert!(sanitized.contains("agentscm update"), "{sanitized}");
        if let Some(forbidden) = forbidden_echo {
            assert!(
                !envelope.message.contains(forbidden),
                "message echoed caller value {forbidden:?}: {}",
                envelope.message
            );
        }
    };

    for older in [
        "0.14.9",
        "0.14.9+abc",
        "0.0.1",
        "0.15.0-rc.1",
        "0.15.0-alpha+build",
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(CLI_VERSION_HEADER, HeaderValue::from_str(older).unwrap());
        assert_refused(&headers, Some(older), true);
    }

    let oversized = format!("0.15.0+{}", "a".repeat(MAX_CLI_VERSION_BYTES));
    for malformed in [
        "",
        "   ",
        "v0.15.0",
        "0.15",
        "garbage-client-99",
        oversized.as_str(),
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(
            CLI_VERSION_HEADER,
            HeaderValue::from_str(malformed).unwrap(),
        );
        let forbidden = (!malformed.trim().is_empty()).then_some(malformed);
        assert_refused(&headers, forbidden, false);
    }

    let mut non_utf8 = HeaderMap::new();
    non_utf8.insert(
        CLI_VERSION_HEADER,
        HeaderValue::from_bytes(&[0x30, 0xff, 0x31]).unwrap(),
    );
    assert_refused(&non_utf8, None, false);

    let mut duplicate = HeaderMap::new();
    duplicate.insert(CLI_VERSION_HEADER, HeaderValue::from_static("0.15.0"));
    duplicate.append(CLI_VERSION_HEADER, HeaderValue::from_static("0.15.0"));
    assert_refused(&duplicate, None, false);
}

#[tokio::test]
async fn mcp_enforces_min_client_version_after_authentication_with_no_side_effects() {
    let off = Fixture::new(None);
    let on = Fixture::new(Some(Version::new(0, 15, 0)));
    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "claude-code", "version": "1.0.0" }
        }
    });
    let start_call = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "agentscm_start",
            "arguments": {
                "task": "Attempt work from outdated client",
                "session": "sess-old-mcp",
                "request_key": "old-mcp-key",
                "paths": ["src/lib.rs"]
            }
        }
    });
    let old_header = [(CLI_VERSION_HEADER, HeaderValue::from_static("0.14.0"))];

    // Unauthenticated + old header still gets 401 unauthorized (no version oracle).
    for token in [None, Some("bad-token-value")] {
        let (off_status, _, off_body) =
            send(&off.state, "/mcp", token, &old_header, init.clone()).await;
        let (on_status, _, on_body) =
            send(&on.state, "/mcp", token, &old_header, init.clone()).await;
        assert_eq!(on_status, StatusCode::UNAUTHORIZED);
        assert_eq!(on_status, off_status);
        assert_eq!(on_body["error"], "unauthorized");
        assert_eq!(on_body["error"], off_body["error"]);
    }

    // Authenticated + missing header succeeds (rollout compatibility + remote MCP).
    let (status, _, body) = send(&on.state, "/mcp", Some(&on.bearer), &[], init.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["result"]["protocolVersion"].is_string(), "{body}");

    // Authenticated + old header gets 426 client_upgrade_required with correlation ID and zero side effects.
    let (status, headers, body) = send(
        &on.state,
        "/mcp",
        Some(&on.bearer),
        &old_header,
        start_call.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::UPGRADE_REQUIRED);
    assert_eq!(body["error"], "client_upgrade_required");
    assert_eq!(body["retryable"], false);
    assert_eq!(body["recovery"]["action"], "update_client");
    assert_eq!(body["recovery"]["command"], "agentscm update");
    let header_ref = headers["x-agentscm-correlation-id"].to_str().unwrap();
    assert!(valid_correlation_id(header_ref), "{header_ref}");
    assert_eq!(body["correlation_id"], header_ref);
    let message = body["message"].as_str().unwrap();
    assert!(
        message.contains("0.15.0") && message.contains("agentscm update"),
        "{message}"
    );
    assert!(!message.contains(['/', '\\', '~']), "{message}");
    assert!(
        on.state
            .store
            .session_led_work(&on.token_id, "sess-old-mcp")
            .unwrap()
            .is_empty()
    );
    assert!(
        on.state
            .store
            .live_sessions(&on.principal, unix_now(), 16)
            .unwrap()
            .is_empty()
    );

    // Authenticated + >= min (including +build metadata) succeeds.
    for current in ["0.15.0", "0.15.0+git123", "0.16.0"] {
        let header = [(CLI_VERSION_HEADER, HeaderValue::from_str(current).unwrap())];
        let (status, _, body) =
            send(&on.state, "/mcp", Some(&on.bearer), &header, init.clone()).await;
        assert_eq!(status, StatusCode::OK, "{current}: {body}");
        assert!(body["result"]["protocolVersion"].is_string(), "{body}");
    }
    let current_header = [(CLI_VERSION_HEADER, HeaderValue::from_static("0.15.0"))];
    let (status, _, body) = send(
        &on.state,
        "/mcp",
        Some(&on.bearer),
        &current_header,
        start_call,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        on.state
            .store
            .session_led_work(&on.token_id, "sess-old-mcp")
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn hook_enforces_min_client_version_after_authentication_with_no_side_effects() {
    let off = Fixture::new(None);
    let on = Fixture::new(Some(Version::new(0, 15, 0)));
    let session_start = json!({
        "hook_event_name": "SessionStart",
        "session_id": "sess-hook-1"
    });
    let pre_edit = json!({
        "hook_event_name": "PreToolUse",
        "session_id": "sess-hook-1",
        "tool_name": "Edit",
        "tool_input": { "file_path": "src/lib.rs" }
    });
    let old_header = [(CLI_VERSION_HEADER, HeaderValue::from_static("0.14.0"))];

    // Unauthenticated + old header gets the exact same unauthorized response as policy off.
    for token in [None, Some("bad-token-value")] {
        let (off_status, _, off_body) = send(
            &off.state,
            "/v1/hub/hook/claude",
            token,
            &old_header,
            session_start.clone(),
        )
        .await;
        let (on_status, _, on_body) = send(
            &on.state,
            "/v1/hub/hook/claude",
            token,
            &old_header,
            session_start.clone(),
        )
        .await;
        assert_eq!(on_status, off_status);
        assert_eq!(on_status, StatusCode::OK);
        let off_ctx = off_body["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        let on_ctx = on_body["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(
            on_ctx.contains("The credential was not accepted"),
            "{on_ctx}"
        );
        assert!(
            !on_ctx.contains("0.15.0") && !on_ctx.contains("agentscm update"),
            "{on_ctx}"
        );
        assert_eq!(
            off_ctx.split("; ref ").next(),
            on_ctx.split("; ref ").next()
        );

        let auth_headers = [
            (CLI_VERSION_HEADER, HeaderValue::from_static("0.14.0")),
            (AUTH_STATUS_HEADER, HeaderValue::from_static("1")),
        ];
        let (off_auth_status, _, off_auth_body) = send(
            &off.state,
            "/v1/hub/hook/claude",
            token,
            &auth_headers,
            session_start.clone(),
        )
        .await;
        let (on_auth_status, _, on_auth_body) = send(
            &on.state,
            "/v1/hub/hook/claude",
            token,
            &auth_headers,
            session_start.clone(),
        )
        .await;
        assert_eq!(on_auth_status, StatusCode::UNAUTHORIZED);
        assert_eq!(on_auth_status, off_auth_status);
        assert_eq!(on_auth_body["error"], "unauthorized");
        assert_eq!(on_auth_body["error"], off_auth_body["error"]);
    }

    // repo_conflict falls through identically instead of acting as a version oracle.
    let conflict_headers = [
        (CLI_VERSION_HEADER, HeaderValue::from_static("0.14.0")),
        (REPO_HEADER, HeaderValue::from_static("acme/other")),
    ];
    let (conflict_status, _, conflict_body) = send(
        &on.state,
        "/v1/hub/hook/claude?repo=acme/widgets",
        Some(&on.bearer),
        &conflict_headers,
        session_start.clone(),
    )
    .await;
    assert_eq!(conflict_status, StatusCode::OK, "{conflict_body}");

    // Authenticated + old header gets 426 client_upgrade_required with zero store/session mutations.
    for payload in [&session_start, &pre_edit] {
        let (status, headers, body) = send(
            &on.state,
            "/v1/hub/hook/claude",
            Some(&on.bearer),
            &old_header,
            payload.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::UPGRADE_REQUIRED);
        assert_eq!(body["error"], "client_upgrade_required");
        assert_eq!(body["recovery"]["action"], "update_client");
        assert_eq!(body["recovery"]["command"], "agentscm update");
        let header_ref = headers["x-agentscm-correlation-id"].to_str().unwrap();
        assert!(valid_correlation_id(header_ref), "{header_ref}");
        assert_eq!(body["correlation_id"], header_ref);
    }
    assert!(
        on.state
            .store
            .live_sessions(&on.principal, unix_now(), 16)
            .unwrap()
            .is_empty()
    );

    // Authenticated + missing header succeeds.
    let (status, _, _) = send(
        &on.state,
        "/v1/hub/hook/claude",
        Some(&on.bearer),
        &[],
        json!({ "hook_event_name": "SessionStart", "session_id": "sess-no-header" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Authenticated + >= min succeeds and records session activity.
    let current_header = [(CLI_VERSION_HEADER, HeaderValue::from_static("0.15.0"))];
    let (status, _, _) = send(
        &on.state,
        "/v1/hub/hook/claude",
        Some(&on.bearer),
        &current_header,
        session_start,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let sessions = on
        .state
        .store
        .live_sessions(&on.principal, unix_now(), 16)
        .unwrap();
    assert!(
        sessions.iter().any(|s| s.session == "sess-hook-1"),
        "{sessions:?}"
    );
}

struct FlakyFirstAccess {
    calls: AtomicUsize,
    grants: Vec<Grant>,
}

impl Access for FlakyFirstAccess {
    fn grants(&self, _: &User) -> Result<Option<Vec<Grant>>> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(HubError::Unavailable("transient access check error".into()));
        }
        Ok(Some(self.grants.clone()))
    }
}

#[tokio::test]
async fn device_refusal_leaves_last_used_at_untouched_and_transient_auth_never_dispatches_hook() {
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
                user_id: 77,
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
    let connected = store
        .upsert_repository(&connection.id, "github.com", 101, REPO, None, None)
        .unwrap();
    let device_secret = generate_secret().unwrap();
    let device_bearer = device_secret.expose().to_owned();
    let digest = device_digest(&device_bearer).unwrap();
    let created_at = unix_now() - 2 * 60 * 60;
    store
        .insert_device(&user.id, "maya-laptop", &digest, None, None, created_at)
        .unwrap();

    struct FixedGrants(Vec<Grant>);
    impl Access for FixedGrants {
        fn grants(&self, _: &User) -> Result<Option<Vec<Grant>>> {
            Ok(Some(self.0.clone()))
        }
    }

    let grants = vec![Grant {
        repository: connected,
        level: Level::Contribute,
    }];
    let state = HubState::new(store.clone(), objects.clone())
        .with_access(Arc::new(FixedGrants(grants.clone())))
        .with_min_client_version(Version::new(0, 15, 0));

    let old_mcp_headers = [(CLI_VERSION_HEADER, HeaderValue::from_static("0.14.0"))];
    let (mcp_status, _, mcp_body) = send(
        &state,
        "/mcp",
        Some(&device_bearer),
        &old_mcp_headers,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "claude-code", "version": "1.0.0" }
            }
        }),
    )
    .await;
    assert_eq!(mcp_status, StatusCode::UPGRADE_REQUIRED, "{mcp_body}");
    assert_eq!(
        store.devices(Some(&user.id), unix_now()).unwrap()[0].last_used_at,
        Some(created_at),
        "refused POST /mcp must not update hub_devices.last_used_at"
    );

    let old_hook_headers = [
        (CLI_VERSION_HEADER, HeaderValue::from_static("0.14.0")),
        (REPO_HEADER, HeaderValue::from_static(REPO)),
    ];
    let (hook_status, _, hook_body) = send(
        &state,
        "/v1/hub/hook/claude",
        Some(&device_bearer),
        &old_hook_headers,
        json!({ "hook_event_name": "SessionStart", "session_id": "sess-dev-refused" }),
    )
    .await;
    assert_eq!(hook_status, StatusCode::UPGRADE_REQUIRED, "{hook_body}");
    assert_eq!(
        store.devices(Some(&user.id), unix_now()).unwrap()[0].last_used_at,
        Some(created_at),
        "refused POST /v1/hub/hook must not update hub_devices.last_used_at"
    );

    // Transient auth failure on initial version-gate check must not fall through into call.run
    // for a second auth attempt that could succeed and mutate Hub state.
    let (_agent_token_id, agent_secret) =
        mint_agent_token(&*store, &user.id, "agent-flaky", REPO, 3600).unwrap();
    let agent_bearer = agent_secret.expose().to_owned();
    let agent_principal = store
        .authenticate(&agent_token_digest(&agent_bearer).unwrap(), unix_now())
        .unwrap()
        .unwrap();
    let flaky = Arc::new(FlakyFirstAccess {
        calls: AtomicUsize::new(0),
        grants,
    });
    let flaky_state = HubState::new(store.clone(), objects)
        .with_access(flaky.clone())
        .with_min_client_version(Version::new(0, 15, 0));
    let (flaky_status, _, flaky_body) = send(
        &flaky_state,
        "/v1/hub/hook/claude",
        Some(&agent_bearer),
        &old_mcp_headers,
        json!({ "hook_event_name": "SessionStart", "session_id": "sess-flaky-old" }),
    )
    .await;
    assert_eq!(flaky_status, StatusCode::OK, "{flaky_body}");
    assert_eq!(
        flaky.calls.load(Ordering::SeqCst),
        1,
        "hook authenticated more than once after transient auth failure on outdated client"
    );
    assert!(
        store
            .live_sessions(&agent_principal, unix_now(), 16)
            .unwrap()
            .is_empty(),
        "transient auth failure allowed outdated hook client to mutate session state"
    );
}
