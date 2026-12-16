//! Zero-token local savings ledger and 1-line `SessionEnd` terminal receipt (#1260).
//!
//! Records lightweight JSONL events under `<config_dir>/savings.jsonl` whenever a local runtime
//! mechanism fires (0 LLM tokens, `<1ms` local I/O, strict fail-open) and renders a compact
//! 1-line terminal summary at `SessionEnd` strictly separating **Measured** counts from
//! **Estimated** avoided tokens per `docs/agentscm-ai/savings-methodology.md`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const LEDGER_FILE: &str = "savings.jsonl";
const MAX_LEDGER_BYTES: u64 = 1024 * 1024;
const MAX_SESSION_LEN: usize = 128;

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
    pub const fn default_est_tokens(self) -> u64 {
        match self {
            Self::DiscoverySlice => 400,
            Self::ThrashHalt => 2_500,
            Self::AstAutoMerge => 1_500,
            Self::CompactVeto => 4_000,
            Self::McpCompact => 800,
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionSavingsSummary {
    pub discovery_slices: u64,
    pub thrash_halts: u64,
    pub ast_auto_merges: u64,
    pub compact_vetoes: u64,
    pub mcp_compacts: u64,
    pub est_tokens_saved: u64,
}

impl SessionSavingsSummary {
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
            "compact MCP session",
            "compact MCP sessions",
        );
        Some(format!(
            "AgentSCM session summary — Measured: {} | Estimated: ~{} tokens avoided",
            parts.join(", "),
            format_commas(self.est_tokens_saved),
        ))
    }
}

fn format_commas(n: u64) -> String {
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
            let _ = fs::rename(&path, config_dir.join("savings.jsonl.1"));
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

/// Summarizes recorded savings events for `session` from `<config_dir>/savings.jsonl`.
pub fn summarize_session(config_dir: &Path, session: &str) -> SessionSavingsSummary {
    let mut out = SessionSavingsSummary::default();
    if !valid_session(session) {
        return out;
    }
    let path = ledger_path(config_dir);
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let Ok(mut f) = opts.open(&path) else {
        return out;
    };
    let Ok(meta) = f.metadata() else {
        return out;
    };
    if !is_private_regular(&meta) || meta.len() > MAX_LEDGER_BYTES * 2 {
        return out;
    }
    let mut text = String::new();
    if std::io::Read::read_to_string(&mut f, &mut text).is_err() {
        return out;
    }
    for line in text.lines() {
        let Ok(ev) = serde_json::from_str::<SavingsEvent>(line) else {
            continue;
        };
        if ev.session != session {
            continue;
        }
        match ev.kind {
            SavingsKind::DiscoverySlice => out.discovery_slices += 1,
            SavingsKind::ThrashHalt => out.thrash_halts += 1,
            SavingsKind::AstAutoMerge => out.ast_auto_merges += 1,
            SavingsKind::CompactVeto => out.compact_vetoes += 1,
            SavingsKind::McpCompact => out.mcp_compacts += 1,
        }
        out.est_tokens_saved = out.est_tokens_saved.saturating_add(ev.est_tokens_saved);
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
