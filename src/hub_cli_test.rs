use std::sync::Arc;

use agentscm::backend::LocalBackend;
use agentscm::hub::HubState;
use agentscm::hub::access::{Access, Grant};
use agentscm::hub::login::{sign_in_handoff, valid_cli_challenge};
use agentscm::hub::store::{ForgeIdentity, User, open as open_store};
use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::*;

struct AllowAll(bool);

impl Access for AllowAll {
    fn grants(&self, _person: &User) -> agentscm::hub::Result<Option<Vec<Grant>>> {
        Ok(self.0.then(Vec::new))
    }
}

async fn spawn_mock_router(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn empty_providers_with_account_endpoint_routes_external_browser_login() {
    let base = spawn_mock_router(
        Router::new()
            .route(
                "/v1/hub/login",
                get(|| async { axum::Json(json!({"providers": [], "browser_only": []})) }),
            )
            .route(
                "/v1/hub/login/account",
                get(|| async { StatusCode::BAD_REQUEST }),
            ),
    )
    .await;

    let client = forge_http::client().unwrap();
    assert!(!hub_has_no_signin_provider(&client, &base).await);
    assert_eq!(
        resolve_login_endpoint(&base, None).await.unwrap(),
        LoginEndpoint::Browser("/v1/hub/login/account".into())
    );
    assert_eq!(
        classify_provider_login(&client, &base, "github").await,
        (false, Some("/v1/hub/login/account".into()))
    );
}

#[tokio::test]
async fn browser_login_path_in_login_reply_is_honored_when_valid() {
    let custom = spawn_mock_router(Router::new().route(
        "/v1/hub/login",
        get(|| async {
            axum::Json(json!({
                "providers": [],
                "browser_only": [],
                "browser_login_path": "/v1/hub/login/external"
            }))
        }),
    ))
    .await;
    let client = forge_http::client().unwrap();
    assert!(!hub_has_no_signin_provider(&client, &custom).await);
    assert_eq!(
        resolve_login_endpoint(&custom, None).await.unwrap(),
        LoginEndpoint::Browser("/v1/hub/login/external".into())
    );

    // Unsafe browser_login_path values are ignored rather than opened.
    assert!(valid_login_path("/v1/hub/login/account"));
    for bad in [
        "//evil.example/v1/hub/login/account",
        "/other/path",
        "/v1/hub/login/account?next=//evil",
        "/v1/hub/login/account#frag",
        "/v1/hub/login/account\\x",
        "/v1/hub/login/account extra",
    ] {
        assert!(!valid_login_path(bad), "{bad}");
    }
}

#[tokio::test]
async fn empty_providers_without_account_endpoint_stays_local_only() {
    let base = spawn_mock_router(
        Router::new()
            .route(
                "/v1/hub/login",
                get(|| async { axum::Json(json!({"providers": [], "browser_only": []})) }),
            )
            .route(
                "/v1/hub/login/account",
                get(|| async { StatusCode::NOT_FOUND }),
            ),
    )
    .await;

    let client = forge_http::client().unwrap();
    assert!(hub_has_no_signin_provider(&client, &base).await);
    let err = resolve_login_endpoint(&base, None).await.unwrap_err();
    assert!(
        err.to_string()
            .contains("this Hub has no sign-in provider configured"),
        "{err}"
    );
    assert_eq!(
        classify_provider_login(&client, &base, "github").await,
        (false, None)
    );
}

#[tokio::test]
async fn device_flow_is_rejected_for_external_browser_login_hub() {
    let base = spawn_mock_router(Router::new().route(
        "/v1/hub/login",
        get(|| async {
            axum::Json(json!({
                "providers": [],
                "browser_login_path": "/v1/hub/login/account"
            }))
        }),
    ))
    .await;
    let err = sign_in_endpoint(
        &base,
        LoginEndpoint::Browser("/v1/hub/login/account".into()),
        None,
        SignIn::Device,
        false,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("without `--device`"), "{err}");
}

#[test]
fn save_session_defaults_auto_connect_on_unless_opted_out() {
    let dir = tempfile::tempdir().unwrap();
    let files = SessionFiles {
        current: dir.path().join("hub-sessions.json"),
        legacy: dir.path().join("hub-session.json"),
        lock: dir.path().join("hub-sessions.lock"),
    };

    // New Hub login without --no-auto-connect defaults auto_connect to Some(true).
    let hub_default = "https://default.example";
    let mut first = checked_session(hub_default, "sec-1", None).unwrap();
    first.auto_connect = Some(true);
    save_session_preserving_opt_out(&files, first, false).unwrap();
    let saved = load_sessions_from(&files).unwrap().unwrap();
    assert_eq!(saved.sessions[0].auto_connect, Some(true));

    // Explicit --no-auto-connect records Some(false) and wins over prior Some(true).
    let mut opt_out = checked_session(hub_default, "sec-2", None).unwrap();
    opt_out.auto_connect = Some(false);
    save_session_preserving_opt_out(&files, opt_out, true).unwrap();
    let saved = load_sessions_from(&files).unwrap().unwrap();
    assert_eq!(saved.sessions[0].auto_connect, Some(false));

    // Subsequent login without --no-auto-connect preserves prior Some(false).
    let mut relogin = checked_session(hub_default, "sec-3", None).unwrap();
    relogin.auto_connect = Some(true);
    save_session_preserving_opt_out(&files, relogin, false).unwrap();
    let saved = load_sessions_from(&files).unwrap().unwrap();
    assert_eq!(saved.sessions[0].auto_connect, Some(false));

    // Legacy saved session with auto_connect: None upgrades to Some(true) on next login.
    let hub_legacy = "https://legacy.example";
    save_session_to(&files, checked_session(hub_legacy, "old", None).unwrap()).unwrap();
    let mut upgraded = checked_session(hub_legacy, "new", None).unwrap();
    upgraded.auto_connect = Some(true);
    save_session_preserving_opt_out(&files, upgraded, false).unwrap();
    let saved = load_sessions_from(&files).unwrap().unwrap();
    let entry = saved
        .sessions
        .iter()
        .find(|entry| entry.hub == hub_legacy)
        .unwrap();
    assert_eq!(entry.auto_connect, Some(true));
}

#[tokio::test]
async fn sign_in_handoff_validates_inputs_and_exchanges_for_session_and_device() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_store(&format!(
        "sqlite://{}",
        dir.path().join("hub.sqlite").display()
    ))
    .unwrap();
    let objects = Arc::new(LocalBackend::open(dir.path().join("objects")).unwrap());
    let state = HubState::new(store, objects).with_access(Arc::new(AllowAll(true)));
    let hub_url = spawn_mock_router(agentscm::hub::router(state.clone())).await;

    let verifier = "b".repeat(64);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    assert!(valid_cli_challenge(&challenge));
    assert!(!valid_cli_challenge("too-short"));

    let identity = ForgeIdentity {
        provider: "github".into(),
        host: "github.com".into(),
        user_id: 99,
    };
    assert!(
        sign_in_handoff(
            &state,
            identity.clone(),
            "alice".into(),
            None,
            80,
            challenge.clone()
        )
        .await
        .is_err()
    );
    assert!(
        sign_in_handoff(
            &state,
            identity.clone(),
            "alice".into(),
            None,
            45123,
            "bad".into()
        )
        .await
        .is_err()
    );

    let Ok(callback) = sign_in_handoff(
        &state,
        identity,
        "alice".into(),
        Some("Alice".into()),
        45123,
        challenge,
    )
    .await
    else {
        panic!("sign_in_handoff unexpectedly failed");
    };
    let parsed = reqwest::Url::parse(&callback).unwrap();
    let code = parsed
        .query_pairs()
        .find(|(k, _)| k == "code")
        .unwrap()
        .1
        .into_owned();

    let client = forge_http::client().unwrap();
    let res = client
        .post(format!("{hub_url}/v1/hub/login/exchange"))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(json!({"code": code, "verifier": verifier, "device": {"name": "box"}}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let reply: Value = serde_json::from_str(&res.text().await.unwrap()).unwrap();
    assert_eq!(reply["user"]["login"], "alice");
    assert!(reply["device"]["id"].as_str().unwrap().starts_with("dev_"));
}
