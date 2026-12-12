//! Bounded, single-line repository constraint digest read from `.agentscm/constraints.txt`.
//!
//! Repositories can commit a tiny `.agentscm/constraints.txt` file at the repository root so
//! agents receive hard repository invariants (surface caps, test placement, PR rules) immediately
//! at `SessionStart` and MCP `initialize` / `agentscm_start`, without extra tool calls or Hub
//! schema changes.

use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

/// Directory under a repository root holding `.agentscm/constraints.txt`.
const CONSTRAINTS_DIR: &str = ".agentscm";
/// Filename inside `.agentscm/` holding the committed constraint digest.
const CONSTRAINTS_FILE: &str = "constraints.txt";
/// Maximum byte length accepted when reading `.agentscm/constraints.txt`.
pub const MAX_FILE_BYTES: u64 = 1024;
/// Maximum character length of the sanitized single-line digest.
pub const MAX_DIGEST_CHARS: usize = 300;
/// Prefix prepended when injecting the digest into agent startup context or MCP replies.
pub const DIGEST_PREFIX: &str = "Repository constraints: ";

/// Read and sanitize `.agentscm/constraints.txt` directly under `root`.
///
/// Returns `None` when the file is missing, unreadable, a symlink (or under a symlinked
/// `.agentscm` directory), not a regular file, larger than [`MAX_FILE_BYTES`], invalid UTF-8, or
/// empty after stripping comments and control characters.
pub fn read_digest(root: &Path) -> Option<String> {
    let dir = root.join(CONSTRAINTS_DIR);
    let dir_meta = fs::symlink_metadata(&dir).ok()?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return None;
    }

    let path = dir.join(CONSTRAINTS_FILE);
    let path_meta = fs::symlink_metadata(&path).ok()?;
    if path_meta.file_type().is_symlink()
        || !path_meta.is_file()
        || path_meta.len() > MAX_FILE_BYTES
    {
        return None;
    }

    let file = File::open(&path).ok()?;
    let opened_meta = file.metadata().ok()?;
    if !opened_meta.is_file() || opened_meta.len() > MAX_FILE_BYTES {
        return None;
    }

    let mut bytes = Vec::with_capacity(opened_meta.len().min(MAX_FILE_BYTES) as usize);
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return None;
    }

    let raw = String::from_utf8(bytes).ok()?;
    sanitize_digest(&raw)
}

/// Resolve the Git repository root for `cwd` (falling back to `cwd`) and read its constraint
/// digest, if present.
pub fn read_digest_from_dir(cwd: &Path) -> Option<String> {
    let root = crate::intent_cli::repo_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    read_digest(&root)
}

/// Format a sanitized digest as the startup/MCP note line.
pub fn format_note(digest: &str) -> String {
    format!("{DIGEST_PREFIX}{digest}")
}

/// Read `.agentscm/constraints.txt` from `cwd`'s repository root and format it as a note line.
pub fn read_note_from_dir(cwd: &Path) -> Option<String> {
    read_digest_from_dir(cwd).map(|digest| format_note(&digest))
}

/// Sanitize raw constraint file contents into a single bounded line (at most [`MAX_DIGEST_CHARS`]
/// Unicode scalar values).
///
/// Blank lines and `#`-prefixed comment lines are skipped, control characters are stripped,
/// remaining lines and whitespace runs are collapsed into single ASCII spaces, and overly long
/// digests are truncated with an ASCII ellipsis (`...`) so the result fits within
/// [`MAX_DIGEST_CHARS`].
pub fn sanitize_digest(raw: &str) -> Option<String> {
    let mut parts = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cleaned: String = trimmed
            .chars()
            .filter_map(|ch| {
                if ch.is_whitespace() {
                    Some(' ')
                } else if ch.is_control() {
                    None
                } else {
                    Some(ch)
                }
            })
            .collect();
        for token in cleaned.split_whitespace() {
            parts.push(token.to_owned());
        }
    }
    if parts.is_empty() {
        return None;
    }
    let joined = parts.join(" ");
    if joined.chars().count() <= MAX_DIGEST_CHARS {
        return Some(joined);
    }
    let keep = MAX_DIGEST_CHARS.saturating_sub(3);
    let truncated: String = joined.chars().take(keep).collect();
    let trimmed = truncated.trim_end();
    if trimmed.is_empty() {
        return None;
    }
    Some(format!("{trimmed}..."))
}

#[cfg(test)]
#[path = "repo_constraints_test.rs"]
mod tests;
