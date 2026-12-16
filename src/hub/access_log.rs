//! One log line per notable request, and per-route latency for the health reply.
//!
//! The line carries the route template (never the raw path), status, duration and how much of it
//! went to the blocking store pool. It has no query, header or body. Failed, timed-out, aborted
//! and slow requests always log; fast successes are sampled. All thresholds are constants.

use super::{HubState, error_envelope, session::percentile};
use axum::{
    extract::{MatchedPath, Request},
    middleware::Next,
    response::Response,
};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

const SAMPLE_EVERY: u64 = 100;
const SLOW: Duration = Duration::from_secs(1);
const WINDOW: usize = 256;
const TOP_ROUTES: usize = 10;
/// Polled by load balancers: a fast success is never logged.
const QUIET: [&str; 2] = ["/health", "/v1/hub/health"];
/// Held open on purpose (up to 25 s): never "slow", and kept out of the latency window.
const LONG_POLL: [&str; 4] = [
    "/v1/hub/repos/{repo}/notices",
    "/v1/hub/permission/poll",
    "/v1/hub/standup/catchup",
    "/v1/hub/standup/inbox",
];

static SEQ: AtomicU64 = AtomicU64::new(0);
static REFUSED_BUSY: AtomicU64 = AtomicU64::new(0);
/// Milliseconds of the last `WINDOW` requests per route template.
static ROUTES: Mutex<BTreeMap<String, VecDeque<u32>>> = Mutex::new(BTreeMap::new());

pub(super) struct RequestCtx {
    route: String,
    started: Instant,
    pool_wait_us: AtomicU64,
    pool_run_us: AtomicU64,
}

impl RequestCtx {
    /// Time this request's store call spent waiting for a permit and a thread, and running.
    pub(super) fn add_pool(&self, wait: Duration, run: Duration) {
        self.pool_wait_us
            .fetch_add(wait.as_micros() as u64, Ordering::Relaxed);
        self.pool_run_us
            .fetch_add(run.as_micros() as u64, Ordering::Relaxed);
    }
}

tokio::task_local! {
    static REQUEST: Arc<RequestCtx>;
}

/// The request this task is serving; `None` in a background task.
pub(super) fn current() -> Option<Arc<RequestCtx>> {
    REQUEST.try_with(Arc::clone).ok()
}

/// A store call was refused because the pool was saturated.
pub(super) fn count_refused() {
    REFUSED_BUSY.fetch_add(1, Ordering::Relaxed);
}

/// ` route=… ms=…` for a `hub error` line raised while serving a request; empty otherwise.
pub(super) fn error_suffix() -> String {
    current().map_or_else(String::new, |c| {
        format!(" route={} ms={}", c.route, c.started.elapsed().as_millis())
    })
}

pub(super) async fn access_log(request: Request, next: Next) -> Response {
    run(request, next, &|line| eprintln!("{line}"), SAMPLE_EVERY).await
}

pub(super) async fn run(
    request: Request,
    next: Next,
    emit: &(dyn Fn(String) + Sync),
    every: u64,
) -> Response {
    let method = match request.method().as_str() {
        m @ ("GET" | "POST" | "PUT" | "DELETE" | "PATCH" | "HEAD" | "OPTIONS") => m.to_owned(),
        _ => "OTHER".to_owned(),
    };
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or("-", MatchedPath::as_str)
        .to_owned();
    let ctx = Arc::new(RequestCtx {
        route,
        started: Instant::now(),
        pool_wait_us: AtomicU64::new(0),
        pool_run_us: AtomicU64::new(0),
    });
    let mut guard = Guard {
        ctx: ctx.clone(),
        method,
        emit,
        every,
        done: false,
    };
    let response = REQUEST.scope(ctx, next.run(request)).await;
    guard.done = true;
    let reference = response
        .headers()
        .get("x-agentscm-correlation-id")
        .and_then(|v| v.to_str().ok())
        .filter(|v| error_envelope::valid_correlation_id(v))
        .map(str::to_owned);
    guard.finish(Some(response.status().as_u16()), reference);
    response
}

/// Logs `status=aborted` if the request future is dropped (the client went away) before a response.
struct Guard<'a> {
    ctx: Arc<RequestCtx>,
    method: String,
    emit: &'a (dyn Fn(String) + Sync),
    every: u64,
    done: bool,
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.finish(None, None);
        }
    }
}

impl Guard<'_> {
    fn finish(&self, status: Option<u16>, reference: Option<String>) {
        let elapsed = self.ctx.started.elapsed();
        let long_poll = LONG_POLL.contains(&self.ctx.route.as_str());
        if !long_poll {
            record(
                &self.ctx.route,
                u32::try_from(elapsed.as_millis()).unwrap_or(u32::MAX),
            );
        }
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let quiet = QUIET.contains(&self.ctx.route.as_str());
        let log = match status {
            None => true,
            Some(code) if code >= 400 => true,
            Some(_) => {
                !quiet && ((elapsed >= SLOW && !long_poll) || (seq + 1).is_multiple_of(self.every))
            }
        };
        if log {
            let load = |a: &AtomicU64| a.load(Ordering::Relaxed) / 1000;
            (self.emit)(format!(
                "hub access: method={} route={} status={} ms={} pool_wait_ms={} pool_run_ms={} ref={}",
                self.method,
                self.ctx.route,
                status.map_or("aborted".to_owned(), |s| s.to_string()),
                elapsed.as_millis(),
                load(&self.ctx.pool_wait_us),
                load(&self.ctx.pool_run_us),
                reference.unwrap_or_else(|| format!("req_{seq}")),
            ));
        }
    }
}

fn record(route: &str, ms: u32) {
    let mut routes = ROUTES.lock().unwrap_or_else(|p| p.into_inner());
    let times = match routes.get_mut(route) {
        Some(times) => times,
        None => routes.entry(route.to_owned()).or_default(),
    };
    if times.len() == WINDOW {
        times.pop_front();
    }
    times.push_back(ms);
}

/// The health reply's `requests` object: pool saturation and the slowest routes by p95.
pub(super) fn summary(state: &HubState) -> Value {
    let mut rows: Vec<(String, u32, u32, usize)> = ROUTES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .map(|(route, times)| {
            let mut sorted: Vec<u32> = times.iter().copied().collect();
            sorted.sort_unstable();
            (
                route.clone(),
                percentile(&sorted, 50),
                percentile(&sorted, 95),
                sorted.len(),
            )
        })
        .collect();
    rows.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    let routes: Map<String, Value> = rows
        .into_iter()
        .take(TOP_ROUTES)
        .map(|(route, p50, p95, count)| {
            (route, json!({"p50_ms": p50, "p95_ms": p95, "count": count}))
        })
        .collect();
    json!({"routes": routes, "pool": {"limit": state.permit_limit,
        "in_use": state.permit_limit.saturating_sub(state.permits.available_permits()),
        "refused_busy": REFUSED_BUSY.load(Ordering::Relaxed)}})
}
