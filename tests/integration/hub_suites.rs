//! Integration suites that exercise the Hub without launching the CLI.
extern crate agentscm_hub as agentscm;

#[path = "../support/fake_github.rs"]
mod fake_github;
#[path = "../support/fake_gitlab.rs"]
mod fake_gitlab;
#[cfg_attr(not(unix), allow(dead_code))] // Windows suites use only the structured-error assertions.
#[path = "common/hub_error_assert.rs"]
mod hub_error_assert;
#[path = "common/hub_pg.rs"]
mod hub_pg;
#[path = "common/repository_scope.rs"]
mod repository_scope;

#[cfg(unix)]
mod hub_app_prompts;
#[cfg(unix)]
mod hub_capacity;
#[cfg(unix)]
mod hub_catchup;
#[cfg(unix)]
mod hub_catchup_preflight;
#[cfg(unix)]
mod hub_catchup_startup;
#[cfg(unix)]
mod hub_change_record;
#[cfg(unix)]
mod hub_change_record_migration;
#[cfg(unix)]
mod hub_context_source;
#[cfg(unix)]
mod hub_coordination;
#[cfg(unix)]
mod hub_digest;
mod hub_duplicate_starts;
#[cfg(unix)]
mod hub_forge_check;
mod hub_gitlab;
#[cfg(unix)]
mod hub_gitlab_forge_check;
#[cfg(unix)]
mod hub_gitlab_publish;
#[cfg(unix)]
mod hub_handoffs;
#[cfg(unix)]
mod hub_insights_store;
mod hub_intents;
mod hub_leases;
mod hub_mcp;
mod hub_memory;
#[cfg(unix)]
mod hub_merge_queue;
#[cfg(unix)]
mod hub_merged_release;
#[cfg(unix)]
mod hub_narrative;
mod hub_notice_delivery;
mod hub_planned_issues;
#[cfg(unix)]
mod hub_publication_store;
#[cfg(unix)]
mod hub_read_only;
mod hub_recovery;
mod hub_refusal_outcomes;
mod hub_reply_budget;
mod hub_session_end;
mod hub_session_privacy;
mod hub_session_tree;
mod hub_sessions;
#[cfg(unix)]
mod hub_skill_workflow;
#[cfg(unix)]
mod hub_skills;
#[cfg(unix)]
mod hub_store_conformance;
mod hub_store_model;
#[cfg(unix)]
mod hub_work;
#[cfg(unix)]
mod hub_work_auto_compaction;
#[cfg(unix)]
mod hub_work_intent;
#[cfg(unix)]
mod hub_work_reconcile;
#[cfg(unix)]
mod hub_workflow;
