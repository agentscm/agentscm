use std::collections::HashMap;

use axum::http::header;

use super::{CSP, landing, page, routes};

#[test]
fn landing_page_ok_renders_styled_card_without_refusal_copy() {
    let html = page(&HashMap::new());
    assert!(html.contains("<meta name=\"viewport\""), "{html}");
    assert!(html.contains("<style>"), "{html}");
    assert!(html.contains("prefers-color-scheme:dark"), "{html}");
    assert!(html.contains("class=\"ok\""), "{html}");
    assert!(html.contains("<h1>Return to AgentSCM</h1>"), "{html}");
    assert!(
        html.contains("Return to your terminal or application for the sign-in result."),
        "{html}"
    );
    assert!(!html.contains("refused"), "{html}");
}

#[test]
fn landing_page_refused_renders_error_state_for_known_and_unknown_codes() {
    let cases = [
        ("login_denied", "You declined the sign-in at your forge"),
        ("not_allowed", "This Hub didn't let you in"),
        ("user_disabled", "Your account is turned off on this Hub"),
        (
            "permission_unavailable",
            "Your forge didn't answer the Hub's access check",
        ),
        ("made_up_code", "Sign-in didn't finish."),
        ("<script>alert(1)</script>", "Sign-in didn't finish."),
    ];
    for (code, expected) in cases {
        let params = HashMap::from([
            ("status".to_owned(), "refused".to_owned()),
            ("reason".to_owned(), code.to_owned()),
        ]);
        let html = page(&params);
        assert!(html.contains("class=\"err\""), "{code}: {html}");
        assert!(html.contains("<h1>Sign-in refused</h1>"), "{code}: {html}");
        assert!(html.contains(expected), "{code}: {html}");
        assert!(!html.contains("script"), "{code}: {html}");
        assert!(!html.contains("alert"), "{code}: {html}");
        assert!(!html.contains("made_up_code"), "{code}: {html}");
    }
}

#[tokio::test]
async fn landing_route_serves_styled_html_with_strict_headers() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, routes::<()>()).await.unwrap();
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let response = client
        .get(format!("{base}{}", landing()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/html; charset=utf-8"
    );
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(response.headers()[header::CONTENT_SECURITY_POLICY], CSP);
    assert_eq!(
        response.headers()[header::X_CONTENT_TYPE_OPTIONS],
        "nosniff"
    );
    assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
    let html = response.text().await.unwrap();
    assert!(html.contains("<style>"), "{html}");
    assert!(html.contains("<h1>Return to AgentSCM</h1>"), "{html}");
    server.abort();
}
