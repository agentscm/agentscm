//! Deterministic commutative AST union auto-merge (#883, Slice 2):
//!
//! Resolves additive non-overlapping import and top-level symbol collisions in Rust and
//! TypeScript/JavaScript in sub-millisecond CPU time (0 LLM tokens) before escalating to an
//! LLM bounce. True same-AST-node collisions or unsupported syntax fail closed to `Escalate`
//! so the caller can hand off a bounded failure manifest (`#1155`).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeLang {
    Rust,
    TypeScript,
}

impl MergeLang {
    pub fn from_path(path: &str) -> Option<Self> {
        if path.ends_with(".rs") {
            Some(Self::Rust)
        } else if path.ends_with(".ts")
            || path.ends_with(".tsx")
            || path.ends_with(".js")
            || path.ends_with(".jsx")
        {
            Some(Self::TypeScript)
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum AstMergeOutcome {
    /// Cleanly merged via commutative import/symbol union at 0 LLM tokens.
    Merged {
        content: String,
        merged_imports: usize,
        merged_symbols: usize,
    },
    /// Same-AST-node collision or unsupported top-level construct; escalate to LLM / human.
    Escalate {
        reason: &'static str,
        conflicting_symbols: Vec<String>,
    },
}

#[derive(Debug, Default)]
struct ParsedUnit {
    imports: BTreeSet<String>,
    symbols: BTreeMap<String, String>,
    symbol_order: Vec<String>,
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn extract_ident_after<'a>(line: &'a str, kw: &str) -> Option<&'a str> {
    let idx = line.find(kw)?;
    let before = &line[..idx];
    if let Some(prev) = before.as_bytes().last()
        && is_ident_char(*prev)
    {
        return None;
    }
    let rest = line[idx + kw.len()..].trim_start();
    let end = rest.bytes().take_while(|b| is_ident_char(*b)).count();
    (end > 0).then(|| &rest[..end])
}

fn detect_symbol_key(lang: MergeLang, trimmed: &str) -> Option<String> {
    let keywords: &[&str] = match lang {
        MergeLang::Rust => &[
            "fn ", "struct ", "enum ", "trait ", "type ", "const ", "static ", "mod ",
        ],
        MergeLang::TypeScript => &[
            "function ",
            "class ",
            "interface ",
            "type ",
            "const ",
            "enum ",
        ],
    };
    for kw in keywords {
        if let Some(name) = extract_ident_after(trimmed, kw) {
            return Some(format!("{}:{name}", kw.trim()));
        }
    }
    None
}

fn is_import_line(lang: MergeLang, trimmed: &str) -> bool {
    match lang {
        MergeLang::Rust => {
            (trimmed.starts_with("use ") || trimmed.starts_with("pub use "))
                && trimmed.ends_with(';')
        }
        MergeLang::TypeScript => {
            trimmed.starts_with("import ")
                && trimmed.matches('{').count() == trimmed.matches('}').count()
                && (!trimmed.contains('{') || trimmed.contains(" from "))
        }
    }
}

fn brace_delta(lang: MergeLang, line: &str) -> Option<i32> {
    let (mut chars, mut delta, mut q, mut tpl) =
        (line.chars(), 0i32, None::<char>, Vec::<usize>::new());
    while let Some(ch) = chars.next() {
        if q.is_some() && ch == '\\' {
            chars.next();
        } else if q == Some('`') && ch == '$' && chars.as_str().starts_with('{') {
            chars.next();
            q = None;
            tpl.push(0);
        } else if q.is_none() && ch == '/' && chars.as_str().starts_with('/') {
            break;
        } else if q.is_none() && lang == MergeLang::Rust && ch == '\'' {
            let rest = chars.as_str();
            if rest.starts_with('\\')
                && let Some(end) = rest.get(2..).and_then(|s| s.find('\'')).filter(|&e| e < 12)
            {
                chars = rest[end + 3..].chars();
            } else {
                let mut look = rest.chars();
                if look.next().is_some_and(|c| c != '\'') && look.next() == Some('\'') {
                    chars = look;
                }
            }
        } else if q == Some(ch) {
            q = None;
        } else if q.is_none()
            && (ch == '"' || (lang == MergeLang::TypeScript && (ch == '\'' || ch == '`')))
        {
            q = Some(ch);
        } else if q.is_none() && ch == '{' {
            if let Some(d) = tpl.last_mut() {
                *d += 1;
            } else {
                delta += 1;
            }
        } else if q.is_none() && ch == '}' {
            match tpl.last_mut() {
                Some(0) => {
                    tpl.pop();
                    q = Some('`');
                }
                Some(d) => *d -= 1,
                None => delta -= 1,
            }
        }
    }
    (q.is_none() && tpl.is_empty()).then_some(delta)
}

fn parse_unit(lang: MergeLang, src: &str) -> Result<ParsedUnit, &'static str> {
    if src.contains("/*")
        || (lang == MergeLang::Rust && (src.contains("r\"") || src.contains("r#")))
    {
        return Err("unsupported_comment_or_raw_string");
    }
    let mut unit = ParsedUnit::default();
    let lines: Vec<&str> = src.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        if is_import_line(lang, trimmed) {
            unit.imports.insert(trimmed.to_owned());
            i += 1;
            continue;
        }
        // Attach leading doc/attribute lines to the following top-level symbol.
        let start = i;
        while i < lines.len() {
            let t = lines[i].trim();
            if t.starts_with("///")
                || t.starts_with("//")
                || t.starts_with("#[")
                || t.starts_with('@')
            {
                i += 1;
            } else {
                break;
            }
        }
        if i >= lines.len() {
            return Err("trailing_orphan_comment");
        }
        let decl_line = lines[i].trim();
        let Some(sym_key) = detect_symbol_key(lang, decl_line) else {
            return Err("unsupported_top_level_item");
        };
        let mut depth = brace_delta(lang, lines[i]).ok_or("unbalanced_braces")?;
        let mut end = i;
        if depth == 0 && !decl_line.ends_with(';') {
            // Multi-line signature before opening `{`.
            while end + 1 < lines.len() && depth == 0 {
                end += 1;
                depth += brace_delta(lang, lines[end]).ok_or("unbalanced_braces")?;
                if lines[end].trim().ends_with(';') && depth == 0 {
                    break;
                }
            }
        }
        while depth > 0 {
            if end + 1 >= lines.len() {
                return Err("unbalanced_braces");
            }
            end += 1;
            depth += brace_delta(lang, lines[end]).ok_or("unbalanced_braces")?;
        }
        if depth < 0 {
            return Err("unbalanced_braces");
        }
        let block = lines[start..=end].join("\n");
        if unit.symbols.contains_key(&sym_key) {
            return Err("duplicate_symbol_in_file");
        }
        unit.symbol_order.push(sym_key.clone());
        unit.symbols.insert(sym_key, block);
        i = end + 1;
    }
    Ok(unit)
}

/// Performs a 3-way commutative AST union merge over imports and top-level declarations.
///
/// Guarantees `commutative_ast_merge(lang, base, ours, theirs) == commutative_ast_merge(lang, base, theirs, ours)`.
pub fn commutative_ast_merge(
    lang: MergeLang,
    base: &str,
    ours: &str,
    theirs: &str,
) -> AstMergeOutcome {
    let (base_u, ours_u, theirs_u) = match (
        parse_unit(lang, base),
        parse_unit(lang, ours),
        parse_unit(lang, theirs),
    ) {
        (Ok(b), Ok(o), Ok(t)) => (b, o, t),
        (Err(reason), _, _) | (_, Err(reason), _) | (_, _, Err(reason)) => {
            return AstMergeOutcome::Escalate {
                reason,
                conflicting_symbols: vec![],
            };
        }
    };

    // 3-way commutative import set union: keep imports present in either side unless explicitly
    // removed relative to base (if both kept or either added, include it).
    let mut merged_imports = BTreeSet::new();
    for imp in base_u
        .imports
        .union(&ours_u.imports)
        .chain(theirs_u.imports.iter())
    {
        let in_b = base_u.imports.contains(imp);
        let in_o = ours_u.imports.contains(imp);
        let in_t = theirs_u.imports.contains(imp);
        let keep = match (in_b, in_o, in_t) {
            (true, true, true) => true,
            (true, false, false) => false,
            (true, false, true) | (true, true, false) => false,
            (false, true, _) | (false, _, true) => true,
            (false, false, false) => false,
        };
        if keep {
            merged_imports.insert(imp.clone());
        }
    }

    let mut all_keys = BTreeSet::new();
    for k in base_u
        .symbols
        .keys()
        .chain(ours_u.symbols.keys())
        .chain(theirs_u.symbols.keys())
    {
        all_keys.insert(k.clone());
    }

    let mut merged_symbols: BTreeMap<String, String> = BTreeMap::new();
    let mut conflicts: Vec<String> = Vec::new();

    for key in &all_keys {
        let b = base_u.symbols.get(key);
        let o = ours_u.symbols.get(key);
        let t = theirs_u.symbols.get(key);
        match (b, o, t) {
            (Some(bv), Some(ov), Some(tv)) => {
                if ov == tv {
                    merged_symbols.insert(key.clone(), ov.clone());
                } else if ov == bv {
                    merged_symbols.insert(key.clone(), tv.clone());
                } else if tv == bv {
                    merged_symbols.insert(key.clone(), ov.clone());
                } else {
                    conflicts.push(key.clone());
                }
            }
            (None, Some(ov), Some(tv)) => {
                if ov == tv {
                    merged_symbols.insert(key.clone(), ov.clone());
                } else {
                    conflicts.push(key.clone());
                }
            }
            (None, Some(v), None) | (None, None, Some(v)) => {
                merged_symbols.insert(key.clone(), v.clone());
            }
            (Some(bv), Some(ov), None) => {
                if ov == bv {
                    // Deleted cleanly by theirs.
                } else {
                    conflicts.push(key.clone());
                }
            }
            (Some(bv), None, Some(tv)) => {
                if tv == bv {
                    // Deleted cleanly by ours.
                } else {
                    conflicts.push(key.clone());
                }
            }
            (Some(_), None, None) | (None, None, None) => {}
        }
    }

    if !conflicts.is_empty() {
        return AstMergeOutcome::Escalate {
            reason: "same_symbol_collision",
            conflicting_symbols: conflicts,
        };
    }

    // Preserve base symbol ordering first, then append newly added symbols in deterministic sorted
    // order so the result is strictly commutative between ours and theirs.
    let mut ordered_blocks: Vec<&str> = Vec::with_capacity(merged_symbols.len());
    let mut emitted = BTreeSet::new();
    for key in &base_u.symbol_order {
        if let Some(block) = merged_symbols.get(key) {
            ordered_blocks.push(block.as_str());
            emitted.insert(key.as_str());
        }
    }
    for (key, block) in &merged_symbols {
        if !emitted.contains(key.as_str()) {
            ordered_blocks.push(block.as_str());
        }
    }

    let mut out = String::new();
    for imp in &merged_imports {
        out.push_str(imp);
        out.push('\n');
    }
    if !merged_imports.is_empty() && !ordered_blocks.is_empty() {
        out.push('\n');
    }
    for (idx, block) in ordered_blocks.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(block);
        out.push('\n');
    }

    AstMergeOutcome::Merged {
        content: out,
        merged_imports: merged_imports.len(),
        merged_symbols: ordered_blocks.len(),
    }
}

#[cfg(test)]
#[path = "ast_merge_test.rs"]
mod tests;
