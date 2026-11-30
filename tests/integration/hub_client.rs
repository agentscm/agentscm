//! End-to-end Hub tests that also exercise CLI or client behavior.
#[path = "../support/fake_github.rs"]
mod fake_github;
#[path = "common/hub_error_assert.rs"]
mod hub_error_assert;
#[cfg(unix)]
#[path = "common/hub_pg.rs"]
mod hub_pg;
#[path = "common/repository_scope.rs"]
mod repository_scope;
#[cfg(unix)]
#[path = "common/workspace_hub.rs"]
mod workspace_hub;

#[cfg(unix)]
mod client_replies;
#[cfg(unix)]
mod hub_change_record_http;
#[cfg(unix)]
mod hub_devices;
#[cfg(unix)]
mod hub_external_runs;
mod hub_hooks;
#[cfg(unix)]
mod hub_http;
#[cfg(unix)]
mod hub_insights_http;
mod hub_login;
#[cfg(unix)]
mod hub_promises;
#[cfg(unix)]
mod hub_publish;
#[cfg(unix)]
mod hub_standup_http;
#[cfg(unix)]
mod hub_sync;
#[cfg(unix)]
mod hub_ui;
#[cfg(unix)]
mod hub_workspace;
#[cfg(unix)]
mod hub_workspace_execution;
