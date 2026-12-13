//! The minimal sign-in landing page a browser returns to after Hub authentication.
//!
//! A refused web sign-in arrives as `?status=refused&reason=<code>`. Anyone can forge that link,
//! so the page never reflects it: a known code selects one of the fixed sentences below, and any
//! other value gets the generic one.
use std::collections::HashMap;

use axum::Router;
use axum::extract::Query;
use axum::http::header;
use axum::routing::get;

/// The browser destination after sign-in.
pub const fn landing() -> &'static str {
    "/auth/complete/"
}

/// The sentence for a refusal code, or the generic one when the code is unknown.
fn refusal_sentence(code: &str) -> &'static str {
    match code {
        "login_denied" => {
            "You declined the sign-in at your forge, so nothing changed. Start signing in again to continue."
        }
        "not_allowed" => {
            "This Hub didn't let you in: its admins haven't allowed you, or you have no role on a repository connected to it. Ask a Hub admin or a repository owner."
        }
        "user_disabled" => {
            "Your account is turned off on this Hub. Ask a Hub admin to turn it back on."
        }
        "permission_unavailable" => {
            "Your forge didn't answer the Hub's access check, so nothing changed. Try again in a minute."
        }
        _ => "Sign-in didn't finish. Start signing in again.",
    }
}

pub(super) const STYLE: &str = "\
:root{\
--bg:#fafafc;--card:#fff;--ink:#1d1c28;--muted:#4f4e63;--line:#dddce6;\
--brand:#5947cc;--brand-bg:rgba(89,71,204,.10);\
--ok:#127a52;--ok-bg:#e7f6ef;--err:#c0391f;--err-bg:#fdeee9;\
--shadow:0 1px 2px rgba(29,28,40,.04),0 20px 40px -30px rgba(70,55,160,.24);\
color-scheme:light dark\
}\
@media(prefers-color-scheme:dark){\
:root{\
--bg:#111119;--card:#17171f;--ink:#ededf4;--muted:#babacb;--line:rgba(255,255,255,.12);\
--brand:#c6bbff;--brand-bg:rgba(198,187,255,.14);\
--ok:#6fdba6;--ok-bg:rgba(80,200,140,.14);--err:#ff9c84;--err-bg:rgba(255,122,92,.14);\
--shadow:0 0 0 1px rgba(255,255,255,.06),0 24px 48px -32px rgba(0,0,0,.9)\
}}\
*{box-sizing:border-box}\
html,body{margin:0;min-height:100%}\
body{\
min-height:100dvh;display:grid;place-items:center;padding:1.5rem;\
background:var(--bg);color:var(--ink);\
font:15px/1.6 system-ui,-apple-system,'Segoe UI',Roboto,sans-serif;\
-webkit-font-smoothing:antialiased;text-rendering:optimizeLegibility\
}\
main{\
width:min(100%,27rem);padding:2rem;border-radius:20px;\
background:var(--card);border:1px solid var(--line);box-shadow:var(--shadow)\
}\
.brand{margin:0 0 1.25rem;font-size:.8125rem;font-weight:600;letter-spacing:.02em;color:var(--brand)}\
.mark{\
width:2.75rem;height:2.75rem;border-radius:50%;display:grid;place-items:center;\
margin-bottom:1.125rem;font-size:1.25rem;font-weight:700;line-height:1\
}\
.ok .mark{background:var(--ok-bg);color:var(--ok)}\
.err .mark{background:var(--err-bg);color:var(--err)}\
h1{margin:0 0 .625rem;font-size:1.375rem;font-weight:600;letter-spacing:-.02em;line-height:1.25}\
p{margin:0;color:var(--muted)}";

pub(super) const CSP: &str =
    "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'none'";

fn card_html(state: &str, mark: &str, title: &str, extra_style: &str, body: &str) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <meta name=\"color-scheme\" content=\"light dark\">\
         <title>{title}</title><style>{STYLE}{extra_style}</style></head>\
         <body><main class=\"{state}\"><div class=\"brand\">AgentSCM</div>\
         <div class=\"mark\" aria-hidden=\"true\">{mark}</div>{body}</main></body></html>"
    )
}

pub(super) fn card_page(
    status: axum::http::StatusCode,
    state: &str,
    mark: &str,
    title: &str,
    extra_style: &str,
    body: &str,
) -> axum::response::Response {
    use axum::http::HeaderValue;
    use axum::response::{Html, IntoResponse};
    let html = card_html(state, mark, title, extra_style, body);
    let mut response = (status, Html(html)).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    super::http::preserve_html_page(&mut response);
    response
}

fn page(params: &HashMap<String, String>) -> String {
    let (state, mark, heading, body) = if params.get("status").map(String::as_str)
        == Some("refused")
    {
        let code = params.get("reason").map_or("", String::as_str);
        ("err", "!", "Sign-in refused", refusal_sentence(code))
    } else {
        (
            "ok",
            "&#x2713;",
            "Return to AgentSCM",
            "Return to your terminal or application for the sign-in result. You can close this window.",
        )
    };
    card_html(
        state,
        mark,
        "AgentSCM sign-in",
        "",
        &format!("<h1>{heading}</h1><p>{body}</p>"),
    )
}

pub fn routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new().route(
        "/auth/complete/",
        get(|Query(params): Query<HashMap<String, String>>| async move {
            (
                [
                    (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                    (header::CACHE_CONTROL, "no-store"),
                    (header::CONTENT_SECURITY_POLICY, CSP),
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                    (header::REFERRER_POLICY, "no-referrer"),
                ],
                page(&params),
            )
        }),
    )
}

#[cfg(test)]
#[path = "landing_test.rs"]
mod tests;
