//! Zero-token local savings ledger and 1-line `SessionEnd` terminal receipt (#1260).
//!
//! Records lightweight JSONL events under `<config_dir>/savings.jsonl` whenever a local runtime
//! mechanism fires (0 LLM tokens, `<1ms` local I/O, strict fail-open) and renders a compact
//! 1-line terminal summary at `SessionEnd` strictly separating **Measured** counts from
//! **Estimated** avoided tokens per `docs/agentscm-ai/savings-methodology.md`.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const LEDGER_FILE: &str = "savings.jsonl";
const ROTATED_LEDGER_FILE: &str = "savings.jsonl.1";
const MAX_LEDGER_BYTES: u64 = 1024 * 1024;
const MAX_SESSION_LEN: usize = 128;
const SECS_7D: u64 = 7 * 86_400;
const SECS_30D: u64 = 30 * 86_400;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavingsKind {
    DiscoverySlice,
    ThrashHalt,
    AstAutoMerge,
    CompactVeto,
    McpCompact,
}

impl SavingsKind {
    /// Conservative per-event estimated token savings (labeled `Estimated`, never `Measured`).
    pub fn default_est_tokens(self) -> u64 {
        agentscm::savings_guesses::tokens_per_event(self.count_key())
    }

    /// The kind's count field in `SessionSavingsSummary` and the Hub's runtime savings counts.
    pub const fn count_key(self) -> &'static str {
        match self {
            Self::DiscoverySlice => "discovery_slices",
            Self::ThrashHalt => "thrash_halts",
            Self::AstAutoMerge => "ast_auto_merges",
            Self::CompactVeto => "compact_vetoes",
            Self::McpCompact => "mcp_compacts",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavingsEvent {
    pub ts: u64,
    pub session: String,
    pub kind: SavingsKind,
    pub est_tokens_saved: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSavingsSummary {
    pub discovery_slices: u64,
    pub thrash_halts: u64,
    pub ast_auto_merges: u64,
    pub compact_vetoes: u64,
    pub mcp_compacts: u64,
    pub est_tokens_saved: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerOverview {
    pub status: String,
    pub skipped_lines: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub last_7d: SessionSavingsSummary,
    pub last_30d: SessionSavingsSummary,
    pub all_time: SessionSavingsSummary,
    pub sessions_7d: u64,
    pub sessions_30d: u64,
    pub sessions_all_time: u64,
}

impl Default for LedgerOverview {
    fn default() -> Self {
        Self::empty()
    }
}

impl LedgerOverview {
    pub fn empty() -> Self {
        Self {
            status: "empty".to_owned(),
            skipped_lines: 0,
            note: None,
            last_7d: SessionSavingsSummary::default(),
            last_30d: SessionSavingsSummary::default(),
            all_time: SessionSavingsSummary::default(),
            sessions_7d: 0,
            sessions_30d: 0,
            sessions_all_time: 0,
        }
    }

    pub fn unreadable(note: impl Into<String>) -> Self {
        Self {
            status: "unreadable".to_owned(),
            skipped_lines: 0,
            note: Some(note.into()),
            last_7d: SessionSavingsSummary::default(),
            last_30d: SessionSavingsSummary::default(),
            all_time: SessionSavingsSummary::default(),
            sessions_7d: 0,
            sessions_30d: 0,
            sessions_all_time: 0,
        }
    }
}

impl SessionSavingsSummary {
    fn record(&mut self, ev: &SavingsEvent) {
        match ev.kind {
            SavingsKind::DiscoverySlice => self.discovery_slices += 1,
            SavingsKind::ThrashHalt => self.thrash_halts += 1,
            SavingsKind::AstAutoMerge => self.ast_auto_merges += 1,
            SavingsKind::CompactVeto => self.compact_vetoes += 1,
            SavingsKind::McpCompact => self.mcp_compacts += 1,
        }
        self.est_tokens_saved = self.est_tokens_saved.saturating_add(ev.est_tokens_saved);
    }

    pub fn total_events(&self) -> u64 {
        self.discovery_slices
            + self.thrash_halts
            + self.ast_auto_merges
            + self.compact_vetoes
            + self.mcp_compacts
    }

    pub fn format_one_line(&self) -> Option<String> {
        if self.total_events() == 0 {
            return None;
        }
        let mut parts = Vec::new();
        let mut push = |n: u64, sing: &str, plur: &str| {
            if n > 0 {
                parts.push(format!("{n} {}", if n == 1 { sing } else { plur }));
            }
        };
        push(self.discovery_slices, "discovery slice", "discovery slices");
        push(self.thrash_halts, "thrash halt", "thrash halts");
        push(self.ast_auto_merges, "AST auto-merge", "AST auto-merges");
        push(self.compact_vetoes, "compaction veto", "compaction vetoes");
        push(
            self.mcp_compacts,
            "0-tool MCP session",
            "0-tool MCP sessions",
        );
        Some(format!(
            "AgentSCM session summary — Measured: {} | Estimated: ~{} tokens avoided",
            parts.join(", "),
            format_commas(self.est_tokens_saved),
        ))
    }
}

pub(crate) fn format_commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn ledger_path(config_dir: &Path) -> PathBuf {
    config_dir.join(LEDGER_FILE)
}

fn rotated_ledger_path(config_dir: &Path) -> PathBuf {
    config_dir.join(ROTATED_LEDGER_FILE)
}

fn valid_session(session: &str) -> bool {
    !session.is_empty()
        && session.len() <= MAX_SESSION_LEN
        && !session.chars().any(char::is_control)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn is_private_regular(meta: &fs::Metadata) -> bool {
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if meta.permissions().mode() & 0o077 != 0 {
            return false;
        }
    }
    true
}

/// Appends one zero-token savings event to `<config_dir>/savings.jsonl` (strict fail-open).
pub fn record_event(config_dir: &Path, session: &str, kind: SavingsKind) {
    if !valid_session(session) {
        return;
    }
    let _ = fs::create_dir_all(config_dir);
    let path = ledger_path(config_dir);
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() || !is_private_regular(&meta) {
            return;
        }
        if meta.len() >= MAX_LEDGER_BYTES {
            let _ = fs::rename(&path, rotated_ledger_path(config_dir));
        }
    }
    let ev = SavingsEvent {
        ts: now_unix(),
        session: session.to_owned(),
        kind,
        est_tokens_saved: kind.default_est_tokens(),
    };
    let Ok(mut line) = serde_json::to_string(&ev) else {
        return;
    };
    line.push('\n');
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    if let Ok(mut f) = opts.open(&path)
        && f.metadata().is_ok_and(|m| is_private_regular(&m))
    {
        let _ = f.write_all(line.as_bytes());
    }
}

enum LedgerRead {
    Missing,
    Ok(String),
    Unreadable(String),
}

fn read_ledger_file(path: &Path) -> LedgerRead {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut f = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return LedgerRead::Missing,
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return LedgerRead::Unreadable("ledger file is a symlink".to_owned());
        }
        Err(e) => return LedgerRead::Unreadable(format!("could not open ledger: {e}")),
    };
    let meta = match f.metadata() {
        Ok(m) => m,
        Err(e) => return LedgerRead::Unreadable(format!("could not stat ledger: {e}")),
    };
    if !is_private_regular(&meta) {
        return LedgerRead::Unreadable(
            "ledger file is not a private regular file (expected mode 0600)".to_owned(),
        );
    }
    if meta.len() > MAX_LEDGER_BYTES * 2 {
        return LedgerRead::Unreadable(format!(
            "ledger file exceeds {} byte safety cap",
            MAX_LEDGER_BYTES * 2
        ));
    }
    let mut text = String::new();
    match std::io::Read::read_to_string(&mut f, &mut text) {
        Ok(_) => LedgerRead::Ok(text),
        Err(e) => LedgerRead::Unreadable(format!("could not read ledger: {e}")),
    }
}

/// Summarizes recorded savings events for `session` from rotated and current ledger files.
pub fn summarize_session(config_dir: &Path, session: &str) -> SessionSavingsSummary {
    let mut out = SessionSavingsSummary::default();
    if !valid_session(session) {
        return out;
    }
    for path in [rotated_ledger_path(config_dir), ledger_path(config_dir)] {
        let LedgerRead::Ok(text) = read_ledger_file(&path) else {
            continue;
        };
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(ev) = serde_json::from_str::<SavingsEvent>(line) else {
                continue;
            };
            if ev.session != session {
                continue;
            }
            out.record(&ev);
        }
    }
    out
}

/// Summarizes recorded savings events across 7d, 30d, and all-time windows (strict fail-open).
pub fn summarize_windows(config_dir: &Path, now_secs: u64) -> LedgerOverview {
    let rotated = read_ledger_file(&rotated_ledger_path(config_dir));
    let current = read_ledger_file(&ledger_path(config_dir));

    let mut texts: Vec<String> = Vec::with_capacity(2);
    let mut rotated_error: Option<String> = None;

    match current {
        LedgerRead::Unreadable(reason) => return LedgerOverview::unreadable(reason),
        LedgerRead::Missing => match rotated {
            LedgerRead::Missing => return LedgerOverview::empty(),
            LedgerRead::Unreadable(reason) => return LedgerOverview::unreadable(reason),
            LedgerRead::Ok(text) => texts.push(text),
        },
        LedgerRead::Ok(cur_text) => {
            match rotated {
                LedgerRead::Missing => {}
                LedgerRead::Ok(rot_text) => texts.push(rot_text),
                LedgerRead::Unreadable(reason) => rotated_error = Some(reason),
            }
            texts.push(cur_text);
        }
    }

    let mut out = LedgerOverview::empty();
    let cutoff_7d = now_secs.saturating_sub(SECS_7D);
    let cutoff_30d = now_secs.saturating_sub(SECS_30D);
    let mut seen_7d = HashSet::new();
    let mut seen_30d = HashSet::new();
    let mut seen_all = HashSet::new();
    for text in &texts {
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(ev) = serde_json::from_str::<SavingsEvent>(line) else {
                out.skipped_lines += 1;
                continue;
            };
            if !valid_session(&ev.session) {
                out.skipped_lines += 1;
                continue;
            }
            out.all_time.record(&ev);
            seen_all.insert(ev.session.clone());
            if ev.ts >= cutoff_30d {
                out.last_30d.record(&ev);
                seen_30d.insert(ev.session.clone());
            }
            if ev.ts >= cutoff_7d {
                out.last_7d.record(&ev);
                seen_7d.insert(ev.session);
            }
        }
    }
    out.sessions_7d = seen_7d.len() as u64;
    out.sessions_30d = seen_30d.len() as u64;
    out.sessions_all_time = seen_all.len() as u64;

    if out.skipped_lines > 0 || rotated_error.is_some() {
        out.status = "partial".to_owned();
        let mut notes = Vec::new();
        if out.skipped_lines > 0 {
            let word = if out.skipped_lines == 1 {
                "line"
            } else {
                "lines"
            };
            notes.push(format!("{} corrupt {word} skipped", out.skipped_lines));
        }
        if let Some(reason) = rotated_error {
            notes.push(format!("rotated ledger unreadable: {reason}"));
        }
        out.note = Some(notes.join("; "));
    } else if out.all_time.total_events() == 0 {
        out.status = "empty".to_owned();
    } else {
        out.status = "ok".to_owned();
    }
    out
}

/// Returns the 1-line `SessionEnd` terminal receipt for `session`, or `None` if 0 events fired.
pub fn session_end_receipt(config_dir: &Path, session: &str) -> Option<String> {
    summarize_session(config_dir, session).format_one_line()
}

#[cfg(test)]
#[path = "savings_ledger_test.rs"]
mod tests;
