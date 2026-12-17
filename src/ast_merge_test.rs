use super::*;

#[test]
fn rust_additive_imports_and_eof_symbols_merge_commutatively_at_zero_tokens() {
    let base = "\
use std::fmt;

pub fn existing() -> i32 {
    1
}
";
    let ours = "\
use std::fmt;
use std::collections::BTreeMap;

pub fn existing() -> i32 {
    1
}

pub fn alpha_feature() -> i32 {
    2
}
";
    let theirs = "\
use std::fmt;
use std::path::PathBuf;

pub fn existing() -> i32 {
    1
}

pub fn beta_feature() -> i32 {
    3
}
";
    let ab = commutative_ast_merge(MergeLang::Rust, base, ours, theirs);
    let ba = commutative_ast_merge(MergeLang::Rust, base, theirs, ours);
    assert_eq!(ab, ba, "merge must be strictly commutative");

    let AstMergeOutcome::Merged {
        content,
        merged_imports,
        merged_symbols,
    } = ab
    else {
        panic!("expected Merged, got {ab:?}");
    };
    assert_eq!(merged_imports, 3);
    assert_eq!(merged_symbols, 3);
    assert!(content.contains("use std::collections::BTreeMap;"));
    assert!(content.contains("use std::path::PathBuf;"));
    assert!(content.contains("pub fn alpha_feature()"));
    assert!(content.contains("pub fn beta_feature()"));
}

#[test]
fn typescript_additive_exports_and_imports_merge_commutatively() {
    let base = "\
import { a } from './a';

export function baseFn() {
  return 1;
}
";
    let ours = "\
import { a } from './a';
import { b } from './b';

export function baseFn() {
  return 1;
}

export function fromOurs() {
  return 2;
}
";
    let theirs = "\
import { a } from './a';
import { c } from './c';

export function baseFn() {
  return 1;
}

export function fromTheirs() {
  return 3;
}
";
    let ab = commutative_ast_merge(MergeLang::TypeScript, base, ours, theirs);
    let ba = commutative_ast_merge(MergeLang::TypeScript, base, theirs, ours);
    assert_eq!(ab, ba);
    assert!(matches!(
        ab,
        AstMergeOutcome::Merged {
            merged_imports: 3,
            merged_symbols: 3,
            ..
        }
    ));
}

#[test]
fn same_symbol_modification_escalates_for_llm_or_human_resolution() {
    let base = "pub fn compute(x: i32) -> i32 {\n    x + 1\n}\n";
    let ours = "pub fn compute(x: i32) -> i32 {\n    x + 2\n}\n";
    let theirs = "pub fn compute(x: i32) -> i32 {\n    x * 10\n}\n";
    let outcome = commutative_ast_merge(MergeLang::Rust, base, ours, theirs);
    assert_eq!(
        outcome,
        AstMergeOutcome::Escalate {
            reason: "same_symbol_collision",
            conflicting_symbols: vec!["fn:compute".into()],
        }
    );
}

#[test]
fn unbalanced_syntax_fails_closed_to_escalate() {
    let base = "pub fn ok() {}\n";
    let broken = "pub fn ok() {\n";
    let outcome = commutative_ast_merge(MergeLang::Rust, base, broken, base);
    assert_eq!(
        outcome,
        AstMergeOutcome::Escalate {
            reason: "unbalanced_braces",
            conflicting_symbols: vec![],
        }
    );
    assert_eq!(MergeLang::from_path("src/lib.rs"), Some(MergeLang::Rust));
    assert_eq!(
        MergeLang::from_path("src/app.tsx"),
        Some(MergeLang::TypeScript)
    );
    assert_eq!(MergeLang::from_path("README.md"), None);
}

#[test]
fn rust_lifetimes_char_literals_and_ts_template_literals_merge_and_multiline_imports_escalate() {
    let base = "pub fn first<'a>(s: &'a str) -> &'a str {\n    s\n}\n";
    let ours = "pub fn first<'a>(s: &'a str) -> &'a str {\n    s\n}\n\npub fn is_brace(c: char) -> bool {\n    c == '{' || c == '\\'' || c == '\\u{7d}'\n}\n";
    let theirs = "pub fn first<'a>(s: &'a str) -> &'a str {\n    s\n}\n\npub fn tail<'a>(s: &'a str) -> &'a str {\n    s\n}\n";
    let merged = commutative_ast_merge(MergeLang::Rust, base, ours, theirs);
    assert_eq!(
        merged,
        commutative_ast_merge(MergeLang::Rust, base, theirs, ours)
    );
    assert!(matches!(
        merged,
        AstMergeOutcome::Merged {
            merged_symbols: 3,
            ..
        }
    ));

    let ts_base = "export function baseFn(): string {\n  return `{`;\n}\n";
    let ts_ours = "export function baseFn(): string {\n  return `{`;\n}\n\nexport function oursFn(a: string, b: string): string {\n  // Agent's comment with unmatched {\n  return `${a.trim()}:${fn(`{`, { k: \"}\" })}:${b}`;\n}\n";
    let ts_theirs = "export function baseFn(): string {\n  return `{`;\n}\n\nexport function theirsFn(): string {\n  return `}`; \n}\n";
    assert!(matches!(
        commutative_ast_merge(MergeLang::TypeScript, ts_base, ts_ours, ts_theirs),
        AstMergeOutcome::Merged {
            merged_symbols: 3,
            ..
        }
    ));

    let multiline_import =
        "import {\n  a\n} from './a';\n\nexport function baseFn() { return 1; }\n";
    assert!(matches!(
        commutative_ast_merge(MergeLang::TypeScript, ts_base, multiline_import, ts_theirs),
        AstMergeOutcome::Escalate { .. }
    ));

    let multiline_str_rs =
        "pub fn first<'a>(_s: &'a str) -> &'a str {\n    \"hello\n}\nworld\"\n}\n";
    assert_eq!(
        commutative_ast_merge(MergeLang::Rust, base, multiline_str_rs, theirs),
        AstMergeOutcome::Escalate {
            reason: "unbalanced_braces",
            conflicting_symbols: vec![],
        }
    );

    let multiline_str_ts = "export function baseFn(): string {\n  return \"hello\n}\nworld\";\n}\n";
    assert_eq!(
        commutative_ast_merge(MergeLang::TypeScript, ts_base, multiline_str_ts, ts_theirs),
        AstMergeOutcome::Escalate {
            reason: "unbalanced_braces",
            conflicting_symbols: vec![],
        }
    );

    let multiline_template_interp =
        "export function baseFn(): string {\n  return `${fn(\n    1\n  )}`;\n}\n";
    assert_eq!(
        commutative_ast_merge(
            MergeLang::TypeScript,
            ts_base,
            multiline_template_interp,
            ts_theirs
        ),
        AstMergeOutcome::Escalate {
            reason: "unbalanced_braces",
            conflicting_symbols: vec![],
        }
    );
}

#[test]
fn python_additive_imports_defs_async_defs_and_classes_merge_commutatively() {
    assert_eq!(
        MergeLang::from_path("pkg/service.py"),
        Some(MergeLang::Python)
    );
    let base = "\
import os
from math import (
    floor,
)

def base_fn(x: int) -> int:
    \"\"\"Multi-line
docstring at column 0
    \"\"\"
    return floor(x)
";
    let ours = "\
import os
from math import (
    ceil,
    floor,
)

def base_fn(x: int) -> int:
    \"\"\"Multi-line
docstring at column 0
    \"\"\"
    return floor(x)

async def fetch_ours(
    value: int,
) -> int:
    return ceil(value)
";
    let theirs = "\
import json
import os
from math import (
    floor,
    sqrt,
)

def base_fn(x: int) -> int:
    \"\"\"Multi-line
docstring at column 0
    \"\"\"
    return floor(x)

class TheirsWorker:
    def run(self, n: int) -> float:
        return sqrt(n)
";
    let ab = commutative_ast_merge(MergeLang::Python, base, ours, theirs);
    let ba = commutative_ast_merge(MergeLang::Python, base, theirs, ours);
    assert_eq!(ab, ba, "Python merge must be strictly commutative");
    let AstMergeOutcome::Merged {
        content,
        merged_imports,
        merged_symbols,
    } = ab
    else {
        panic!("expected Merged, got {ab:?}");
    };
    assert_eq!(merged_imports, 5);
    assert_eq!(merged_symbols, 3);
    assert!(content.contains("import json"));
    assert!(content.contains("from math import ceil"));
    assert!(content.contains("from math import sqrt"));
    assert!(content.contains("async def fetch_ours("));
    assert!(content.contains("class TheirsWorker:"));
}

#[test]
fn python_decorators_top_level_statements_unbalanced_syntax_and_duplicate_bindings_escalate() {
    let base = "def keep():\n    return 1\n";
    for bad in [
        "@decorator\ndef keep():\n    return 1\n",
        "GLOBAL_STATE = []\n\ndef keep():\n    return 1\n",
        "def keep():\n    return (1 + 2\n",
        "def keep():\n    \"\"\"unclosed docstring\n    return 1\n",
        "from pkg import *\n\ndef keep():\n    return 1\n",
        "import json as j\n\ndef keep():\n    return 1\n",
        "from __future__ import annotations\nfrom .helper import x\n\ndef keep():\n    return 1\n",
    ] {
        assert!(
            matches!(
                commutative_ast_merge(MergeLang::Python, base, bad, base),
                AstMergeOutcome::Escalate { .. }
            ),
            "expected Escalate for {bad:?}"
        );
    }

    // Duplicate binding across different modules must fail closed.
    let ours_dup = "from a import parse\n\ndef keep():\n    return 1\n";
    let theirs_dup = "from b import parse\n\ndef keep():\n    return 1\n";
    assert_eq!(
        commutative_ast_merge(MergeLang::Python, base, ours_dup, theirs_dup),
        AstMergeOutcome::Escalate {
            reason: "conflicting_import_binding",
            conflicting_symbols: vec!["parse".into()],
        }
    );

    // Same-name def vs class collision in module namespace must fail closed.
    let ours_sym = "def keep():\n    return 1\n\ndef shared():\n    return 2\n";
    let theirs_sym = "def keep():\n    return 1\n\nclass shared:\n    pass\n";
    assert_eq!(
        commutative_ast_merge(MergeLang::Python, base, ours_sym, theirs_sym),
        AstMergeOutcome::Escalate {
            reason: "same_symbol_collision",
            conflicting_symbols: vec!["py:shared".into()],
        }
    );
}
