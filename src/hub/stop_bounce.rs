//! Bounded 1-turn warm Stop-hook bounce policy and structured observation emission (#982).
//!
//! Keeps clean `Stop` hooks at 0 chars / 0 turns, bounces at most once per failing check digest
//! with a compact `<= 5`-line / `<= 350` UTF-16 char digest, and fails open on `unknown`,
//! `incomplete`, timeout (`> 500 ms`), or missing tools.

use std::collections::HashMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Hard line budget for a Stop-hook bounce digest.
pub const MAX_BOUNCE_LINES: usize = 5;
/// Hard UTF-16 code-unit budget for a Stop-hook bounce digest.
pub const MAX_BOUNCE_UTF16_CHARS: usize = 350;
/// Hard wall-clock timeout for local `fast-stop` execution during `Stop` hooks.
pub const FAST_STOP_TIMEOUT_MS: u64 = 500;
/// TTL for in-memory per-session bounce entries (2 hours).
const BOUNCE_TTL_SECS: i64 = 7200;
/// Upper bound on tracked in-memory bounce entries.
const MAX_TRACKED_ENTRIES: usize = 4096;

/// Client-reported (or replay-injected) result of running `fast-stop` on a `Stop` hook.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct FastStopInput {
    #[serde(default = "default_check_id")]
    pub check_id: String,
    /// One of `"pass"`, `"fail"`, `"unknown"`, `"incomplete"`, `"timeout"`.
    pub status: String,
    #[serde(default)]
    pub digest: Option<String>,
    #[serde(default)]
    pub hook_latency_ms: u64,
}

fn default_check_id() -> String {
    "fast-stop".to_owned()
}

impl FastStopInput {
    pub fn from_value(v: &serde_json::Value) -> Option<Self> {
        let obj = v.as_object()?;
        let status = obj.get("status")?.as_str()?.trim().to_ascii_lowercase();
        if status.is_empty() {
            return None;
        }
        let check_id: String = obj
            .get("check_id")
            .and_then(|x| x.as_str())
            .map(|s| {
                s.chars()
                    .filter(|c| c.is_ascii_graphic() || *c == ' ')
                    .collect::<String>()
            })
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(default_check_id)
            .chars()
            .take(64)
            .collect();
        let digest = obj
            .get("digest")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let hook_latency_ms = obj
            .get("hook_latency_ms")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        Some(Self {
            check_id,
            status,
            digest,
            hook_latency_ms,
        })
    }
}

/// Truncate `text` on a valid UTF-8 char boundary so its byte length is at most `max_bytes`.
pub fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = 0;
    for (idx, ch) in text.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    text[..end].to_owned()
}

/// Structured telemetry observation emitted on every `Stop` check (#982, #909).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct StopCheckObservation {
    pub check_id: String,
    pub status: String,
    pub bounced: bool,
    pub turn_attempt: u8,
    pub hook_latency_ms: u64,
    pub reply_chars: usize,
    pub resolved_in_turns: Option<u8>,
}

/// Decision returned by [`StopBounceTracker::evaluate`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StopBounceDecision {
    /// `Some(reason)` when the Stop hook should block once and bounce back to the agent.
    /// `None` when the Stop hook allows finish silently (`{}`).
    pub block_reason: Option<String>,
    /// `finish_check` `ValueObservation` state.
    pub finish_state: &'static str,
    /// Structured observation payload recorded for weekly metrics (#909).
    pub observation: StopCheckObservation,
}

/// UTF-16 code unit count (matching Claude Code's reply length accounting).
pub fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// Clamp a failure digest to at most `MAX_BOUNCE_LINES` (5) lines and
/// `MAX_BOUNCE_UTF16_CHARS` (350) UTF-16 code units.
pub fn clamp_bounce_digest(raw: &str) -> String {
    let lines: Vec<&str> = raw
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .take(MAX_BOUNCE_LINES)
        .collect();
    let joined = lines.join("\n");
    if utf16_len(&joined) <= MAX_BOUNCE_UTF16_CHARS {
        return joined;
    }
    let ellipsis = "...";
    let budget = MAX_BOUNCE_UTF16_CHARS.saturating_sub(utf16_len(ellipsis));
    let mut out = String::new();
    let mut used = 0usize;
    for ch in joined.chars() {
        let w = ch.len_utf16();
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push_str(ellipsis);
    out
}

fn digest_fingerprint(check_id: &str, digest: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(check_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(digest.as_bytes());
    let hash = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for b in &hash[..8] {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

#[derive(Clone, Debug)]
struct BounceEntry {
    bounce_count: u8,
    digest_key: String,
    at: i64,
}

/// In-memory per-session Stop-hook bounce tracker enforcing a hard 1-retry cap.
#[derive(Default)]
pub struct StopBounceTracker {
    entries: Mutex<HashMap<(String, String, String), BounceEntry>>,
}

/// Session and hook context for [`StopBounceTracker::evaluate`].
#[derive(Clone, Copy, Debug)]
pub struct StopBounceContext<'a> {
    pub repo: &'a str,
    pub token_id: &'a str,
    pub session: &'a str,
    pub stop_hook_active: bool,
    pub can_block: bool,
    pub now: i64,
}

impl StopBounceTracker {
    pub fn evaluate(
        &self,
        ctx: StopBounceContext<'_>,
        input: &FastStopInput,
    ) -> StopBounceDecision {
        let key = (
            ctx.repo.to_owned(),
            ctx.token_id.to_owned(),
            ctx.session.to_owned(),
        );
        let now = ctx.now;
        let stop_hook_active = ctx.stop_hook_active;
        let can_block = ctx.can_block;
        let mut map = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if map.len() >= MAX_TRACKED_ENTRIES {
            map.retain(|_, v| now.saturating_sub(v.at) <= BOUNCE_TTL_SECS);
            if map.len() >= MAX_TRACKED_ENTRIES
                && let Some(oldest_key) =
                    map.iter().min_by_key(|(_, v)| v.at).map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }
        let prior = map
            .get(&key)
            .filter(|e| now.saturating_sub(e.at) <= BOUNCE_TTL_SECS)
            .cloned();

        match input.status.as_str() {
            "pass" => {
                map.remove(&key);
                if prior.is_some() || stop_hook_active {
                    StopBounceDecision {
                        block_reason: None,
                        finish_state: "held_then_passed",
                        observation: StopCheckObservation {
                            check_id: input.check_id.clone(),
                            status: "pass".to_owned(),
                            bounced: false,
                            turn_attempt: prior
                                .map(|e| e.bounce_count.saturating_add(1))
                                .unwrap_or(2),
                            hook_latency_ms: input.hook_latency_ms,
                            reply_chars: 0,
                            resolved_in_turns: Some(1),
                        },
                    }
                } else {
                    StopBounceDecision {
                        block_reason: None,
                        finish_state: "clean_pass",
                        observation: StopCheckObservation {
                            check_id: input.check_id.clone(),
                            status: "pass".to_owned(),
                            bounced: false,
                            turn_attempt: 1,
                            hook_latency_ms: input.hook_latency_ms,
                            reply_chars: 0,
                            resolved_in_turns: None,
                        },
                    }
                }
            }
            "fail" => {
                let digest = input
                    .digest
                    .as_deref()
                    .map(clamp_bounce_digest)
                    .unwrap_or_default();
                let dkey = digest_fingerprint(&input.check_id, &digest);
                let prior_bounces = prior.as_ref().map(|e| e.bounce_count).unwrap_or(0);
                let same_or_capped = stop_hook_active
                    || prior_bounces >= 1
                    || prior.as_ref().is_some_and(|e| e.digest_key == dkey);

                if !can_block || same_or_capped || digest.is_empty() {
                    map.remove(&key);
                    StopBounceDecision {
                        block_reason: None,
                        finish_state: "pushed_while_failing",
                        observation: StopCheckObservation {
                            check_id: input.check_id.clone(),
                            status: "fail".to_owned(),
                            bounced: false,
                            turn_attempt: if stop_hook_active || prior_bounces >= 1 {
                                prior_bounces.max(1).saturating_add(1)
                            } else {
                                1
                            },
                            hook_latency_ms: input.hook_latency_ms,
                            reply_chars: 0,
                            resolved_in_turns: None,
                        },
                    }
                } else {
                    let reply_chars = utf16_len(&digest);
                    map.insert(
                        key,
                        BounceEntry {
                            bounce_count: 1,
                            digest_key: dkey,
                            at: now,
                        },
                    );
                    StopBounceDecision {
                        block_reason: Some(digest),
                        finish_state: "bounced",
                        observation: StopCheckObservation {
                            check_id: input.check_id.clone(),
                            status: "fail".to_owned(),
                            bounced: true,
                            turn_attempt: 1,
                            hook_latency_ms: input.hook_latency_ms,
                            reply_chars,
                            resolved_in_turns: None,
                        },
                    }
                }
            }
            other => {
                // Never bounce on `unknown`, `incomplete`, `timeout`, or missing tool — fail open.
                if stop_hook_active {
                    map.remove(&key);
                }
                let normalized = match other {
                    "timeout" => "timeout",
                    "incomplete" => "incomplete",
                    _ => "unknown",
                };
                StopBounceDecision {
                    block_reason: None,
                    finish_state: "suppressed_unknown_or_timeout",
                    observation: StopCheckObservation {
                        check_id: input.check_id.clone(),
                        status: normalized.to_owned(),
                        bounced: false,
                        turn_attempt: if stop_hook_active { 2 } else { 1 },
                        hook_latency_ms: input.hook_latency_ms,
                        reply_chars: 0,
                        resolved_in_turns: None,
                    },
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "stop_bounce_test.rs"]
mod tests;
