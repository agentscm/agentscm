//! Per-repository weekly collisions, resolution outcomes, fix cost, and finish checks.
//!
//! Projects existing `ValueFacts` (`works`, `observations`, `usage`, `handoffs`) into weekly
//! buckets without adding any new Hub table, `Store` trait method, or HTTP route.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::insights::{AttemptPhase, UsageMeasurementScope};
use super::value_metrics::{StoredValueObservation, ValueFacts, ValueUsage};
use super::work::{WorkItem, WorkState};

/// Seconds in one week (7 * 86,400).
const WEEK_SECS: i64 = 604_800;
/// Unix epoch (1970-01-01) was a Thursday; Monday 00:00 UTC is offset by 3 days (259,200 s).
const THURSDAY_OFFSET_SECS: i64 = 259_200;
/// Upper bound on drill-down IDs retained per weekly bucket to keep responses bounded.
const MAX_EVENT_IDS: usize = 50;

/// Truncate a Unix timestamp (seconds) to Monday 00:00:00 UTC of its ISO week.
pub fn week_start_utc(unix_secs: i64) -> i64 {
    let shifted = unix_secs.saturating_add(THURSDAY_OFFSET_SECS);
    let week = shifted.div_euclid(WEEK_SECS);
    week.saturating_mul(WEEK_SECS)
        .saturating_sub(THURSDAY_OFFSET_SECS)
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct WeeklyRehearsalCounts {
    pub clean: usize,
    pub text_conflict: usize,
    pub check_failed: usize,
    pub same_tool_collisions: usize,
    pub different_tool_collisions: usize,
    pub same_person_collisions: usize,
    pub different_person_collisions: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub event_ids: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct WeeklyResolutionCounts {
    pub before_finish: usize,
    pub same_session_after_push: usize,
    pub later_session: usize,
    pub by_person: usize,
    pub never: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub event_ids: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct WeeklyFixCost {
    pub attributed_collisions: usize,
    pub uncached_input_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_micros_usd: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct WeeklyFinishChecks {
    pub held_then_passed: usize,
    pub pushed_while_failing: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub event_ids: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct WeeklyCollisionBucket {
    pub week_start: i64,
    pub total_works: usize,
    pub overlapping_works: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlap_work_ids: Vec<String>,
    pub rehearsals: WeeklyRehearsalCounts,
    pub resolutions: WeeklyResolutionCounts,
    pub fix_cost: WeeklyFixCost,
    pub finish_checks: WeeklyFinishChecks,
    pub handoffs_picked_up: usize,
}

fn push_bounded(list: &mut Vec<String>, id: String) {
    if list.len() < MAX_EVENT_IDS {
        list.push(id);
    }
}

fn bucket_mut(
    buckets: &mut BTreeMap<i64, WeeklyCollisionBucket>,
    ts: i64,
) -> &mut WeeklyCollisionBucket {
    let wk = week_start_utc(ts);
    buckets.entry(wk).or_insert_with(|| WeeklyCollisionBucket {
        week_start: wk,
        ..Default::default()
    })
}

fn work_window(w: &WorkItem, now: i64) -> (i64, i64) {
    let start = w.created_at.min(w.updated_at);
    let end = if w.state == WorkState::Finished {
        w.created_at.max(w.updated_at)
    } else {
        now.max(w.updated_at).max(w.last_checkin_at)
    };
    (start, end)
}

fn intervals_overlap(a: &WorkItem, b: &WorkItem, now: i64) -> bool {
    let (a_start, a_end) = work_window(a, now);
    let (b_start, b_end) = work_window(b, now);
    a_start <= b_end && b_start <= a_end
}

fn non_neg_u64(v: Option<i64>) -> u64 {
    v.and_then(|n| u64::try_from(n).ok()).unwrap_or(0)
}

struct DedupUsage<'a> {
    work: &'a str,
    at: i64,
    phase: AttemptPhase,
    uncached_input: u64,
    cache_read: u64,
    cache_creation: u64,
    output: u64,
    cost_micros_usd: Option<i64>,
}

/// Merge complementary request-scoped usage reports by `(provider, provider_request_id)`,
/// excluding cumulative and unidentifiable records from additive totals.
fn deduplicate_usage(usage: &[ValueUsage]) -> Vec<DedupUsage<'_>> {
    let mut by_req: BTreeMap<(String, String), DedupUsage<'_>> = BTreeMap::new();
    for u in usage {
        if u.request.measurement_scope != Some(UsageMeasurementScope::Request) {
            continue;
        }
        let Some(req_id) = &u.request.provider_request_id else {
            continue;
        };
        let key = (u.request.provider.clone(), req_id.clone());
        let at = u.request.occurred_at.unwrap_or(u.at);
        let cost_micros_usd = u.request.cost.as_ref().and_then(|c| {
            if c.currency.eq_ignore_ascii_case("USD") {
                Some(c.amount_micros)
            } else {
                None
            }
        });
        let uncached = non_neg_u64(u.request.input_tokens);
        let cache_read = non_neg_u64(u.request.cache_read_input_tokens);
        let cache_creation = non_neg_u64(u.request.cache_creation_input_tokens);
        let output = non_neg_u64(u.request.output_tokens);

        by_req
            .entry(key)
            .and_modify(|existing| {
                existing.uncached_input = existing.uncached_input.max(uncached);
                existing.cache_read = existing.cache_read.max(cache_read);
                existing.cache_creation = existing.cache_creation.max(cache_creation);
                existing.output = existing.output.max(output);
                if existing.cost_micros_usd.is_none() {
                    existing.cost_micros_usd = cost_micros_usd;
                }
                if existing.phase != u.request.phase {
                    existing.phase = AttemptPhase::Other;
                }
            })
            .or_insert(DedupUsage {
                work: &u.work,
                at,
                phase: u.request.phase,
                uncached_input: uncached,
                cache_read,
                cache_creation,
                output,
                cost_micros_usd,
            });
    }
    by_req.into_values().collect()
}

fn add_usage(target: &mut WeeklyFixCost, u: &DedupUsage<'_>) {
    target.uncached_input_tokens = target
        .uncached_input_tokens
        .saturating_add(u.uncached_input);
    target.cache_read_input_tokens = target.cache_read_input_tokens.saturating_add(u.cache_read);
    target.cache_creation_input_tokens = target
        .cache_creation_input_tokens
        .saturating_add(u.cache_creation);
    target.output_tokens = target.output_tokens.saturating_add(u.output);
    if let Some(micros) = u.cost_micros_usd {
        target.cost_micros_usd = Some(target.cost_micros_usd.unwrap_or(0).saturating_add(micros));
    }
}

/// Project per-ISO-week collision, resolution, fix-cost, finish-check, and handoff counts
/// constrained to `[since, until]` and optional `work_filter`.
pub fn project_weekly(
    facts: &ValueFacts,
    since: i64,
    until: i64,
    now: i64,
    work_filter: Option<&str>,
) -> Vec<WeeklyCollisionBucket> {
    let mut buckets: BTreeMap<i64, WeeklyCollisionBucket> = BTreeMap::new();

    // 1. Index works by scope path to find overlapping same-file Works without O(N^2 * S^2).
    let mut by_path: BTreeMap<&str, Vec<&WorkItem>> = BTreeMap::new();
    for w in &facts.works {
        if w.created_at > until {
            continue;
        }
        for path in &w.scope {
            by_path.entry(path.as_str()).or_default().push(w);
        }
    }
    let mut overlapping_ids: BTreeSet<&str> = BTreeSet::new();
    for group in by_path.values() {
        for (i, a) in group.iter().enumerate() {
            for b in group.iter().skip(i + 1) {
                if a.id != b.id && intervals_overlap(a, b, now) {
                    overlapping_ids.insert(&a.id);
                    overlapping_ids.insert(&b.id);
                }
            }
        }
    }
    for w in &facts.works {
        if w.created_at < since || w.created_at > until {
            continue;
        }
        if work_filter.is_some_and(|wf| wf != w.id) {
            continue;
        }
        let b = bucket_mut(&mut buckets, w.created_at);
        b.total_works += 1;
        if overlapping_ids.contains(w.id.as_str()) {
            b.overlapping_works += 1;
            push_bounded(&mut b.overlap_work_ids, w.id.clone());
        }
    }

    // Deduplicate observations by `(kind, identity)` keeping latest sequence up to `until`.
    let mut latest_obs: BTreeMap<(&str, &str), &StoredValueObservation> = BTreeMap::new();
    for obs in &facts.observations {
        if obs.at > until {
            continue;
        }
        let key = (
            obs.observation.kind.as_str(),
            obs.observation.identity.as_str(),
        );
        latest_obs
            .entry(key)
            .and_modify(|prev| {
                if obs.sequence >= prev.sequence {
                    *prev = obs;
                }
            })
            .or_insert(obs);
    }

    // Index all rehearsal collisions up to `until` (even before `since`) so in-window resolutions
    // can resolve their exact collision start timestamp.
    let mut collision_times: BTreeMap<&str, &StoredValueObservation> = BTreeMap::new();
    for obs in latest_obs.values() {
        if obs.observation.kind == "rehearsal_result"
            && matches!(
                obs.observation.state.as_str(),
                "text_conflict" | "check_failed"
            )
        {
            collision_times.insert(obs.observation.identity.as_str(), obs);
            if let Some(ev) = &obs.observation.evidence_id {
                collision_times.insert(ev.as_str(), obs);
            }
        }
    }

    let dedup_usage = deduplicate_usage(&facts.usage);
    let mut attributed_usage_indices: BTreeSet<usize> = BTreeSet::new();

    // 2. Observations inside `[since, until]`: rehearsal_result, collision_resolution, finish_check.
    for obs in latest_obs.values() {
        if obs.at < since || obs.at > until {
            continue;
        }
        if work_filter.is_some_and(|wf| obs.observation.work_id.as_deref() != Some(wf)) {
            continue;
        }
        if !matches!(
            obs.observation.kind.as_str(),
            "rehearsal_result" | "collision_resolution" | "finish_check"
        ) {
            continue;
        }
        let b = bucket_mut(&mut buckets, obs.at);
        match obs.observation.kind.as_str() {
            "rehearsal_result" => {
                let is_collision = match obs.observation.state.as_str() {
                    "clean" => {
                        b.rehearsals.clean += 1;
                        false
                    }
                    "text_conflict" => {
                        b.rehearsals.text_conflict += 1;
                        true
                    }
                    "check_failed" => {
                        b.rehearsals.check_failed += 1;
                        true
                    }
                    _ => false,
                };
                if is_collision {
                    let policy = obs.observation.policy.as_str();
                    if policy.contains("same_tool") {
                        b.rehearsals.same_tool_collisions += 1;
                    } else if policy.contains("different_tool") {
                        b.rehearsals.different_tool_collisions += 1;
                    }
                    if policy.contains("same_person") {
                        b.rehearsals.same_person_collisions += 1;
                    } else if policy.contains("different_person") {
                        b.rehearsals.different_person_collisions += 1;
                    }
                    push_bounded(
                        &mut b.rehearsals.event_ids,
                        obs.observation.identity.clone(),
                    );
                }
            }
            "collision_resolution" => {
                match obs.observation.state.as_str() {
                    "before_finish" => b.resolutions.before_finish += 1,
                    "same_session_after_push" => b.resolutions.same_session_after_push += 1,
                    "later_session" => b.resolutions.later_session += 1,
                    "by_person" => b.resolutions.by_person += 1,
                    "never" => b.resolutions.never += 1,
                    _ => continue,
                }
                push_bounded(
                    &mut b.resolutions.event_ids,
                    obs.observation.identity.clone(),
                );

                // Attribute fix cost from normalized request-scoped usage records without double-counting.
                let mut matched_any = false;
                if obs.observation.state == "later_session" {
                    let repair_work = if obs.observation.policy.starts_with("wrk_") {
                        Some(obs.observation.policy.as_str())
                    } else {
                        obs.observation.work_id.as_deref()
                    };
                    if let Some(rw) = repair_work {
                        let has_repair_phase = dedup_usage
                            .iter()
                            .any(|u| u.work == rw && u.phase == AttemptPhase::Repair);
                        for (idx, u) in dedup_usage.iter().enumerate() {
                            if u.work == rw
                                && (!has_repair_phase || u.phase == AttemptPhase::Repair)
                                && attributed_usage_indices.insert(idx)
                            {
                                add_usage(&mut b.fix_cost, u);
                                matched_any = true;
                            }
                        }
                    }
                } else if matches!(
                    obs.observation.state.as_str(),
                    "before_finish" | "same_session_after_push"
                ) && let Some(work_id) = obs.observation.work_id.as_deref()
                {
                    // Require an exact matched collision timestamp on the same Work; never default to 0.
                    let Some(collision) = obs
                        .observation
                        .evidence_id
                        .as_deref()
                        .and_then(|id| collision_times.get(id))
                        .copied()
                    else {
                        continue;
                    };
                    if collision.at > obs.at
                        || collision.observation.work_id.as_deref() != Some(work_id)
                    {
                        continue;
                    }
                    for (idx, u) in dedup_usage.iter().enumerate() {
                        if u.work == work_id
                            && u.at >= collision.at
                            && u.at <= obs.at
                            && attributed_usage_indices.insert(idx)
                        {
                            add_usage(&mut b.fix_cost, u);
                            matched_any = true;
                        }
                    }
                }
                if matched_any {
                    b.fix_cost.attributed_collisions += 1;
                }
            }
            "finish_check" => {
                match obs.observation.state.as_str() {
                    "held_then_passed" => b.finish_checks.held_then_passed += 1,
                    "pushed_while_failing" => b.finish_checks.pushed_while_failing += 1,
                    _ => continue,
                }
                push_bounded(
                    &mut b.finish_checks.event_ids,
                    obs.observation.identity.clone(),
                );
            }
            _ => {}
        }
    }

    // 3. Already-counted handoffs picked up inside `[since, until]`, unified per week.
    for h in &facts.handoffs {
        if h.pickup.is_none() || h.created_at < since || h.created_at > until {
            continue;
        }
        if work_filter
            .is_some_and(|wf| h.holder_work_id != wf && h.waiter_work_id.as_deref() != Some(wf))
        {
            continue;
        }
        let b = bucket_mut(&mut buckets, h.created_at);
        b.handoffs_picked_up += 1;
    }

    buckets.into_values().collect()
}

/// Aggregate per-week collision, resolution, fix-cost, and finish-check buckets across repositories.
pub fn project_weekly_all(
    facts: &[ValueFacts],
    since: i64,
    until: i64,
    now: i64,
    work_filter: Option<&str>,
) -> Vec<WeeklyCollisionBucket> {
    let mut merged: BTreeMap<i64, WeeklyCollisionBucket> = BTreeMap::new();
    for f in facts {
        for b in project_weekly(f, since, until, now, work_filter) {
            let entry = merged
                .entry(b.week_start)
                .or_insert_with(|| WeeklyCollisionBucket {
                    week_start: b.week_start,
                    ..Default::default()
                });
            entry.total_works += b.total_works;
            entry.overlapping_works += b.overlapping_works;
            for id in b.overlap_work_ids {
                push_bounded(&mut entry.overlap_work_ids, id);
            }
            entry.rehearsals.clean += b.rehearsals.clean;
            entry.rehearsals.text_conflict += b.rehearsals.text_conflict;
            entry.rehearsals.check_failed += b.rehearsals.check_failed;
            entry.rehearsals.same_tool_collisions += b.rehearsals.same_tool_collisions;
            entry.rehearsals.different_tool_collisions += b.rehearsals.different_tool_collisions;
            entry.rehearsals.same_person_collisions += b.rehearsals.same_person_collisions;
            entry.rehearsals.different_person_collisions +=
                b.rehearsals.different_person_collisions;
            for id in b.rehearsals.event_ids {
                push_bounded(&mut entry.rehearsals.event_ids, id);
            }
            entry.resolutions.before_finish += b.resolutions.before_finish;
            entry.resolutions.same_session_after_push += b.resolutions.same_session_after_push;
            entry.resolutions.later_session += b.resolutions.later_session;
            entry.resolutions.by_person += b.resolutions.by_person;
            entry.resolutions.never += b.resolutions.never;
            for id in b.resolutions.event_ids {
                push_bounded(&mut entry.resolutions.event_ids, id);
            }
            entry.fix_cost.attributed_collisions += b.fix_cost.attributed_collisions;
            entry.fix_cost.uncached_input_tokens = entry
                .fix_cost
                .uncached_input_tokens
                .saturating_add(b.fix_cost.uncached_input_tokens);
            entry.fix_cost.cache_read_input_tokens = entry
                .fix_cost
                .cache_read_input_tokens
                .saturating_add(b.fix_cost.cache_read_input_tokens);
            entry.fix_cost.cache_creation_input_tokens = entry
                .fix_cost
                .cache_creation_input_tokens
                .saturating_add(b.fix_cost.cache_creation_input_tokens);
            entry.fix_cost.output_tokens = entry
                .fix_cost
                .output_tokens
                .saturating_add(b.fix_cost.output_tokens);
            if let Some(m) = b.fix_cost.cost_micros_usd {
                entry.fix_cost.cost_micros_usd = Some(
                    entry
                        .fix_cost
                        .cost_micros_usd
                        .unwrap_or(0)
                        .saturating_add(m),
                );
            }
            entry.finish_checks.held_then_passed += b.finish_checks.held_then_passed;
            entry.finish_checks.pushed_while_failing += b.finish_checks.pushed_while_failing;
            for id in b.finish_checks.event_ids {
                push_bounded(&mut entry.finish_checks.event_ids, id);
            }
            entry.handoffs_picked_up += b.handoffs_picked_up;
        }
    }
    merged.into_values().collect()
}
