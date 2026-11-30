//! Native source storage, authority and workflow qualification.
#![cfg_attr(not(unix), allow(dead_code))]

#[path = "../crates/native/src/context.rs"]
pub mod context;
#[path = "../crates/native/src/error.rs"]
pub mod error;
#[path = "../crates/native/src/error_envelope.rs"]
pub mod error_envelope;
#[path = "../crates/native/src/model.rs"]
pub mod model;
pub use error::{Error, Result};
#[path = "../crates/native/src/access.rs"]
pub mod access;
#[path = "../crates/native/src/change_record.rs"]
pub mod change_record;
#[path = "../crates/native/src/git_path_profile.rs"]
pub mod git_path_profile;
#[path = "../crates/native/src/lease.rs"]
pub mod lease;
#[path = "../crates/native/src/store.rs"]
pub mod store;
#[path = "../crates/native/src/sync.rs"]
pub mod sync;

pub mod authority;
pub mod checks;
pub mod evidence;
pub mod execution;
pub mod policy;
pub mod reviewer;
pub mod skill_bundle;
pub mod skill_workflow;

pub(crate) mod local_recovery {
    #[cfg(unix)]
    pub use crate::access::create_private_directory;
    pub use crate::access::{AccessGuard, check_before_create};
    #[cfg(test)]
    pub use agentscm_hub::local_recovery::{activate, backup, restore, verify};
}
