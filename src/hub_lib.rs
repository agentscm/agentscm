//! The library API is internal and unstable; the supported interface is the `agentscm` CLI and HTTP API.
// The native workspace is Unix-only, which leaves some of its supporting code unused on Windows.
#![cfg_attr(not(unix), allow(dead_code))]

/// The commit this program was built from, or empty when the build knew none (see build.rs).
pub const BUILD_COMMIT: &str = env!("AGENTSCM_BUILD_COMMIT");

pub mod ast_merge;
#[cfg(unix)]
pub mod attached_worktree;
pub use agentscm_native::authority;
pub mod autopsy;
pub mod backend;
pub mod backend_s3;
pub mod candidate;
#[cfg(unix)]
pub mod change_capture;
pub mod change_record;
pub use agentscm_native::checks;
pub mod civil;
pub mod clients;
pub use agentscm_native::context;
#[cfg(unix)]
pub mod continuation;
#[cfg(unix)]
pub mod continuity;
pub use agentscm_native::error;
pub use agentscm_native::evidence;
pub use agentscm_native::execution;
#[cfg(unix)]
pub mod git_collisions;
#[cfg(unix)]
pub mod git_export;
use agentscm_native::git_path_profile;
#[cfg(unix)]
pub mod git_reconcile;
#[cfg(unix)]
pub mod git_snapshot;
pub mod guided_service;
pub mod history;
pub(crate) mod hmac;
pub mod hook_relay;
#[doc(hidden)]
pub mod http_listener;
pub mod hub;
pub mod known_secrets;
pub mod savings_guesses;
#[doc(hidden)]
pub use agentscm_native::lease;
pub mod local_ci;
pub mod local_recovery;
pub mod merge;
pub use agentscm_native::model;
#[cfg(unix)]
pub mod operating_policy;
pub use agentscm_native::policy;
pub mod redact;
#[cfg(unix)]
pub mod repo_explorer;
pub mod secret_files;
pub use agentscm_native::reviewer;
pub use agentscm_native::store;
pub use agentscm_native::sync;
pub mod team;
pub mod third_party;
#[cfg(unix)]
pub mod workspace;
#[cfg(unix)]
pub mod workspace_timeline_service;
pub use error::{Error, Result};

pub mod forge;
#[cfg(unix)]
pub mod intent_review_host;

#[cfg(unix)]
pub(crate) use agentscm_native::skill_bundle;
pub use agentscm_native::skill_workflow;
pub mod skill_workflow_service;
#[cfg(unix)]
pub mod workflow_library;
