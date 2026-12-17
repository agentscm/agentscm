//! Deterministic commutative AST union auto-merge (#883, Slice 2):
//!
//! Resolves additive non-overlapping import and top-level symbol collisions in Rust,
//! TypeScript/JavaScript, and Python in sub-millisecond CPU time (0 LLM tokens) before escalating to an
//! LLM bounce. True same-AST-node collisions or unsupported syntax fail closed to `Escalate`
//! so the caller can hand off a bounded failure manifest (`#1155`).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeLang {
    Rust,
    TypeScript,
    Python,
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
        } else if path.ends_with(".py") {
            Some(Self::Python)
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

fn parse_import(
    lang: MergeLang,
    lines: &[&str],
    i: &mut usize,
    out: &mut BTreeSet<String>,
) -> Option<()> {
    let mut parts = Vec::new();
    let mut done = false;
    while *i < lines.len() {
        let t = lines[*i].trim();
        *i += 1;
        (!t.contains("//")).then_some(())?;
        if !t.is_empty() {
            parts.push(t);
        }
        done = match lang {
            MergeLang::Rust => t.ends_with(';'),
            MergeLang::TypeScript => t.contains('}') || (parts.len() == 1 && !t.contains('{')),
            MergeLang::Python => return None,
        };
        if done {
            break;
        }
    }
    done.then_some(())?;
    let stmt = parts.join(" ");
    (!stmt.contains('*') && !stmt.contains(" as ")).then_some(())?;
    let ident = |s: &str| !s.is_empty() && s.bytes().all(is_ident_char);
    let rpath = |s: &str| !s.is_empty() && s.split("::").all(|x| ident(x) && x != "self");
    let quoted = |s: &str| matches!(s.as_bytes(), [q @ (b'\'' | b'"'), mid @ .., q2] if q == q2 && !mid.is_empty() && !mid.contains(q));
    fn braced(s: &str) -> Option<(&str, &str)> {
        let (pre, rest) = s.split_once('{')?;
        let list = rest
            .trim_end()
            .strip_suffix('}')?
            .trim()
            .trim_end_matches(',')
            .trim();
        (!pre.contains('}') && !list.contains(['{', '}']) && !list.is_empty())
            .then_some((pre.trim(), list))
    }
    match lang {
        MergeLang::Rust => {
            let (vis, body) = stmt
                .strip_prefix("pub use ")
                .map(|r| ("pub use ", r))
                .or_else(|| stmt.strip_prefix("use ").map(|r| ("use ", r)))?;
            let rest = body.trim().strip_suffix(';')?.trim();
            if rest.contains('{') {
                let (prefix, list) = braced(rest)?;
                prefix.strip_suffix("::").filter(|p| rpath(p))?;
                for m in list.split(',').map(str::trim) {
                    rpath(m).then_some(())?;
                    out.insert(format!("{vis}{prefix}{m};"));
                }
            } else {
                (!rest.contains(['}', ',']) && rpath(rest)).then_some(())?;
                out.insert(format!("{vis}{rest};"));
            }
        }
        MergeLang::TypeScript => {
            let body = stmt.strip_prefix("import ")?.trim();
            let Some((clause_raw, module_raw)) = body.split_once(" from ") else {
                (!body.contains(['{', '}', ',']) && quoted(body.trim_end_matches(';').trim()))
                    .then_some(())?;
                out.insert(format!("import {body}"));
                return Some(());
            };
            let m = module_raw.trim();
            quoted(m.trim_end_matches(';').trim()).then_some(())?;
            let (is_type, clause) = clause_raw
                .trim()
                .strip_prefix("type ")
                .map_or((false, clause_raw.trim()), |r| (true, r.trim()));
            let kw = if is_type { "import type" } else { "import" };
            if clause.contains('{') {
                let (before, list) = braced(clause)?;
                before.is_empty().then_some(())?;
                for item in list.split(',').map(str::trim) {
                    let (t, n) = item
                        .strip_prefix("type ")
                        .map_or((false, item), |r| (true, r.trim()));
                    (ident(n) && n != "self").then_some(())?;
                    out.insert(format!(
                        "{kw} {{ {}{} }} from {m}",
                        if t { "type " } else { "" },
                        n
                    ));
                }
            } else {
                (!clause.contains(['}', ',']) && ident(clause) && clause != "self").then_some(())?;
                out.insert(format!("{kw} {clause} from {m}"));
            }
        }
        MergeLang::Python => return None,
    }
    Some(())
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
        MergeLang::Python => return None,
    };
    for kw in keywords {
        if let Some(name) = extract_ident_after(trimmed, kw) {
            return Some(format!("{}:{name}", kw.trim()));
        }
    }
    None
}

fn is_py_ident(s: &str) -> bool {
    let mut b = s.bytes();
    b.next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        && b.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

fn scan_py_line(line: &str, depth: &mut i32, triple: &mut Option<u8>) -> Option<Option<bool>> {
    let (b, mut i, mut colon, mut last) = (line.as_bytes(), 0usize, None, None);
    while i < b.len() {
        if let Some(q) = *triple {
            if b[i..].starts_with(&[q, q, q]) {
                *triple = None;
                i += 3;
            } else {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            continue;
        }
        match b[i] {
            b'#' => break,
            b'\'' | b'"' => {
                let q = b[i];
                if b[i..].starts_with(&[q, q, q]) {
                    *triple = Some(q);
                    i += 3;
                } else {
                    i += 1;
                    while i < b.len() && b[i] != q {
                        i += if b[i] == b'\\' { 2 } else { 1 };
                    }
                    (i < b.len()).then_some(())?;
                    i += 1;
                }
                last = Some(i);
            }
            b'\\' if *depth == 0 && b[i + 1..].iter().all(u8::is_ascii_whitespace) => return None,
            c => {
                match c {
                    b'(' | b'[' | b'{' => *depth += 1,
                    b')' | b']' | b'}' => {
                        *depth -= 1;
                        (*depth >= 0).then_some(())?;
                    }
                    b':' if *depth == 0 => colon = Some(i),
                    _ => {}
                }
                i += 1;
                if !c.is_ascii_whitespace() {
                    last = Some(i);
                }
            }
        }
    }
    Some(colon.map(|p| last.is_some_and(|e| e > p + 1)))
}

fn parse_py_import(lines: &[&str], i: &mut usize, out: &mut BTreeSet<String>) -> Option<()> {
    let mut stmt = lines[*i].trim().to_owned();
    *i += 1;
    if stmt.starts_with("from ") && stmt.contains('(') {
        while *i < lines.len() && !stmt.contains(')') {
            let t = lines[*i].trim();
            *i += 1;
            (!t.contains(['#', '\\', '('])).then_some(())?;
            stmt.push_str(&format!(" {t}"));
        }
        stmt.contains(')').then_some(())?;
    }
    (!stmt.contains(['#', '*', '\\']) && !stmt.contains(" as ")).then_some(())?;
    if let Some(rest) = stmt.strip_prefix("import ") {
        (!rest.contains(['(', ')'])).then_some(())?;
        for m in rest.split(',').map(str::trim) {
            (!m.is_empty() && m.split('.').all(is_py_ident)).then_some(())?;
            out.insert(format!("import {m}"));
        }
        return Some(());
    }
    let (m, names_raw) = stmt.strip_prefix("from ")?.split_once(" import ")?;
    let (m, tail) = (m.trim(), m.trim().trim_start_matches('.'));
    (!m.is_empty() && m != "__future__" && (tail.is_empty() || tail.split('.').all(is_py_ident)))
        .then_some(())?;
    let names = match names_raw.trim().strip_prefix('(') {
        Some(inner) => inner.strip_suffix(')')?.trim().trim_end_matches(',').trim(),
        None => names_raw.trim(),
    };
    (!names.is_empty() && !names.contains(['(', ')'])).then_some(())?;
    for n in names.split(',').map(str::trim) {
        is_py_ident(n).then_some(())?;
        out.insert(format!("from {m} import {n}"));
    }
    Some(())
}

fn parse_python_unit(src: &str) -> Result<ParsedUnit, &'static str> {
    const SYN: &str = "unbalanced_python_syntax";
    let (mut unit, lines, mut i) = (ParsedUnit::default(), src.lines().collect::<Vec<_>>(), 0);
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        (!lines[i].starts_with([' ', '\t']))
            .then_some(())
            .ok_or("unsupported_top_level_item")?;
        if trimmed.starts_with("import ") || trimmed.starts_with("from ") {
            parse_py_import(&lines, &mut i, &mut unit.imports).ok_or("unsupported_import")?;
            continue;
        }
        let start = i;
        while i < lines.len() && lines[i].starts_with('#') {
            i += 1;
        }
        let decl = *lines.get(i).ok_or("trailing_orphan_comment")?;
        let name = decl
            .strip_prefix("async def ")
            .or_else(|| decl.strip_prefix("def "))
            .or_else(|| decl.strip_prefix("class "))
            .and_then(|r| {
                r.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .next()
            })
            .filter(|n| is_py_ident(n))
            .ok_or("unsupported_top_level_item")?;
        let (sym_key, mut depth, mut triple, mut end) = (format!("py:{name}"), 0i32, None, i);
        let mut hdr = scan_py_line(decl, &mut depth, &mut triple).ok_or(SYN)?;
        while depth > 0 || triple.is_some() {
            end += 1;
            hdr = scan_py_line(lines.get(end).ok_or(SYN)?, &mut depth, &mut triple).ok_or(SYN)?;
        }
        let inline = hdr.ok_or(SYN)?;
        let mut has_body = inline;
        while !inline && end + 1 < lines.len() {
            let next = lines[end + 1];
            if depth > 0 || triple.is_some() || next.starts_with([' ', '\t']) {
                end += 1;
                scan_py_line(next, &mut depth, &mut triple).ok_or(SYN)?;
                has_body = true;
            } else if next.trim().is_empty() {
                end += 1;
            } else {
                break;
            }
        }
        while end > i && lines[end].trim().is_empty() {
            end -= 1;
        }
        (depth == 0 && triple.is_none()).then_some(()).ok_or(SYN)?;
        has_body.then_some(()).ok_or("invalid_python_block")?;
        let block = lines[start..=end].join("\n");
        if unit.symbols.insert(sym_key.clone(), block).is_some() {
            return Err("duplicate_symbol_in_file");
        }
        unit.symbol_order.push(sym_key);
        i = end + 1;
    }
    Ok(unit)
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
    if lang == MergeLang::Python {
        return parse_python_unit(src);
    }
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
        let is_imp = match lang {
            MergeLang::Rust => trimmed.starts_with("use ") || trimmed.starts_with("pub use "),
            MergeLang::TypeScript => trimmed.starts_with("import "),
            MergeLang::Python => false,
        };
        if is_imp {
            parse_import(lang, &lines, &mut i, &mut unit.imports).ok_or("unsupported_import")?;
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

    let (mut seen, mut emitted_imports) = (BTreeSet::new(), BTreeSet::new());
    let mut grouped: BTreeMap<(&str, &str), Vec<&str>> = BTreeMap::new();
    for imp in &merged_imports {
        let (bind, group) = match lang {
            MergeLang::Python => (
                imp.split_once(" import ")
                    .map(|(_, n)| n)
                    .or_else(|| {
                        imp.strip_prefix("import ")
                            .and_then(|m| m.split('.').next())
                    })
                    .unwrap_or(""),
                None,
            ),
            MergeLang::Rust => {
                let s = imp.trim_end_matches(';');
                if let Some(p) = s.rfind("::") {
                    let (h, m) = (&s[..p + 2], &s[p + 2..]);
                    (m, Some((h, ";", m)))
                } else {
                    let b = s
                        .strip_prefix("pub use ")
                        .or_else(|| s.strip_prefix("use "))
                        .unwrap_or(s);
                    (b, None)
                }
            }
            MergeLang::TypeScript => {
                if let Some((h, rest)) = imp.split_once(" { ")
                    && let Some((m, t)) = rest.split_once(" } from ")
                {
                    (m.strip_prefix("type ").unwrap_or(m), Some((h, t, m)))
                } else {
                    let b = imp
                        .split_once(" from ")
                        .map_or("", |(l, _)| l.rsplit(' ').next().unwrap_or(""));
                    (b, None)
                }
            }
        };
        if !bind.is_empty() && !seen.insert(bind) {
            return AstMergeOutcome::Escalate {
                reason: "conflicting_import_binding",
                conflicting_symbols: vec![bind.to_owned()],
            };
        }
        match group {
            Some((h, t, m)) => grouped.entry((h, t)).or_default().push(m),
            None => {
                emitted_imports.insert(imp.clone());
            }
        }
    }
    for ((h, t), ms) in grouped {
        let line = match (h.ends_with("::"), ms.len()) {
            (true, 1) => format!("{h}{}{t}", ms[0]),
            (true, _) => format!("{h}{{{}}}{t}", ms.join(", ")),
            _ => format!("{h} {{ {} }} from {t}", ms.join(", ")),
        };
        emitted_imports.insert(line);
    }
    let merged_imports = emitted_imports;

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
