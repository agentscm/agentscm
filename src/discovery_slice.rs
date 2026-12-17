//! Pure-Rust live-worktree lexical/BM25 surgical discovery slice (#1154).
//!
//! Zero proprietary `agentscm/discovery` or Tree-sitter runtime dependencies, zero Hub surface
//! growth. Designed to be served in-memory by `client_daemon.rs` within `<50ms` p95, emitting a
//! deterministic `<=400`-token user-turn suffix map that never mutates static system prefixes.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;
use sha2::{Digest, Sha256};

pub const MAX_SLICE_TOKENS: usize = 400;
pub const MAX_SLICE_CHARS: usize = 1_400;
pub const SLICE_BUDGET: Duration = Duration::from_millis(45);

const MAX_INDEXED_FILES: usize = 4_096;
const MAX_CACHED_WORKTREES: usize = 8;
const MAX_FILE_BYTES: u64 = 256 * 1024;
const MAX_RESULTS: usize = 8;
const MAX_SYMBOLS_PER_FILE: usize = 64;
const BM25_K1: f64 = 1.5;
const BM25_B: f64 = 0.75;

const SKIP_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".next",
    "dist",
    "build",
    ".venv",
    "__pycache__",
    ".claude",
    ".agentscm",
];

const SOURCE_EXTS: &[&str] = &[
    "rs", "ts", "tsx", "js", "jsx", "mjs", "py", "go", "swift", "astro", "sql", "sh", "toml",
    "yaml", "yml", "md",
];

/// A single lexically extracted symbol or enum variant from a live worktree file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SymbolEntry {
    pub line: usize,
    pub name: String,
    pub signature: String,
}

#[derive(Clone, Debug)]
struct IndexedFile {
    rel_path: String,
    len: u64,
    mtime: Option<SystemTime>,
    term_freqs: HashMap<String, u32>,
    doc_len: u32,
    symbols: Vec<SymbolEntry>,
}

/// Result of a live-worktree BM25 surgical discovery query.
#[derive(Clone, Debug, PartialEq)]
pub struct SliceHit {
    pub path: String,
    pub score: f64,
    pub symbols: Vec<SymbolEntry>,
}

/// In-memory live-worktree inverted index with mtime/len freshness validation.
#[derive(Clone, Debug)]
pub struct LiveWorktreeIndex {
    root: PathBuf,
    files: BTreeMap<String, IndexedFile>,
    df: HashMap<String, u32>,
    total_doc_len: u64,
}

impl LiveWorktreeIndex {
    fn empty(canon: PathBuf) -> Self {
        Self {
            root: canon,
            files: BTreeMap::new(),
            df: HashMap::new(),
            total_doc_len: 0,
        }
    }

    /// Build an initial in-memory index of `root` within `budget` (fail-open on errors).
    pub fn build(root: &Path, budget: Duration) -> Option<Self> {
        let canon = fs::canonicalize(root).ok()?;
        let mut idx = Self::empty(canon);
        idx.refresh(budget);
        Some(idx)
    }

    /// Build an index for `root` in a single pass prioritizing `prompt` terms, and render a
    /// deterministic `<=400`-token discovery slice within `budget`.
    pub fn build_for_prompt(
        root: &Path,
        prompt: &str,
        budget: Duration,
    ) -> Option<(Self, Option<String>)> {
        let canon = fs::canonicalize(root).ok()?;
        let mut idx = Self::empty(canon);
        let slice = idx.slice_for_prompt(prompt, budget);
        Some((idx, slice))
    }

    pub fn indexed_file_count(&self) -> usize {
        self.files.len()
    }

    /// Re-scan the live working tree within `budget`, updating any modified or newly added files
    /// and removing deleted files so uncommitted edits are always reflected.
    pub fn refresh(&mut self, budget: Duration) {
        self.refresh_with_terms(&[], budget);
    }

    /// Re-scan the live working tree within `budget`, reading/indexing paths that match `terms`
    /// first so cold invocations in large monorepos do not starve deep directories.
    pub fn refresh_with_terms(&mut self, terms: &[String], budget: Duration) {
        let started = Instant::now();
        // Reserve part of the refresh budget when query terms are present so walking a huge tree
        // cannot starve opening and indexing the matching paths found so far.
        let walk_budget = if terms.is_empty() {
            budget
        } else {
            budget.mul_f32(0.6)
        };
        let mut seen = BTreeMap::new();
        let mut priority_dirs = VecDeque::new();
        let mut normal_dirs = VecDeque::from([self.root.clone()]);
        let mut count = 0usize;
        let mut truncated = false;

        while let Some(dir) = priority_dirs
            .pop_front()
            .or_else(|| normal_dirs.pop_front())
        {
            if started.elapsed() >= walk_budget || count >= MAX_INDEXED_FILES {
                truncated = true;
                break;
            }
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                if started.elapsed() >= walk_budget || count >= MAX_INDEXED_FILES {
                    truncated = true;
                    break;
                }
                let path = entry.path();
                let name = entry.file_name();
                let (Some(name_str), Some(is_dir)) = (name.to_str(), entry_is_dir(&entry, &path))
                else {
                    continue;
                };
                if is_dir {
                    if !SKIP_DIRS.contains(&name_str) && !name_str.starts_with('.') {
                        if !terms.is_empty() && path_match_priority(name_str, terms) > 1 {
                            priority_dirs.push_back(path);
                        } else {
                            normal_dirs.push_back(path);
                        }
                    }
                    continue;
                }
                if !is_source_path(&path) {
                    continue;
                }
                let Ok(rel) = path.strip_prefix(&self.root) else {
                    continue;
                };
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                count += 1;
                seen.insert(rel_str, path);
            }
        }

        // Only prune deleted files when the walk completed without hitting budget or file cap.
        let walk_complete = !truncated
            && priority_dirs.is_empty()
            && normal_dirs.is_empty()
            && count < MAX_INDEXED_FILES;
        let mut changed = false;
        if walk_complete {
            let before = self.files.len();
            self.files.retain(|k, _| seen.contains_key(k));
            changed |= self.files.len() != before;
        }

        let mut candidates: Vec<(u32, String, PathBuf)> = seen
            .into_iter()
            .map(|(rel, abs)| {
                let priority = if terms.is_empty() {
                    0
                } else {
                    path_match_priority(&rel, terms)
                };
                (priority, rel, abs)
            })
            .collect();
        if !terms.is_empty() {
            candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        }

        for (_, rel, abs) in candidates {
            if started.elapsed() >= budget {
                break;
            }
            let Ok(meta) = fs::symlink_metadata(&abs) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_FILE_BYTES {
                continue;
            }
            let len = meta.len();
            let mtime = meta.modified().ok();
            let fresh = self
                .files
                .get(&rel)
                .is_some_and(|f| f.len == len && f.mtime == mtime);
            if fresh {
                continue;
            }
            if let Some(indexed) = index_file(&abs, &rel, len, mtime) {
                self.files.insert(rel, indexed);
                changed = true;
            }
        }

        if changed {
            self.rebuild_df();
        }
    }

    /// Incrementally refresh a single relative path on demand (e.g., after an edit event).
    pub fn refresh_path(&mut self, rel_path: &str) {
        let norm = rel_path.replace('\\', "/");
        let abs = self.root.join(&norm);
        let Ok(meta) = fs::symlink_metadata(&abs) else {
            if self.files.remove(&norm).is_some() {
                self.rebuild_df();
            }
            return;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_FILE_BYTES {
            return;
        }
        let Ok(canon) = fs::canonicalize(&abs) else {
            return;
        };
        if !canon.starts_with(&self.root) {
            return;
        }
        if let Some(indexed) = index_file(&canon, &norm, meta.len(), meta.modified().ok()) {
            self.files.insert(norm, indexed);
            self.rebuild_df();
        }
    }

    fn rebuild_df(&mut self) {
        self.df.clear();
        self.total_doc_len = 0;
        for file in self.files.values() {
            self.total_doc_len += u64::from(file.doc_len);
            for term in file.term_freqs.keys() {
                *self.df.entry(term.clone()).or_insert(0) += 1;
            }
        }
    }

    /// Query the live index using Okapi BM25 + exact symbol/path boosts, returning top hits.
    pub fn query(&self, prompt: &str, max_hits: usize) -> Vec<SliceHit> {
        let q_terms = tokenize_query(prompt);
        if q_terms.is_empty() || self.files.is_empty() {
            return Vec::new();
        }
        let n = self.files.len() as f64;
        let avgdl = (self.total_doc_len as f64 / n).max(1.0);
        let limit = max_hits.min(MAX_RESULTS);
        let mut candidates: Vec<(f64, &IndexedFile)> = Vec::new();

        for file in self.files.values() {
            let dl = f64::from(file.doc_len).max(1.0);
            let mut score = 0.0;
            for qt in &q_terms {
                if let Some(&tf_u32) = file.term_freqs.get(qt) {
                    let tf = f64::from(tf_u32);
                    let df = f64::from(*self.df.get(qt).unwrap_or(&1));
                    let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
                    let denom = tf + BM25_K1 * (1.0 - BM25_B + BM25_B * (dl / avgdl));
                    score += idf * ((tf * (BM25_K1 + 1.0)) / denom);
                }
            }
            if score <= 0.0 {
                continue;
            }
            let path_lower = file.rel_path.to_ascii_lowercase();
            if q_terms
                .iter()
                .any(|qt| qt.len() >= 4 && path_lower.contains(qt))
            {
                score *= 1.35;
            }
            candidates.push((score, file));
        }

        candidates.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| a.1.rel_path.cmp(&b.1.rel_path))
        });
        candidates.truncate((limit * 8).max(32));

        let mut hits = Vec::with_capacity(candidates.len());
        for (mut score, file) in candidates {
            // Rank symbols within the top BM25 candidates by query term overlap.
            let mut ranked_syms: Vec<(usize, &SymbolEntry)> = file
                .symbols
                .iter()
                .map(|sym| {
                    let sym_terms = tokenize_text(&sym.signature);
                    let overlap = q_terms
                        .iter()
                        .filter(|qt| sym_terms.iter().any(|st| st == *qt))
                        .count();
                    let exact = q_terms.iter().any(|qt| sym.name.eq_ignore_ascii_case(qt));
                    (overlap + usize::from(exact) * 3, sym)
                })
                .filter(|(m, _)| *m > 0)
                .collect();
            ranked_syms.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.line.cmp(&b.1.line)));
            if let Some((top_sym_boost, _)) = ranked_syms.first() {
                score *= 1.0 + (*top_sym_boost as f64).min(4.0) * 0.35;
            }
            let top_syms: Vec<SymbolEntry> = ranked_syms
                .into_iter()
                .take(4)
                .map(|(_, s)| s.clone())
                .collect();
            let symbols = if top_syms.is_empty() {
                file.symbols.iter().take(2).cloned().collect()
            } else {
                top_syms
            };
            hits.push(SliceHit {
                path: file.rel_path.clone(),
                score,
                symbols,
            });
        }

        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.path.cmp(&b.path))
        });
        hits.truncate(limit);
        hits
    }

    /// Refresh live working-tree freshness within `budget` and render a deterministic
    /// `<=400`-token user-turn suffix discovery slice.
    pub fn slice_for_prompt(&mut self, prompt: &str, budget: Duration) -> Option<String> {
        if budget.is_zero() {
            return None;
        }
        let started = Instant::now();
        let q_terms = tokenize_query(prompt);
        let refresh_budget = budget.mul_f32(0.75);
        self.refresh_with_terms(&q_terms, refresh_budget);
        if self.files.is_empty() || started.elapsed() >= budget.saturating_mul(2) {
            return None;
        }
        let hits = self.query(prompt, MAX_RESULTS);
        render_slice(&hits)
    }
}

/// Render a deterministic, secret-redacted, `<=400`-token user-turn suffix discovery map.
pub fn render_slice(hits: &[SliceHit]) -> Option<String> {
    if hits.is_empty() {
        return None;
    }
    let mut lines = vec!["Live worktree discovery slice (suffix-only, <=400 tok):".to_owned()];
    for hit in hits {
        if hit.symbols.is_empty() {
            lines.push(format!("- {}", hit.path));
        } else {
            for sym in &hit.symbols {
                lines.push(format!(
                    "- {}:{} {}",
                    hit.path,
                    sym.line,
                    truncate_chars(&sym.signature, 96)
                ));
            }
        }
    }
    let redacted = redact_str(&lines.join("\n"));
    if estimate_tokens(&redacted) <= MAX_SLICE_TOKENS && redacted.len() <= MAX_SLICE_CHARS {
        return Some(redacted);
    }
    let mut out = String::new();
    for line in redacted.lines() {
        let sep = if out.is_empty() { "" } else { "\n" };
        let cand = format!("{out}{sep}{line}");
        if estimate_tokens(&cand) <= MAX_SLICE_TOKENS.saturating_sub(4)
            && cand.len() <= MAX_SLICE_CHARS.saturating_sub(16)
        {
            out = cand;
        } else {
            break;
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Conservative class-transition BPE upper-bound token estimator (matches #1155).
pub fn estimate_tokens(text: &str) -> usize {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Class {
        Alpha,
        Digit,
        Other,
        Space,
    }
    let mut toks = 0usize;
    let mut prev = Class::Space;
    let mut run = 0usize;
    for ch in text.chars() {
        let cls = if ch.is_whitespace() {
            Class::Space
        } else if ch.is_ascii_alphabetic() {
            Class::Alpha
        } else if ch.is_ascii_digit() {
            Class::Digit
        } else {
            Class::Other
        };
        match cls {
            Class::Space => {
                if run > 0 {
                    toks += run.div_ceil(3);
                    run = 0;
                }
            }
            Class::Other => {
                if run > 0 {
                    toks += run.div_ceil(3);
                    run = 0;
                }
                toks += 1;
            }
            _ if cls == prev => run += 1,
            _ => {
                if run > 0 {
                    toks += run.div_ceil(3);
                }
                run = 1;
            }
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

fn entry_is_dir(entry: &fs::DirEntry, path: &Path) -> Option<bool> {
    if let Ok(ft) = entry.file_type() {
        if ft.is_symlink() {
            return None;
        }
        if ft.is_dir() || ft.is_file() {
            return Some(ft.is_dir());
        }
    }
    let meta = fs::symlink_metadata(path).ok()?;
    (!meta.file_type().is_symlink() && (meta.is_dir() || meta.is_file())).then_some(meta.is_dir())
}

fn is_source_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| SOURCE_EXTS.iter().any(|s| s.eq_ignore_ascii_case(ext)))
}

fn index_file(
    abs: &Path,
    rel_path: &str,
    len: u64,
    mtime: Option<SystemTime>,
) -> Option<IndexedFile> {
    let mut bytes = Vec::new();
    File::open(abs)
        .ok()?
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_FILE_BYTES || bytes.contains(&0) {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    let symbols = extract_symbols(&text);
    let mut term_freqs: HashMap<String, u32> = HashMap::new();
    let mut doc_len = 0u32;

    for term in tokenize_text(rel_path) {
        *term_freqs.entry(term).or_insert(0) += 3;
        doc_len = doc_len.saturating_add(3);
    }
    for term in tokenize_text(&text) {
        *term_freqs.entry(term).or_insert(0) += 1;
        doc_len = doc_len.saturating_add(1);
    }
    for sym in &symbols {
        for term in tokenize_text(&sym.name) {
            *term_freqs.entry(term).or_insert(0) += 2;
            doc_len = doc_len.saturating_add(2);
        }
    }
    Some(IndexedFile {
        rel_path: rel_path.to_owned(),
        len,
        mtime,
        term_freqs,
        doc_len,
        symbols,
    })
}

/// Pure-Rust lexical symbol/signature & enum-variant extractor (zero Tree-sitter).
pub fn extract_symbols(source: &str) -> Vec<SymbolEntry> {
    let mut out = Vec::new();
    let mut in_enum = false;
    let mut enum_depth = 0i32;

    for (idx, raw_line) in source.lines().enumerate() {
        if out.len() >= MAX_SYMBOLS_PER_FILE {
            break;
        }
        let line_no = idx + 1;
        let trimmed = raw_line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("//")
            || trimmed.starts_with('#')
            || trimmed.starts_with("/*")
            || trimmed.starts_with('*')
        {
            continue;
        }
        if in_enum {
            let opens = trimmed.bytes().filter(|&b| b == b'{').count() as i32;
            let closes = trimmed.bytes().filter(|&b| b == b'}').count() as i32;
            if enum_depth == 1
                && !trimmed.starts_with('}')
                && let Some(variant) = extract_enum_variant(trimmed)
            {
                out.push(SymbolEntry {
                    line: line_no,
                    name: variant,
                    signature: truncate_chars(trimmed.trim_end_matches(','), 96),
                });
            }
            enum_depth += opens - closes;
            if enum_depth <= 0 {
                in_enum = false;
                enum_depth = 0;
            }
            continue;
        }
        if let Some((kind, name)) = extract_decl_kind_and_name(trimmed) {
            let sig = trimmed.trim_end_matches('{').trim_end().to_owned();
            out.push(SymbolEntry {
                line: line_no,
                name,
                signature: truncate_chars(&sig, 96),
            });
            if kind == "enum" && trimmed.contains('{') && !trimmed.contains('}') {
                in_enum = true;
                enum_depth = 1;
            }
        }
    }
    out
}

fn extract_decl_kind_and_name(line: &str) -> Option<(&'static str, String)> {
    let mut s = line.trim();
    for _ in 0..4 {
        if let Some((_, r)) = s.strip_prefix("pub(").and_then(|r| r.split_once(')')) {
            s = r.trim_start();
        } else if let Some(r) = ["pub ", "export ", "default ", "async ", "unsafe ", "const "]
            .iter()
            .find_map(|p| s.strip_prefix(p))
        {
            s = r.trim_start();
        } else {
            break;
        }
    }
    for kw in [
        "fn",
        "struct",
        "enum",
        "trait",
        "impl",
        "type",
        "mod",
        "function",
        "class",
        "interface",
        "def",
        "func",
        "protocol",
    ] {
        if let Some(rest) = s.strip_prefix(kw).and_then(|r| r.strip_prefix(' ')) {
            let ident: String = rest
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !ident.is_empty() && ident.len() <= 80 {
                return Some((kw, ident));
            }
        }
    }
    None
}

fn extract_enum_variant(line: &str) -> Option<String> {
    let first = line.chars().next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    let ident: String = line
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if ident.len() >= 2 && ident.len() <= 80 && !matches!(ident.as_str(), "pub" | "fn" | "let") {
        Some(ident)
    } else {
        None
    }
}

fn path_match_priority(rel: &str, terms: &[String]) -> u32 {
    const PATH_NOISE_2: &[&str] = &[
        "an", "as", "at", "be", "by", "do", "he", "if", "in", "is", "it", "me", "my", "no", "of",
        "on", "or", "so", "to", "up", "us", "we",
    ];
    let filename = rel.rsplit('/').next().unwrap_or(rel);
    let stem = filename.rsplit_once('.').map_or(filename, |(s, _)| s);
    let stem_tokens = tokenize_text(stem);
    let path_tokens = tokenize_text(rel);
    let file_lower = filename.to_ascii_lowercase();
    let rel_lower = rel.to_ascii_lowercase();
    let mut score = 0u32;

    for term in terms {
        if SOURCE_EXTS.iter().any(|ext| *ext == term) {
            if path_tokens.iter().any(|pt| pt == term) {
                score += 1;
            }
            continue;
        }
        if PATH_NOISE_2.contains(&term.as_str()) {
            continue;
        }
        if stem_tokens.iter().any(|st| st == term) {
            score += 20;
        } else if path_tokens.iter().any(|pt| pt == term) {
            score += 10;
        } else if term.len() >= 4 {
            if file_lower.contains(term) {
                score += 12;
            } else if rel_lower.contains(term) {
                score += 6;
            }
        }
    }
    score
}

fn tokenize_query(prompt: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "the", "and", "for", "with", "that", "this", "from", "into", "when", "what", "where",
        "how", "why", "can", "are", "was", "were", "have", "has", "not", "but", "all", "any",
        "add", "fix", "use", "run", "get", "set", "make", "need", "want", "please", "code", "file",
    ];
    let mut terms = tokenize_text(prompt);
    terms.retain(|t| t.len() >= 2 && !STOP.contains(&t.as_str()));
    terms.sort();
    terms.dedup();
    terms
}

/// Split ASCII identifiers on non-alphanumerics, underscores, and camelCase boundaries.
pub fn tokenize_text(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;

    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            if ch.is_ascii_uppercase() && prev_lower && !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            prev_lower = ch.is_ascii_lowercase() || ch.is_ascii_digit();
            cur.push(ch.to_ascii_lowercase());
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
            prev_lower = false;
        } else {
            prev_lower = false;
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out.retain(|t| t.len() >= 2 && t.len() <= 64);
    out
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_owned()
    } else {
        let p: String = text.chars().take(max_chars.saturating_sub(3)).collect();
        format!("{p}...")
    }
}

/// Bounded in-memory LRU cache of [`LiveWorktreeIndex`] instances hosted by `client_daemon.rs`
/// so warm queries stay in-memory (`~1–3ms`, well below the `<50ms` p95 SLA).
#[derive(Default)]
pub struct DiscoveryCache {
    entries: Mutex<HashMap<PathBuf, (Instant, LiveWorktreeIndex)>>,
}

impl DiscoveryCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Serve a `<=400`-token live-worktree discovery slice for `prompt` within `budget`.
    pub fn slice_for_prompt(
        &self,
        worktree: &Path,
        prompt: &str,
        budget: Duration,
    ) -> Option<String> {
        let canon = fs::canonicalize(worktree).ok()?;
        let mut guard = self.entries.lock().ok()?;
        let now = Instant::now();
        if let Some((last_used, idx)) = guard.get_mut(&canon) {
            *last_used = now;
            return idx.slice_for_prompt(prompt, budget);
        }
        if guard.len() >= MAX_CACHED_WORKTREES
            && let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, (t, _))| *t)
                .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest);
        }
        let mut idx = LiveWorktreeIndex::empty(canon.clone());
        let slice = idx.slice_for_prompt(prompt, budget);
        guard.insert(canon, (now, idx));
        slice
    }

    /// Incrementally refresh a single edited relative path in the cached worktree index.
    pub fn invalidate_path(&self, worktree: &Path, rel_path: &str) {
        let Ok(canon) = fs::canonicalize(worktree) else {
            return;
        };
        if let Ok(mut guard) = self.entries.lock()
            && let Some((last_used, idx)) = guard.get_mut(&canon)
        {
            *last_used = Instant::now();
            idx.refresh_path(rel_path);
        }
    }

    pub fn cached_worktree_count(&self) -> usize {
        self.entries.lock().map_or(0, |g| g.len())
    }
}

/// Process-local fallback cache for direct hook invocations when the resident daemon is not used.
pub fn shared_cache() -> &'static DiscoveryCache {
    static CACHE: OnceLock<DiscoveryCache> = OnceLock::new();
    CACHE.get_or_init(DiscoveryCache::new)
}

/// Whether `event` is a user-prompt submission hook eligible for suffix-only discovery injection.
pub fn is_user_prompt_event(event: &str) -> bool {
    matches!(
        event,
        "UserPromptSubmit" | "beforeSubmitPrompt" | "userPromptSubmitted" | "BeforeAgent"
    )
}

fn extract_prompt_field(payload: &Value) -> Option<&str> {
    ["/prompt", "/user_prompt", "/message", "/text"]
        .iter()
        .find_map(|p| payload.pointer(p).and_then(Value::as_str))
        .map(str::trim)
        .filter(|p| p.len() >= 8)
}

fn sha256_hex(bytes: &[u8]) -> String {
    agentscm::store::hex_encode(&Sha256::digest(bytes))
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

fn age_secs(meta: &fs::Metadata) -> Option<u64> {
    Some(meta.modified().ok()?.elapsed().ok()?.as_secs())
}

fn open_regular_nofollow(path: &Path) -> Option<(File, fs::Metadata)> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(not(unix))]
    if is_symlink(path) {
        return None;
    }
    let f = opts.open(path).ok()?;
    f.metadata().ok().filter(|m| m.is_file()).map(|m| (f, m))
}

fn read_regular_capped(path: &Path, max_bytes: u64, max_age_secs: Option<u64>) -> Option<Vec<u8>> {
    let (file, meta) = open_regular_nofollow(path)?;
    if meta.len() > max_bytes
        || max_age_secs.is_some_and(|l| age_secs(&meta).is_none_or(|a| a >= l))
    {
        return None;
    }
    let mut buf = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut buf).ok()?;
    (buf.len() as u64 <= max_bytes).then_some(buf)
}

fn write_cursor_state(dir: &Path, path: &Path, contents: &str) -> Option<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir).ok()?;
    if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) || is_symlink(path) {
        return None;
    }
    crate::hub_cli::write_private(path, contents).ok()?;
    for entry in fs::read_dir(dir).into_iter().flatten().flatten().take(256) {
        if let Ok(m) = fs::symlink_metadata(entry.path())
            && m.file_type().is_file()
            && age_secs(&m) > Some(3600)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
    Some(())
}

fn extract_cursor_transcript_prompt(path: &Path) -> Option<String> {
    let (mut file, meta) = open_regular_nofollow(path)?;
    let start = meta.len().saturating_sub(32 * 1024);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    file.take(32 * 1024).read_to_end(&mut buf).ok()?;
    let cow = String::from_utf8_lossy(&buf);
    let mut tail = &*cow;
    if start > 0 {
        tail = cow.split_once('\n')?.1;
    }
    let raw = tail.lines().rev().find_map(|line| {
        let obj = serde_json::from_str::<Value>(line.trim()).ok()?;
        (obj["role"] == "user").then_some(())?;
        let s = match obj.pointer("/message/content")? {
            Value::String(s) => s.clone(),
            Value::Array(a) => a
                .iter()
                .filter(|i| i["type"] == "text")
                .filter_map(|i| i["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            _ => return None,
        };
        (!s.trim().is_empty()).then_some(s)
    })?;
    let q = raw
        .split_once("<user_query>")
        .and_then(|(_, r)| r.split_once("</user_query>"))
        .map_or(raw.trim(), |x| x.0.trim());
    (q.len() >= 8).then(|| q.to_owned())
}

/// Fail-open Cursor discovery slice delivery (#1154) with `sessionEnd` cleanup.
pub fn observe_cursor_hook(
    cache: &DiscoveryCache,
    config_dir: &Path,
    session: &str,
    worktree: &Path,
    payload: &Value,
) -> Option<String> {
    if session.is_empty() {
        return None;
    }
    let dir = config_dir.join("agentscm").join("cursor-slice");
    let sid = sha256_hex(session.as_bytes());
    let pending = dir.join(format!("{sid}.pending"));
    let delivered = dir.join(format!("{sid}.delivered"));
    if is_symlink(&pending) || is_symlink(&delivered) {
        return None;
    }
    let ev = payload["hook_event_name"].as_str().unwrap_or("");
    if ev == "sessionEnd" {
        let _ = fs::remove_file(&pending);
        let _ = fs::remove_file(&delivered);
        return None;
    }
    if ev == "beforeSubmitPrompt" {
        let _ = fs::remove_file(&pending);
        let prompt = extract_prompt_field(payload)?;
        let slice = cache.slice_for_prompt(worktree, prompt, SLICE_BUDGET)?;
        let body =
            serde_json::json!({"prompt_sha256": sha256_hex(prompt.as_bytes()), "slice": slice})
                .to_string();
        if body.len() <= 16 * 1024 {
            write_cursor_state(&dir, &pending, &body);
        }
        return None;
    }
    if ev != "sessionStart" && ev != "postToolUse" {
        return None;
    }
    if let Some(bytes) = read_regular_capped(&pending, 16 * 1024, Some(600)) {
        let _ = fs::remove_file(&pending);
        if let Ok(v) = serde_json::from_slice::<Value>(&bytes)
            && let (Some(h), Some(s)) = (v["prompt_sha256"].as_str(), v["slice"].as_str())
            && !h.is_empty()
            && !s.is_empty()
        {
            write_cursor_state(&dir, &delivered, h)?;
            return Some(s.to_owned());
        }
    }
    let prompt = extract_cursor_transcript_prompt(Path::new(payload["transcript_path"].as_str()?))?;
    let hash = sha256_hex(prompt.as_bytes());
    if read_regular_capped(&delivered, 256, None).is_some_and(|b| b.trim_ascii() == hash.as_bytes())
    {
        return None;
    }
    let slice = cache
        .slice_for_prompt(worktree, &prompt, SLICE_BUDGET)
        .filter(|s| !s.is_empty())?;
    write_cursor_state(&dir, &delivered, &hash)?;
    Some(slice)
}

/// Fail-open hook entry point for user-turn suffix discovery slice injection (`<50ms` p95,
/// `<=400` tokens). Never fires on system-prefix or non-prompt events.
pub fn observe_prompt_hook(
    cache: &DiscoveryCache,
    worktree: &Path,
    payload: &Value,
) -> Option<String> {
    let event = payload["hook_event_name"].as_str().unwrap_or("");
    if !is_user_prompt_event(event) {
        return None;
    }
    let prompt = extract_prompt_field(payload)?;
    cache.slice_for_prompt(worktree, prompt, SLICE_BUDGET)
}

#[cfg(test)]
#[path = "discovery_slice_test.rs"]
mod tests;
