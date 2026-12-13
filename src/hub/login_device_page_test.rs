use axum::body::to_bytes;
use axum::http::{StatusCode, header};

use super::{DevicePageKind, device_page};

#[tokio::test]
async fn device_page_shares_landing_style_and_preserves_security_headers() {
    let cases = [
        (
            StatusCode::OK,
            DevicePageKind::Ok,
            "ok",
            "Signed in",
            "<h1>Signed in</h1><p>You can close this tab and return to your terminal.</p>",
        ),
        (
            StatusCode::FORBIDDEN,
            DevicePageKind::Err,
            "err",
            "Sign-in refused",
            "<h1>Sign-in refused</h1><p>Access denied.</p><p>You can close this tab and return to your terminal.</p>",
        ),
        (
            StatusCode::BAD_REQUEST,
            DevicePageKind::Err,
            "err",
            "Sign-in code expired",
            "<h1>Sign-in code expired</h1><p>This sign-in code is invalid or expired. Start <code>agentscm hub login</code> again in your terminal.</p>",
        ),
        (
            StatusCode::OK,
            DevicePageKind::Confirm,
            "confirm",
            "Confirm terminal sign-in",
            "<h1>Confirm terminal sign-in</h1><p>Verify that your terminal shows this code:</p><p><code class=\"code\">ABCD-EFGH</code></p><p><a class=\"button\" href=\"/v1/hub/login/github?device_code=ABCD-EFGH&confirm=1\">Continue with GitHub</a></p>",
        ),
    ];

    for (status, kind, expected_class, title, body) in cases {
        let response = device_page(status, kind, title, body);
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
        assert_eq!(
            response.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff"
        );
        assert_eq!(
            response.headers()[header::CONTENT_SECURITY_POLICY],
            crate::hub::landing::CSP
        );

        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let html = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(
            html.contains("<meta name=\"color-scheme\" content=\"light dark\">"),
            "{title}: {html}"
        );
        assert!(html.contains(crate::hub::landing::STYLE), "{title}: {html}");
        assert!(
            html.contains(&format!("<main class=\"{expected_class}\">")),
            "{title}: {html}"
        );
        assert!(
            html.contains("<div class=\"brand\">AgentSCM</div>"),
            "{title}: {html}"
        );
        assert!(
            html.contains("<div class=\"mark\" aria-hidden=\"true\">"),
            "{title}: {html}"
        );
        assert!(html.contains(body), "{title}: {html}");
        assert!(!html.contains("<script"), "{title}: {html}");
        assert!(!html.contains("<img"), "{title}: {html}");
        assert!(!html.contains("@import"), "{title}: {html}");
        assert!(!html.contains("http://"), "{title}: {html}");
        assert!(!html.contains("https://"), "{title}: {html}");
    }
}

#[tokio::test]
async fn router_preserves_400_device_page_html_through_envelope_middleware() {
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let store = crate::hub::store::open(&format!(
        "sqlite://{}",
        dir.path().join("hub.sqlite").display()
    ))
    .unwrap();
    let objects = Arc::new(crate::backend::LocalBackend::open(dir.path().join("objects")).unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let login = super::Login::new(
        super::LoginConfig::from_lookup(&base, |key| match key {
            "AGENTSCM_GITHUB_CLIENT_ID" => Some("Iv1.synthetic".into()),
            "AGENTSCM_GITHUB_CLIENT_SECRET" => Some("synthetic-secret".into()),
            _ => None,
        })
        .unwrap(),
    )
    .unwrap();
    let app = crate::hub::router(crate::hub::HubState::new(store, objects).with_login(login));
    let server = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let response = client
        .get(format!("{base}/v1/hub/login/github?device_code=AAAA-BBBB"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/html; charset=utf-8"
    );
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        response.headers()[header::CONTENT_SECURITY_POLICY],
        crate::hub::landing::CSP
    );
    let html = response.text().await.unwrap();
    assert!(html.contains(crate::hub::landing::STYLE), "{html}");
    assert!(html.contains("<h1>Sign-in code expired</h1>"), "{html}");
    server.abort();
}
