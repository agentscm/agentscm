//! Client-side State-Hash Loop Detector, deterministic `<=600`-token Worktree-Backed Failure
//! Manifest, and 5-minute Warm Prompt-Cache TTL Guard primitives (#1155).
//!
//! Pure-Rust, `$0` LLM cost, zero Hub surface growth, fail-open within `<10ms` on the detection
//! hot path. Hook and stop-hook wiring follow in Slice 2.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const MAX_MANIFEST_TOKENS: usize = 600;
pub const MAX_MANIFEST_CHARS: usize = 1_800;
pub const DETECTOR_BUDGET: Duration = Duration::from_millis(10);
pub const WARM_PROMPT_CACHE_TTL: Duration = Duration::from_secs(300);
pub const DEFAULT_WARM_SAFETY_MARGIN: Duration = Duration::from_secs(30);
pub const DEFAULT_MIN_STOP_CHECK_ESTIMATE: Duration = Duration::from_secs(5);
pub const CONSECUTIVE_ERROR_THRESHOLD: usize = 3;

const STATE_SCHEMA_VERSION: u32 = 1;
const STATE_DIR: &str = "thrash-breaker";
const MAX_HISTORY_ENTRIES: usize = 16;
const MAX_TRACKED_PATHS: usize = 32;
const MAX_STATE_BYTES: u64 = 16 * 1024;
const STATE_EXPIRY_SECS: u64 = 3600;
const MAX_HASHED_FILE_BYTES: u64 = 64 * 1024;
const MAX_DIFF_BYTES: usize = 256 * 1024;
const MANIFEST_DIFF_TIMEOUT: Duration = Duration::from_millis(150);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateSample {
    pub diff_tree_hash: String,
    pub error_signature: String,
    #[serde(default)]
    pub edit_generation: u64,
    pub observed_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoopTrigger {
    TwoCycle {
        diff_tree_hash: String,
        error_signature: String,
    },
    ConsecutiveIdenticalError {
        error_signature: String,
        count: usize,
    },
}

impl LoopTrigger {
    pub fn label(&self) -> String {
        match self {
            Self::TwoCycle { .. } => "2-cycle state oscillation (A -> B -> A)".into(),
            Self::ConsecutiveIdenticalError { count, .. } => {
                format!("{count} consecutive identical failing edits")
            }
        }
    }

    fn episode_key(&self, prev: Option<&StateSample>) -> String {
        match self {
            Self::TwoCycle {
                diff_tree_hash: d,
                error_signature: e,
            } => {
                let a = format!("{d}:{e}");
                let b = prev.map_or_else(String::new, |p| {
                    format!("{}:{}", p.diff_tree_hash, p.error_signature)
                });
                format!("cycle:{}|{}", (&a).min(&b), (&a).max(&b))
            }
            Self::ConsecutiveIdenticalError {
                error_signature: e, ..
            } => format!("repeat:{e}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoopDetector {
    version: u32,
    history: Vec<StateSample>,
    #[serde(default)]
    tracked_paths: Vec<String>,
    #[serde(default)]
    edit_generation: u64,
    #[serde(default)]
    last_failed_command: Option<String>,
    #[serde(default)]
    halted_episode: Option<String>,
    #[serde(default)]
    last_activity_at: u64,
}

impl Default for LoopDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl LoopDetector {
    pub fn new() -> Self {
        Self {
            version: STATE_SCHEMA_VERSION,
            history: Vec::new(),
            tracked_paths: Vec::new(),
            edit_generation: 0,
            last_failed_command: None,
            halted_episode: None,
            last_activity_at: 0,
        }
    }

    pub fn track_path(&mut self, path: &str, now_unix: u64) {
        self.last_activity_at = now_unix;
        let p = path.trim();
        if !p.is_empty() && p.len() <= 512 {
            self.edit_generation = self.edit_generation.saturating_add(1);
            self.tracked_paths.retain(|x| x != p);
            self.tracked_paths.push(p.to_owned());
            if self.tracked_paths.len() > MAX_TRACKED_PATHS {
                let n = self.tracked_paths.len() - MAX_TRACKED_PATHS;
                self.tracked_paths.drain(0..n);
            }
        }
    }

    pub fn record_failure(
        &mut self,
        diff_tree_hash: impl Into<String>,
        error_signature: impl Into<String>,
        now_unix: u64,
    ) -> Option<LoopTrigger> {
        self.last_activity_at = now_unix;
        let diff_tree_hash = diff_tree_hash.into();
        let error_signature = error_signature.into();
        // If the diff hash changed since the last failure, treat that as a new edit generation
        // even if the edit happened via a shell tool without a dedicated Edit hook.
        if self.history.last().is_some_and(|prev| {
            prev.diff_tree_hash != diff_tree_hash && prev.edit_generation == self.edit_generation
        }) {
            self.edit_generation = self.edit_generation.saturating_add(1);
        }
        // Count at most one failure per (edit_generation, diff_tree_hash, error_signature) so
        // re-running the same failing command without an intervening edit does not false-trigger.
        if self.history.last().is_some_and(|prev| {
            prev.edit_generation == self.edit_generation
                && prev.diff_tree_hash == diff_tree_hash
                && prev.error_signature == error_signature
        }) {
            return None;
        }
        self.history.push(StateSample {
            diff_tree_hash,
            error_signature,
            edit_generation: self.edit_generation,
            observed_at: now_unix,
        });
        if self.history.len() > MAX_HISTORY_ENTRIES {
            let n = self.history.len() - MAX_HISTORY_ENTRIES;
            self.history.drain(0..n);
        }
        let [.., p2, p1, last] = self.history.as_slice() else {
            return None;
        };
        let trigger = if last.diff_tree_hash == p2.diff_tree_hash
            && last.error_signature == p2.error_signature
            && last.edit_generation != p1.edit_generation
            && p1.edit_generation != p2.edit_generation
            && (last.diff_tree_hash != p1.diff_tree_hash
                || last.error_signature != p1.error_signature)
        {
            LoopTrigger::TwoCycle {
                diff_tree_hash: last.diff_tree_hash.clone(),
                error_signature: last.error_signature.clone(),
            }
        } else {
            let mut gens = BTreeSet::new();
            for s in self.history.iter().rev() {
                if s.error_signature == last.error_signature {
                    gens.insert(s.edit_generation);
                } else {
                    break;
                }
            }
            if gens.len() < CONSECUTIVE_ERROR_THRESHOLD {
                return None;
            }
            LoopTrigger::ConsecutiveIdenticalError {
                error_signature: last.error_signature.clone(),
                count: gens.len(),
            }
        };
        let ep = trigger.episode_key(Some(p1));
        if self.halted_episode.as_deref() == Some(ep.as_str()) {
            return None;
        }
        self.halted_episode = Some(ep);
        Some(trigger)
    }

    pub fn record_success(&mut self, now_unix: u64) {
        self.last_activity_at = now_unix;
        self.history.clear();
        self.last_failed_command = None;
        self.halted_episode = None;
    }

    pub fn history(&self) -> &[StateSample] {
        &self.history
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WarmTtlDecision {
    Allow { remaining_budget: Duration },
    Defer { elapsed: Duration, ttl: Duration },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WarmTtlGuard {
    pub ttl: Duration,
    pub safety_margin: Duration,
}

impl Default for WarmTtlGuard {
    fn default() -> Self {
        Self {
            ttl: WARM_PROMPT_CACHE_TTL,
            safety_margin: DEFAULT_WARM_SAFETY_MARGIN,
        }
    }
}

impl WarmTtlGuard {
    pub fn check(&self, elapsed: Duration, estimated: Duration) -> WarmTtlDecision {
        let usable = self.ttl.saturating_sub(self.safety_margin);
        if elapsed.saturating_add(estimated) >= usable {
            WarmTtlDecision::Defer {
                elapsed,
                ttl: self.ttl,
            }
        } else {
            WarmTtlDecision::Allow {
                remaining_budget: usable.saturating_sub(elapsed),
            }
        }
    }

    pub fn check_unix(&self, started: u64, now: u64, estimated: Duration) -> WarmTtlDecision {
        self.check(Duration::from_secs(now.saturating_sub(started)), estimated)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffEvidence {
    Complete,
    Truncated,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct HunkPointer {
    pub path: String,
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    pub context: Option<String>,
}

pub struct FailureManifestInput<'a> {
    pub trigger: &'a LoopTrigger,
    pub worktree: &'a Path,
    pub branch: Option<&'a str>,
    pub head_short: Option<&'a str>,
    pub diff_tree_hash: &'a str,
    pub unified_diff: &'a str,
    pub diff_evidence: DiffEvidence,
    pub failing_output: &'a str,
    pub auth_edges: &'a [String],
}

/// Conservative BPE upper-bound token estimator: splits on every character-class transition
/// (alphabetic vs numeric vs underscore vs punctuation) so alternating high-entropy strings like
/// `a1a1...` cannot undercount, charges `ceil(run / 3)` per same-class run, and floors at
/// `ceil(chars / 3)`.
pub fn estimate_tokens(text: &str) -> usize {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Class {
        Alpha,
        Digit,
        Other,
        Space,
    }
    let classify = |ch: char| {
        if ch.is_whitespace() {
            Class::Space
        } else if ch.is_ascii_alphabetic() {
            Class::Alpha
        } else if ch.is_ascii_digit() {
            Class::Digit
        } else {
            Class::Other
        }
    };
    let mut toks = 0usize;
    let mut prev = Class::Space;
    let mut run = 0usize;
    for ch in text.chars() {
        let cls = classify(ch);
        if cls == Class::Space {
            if run > 0 {
                toks += run.div_ceil(3);
                run = 0;
            }
        } else if cls == Class::Other {
            if run > 0 {
                toks += run.div_ceil(3);
                run = 0;
            }
            toks += 1;
        } else if cls == prev {
            run += 1;
        } else {
            if run > 0 {
                toks += run.div_ceil(3);
            }
            run = 1;
        }
        prev = cls;
    }
    if run > 0 {
        toks += run.div_ceil(3);
    }
    toks.max(text.chars().count().div_ceil(3))
}

fn redact_str(s: &str) -> String {
    let mut v = Value::String(s.to_owned());
    agentscm::redact::redact_json(&mut v);
    v.as_str().unwrap_or("").to_owned()
}

pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if chars.next_if_eq(&'[').is_some() {
                let _ = chars.by_ref().find(|c| ('@'..='~').contains(c));
            }
        } else if !ch.is_control() || matches!(ch, '\n' | '\t') {
            out.push(ch);
        }
    }
    out
}

pub fn extract_failing_lines(raw_output: &str, max_lines: usize) -> Vec<String> {
    let clean = redact_str(&strip_ansi(raw_output));
    let mut seen = BTreeSet::new();
    let matched: Vec<String> = clean
        .lines()
        .map(str::trim)
        .filter(|t| {
            !t.is_empty() && {
                let l = t.to_ascii_lowercase();
                "error[|error:|FAIL |FAIL\t|--- FAIL:|FAILED |E   ".split('|').any(|p| t.starts_with(p))
                    || "panicked at|assertion|error ts|typeerror:|referenceerror:|syntaxerror:|undefined:|fatal:"
                        .split('|')
                        .any(|k| l.contains(k))
                    || (l.starts_with("test ") && l.contains("failed"))
            }
        })
        .map(|l| truncate_chars(l, 140))
        .filter(|l| seen.insert(l.clone()))
        .take(max_lines)
        .collect();
    if !matched.is_empty() {
        return matched;
    }
    let mut tail: Vec<String> = clean
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .rev()
        .take(max_lines)
        .map(|l| truncate_chars(l, 140))
        .collect();
    tail.reverse();
    tail
}

pub fn normalize_error_signature(raw_output: &str) -> Option<String> {
    let lines = extract_failing_lines(raw_output, 8);
    if lines.is_empty() {
        return None;
    }
    let mut hasher = Sha256::new();
    hasher.update(b"agentscm.thrash.error-sig.v1\0");
    for line in &lines {
        for tok in line.split_whitespace() {
            let t = tok.trim_matches(|c: char| matches!(c, '(' | ')' | ',' | ';' | '[' | ']'));
            let is_dur = ["ms", "us", "ns", "s"]
                .iter()
                .find_map(|s| t.strip_suffix(s))
                .is_some_and(|n| {
                    !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                });
            let norm = if tok.starts_with("0x") && tok[2..].bytes().all(|b| b.is_ascii_hexdigit()) {
                "<HEX>"
            } else if is_dur {
                "<DUR>"
            } else {
                tok
            };
            hasher.update(norm.as_bytes());
            hasher.update(b" ");
        }
        hasher.update(b"\n");
    }
    Some(agentscm::store::hex_encode(&hasher.finalize())[..32].to_owned())
}

pub fn parse_diff_summary(unified_diff: &str) -> (Vec<HunkPointer>, Vec<String>) {
    let mut hunks = Vec::new();
    let mut symbols = BTreeSet::new();
    let mut path: Option<String> = None;
    let range = |p: &str| match p.split_once(',') {
        Some((s, c)) => Some((s.parse().ok()?, c.parse().ok()?)),
        None => Some((p.parse().ok()?, 1)),
    };
    for line in unified_diff.lines() {
        if let Some(rest) = line.strip_prefix("+++ ") {
            let c = rest
                .trim()
                .strip_prefix("b/")
                .unwrap_or_else(|| rest.trim());
            path = (c != "/dev/null" && !c.is_empty()).then(|| c.to_owned());
        } else if let Some(rest) = line.strip_prefix("@@ -")
            && let Some(end) = rest.find(" @@")
            && let Some((o, n)) = rest[..end].split_once(" +")
            && let (Some(p), Some((old_start, old_lines)), Some((new_start, new_lines))) =
                (path.as_deref(), range(o), range(n))
        {
            let ctx = redact_str(rest[end + 3..].trim());
            if let Some(sym) = extract_symbol_name(&ctx) {
                symbols.insert(sym);
            }
            hunks.push(HunkPointer {
                path: p.to_owned(),
                old_start,
                old_lines,
                new_start,
                new_lines,
                context: (!ctx.is_empty()).then(|| truncate_chars(&ctx, 60)),
            });
        } else if let Some(code) = line.strip_prefix('+').or_else(|| line.strip_prefix('-'))
            && !code.starts_with("++")
            && !code.starts_with("--")
            && let Some(sym) = extract_symbol_name(code)
        {
            symbols.insert(sym);
        }
    }
    hunks.sort();
    hunks.dedup();
    (hunks, symbols.into_iter().collect())
}

fn extract_symbol_name(line: &str) -> Option<String> {
    let mut s = line.trim();
    for _ in 0..3 {
        if let Some((_, r)) = s.strip_prefix("pub(").and_then(|r| r.split_once(')')) {
            s = r.trim_start();
        } else if let Some(r) = ["pub ", "export ", "async "]
            .iter()
            .find_map(|p| s.strip_prefix(p))
        {
            s = r.trim_start();
        } else {
            break;
        }
    }
    let rest = "fn struct enum trait function class interface def func"
        .split(' ')
        .find_map(|k| s.strip_prefix(k)?.strip_prefix(' '))?;
    let ident: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    (!ident.is_empty() && ident.len() <= 80).then_some(ident)
}

pub fn build_failure_manifest(input: &FailureManifestInput<'_>) -> String {
    let hash_short = &input.diff_tree_hash[..input.diff_tree_hash.len().min(12)];
    let ref_info = match (input.branch, input.head_short) {
        (Some(b), Some(h)) => format!("{b}@{h}"),
        (Some(b), None) => b.to_owned(),
        (None, Some(h)) => h.to_owned(),
        (None, None) => "worktree".to_owned(),
    };
    let diff_note = match input.diff_evidence {
        DiffEvidence::Complete => "",
        DiffEvidence::Truncated => ", diff=truncated",
        DiffEvidence::Unavailable => ", diff=unavailable",
    };
    let mut parts = vec![format!(
        "AgentSCM thrashing circuit breaker (one-time advisory halt): {}.\nWorktree draft preserved at {} ({ref_info}, hash={hash_short}{diff_note}).",
        input.trigger.label(),
        input.worktree.display()
    )];
    let failing = extract_failing_lines(input.failing_output, 8);
    if !failing.is_empty() {
        parts.push(format!("Failing lines:\n- {}", failing.join("\n- ")));
    }
    let (hunks, symbols) = parse_diff_summary(input.unified_diff);
    if !symbols.is_empty() {
        let list: Vec<&str> = symbols.iter().take(12).map(String::as_str).collect();
        parts.push(format!("Affected symbols: {}", list.join(", ")));
    }
    if !hunks.is_empty() {
        let lines: Vec<String> = hunks
            .iter()
            .take(10)
            .map(|h| {
                let ctx = h
                    .context
                    .as_deref()
                    .map_or(String::new(), |c| format!(" ({c})"));
                format!(
                    "- {}:{},{}->{},{}{ctx}",
                    h.path, h.old_start, h.old_lines, h.new_start, h.new_lines
                )
            })
            .collect();
        parts.push(format!("Hunk pointers:\n{}", lines.join("\n")));
    }
    if !input.auth_edges.is_empty() {
        let mut edges: Vec<String> = input.auth_edges.iter().map(|e| redact_str(e)).collect();
        edges.sort_unstable();
        edges.dedup();
        parts.push(format!(
            "Auth edges: {}",
            edges.into_iter().take(6).collect::<Vec<_>>().join("; ")
        ));
    }
    parts.push("Next: pause retries; inspect failing lines/hunks in the worktree, or reset/escalate using this manifest.".into());
    let raw = redact_str(&strip_ansi(&parts.join("\n")));
    if estimate_tokens(&raw) <= MAX_MANIFEST_TOKENS && raw.len() <= MAX_MANIFEST_CHARS {
        return raw;
    }
    let mut out = String::new();
    for line in raw.lines() {
        let sep = if out.is_empty() { "" } else { "\n" };
        let cand = format!("{out}{sep}{line}");
        if estimate_tokens(&cand) <= MAX_MANIFEST_TOKENS - 6
            && cand.len() <= MAX_MANIFEST_CHARS - 24
        {
            out = cand;
        } else {
            if !out.is_empty() {
                out.push_str("\n[truncated]");
            }
            break;
        }
    }
    if out.is_empty() {
        truncate_chars(&raw, MAX_MANIFEST_CHARS.min(MAX_MANIFEST_TOKENS * 2))
    } else {
        out
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_owned()
    } else {
        let p: String = text.chars().take(max_chars.saturating_sub(3)).collect();
        format!("{p}...")
    }
}

fn read_regular_bounded(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let mut buf = Vec::new();
    File::open(path)
        .ok()?
        .take(max_bytes + 1)
        .read_to_end(&mut buf)
        .ok()?;
    (buf.len() as u64 <= max_bytes).then_some(buf)
}

pub fn fast_worktree_state_hash(worktree: &Path, tracked: &[String], budget: Duration) -> String {
    let started = Instant::now();
    let mut hasher = Sha256::new();
    hasher.update(b"agentscm.thrash.worktree.v1\0");
    if let Some(git_dir) = resolve_git_dir(worktree)
        && let Ok(canon_git) = fs::canonicalize(&git_dir)
    {
        if let Some(head) = read_regular_bounded(&canon_git.join("HEAD"), 256) {
            hasher.update(&head);
            if let Some(r) = std::str::from_utf8(&head)
                .ok()
                .and_then(|v| v.trim().strip_prefix("ref: "))
                && !r.contains("..")
                && let Ok(ref_canon) = fs::canonicalize(canon_git.join(r))
                && ref_canon.starts_with(&canon_git)
                && let Some(rb) = read_regular_bounded(&ref_canon, 64)
            {
                hasher.update(&rb);
            }
        }
        if let Ok(meta) = fs::symlink_metadata(canon_git.join("index"))
            && !meta.file_type().is_symlink()
            && meta.is_file()
        {
            hasher.update(meta.len().to_be_bytes());
            if let Ok(Ok(d)) = meta.modified().map(|m| m.duration_since(UNIX_EPOCH)) {
                hasher.update(d.as_nanos().to_be_bytes());
            }
        }
    }
    if let Ok(canon_root) = fs::canonicalize(worktree) {
        let mut sorted: Vec<&str> = tracked.iter().map(String::as_str).collect();
        sorted.sort_unstable();
        sorted.dedup();
        for rel in sorted
            .into_iter()
            .take_while(|_| started.elapsed() < budget)
        {
            let cand = if Path::new(rel).is_absolute() {
                PathBuf::from(rel)
            } else {
                worktree.join(rel)
            };
            let Ok(leaf) = fs::symlink_metadata(&cand) else {
                continue;
            };
            if leaf.file_type().is_symlink() || !leaf.is_file() {
                continue;
            }
            let Ok(canon) = fs::canonicalize(&cand) else {
                continue;
            };
            if !canon.starts_with(&canon_root) {
                continue;
            }
            if let Some(buf) = read_regular_bounded(&canon, MAX_HASHED_FILE_BYTES) {
                hasher.update(rel.as_bytes());
                hasher.update(b"\0");
                hasher.update((buf.len() as u64).to_be_bytes());
                hasher.update(&buf);
            }
        }
    }
    agentscm::store::hex_encode(&hasher.finalize())[..32].to_owned()
}

fn resolve_git_dir(worktree: &Path) -> Option<PathBuf> {
    let dot_git = worktree.join(".git");
    let meta = fs::symlink_metadata(&dot_git).ok()?;
    if meta.file_type().is_symlink() {
        return None;
    }
    if meta.is_dir() {
        return Some(dot_git);
    }
    let bytes = read_regular_bounded(&dot_git, 4096)?;
    let text = std::str::from_utf8(&bytes).ok()?;
    let p = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
    Some(if p.is_absolute() { p } else { worktree.join(p) })
}

pub fn read_git_diff_bounded(worktree: &Path) -> (String, DiffEvidence) {
    let deadline = Instant::now() + MANIFEST_DIFF_TIMEOUT;
    let Ok(mut child) = Command::new("git")
        .args(["diff", "--no-ext-diff", "--no-color", "--unified=0", "HEAD"])
        .current_dir(worktree)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return (String::new(), DiffEvidence::Unavailable);
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return (String::new(), DiffEvidence::Unavailable);
    };
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let read_res = stdout.take(MAX_DIFF_BYTES as u64 + 1).read_to_end(&mut buf);
        let truncated = buf.len() > MAX_DIFF_BYTES;
        if truncated {
            buf.truncate(MAX_DIFF_BYTES);
        }
        let _ = tx.send((read_res.is_ok(), buf, truncated));
    });
    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok((read_ok, buf, truncated)) => {
            let mut status = None;
            while Instant::now() < deadline {
                if let Ok(Some(s)) = child.try_wait() {
                    status = Some(s);
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            if status.is_none() {
                let _ = child.kill();
                status = child.wait().ok();
            }
            let text = String::from_utf8_lossy(&buf).into_owned();
            let ev = if !read_ok {
                DiffEvidence::Unavailable
            } else if truncated {
                DiffEvidence::Truncated
            } else if status.is_some_and(|s| s.success()) {
                DiffEvidence::Complete
            } else {
                DiffEvidence::Unavailable
            };
            (text, ev)
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            (String::new(), DiffEvidence::Unavailable)
        }
    }
}

fn state_path(config: &Path, agent: &str, session: &str, worktree: &Path) -> PathBuf {
    let mut h = Sha256::new();
    h.update(b"agentscm.thrash.state-key.v1\0");
    for p in [
        agent.as_bytes(),
        session.as_bytes(),
        worktree.as_os_str().as_encoded_bytes(),
    ] {
        h.update((p.len() as u64).to_be_bytes());
        h.update(p);
    }
    config.join("agentscm").join(STATE_DIR).join(format!(
        "{}.json",
        agentscm::store::hex_encode(&h.finalize())
    ))
}

fn load_detector(path: &Path, now_unix: u64) -> LoopDetector {
    let Some(bytes) = read_regular_bounded(path, MAX_STATE_BYTES) else {
        return LoopDetector::new();
    };
    serde_json::from_slice::<LoopDetector>(&bytes)
        .ok()
        .filter(|d| {
            d.version == STATE_SCHEMA_VERSION
                && now_unix.saturating_sub(d.last_activity_at) <= STATE_EXPIRY_SECS
        })
        .unwrap_or_default()
}

fn save_detector(path: &Path, detector: &LoopDetector) {
    if let Ok(json) = serde_json::to_string(detector)
        && json.len() as u64 <= MAX_STATE_BYTES
    {
        let _ = crate::hub_cli::write_private(path, &json);
    }
}

fn command_key(payload: &Value) -> Option<String> {
    let raw = [
        "/tool_input/command",
        "/tool_input/cmd",
        "/toolCall/args/Command",
    ]
    .iter()
    .find_map(|p| payload.pointer(p).and_then(Value::as_str))?;
    let parts: Vec<&str> = raw.split_whitespace().take(2).collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// Fail-open hook entry point (`<10ms` hot path). Emits a one-time `<=600`-token Worktree-Backed
/// Failure Manifest only as user-turn / post-tool suffix context when a thrashing loop trips.
/// `edited_paths` comes from `hook_cli::edit_paths` (confirmed edits only, never `Read`).
pub fn observe_hook(
    config: &Path,
    agent: &str,
    session: &str,
    worktree: &Path,
    payload: &Value,
    edited_paths: &[String],
) -> Option<String> {
    if session.is_empty() || session.len() > 256 {
        return None;
    }
    let started = Instant::now();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let ev = payload["hook_event_name"].as_str().unwrap_or("");
    let path = state_path(config, agent, session, worktree);
    if matches!(ev, "SessionEnd" | "sessionEnd") {
        let _ = fs::remove_file(&path);
        return None;
    }
    let mut detector = load_detector(&path, now);
    if !edited_paths.is_empty() && matches!(ev, "PostToolUse" | "postToolUse") {
        for edited in edited_paths {
            detector.track_path(edited, now);
        }
        save_detector(&path, &detector);
        return None;
    }
    let ptr_str = |keys: &str| {
        keys.split(' ').find_map(|p| {
            payload
                .pointer(p)
                .and_then(Value::as_str)
                .filter(|t| !t.trim().is_empty())
        })
    };
    let is_fail = matches!(ev, "PostToolUseFailure" | "postToolUseFailure");
    let is_post = matches!(ev, "PostToolUse" | "postToolUse");
    let failed_flag = "/tool_response/exit_code /tool_response/exitCode /exit_code"
        .split(' ')
        .find_map(|p| payload.pointer(p).and_then(Value::as_i64))
        .is_some_and(|c| c != 0)
        || ["/tool_response/is_error", "/is_error"]
            .iter()
            .find_map(|p| payload.pointer(p).and_then(Value::as_bool))
            .unwrap_or(false);
    if is_fail || (is_post && failed_flag) {
        let failure_text = ptr_str(
            "/error /tool_response/stderr /tool_response/stdout /tool_response/error /tool_response/output /tool_output /stderr /tool_response",
        )?;
        let error_sig = normalize_error_signature(failure_text)?;
        let remaining = DETECTOR_BUDGET.saturating_sub(started.elapsed());
        let diff_hash = fast_worktree_state_hash(worktree, &detector.tracked_paths, remaining);
        if let Some(cmd) = command_key(payload) {
            detector.last_failed_command = Some(cmd);
        }
        let trigger = detector.record_failure(diff_hash.clone(), error_sig, now);
        save_detector(&path, &detector);
        let trigger = trigger?;
        let (unified_diff, diff_evidence) = read_git_diff_bounded(worktree);
        let head = resolve_git_dir(worktree)
            .and_then(|d| read_regular_bounded(&d.join("HEAD"), 256))
            .and_then(|b| String::from_utf8(b).ok());
        let branch = head
            .as_deref()
            .and_then(|h| h.trim().strip_prefix("ref: "))
            .map(|r| r.strip_prefix("refs/heads/").unwrap_or(r));
        let manifest = build_failure_manifest(&FailureManifestInput {
            trigger: &trigger,
            worktree,
            branch,
            head_short: None,
            diff_tree_hash: &diff_hash,
            unified_diff: &unified_diff,
            diff_evidence,
            failing_output: failure_text,
            auth_edges: &[],
        });
        return Some(run_and_attach_cpu_probe(
            worktree,
            &detector.tracked_paths,
            &unified_diff,
            &manifest,
        ));
    }
    if is_post
        && agentscm::hub::hook::is_shell_tool(payload["tool_name"].as_str().unwrap_or(""))
        && !detector.history().is_empty()
    {
        let matches_failing = match (&detector.last_failed_command, command_key(payload)) {
            (Some(failed), Some(succeeded)) => failed == &succeeded,
            (None, _) => true,
            (Some(_), None) => false,
        };
        if matches_failing {
            detector.record_success(now);
            save_detector(&path, &detector);
        }
    }
    None
}

/// Hard CPU time budget for the deterministic prompt-contract symbol/syntax probe (#1155 M4).
pub const CPU_PROBE_BUDGET: Duration = Duration::from_millis(120);
/// Upper bound on lightweight AST mutation spot-check candidates per run.
pub const MAX_SPOT_CHECK_MUTANTS: usize = 8;

/// Prompt-contract expectations checked deterministically on CPU before burning an LLM turn.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptContract {
    #[serde(default)]
    pub required_symbols: Vec<String>,
    #[serde(default)]
    pub forbidden_patterns: Vec<String>,
    #[serde(default = "default_true")]
    pub check_balanced_delimiters: bool,
}

fn default_true() -> bool {
    true
}

fn read_contained_regular_file(wt: &Path, root: &Path, rel: &str) -> Option<(PathBuf, Vec<u8>)> {
    let p = wt.join(rel);
    fs::symlink_metadata(&p)
        .ok()
        .filter(|m| !m.file_type().is_symlink() && m.is_file())?;
    let c = fs::canonicalize(&p).ok().filter(|c| c.starts_with(root))?;
    read_regular_bounded(&c, MAX_HASHED_FILE_BYTES).map(|b| (c, b))
}

fn collect_probe_files(
    worktree: &Path,
    canon_root: &Path,
    tracked: &[String],
    unified_diff: &str,
    deadline: Instant,
) -> (Vec<(String, String)>, bool) {
    let mut cands: BTreeSet<String> = tracked.iter().cloned().collect();
    for h in parse_diff_summary(unified_diff).0 {
        cands.insert(h.path);
    }
    let mut complete = !cands.is_empty() && cands.len() <= MAX_TRACKED_PATHS;
    let (mut seen, mut out) = (BTreeSet::new(), Vec::new());
    for rel in cands.into_iter().take(MAX_TRACKED_PATHS) {
        if Instant::now() >= deadline {
            complete = false;
            break;
        }
        let Some((canon, content)) = read_contained_regular_file(worktree, canon_root, &rel)
            .and_then(|(c, b)| String::from_utf8(b).ok().map(|s| (c, s)))
        else {
            complete = false;
            continue;
        };
        if seen.insert(canon.clone()) {
            let d = canon.strip_prefix(canon_root).unwrap_or(&canon);
            out.push((d.to_string_lossy().replace('\\', "/"), content));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    (out, complete)
}

fn run_and_attach_cpu_probe(wt: &Path, tracked: &[String], diff: &str, manifest: &str) -> String {
    let deadline = Instant::now() + CPU_PROBE_BUDGET;
    let Ok(root) = fs::canonicalize(wt) else {
        return manifest.to_owned();
    };
    let (files, complete) = collect_probe_files(wt, &root, tracked, diff, deadline);
    let rem = deadline.saturating_duration_since(Instant::now());
    if files.is_empty() || rem.is_zero() {
        return manifest.to_owned();
    }
    let contract = PromptContract {
        check_balanced_delimiters: true,
        ..Default::default()
    };
    let mut probe = run_cpu_contract_probe(&files, &contract, rem);
    if !complete {
        probe.missing_symbols.clear();
        probe.passed =
            probe.timed_out || (probe.forbidden_hits.is_empty() && probe.syntax_errors.is_empty());
    }
    attach_probe_to_manifest(manifest, &probe, &[])
}

/// Output of the `<120ms` deterministic CPU symbol/syntax probe (#1155 M4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuProbeReport {
    pub passed: bool,
    pub missing_symbols: Vec<String>,
    pub forbidden_hits: Vec<String>,
    pub syntax_errors: Vec<String>,
    pub elapsed_ms: u64,
    pub timed_out: bool,
}

fn contains_identifier(haystack: &str, ident: &str) -> bool {
    if ident.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(ident) {
        let abs = start + pos;
        let end = abs + ident.len();
        let left_ok = abs == 0 || !is_word(bytes[abs - 1]);
        let right_ok = end == bytes.len() || !is_word(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn skip_char_literal(line: &str, i: usize) -> usize {
    let b = line.as_bytes();
    if b.get(i + 1) == Some(&b'\\') {
        return (i + 3..b.len().min(i + 16))
            .find(|&k| b[k] == b'\'')
            .map_or(i + 1, |k| k + 1);
    }
    let ok = i == 0 || !b[i - 1].is_ascii_digit();
    match line[i + 1..].chars().next().filter(|&c| ok && c != '\'') {
        Some(c) if b.get(i + 1 + c.len_utf8()) == Some(&b'\'') => i + 2 + c.len_utf8(),
        _ => i + 1,
    }
}

fn raw_end(r: &[u8], h: usize) -> bool {
    r[0] == b'"' && r.get(1..=h).is_some_and(|s| s.iter().all(|&c| c == b'#'))
}

fn raw_str(b: &[u8], i: usize) -> Option<(usize, usize)> {
    let id = |x: u8| x.is_ascii_alphanumeric() || x == b'_' || x >= 0x80;
    let ok =
        i == 0 || !id(b[i - 1]) || (matches!(b[i - 1], b'b' | b'c') && (i == 1 || !id(b[i - 2])));
    let h = (b[i] == b'r' && ok).then(|| b[i + 1..].iter().take_while(|&&c| c == b'#').count())?;
    (b.get(i + 1 + h) == Some(&b'"')).then_some((i + 2 + h, h))
}

fn check_delimiters(path: &str, src: &str) -> Option<String> {
    #[derive(Clone, Copy)]
    enum Span {
        Str(bool),
        Tick,
        Raw(usize),
        Blk(usize),
    }
    use Span::*;
    let ext = Path::new(path).extension()?.to_str()?.to_ascii_lowercase();
    if !matches!(
        ext.as_str(),
        "rs" | "c" | "cc" | "cpp" | "h" | "hpp" | "go" | "java" | "kt" | "swift" | "cs" | "json"
    ) {
        return None;
    }
    let (is_rs, is_go) = (ext == "rs", ext == "go");
    let is_c_like = matches!(ext.as_str(), "c" | "cc" | "cpp" | "h" | "hpp");
    // Fail open on raw/multiline string syntaxes that embed unescaped `"` delimiters.
    if (!is_rs && !is_go && ext != "json")
        && (src.contains("\"\"\"")
            || (is_c_like && src.contains("R\""))
            || (ext == "swift" && src.contains("#\""))
            || (ext == "cs" && src.contains("@\"")))
    {
        return None;
    }
    let (mut stack, mut span, mut in_line_comment) = (Vec::<(char, usize)>::new(), None, false);
    for (idx, raw_line) in src.lines().enumerate() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if in_line_comment {
            in_line_comment = is_c_like && line.ends_with('\\');
            continue;
        }
        let (line_no, b, mut i) = (idx + 1, line.as_bytes(), 0usize);
        if matches!(span, Some(Str(true))) {
            span = Some(Str(false));
        }
        while i < b.len() {
            let r = &b[i..];
            let (next, ni) = match span {
                Some(Blk(d)) if is_rs && r.starts_with(b"/*") => (Some(Blk(d + 1)), i + 2),
                Some(Blk(d)) if r.starts_with(b"*/") => ((d > 1).then_some(Blk(d - 1)), i + 2),
                Some(Raw(h)) if raw_end(r, h) => (None, i + 1 + h),
                Some(Tick) if b[i] == b'`' => (None, i + 1),
                Some(Str(true)) => (Some(Str(false)), i + 1),
                Some(Str(false)) if b[i] == b'\\' => (Some(Str(true)), i + 1),
                Some(Str(false)) if b[i] == b'"' => (None, i + 1),
                Some(s) => (Some(s), i + 1),
                None if r.starts_with(b"//") => {
                    in_line_comment = is_c_like && line.ends_with('\\');
                    (None, b.len())
                }
                None if r.starts_with(b"/*") => (Some(Blk(1)), i + 2),
                None if is_go && b[i] == b'`' => (Some(Tick), i + 1),
                None if is_rs && let Some((ni, h)) = raw_str(b, i) => (Some(Raw(h)), ni),
                None if b[i] == b'"' => (Some(Str(false)), i + 1),
                None if b[i] == b'\'' => (None, skip_char_literal(line, i)),
                None => (None, 0),
            };
            if ni > 0 {
                (span, i) = (next, ni);
                continue;
            }
            let ch = b[i] as char;
            i += 1;
            match ch {
                '(' | '{' | '[' => stack.push((ch, line_no)),
                ')' | '}' | ']' => {
                    let expected = match ch {
                        ')' => '(',
                        '}' => '{',
                        _ => '[',
                    };
                    match stack.pop() {
                        Some((open, _)) if open == expected => {}
                        _ => {
                            return Some(format!("{path}:{line_no}: unexpected closing `{ch}`"));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if let Some((open, line_no)) = stack.last() {
        return Some(format!("{path}:{line_no}: unclosed `{open}`"));
    }
    None
}

/// Runs the `<120ms` deterministic CPU symbol/syntax prompt-contract probe (#1155 M4).
pub fn run_cpu_contract_probe(
    files: &[(String, String)],
    contract: &PromptContract,
    budget: Duration,
) -> CpuProbeReport {
    let started = Instant::now();
    let mut found_symbols = BTreeSet::new();
    let mut forbidden_hits = Vec::new();
    let mut syntax_errors = Vec::new();
    let mut timed_out = false;

    for (path, content) in files {
        if started.elapsed() >= budget {
            timed_out = true;
            break;
        }
        for sym in &contract.required_symbols {
            if !found_symbols.contains(sym) && contains_identifier(content, sym) {
                found_symbols.insert(sym.clone());
            }
        }
        if !contract.forbidden_patterns.is_empty() {
            for (idx, line) in content.lines().enumerate() {
                for pat in &contract.forbidden_patterns {
                    if !pat.is_empty() && line.contains(pat) && forbidden_hits.len() < 16 {
                        forbidden_hits.push(format!("{path}:{}: forbidden `{pat}`", idx + 1));
                    }
                }
            }
        }
        if contract.check_balanced_delimiters
            && let Some(err) = check_delimiters(path, content)
            && syntax_errors.len() < 16
        {
            syntax_errors.push(err);
        }
    }

    let missing_symbols: Vec<String> = if timed_out {
        Vec::new()
    } else {
        contract
            .required_symbols
            .iter()
            .filter(|sym| !found_symbols.contains(*sym))
            .cloned()
            .collect()
    };
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let passed = timed_out
        || (missing_symbols.is_empty() && forbidden_hits.is_empty() && syntax_errors.is_empty());

    CpuProbeReport {
        passed,
        missing_symbols,
        forbidden_hits,
        syntax_errors,
        elapsed_ms,
        timed_out,
    }
}

/// One lightweight single-operator CPU AST mutation spot-check candidate (#1155 M4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MutationSpotCheck {
    pub path: String,
    pub line: usize,
    pub original: String,
    pub mutated: String,
    pub rule: &'static str,
}

const MUTATION_RULES: [(&str, &str, &str); 5] = [
    (" == ", " != ", "eq_to_ne"),
    (" >= ", " > ", "ge_to_gt"),
    (" && ", " || ", "and_to_or"),
    (" true", " false", "bool_flip_true"),
    (" false", " true", "bool_flip_false"),
];

/// Generates up to `max_mutants` (capped at `MAX_SPOT_CHECK_MUTANTS`) deterministic single-operator
/// mutation spot-check candidates within the CPU budget. Returns empty when `max_mutants == 0`.
pub fn run_cpu_mutation_spot_check(
    files: &[(String, String)],
    max_mutants: usize,
    budget: Duration,
) -> Vec<MutationSpotCheck> {
    let limit = max_mutants.min(MAX_SPOT_CHECK_MUTANTS);
    if limit == 0 {
        return Vec::new();
    }
    let started = Instant::now();
    let mut out = Vec::with_capacity(limit);
    'outer: for (path, content) in files {
        for (idx, line) in content.lines().enumerate() {
            if started.elapsed() >= budget {
                break 'outer;
            }
            let trimmed = line.trim();
            if trimmed.starts_with("//") || trimmed.is_empty() {
                continue;
            }
            for (from, to, rule) in MUTATION_RULES {
                if let Some(pos) = line.find(from) {
                    let mut mutated = String::with_capacity(line.len() + to.len());
                    mutated.push_str(&line[..pos]);
                    mutated.push_str(to);
                    mutated.push_str(&line[pos + from.len()..]);
                    out.push(MutationSpotCheck {
                        path: path.clone(),
                        line: idx + 1,
                        original: trimmed.to_owned(),
                        mutated: mutated.trim().to_owned(),
                        rule,
                    });
                    if out.len() >= limit {
                        break 'outer;
                    }
                    break;
                }
            }
        }
    }
    out
}

/// Integrates a `CpuProbeReport` (and optional mutation spot-checks) into an existing
/// `<=600`-token failure manifest while strictly preserving `MAX_MANIFEST_CHARS`.
pub fn attach_probe_to_manifest(
    manifest: &str,
    probe: &CpuProbeReport,
    mutants: &[MutationSpotCheck],
) -> String {
    if probe.passed && mutants.is_empty() {
        return manifest.to_owned();
    }
    let mut section = String::from("\nCPU probe:");
    if !probe.missing_symbols.is_empty() {
        section.push_str(&format!(" missing=[{}]", probe.missing_symbols.join(", ")));
    }
    if !probe.forbidden_hits.is_empty() {
        section.push_str(&format!(" forbidden=[{}]", probe.forbidden_hits.join("; ")));
    }
    if !probe.syntax_errors.is_empty() {
        section.push_str(&format!(" syntax=[{}]", probe.syntax_errors.join("; ")));
    }
    if !mutants.is_empty() {
        section.push_str(&format!(" spot_mutants={}", mutants.len()));
    }
    let manifest = redact_str(&strip_ansi(manifest));
    let section = redact_str(&strip_ansi(&section));
    let combined = format!("{manifest}{section}");
    if combined.len() <= MAX_MANIFEST_CHARS && estimate_tokens(&combined) <= MAX_MANIFEST_TOKENS {
        return combined;
    }
    let suffix = truncate_chars(&section, 240);
    let mut end = manifest
        .len()
        .min(MAX_MANIFEST_CHARS.saturating_sub(suffix.len() + 3));
    loop {
        while end > 0 && !manifest.is_char_boundary(end) {
            end -= 1;
        }
        let candidate = format!("{}...{suffix}", &manifest[..end]);
        if candidate.len() <= MAX_MANIFEST_CHARS
            && estimate_tokens(&candidate) <= MAX_MANIFEST_TOKENS
        {
            return candidate;
        }
        if end == 0 {
            return suffix;
        }
        end = end.saturating_sub(16);
    }
}

#[cfg(test)]
#[path = "thrash_breaker_test.rs"]
mod tests;
