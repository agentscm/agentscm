//! The read-only page "AgentSCM on this computer", served at `/local/` by a Hub that listens on
//! a loopback address and is not `--public`. It holds no data and no credential: the page reads
//! the Hub's own routes with a read-only token that `agentscm hub page` puts in the link's
//! fragment, which a browser never sends to a server.
use std::net::SocketAddr;

use axum::Router;
use axum::extract::Path;
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::map_response;
use axum::response::{IntoResponse, Response};
use axum::routing::get;

use super::HubState;

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; style-src-attr 'unsafe-inline'; img-src 'self' data:; font-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// One embedded file by its name under `/local/` (the page itself is the empty name), or 404.
fn asset(file: &str) -> Response {
    let (kind, body): (&str, &[u8]) = match file {
        "" => (
            "text/html; charset=utf-8",
            include_bytes!("local_page/page.html"),
        ),
        "page.css" => (
            "text/css; charset=utf-8",
            include_bytes!("local_page/page.css"),
        ),
        "page.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("local_page/page.js"),
        ),
        "marks.json" => ("application/json", include_bytes!("local_page/marks.json")),
        "logo.png" => ("image/png", include_bytes!("local_page/logo.png")),
        "icon.png" => ("image/png", include_bytes!("local_page/icon.png")),
        "piggy.webp" => ("image/webp", include_bytes!("local_page/piggy.webp")),
        "onest.woff2" => ("font/woff2", include_bytes!("local_page/onest.woff2")),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    ([(header::CONTENT_TYPE, kind)], body).into_response()
}

/// `/local/` and its assets, or no routes at all (so every `/local` path is a 404) unless the
/// Hub listens on a loopback address and is not public.
pub fn routes_for(bind: SocketAddr, public: bool) -> Router<HubState> {
    if public || !bind.ip().is_loopback() {
        return Router::new();
    }
    Router::new()
        .route("/local/", get(|| async { asset("") }))
        // One route for every asset: the Hub's route count is held down on purpose.
        .route(
            "/local/{file}",
            get(|Path(file): Path<String>| async move { asset(&file) }),
        )
        .layer(map_response(|response: Response| async move {
            let mut response = response.into_response();
            let headers = response.headers_mut();
            for (name, value) in [
                (header::CONTENT_SECURITY_POLICY, CSP),
                (header::CACHE_CONTROL, "no-store"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                (header::REFERRER_POLICY, "no-referrer"),
            ] {
                headers.insert(name, HeaderValue::from_static(value));
            }
            response
        }))
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use axum::Router;
    use reqwest::Method;
    use serde_json::json;
    use tempfile::TempDir;

    use super::{CSP, routes_for};
    use crate::backend::LocalBackend;
    use crate::hub::store::{self, ForgeIdentity, mint_local_web_read_token};
    use crate::hub::{HubState, router_with};

    /// A Hub over a scratch database serving `extra`, and the token of a local person.
    async fn hub(extra: Router<HubState>) -> (String, String, TempDir) {
        let dir = TempDir::new().unwrap();
        let database = format!("sqlite://{}", dir.path().join("hub.sqlite").display());
        let store = tokio::task::spawn_blocking(move || store::open(&database))
            .await
            .unwrap()
            .unwrap();
        let owner = store
            .upsert_user(
                &ForgeIdentity {
                    provider: "github".into(),
                    host: store::LOCAL_HOST.into(),
                    user_id: 1,
                },
                "maya",
            )
            .unwrap();
        let (_, secret, _) =
            mint_local_web_read_token(&*store, &owner.id, "acme/widgets", 3600).unwrap();
        let state = HubState::new(
            store,
            Arc::new(LocalBackend::open(dir.path().join("objects")).unwrap()),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = router_with(state, extra);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, secret.expose().to_owned(), dir)
    }

    fn client() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_page_is_served_only_on_a_loopback_hub_that_is_not_public() {
        let bind = |text: &str| text.parse::<SocketAddr>().unwrap();
        let (base, _, _dir) = hub(routes_for(bind("127.0.0.1:7332"), false)).await;
        let page = client().get(format!("{base}/local/")).send().await.unwrap();
        assert_eq!(page.status(), 200);
        let headers = page.headers();
        assert_eq!(headers["content-security-policy"], CSP);
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(headers["x-content-type-options"], "nosniff");
        assert_eq!(headers["referrer-policy"], "no-referrer");
        let text = page.text().await.unwrap();
        assert!(text.contains("/local/page.js") && !text.contains("<script>"));
        for path in [
            "page.css",
            "page.js",
            "marks.json",
            "logo.png",
            "piggy.webp",
            "onest.woff2",
        ] {
            let asset = client()
                .get(format!("{base}/local/{path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(asset.status(), 200, "{path}");
            assert_eq!(asset.headers()["cache-control"], "no-store", "{path}");
        }
        // Not served when public, or on a non-loopback address.
        for (address, public) in [
            ("127.0.0.1:7332", true),
            ("0.0.0.0:7332", true),
            ("192.0.2.1:7332", false),
        ] {
            let (base, _, _dir) = hub(routes_for(bind(address), public)).await;
            for path in ["/local/", "/local/page.js", "/local"] {
                let status = client()
                    .get(format!("{base}{path}"))
                    .send()
                    .await
                    .unwrap()
                    .status();
                assert_eq!(status, 404, "{address} public={public} {path}");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_page_token_reads_a_standup_route_and_is_refused_on_a_write() {
        let (base, token, _dir) = hub(Router::new()).await;
        let read = client()
            .get(format!("{base}/v1/hub/standup/work"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(read.status(), 200);
        let write = client()
            .request(Method::POST, format!("{base}/v1/hub/standup/checkpoint"))
            .bearer_auth(&token)
            .header("content-type", "application/json")
            .body(json!({}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(write.status(), 403);
        let body: serde_json::Value = serde_json::from_str(&write.text().await.unwrap()).unwrap();
        assert_eq!(body["error"], "read_only");
    }
}
