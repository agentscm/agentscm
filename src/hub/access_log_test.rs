use super::{HubState, access_log, http, store, timeout_after};
use axum::{Router, extract::Request, middleware::from_fn, routing::get};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tower_service::Service;

type Lines = Arc<Mutex<Vec<String>>>;

fn state() -> (tempfile::TempDir, HubState) {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}", dir.path().join("hub.sqlite").display());
    let objects = Arc::new(crate::backend::LocalBackend::open(dir.path().join("o")).unwrap());
    (dir, HubState::new(store::open(&url).unwrap(), objects))
}

/// `routes` behind the access log with every request logged into the returned lines.
fn app(routes: Router<HubState>, state: HubState) -> (Router, Lines) {
    app_sampled(routes, state, 1)
}

fn app_sampled(routes: Router<HubState>, state: HubState, every: u64) -> (Router, Lines) {
    let lines: Lines = Arc::default();
    let sink = lines.clone();
    let app =
        routes
            .layer(from_fn(move |request, next| {
                let sink = sink.clone();
                async move {
                    access_log::run(request, next, &|l| sink.lock().unwrap().push(l), every).await
                }
            }))
            .with_state(state);
    (app, lines)
}

async fn get_status(app: &mut Router, uri: &str) -> u16 {
    let request = Request::get(uri)
        .header("authorization", "Bearer 0123456789abcdef0123456789abcdef")
        .body(axum::body::Body::empty())
        .unwrap();
    app.call(request).await.unwrap().status().as_u16()
}

#[tokio::test]
async fn one_request_logs_one_line_with_the_template_and_no_secrets() {
    let (_dir, state) = state();
    let (mut app, lines) = app(
        Router::new().route("/v1/hub/skill-workflows/{run_id}", get(|| async { "ok" })),
        state,
    );
    assert_eq!(
        get_status(
            &mut app,
            "/v1/hub/skill-workflows/sk_secretid?token=hunter2"
        )
        .await,
        200
    );
    let lines = lines.lock().unwrap();
    assert_eq!(lines.len(), 1, "{lines:?}");
    let line = &lines[0];
    for part in [
        "method=GET",
        "route=/v1/hub/skill-workflows/{run_id}",
        "status=200",
        " ms=",
        "ref=req_",
    ] {
        assert!(line.contains(part), "{line}");
    }
    for secret in ["sk_secretid", "hunter2", "0123456789abcdef", "token"] {
        assert!(!line.contains(secret), "{line}");
    }
}

#[tokio::test]
async fn an_unmatched_path_logs_a_dash_not_the_path() {
    let (_dir, state) = state();
    let (mut app, lines) = app(
        Router::new()
            .route("/v1/hub/whoami", get(|| async { "ok" }))
            .fallback(http::not_found),
        state,
    );
    assert_eq!(get_status(&mut app, "/secret-looking-path-abc").await, 404);
    let line = lines.lock().unwrap().remove(0);
    assert!(line.contains("route=- status=404"), "{line}");
    assert!(!line.contains("secret-looking"), "{line}");
}

#[tokio::test]
async fn a_slow_store_call_logs_its_pool_wait() {
    let (_dir, state) = state();
    let state = state
        .with_max_concurrent_store_calls(1)
        .unwrap()
        .with_store_wait_timeout(Duration::from_secs(5))
        .unwrap();
    let hold = state.clone();
    let (mut app, lines) = app(
        Router::new().route(
            "/v1/hub/skill-workflows",
            get(
                |axum::extract::State(s): axum::extract::State<HubState>| async move {
                    let _ = http::blocking(&s, || Ok(())).await;
                    "ok"
                },
            ),
        ),
        state,
    );
    // Hold the only permit for the whole request, past the assertion's threshold.
    let holder = tokio::spawn(async move {
        http::blocking(&hold, || {
            std::thread::sleep(Duration::from_millis(300));
            Ok(())
        })
        .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(get_status(&mut app, "/v1/hub/skill-workflows").await, 200);
    holder.await.unwrap().unwrap();
    let line = lines.lock().unwrap().remove(0);
    let wait: u64 = line
        .split("pool_wait_ms=")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .and_then(|n| n.parse().ok())
        .unwrap();
    assert!(wait >= 150, "{line}");
}

#[tokio::test]
async fn a_timeout_and_a_dropped_request_each_log_once() {
    let (_dir, state) = state();
    let slow = || async { tokio::time::sleep(Duration::from_secs(60)).await };
    let (mut app, lines) = app(
        Router::new()
            .route("/v1/hub/health", get(slow))
            .layer(from_fn(|r, n| {
                timeout_after(Duration::from_millis(20), r, n)
            }))
            .route("/health", get(slow)),
        state,
    );
    assert_eq!(get_status(&mut app, "/v1/hub/health").await, 408);
    let abandoned =
        tokio::time::timeout(Duration::from_millis(20), get_status(&mut app, "/health"));
    assert!(abandoned.await.is_err());
    let lines = lines.lock().unwrap();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[0].contains("route=/v1/hub/health status=408"),
        "{}",
        lines[0]
    );
    assert!(
        lines[1].contains("route=/health status=aborted"),
        "{}",
        lines[1]
    );
}

#[tokio::test]
async fn hub_error_lines_carry_the_route_only_inside_a_request() {
    let (_dir, state) = state();
    let seen: Lines = Arc::default();
    let sink = seen.clone();
    let (mut app, _) = app(
        Router::new().route(
            "/v1/hub/repos/{repo}/notices",
            get(move || {
                let sink = sink.clone();
                async move {
                    sink.lock().unwrap().push(access_log::error_suffix());
                    "ok"
                }
            }),
        ),
        state,
    );
    get_status(&mut app, "/v1/hub/repos/abc/notices").await;
    let inside = seen.lock().unwrap().remove(0);
    assert!(
        inside.starts_with(" route=/v1/hub/repos/{repo}/notices ms="),
        "{inside}"
    );
    assert_eq!(access_log::error_suffix(), "");
}

#[tokio::test]
async fn fast_successes_on_quiet_and_long_poll_routes_are_not_logged() {
    let (_dir, state) = state();
    let ok = || async { "ok" };
    let (mut app, lines) = app_sampled(
        Router::new()
            .route("/health", get(ok))
            .route("/v1/hub/standup/catchup", get(ok))
            .route("/v1/hub/whoami", get(ok)),
        state,
        u64::MAX,
    );
    for path in ["/health", "/v1/hub/standup/catchup", "/v1/hub/whoami"] {
        assert_eq!(get_status(&mut app, path).await, 200);
    }
    assert_eq!(get_status(&mut app, "/nowhere").await, 404);
    let lines = lines.lock().unwrap();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("status=404"), "{}", lines[0]);
}
